//! Minimal API v4 client: envelope, errors, and name → id resolution for zones, tunnels and the account.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Map, Value};

pub const BASE_URL: &str = "https://api.cloudflare.com/client/v4";
const MAX_RESPONSE: usize = 20 << 20;

pub type Args = Map<String, Value>;
pub type Query = BTreeMap<String, Vec<String>>;

/// What a successful call returns: the `result` and, on listings, the `result_info`.
#[derive(Debug, Default)]
pub struct Reply {
    pub result: Value,
    pub result_info: Value,
}

#[derive(Deserialize)]
struct Envelope {
    success: Option<bool>,
    errors: Option<Vec<ApiError>>,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    result_info: Value,
}

#[derive(Deserialize)]
struct ApiError {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

pub struct Client {
    base: String,
    token: String,
    /// `CLOUDFLARE_ACCOUNT_ID`; empty = discovered via the API if there is only one account.
    account: String,
    http: reqwest::Client,
    cache: Mutex<HashMap<String, String>>,
    /// Held from the GET to the PUT of a tunnel config.
    pub(crate) ingress: tokio::sync::Mutex<()>,
}

impl Client {
    pub fn new(base: &str, token: &str, account: &str) -> Result<Self> {
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            account: account.to_owned(),
            http: reqwest::Client::builder().timeout(Duration::from_secs(60)).build().context("HTTP client")?,
            cache: Mutex::default(),
            ingress: tokio::sync::Mutex::default(),
        })
    }

    /// Calls the API. `path` is relative to /client/v4 (e.g. "/zones").
    pub async fn send(&self, method: &str, path: &str, query: &Query, body: Option<&Value>) -> Result<Reply> {
        let mut url = format!("{}/{}", self.base, path.strip_prefix('/').unwrap_or(path));
        if !query.is_empty() {
            url = format!("{url}?{}", encode_query(query));
        }
        let method = Method::from_bytes(method.as_bytes()).with_context(|| format!("invalid method {method:?}"))?;
        let mut req = self.http.request(method, url).bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.header("Content-Type", "application/json").body(serde_json::to_vec(b)?);
        }
        let mut resp = req.send().await?;
        let status = resp.status().as_u16();
        let mut raw = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if raw.len() + chunk.len() > MAX_RESPONSE {
                bail!("the response is larger than {} MB", MAX_RESPONSE >> 20);
            }
            raw.extend_from_slice(&chunk);
        }
        let Ok(env) = serde_json::from_slice::<Envelope>(&raw) else {
            // Some endpoints (e.g. Worker script content) do not return the envelope.
            let text = String::from_utf8_lossy(&raw);
            if status < 300 {
                return Ok(Reply { result: Value::String(text.into_owned()), ..Reply::default() });
            }
            bail!("HTTP {status}: {}", truncate(&text, 500));
        };
        if env.success.is_none() && status < 300 {
            // JSON outside the envelope, e.g. GraphQL ({"data", "errors"}) or a KV value.
            return Ok(Reply { result: serde_json::from_slice(&raw)?, ..Reply::default() });
        }
        if env.success != Some(true) || status >= 400 {
            return Err(api_error(status, &env.errors.unwrap_or_default()));
        }
        Ok(Reply { result: env.result, result_info: env.result_info })
    }

    pub(crate) async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Reply> {
        let query = query.iter().map(|(k, v)| ((*k).to_owned(), vec![(*v).to_owned()])).collect();
        self.send("GET", path, &query, None).await
    }

    fn cached(&self, key: &str) -> Option<String> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner).get(key).cloned()
    }

    fn remember(&self, key: String, id: &str) {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner).insert(key, id.to_owned());
    }

    /// The id of the first item in a listing.
    async fn first_id(&self, path: &str, query: &[(&str, &str)], what: &str) -> Result<String> {
        let reply = self.get(path, query).await?;
        match reply.result.pointer("/0/id").and_then(Value::as_str) {
            Some(id) => Ok(id.to_owned()),
            None => bail!("{what} not found"),
        }
    }

    /// Accepts the id (32 hex) or the zone name (e.g. "example.com").
    pub async fn zone_id(&self, zone: &str) -> Result<String> {
        let zone = zone.trim().to_lowercase();
        if zone.is_empty() {
            bail!("zone parameter is required (zone name or id)");
        }
        if is_hex(&zone, 32) {
            return Ok(zone);
        }
        let key = format!("zone:{zone}");
        if let Some(id) = self.cached(&key) {
            return Ok(id);
        }
        let id = self.first_id("/zones", &[("name", &zone)], &format!("zone {zone}")).await?;
        self.remember(key, &id);
        Ok(id)
    }

    /// Finds the zone of a hostname by trying its suffixes (a.b.example.com → b.example.com → example.com).
    pub(crate) async fn zone_for_host(&self, host: &str) -> Result<String> {
        let lower = host.to_lowercase();
        let mut suffix = lower.strip_suffix('.').unwrap_or(&lower);
        while let Some((_, parent)) = suffix.split_once('.') {
            if let Ok(id) = self.zone_id(suffix).await {
                return Ok(id);
            }
            suffix = parent;
        }
        bail!("no zone in the account covers {host}")
    }

    /// Uses the given value, the configured one, or the only account the token can see.
    pub async fn account_id(&self, given: &str) -> Result<String> {
        if let Some(id) = [given, &self.account].into_iter().find(|id| !id.is_empty()) {
            return Ok(id.to_owned());
        }
        if let Some(id) = self.cached("account") {
            return Ok(id);
        }
        let reply = self.get("/accounts", &[]).await?;
        let accounts: Vec<(&str, &str)> = reply
            .result
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| (a["id"].as_str().unwrap_or_default(), a["name"].as_str().unwrap_or_default()))
            .collect();
        let [(id, _)] = accounts[..] else {
            let options: Vec<String> = accounts.iter().map(|(id, name)| format!("{id} ({name})")).collect();
            bail!("the token sees {} accounts, set account_id: {}", accounts.len(), options.join(", "));
        };
        self.remember("account".to_owned(), id);
        Ok(id.to_owned())
    }

    /// Accepts the tunnel id (UUID) or name.
    pub async fn tunnel_id(&self, account: &str, tunnel: &str) -> Result<String> {
        if tunnel.is_empty() {
            bail!("tunnel parameter is required (name or id)");
        }
        if is_uuid(tunnel) {
            return Ok(tunnel.to_owned());
        }
        let key = format!("tunnel:{account}:{tunnel}");
        if let Some(id) = self.cached(&key) {
            return Ok(id);
        }
        let path = format!("/accounts/{}/cfd_tunnel", segment(account)?);
        let query = [("name", tunnel), ("is_deleted", "false")];
        let id = self.first_id(&path, &query, &format!("tunnel {tunnel}")).await?;
        self.remember(key, &id);
        Ok(id)
    }

    /// Fills {account} (or {account_id}), {zone} and {tunnel} in a free-form path from account_id, zone and tunnel.
    pub async fn resolve_path(&self, path: &str, args: &Args) -> Result<String> {
        let mut account = String::new();
        if ["{account}", "{account_id}", "{tunnel}"].iter().any(|p| path.contains(p)) {
            account = self.account_id(&text(args.get("account_id"))).await?;
        }
        let mut values = HashMap::new();
        for name in placeholders(path) {
            let v = match name {
                "account" | "account_id" => account.clone(),
                "zone" => self.zone_id(&text(args.get("zone"))).await?,
                "tunnel" => self.tunnel_id(&account, &text(args.get("tunnel"))).await?,
                _ => bail!("parameter {name} is required"),
            };
            values.insert(name, segment(&v)?);
        }
        Ok(fill(path, &values))
    }
}

