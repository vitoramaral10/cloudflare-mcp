//! Reads the Cloudflare OpenAPI spec and writes the compact catalog the server embeds: one entry per
//! operation, with name, path and already-resolved schemas.
//!
//! ```sh
//! curl -sLo openapi.json https://raw.githubusercontent.com/cloudflare/api-schemas/main/openapi.json
//! cargo run --release --bin cloudflare-mcp-catalog openapi.json data/catalog.json.gz data/descriptions_pt.json data/queries_pt.json
//! ```

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;

use anyhow::{Context, Result, bail};
use cloudflare_mcp::catalog::{Op, OpParam};
use cloudflare_mcp::client::text;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};

const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];
/// Bodies above this many bytes are cut to a shallower schema, or replaced by a plain object.
const MAX_BODY: usize = 12_000;
const MAX_DEPTH: usize = 5;
const MAX_KEYWORDS: usize = 120;
static NULL: Value = Value::Null;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !(2..=4).contains(&args.len()) {
        bail!("usage: cloudflare-mcp-catalog <openapi.json> <output.json.gz> [descriptions_pt.json [queries_pt.json]]");
    }
    let mut generator = Generator { spec: read(&args[0])?, reduced: 0, opaque: 0 };
    let mut ops = generator.build()?;
    if let Some(file) = args.get(2) {
        let mut texts: HashMap<String, String> = read(file)?;
        ops.iter_mut().for_each(|op| op.pt = texts.remove(&op.name).unwrap_or_default());
        let n = ops.iter().filter(|op| !op.pt.is_empty()).count();
        eprintln!("Portuguese descriptions: {n} of {}", ops.len());
    }
    if let Some(file) = args.get(3) {
        let mut queries: HashMap<String, Vec<String>> = read(file)?;
        ops.iter_mut().for_each(|op| op.queries = queries.remove(&op.name).unwrap_or_default());
        let n = ops.iter().filter(|op| !op.queries.is_empty()).count();
        eprintln!("Portuguese queries: {n} of {} operations", ops.len());
    }
    let mut out = flate2::write::GzEncoder::new(File::create(&args[1])?, flate2::Compression::best());
    serde_json::to_writer(&mut out, &ops)?;
    out.finish()?;
    eprintln!("{} operations; reduced bodies: {}, opaque: {}", ops.len(), generator.reduced, generator.opaque);
    Ok(())
}

fn read<T: DeserializeOwned>(file: &str) -> Result<T> {
    let raw = std::fs::read(file).with_context(|| format!("read {file}"))?;
    serde_json::from_slice(&raw).with_context(|| format!("parse {file}"))
}

struct Generator {
    spec: Value,
    reduced: usize,
    opaque: usize,
}

impl Generator {
    fn build(&mut self) -> Result<Vec<Op>> {
        let spec = std::mem::take(&mut self.spec);
        let paths = spec["paths"].as_object().context("the spec has no paths")?;
        let resolver = Resolver { spec: &spec };
        let mut keys: Vec<&String> = paths.keys().collect();
        keys.sort();

        let mut ops = Vec::new();
        let mut ids = Vec::new();
        for path in keys {
            let item = &paths[path];
            for method in METHODS {
                let Some(o) = item.get(method).filter(|o| o.is_object()) else { continue };
                let list: Vec<&Value> = items(&item["parameters"]).chain(items(&o["parameters"])).collect();
                let mut op = Op {
                    name: base_name(o),
                    method: method.to_uppercase(),
                    path: path.clone(),
                    desc: format!("{}{}", scope(path), describe(o)),
                    params: resolver.params(&list),
                    tags: items(&o["tags"]).map(|t| text(Some(t))).collect(),
                    keywords: resolver.keywords(o, &list),
                    ..Op::default()
                };
                if !matches!(method, "get" | "delete") {
                    (op.body, op.body_flat) = self.body(&resolver, o, &op.params);
                }
                ids.push(text(o.get("operationId")));
                ops.push(op);
            }
        }
        unique_names(&mut ops, &ids);
        Ok(ops)
    }

