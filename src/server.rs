//! The MCP server: one tool per operation, plus `find`, `call`, `api_request` and the tunnel routes.

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, JsonObject, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler};
use serde_json::{Value, json};

use crate::client::{Args, Client, pretty, render, text, to_query};
use crate::find::{Index, looks_portuguese};

/// Sent on initialize: the map the model reads before choosing a tool.
pub const INSTRUCTIONS: &str = include_str!("instructions.md");

#[derive(Clone)]
pub struct Server {
    client: Arc<Client>,
    index: Arc<Index>,
    tools: Arc<[Tool]>,
}

impl Server {
    pub fn new(client: Client, index: Arc<Index>) -> Self {
        let mut tools: Vec<Tool> = index
            .ops
            .iter()
            .map(|op| tool(op.name.clone(), &op.desc, op.schema(), op.method == "GET", op.method == "DELETE"))
            .chain(own_tools())
            .collect();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        Self { client: Arc::new(client), index, tools: tools.into() }
    }

    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }

    /// Runs a tool; `None` when it does not exist.
    async fn run(&self, name: &str, args: Args) -> Option<Result<String>> {
        Some(match name {
            "find" => self.find(&args).await,
            "call" => self.call(args).await,
            "api_request" => self.api_request(&args).await,
            "tunnel_route_add" => self.client.route_add(&args).await,
            "tunnel_route_remove" => self.client.route_remove(&args).await,
            _ => self.client.call_op(self.index.op(name)?, args).await.map(render),
        })
    }

    async fn find(&self, args: &Args) -> Result<String> {
        let query = text(args.get("query"));
        let query = query.trim();
        if query.is_empty() {
            bail!("query is required");
        }
        let limit = match args.get("limit").and_then(Value::as_f64) {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // between 1 and 15
            Some(n) if n >= 1.0 => n.min(15.0) as usize,
            _ => 5,
        };
        let found = self.index.search(query, limit).await?;
        let mut tips = found.tips;
        if looks_portuguese(query) {
            // Measured: rewriting the request in English with Cloudflare terms raises the top-5 hit
            // rate from ~70% to ~95% (tests/data/eval_*).
            tips.insert(0, "Search works much better in English with Cloudflare terms: if the operations below do not fit, call find again with the request rewritten (e.g. \"WAF custom rule block country\", \"DNS records update proxied\").");
        }
        let operations: Vec<Value> = found
            .ops
            .iter()
            .map(|&i| &self.index.ops[i])
            .map(|op| {
                json!({
                    "name": op.name, "method": op.method, "path": op.path, "description": op.desc,
                    "arguments_schema": op.schema(),
                })
            })
            .collect();
        let mut out = json!({"search": found.mode, "operations": operations});
        if !tips.is_empty() {
            out["tips"] = json!(tips);
        }
        Ok(pretty(&out))
    }

    async fn call(&self, mut args: Args) -> Result<String> {
        let name = text(args.get("name"));
        // The client may send the name with a prefix added by a gateway.
        let bare = name.strip_prefix("cloudflare_").unwrap_or(&name);
        let op = self.index.op(&name).or_else(|| self.index.op(bare));
        let op = op.ok_or_else(|| anyhow!("operation {bare:?} does not exist: use find to look up the name"))?;
        let op_args = match args.get_mut("arguments").map(Value::take) {
            Some(Value::Object(a)) => a,
            _ => Args::new(),
        };
        self.client.call_op(op, op_args).await.map(render)
    }

    async fn api_request(&self, args: &Args) -> Result<String> {
        let path = self.client.resolve_path(&text(args.get("path")), args).await?;
        let query = args.get("query").and_then(Value::as_object).map(to_query).unwrap_or_default();
        let body = args.get("body").filter(|b| !b.is_null());
        self.client.send(&text(args.get("method")).to_uppercase(), &path, &query, body).await.map(render)
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("cloudflare-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    /// Everything in one page: some gateways list tools in a single call and do not follow the cursor.
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools.to_vec()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let result = match self.run(&request.name, request.arguments.unwrap_or_default()).await {
            None => return Err(ErrorData::invalid_params(format!("unknown tool {:?}", request.name), None)),
            Some(Ok(text)) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Some(Err(e)) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        };
        Ok(result.into())
    }
}

fn tool(name: String, description: &str, schema: JsonObject, read_only: bool, destructive: bool) -> Tool {
    Tool::new(name, description.to_owned(), schema).with_annotations(ToolAnnotations::from_raw(
        None,
        Some(read_only),
        Some(destructive),
        Some(false),
        None,
    ))
}