fn api_error(status: u16, errors: &[ApiError]) -> anyhow::Error {
    let parts: Vec<String> = errors.iter().map(|e| format!("{}: {}", e.code, e.message)).collect();
    let hint = if matches!(status, 401 | 403) {
        " (the token may lack the required permission for this resource)"
    } else {
        ""
    };
    anyhow!("Cloudflare HTTP {status}: {}{hint}", parts.join("; "))
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let end = (0..=max).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0);
    format!("{}…", &s[..end])
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5 && parts.iter().zip([8, 4, 4, 4, 12]).all(|(p, len)| is_hex(p, len))
}

/// The names inside `{}` in a path template, in order.
pub fn placeholders(path: &str) -> impl Iterator<Item = &str> {
    path.split('{')
        .skip(1)
        .filter_map(|rest| rest.split_once('}'))
        .map(|(name, _)| name)
        .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

/// Replaces each placeholder in one pass: a value that itself contains braces is left alone.
pub(crate) fn fill(path: &str, values: &HashMap<&str, String>) -> String {
    let mut out = String::with_capacity(path.len());
    let mut rest = path;
    while let Some((before, after)) = rest.split_once('{') {
        out.push_str(before);
        rest = after;
        match after.split_once('}').and_then(|(name, tail)| Some((values.get(name)?, tail))) {
            Some((value, tail)) => {
                out.push_str(value);
                rest = tail;
            }
            None => out.push('{'),
        }
    }
    out + rest
}

const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'=')
    .remove(b':')
    .remove(b'@');
