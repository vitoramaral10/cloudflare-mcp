# Changelog

Notable changes, newest first. The format follows [Keep a Changelog](https://keepachangelog.com),
and versions follow [Semantic Versioning](https://semver.org).

## [0.8.0] - 2026-12-21

### Changed
- The server and the catalog generator are now written in Rust. Tools, schemas, search results and the
  vector cache file are the same, so an upgrade does not recompute the index. The Go module is gone:
  it can no longer be installed with the Go tool, and `GOMEMLIMIT` has no effect.
- MCP requests are stateless: there is no session, and a restart does not disconnect clients.
- Memory with semantic search is about half: 150 MiB at the peak with cached vectors, down from about 300 MB in 0.7.0.
- The image is based on `distroless/cc` instead of `distroless/static`.

### Fixed
- A large integer (1,000,000 or more) in a path or query parameter is sent as an integer. It went out in
  scientific notation (`1e+06`).
- A JSON answer without Cloudflare's `success` field, such as every GraphQL one, is returned as it came. It
  was reported as an error (`Cloudflare HTTP 200:`) and the data was lost.
- `.` and `..` are refused as path parameters: they could take the call to another endpoint.
- A rate limit (429) or server error (5xx) from the embedding server retries that batch, up to 8
  times with a growing pause (2 s up to 1 min), instead of throwing away every vector of the build
  and starting over minutes later. Behind a paid API that answers 429 now and then, the index of
  22,000 texts never finished.
- `tunnel_route_add` and `tunnel_route_remove` no longer drop each other's rules when called at the same
  time: the read, change and write of the tunnel config now run as one step.
- `tunnel_route_add` puts the rule before the first rule that would shadow it (the same hostname without a
  path, or a wildcard), instead of always before the catch-all, where it never received traffic. Replacing a rule that an
  earlier rule already shadows moves it up too.

## [0.7.0] - 2026-11-07

First public release.

### Added
- One MCP tool per Cloudflare API v4 operation (3,777), generated from Cloudflare's OpenAPI schema
  by `cloudflare-mcp-catalog` and embedded in the binary, named like the official SDKs and marked
  `[zone]`, `[account]` or `[user]`.
- Name resolution: `zone_id` accepts a zone name, `tunnel_id` a tunnel name, and `account_id`
  defaults to `CLOUDFLARE_ACCOUNT_ID` or the only account the token sees.
- `find` and `call`: search every operation for a task and run the one picked. Hybrid ranking
  (bge-m3 embeddings from any OpenAI-compatible server, plus keywords), fused with RRF; intent
  guides with usage tips for redirects, WAF, rate limiting, transform and cache rules, analytics,
  SSL, DNS, tunnels, Access and Email Routing; a tip asking for an English query when the query
  looks Portuguese.
- Portuguese search: an LLM-written description and five user-style requests per operation, each
  request with its own vector (22,662 vectors).
- Vector cache in `CACHE_DIR`, keyed by the catalog and the model name; precomputed vectors are
  attached to each release.
- `tunnel_route_add` and `tunnel_route_remove`: publish and remove a hostname on a Cloudflare
  Tunnel in one call, including the proxied CNAME.
- `api_request` for raw API v4 calls.
- Optional bearer authentication (`MCP_BEARER`), read-only and destructive hints on every tool.
- Search evaluation sets and `TestFindEval`.
- Documentation site, Docker images for `linux/amd64` and `linux/arm64`.

[0.8.0]: https://github.com/vitoramaral10/cloudflare-mcp/releases/tag/v0.8.0
[0.7.0]: https://github.com/vitoramaral10/cloudflare-mcp/releases/tag/v0.7.0