fn own_tools() -> [Tool; 5] {
    let own = |name: &str, description: &str, schema: Value, read_only, destructive| {
        let Value::Object(schema) = schema else { unreachable!("the schemas below are objects") };
        tool(name.to_owned(), description, schema, read_only, destructive)
    };
    let account = json!({"type": "string", "description": "Account id; omit to use the default account"});
    let tunnel = json!({"type": "string", "description": "Tunnel name or id"});
    [
        own(
            "find",
            "Searches the ~3,780 Cloudflare API operations for the ones that fit a task. ALWAYS write query in English using Cloudflare product terms, even if the user asked in another language (ex.: \"purge cache files\", \"Single Redirects rule\", \"WAF custom rules zone entrypoint\", \"IP access rules\", \"origin CA certificate\", \"Email Routing catch-all\", \"R2 bucket custom domain\"): accuracy drops a lot with Portuguese. If the result does not fit, rephrase with other terms. Returns name, description and the arguments schema; run the chosen one with call. Use when no visible tool solves the task.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "The task in English, with Cloudflare terms (translate the user request)"},
                    "limit": {"type": "integer", "description": "How many operations to return (default 5, max 15)"},
                },
                "required": ["query"],
            }),
            true,
            false,
        ),
        own(
            "call",
            "Runs a Cloudflare API operation by the name find returned, with the arguments from its arguments_schema. zone_id accepts the domain name, tunnel_id the tunnel name, and account_id is optional. May change production: confirm before deleting.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Operation name (e.g. email_routing_rules_create)"},
                    "arguments": {"type": "object", "description": "Arguments per the arguments_schema returned by find"},
                },
                "required": ["name"],
            }),
            false,
            true,
        ),
        own(
            "api_request",
            "Free-form Cloudflare API v4 call, for what the operation tools cannot do: non-JSON bodies (Worker script uploads), the GraphQL analytics API (POST /graphql) or endpoints newer than the catalog. path starts with /, without /client/v4 (e.g. /zones/{zone}/email/routing/rules). {zone}, {account} and {tunnel} in the path are resolved from zone, account_id and tunnel.",
            json!({
                "type": "object",
                "properties": {
                    "method": {"type": "string", "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"]},
                    "path": {"type": "string", "description": "API v4 path"},
                    "query": {"type": "object", "description": "Query parameters"},
                    "body": {"description": "JSON body"},
                    "zone": {"type": "string", "description": "Used by {zone} in the path"},
                    "account_id": {"type": "string", "description": "Used by {account} in the path"},
                    "tunnel": {"type": "string", "description": "Used by {tunnel} in the path"},
                },
                "required": ["method", "path"],
            }),
            false,
            true,
        ),
        own(
            "tunnel_route_add",
            "Publishes a hostname on a tunnel: inserts the ingress rule before the first rule that would shadow it, or before the catch-all (or replaces the one with the same hostname/path, moving it up if an earlier rule shadows it) and, with create_dns=true, creates the proxied CNAME to <tunnel>.cfargotunnel.com. Only for tunnels with a remote config.",
            json!({
                "type": "object",
                "properties": {
                    "account_id": account,
                    "tunnel": tunnel,
                    "hostname": {"type": "string", "description": "Public hostname (e.g. app.example.com)"},
                    "service": {"type": "string", "description": "Target (e.g. http://app:8080, http://localhost:3000, ssh://localhost:22, http_status:404)"},
                    "path": {"type": "string", "description": "Optional path regex"},
                    "origin_request": {"type": "object", "description": "Rule originRequest (e.g. {\"noTLSVerify\":true})"},
                    "create_dns": {"type": "boolean", "description": "Create the hostname CNAME to the tunnel (default true)"},
                },
                "required": ["tunnel", "hostname", "service"],
                "additionalProperties": false,
            }),
            false,
            false,
        ),
        own(
            "tunnel_route_remove",
            "Removes a hostname's ingress rule from the tunnel. Does not delete the CNAME (use dns_records_list + dns_records_delete). Destructive.",
            json!({
                "type": "object",
                "properties": {
                    "account_id": account,
                    "tunnel": tunnel,
                    "hostname": {"type": "string", "description": "Rule hostname"},
                    "path": {"type": "string", "description": "Rule path, if any"},
                },
                "required": ["tunnel", "hostname"],
                "additionalProperties": false,
            }),
            false,
            true,
        ),
    ]
}
