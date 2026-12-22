//! `tunnel_route_add` and `tunnel_route_remove`.

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

use crate::client::{Args, Client, Query, segment, text};

fn field<'a>(rule: &'a Value, name: &str) -> &'a str {
    rule[name].as_str().unwrap_or_default()
}

/// Whether rule `a` takes every request rule `b` would match (cloudflared uses the first match).
fn covers(a: &Value, b: &Value) -> bool {
    let (ah, bh) = (field(a, "hostname"), field(b, "hostname"));
    let host = ah.is_empty() || ah == "*" || ah == bh || (ah.starts_with("*.") && bh.ends_with(&ah[1..]));
    let ap = field(a, "path");
    host && (ap.is_empty() || ap == field(b, "path"))
}

fn same_route(rule: &Value, hostname: &str, path: &str) -> bool {
    rule["hostname"].as_str() == Some(hostname) && field(rule, "path") == path
}

/// The index of the first rule that would take the requests of `rule`, or the end.
fn first_covering(rules: &[Value], rule: &Value) -> usize {
    rules.iter().position(|r| covers(r, rule)).unwrap_or(rules.len())
}

/// Puts the rule before the first rule that would shadow it, or before the catch-all. A rule with the
/// same hostname+path is replaced, and moved up if a rule before it shadows it. Returns whether it
/// replaced an existing one.
fn upsert_rule(ingress: &mut Vec<Value>, rule: Value) -> Result<bool> {
    if let Some(i) = ingress.iter().position(|r| same_route(r, field(&rule, "hostname"), field(&rule, "path"))) {
        ingress.remove(i);
        ingress.insert(first_covering(&ingress[..i], &rule), rule);
        return Ok(true);
    }
    match ingress.split_last() {
        None => *ingress = vec![rule, json!({"service": "http_status:404"})],
        Some((last, _)) if !field(last, "hostname").is_empty() => {
            bail!("the last ingress rule is not a catch-all; fix the config first")
        }
        Some((_, others)) => ingress.insert(first_covering(others, &rule), rule),
    }
    Ok(false)
}

fn remove_rule(ingress: &mut Vec<Value>, hostname: &str, path: &str) -> bool {
    let before = ingress.len();
    ingress.retain(|r| !same_route(r, hostname, path));
    ingress.len() < before
}

impl Client {
    /// Reads, changes and writes back the tunnel ingress as one step, so concurrent calls do not drop
    /// each other's rules. The rest of the config (warp-routing, originRequest…) is kept.
    async fn edit_ingress<T>(
        &self,
        account: &str,
        tunnel: &str,
        edit: impl FnOnce(&mut Vec<Value>) -> Result<T>,
    ) -> Result<T> {
        let _guard = self.ingress.lock().await;
        let path = format!("/accounts/{}/cfd_tunnel/{}/configurations", segment(account)?, segment(tunnel)?);
        let mut result = self.get(&path, &[]).await?.result;
        let Some(Value::Object(mut config)) = result.get_mut("config").map(Value::take) else {
            bail!("the tunnel has no remote config (it is managed by a local file, config_src=local)");
        };
        let mut ingress = match config.get_mut("ingress").map(Value::take) {
            Some(Value::Array(rules)) => rules,
            _ => Vec::new(),
        };
        let out = edit(&mut ingress)?;
        config.insert("ingress".to_owned(), ingress.into());
        self.send("PUT", &path, &Query::new(), Some(&json!({ "config": config }))).await?;
        Ok(out)
    }

    async fn ensure_cname(&self, hostname: &str, tunnel: &str) -> Result<String> {
        let path = format!("/zones/{}/dns_records", segment(&self.zone_for_host(hostname).await?)?);
        let target = format!("{tunnel}.cfargotunnel.com");
        let records = self.get(&path, &[("name", hostname)]).await?.result;
        if let Some(r) = records.get(0) {
            let (kind, content) = (field(r, "type"), field(r, "content"));
            if kind == "CNAME" && content == target {
                return Ok("CNAME already existed".to_owned());
            }
            bail!(
                "a {kind} record already exists for {hostname} pointing to {content}: change it with dns_records_edit"
            );
        }
        let record = json!({"type": "CNAME", "name": hostname, "content": target, "proxied": true});
        self.send("POST", &path, &Query::new(), Some(&record)).await?;
        Ok(format!("CNAME created → {target}"))
    }

    async fn route_target(&self, args: &Args) -> Result<(String, String)> {
        let account = self.account_id(&text(args.get("account_id"))).await?;
        let tunnel = self.tunnel_id(&account, &text(args.get("tunnel"))).await?;
        Ok((account, tunnel))
    }