    /// The JSON body schema and whether it can be "flattened" into the arguments.
    fn body(&mut self, resolver: &Resolver, o: &Value, params: &[OpParam]) -> (Map<String, Value>, bool) {
        let content = resolver.deref(&o["requestBody"])["content"].as_object();
        let Some(content) = content.filter(|c| !c.is_empty()) else { return (Map::new(), false) };
        let json_body = content.iter().find(|(kind, _)| kind.contains("json")).map(|(_, v)| &v["schema"]);
        let Some(raw) = json_body.filter(|s| !s.is_null()) else {
            return (object(json!({"description": "non-JSON body (multipart/binary): use api_request"})), false);
        };
        let too_big = |s: &Map<String, Value>| serde_json::to_string(s).is_ok_and(|s| s.len() > MAX_BODY);
        let mut schema = resolver.schema(raw, 0);
        if too_big(&schema) {
            self.reduced += 1;
            schema = resolver.schema(raw, 3);
        }
        if too_big(&schema) {
            self.opaque += 1;
            schema = object(json!({"type": "object", "description": "large object: see the operation documentation"}));
        }
        let flat = schema.get("type").is_some_and(|t| t == "object")
            && schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|props| !params.iter().any(|p| props.contains_key(&p.name)));
        (schema, flat)
    }
}

/// A duplicate or too-long name gets the operationId or a short hash.
fn unique_names(ops: &mut [Op], ids: &[String]) {
    let mut count: HashMap<String, usize> = HashMap::new();
    for op in &*ops {
        *count.entry(op.name.clone()).or_default() += 1;
    }
    let mut seen = HashSet::new();
    for (op, id) in ops.iter_mut().zip(ids) {
        if count[&op.name] > 1 {
            op.name = slug(id);
        }
        if op.name.len() > 60 || seen.contains(&op.name) {
            let mut name = op.name[..op.name.len().min(51)].trim_end_matches('_').to_owned() + "_";
            for b in &Sha1::digest(format!("{}{}", op.method, op.path))[..4] {
                _ = write!(name, "{b:02x}");
            }
            op.name = name;
        }
        seen.insert(op.name.clone());
    }
}

fn base_name(o: &Value) -> String {
    let method = text(o.get("x-fern-sdk-method-name"));
    let mut parts: Vec<String> = match &o["x-fern-sdk-group-name"] {
        Value::String(s) => vec![s.clone()],
        group => items(group).map(|x| text(Some(x))).collect(),
    };
    if method.is_empty() || parts.is_empty() {
        return slug(&text(o.get("operationId")));
    }
    parts.push(method);
    slug(&parts.join("_"))
}

/// snake_case with only a-z, 0-9 and single underscores.
fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut previous = ' ';
    for c in s.chars() {
        let camel = c.is_ascii_uppercase() && (previous.is_ascii_lowercase() || previous.is_ascii_digit());
        if (camel || !c.is_ascii_alphanumeric()) && !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        }
        previous = c;
    }
    out.trim_end_matches('_').to_owned()
}

/// Marks the operation level: the SDK gives account and zone variants the same base name.
fn scope(path: &str) -> &'static str {
    if path.starts_with("/accounts/{account_id}") {
        "[account] "
    } else if path.starts_with("/zones/{zone_id}") {
        "[zone] "
    } else if path.starts_with("/user") {
        "[user] "
    } else {
        ""
    }
}

fn describe(o: &Value) -> String {
    let (summary, description) = (text(o.get("summary")), text(o.get("description")));
    let (summary, description) = (summary.trim(), description.trim());
    if description.is_empty() || description == summary {
        return summary.to_owned();
    }
    cut(&format!("{summary}. {description}"), 400)
}

/// At most `max` characters, the last one an ellipsis when something was cut.
fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    s.chars().take(max - 1).chain(['…']).collect()
}

