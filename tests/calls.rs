//! Calls the tools through a real MCP client and checks the requests that reach a fake Cloudflare and the
//! text that comes back. `data/calls.json` was first recorded from the Go version (up to 0.7.x).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use cloudflare_mcp::client::Client;
use cloudflare_mcp::find::Index;
use cloudflare_mcp::server::{INSTRUCTIONS, Server};
use cloudflare_mcp::{catalog, http};
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};

/// Sorted keys and one form per number, so only the content is compared.
fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let sorted: BTreeMap<_, _> = m.iter().collect();
            let fields: Vec<String> = sorted.iter().map(|(k, v)| format!("{}:{}", json!(k), canonical(v))).collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canonical).collect::<Vec<_>>().join(",")),
        Value::Number(n) => n.as_f64().map_or(n.to_string(), |f| f.to_string()),
        _ => v.to_string(),
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

type Log = Arc<Mutex<Vec<Value>>>;

/// The fake Cloudflare: canned responses, and a log of what it was asked.
async fn cloudflare(State((responses, log)): State<(Arc<Value>, Log)>, req: Request) -> (StatusCode, String) {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let header = |name: &str| parts.headers.get(name).map_or("", |v| v.to_str().unwrap()).to_owned();
    let raw_query = parts.uri.query().unwrap_or_default();
    let mut query: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in raw_query.split('&').filter_map(|p| p.split_once('=')) {
        let plain = |s| percent_encoding::percent_decode_str(s).decode_utf8().unwrap().into_owned();
        query.entry(plain(k)).or_default().push(plain(v));
    }
    log.lock().unwrap().push(json!({
        "method": parts.method.as_str(), "path": parts.uri.path(), "query": query,
        "body": serde_json::from_slice::<Value>(&body).unwrap_or_default(),
        "auth": header("authorization"), "type": header("content-type"),
    }));
    let route = format!("{} {}", parts.method, parts.uri.path());
    let canned = responses.get(format!("{route}?{raw_query}")).or_else(|| responses.get(&route));
    let ok = json!({"status": 200, "json": {"success": true, "result": {"ok": true}}});
    let canned = canned.unwrap_or(&ok);
    let status = StatusCode::from_u16(canned["status"].as_u64().unwrap().try_into().unwrap()).unwrap();
    (status, canned["raw"].as_str().map_or_else(|| canned["json"].to_string(), str::to_owned))
}

#[tokio::test]
async fn tools_send_the_expected_requests() {
    let mut data: Value = serde_json::from_str(include_str!("data/calls.json")).unwrap();
    let log = Log::default();
    let responses = Arc::new(data["responses"].take());
    let api = serve(Router::new().fallback(cloudflare).with_state((responses, log.clone()))).await;

    let index = Index::new(catalog::load().unwrap(), "", "", None).unwrap();
    let operations = index.ops.len();
    let server = Server::new(Client::new(&api, "tok", "").unwrap(), Arc::new(index));
    let mcp = serve(http::router(server, "secret", true)).await;
    let status = reqwest::Client::new().post(format!("{mcp}/mcp")).send().await.unwrap().status();
    assert_eq!(status, 401, "no bearer");
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string();
    let request = reqwest::Client::new().post(format!("{mcp}/mcp")).bearer_auth("secret").body(ping);
    let status =
        request.header("Content-Type", "application/json").header("Accept", "*/*").send().await.unwrap().status();
    assert_eq!(status, 200, "a wildcard Accept");
    let config = StreamableHttpClientTransportConfig::with_uri(format!("{mcp}/mcp")).auth_header("secret");
    let client = ().serve(StreamableHttpClientTransport::from_config(config)).await.unwrap();
    assert_eq!(client.peer_info().unwrap().instructions.as_deref(), Some(INSTRUCTIONS));

    let page = client.list_tools(None).await.unwrap();
    assert!(page.next_cursor.is_none(), "every tool fits in one page");
    assert_eq!(page.tools.len(), operations + 5);

    let unknown = client.call_tool(CallToolRequestParams::new("nope")).await;
    assert!(unknown.is_err(), "an unknown tool is a protocol error");

    for call in data["calls"].as_array().unwrap() {
        log.lock().unwrap().clear();
        let name = call["tool"].as_str().unwrap().to_owned();
        let params = CallToolRequestParams::new(name).with_arguments(call["args"].as_object().unwrap().clone());
        let got = client.call_tool(params).await.unwrap();
        let text = got.content[0].as_text().unwrap().text.clone();
        let got = json!({
            "requests": *log.lock().unwrap(),
            "text": serde_json::from_str(&text).unwrap_or(Value::String(text)),
            "is_error": got.is_error.unwrap_or(false),
        });
        for (what, got) in got.as_object().unwrap() {
            assert_eq!(canonical(got), canonical(&call[what]), "{} {}: {what}", call["tool"], call["args"]);
        }
    }
}
