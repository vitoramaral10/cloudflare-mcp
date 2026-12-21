Cloudflare API v4 tools: one per operation of the official specification, named after the SDK (dns_records_list, tunnels_config_update, zero_trust_access_applications_create…).
- zone_id accepts the zone name (e.g. "example.com") or the id; tunnel_id and tunnel accept a name or an id; account_id is optional (uses the default account).
- If the right tool is not in view, use find (search by meaning across all operations) and then call with the name it returns.
- For operations with a body, the body fields go as top-level arguments, or inside "body" when the schema says so.
- To publish a service on a tunnel use tunnel_route_add (inserts it where no earlier rule shadows it and can create the CNAME); to remove it, tunnel_route_remove.
- Listings paginate with page/per_page; the response carries result_info.
- Anything without a dedicated tool goes through api_request, with the API v4 path (e.g. "/zones/{zone}/email/routing/rules", with zone="example.com").
- Tools marked as destructive change production: confirm with the user before deleting.