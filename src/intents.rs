//! Portuguese glossary and intent guides.

use std::collections::HashSet;

use crate::find::{stem, tokens};

/// Common Portuguese terms in Cloudflare vocabulary. The expanded query ("bloquear país" →
/// "bloquear país block country") feeds the keyword search, because the spec descriptions are in English.
const GLOSSARY: &[(&str, &str)] = &[
    ("redirecionar", "redirect"),
    ("redirecionamento", "redirect"),
    ("redirecione", "redirect"),
    ("redireciona", "redirect"),
    ("cabeçalho", "header"),
    ("cabecalho", "header"),
    ("cabeçalhos", "headers"),
    ("bloquear", "block"),
    ("bloqueio", "block"),
    ("barrar", "block"),
    ("país", "country"),
    ("pais", "country"),
    ("países", "country"),
    ("túnel", "tunnel"),
    ("tunel", "tunnel"),
    ("túneis", "tunnels"),
    ("tuneis", "tunnels"),
    ("registro", "record"),
    ("registros", "records"),
    ("certificado", "certificate"),
    ("certificados", "certificates"),
    ("origem", "origin"),
    ("servidor", "origin server"),
    ("domínio", "domain zone"),
    ("dominio", "domain zone"),
    ("domínios", "domains zones"),
    ("subdomínio", "subdomain"),
    ("subdominio", "subdomain"),
    ("apontar", "point dns record"),
    ("regra", "rule"),
    ("regras", "rules"),
    ("visitas", "visits"),
    ("visitantes", "visits"),
    ("acessos", "visits"),
    ("tráfego", "traffic"),
    ("trafego", "traffic"),
    ("requisições", "requests"),
    ("requisicoes", "requests"),
    ("limitar", "limit rate"),
    ("fila", "queue waiting room"),
    ("espera", "waiting"),
    ("limpar", "purge clear"),
    ("apagar", "delete"),
    ("excluir", "delete"),
    ("remover", "delete"),
    ("criar", "create"),
    ("adicionar", "add create"),
    ("novo", "new create"),
    ("listar", "list"),
    ("mudar", "edit update"),
    ("alterar", "edit update"),
    ("editar", "edit"),
    ("segredo", "secret"),
    ("secreta", "secret"),
    ("secreto", "secret"),
    ("variável", "variable"),
    ("variavel", "variable"),
    ("chave", "key"),
    ("arquivo", "file"),
    ("arquivos", "files"),
    ("cachear", "cache"),
    ("proteger", "protect"),
    ("entrar", "access login"),
    ("login", "access login"),
    ("encaminhar", "forward routing"),
    ("e-mail", "email"),
    ("emails", "email"),
    ("pausar", "pause"),
    ("captcha", "turnstile challenge visitor"),
    ("reescrever", "rewrite transform"),
    ("consulta", "query"),
    ("implantação", "deployment"),
    ("deploys", "deployments"),
    ("deploy", "deployment"),
    ("saúde", "health"),
    ("zona", "zone"),
    ("conta", "account"),
    ("forçar", "force always"),
    ("forcar", "force always"),
    ("sempre", "always"),
    ("próprio", "custom"),
    ("proprio", "custom"),
    ("customizado", "custom"),
    ("personalizado", "custom"),
    ("guardar", "storage"),
    ("publicar", "publish expose hostname"),
    ("lotar", "capacity"),
    ("robô", "bot"),
    ("robo", "bot"),
    ("robôs", "bot"),
    ("site", "zone"),
    ("sala", "room"),
    ("senha", "password access login"),
    ("painel", "dashboard"),
];

pub(crate) fn expand_query(query: &str) -> String {
    let mut out = query.to_owned();
    for t in tokens(query) {
        if let Some((_, en)) = GLOSSARY.iter().find(|(pt, _)| *pt == t) {
            out.push(' ');
            out.push_str(en);
        }
    }
    out
}

/// Ties an intent to operations and a usage tip. It exists for the cases where Cloudflare solves the
/// task with a generic mechanism (ruleset, list, GraphQL) whose description does not mention the task.
pub(crate) struct Guide {
    /// Fires if ALL terms of some group appear in the expanded query.
    when: &'static [&'static [&'static str]],
    pub ops: &'static [&'static str],
    pub tip: &'static str,
}