    pub(crate) async fn route_add(&self, args: &Args) -> Result<String> {
        let (account, tunnel) = self.route_target(args).await?;
        let (host, service) = (text(args.get("hostname")), text(args.get("service")));
        if host.is_empty() || service.is_empty() {
            bail!("hostname and service are required");
        }
        let mut rule = Map::from_iter([("hostname".to_owned(), json!(host)), ("service".to_owned(), json!(service))]);
        let path = text(args.get("path"));
        if !path.is_empty() {
            rule.insert("path".to_owned(), path.into());
        }
        if let Some(origin @ Value::Object(_)) = args.get("origin_request") {
            rule.insert("originRequest".to_owned(), origin.clone());
        }
        let replaced = self.edit_ingress(&account, &tunnel, |ingress| upsert_rule(ingress, rule.into())).await?;
        let mut msg = if replaced { "existing rule replaced" } else { "rule added" }.to_owned();
        if args.get("create_dns").and_then(Value::as_bool).unwrap_or(true) {
            msg += "; ";
            msg += &match self.ensure_cname(&host, &tunnel).await {
                Ok(dns) => dns,
                Err(e) => format!("ingress saved, but DNS failed: {e:#}"),
            };
        }
        Ok(msg)
    }

    pub(crate) async fn route_remove(&self, args: &Args) -> Result<String> {
        let (account, tunnel) = self.route_target(args).await?;
        let host = text(args.get("hostname"));
        self.edit_ingress(&account, &tunnel, |ingress| {
            if !remove_rule(ingress, &host, &text(args.get("path"))) {
                bail!("no rule for {host} on the tunnel");
            }
            Ok(())
        })
        .await?;
        Ok("rule removed".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_places_the_rule_where_it_matches() {
        let rule = |h: &str, p: &str, s: &str| match (h, p) {
            ("", _) => json!({ "service": s }),
            (_, "") => json!({"hostname": h, "service": s}),
            _ => json!({"hostname": h, "path": p, "service": s}),
        };
        let (new, end) = ("http://a", || rule("", "", "http_status:404"));
        // name, ingress, rule, length, position, replaced
        let cases = [
            ("empty gets a catch-all", vec![], rule("a.x", "", new), 2, 0, false),
            ("before the catch-all", vec![rule("b.x", "", "b"), end()], rule("a.x", "", new), 3, 1, false),
            ("replaces the existing one", vec![rule("a.x", "", "old"), end()], rule("a.x", "", new), 2, 0, true),
            (
                "before a rule that shadows it by path",
                vec![rule("a.x", "", "old"), end()],
                rule("a.x", "/api", new),
                3,
                0,
                false,
            ),
            (
                "before a wildcard that shadows it",
                vec![rule("b.x", "", "b"), rule("*.x", "", "w"), end()],
                rule("a.x", "", new),
                4,
                1,
                false,
            ),
            (
                "a replaced rule moves up when shadowed",
                vec![rule("*.x", "", "w"), rule("a.x", "", "old"), end()],
                rule("a.x", "", new),
                3,
                0,
                true,
            ),
            (
                "a wildcard with a path does not shadow",
                vec![rule("*.x", "/api", "w"), end()],
                rule("a.x", "", new),
                3,
                1,
                false,
            ),
            (
                "a wildcard does not shadow another domain",
                vec![rule("*.x", "", "w"), end()],
                rule("a.y", "", new),
                3,
                1,
                false,
            ),
            (
                "a wildcard does not shadow the root domain",
                vec![rule("*.x", "", "w"), end()],
                rule("x", "", new),
                3,
                1,
                false,
            ),
        ];
        for (name, mut ingress, rule, len, at, replaced) in cases {
            assert_eq!(upsert_rule(&mut ingress, rule).unwrap(), replaced, "{name}");
            assert_eq!(ingress.len(), len, "{name}");
            assert_eq!(ingress[at]["service"], new, "{name}");
            assert_eq!(field(&ingress[len - 1], "hostname"), "", "{name}: catch-all is not last");
        }
        let mut no_catch_all = vec![rule("b.x", "", "b")];
        assert!(upsert_rule(&mut no_catch_all, rule("a.x", "", new)).is_err());
    }

    #[test]
    fn remove_drops_only_the_same_route() {
        let mut ingress = vec![json!({"hostname": "a.x", "service": "a"}), json!({"service": "http_status:404"})];
        assert!(!remove_rule(&mut ingress, "a.x", "/other"));
        assert!(remove_rule(&mut ingress, "a.x", ""));
        assert_eq!(ingress.len(), 1);
        assert!(!remove_rule(&mut ingress, "a.x", ""));
    }
}