fn items(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn object(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

struct Resolver<'a> {
    spec: &'a Value,
}

impl<'a> Resolver<'a> {
    /// Follows `$ref`; anything that is not an object becomes null.
    fn deref(&self, mut v: &'a Value) -> &'a Value {
        for _ in 0..10 {
            match v.get("$ref").and_then(Value::as_str) {
                Some(r) => v = self.spec.pointer(r.trim_start_matches('#')).unwrap_or(&NULL),
                None => break,
            }
        }
        if v.is_object() { v } else { &NULL }
    }

    fn params(&self, list: &[&'a Value]) -> Vec<OpParam> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for p in list.iter().map(|p| self.deref(p)) {
            let (place, name) = (text(p.get("in")), text(p.get("name")));
            if !matches!(place.as_str(), "path" | "query")
                || name.is_empty()
                || !seen.insert((place.clone(), name.clone()))
            {
                continue;
            }
            let mut schema = self.schema(&p["schema"], 0);
            let description = text(p.get("description"));
            if !description.is_empty() {
                schema.insert("description".to_owned(), cut(&description, 200).into());
            }
            let required = place == "path" || p["required"] == true;
            out.push(OpParam { name, place, required, schema });
        }
        out
    }

    /// Resolves $ref and allOf and compacts: it drops examples, x-*, read-only fields and shortens descriptions.
    fn schema(&self, v: &'a Value, depth: usize) -> Map<String, Value> {
        let s = self.deref(v);
        let mut out = Map::new();
        let copy = |keys: &[&str], out: &mut Map<String, Value>| {
            for k in keys {
                if let Some(v) = s.get(*k) {
                    out.insert((*k).to_owned(), v.clone());
                }
            }
        };
        if depth >= MAX_DEPTH {
            copy(&["type"], &mut out);
            return out;
        }
        if let Some(all) = s["allOf"].as_array() {
            return self.all_of(all, depth);
        }
        copy(&["type", "format", "default", "minimum", "maximum", "pattern"], &mut out);
        let description = text(s.get("description"));
        if !description.is_empty() {
            out.insert("description".to_owned(), cut(&description, 160).into());
        }
        if s["enum"].as_array().is_some_and(|e| e.len() <= 60) {
            copy(&["enum"], &mut out);
        }
        if let Some(item) = s.get("items") {
            out.insert("items".to_owned(), self.schema(item, depth + 1).into());
        }
        if let Some(fields) = s["properties"].as_object() {
            let props: Map<String, Value> = fields
                .iter()
                .filter(|(_, v)| self.deref(v)["readOnly"] != true)
                .map(|(k, v)| (k.clone(), self.schema(v, depth + 1).into()))
                .collect();
            let required: Vec<Value> =
                items(&s["required"]).filter(|k| props.contains_key(&text(Some(k)))).cloned().collect();
            out.insert("properties".to_owned(), props.into());
            if !required.is_empty() {
                out.insert("required".to_owned(), required.into());
            }
        }
        for key in ["oneOf", "anyOf"] {
            let Some(alternatives) = s[key].as_array() else { continue };
            let schemas: Vec<_> = alternatives.iter().map(|a| self.schema(a, depth)).collect();
            if let Some(merged) = merge_objects(&schemas) {
                for (k, v) in merged {
                    if k == "properties" || !out.contains_key(&k) {
                        out.insert(k, v);
                    }
                }
            } else {
                out.insert(key.to_owned(), schemas.into_iter().take(12).map(Value::Object).collect());
            }
        }
        if s["additionalProperties"].is_object() {
            out.insert("additionalProperties".to_owned(), self.schema(&s["additionalProperties"], depth + 1).into());
        }
        out
    }

    fn all_of(&self, all: &'a [Value], depth: usize) -> Map<String, Value> {
        let mut merged = object(json!({"type": "object"}));
        let mut props = Map::new();
        let mut required = Vec::new();
        for part in all {
            let mut schema = self.schema(part, depth);
            if all.len() == 1 && schema.get("type").is_some_and(|t| t != "object") {
                return schema;
            }
            if let Some(Value::Object(p)) = schema.shift_remove("properties") {
                props.extend(p);
            }
            if let Some(Value::Array(r)) = schema.shift_remove("required") {
                required.extend(r);
            }
            if let Some(d) = schema.shift_remove("description") {
                merged.insert("description".to_owned(), d);
            }
        }
        if !props.is_empty() {
            merged.insert("properties".to_owned(), props.into());
        }
        if !required.is_empty() {
            merged.insert("required".to_owned(), required.into());
        }
        merged
    }

    /// Enum values (including from read-only fields) of the parameters, the body and the 2xx responses:
    /// that is where names the description does not mention live, like the zone setting ids.
    fn keywords(&self, o: &'a Value, params: &[&'a Value]) -> Vec<String> {
        let mut out = Vec::new();
        for p in params {
            self.collect(&self.deref(p)["schema"], 0, &mut out);
        }
        let mut sources = vec![&o["requestBody"]];
        sources.extend(sorted(&o["responses"]).into_iter().filter(|(code, _)| code.starts_with('2')).map(|(_, r)| r));
        for source in sources {
            for (_, content) in sorted(&self.deref(source)["content"]) {
                self.collect(&content["schema"], 0, &mut out);
            }
        }
        out
    }

    fn collect(&self, v: &'a Value, depth: usize, out: &mut Vec<String>) {
        const NOISE: [&str; 9] = ["on", "off", "true", "false", "none", "null", "all", "any", "default"];
        if depth > 8 || out.len() >= MAX_KEYWORDS {
            return;
        }
        let m = self.deref(v);
        for w in items(&m["enum"]).filter_map(Value::as_str) {
            let useful = (3..=40).contains(&w.len()) && !NOISE.contains(&w.to_lowercase().as_str());
            if useful && out.len() < MAX_KEYWORDS && !out.iter().any(|x| x == w) {
                out.push(w.to_owned());
            }
        }
        for (_, field) in sorted(&m["properties"]) {
            self.collect(field, depth + 1, out);
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            items(&m[key]).for_each(|a| self.collect(a, depth + 1, out));
        }
        if let Some(item) = m.get("items") {
            self.collect(item, depth + 1, out);
        }
    }
}

fn sorted(v: &Value) -> Vec<(&String, &Value)> {
    let mut out: Vec<_> = v.as_object().into_iter().flatten().collect();
    out.sort_by_key(|(k, _)| *k);
    out
}

/// Merges alternatives that are all objects into a single object: union of the fields, enums of the same
/// field combined, required = what all of them require. For the model, seeing every possible field (e.g.
/// DNS record types) beats eight variants.
fn merge_objects(alternatives: &[Map<String, Value>]) -> Option<Map<String, Value>> {
    if alternatives.is_empty() {
        return None;
    }
    let mut props: Map<String, Value> = Map::new();
    let mut required: HashMap<String, usize> = HashMap::new();
    for a in alternatives {
        let fields = a.get("properties")?.as_object()?;
        if a.get("type").is_some_and(|t| t != "object") {
            return None;
        }
        for (name, field) in fields {
            let Some(previous) = props.get_mut(name) else {
                props.insert(name.clone(), field.clone());
                continue;
            };
            if let (Some(Value::Array(known)), Some(new)) = (previous.get_mut("enum"), field["enum"].as_array()) {
                for v in new {
                    if !known.contains(v) {
                        known.push(v.clone());
                    }
                }
            }
        }
        for r in a.get("required").into_iter().flat_map(items) {
            *required.entry(text(Some(r))).or_default() += 1;
        }
    }
    let mut out = object(json!({"type": "object", "properties": props}));
    let mut required: Vec<String> =
        required.into_iter().filter(|(_, n)| *n == alternatives.len()).map(|(name, _)| name).collect();
    required.sort();
    if !required.is_empty() {
        out.insert("required".to_owned(), required.into());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_snake_case() {
        for (given, want) in [("getZoneDNS", "get_zone_dns"), ("a--b__C.d-", "a_b_c_d"), ("r2V2Get", "r2_v2_get")] {
            assert_eq!(slug(given), want);
        }
    }

    #[test]
    fn a_small_spec_becomes_operations() {
        let spec = json!({
            "paths": {"/zones/{zone_id}/things": {
                "parameters": [{"in": "path", "name": "zone_id", "schema": {"type": "string"}}],
                "get": {"operationId": "listThings", "summary": "List things"},
                "post": {
                    "operationId": "listThings",
                    "requestBody": {"content": {"application/json": {"schema": {"oneOf": [
                        {"$ref": "#/components/schemas/a"},
                        {"type": "object", "properties": {"kind": {"enum": ["two"]}}, "required": ["kind"]},
                    ]}}}},
                },
            }},
            "components": {"schemas": {"a": {
                "type": "object",
                "properties": {"kind": {"enum": ["one"]}, "id": {"readOnly": true}},
                "required": ["kind", "id"],
            }}},
        });
        let ops = Generator { spec, reduced: 0, opaque: 0 }.build().unwrap();
        assert_eq!(ops[0].name, "list_things");
        assert!(ops[1].name.starts_with("list_things_"), "duplicate kept: {}", ops[1].name);
        assert_eq!(ops[0].desc, "[zone] List things");
        assert!(ops[1].body_flat);
        assert_eq!(ops[1].body["properties"], json!({"kind": {"enum": ["one", "two"]}}));
        assert_eq!(ops[1].body["required"], json!(["kind"]));
        assert_eq!(ops[1].keywords, ["one", "two"]);
    }
}