const GUIDES: &[Guide] = &[
    Guide {
        when: &[&["redirect"]],
        ops: &[
            "rulesets_zone_entrypoint_update",
            "rulesets_zone_rules_create",
            "rules_lists_items_create",
            "page_rules_create",
        ],
        tip: r#"Redirecting a domain/URL: Single Redirect = rule in the zone's "http_request_dynamic_redirect" phase (rulesets_zone_entrypoint_get to read, rulesets_zone_entrypoint_update or rulesets_zone_rules_create to write), action "redirect", action_parameters.from_value {target_url:{expression:'concat("https://target.com", http.request.uri.path)'}, status_code:301, preserve_query_string:true}. Many fixed redirects: Bulk Redirects = list of kind "redirect" (rules_lists_create, rules_lists_items_create) + rule in the account's "http_request_redirect" phase."#,
    },
    Guide {
        when: &[
            &["waf"],
            &["firewall", "rule"],
            &["block", "country"],
            &["block", "ip"],
            &["block", "bot"],
            &["block", "request"],
            &["block", "traffic"],
            &["challenge", "visitor"],
            &["protect", "attack"],
        ],
        ops: &[
            "rulesets_zone_entrypoint_update",
            "rulesets_zone_rules_create",
            "rulesets_zone_entrypoint_get",
            "firewall_access_rules_create",
        ],
        tip: r#"Blocking/challenging traffic: WAF custom rule in the zone's "http_request_firewall_custom" phase (rulesets_zone_entrypoint_get, then rulesets_zone_rules_create on the ruleset id or rulesets_zone_entrypoint_update with the full list). Example expression: (ip.src.country in {"CN" "RU"}) or (http.request.uri.path eq "/login" and not ip.src in {1.2.3.4}); action "block" or "managed_challenge". Simple blocking by IP, range, ASN or country also works via firewall_access_rules_create (mode block)."#,
    },
    Guide {
        when: &[&["rate", "limit"], &["rate", "limiting"]],
        ops: &["rulesets_zone_entrypoint_update", "rulesets_zone_rules_create", "rate_limits_create"],
        tip: r#"Current rate limiting = rule in the zone's "http_ratelimit" phase (rulesets_zone_rules_create / rulesets_zone_entrypoint_update) with ratelimit {characteristics:["ip.src","cf.colo.id"], period:60, requests_per_period:100, mitigation_timeout:600}. rate_limits_* is the legacy API."#,
    },
    Guide {
        when: &[&["header"], &["headers"], &["rewrite"], &["transform"]],
        ops: &[
            "rulesets_zone_entrypoint_update",
            "rulesets_zone_rules_create",
            "managed_transforms_update",
            "url_normalization_update",
        ],
        tip: r#"Transform Rules = ruleset rules on the zone: response header in the "http_response_headers_transform" phase, request header in "http_request_late_transform", URL rewrite in "http_request_transform" (action "rewrite", action_parameters.uri.path / headers). managed_transforms_update turns on the prebuilt transforms."#,
    },
    Guide {
        when: &[&["cache", "rule"], &["cache", "rules"], &["cache", "bypass"]],
        ops: &["rulesets_zone_entrypoint_update", "rulesets_zone_rules_create", "page_rules_create"],
        tip: r#"Cache Rules = rules in the zone's "http_request_cache_settings" phase, action "set_cache_settings", e.g. action_parameters {cache:false} to skip caching /api/*."#,
    },
    Guide {
        when: &[
            &["purge", "cache"],
            &["purge", "everything"],
            &["purge", "file"],
            &["cache", "file"],
            &["cache", "delete"],
            &["cache", "clear"],
        ],
        ops: &["cache_purge"],
        tip: r#"Purging the zone cache: cache_purge with files:[URLs], prefixes, hosts, tags or purge_everything:true."#,
    },
    Guide {
        when: &[&["analytics"], &["traffic", "stats"], &["visits"], &["page", "views"], &["bandwidth"]],
        ops: &["analytics_dashboard_get"],
        tip: r#"Zone traffic comes from the GraphQL API (analytics_dashboard_get is the legacy REST one). Use api_request {method:"POST", path:"/graphql", body:{query:"{viewer{zones(filter:{zoneTag:\"<zone_id>\"}){httpRequests1dGroups(limit:7, filter:{date_geq:\"2026-01-01\"}){dimensions{date} sum{requests pageViews bytes threats} uniq{uniques}}}}}"}}; for hourly data use httpRequests1hGroups with datetime_geq."#,
    },
    Guide {
        when: &[
            &["ssl", "mode"],
            &["ssl", "strict"],
            &["ssl", "flexible"],
            &["always", "https"],
            &["force", "https"],
            &["tls", "version"],
        ],
        ops: &["zones_settings_edit", "zones_settings_get"],
        tip: r#"Zone settings: zones_settings_edit with setting_id "ssl" and value "off"|"flexible"|"full"|"strict"; "always_use_https" value "on"; "min_tls_version" "1.2"."#,
    },
    Guide {
        when: &[&["dns", "record"], &["cname"]],
        ops: &["dns_records_create", "dns_records_edit", "dns_records_list"],
        tip: r#"DNS: dns_records_list (name.exact filter) to find the id, dns_records_create / dns_records_edit to write; proxied:true routes through Cloudflare."#,
    },
    Guide {
        when: &[&["tunnel", "publish"], &["tunnel", "service"], &["tunnel", "hostname"], &["tunnel", "expose"]],
        ops: &["tunnels_config_get", "tunnels_config_update"],
        tip: r#"Publishing a hostname on a tunnel: prefer the tunnel_route_add tool (inserts it where no earlier rule shadows it and creates the CNAME). tunnels_config_update replaces the whole config."#,
    },
    Guide {
        when: &[
            &["access", "application"],
            &["access", "app"],
            &["access", "policy"],
            &["access", "login"],
            &["zero", "trust", "access"],
        ],
        ops: &[
            "zero_trust_access_applications_create",
            "zero_trust_access_policies_list",
            "zero_trust_access_applications_list",
        ],
        tip: r#"Cloudflare Access: zero_trust_access_applications_create {type:"self_hosted", domain, name, policies:[{id, precedence}]}; reusable policies in zero_trust_access_policies_list."#,
    },
    Guide {
        when: &[&["new", "domain"], &["new", "zone"], &["add", "domain", "account"], &["onboard", "domain"]],
        ops: &["zones_create"],
        tip: r#"New domain: zones_create {name, account:{id}, type:"full"}; then switch the nameservers at the registrar."#,
    },
    Guide {
        when: &[&["pause", "zone"], &["pause", "domain"], &["pause", "cloudflare"]],
        ops: &["zones_edit"],
        tip: r#"Pausing Cloudflare on a domain: zones_edit {paused:true}."#,
    },
    Guide {
        when: &[&["email", "forward"], &["email", "routing"], &["email", "rules"]],
        ops: &["email_routing_rules_create", "email_routing_addresses_create", "email_routing_rules_list"],
        tip: r#"Email Routing: the destination must be verified (email_routing_addresses_create, at account level); then email_routing_rules_create {matchers:[{type:"literal", field:"to", value:"me@example.com"}], actions:[{type:"forward", value:["inbox@example.net"]}]}."#,
    },
    Guide { when: &[&["waiting", "room"], &["queue", "capacity"]], ops: &["waiting_rooms_create"], tip: r#""# },
    Guide {
        when: &[&["health", "check"], &["healthcheck"], &["healthchecks"]],
        ops: &["healthchecks_create", "healthchecks_list"],
        tip: r#""#,
    },
    Guide {
        when: &[&["api", "token"]],
        ops: &["user_tokens_create", "accounts_tokens_create"],
        tip: r#"Tokens: user_tokens_create (user token) or accounts_tokens_create (account token); permissions in accounts_tokens_permission_groups_list."#,
    },
];

/// The guides whose intent appears in the (already expanded) query.
pub(crate) fn match_guides(expanded: &str) -> Vec<&'static Guide> {
    let words = tokens(expanded);
    let have: HashSet<&str> = words.iter().flat_map(|t| [t.as_str(), stem(t)]).collect();
    GUIDES.iter().filter(|g| g.when.iter().any(|group| group.iter().all(|t| have.contains(t)))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::find::looks_portuguese;

    #[test]
    fn guides_fire_only_for_their_intent() {
        let cases: &[(&str, &[&str])] = &[
            ("Access application protect subdomain login", &["zero_trust_access_applications_create"]),
            ("block traffic from a country", &["rulesets_zone_entrypoint_update"]),
            ("create DNS record in zone", &["dns_records_create"]),
            ("create Access service token", &[]),
            ("rate limit the login form", &["rulesets_zone_entrypoint_update"]),
            ("https redirect for www", &["rulesets_zone_entrypoint_update"]),
            ("Workers KV namespace create", &[]),
            ("purge cache files", &["cache_purge"]),
            ("pages project build health", &[]),
            // Portuguese goes through the glossary
            ("bloquear tráfego de um país", &["rulesets_zone_entrypoint_update"]),
            ("ver quantas visitas o site teve", &["analytics_dashboard_get"]),
            ("proteger um site com login", &["zero_trust_access_applications_create"]),
        ];
        for (query, want) in cases {
            let expanded = if looks_portuguese(query) { expand_query(query) } else { (*query).to_owned() };
            let got: Vec<&str> = match_guides(&expanded).iter().map(|g| g.ops[0]).collect();
            assert_eq!(got, *want, "{query}");
        }
    }
}
