//! The embedded catalog and the code that turns an operation into a tool and a call into a request.

use std::collections::HashMap;
use std::io::Read;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::client::{Args, Client, Query, Reply, fill, segment, text, to_query};

/// An API operation, generated from the OpenAPI spec by cloudflare-mcp-catalog.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Op {
    #[serde(rename = "n")]
    pub name: String,
    #[serde(rename = "m")]
    pub method: String,
    #[serde(rename = "p")]
    pub path: String,
    #[serde(rename = "d", skip_serializing_if = "String::is_empty")]
    pub desc: String,
    #[serde(rename = "a", skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<OpParam>,
    #[serde(rename = "b", skip_serializing_if = "Map::is_empty")]
    pub body: Map<String, Value>,
    /// Body properties become top-level arguments.
    #[serde(rename = "f", skip_serializing_if = "is_false")]
    pub body_flat: bool,
    /// Spec tags ("Zone Settings", "Lists").
    #[serde(rename = "t", skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Enum values from the body and parameters, search only.
    #[serde(rename = "k", skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    /// Portuguese sentence about the task (scripts/gen_pt_texts.py), search only.
    #[serde(rename = "pt", skip_serializing_if = "String::is_empty")]
    pub pt: String,
    /// Portuguese user requests; each becomes a search vector.
    #[serde(rename = "q", skip_serializing_if = "Vec::is_empty")]
    pub queries: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OpParam {
    #[serde(rename = "n")]
    pub name: String,
    /// "path" or "query".
    #[serde(rename = "i")]
    pub place: String,
    #[serde(rename = "r", skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(rename = "s", skip_serializing_if = "Map::is_empty")]
    pub schema: Map<String, Value>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // the signature serde asks for
fn is_false(b: &bool) -> bool {
    !b
}

pub fn load() -> Result<Vec<Op>> {
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(&include_bytes!("../data/catalog.json.gz")[..])
        .read_to_end(&mut raw)
        .context("embedded catalog")?;
    serde_json::from_slice(&raw).context("embedded catalog")
}

/// Path parameters with special resolution: they accept a name instead of an id, and account_id has a default.
fn resolvable(name: &str) -> Option<&'static str> {
    match name {
        "account_id" => Some("Account id; omit to use the default account"),
        "zone_id" => Some("Zone name (e.g. example.com) or id"),
        "tunnel_id" => Some("Tunnel name or id"),
        _ => None,
    }
}

impl Op {
    pub fn schema(&self) -> Map<String, Value> {
        let mut props = Map::new();
        let mut required: Vec<Value> = Vec::new();
        for p in &self.params {
            let mut schema = Value::Object(p.schema.clone());
            let mut needed = p.required;
            if let Some(desc) = resolvable(&p.name).filter(|_| p.place == "path") {
                schema = json!({"type": "string", "description": desc});
                needed &= p.name != "account_id";
            }
            props.insert(p.name.clone(), schema);
            if needed {
                required.push(p.name.clone().into());
            }
        }
        match self.body.get("properties") {
            Some(Value::Object(fields)) if self.body_flat => {
                props.extend(fields.clone());
                required.extend(self.body.get("required").and_then(Value::as_array).into_iter().flatten().cloned());
            }
            _ if !self.body.is_empty() => {
                props.insert("body".to_owned(), Value::Object(self.body.clone()));
            }
            _ => {}
        }
        let mut out = Map::from_iter([("type".to_owned(), json!("object")), ("properties".to_owned(), props.into())]);
        if !required.is_empty() {
            out.insert("required".to_owned(), required.into());
        }
        out
    }
}

impl Client {
    /// Builds the path, query and body of an operation from the arguments.
    pub async fn call_op(&self, op: &Op, mut args: Args) -> Result<Reply> {
        let mut account = String::new();
        if op.params.iter().any(|p| p.place == "path" && matches!(p.name.as_str(), "account_id" | "tunnel_id")) {
            account = self.account_id(&text(args.get("account_id"))).await?;
        }
        let mut query = Query::new();
        let mut path = HashMap::new();
        for p in &op.params {
            let given = args.shift_remove(&p.name);
            if p.place == "query" {
                if let Some(v) = given {
                    query.extend(to_query(&Map::from_iter([(p.name.clone(), v)])));
                }
                continue;
            }
            let v = text(given.as_ref());
            let v = match p.name.as_str() {
                "account_id" => account.clone(),
                "zone_id" => self.zone_id(&v).await?,
                "tunnel_id" => self.tunnel_id(&account, &v).await?,
                name if v.is_empty() => bail!("parameter {name} is required"),
                _ => v,
            };
            path.insert(p.name.as_str(), segment(&v)?);
        }
        let body = if op.body.is_empty() {
            None
        } else if op.body_flat {
            (!args.is_empty()).then_some(Value::Object(args))
        } else {
            args.shift_remove("body").filter(|b| !b.is_null())
        };
        self.send(&op.method, &fill(&op.path, &path), &query, body.as_ref()).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::client::placeholders;

    #[test]
    fn catalog_names_are_valid_and_paths_are_declared() {
        let ops = load().unwrap();
        assert!(ops.len() >= 3000, "only {} operations", ops.len());
        let mut seen = HashSet::from(["tunnel_route_add", "tunnel_route_remove", "api_request", "find", "call"]);
        for op in &ops {
            let valid = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
            assert!((1..=60).contains(&op.name.len()) && op.name.bytes().all(valid), "invalid name {:?}", op.name);
            assert!(seen.insert(&op.name), "duplicate name {:?}", op.name);
            for name in placeholders(&op.path) {
                assert!(
                    op.params.iter().any(|p| p.place == "path" && p.name == name),
                    "{}: {{{name}}} has no parameter",
                    op.name
                );
            }
        }
    }
}