const QUERY: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

/// Escapes a value for one path segment. The URL parser would resolve "." and "..", even
/// escaped, and the call would hit another endpoint.
pub(crate) fn segment(v: &str) -> Result<String> {
    if v == "." || v == ".." {
        bail!("invalid path value {v:?}");
    }
    Ok(utf8_percent_encode(v, SEGMENT).to_string())
}

fn encode_query(query: &Query) -> String {
    let pairs = query.iter().flat_map(|(k, vs)| vs.iter().map(move |v| (k, v)));
    let encoded: Vec<String> =
        pairs.map(|(k, v)| format!("{}={}", utf8_percent_encode(k, QUERY), utf8_percent_encode(v, QUERY))).collect();
    encoded.join("&")
}

/// An argument as text for a path or query.
pub fn text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

pub fn to_query(args: &Args) -> Query {
    let mut q = Query::new();
    for (k, v) in args {
        match v {
            Value::Array(items) if items.is_empty() => {}
            Value::Array(items) => {
                q.entry(k.clone()).or_default().extend(items.iter().map(|x| text(Some(x))));
            }
            // Cloudflare filters: name={"exact":"x"} → name.exact=x
            Value::Object(sub) => q.extend(to_query(sub).into_iter().map(|(sk, sv)| (format!("{k}.{sk}"), sv))),
            _ => {
                q.insert(k.clone(), vec![text(Some(v))]);
            }
        }
    }
    q
}

/// The JSON a tool shows for a successful call.
pub(crate) fn render(reply: Reply) -> String {
    // Moved, not copied: `json!` would clone a result that can be large.
    let mut out = Map::from_iter([("result".to_owned(), reply.result)]);
    if !reply.result_info.is_null() {
        out.insert("result_info".to_owned(), reply.result_info);
    }
    pretty(&out.into())
}

pub(crate) fn pretty(v: &Value) -> String {
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, serde_json::ser::PrettyFormatter::with_indent(b" "));
    serde::Serialize::serialize(v, &mut ser).expect("a Value always serializes");
    String::from_utf8(buf).expect("serde_json writes UTF-8")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn deep_objects_become_dotted_query_keys() {
        let args = json!({"name": {"exact": "a.x"}, "type": "CNAME", "tag": ["a", "b"], "page": 1_000_000});
        let q = to_query(args.as_object().unwrap());
        assert_eq!(encode_query(&q), "name.exact=a.x&page=1000000&tag=a&tag=b&type=CNAME");
    }

    #[test]
    fn dot_segments_cannot_escape_the_path() {
        assert!(segment("..").is_err());
        assert!(segment(".").is_err());
        assert_eq!(segment("../x").unwrap(), "..%2Fx");
    }

    #[test]
    fn fill_replaces_known_names_once() {
        let values = HashMap::from([("a", "{b}".to_owned()), ("b", "2".to_owned())]);
        assert_eq!(fill("/{a}/{b}/{c}", &values), "/{b}/2/{c}");
        assert_eq!(placeholders("/x/{a}/{b_1}/{}").collect::<Vec<_>>(), ["a", "b_1"]);
    }

    #[test]
    fn truncation_respects_characters() {
        assert_eq!(truncate("ab", 2), "ab");
        assert_eq!(truncate("aé!", 2), "a…");
    }
}
