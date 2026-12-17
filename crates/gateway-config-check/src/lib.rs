//! Checks an agentgateway configuration file for settings that would weaken the project's checks.
//!
//! Model sign-in cannot be strict, because it applies to every request and a caller signs
//! in with either an access token or an API key: a strict `jwtAuth` would refuse every API key,
//! and a strict `apiKey` every token. So both run in optional mode, each reading its own header,
//! and refuse a credential they cannot verify; the companion service's gateway check is what
//! refuses a request with no credential (or with both). So the configuration is only safe if that
//! check and the check before every model server are always there, always refuse a request when
//! the companion service cannot answer, and never answer from a cache. This crate refuses a file
//! that breaks any of these rules:
//!
//! - every model gateway has `jwtAuth` in `optional` mode reading the default `Authorization: Bearer`
//!   header, any `apiKey` is in `optional` mode reading only its own header (not
//!   `Authorization`), and every model gateway has an `extAuthz` gateway check with a request timeout
//!   whose context is exactly `{check: gateway}`;
//! - every server of every `ai` backend has its own `extAuthz` server check with a request timeout
//!   whose context is exactly `{server: <label>}`, so the companion service applies budgets to it;
//! - every `extAuthz` sends the caller's identity exactly as agentgateway verified it (the
//!   token's claims, that token's type header, the API key) and no metadata besides the model;
//! - every `extAuthz`, anywhere in the file, calls the companion service's check address (by
//!   default `companion:9000`, the address in the example configuration);
//! - the request body size limit, `frontendPolicies.http.maxBufferSize`, is written out, and the
//!   gateway check's model entry is exactly the expression that marks a body over it, so such a
//!   body is refused with 413;
//! - every server check's model entry is agentgateway's own reading of the model
//!   (`llm.requestModel`, or the KServe path), never the routed model header;
//! - checks refuse requests on failure (`deny` for models, `failClosed` for MCP);
//! - no `extAuthz` has a `cache`, which would skip both the decision and the audit record;
//! - the admin interface, which has no sign-in, listens on a loopback address only;
//! - model listeners have no MCP or A2A settings, and no backend other than `ai` servers and the companion service's
//!   own HTTP routes (a plain `host` backend on the host name of the companion service's check
//!   address): so no dynamic backend (whose target is read from the request), no backend that
//!   serves agentgateway's admin interface (`internal`), and no `requestMirror`, which sends a copy
//!   of each request to a backend with no server check;
//! - the dedicated MCP listener requires strict sign-in and a remote companion hook.
//!   Never use agentgateway's own MCP access rules
//!   (`mcpAuthorization`, or an `mcpGuardrails` processor of any kind but `remote`): Cedar, asked
//!   by the companion service, is the only place MCP access is decided;
//! - no logging, tracing, or metrics expression reads MCP tool arguments or results (see
//!   [`MCP_NAMES`] for what such an expression may read, and never the request or response
//!   body);
//! - no `backendAuth.passthrough`, which forwards the caller's own token; a stored key
//!   (`backendAuth.key`, `credentials[].key`) is a file mounted from the secret store, never
//!   written here or computed from the request, and an MCP server sent one is reached over
//!   verified HTTPS;
//! - no environment references (`$NAME`), which agentgateway replaces before reading the file,
//!   so this check could not know what they become;
//! - every gateway serves HTTP on its own port, with no `listeners` (whose routes and sign-in
//!   settings this check does not read) and no TCP or TLS protocol (which carries TCP routes
//!   that no check sees);
//! - nothing the check cannot read with certainty: one YAML document, no merge keys (`<<`), and
//!   only the top-level sections it knows.
//!
//! Given our price list, [`check_prices`] also refuses a file whose prices
//! (`config.modelCatalog`) are not exactly the price list's token prices (see [`prices`]).
//!
//! [`approved`] writes the file the check passed, byte for byte, where agentgateway reads it, so
//! agentgateway never loads a file the check has not seen (the Compose stack does this).
//!
//! Each problem names the setting by its path in the file, such as
//! `gateways.default.extAuthz.conditional[0].failureMode`, and never repeats the value written there.
//!
//! It deliberately does not run `agentgateway --validate-only`: that also refuses the usual
//! `$schema` editor comment, and it reads secret files and fetches signing keys over the network,
//! so it cannot run before the identity provider is up.

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use yaml_rust2::{Yaml, YamlLoader};

pub mod approved;
mod credentials;
mod mcp;
pub mod prices;

pub use prices::check_prices;

/// One broken rule: the setting's path in the file and what is wrong with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Where in the file, such as `gateways.default.extAuthz.conditional[0].failureMode`.
    pub setting: String,
    /// The rule it breaks, in a sentence.
    pub rule: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.setting, self.rule)
    }
}

/// The top-level sections this check understands. Anything else (for example the older `binds`
/// form, or `llm`, `mcp` and `backends`) could add a listener or a backend the rules below never
/// see, so it is refused.
const KNOWN_SECTIONS: [&str; 4] = ["config", "frontendPolicies", "gateways", "routes"];

/// The companion service's check address (`host:port`, as agentgateway's `extAuthz.host` writes
/// it) used when none is given: the address in the example configuration and the Compose stack.
pub const DEFAULT_COMPANION_CHECK: &str = "companion:9000";

/// Checks the text of an agentgateway configuration file. `companion_check` is the companion
/// service's check address (`host:port`), which every `extAuthz` must call. Returns every problem
/// found, or an empty list if the file keeps all the rules.
pub fn check(text: &str, companion_check: &str) -> Vec<Problem> {
    check_with_endpoints(text, companion_check, &[])
}

pub fn check_with_endpoints(
    text: &str,
    companion_check: &str,
    endpoints: &[(String, String)],
) -> Vec<Problem> {
    check_deployment(text, companion_check, endpoints, None, &[])
}

/// Check either listener against the same companion settings. Only targets
/// explicitly listed in `internal` may receive exchanged tokens over HTTP.
pub fn check_deployment(
    text: &str,
    companion_check: &str,
    endpoints: &[(String, String)],
    companion: Option<&str>,
    internal: &[String],
) -> Vec<Problem> {
    let Ok(audiences) = companion.map(toml::from_str::<mcp::Audiences>).transpose() else {
        return vec![problem("--companion-config", "provide the companion TOML with model_resource, mcp_resource and the configured issuer audiences".into())];
    };
    let mut approved = Vec::new();
    for (issuer, endpoint) in endpoints {
        let Ok(url) = endpoint.parse::<http::Uri>() else {
            return vec![problem(
                "--token-endpoint",
                "provide an absolute HTTP or HTTPS endpoint URL".to_owned(),
            )];
        };
        if issuer.is_empty()
            || approved.iter().any(|(id, _)| id == issuer)
            || !matches!(url.scheme_str(), Some("http" | "https"))
            || url.authority().is_none_or(|a| a.as_str().contains('@'))
            || endpoint.contains(['#', '\\'])
        {
            return vec![problem("--token-endpoint", "provide one absolute HTTP or HTTPS endpoint URL per issuer, without user information or fragments".to_owned())];
        }
        approved.push((issuer.as_str(), url));
    }
    let documents = match YamlLoader::load_from_str(text) {
        Ok(documents) => documents,
        Err(error) => {
            // The parser's message can quote the file, so only the position is reported.
            let marker = error.marker();
            return vec![problem(
                "(file)",
                format!(
                    "is not valid YAML (line {}, column {})",
                    marker.line(),
                    marker.col() + 1
                ),
            )];
        }
    };
    let [root] = documents.as_slice() else {
        return vec![problem(
            "(file)",
            "must hold exactly one YAML document".to_owned(),
        )];
    };
    let Yaml::Hash(sections) = root else {
        return vec![problem(
            "(file)",
            "must be a mapping of sections".to_owned(),
        )];
    };

    let mut problems = Vec::new();
    check_environment_references(text, &mut problems);
    let mcp_route = mcp::route(root);
    if mcp_route.is_some() && audiences.is_none() {
        problems.push(problem(
            "--companion-config",
            "MCP requires the shared companion settings".into(),
        ));
    }
    let dedicated = mcp_route.zip(audiences.as_ref());
    let gateways: Vec<_> = root["gateways"]
        .as_hash()
        .into_iter()
        .flat_map(|g| g.iter())
        .collect();
    walk(
        root,
        &mut Vec::new(),
        Within {
            endpoints: &approved,
            gateways: if dedicated.is_some() { &[] } else { &gateways },
            mcp_auth: dedicated.map(|(route, _)| &route["policies"]["mcpAuthentication"]),
            audiences: audiences.as_ref(),
            ..Within::default()
        },
        companion_check,
        &mut problems,
    );
    for key in sections.keys() {
        match key.as_str() {
            Some(name) if KNOWN_SECTIONS.contains(&name) => {}
            Some(name) => problems.push(problem(
                name,
                "is a section this check does not understand, so it could add a listener or \
                 backend without the companion service's checks; remove it"
                    .to_owned(),
            )),
            None => problems.push(problem(
                "(file)",
                "has a top-level key that is not text".to_owned(),
            )),
        }
    }
    check_admin_address(root, &mut problems);
    check_body_limit(root, &mut problems);
    if let Some((route, audiences)) = dedicated {
        mcp::check(
            root,
            route,
            companion_check,
            audiences,
            internal,
            &mut problems,
        );
        return problems;
    }
    if let Some(settings) = &audiences {
        for (name, gateway) in &gateways {
            settings.check_model(name, gateway, &mut problems);
        }
    }
    if !internal.is_empty() {
        problems.push(problem(
            "--internal-mcp-target",
            "configure a dedicated MCP listener for these targets".into(),
        ));
    }
    // The companion service's HTTP routes are on the same host as its check, on another port.
    let companion_host = host_name(Some(companion_check));
    check_gateways(
        root,
        companion_check,
        companion_host.as_deref(),
        &mut problems,
    );
    check_routes(
        &root["routes"],
        "routes",
        companion_host.as_deref(),
        &mut problems,
    );
    problems
}

fn problem(setting: &str, rule: String) -> Problem {
    Problem {
        setting: setting.to_owned(),
        rule,
    }
}

/// Joins a path for display: `a.b`, and `a[0]` for list entries.
fn join(path: &[String]) -> String {
    let mut joined = String::new();
    for part in path {
        if part.starts_with('[') || joined.is_empty() {
            joined.push_str(part);
        } else {
            joined.push('.');
            joined.push_str(part);
        }
    }
    joined
}

/// Where in the file [`walk`] is.
#[derive(Clone, Copy, Default)]
struct Within<'a> {
    mcp_auth: Option<&'a Yaml>,
    audiences: Option<&'a mcp::Audiences>,
    endpoints: &'a [(&'a str, http::Uri)],
    route_auth: Option<(&'a Yaml, usize)>,
    gateways: &'a [(&'a Yaml, &'a Yaml)],
    gateway: Option<&'a Yaml>,
    /// Inside an `extAuthz` mapping.
    ext_authz: bool,
    /// Inside logging, tracing, or metrics settings (see [`TELEMETRY_SECTIONS`]).
    telemetry: bool,
    /// Inside one of their maps of expressions whose values are written into logs, traces, or
    /// metric labels (see [`TELEMETRY_FIELDS`]).
    telemetry_fields: bool,
}

/// The logging, tracing, and metrics settings, each under `config` or `frontendPolicies`.
const TELEMETRY_SECTIONS: [&str; 5] = [
    "accessLog",
    "logging",
    "tracing",
    "metrics",
    "standardAttributes",
];

/// Within those settings and outside their field maps, the settings that hold an address or a
/// fixed word rather than an expression.
const TELEMETRY_ADDRESSES: [&str; 6] = [
    "host",
    "otlpEndpoint",
    "path",
    "protocol",
    "otlpProtocol",
    "format",
];

/// Within those settings, the maps of expressions whose values are written into logs, traces, or
/// metric labels: fields added (`add`), span attributes and resources, and every standard
/// attribute (`standardAttributes` itself). Addresses, protocols, and sampling or filter
/// expressions write no value.
const TELEMETRY_FIELDS: [&str; 4] = ["add", "attributes", "resources", "standardAttributes"];

/// Applies the rules that hold anywhere in the file: failure modes, decision caches, where checks
/// are sent, merge keys, MCP or A2A settings, and MCP tool arguments and results in telemetry.
fn walk(
    node: &Yaml,
    path: &mut Vec<String>,
    within: Within<'_>,
    companion_check: &str,
    problems: &mut Vec<Problem>,
) {
    let telemetry_expression = within.telemetry
        && (within.telemetry_fields
            || !path
                .last()
                .is_some_and(|key| TELEMETRY_ADDRESSES.contains(&key.as_str())));
    if let Yaml::String(text) = node
        && (!within.telemetry || telemetry_expression)
        && credentials::unsafe_token_read(path, text, within.telemetry)
    {
        problems.push(problem(&join(path), "read only individual verified claims such as jwt.sub here. The caller's token is reserved for exchange with the sign-in issuer".to_owned()));
    }
    match node {
        Yaml::Hash(entries) => {
            let mut within = within;
            let mcp = within.mcp_auth.is_some();
            let labels = within.telemetry_fields
                || (mcp
                    && (matches!(path.as_slice(), [section] if section == "gateways")
                        || matches!(path.as_slice(), [.., auth, metadata] if auth == "mcpAuthentication" && metadata == "resourceMetadata")));
            if path.last().is_some_and(|p| p.starts_with('['))
                && path.iter().rev().nth(1).is_some_and(|p| p == "routes")
            {
                within.route_auth = node["policies"]["jwtAuth"]
                    .as_hash()
                    .map(|_| (&node["policies"]["jwtAuth"], path.len()));
            }
            for (key, value) in entries {
                let Some(name) = key.as_str() else {
                    path.push("(key that is not text)".to_owned());
                    problems.push(problem(
                        &join(path),
                        "keys must be text for this check to read them".to_owned(),
                    ));
                    path.pop();
                    continue;
                };
                // An unrecognized credential field may itself contain the key. Keep
                // checking its contents without copying that name into diagnostics.
                let in_credential = path.windows(3).any(|parts| {
                    parts[0] == "policies"
                        && parts[1] == "backendAuth"
                        && matches!(parts[2].as_str(), "key" | "credentials")
                });
                let label =
                    if in_credential && !known_credential_field(name) && !known_key_field(name) {
                        "(unknown credential field)"
                    } else {
                        name
                    };
                path.push(label.to_owned());
                let here = join(path);
                if name == "<<" {
                    problems.push(problem(
                        &here,
                        "merge keys are refused because this check cannot be sure how \
                         agentgateway reads them; write the settings out (anchors and aliases \
                         are fine)"
                            .to_owned(),
                    ));
                }
                if labels {
                    // The label is free text. Its value still needs the usual checks.
                    walk(value, path, within, companion_check, problems);
                    path.pop();
                    continue;
                }
                if name == "failureMode"
                    && value.as_str() != Some(if mcp { "failClosed" } else { "deny" })
                {
                    problems.push(problem(
                        &here,
                        "omit failureMode to refuse requests when the check fails".to_owned(),
                    ));
                }
                if within.ext_authz && name == "cache" {
                    problems.push(problem(
                        &here,
                        "must not be set: a cached decision skips both the companion service's \
                         decision and its audit record"
                            .to_owned(),
                    ));
                }
                let lower = name.to_ascii_lowercase();
                if name == "mcpAuthorization" {
                    problems.push(problem(
                        &here,
                        "must not be set: Cedar, asked by the companion service, is the only \
                         place MCP access is decided, and agentgateway's own MCP rules would \
                         decide some calls without it or its audit record"
                            .to_owned(),
                    ));
                } else if lower.starts_with("a2a")
                    || (lower.starts_with("mcp")
                        && !(mcp && matches!(name, "mcp" | "mcpAuthentication" | "mcpGuardrails")))
                {
                    problems.push(problem(
                        &here,
                        "MCP requires a dedicated checked route. A2A is unsupported".to_owned(),
                    ));
                }
                if name == "requestMirror" {
                    problems.push(problem(
                        &here,
                        "must not be set: the copy of each request goes to a backend with no \
                         server check and no budget"
                            .to_owned(),
                    ));
                }
                let gateway_policy = name == "extAuthz"
                    && path.len() == 3
                    && path[0] == "gateways"
                    && !value["conditional"].is_badvalue();
                if name == "extAuthz"
                    && !gateway_policy
                    && matches!(value, Yaml::Hash(_))
                    && value["host"].as_str() != Some(companion_check)
                {
                    problems.push(problem(
                        &format!("{here}.host"),
                        "must be the companion service's check address: a check sent anywhere \
                         else skips the companion service's decision and audit record"
                            .to_owned(),
                    ));
                }
                if name == "extAuthz" && !gateway_policy && matches!(value, Yaml::Hash(_)) {
                    check_identity_metadata(value, &here, problems);
                }
                if name == "preserveToken"
                    && value.as_bool() != Some(false)
                    && path
                        .iter()
                        .rev()
                        .nth(1)
                        .is_some_and(|k| matches!(k.as_str(), "jwtAuth" | "mcpAuthentication"))
                {
                    problems.push(problem(
                        &here,
                        "must leave the caller's token out of forwarded requests".to_owned(),
                    ));
                }
                if name == "mcpGuardrails" {
                    check_guardrails(value, &here, companion_check, problems);
                }
                // agentgateway reads `backendAuth` among a target's, backend's, or route's policies;
                // the same name elsewhere, such as a log field, is something else.
                if name == "backendAuth" && path.len() >= 2 && path[path.len() - 2] == "policies" {
                    check_backend_auth(value, &here, problems);
                    credentials::check_exchange(value, within, path, problems);
                }
                if name == "mcp" {
                    check_mcp_target_transport(value, &here, problems);
                }
                let telemetry = within.telemetry
                    || (TELEMETRY_SECTIONS.contains(&name)
                        && path.len() == 2
                        && matches!(path[0].as_str(), "config" | "frontendPolicies"));
                let inner = Within {
                    gateway: if path.len() == 2 && path[0] == "gateways" {
                        Some(value)
                    } else {
                        within.gateway
                    },
                    ext_authz: name == "extAuthz",
                    telemetry,
                    telemetry_fields: within.telemetry_fields
                        || (telemetry && TELEMETRY_FIELDS.contains(&name)),
                    ..within
                };
                walk(value, path, inner, companion_check, problems);
                path.pop();
            }
        }
        Yaml::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                path.push(format!("[{index}]"));
                let inner = Within {
                    ext_authz: false,
                    ..within
                };
                walk(item, path, inner, companion_check, problems);
                path.pop();
            }
        }
        // Every expression of the telemetry settings counts, filters and sampling included, since
        // even a yes or no can reveal an argument; only addresses outside the field maps are not
        // expressions.
        Yaml::String(text) if telemetry_expression && reads_tool_payload(text) => {
            telemetry_problem(path, problems);
        }
        _ => {}
    }
}

/// Reports a telemetry expression that may read tool arguments or results.
fn telemetry_problem(path: &[String], problems: &mut Vec<Problem>) {
    problems.push(problem(
        &join(path),
        "must not read MCP tool arguments or results: they can hold personal data and secrets, \
         so they are kept out of logs, traces, and metrics; of `mcp` read only mcp.methodName, \
         mcp.sessionId, mcp.target, mcp.tool.name, mcp.tool.target, mcp.prompt, mcp.resource, \
         or mcp.task, and never request.body or response.body"
            .to_owned(),
    ));
}

/// A stored credential is a file (`{file: <path>}`), which the deployment mounts from its secret
/// store, so no usable secret is ever written in this file (whose approved copy any local user
/// may read).
fn is_file_reference(value: &Yaml) -> bool {
    matches!(value, Yaml::Hash(entries) if entries.len() == 1)
        && value["file"].as_str().is_some_and(|path| !path.is_empty())
}

fn known_credential_field(name: &str) -> bool {
    matches!(name, "location" | "key" | "expression" | "gcp")
}

fn known_key_field(name: &str) -> bool {
    matches!(name, "location" | "value" | "expression")
}

/// What a server is sent: never the caller's own token (`passthrough`), and a stored key only
/// from a file, never written in this file or computed from the request (an `expression`, which
/// could copy a credential the caller sent). Token exchange must name its intended audience.
fn check_backend_auth(auth: &Yaml, base: &str, problems: &mut Vec<Problem>) {
    let Yaml::Hash(_) = auth else {
        // A word in place of the settings, such as `backendAuth: passthrough`.
        if !auth.is_null() {
            problems.push(problem(
                base,
                "must be written as settings (token exchange or a stored key read from a file), \
                 never `passthrough`, which forwards the caller's own token"
                    .to_owned(),
            ));
        }
        return;
    };
    if !auth["passthrough"].is_badvalue() {
        problems.push(problem(
            &format!("{base}.passthrough"),
            "must not be set: it forwards the caller's own token to the server, which must \
             receive a credential issued for it (token exchange) or a stored key"
                .to_owned(),
        ));
    }
    let key = &auth["key"];
    match key {
        Yaml::BadValue => {}
        Yaml::Hash(_) if is_file_reference(key) => {}
        Yaml::Hash(fields) => {
            if fields
                .keys()
                .any(|field| !field.as_str().is_some_and(known_key_field))
            {
                problems.push(problem(
                    &format!("{base}.key"),
                    "use a file reference or a file-backed value with an optional location"
                        .to_owned(),
                ));
            }
            if !key["expression"].is_badvalue() {
                problems.push(problem(
                    &format!("{base}.key.expression"),
                    "must not be set: a stored key comes from a file in the secret store, not \
                     from the request"
                        .to_owned(),
                ));
            }
            if !is_file_reference(&key["value"]) && key["expression"].is_badvalue() {
                problems.push(problem(
                    &format!("{base}.key.value"),
                    "must be a file (`{file: <path>}`) mounted from the secret store, so no \
                     usable key is written in this file"
                        .to_owned(),
                ));
            }
        }
        _ => problems.push(problem(
            &format!("{base}.key"),
            "must be a file (`{file: <path>}`) mounted from the secret store, so no usable key \
             is written in this file"
                .to_owned(),
        )),
    }
    let credentials = &auth["credentials"];
    if !credentials.is_badvalue() && !matches!(credentials, Yaml::Array(_)) {
        problems.push(problem(
            &format!("{base}.credentials"),
            "must be a list of credentials, each read from a file".to_owned(),
        ));
    }
    if let Yaml::Array(credentials) = credentials {
        for (index, credential) in credentials.iter().enumerate() {
            let here = format!("{base}.credentials[{index}]");
            let Yaml::Hash(fields) = credential else {
                problems.push(problem(
                    &here,
                    "must be a credential's settings, with its key read from a file".to_owned(),
                ));
                continue;
            };
            // Only the fields agentgateway reads, so a value written under another name cannot
            // slip past the file rule.
            // The unknown name itself is not repeated: it could be the secret.
            let unknown = fields
                .keys()
                .any(|field| !field.as_str().is_some_and(known_credential_field));
            if unknown {
                problems.push(problem(
                    &here,
                    "has a field that is not a credential setting (only location, key, \
                     expression, and gcp); a credential's key is `key: {file: <path>}`"
                        .to_owned(),
                ));
            }
            if !credential["expression"].is_badvalue() {
                problems.push(problem(
                    &format!("{here}.expression"),
                    "must not be set: a stored credential comes from a file in the secret store, \
                     not from the request"
                        .to_owned(),
                ));
            }
            let key = &credential["key"];
            if !key.is_badvalue() && !is_file_reference(key) {
                problems.push(problem(
                    &format!("{here}.key"),
                    "must be a file (`{file: <path>}`) mounted from the secret store, so no \
                     usable key is written in this file"
                        .to_owned(),
                ));
            }
        }
    }
}

/// Whether a `backendAuth` sends a stored key.
fn sends_stored_key(auth: &Yaml) -> bool {
    !auth["key"].is_badvalue()
        || matches!(&auth["credentials"], Yaml::Array(credentials)
            if credentials.iter().any(|credential| !credential["key"].is_badvalue()))
}

/// An MCP server that is sent a stored key is reached only over HTTPS with its certificate
/// checked: its host starts with `https://` or its policies set `backendTLS`, and that TLS does
/// not skip verification (`insecure` or `insecureHost`).
fn check_mcp_target_transport(mcp: &Yaml, base: &str, problems: &mut Vec<Problem>) {
    let Yaml::Array(targets) = &mcp["targets"] else {
        return;
    };
    for (index, target) in targets.iter().enumerate() {
        let policies = &target["policies"];
        if !sends_stored_key(&policies["backendAuth"]) {
            continue;
        }
        require_target_tls(target, &format!("{base}.targets[{index}]"), problems);
    }
}

fn require_target_tls(target: &Yaml, here: &str, problems: &mut Vec<Problem>) {
    let tls = &target["policies"]["backendTLS"];
    let https = ["mcp", "sse"].iter().any(|kind| {
        target[*kind]["host"]
            .as_str()
            .is_some_and(|host| host.to_ascii_lowercase().starts_with("https://"))
    });
    if !https && !matches!(tls, Yaml::Hash(_)) {
        problems.push(problem(
            here,
            "external servers and servers receiving stored keys require HTTPS: write the host as \
                 `https://...` or set `policies.backendTLS`"
                .to_owned(),
        ));
    }
    for insecure in ["insecure", "insecureHost"] {
        if tls[insecure].as_bool() == Some(true) {
            problems.push(problem(
                &format!("{here}.policies.backendTLS.{insecure}"),
                "must not be set: the server must prove who it is".to_owned(),
            ));
        }
    }
}

/// The values of agentgateway's `mcp` expression variable that name what was called, and hold no
/// tool arguments or results. Everything else under `mcp` either holds them (`mcp.tool.arguments`,
/// `mcp.tool.result`, `mcp.params`, `mcp.result`) or contains a value that does (`mcp` and
/// `mcp.tool` themselves).
const MCP_NAMES: [&str; 8] = [
    "mcp.methodName",
    "mcp.sessionId",
    "mcp.target",
    "mcp.tool.name",
    "mcp.tool.target",
    "mcp.prompt",
    "mcp.resource",
    "mcp.task",
];

fn after_number(bytes: &[u8], mut index: usize) -> usize {
    let hex = bytes[index] == b'0' && matches!(bytes.get(index + 1), Some(b'x' | b'X'));
    if hex {
        index += 2;
    }
    while index < bytes.len()
        && (bytes[index].is_ascii_digit()
            || (hex && bytes[index].is_ascii_hexdigit())
            || (!hex && matches!(bytes[index], b'e' | b'E')))
    {
        index += 1;
    }
    if matches!(bytes.get(index), Some(b'u' | b'U')) {
        index += 1;
    }
    index
}

/// Whether an expression may read an MCP tool call's arguments or result. String literals are
/// set aside first, since they read nothing. Then every name path (`a.b.c`) counts:
///
/// - one starting at the `mcp` variable unless it starts with one of [`MCP_NAMES`]: any other use,
///   such as `mcp`, `mcp.tool`, `mcp['tool']`, or `json(mcp)`, may read them;
/// - `request.body` and `response.body`, which carry them, and `request` or `response` used whole.
///
/// This reads expression text rather than parsed CEL, so it refuses whatever it cannot place.
fn reads_tool_payload(text: &str) -> bool {
    let code = without_string_literals(text, false);
    let bytes = code.as_bytes();
    let is_name_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut index = 0;
    // Whether a name may start at `index`: not inside another name.
    let mut boundary = true;
    while index < bytes.len() {
        if !is_name_byte(bytes[index]) {
            boundary = true;
            index += 1;
            continue;
        }
        if !boundary {
            index += 1;
            continue;
        }
        // A number (decimal, `0x` hexadecimal, with an exponent, or unsigned with `u`) ends at
        // its last digit, and a name may follow at once, as CEL reads `0in` or `0x1in`.
        if bytes[index].is_ascii_digit() {
            index = after_number(bytes, index);
            continue;
        }
        boundary = false;
        // A name path: names joined by dots, with no space between.
        let start = index;
        let mut parts = Vec::new();
        loop {
            let part_start = index;
            while index < bytes.len() && is_name_byte(bytes[index]) {
                index += 1;
            }
            parts.push(&code[part_start..index]);
            let more = bytes.get(index) == Some(&b'.')
                && bytes.get(index + 1).is_some_and(|&byte| is_name_byte(byte));
            if !more {
                break;
            }
            index += 1;
        }
        // A path may join names CEL reads apart, such as `x in.mcp.tool` (the operator `in` and
        // the absolute name `.mcp.tool`), so a path continues as a new one after `in`. The `mcp`
        // variable also counts anywhere further in, since this check cannot tell a field named
        // `mcp` from it.
        let after_in = parts
            .windows(2)
            .position(|pair| pair[0] == "in" && matches!(pair[1], "mcp" | "request" | "response"))
            .map(|at| at + 1);
        // A path that starts at `request` or `response` is read from there, so a field called
        // `mcp` inside the body does not hide the body read.
        let first = after_in
            .or_else(|| {
                (!matches!(parts.first(), Some(&("request" | "response"))))
                    .then(|| parts.iter().position(|part| *part == "mcp"))
                    .flatten()
            })
            .unwrap_or(0);
        let offset: usize = parts[..first].iter().map(|part| part.len() + 1).sum();
        let path = &code[start + offset..index];
        let parts = parts[first..].to_vec();
        let unsafe_path = match parts.as_slice() {
            ["mcp", ..] => !MCP_NAMES.iter().any(|name| {
                path == *name
                    || path
                        .strip_prefix(name)
                        .is_some_and(|rest| rest.starts_with('.'))
            }),
            ["request" | "response"] | ["request" | "response", "body", ..] => true,
            _ => false,
        };
        if unsafe_path {
            return true;
        }
    }
    false
}

/// Remove CEL comments and quoted contents while keeping line endings and quote boundaries. The token check can request a marker for simple claim names.
/// Strings are quoted with `'`, `"`, `'''`, or
/// `"""`; a backslash escapes the next character except in a raw string (`r'...'`). An unclosed
/// string runs to the end.
fn without_string_literals(text: &str, mark_claims: bool) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut code = String::with_capacity(text.len());
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if character == '/' && characters.get(index + 1) == Some(&'/') {
            while index < characters.len() && characters[index] != '\n' {
                index += 1;
            }
            continue;
        }
        if character != '\'' && character != '"' {
            code.push(character);
            index += 1;
            continue;
        }
        let raw = index > 0 && matches!(characters[index - 1], 'r' | 'R');
        let triple = characters.get(index + 1) == Some(&character)
            && characters.get(index + 2) == Some(&character);
        let width = if triple { 3 } else { 1 };
        code.push(character);
        index += width;
        let start = index;
        while index < characters.len() {
            if !raw && characters[index] == '\\' {
                index += 2;
                continue;
            }
            if characters[index] == character
                && (!triple
                    || (characters.get(index + 1) == Some(&character)
                        && characters.get(index + 2) == Some(&character)))
            {
                // Mark simple claim names with a constant so the token check can identify them without keeping the literal or decoding escapes.
                let literal = &characters[start..index];
                if mark_claims
                    && !literal.is_empty()
                    && !literal.contains(&'\\')
                    && !literal.iter().copied().eq("rawToken".chars())
                {
                    code.push('#');
                }
                index += width;
                code.push(character);
                break;
            }
            index += 1;
        }
    }
    code
}

/// agentgateway replaces environment references (`$NAME`, `${NAME}`, `$1`) anywhere in the file,
/// comments included, before reading it. This check reads the file as written, so it cannot know
/// what such a reference becomes: a key or value that passes here could turn into a setting it
/// refuses. Only `$schema`, the usual editor comment, which agentgateway leaves alone, is allowed.
fn check_environment_references(text: &str, problems: &mut Vec<Problem>) {
    let mut lines = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let mut rest = line;
        while let Some(at) = rest.find('$') {
            let after = &rest[at + 1..];
            let reference = after
                .chars()
                .next()
                .is_some_and(|next| next == '{' || next == '_' || next.is_ascii_alphanumeric());
            let schema = after.starts_with("schema")
                && !after["schema".len()..]
                    .chars()
                    .next()
                    .is_some_and(|next| next == '_' || next.is_ascii_alphanumeric());
            if reference && !schema {
                lines.push((number + 1).to_string());
                break;
            }
            rest = after;
        }
    }
    if !lines.is_empty() {
        problems.push(problem(
            "(file)",
            format!(
                "has environment references (line {}), which agentgateway replaces before \
                 reading the file, so this check cannot know what they become; write the values \
                 out, keeping secrets out of this file (API keys only as their hash, `keyHash`; \
                 the session key in agentgateway's `SESSION_KEY` environment variable)",
                lines.join(", ")
            ),
        ));
    }
}

/// agentgateway's `expression` guardrail processors refuse or rewrite MCP calls with CEL rules in
/// the configuration, deciding access outside Cedar and its audit record, so only `remote`
/// processors (the companion service's hook) may be used.
fn check_guardrails(
    guardrails: &Yaml,
    base: &str,
    companion_check: &str,
    problems: &mut Vec<Problem>,
) {
    let Yaml::Array(processors) = &guardrails["processors"] else {
        return;
    };
    for (index, processor) in processors.iter().enumerate() {
        if processor["kind"].as_str() != Some("remote") {
            problems.push(problem(
                &format!("{base}.processors[{index}].kind"),
                "must be remote: an expression processor decides MCP access with CEL rules \
                 instead of Cedar, and without an audit record"
                    .to_owned(),
            ));
        } else if processor["host"].as_str() != Some(companion_check) {
            problems.push(problem(
                &format!("{base}.processors[{index}].host"),
                "must be the companion service's check address because the processor receives caller metadata".to_owned(),
            ));
        }
    }
}

/// The metadata entries that carry the caller's identity to the companion service, and the only
/// expressions allowed for them. The companion service trusts this identity as verified, so each
/// must read agentgateway's own verification results (the verified token's claims, the token
/// header of that same token, the verified API key) and nothing a caller could supply.
const IDENTITY_METADATA: [(&str, &str); 3] = [
    ("agw-plus-token", "{'claims': jwt}"),
    (
        "agw-plus-token-type",
        "{'typ': unvalidatedJwtPayload('x.' + jwt.rawToken.unredacted().split('.')[0] + '.x').typ}",
    ),
    ("agw-plus-key", "{'apiKey': apiKey}"),
];

/// The metadata entry carrying the model, the one other entry a check may send.
const MODEL_METADATA: &str = "agw-plus";

/// Every check must send the identity entries exactly as [`IDENTITY_METADATA`] writes them, and
/// no entry other than those and the model.
fn check_identity_metadata(check: &Yaml, base: &str, problems: &mut Vec<Problem>) {
    let metadata = &check["protocol"]["grpc"]["metadata"];
    let Yaml::Hash(entries) = metadata else {
        problems.push(problem(
            &format!("{base}.protocol.grpc.metadata"),
            "must be set: it carries the caller's verified identity to the companion service"
                .to_owned(),
        ));
        return;
    };
    for (name, expected) in IDENTITY_METADATA {
        if entries
            .get(&Yaml::String(name.to_owned()))
            .and_then(Yaml::as_str)
            != Some(expected)
        {
            problems.push(problem(
                &format!("{base}.protocol.grpc.metadata.{name}"),
                format!(
                    "must be exactly `{expected}`: the companion service trusts it as the \
                     verified identity"
                ),
            ));
        }
    }
    for key in entries.keys() {
        let known = key.as_str().is_some_and(|key| {
            key == MODEL_METADATA || IDENTITY_METADATA.iter().any(|(name, _)| *name == key)
        });
        if !known {
            let name = key.as_str().unwrap_or("(not text)");
            problems.push(problem(
                &format!("{base}.protocol.grpc.metadata.{name}"),
                "is not an entry the companion service reads".to_owned(),
            ));
        }
    }
}

/// The gateway check's model entry: the model from the body, or, when the body is larger than the
/// gateway holds before choosing a route (`request.body` is then left out), a mark that the
/// companion service refuses with 413.
const AUDIO_MODEL_EXPRESSION: &str = "has(request.body) ? (request.path == '/v1/audio/speech' && (jwt != null || apiKey != null) ? (size(request.body) <= 16777216 ? {'model': json(request.body).model, 'input': json(request.body).input} : {'bodyTooLarge': true}) : {'model': json(request.body).model}) : {'bodyTooLarge': true}";
const AUDIO_ONLY: &str = "(jwt != null || apiKey != null) && request.path == '/v1/audio/transcriptions' && 'content-type' in request.headers && request.headers['content-type'].matches('(?i)^multipart/form-data[[:space:]]*;')";
const MEDIA: &str = "(jwt != null || apiKey != null) && request.path in ['/v1/audio/transcriptions', '/v1/images/edits'] && 'content-type' in request.headers && request.headers['content-type'].matches('(?i)^multipart/form-data[[:space:]]*;')";
const GATEWAY_MODEL_EXPRESSION: &str = "has(request.body) ? (request.path == '/v1/audio/speech' && (jwt != null || apiKey != null) ? (size(request.body) <= 16777216 ? {'model': json(request.body).model, 'input': json(request.body).input} : {'bodyTooLarge': true}) : request.path == '/v1/images/generations' && (jwt != null || apiKey != null) ? {'model': json(request.body).model, 'size': has(json(request.body).size) ? json(request.body).size : 'auto', 'quality': has(json(request.body).quality) ? json(request.body).quality : 'auto', 'n': has(json(request.body).n) ? json(request.body).n : 1} : {'model': json(request.body).model}) : {'bodyTooLarge': true}";

/// The server check's model entry: agentgateway's own parsed model, or for KServe, which names
/// the model in the path `/v2/models/{name}/...`, that path segment. Either way it is read from
/// the request itself, never from the routed model header the gateway check set, so the server
/// check's comparison of the two means something.
const SERVER_MODEL_EXPRESSIONS: [&str; 2] = [
    "{'model': llm.requestModel}",
    "{'model': request.path.split('/')[3]}",
];

/// The deployment's request body size limit is `frontendPolicies.http.maxBufferSize`, the most
/// the gateway holds before choosing a route. It must be written out, so the limit is a decision
/// in the file rather than agentgateway's default, which may change between releases.
fn check_body_limit(root: &Yaml, problems: &mut Vec<Problem>) {
    let limit = &root["frontendPolicies"]["http"]["maxBufferSize"];
    if !limit.as_i64().is_some_and(|bytes| bytes > 0) {
        problems.push(problem(
            "frontendPolicies.http.maxBufferSize",
            "must be set to a positive number of bytes: it is the request body size limit, and a \
             larger body is refused with 413"
                .to_owned(),
        ));
    }
}

/// The admin interface has no sign-in, so it must listen on a loopback address. Left out,
/// agentgateway's default is the loopback address.
fn check_admin_address(root: &Yaml, problems: &mut Vec<Problem>) {
    let address = &root["config"]["adminAddr"];
    if address.is_badvalue() {
        return;
    }
    let loopback = address.as_str().is_some_and(|text| {
        if let Ok(socket) = text.parse::<SocketAddr>() {
            socket.ip().is_loopback()
        } else if let Ok(ip) = text.parse::<IpAddr>() {
            ip.is_loopback()
        } else {
            text == "localhost" || text.starts_with("localhost:")
        }
    });
    if !loopback {
        problems.push(problem(
            "config.adminAddr",
            "must be a loopback address such as 127.0.0.1:15000: the admin interface has no \
             sign-in"
                .to_owned(),
        ));
    }
}

/// Checks each gateway's sign-in and gateway check, and each gateway's own routes.
/// `companion_host` is the companion service's host name.
fn check_gateways(
    root: &Yaml,
    companion_check: &str,
    companion_host: Option<&str>,
    problems: &mut Vec<Problem>,
) {
    let Yaml::Hash(gateways) = &root["gateways"] else {
        problems.push(problem(
            "gateways",
            "must list at least one gateway: the checks are configured on it".to_owned(),
        ));
        return;
    };
    if gateways.is_empty() {
        problems.push(problem(
            "gateways",
            "must list at least one gateway: the checks are configured on it".to_owned(),
        ));
        return;
    }
    for (name, gateway) in gateways {
        let name = name.as_str().unwrap_or("(key that is not text)");
        let base = format!("gateways.{name}");
        if !gateway["listeners"].is_badvalue() {
            problems.push(problem(
                &format!("{base}.listeners"),
                "must not be set: this check reads the sign-in, the gateway check, and the routes \
                 of the gateway itself, not of separate listeners"
                    .to_owned(),
            ));
        }
        let protocol = &gateway["protocol"];
        if !protocol.is_badvalue() && !matches!(protocol.as_str(), Some("HTTP" | "HTTPS")) {
            problems.push(problem(
                &format!("{base}.protocol"),
                "must be HTTP or HTTPS (or left out): a TCP or TLS gateway carries connections \
                 that no check sees"
                    .to_owned(),
            ));
        }
        let sign_in = &gateway["jwtAuth"];
        if !matches!(sign_in, Yaml::Hash(_)) {
            problems.push(problem(
                &format!("{base}.jwtAuth"),
                "must be set: without it no access token is verified, so no signed-in user can \
                 be identified"
                    .to_owned(),
            ));
        } else {
            if sign_in["mode"].as_str() != Some("optional") {
                problems.push(problem(
                    &format!("{base}.jwtAuth.mode"),
                    "must be written out as optional: a token that is sent must be valid, and \
                     strict would refuse every API key before the companion service's check"
                        .to_owned(),
                ));
            }
            if !sign_in["location"].is_badvalue() {
                problems.push(problem(
                    &format!("{base}.jwtAuth.location"),
                    "must be left out, so tokens are read only from `Authorization: Bearer` and \
                     never from the API key's header"
                        .to_owned(),
                ));
            }
        }
        check_api_keys(&gateway["apiKey"], &format!("{base}.apiKey"), problems);
        let policy = &gateway["extAuthz"];
        let check = if let Some(entries) = policy["conditional"].as_vec() {
            let location = format!("{base}.extAuthz");
            let [upload, fallback] = entries.as_slice() else {
                problems.push(problem(
                    &location,
                    "expected an upload check and an unconditional fallback".into(),
                ));
                continue;
            };
            let body = &upload["includeRequestBody"];
            if policy.as_hash().map(|map| map.len()) != Some(1)
                || !matches!(upload["condition"].as_str(), Some(AUDIO_ONLY | MEDIA))
                || !fallback["condition"].is_badvalue()
                || !fallback["includeRequestBody"].is_badvalue()
                || body["maxRequestBytes"].as_i64()
                    != root["frontendPolicies"]["http"]["maxBufferSize"].as_i64()
                || body["maxRequestBytes"]
                    .as_i64()
                    .is_none_or(|n| !(1..=16777216).contains(&n))
                || body["packAsBytes"].as_bool() != Some(true)
                || body["allowPartialMessage"].as_bool() != Some(false)
                || upload["protocol"] != fallback["protocol"]
                || upload["policies"] != fallback["policies"]
            {
                problems.push(problem(&location, "use the complete multipart check with maxRequestBytes equal to maxBufferSize (at most 16 MiB) and the same authorization protocol for all other requests".into()));
            }
            for (index, entry) in entries.iter().enumerate() {
                let location = format!("{location}.conditional[{index}]");
                if entry.as_hash().is_none_or(|map| {
                    map.keys().any(|key| {
                        !matches!(
                            key.as_str(),
                            Some(
                                "condition"
                                    | "host"
                                    | "policies"
                                    | "protocol"
                                    | "failureMode"
                                    | "includeRequestBody"
                                    | "cache"
                            )
                        )
                    })
                }) {
                    problems.push(problem(
                        &location,
                        "unsupported conditional authorization setting".into(),
                    ));
                }
                if entry["host"].as_str() != Some(companion_check) {
                    problems.push(problem(
                        &format!("{location}.host"),
                        "must call the companion service".into(),
                    ));
                }
                if !entry["cache"].is_badvalue() {
                    problems.push(problem(
                        &format!("{location}.cache"),
                        "cannot cache authorization decisions".into(),
                    ));
                }
            }
            check_identity_metadata(upload, &format!("{location}.conditional[0]"), problems);
            upload
        } else {
            // Older deployments without audio may use the original metadata-only policy.
            if !policy["conditional"].is_badvalue() || !policy["includeRequestBody"].is_badvalue() {
                problems.push(problem(
                    &format!("{base}.extAuthz"),
                    "body forwarding requires conditional authorization".into(),
                ));
            }
            policy
        };
        if matches!(check, Yaml::Hash(_)) {
            let (location, expression) = if policy["conditional"].is_badvalue() {
                (
                    format!("{base}.extAuthz"),
                    "has(request.body) ? {'model': json(request.body).model} : {'bodyTooLarge': true}",
                )
            } else {
                (
                    format!("{base}.extAuthz.conditional[0]"),
                    if check["condition"].as_str() == Some(AUDIO_ONLY) {
                        AUDIO_MODEL_EXPRESSION
                    } else {
                        GATEWAY_MODEL_EXPRESSION
                    },
                )
            };
            require_timeout(check, &location, problems);
            require_context(check, &location, "check", Some("gateway"), problems);
            let model = &check["protocol"]["grpc"]["metadata"][MODEL_METADATA];
            if model.as_str() != Some(expression) {
                problems.push(problem(
                    &format!("{location}.protocol.grpc.metadata.{MODEL_METADATA}"),
                    format!("must be exactly `{expression}` to preserve routing and size checks"),
                ));
            }
        } else {
            problems.push(problem(
                &format!("{base}.extAuthz"),
                "must be set: the gateway check at the companion service is what refuses \
                 requests without a verified identity, because sign-in cannot be strict"
                    .to_owned(),
            ));
        }
        check_routes(
            &gateway["routes"],
            &format!("{base}.routes"),
            companion_host,
            problems,
        );
    }
}

/// API keys, when the gateway accepts them, must be checked by agentgateway apart from tokens:
/// in optional mode (strict would refuse every token, permissive would let an unknown key through)
/// and read from a header of their own, so agentgateway refuses an unknown key itself.
fn check_api_keys(keys: &Yaml, base: &str, problems: &mut Vec<Problem>) {
    if keys.is_badvalue() {
        return;
    }
    if keys["mode"].as_str() != Some("optional") {
        problems.push(problem(
            &format!("{base}.mode"),
            "must be written out as optional: a key that is sent must be known, and strict \
             would refuse every access token before the companion service's check"
                .to_owned(),
        ));
    }
    let location = &keys["location"];
    let own_header = matches!(location, Yaml::Hash(entries) if entries.len() == 1)
        && location["header"]["name"].as_str().is_some_and(|name| {
            // Only letters, digits, and hyphens, so the name is the one agentgateway reads: a
            // dollar sign would be replaced by an environment variable when agentgateway loads
            // the file, which this check never sees.
            !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !name.eq_ignore_ascii_case("authorization")
        });
    if !own_header {
        problems.push(problem(
            &format!("{base}.location"),
            "must be exactly a `header` whose name, of letters, digits, and hyphens, is not \
             Authorization, so API keys never share a header with access tokens"
                .to_owned(),
        ));
    }
}

/// The host name of a `host:port` address.
fn host_name(address: Option<&str>) -> Option<String> {
    let address = address?;
    let host = match address.rsplit_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok() => host,
        _ => address,
    };
    Some(host.to_owned())
}

/// The companion service tells the gateway check from a server check by the check's context, and
/// applies budgets only at server checks. So the context must hold exactly one entry: `key`, a
/// non-empty string, equal to `value` when given. Anything else could make a server check read
/// as a gateway check and skip the budgets, or be refused at every request.
fn require_context(
    check: &Yaml,
    base: &str,
    key: &str,
    value: Option<&str>,
    problems: &mut Vec<Problem>,
) {
    let wanted = match value {
        Some(value) => format!("must be exactly `{{{key}: {value}}}`"),
        None => format!("must be exactly `{{{key}: <server label>}}`"),
    };
    let fits = match &check["protocol"]["grpc"]["context"] {
        Yaml::Hash(context) => {
            context.len() == 1
                && context
                    .get(&Yaml::String(key.to_owned()))
                    .and_then(Yaml::as_str)
                    .is_some_and(|text| !text.is_empty() && value.is_none_or(|value| text == value))
        }
        _ => false,
    };
    if !fits {
        problems.push(problem(&format!("{base}.protocol.grpc.context"), wanted));
    }
}

/// Every check needs a request timeout, so a slow companion service refuses the request quickly
/// instead of holding it for agentgateway's default.
fn require_timeout(check: &Yaml, base: &str, problems: &mut Vec<Problem>) {
    if check["policies"]["http"]["requestTimeout"]
        .as_str()
        .is_none()
    {
        problems.push(problem(
            &format!("{base}.policies.http.requestTimeout"),
            "must be set, so a slow companion service gets the request refused quickly".to_owned(),
        ));
    }
}

/// Checks the backends of every route. Requests that name a model must reach a server only
/// through an `ai` backend whose every server has a server check; a plain `host` backend is
/// allowed only to the companion service itself (`companion_host`, the host name of its check
/// address), which serves the paths that name no model.
fn check_routes(
    routes: &Yaml,
    base: &str,
    companion_host: Option<&str>,
    problems: &mut Vec<Problem>,
) {
    let routes = match routes {
        Yaml::BadValue | Yaml::Null => return,
        Yaml::Array(routes) => routes,
        _ => {
            problems.push(problem(base, "must be a list of routes".to_owned()));
            return;
        }
    };
    for (index, route) in routes.iter().enumerate() {
        let route_path = format!("{base}[{index}]");
        let backends = match &route["backends"] {
            Yaml::BadValue | Yaml::Null => continue,
            Yaml::Array(backends) => backends,
            _ => {
                problems.push(problem(
                    &format!("{route_path}.backends"),
                    "must be a list of backends".to_owned(),
                ));
                continue;
            }
        };
        if backends.iter().any(|backend| !backend["mcp"].is_badvalue()) {
            check_mcp_authentication(
                &route["policies"]["mcpAuthentication"],
                route,
                &format!("{route_path}.policies.mcpAuthentication"),
                problems,
            );
        }
        for (number, backend) in backends.iter().enumerate() {
            let backend_path = format!("{route_path}.backends[{number}]");
            if let Yaml::Hash(_) = backend["ai"] {
                check_ai_backend(&backend["ai"], &format!("{backend_path}.ai"), problems);
            } else if let Some(host) = backend["host"].as_str() {
                let host = host_name(Some(host));
                if companion_host.is_none() || host.as_deref() != companion_host {
                    problems.push(problem(
                        &format!("{backend_path}.host"),
                        "must be the companion service (the host of its check address): a plain \
                         backend has no server check, so it may only serve the paths that name \
                         no model"
                            .to_owned(),
                    ));
                }
            } else {
                problems.push(problem(
                    &backend_path,
                    "must be an `ai` backend or the companion service's `host`: other backends \
                     are not checked"
                        .to_owned(),
                ));
            }
        }
    }
}

/// An MCP route has one public resource, regardless of how many servers are behind it.
fn check_mcp_authentication(auth: &Yaml, route: &Yaml, base: &str, problems: &mut Vec<Problem>) {
    use heck::ToSnakeCase;
    if !matches!(auth, Yaml::Hash(_)) {
        problems.push(problem(
            base,
            "configure MCP sign-in on the route".to_owned(),
        ));
        return;
    }
    if !auth["mode"].is_badvalue() && auth["mode"].as_str() != Some("strict") {
        problems.push(problem(
            &format!("{base}.mode"),
            "require strict MCP sign-in".to_owned(),
        ));
    }
    for field in ["provider", "clientId"] {
        if !matches!(auth[field], Yaml::BadValue | Yaml::Null) {
            problems.push(problem(
                &format!("{base}.{field}"),
                "omit this setting so clients contact the authorization server directly".to_owned(),
            ));
        }
    }
    let issuer = auth["issuer"].as_str();
    if issuer.and_then(http_resource).is_none() {
        problems.push(problem(
            &format!("{base}.issuer"),
            "specify the authorization server issuer".to_owned(),
        ));
    }
    let metadata = &auth["resourceMetadata"];
    let resource = metadata["resource"].as_str();
    if let Some(url) = resource.and_then(http_resource) {
        // The gateway combines the configured authority and the incoming path in its
        // challenge. Only diagnose a path mismatch when the route lists exact paths.
        if let Some(paths) = route["matches"].as_vec()
            && !paths.is_empty()
            && route["policies"]["urlRewrite"].is_badvalue()
            && paths.iter().all(|entry| {
                entry["path"]["exact"]
                    .as_str()
                    .is_some_and(|path| path != url.path())
            })
        {
            problems.push(problem(
                &format!("{base}.resourceMetadata.resource"),
                "use a public MCP URL whose path the route serves".to_owned(),
            ));
        }
    } else {
        problems.push(problem(
            &format!("{base}.resourceMetadata.resource"),
            "specify the public MCP URL without credentials, query or fragment".to_owned(),
        ));
    }
    let matches_only = |values: &Yaml, expected: Option<&str>| {
        let Some([Yaml::String(value)]) = values.as_vec().map(Vec::as_slice) else {
            return false;
        };
        !value.is_empty() && Some(value.as_str()) == expected
    };
    if !matches_only(&auth["audiences"], resource) {
        problems.push(problem(
            &format!("{base}.audiences"),
            "use only the public MCP URL in resourceMetadata.resource".to_owned(),
        ));
    }
    // The gateway copies metadata after setting its defaults and converts keys to snake case.
    if let Some(fields) = metadata.as_hash() {
        for (key, value) in fields {
            let Some(key) = key.as_str() else { continue };
            let conflicting = match key.to_snake_case().as_str() {
                "authorization_servers" => !matches_only(value, issuer),
                "resource" => value.as_str() != resource,
                _ => false,
            };
            if conflicting {
                problems.push(problem(
                    &format!("{base}.resourceMetadata.{key}"),
                    "advertise the configured MCP resource and issuer".to_owned(),
                ));
            }
        }
    }
}

fn http_resource(value: &str) -> Option<http::Uri> {
    value.parse::<http::Uri>().ok().filter(|uri| {
        !value.contains('#')
            && matches!(uri.scheme_str(), Some("https" | "http"))
            && uri
                .authority()
                .is_some_and(|a| !a.host().is_empty() && !a.as_str().contains('@'))
            && uri.query().is_none()
    })
}

/// Every server of an `ai` backend, in priority groups or written alone, needs its own server
/// check.
fn check_ai_backend(ai: &Yaml, base: &str, problems: &mut Vec<Problem>) {
    let Yaml::Array(groups) = &ai["groups"] else {
        // A single server written directly under `ai`.
        check_server(ai, base, problems);
        return;
    };
    for (group_index, group) in groups.iter().enumerate() {
        let Yaml::Array(providers) = &group["providers"] else {
            problems.push(problem(
                &format!("{base}.groups[{group_index}].providers"),
                "must be a list of servers".to_owned(),
            ));
            continue;
        };
        for (index, provider) in providers.iter().enumerate() {
            check_server(
                provider,
                &format!("{base}.groups[{group_index}].providers[{index}]"),
                problems,
            );
        }
    }
}

fn check_server(server: &Yaml, base: &str, problems: &mut Vec<Problem>) {
    let check = &server["policies"]["extAuthz"];
    if matches!(check, Yaml::Hash(_)) {
        require_timeout(check, &format!("{base}.policies.extAuthz"), problems);
        require_context(
            check,
            &format!("{base}.policies.extAuthz"),
            "server",
            None,
            problems,
        );
        let model = &check["protocol"]["grpc"]["metadata"][MODEL_METADATA];
        if !model
            .as_str()
            .is_some_and(|model| SERVER_MODEL_EXPRESSIONS.contains(&model))
        {
            problems.push(problem(
                &format!("{base}.policies.extAuthz.protocol.grpc.metadata.{MODEL_METADATA}"),
                format!(
                    "must be exactly `{}` (or, for KServe, `{}`): the server check compares \
                     agentgateway's own reading of the model with the model the gateway check \
                     routed on",
                    SERVER_MODEL_EXPRESSIONS[0], SERVER_MODEL_EXPRESSIONS[1]
                ),
            ));
        }
    } else {
        problems.push(problem(
            &format!("{base}.policies.extAuthz"),
            "must be set: every model server needs the server check, which applies the policy \
             and budgets before each attempt"
                .to_owned(),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../../examples/agentgateway/config.yaml");

    fn check(text: &str, companion_check: &str) -> Vec<Problem> {
        let endpoints = [
            "http://keycloak:8080/realms/agw-plus",
            "http://keycloak:8080/realms/other",
            "https://keycloak:8080/realms/agw-plus",
            "https://keycloak:8080/realms/team%20west",
            "https://keycloak:8080/realms/team@west",
        ]
        .map(|issuer| {
            (
                issuer.to_owned(),
                format!("{issuer}/protocol/openid-connect/token"),
            )
        });
        check_with_endpoints(text, companion_check, &endpoints)
    }

    /// Replaces the `occurrence`-th (from 0) match of `from` in the example with `to`.
    fn edit(from: &str, to: &str, occurrence: usize) -> String {
        let (start, _) = EXAMPLE
            .match_indices(from)
            .nth(occurrence)
            .unwrap_or_else(|| panic!("the example contains {from:?} {occurrence} times or more"));
        format!(
            "{}{}{}",
            &EXAMPLE[..start],
            to,
            &EXAMPLE[start + from.len()..]
        )
    }

    fn settings(text: &str) -> Vec<String> {
        settings_for(text, DEFAULT_COMPANION_CHECK)
    }

    fn settings_for(text: &str, companion_check: &str) -> Vec<String> {
        check(text, companion_check)
            .into_iter()
            .map(|p| p.setting)
            .collect()
    }

    #[test]
    fn the_example_configuration_passes() {
        assert_eq!(check(EXAMPLE, DEFAULT_COMPANION_CHECK), vec![]);
    }

    #[test]
    fn previous_audio_only_policy_remains_valid() {
        let audio = EXAMPLE
            .replace(MEDIA, AUDIO_ONLY)
            .replace(GATEWAY_MODEL_EXPRESSION, AUDIO_MODEL_EXPRESSION);
        assert!(settings(&audio).is_empty());
        assert!(!settings(&audio.replace(AUDIO_ONLY, MEDIA)).is_empty());
    }

    #[test]
    fn legacy_metadata_only_policy_cannot_forward_bodies() {
        let start = EXAMPLE.find("      conditional:").expect("conditional");
        let host = EXAMPLE[start..]
            .find("        host: companion:9000")
            .expect("upload host")
            + start;
        let fallback = EXAMPLE[host..]
            .find("      - host: companion:9000")
            .expect("fallback")
            + host;
        let end = EXAMPLE[fallback..]
            .find("      # No `cache`")
            .expect("end of policy")
            + fallback;
        let direct = format!(
            "{}{}{}",
            &EXAMPLE[..start],
            &EXAMPLE[host..fallback],
            &EXAMPLE[end..]
        )
        .replace(
            GATEWAY_MODEL_EXPRESSION,
            "has(request.body) ? {'model': json(request.body).model} : {'bodyTooLarge': true}",
        );
        assert!(settings(&direct).is_empty());
        let unsafe_body = direct.replacen(
            "        host: companion:9000",
            "        includeRequestBody: {}\n        host: companion:9000",
            1,
        );
        assert!(!settings(&unsafe_body).is_empty());
    }

    #[test]
    fn multipart_requires_complete_bytes_and_an_unconditional_fallback() {
        let larger = edit("maxBufferSize: 16777216", "maxBufferSize: 33554432", 0);
        assert!(!settings(&larger).is_empty());
        assert!(
            !settings(&larger.replace("maxRequestBytes: 16777216", "maxRequestBytes: 33554432"))
                .is_empty()
        );
        assert!(
            settings(
                &edit("maxBufferSize: 16777216", "maxBufferSize: 8388608", 0)
                    .replace("maxRequestBytes: 16777216", "maxRequestBytes: 8388608")
            )
            .is_empty()
        );
        assert!(
            settings(&edit(
                "      - host: companion:9000",
                "      - host: elsewhere:9000",
                0
            ))
            .contains(&"gateways.default.extAuthz.conditional[1].host".to_owned())
        );
        for (from, to) in [
            ("allowPartialMessage: false", "allowPartialMessage: true"),
            ("maxRequestBytes: 16777216", "maxRequestBytes: 123"),
            ("packAsBytes: true", "packAsBytes: false"),
            (
                "      - host: companion:9000",
                "      - condition: 'false'\n        host: companion:9000",
            ),
            (
                "      - host: companion:9000",
                "      - host: elsewhere:9000",
            ),
        ] {
            assert!(!settings(&edit(from, to, 0)).is_empty(), "{from}");
        }
    }

    #[test]
    fn each_forbidden_setting_is_refused_by_name() {
        let gateway_check = "    extAuthz:\n      conditional:\n      - condition:";
        let cases = [
            // No explicit body size limit.
            (
                edit("    maxBufferSize: 16777216\n", "", 0),
                "frontendPolicies.http.maxBufferSize",
            ),
            // A gateway check without its model entry.
            (
                edit(
                    "            agw-plus: \"has(request.body)",
                    "            agw-plus-removed: \"has(request.body)",
                    0,
                ),
                "gateways.default.extAuthz.conditional[0].protocol.grpc.metadata.agw-plus",
            ),
            // A server check whose model is the routed model header, not agentgateway's own.
            (
                edit(
                    "\"{'model': llm.requestModel}\"",
                    "\"{'model': request.headers['x-agw-plus-model']}\"",
                    0,
                ),
                "routes[1].backends[0].ai.groups[0].providers[0].policies.extAuthz.protocol.grpc.metadata.agw-plus",
            ),
            // A gateway check model entry that does not mark a body over the limit.
            (
                edit(
                    "has(request.body) ? (request.path == '/v1/audio/speech' && (jwt != null || apiKey != null) ? (size(request.body) <= 16777216 ? {'model': json(request.body).model, 'input': json(request.body).input} : {'bodyTooLarge': true}) : request.path == '/v1/images/generations' && (jwt != null || apiKey != null) ? {'model': json(request.body).model, 'size': has(json(request.body).size) ? json(request.body).size : 'auto', 'quality': has(json(request.body).quality) ? json(request.body).quality : 'auto', 'n': has(json(request.body).n) ? json(request.body).n : 1} : {'model': json(request.body).model}) : {'bodyTooLarge': true}",
                    "{'model': json(request.body).model}",
                    0,
                ),
                "gateways.default.extAuthz.conditional[0].protocol.grpc.metadata.agw-plus",
            ),
            // A gateway check that allows requests when the companion service fails.
            (
                edit("failureMode: deny", "failureMode: allow", 0),
                "gateways.default.extAuthz.conditional[0].failureMode",
            ),
            // A server check that allows requests on failure.
            (
                edit("failureMode: deny", "failureMode: allow", 1),
                "routes[1].backends[0].ai.groups[0].providers[0].policies.extAuthz.failureMode",
            ),
            // A decision cache on the gateway check.
            (
                edit(
                    "        failureMode: deny\n        policies: &check-timeout",
                    "        failureMode: deny\n        cache: {}\n        policies: &check-timeout",
                    0,
                ),
                "gateways.default.extAuthz.conditional[0].cache",
            ),
            // No gateway check.
            (
                edit(
                    gateway_check,
                    "    extAuthzRemoved:\n      conditional:\n      - condition:",
                    0,
                ),
                "gateways.default.extAuthz",
            ),
            // No timeout on the gateway check.
            (
                edit("requestTimeout: 600ms", "otherTimeout: 600ms", 0),
                "gateways.default.extAuthz.conditional[0].policies.http.requestTimeout",
            ),
            // A model server without its server check.
            (
                edit(
                    "          policies:\n            # The server check,",
                    "          policiesRemoved:\n            # The server check,",
                    0,
                ),
                "routes[1].backends[0].ai.groups[0].providers[0].policies.extAuthz",
            ),
            // No token verification.
            (
                edit("    jwtAuth:\n", "    jwtAuthRemoved:\n", 0),
                "gateways.default.jwtAuth",
            ),
            // The admin interface on every interface.
            (
                edit("adminAddr: 127.0.0.1:15000", "adminAddr: 0.0.0.0:15000", 0),
                "config.adminAddr",
            ),
            // An MCP backend.
            (
                edit(
                    "  backends:\n  - host: companion:9100",
                    "  backends:\n  - mcp: {targets: []}",
                    0,
                ),
                "routes[0].backends[0].mcp",
            ),
            // A plain backend that is not the companion service.
            (
                edit(
                    "  - host: companion:9100",
                    "  - host: mock-model-premium:8000",
                    0,
                ),
                "routes[0].backends[0].host",
            ),
            // A section the check does not understand.
            (format!("{EXAMPLE}\nbinds: []\n"), "binds"),
            // A gateway check whose identity comes from something other than the verified token.
            (
                edit(
                    "agw-plus-token: &token-entry \"{'claims': jwt}\"",
                    "agw-plus-token: &token-entry \"{'claims': {'sub': request.headers['x-user']}}\"",
                    0,
                ),
                "gateways.default.extAuthz.conditional[0].protocol.grpc.metadata.agw-plus-token",
            ),
            // A server check sending an entry the companion service does not read.
            (
                edit(
                    "agw-plus-key: *key-entry\n",
                    "agw-plus-key: *key-entry\n                    agw-plus-extra: \"{}\"\n",
                    0,
                ),
                "routes[1].backends[0].ai.groups[0].providers[0].policies.extAuthz.protocol.grpc.metadata.agw-plus-extra",
            ),
            // A server check labelled as the gateway check, which would skip the budgets.
            (
                edit(
                    "context: {server: general-primary}",
                    "context: {check: gateway}",
                    0,
                ),
                "routes[1].backends[0].ai.groups[0].providers[0].policies.extAuthz.protocol.grpc.context",
            ),
            // A server check carrying both labels.
            (
                edit(
                    "context: {server: general-primary}",
                    "context: {server: general-primary, check: gateway}",
                    0,
                ),
                "routes[1].backends[0].ai.groups[0].providers[0].policies.extAuthz.protocol.grpc.context",
            ),
            // A gateway check labelled as a server check.
            (
                edit(
                    "context: {check: gateway}",
                    "context: {server: general-primary}",
                    0,
                ),
                "gateways.default.extAuthz.conditional[0].protocol.grpc.context",
            ),
            // A gateway check sent somewhere other than the companion service.
            (
                edit(
                    "        host: companion:9000",
                    "        host: other:9000",
                    0,
                ),
                "gateways.default.extAuthz.conditional[0].host",
            ),
            // A gateway check sent to the companion service's host but not its check port.
            (
                edit(
                    "        host: companion:9000",
                    "        host: companion:9100",
                    0,
                ),
                "gateways.default.extAuthz.conditional[0].host",
            ),
            // A server check sent somewhere other than the companion service.
            (
                edit(
                    "              host: companion:9000",
                    "              host: mock-model-premium:9000",
                    0,
                ),
                "routes[1].backends[0].ai.groups[0].providers[0].policies.extAuthz.host",
            ),
            // A server check with no address of its own.
            (
                edit(
                    "              host: companion:9000\n",
                    "              notHost: companion:9000\n",
                    3,
                ),
                "routes[3].backends[0].ai.groups[0].providers[0].policies.extAuthz.host",
            ),
            // Sign-in that refuses API keys.
            (
                edit("mode: optional", "mode: strict", 0),
                "gateways.default.jwtAuth.mode",
            ),
            // Sign-in relying on agentgateway's default mode instead of stating it.
            (
                edit("      mode: optional\n", "", 0),
                "gateways.default.jwtAuth.mode",
            ),
            // Sign-in that lets a request with an invalid token through without its claims.
            (
                edit("mode: optional", "mode: permissive", 0),
                "gateways.default.jwtAuth.mode",
            ),
            // Tokens read from somewhere other than the Authorization header.
            (
                edit(
                    "      mode: optional\n",
                    "      mode: optional\n      location: {header: {name: x-token}}\n",
                    0,
                ),
                "gateways.default.jwtAuth.location",
            ),
            // API key checks that refuse every token, or let an unknown key through.
            (
                edit("mode: optional", "mode: strict", 1),
                "gateways.default.apiKey.mode",
            ),
            (
                edit("mode: optional", "mode: permissive", 1),
                "gateways.default.apiKey.mode",
            ),
            (
                edit("      mode: optional\n", "", 1),
                "gateways.default.apiKey.mode",
            ),
            // API keys read from the token's header, or from the default location (also it).
            (
                edit("name: x-api-key", "name: Authorization", 0),
                "gateways.default.apiKey.location",
            ),
            (
                edit("      location:\n", "      locationRemoved:\n", 0),
                "gateways.default.apiKey.location",
            ),
            // A header name agentgateway would take from an environment variable.
            (
                edit("name: x-api-key", "name: x-${KEY_HEADER}", 0),
                "gateways.default.apiKey.location",
            ),
            (
                edit(
                    "          name: x-api-key\n",
                    "          name: x-api-key\n        queryParameter: {name: key}\n",
                    0,
                ),
                "gateways.default.apiKey.location",
            ),
        ];
        for (text, setting) in cases {
            assert_ne!(text, EXAMPLE);
            let found = settings(&text);
            assert!(
                found.iter().any(|found| found == setting),
                "{setting} not refused; problems: {found:?}"
            );
        }
    }

    #[test]
    fn backends_that_skip_the_server_check_are_refused() {
        // Each replaces the companion service's own backend, the one plain backend allowed.
        for (backend, setting) in [
            // A dynamic backend, whose target comes from the request.
            ("dynamic: {}", "routes[0].backends[0]"),
            (
                "dynamic: {target: 'request.headers[\"x-target\"]'}",
                "routes[0].backends[0]",
            ),
            // agentgateway's own admin interface, which has no sign-in.
            ("internal: forward", "routes[0].backends[0]"),
            // A backend named in another section, a service, and an AWS agent runtime.
            ("backend: elsewhere", "routes[0].backends[0]"),
            (
                "service: {name: default/model, port: 80}",
                "routes[0].backends[0]",
            ),
            (
                "aws: {agentCore: {agentRuntimeArn: example}}",
                "routes[0].backends[0]",
            ),
            // MCP.
            ("mcp: {targets: []}", "routes[0].backends[0].mcp"),
        ] {
            let text = edit("  - host: companion:9100", &format!("  - {backend}"), 0);
            let found = settings(&text);
            assert!(
                found.iter().any(|found| found == setting),
                "{backend}: {found:?}"
            );
        }
    }

    #[test]
    fn mcp_routes_have_one_resource_and_advertise_the_issuer() {
        let auth = "mode: strict
issuer: https://id.example
audiences: [https://gateway.example/mcp]
resourceMetadata:
  resource: https://gateway.example/mcp
  scopesSupported: [tools]";
        let check = |text: &str| {
            let documents = YamlLoader::load_from_str(text).expect("valid YAML");
            let mut problems = Vec::new();
            let routes = YamlLoader::load_from_str(
                "matches: [{path: {exact: /mcp}}, {path: {exact: /.well-known/oauth-protected-resource/mcp}}]"
            ).expect("valid route");
            check_mcp_authentication(&documents[0], &routes[0], "auth", &mut problems);
            problems
                .into_iter()
                .map(|problem| problem.setting)
                .collect::<Vec<_>>()
        };
        assert!(check(auth).is_empty());
        assert!(check(&auth.replace("mode: strict\n", "")).is_empty());
        assert!(
            check(&format!(
                "{auth}\n  authorizationServers: [https://id.example]"
            ))
            .is_empty()
        );
        for (from, to, field) in [
            ("mode: strict", "mode: optional", "mode"),
            ("mode: strict", "provider: {keycloak: {}}", "provider"),
            ("mode: strict", "clientId: demo", "clientId"),
            ("issuer: https://id.example", "issuer: ''", "issuer"),
            (
                "https://gateway.example/mcp",
                "https://gateway.example/tools",
                "resourceMetadata.resource",
            ),
            ("audiences: [https://gateway.example/mcp]", "", "audiences"),
            ("[https://gateway.example/mcp]", "[]", "audiences"),
            (
                "[https://gateway.example/mcp]",
                "[https://other.example]",
                "audiences",
            ),
            (
                "[https://gateway.example/mcp]",
                "[https://gateway.example/mcp, other]",
                "audiences",
            ),
            (
                "resource: https://gateway.example/mcp",
                "",
                "resourceMetadata.resource",
            ),
            (
                "resource: https://gateway.example/mcp",
                "resource: ''",
                "resourceMetadata.resource",
            ),
            (
                "https://gateway.example/mcp",
                "relative",
                "resourceMetadata.resource",
            ),
            (
                "scopesSupported: [tools]",
                "authorizationServers: [https://other.example]",
                "resourceMetadata.authorizationServers",
            ),
            (
                "scopesSupported: [tools]",
                "authorization_servers: []",
                "resourceMetadata.authorization_servers",
            ),
            (
                "scopesSupported: [tools]",
                "Resource: https://other.example",
                "resourceMetadata.Resource",
            ),
        ] {
            assert!(
                check(&auth.replace(from, to)).contains(&format!("auth.{field}")),
                "{field}"
            );
        }
        let missing = edit("  - host: companion:9100", "  - mcp: {targets: []}", 0);
        assert!(settings(&missing).contains(&"routes[0].policies.mcpAuthentication".to_owned()));
    }

    #[test]
    fn mcp_agent_to_agent_and_mirrored_traffic_are_refused() {
        for (policy, setting) in [
            ("a2a: {}", "routes[0].policies.a2a"),
            (
                "mcpAuthorization: {rules: []}",
                "routes[0].policies.mcpAuthorization",
            ),
            (
                "mcpAuthentication: {}",
                "routes[0].policies.mcpAuthentication",
            ),
            (
                "requestMirror: {backend: {host: mock-model-premium:8000}, percentage: 1.0}",
                "routes[0].policies.requestMirror",
            ),
        ] {
            let text = edit(
                "- name: companion-paths\n",
                &format!("- name: companion-paths\n  policies:\n    {policy}\n"),
                0,
            );
            let found = settings(&text);
            assert!(
                found.iter().any(|found| found == setting),
                "{policy}: {found:?}"
            );
        }
    }

    /// agentgateway's own MCP access rules are refused with a reason of their own, which stays
    /// when MCP settings become allowed: Cedar is the only place MCP access is decided.
    #[test]
    fn agentgateways_own_mcp_access_rules_are_refused_for_good() {
        for (policy, setting, reason) in [
            (
                "mcpAuthorization: {rules: ['true']}",
                "routes[0].policies.mcpAuthorization",
                "Cedar",
            ),
            (
                "mcpGuardrails: {processors: [{kind: expression, reject: no}, \
                 {kind: remote, host: 'companion:9000'}, {host: elsewhere}]}",
                "routes[0].policies.mcpGuardrails.processors[0].kind",
                "expression",
            ),
            (
                "mcpGuardrails: {processors: [{kind: expression, reject: no}, \
                 {kind: remote, host: 'companion:9000'}, {host: elsewhere}]}",
                "routes[0].policies.mcpGuardrails.processors[2].kind",
                "expression",
            ),
        ] {
            let text = edit(
                "- name: companion-paths\n",
                &format!("- name: companion-paths\n  policies:\n    {policy}\n"),
                0,
            );
            let problems = check(&text, DEFAULT_COMPANION_CHECK);
            let found = problems
                .iter()
                .find(|found| found.setting == setting)
                .unwrap_or_else(|| panic!("{policy}: {problems:?}"));
            assert!(found.rule.contains(reason), "{found}");
            assert!(
                !problems
                    .iter()
                    .any(|found| found.setting.ends_with("processors[1].kind")),
                "a remote processor is not refused for its kind: {problems:?}"
            );
        }
    }

    /// Logging, tracing, and metrics expressions may name the MCP call but not read its
    /// arguments or result, wherever those settings are written.
    #[test]
    fn telemetry_never_reads_tool_arguments_or_results() {
        for expression in [
            "mcp.tool.arguments",
            "mcp.tool.arguments.query",
            "mcp.tool.result",
            "mcp.tool",
            "mcp",
            "json(mcp)",
            "mcp.params.arguments",
            "mcp.result",
            "mcp['tool']['arguments']",
            "mcp.tool['arguments']",
            "mcp.tool.name + string(mcp.tool.result)",
            "has(mcp.tool.arguments) ? 'yes' : 'no'",
            "mcp.toolsList",
            "'query' in.mcp.tool.arguments",
            "'x' in.request.body.split(',')",
            "0in.request.body.split(',').size() > 0",
            "0x1in.request.body",
            "has(request.body.mcp.methodName)",
            "1uin.response.body",
            "1e3in.mcp.tool.result",
            // A field named `mcp` of something else counts too: this check cannot tell.
            "llm.mcp",
            "0-mcp.tool.arguments.amount",
            ".mcp.tool.result",
            "'mcp.tool.name' + mcp.tool.result",
            "json(request.body).params.arguments.query",
            "string(response.body)",
            "json(request)",
        ] {
            assert!(reads_tool_payload(expression), "{expression}");
            for (section, setting) in [
                (
                    format!(
                        "frontendPolicies:\n  accessLog:\n    add:\n      field: \"{expression}\"\n"
                    ),
                    "frontendPolicies.accessLog.add.field",
                ),
                (
                    format!(
                        "config:\n  tracing:\n    fields:\n      add:\n        field: \"{expression}\"\n"
                    ),
                    "config.tracing.fields.add.field",
                ),
                (
                    format!(
                        "config:\n  metrics:\n    fields:\n      add:\n        field: \"{expression}\"\n"
                    ),
                    "config.metrics.fields.add.field",
                ),
                (
                    format!("config:\n  standardAttributes:\n    user: \"{expression}\"\n"),
                    "config.standardAttributes.user",
                ),
                (
                    format!(
                        "config:\n  logging:\n    fields:\n      add:\n        field: \"{expression}\"\n"
                    ),
                    "config.logging.fields.add.field",
                ),
            ] {
                let found = settings(&section);
                assert!(
                    found.iter().any(|found| found == setting),
                    "{expression}: {found:?}"
                );
            }
        }
        for expression in [
            "mcp.methodName",
            "mcp.tool.name",
            "mcp.tool.target",
            "mcp.target.name",
            "mcp.sessionId",
            "mcp.resource.name",
            "mcp.tool.name.size() > 0",
            "jwt.sub",
            "request.headers['x-mcp-route']",
            "mcpTarget",
            "'mcp-servers'",
            "\"mcp.tool.arguments\" + jwt.sub",
            "'it\\'s mcp' + jwt.sub",
            "mcp.resource ['name']",
            "request.headers['x-request-id']",
            "apiKey.request",
            "response.code",
        ] {
            assert!(!reads_tool_payload(expression), "{expression}");
        }
        // Addresses and other settings are not expressions written into logs.
        let collector = edit(
            "      host: otel-collector:4317",
            "      host: mcp.example.org:4317",
            0,
        );
        assert_eq!(settings(&collector), Vec::<String>::new());
        assert!(
            !settings("config:\n  tracing:\n    otlpEndpoint: mcp.example.org:4317\n")
                .iter()
                .any(|found| found.starts_with("config.tracing")),
        );
        // A field may be called anything, `host` included.
        let host_field = edit(
            "agw_plus.api_key.team: 'apiKey.team'",
            "host: mcp.tool.arguments.query",
            0,
        );
        assert!(settings(&host_field).contains(&"frontendPolicies.accessLog.add.host".to_owned()));
        // Sampling and filter expressions count too.
        assert!(
            settings("config:\n  tracing:\n    randomSampling: has(mcp.tool.arguments)\n")
                .contains(&"config.tracing.randomSampling".to_owned())
        );
        // Triple-quoted and raw strings end where CEL ends them.
        assert!(reads_tool_payload(
            "\'\'\'caller's query \'\'\' + mcp.tool.arguments.query"
        ));
        assert!(reads_tool_payload("r'a\\' + mcp.tool.result"));
        assert!(!reads_tool_payload(
            "\"\"\"mcp.tool.result \" \"\"\" + jwt.sub"
        ));
        // A comment ends at its line, whatever it holds.
        assert!(reads_tool_payload(
            "// the caller's query\nmcp.tool.arguments.query"
        ));
        assert!(!reads_tool_payload("// mcp.tool.arguments\njwt.sub"));
        // A gateway or route named after a telemetry section is not one.
        let named = edit("  default:\n", "  metrics:\n", 0);
        assert!(
            !settings(&named)
                .iter()
                .any(|found| found.contains("metadata.agw-plus") && !found.contains("token")),
            "{:?}",
            settings(&named)
        );
        assert_eq!(
            settings("routes:\n- name: mcp\n  matches: [{path: {exact: \"/mcp\"}}]\n")
                .iter()
                .filter(|found| found.contains("name") || found.contains("matches"))
                .count(),
            0,
            "only telemetry settings are read for tool arguments"
        );
    }

    fn with_route_policy(policy: &str) -> String {
        edit(
            "- name: companion-paths\n",
            &format!("- name: companion-paths\n  policies:\n    {policy}\n"),
            0,
        )
    }

    /// A server never receives the caller's own token, and a stored key is a file from the
    /// secret store, never written in the configuration or computed from the request.
    #[test]
    fn servers_get_their_own_credential_never_the_callers_token() {
        for (policy, setting) in [
            (
                "backendAuth: {passthrough: {}}",
                "routes[0].policies.backendAuth.passthrough",
            ),
            ("backendAuth: passthrough", "routes[0].policies.backendAuth"),
            (
                "backendAuth: {key: {value: {file: /run/secrets/k}, key: inline}}",
                "routes[0].policies.backendAuth.key",
            ),
            (
                "backendAuth: {key: inline-secret}",
                "routes[0].policies.backendAuth.key",
            ),
            (
                "backendAuth: {key: {value: inline-secret}}",
                "routes[0].policies.backendAuth.key.value",
            ),
            (
                "backendAuth: {key: {expression: 'request.headers[\"x-key\"]'}}",
                "routes[0].policies.backendAuth.key.expression",
            ),
            (
                "backendAuth: {key: {expression: jwt.rawToken.unredacted()}}",
                "routes[0].policies.backendAuth.key.expression",
            ),
            (
                "backendAuth: {credentials: [{location: {header: {name: x-key}}, key: inline}]}",
                "routes[0].policies.backendAuth.credentials[0].key",
            ),
            (
                "backendAuth: {credentials: [{location: {header: {name: x-key}}, expression: jwt.sub}]}",
                "routes[0].policies.backendAuth.credentials[0].expression",
            ),
            (
                "backendAuth: {credentials: {location: {header: {name: x-key}}, key: inline}}",
                "routes[0].policies.backendAuth.credentials",
            ),
            (
                "backendAuth: {credentials: [inline-secret]}",
                "routes[0].policies.backendAuth.credentials[0]",
            ),
            (
                "backendAuth: {credentials: [{location: {header: {name: x-key}}, value: inline}]}",
                "routes[0].policies.backendAuth.credentials[0]",
            ),
        ] {
            let found = settings(&with_route_policy(policy));
            assert!(
                found.iter().any(|found| found == setting),
                "{policy}: {found:?}"
            );
        }
        for policy in [
            "backendAuth: {key: {file: /run/secrets/tickets.rawToken}}",
            "backendAuth: {key: {file: /run/secrets/server-key}}",
            "backendAuth: {key: {value: {file: /run/secrets/server-key}, location: {header: {name: x-api-key}}}}",
            "backendAuth: {credentials: [{location: {header: {name: x-key}}, key: {file: /run/secrets/k}}]}",
            "backendAuth: {oauthTokenExchange: {host: 'keycloak:8080', path: /realms/agw-plus/protocol/openid-connect/token, \
             subjectToken: {source: {expression: jwt.rawToken.unredacted()}}, audiences: [server]}}",
        ] {
            let found = settings(&with_route_policy(policy));
            assert!(found.is_empty(), "{policy}: {found:?}");
        }
    }

    #[test]
    fn only_the_verified_exchange_and_identity_checks_may_use_the_token() {
        for expression in [
            "jwt.rawToken.unredacted()",
            "jwt. rawToken",
            "jwt['raw' + 'Token']",
            "jwt['rawToken']",
            "jwt[claim]",
            "null != jwt.rawToken",
            "null != jwt['rawToken']",
            "json(jwt)",
            ".jwt.rawToken",
            "x in .jwt.rawToken",
            "0in .jwt.rawToken",
            "0x1in .jwt.rawToken",
            "jwt.size()",
            "jwt . size ()",
            "(jwt).rawToken",
        ] {
            let text = edit(
                "agw_plus.api_key.team: 'apiKey.team'",
                &format!("agw_plus.api_key.team: \"{expression}\""),
                0,
            );
            assert!(
                settings(&text)
                    .iter()
                    .any(|p| p.ends_with("add.agw_plus.api_key.team")),
                "{expression}"
            );
            for policy in [
                format!("transformations: {{response: {{body: \"{expression}\"}}}}"),
                format!("transformations: {{response: {{set: {{name: \"{expression}\"}}}}}}"),
                format!("ai: {{transformations: {{name: \"{expression}\"}}}}"),
                format!("requestHeaderModifier: {{set: {{name: \"{expression}\"}}}}"),
                format!(
                    "mcpGuardrails: {{processors: [{{kind: remote, host: 'companion:9000', metadata: {{value: \"{expression}\"}}}}]}}"
                ),
            ] {
                let found = settings(&with_route_policy(&policy));
                assert!(
                    found.iter().any(|p| p.ends_with(".body")
                        || p.ends_with(".name")
                        || p.ends_with(".value")),
                    "{found:?}"
                );
            }
        }
        assert!(
            settings(&edit(
                "    jwtAuth:\n",
                "    jwtAuth:\n      preserveToken: true\n",
                0
            ))
            .iter()
            .any(|p| p.ends_with(".preserveToken"))
        );
        assert!(settings(&edit("name: group-general", "name: group-jwt-primary", 0)).is_empty());
    }

    #[test]
    fn authorization_predicates_decide_without_forwarding_credentials() {
        let predicate = r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ in ["at+jwt", "application/at+jwt"]"#;
        for rule in [
            format!("'{predicate}'"),
            format!("{{allow: '{predicate}'}}"),
        ] {
            let policy = format!("authorization: {{rules: [{rule}]}}");
            assert!(settings(&with_route_policy(&policy)).is_empty());
        }
    }

    #[test]
    fn optional_sign_in_and_yaml_line_breaks_keep_the_same_subject() {
        let text = edit(
            "source: {expression: jwt.rawToken.unredacted()}",
            "source:\n                    expression: |\n                      jwt.rawToken.unredacted()",
            0,
        );
        assert!(settings(&text).is_empty());
        for expression in [
            "{'signedIn': null != jwt}",
            "jwt['https://example.org/team']",
        ] {
            let policy = format!("transformations: {{response: {{body: \"{expression}\"}}}}");
            assert!(settings(&with_route_policy(&policy)).is_empty());
        }
        for condition in [
            "jwt != null ? jwt.sub : 'anonymous'",
            "jwt == null ? 'anonymous' : jwt.sub",
            "null != jwt ? jwt['team-id'] : 'anonymous'",
            "null == jwt ? 'anonymous' : jwt['team-id']",
        ] {
            let log = edit(
                "agw_plus.api_key.team: 'apiKey.team'",
                &format!("agw_plus.api_key.team: \"{condition}\""),
                0,
            );
            assert!(settings(&log).is_empty());
            let raw = log
                .replace("jwt.sub", "jwt.rawToken")
                .replace("jwt['team-id']", "jwt['rawToken']");
            assert!(!settings(&raw).is_empty());
        }
    }

    #[test]
    fn trusted_endpoints_are_independent_of_the_configured_destination() {
        let issuer = "http://keycloak:8080/realms/agw-plus";
        let mut text = EXAMPLE
            .replace("host: keycloak:8080", "host: https://login.example")
            .replace(
                "path: /realms/agw-plus/protocol/openid-connect/token",
                "path: /custom/exchange",
            );
        let trusted = [(
            issuer.to_owned(),
            "https://login.example/custom/exchange".to_owned(),
        )];
        let valid = |config: &str| {
            check_with_endpoints(config, DEFAULT_COMPANION_CHECK, &trusted).is_empty()
        };
        assert!(valid(&text));
        assert!(
            super::check(&text, DEFAULT_COMPANION_CHECK)
                .iter()
                .any(|p| p.rule.contains("--token-endpoint"))
        );
        assert!(!valid(
            &text.replace("https://login.example", "http://login.example")
        ));
        assert!(!valid(
            &text.replace("https://login.example", "login.example:443")
        ));
        assert!(!valid(&text.replace("/custom/exchange", "/token")));
        text = text.replace("host: https://login.example", "host: login.example:443\n                policies: {backendTLS: {root: /etc/ca.pem, hostname: login.example}, http: {requestTimeout: 2s}}");
        assert!(valid(&text));
        let wrong_name = text.replace("hostname: login.example", "hostname: other.example");
        assert!(
            check_with_endpoints(&wrong_name, DEFAULT_COMPANION_CHECK, &trusted)
                .iter()
                .any(|p| p.rule.contains("hostname"))
        );
        let same_name = text.replace(
            "hostname: login.example",
            "subjectAltNames: [login.example]",
        );
        assert!(valid(&same_name));
        assert!(!valid(
            &same_name.replace("[login.example]", "[login.example, other.example]")
        ));
    }

    #[test]
    fn provider_options_and_route_verification_preserve_the_verified_caller() {
        let options = "audiences: [premium]\n                policies: {}\n                resources: []\n                additionalParams: {tenant: jwt.sub}";
        let text = edit("audiences: [premium]", options, 0);
        assert!(settings(&text).is_empty());
        for name in ["requested_subject", "subject_token", "audience", "resource"] {
            assert!(
                !settings(&text.replace("tenant: jwt.sub", &format!("{name}: jwt.sub"))).is_empty()
            );
        }
        assert!(!settings(&text.replace("tenant: jwt.sub", "tenant: jwt.rawToken")).is_empty());
        let policy = "jwtAuth: {issuer: 'http://keycloak:8080/realms/agw-plus', audiences: [agw-plus-gateway]}";
        assert!(settings(&with_route_policy(policy)).is_empty());
        let anchor = "    retry: *retry-server-errors\n    ai: *openai-paths";
        let on_exchange = edit(anchor, &format!("    {policy}\n{anchor}"), 0);
        assert!(settings(&on_exchange).is_empty());
        let conflicting = on_exchange.replace(policy, &policy.replace("/agw-plus'", "/other'"));
        assert_eq!(settings(&conflicting), ["routes[2].policies.jwtAuth"]);
        let no_exchange = with_route_policy(policy);
        let no_exchange = no_exchange
            .split_once("- name: group-premium")
            .expect("exchange routes")
            .0;
        assert!(super::check(no_exchange, DEFAULT_COMPANION_CHECK).is_empty());
    }

    #[test]
    fn exchanges_are_scoped_to_the_sign_in_issuer() {
        let start = EXAMPLE.find("      issuer:").expect("example issuer");
        let end = EXAMPLE[start..].find("    apiKey:").expect("next policy") + start;
        let mut listed = EXAMPLE[..start].to_owned();
        listed.push_str("      providers:\n");
        for line in EXAMPLE[start..end].lines() {
            if let Some(value) = line.strip_prefix("      issuer:") {
                listed.push_str("      - issuer:");
                listed.push_str(value);
            } else {
                listed.push_str("  ");
                listed.push_str(line);
            }
            listed.push('\n');
        }
        listed.push_str(&EXAMPLE[end..]);
        assert!(settings(&listed).is_empty());
        assert!(!settings(&listed.replace("agw-plus-gateway]", "premium]")).is_empty());
        for (from, to) in [
            ("host: keycloak:8080", "host: other:8080"),
            ("host: keycloak:8080", "host: keycloak:8443"),
            (
                "path: /realms/agw-plus/protocol/openid-connect/token",
                "path: /realms/other/token",
            ),
            (
                "path: /realms/agw-plus/protocol/openid-connect/token",
                "path: /realms/agw-plus/../other/token",
            ),
            (
                "issuer: http://keycloak:8080/realms/agw-plus",
                "issuer: invalid",
            ),
            (
                "issuer: http://keycloak:8080/realms/agw-plus",
                "issuer: https://keycloak:8080/realms/agw-plus",
            ),
            (
                "host: keycloak:8080",
                "host: keycloak:8080\n                backend: other",
            ),
        ] {
            let found = settings(&edit(from, to, 0));
            assert!(
                found.iter().any(|p| p.ends_with(".oauthTokenExchange")),
                "{to}: {found:?}"
            );
        }
        let secure = EXAMPLE.replace("issuer: http:", "issuer: https:").replace(
            "host: keycloak:8080",
            "host: keycloak:8080\n                policies: {backendTLS: {}}",
        );
        assert!(settings(&secure).is_empty());
        let encoded = secure.replace("/realms/agw-plus", "/realms/team%20west");
        assert!(settings(&encoded).is_empty());
        assert!(settings(&secure.replace("/realms/agw-plus", "/realms/team@west")).is_empty());
        assert!(
            !settings(&secure.replace("host: keycloak:8080", "host: user@keycloak:8080"))
                .is_empty()
        );
        for host in ["false", "true"] {
            let tls = format!("backendTLS: {{insecure: false, insecureHost: {host}}}");
            assert_eq!(
                settings(&secure.replace("backendTLS: {}", &tls)).is_empty(),
                host == "false"
            );
        }
        assert!(
            settings(&secure.replace("backendTLS: {}", "backendTLS: {insecure: false}")).is_empty()
        );
        assert!(
            !settings(&secure.replace("backendTLS: {}", "backendTLS: {insecure: true}")).is_empty()
        );
    }

    #[test]
    fn literal_gateway_and_server_names_are_not_policies_or_expressions() {
        let labels = EXAMPLE
            .replace("otel-collector:4317", "otel-jwt-collector:4317")
            .replace(
                "team: ml-platform",
                "team: group-jwt-primary\n          authorization: group-jwt-primary",
            )
            .replace(
                "agw_plus.api_key.team: 'apiKey.team'",
                "agw_plus.api_key.team: \"jwt.sub + '-jwt-user' + apiKey.jwt // jwt.rawToken\"",
            );
        assert!(settings(&labels).is_empty());
        let route =
            with_route_policy("apiKey: {keys: [{metadata: {authorization: group-jwt-primary}}]}");
        assert!(settings(&route).is_empty());
        let single = edit(
            "  - host: companion:9100",
            "  - ai: {name: group-jwt-primary}",
            0,
        );
        let found = settings(&single);
        assert!(found.iter().any(|p| p.ends_with(".ai.policies.extAuthz")));
        assert!(!found.iter().any(|p| p.ends_with(".ai.name")));
        for name in ["jwtAuth", "policies", "metadata"] {
            let text = edit("  default:\n    port:", &format!("  {name}:\n    port:"), 0)
                .replace("general-primary", "group-jwt-primary")
                .replace("exact: general", "exact: group-jwt-primary");
            assert!(settings(&text).is_empty(), "{name}");
        }
    }

    #[test]
    fn exchanges_cannot_change_the_caller_or_add_targets() {
        assert!(
            settings(&edit(
                "audiences: [premium]",
                "audiences: ['Premium Service']",
                0
            ))
            .is_empty()
        );
        for source in [
            "{header: {name: x-other}}",
            "{}",
            "{expression: jwt.sub}",
            "{expression: jwt.rawToken.unredacted(), header: {name: x-other}}",
        ] {
            let found = settings(&edit("{expression: jwt.rawToken.unredacted()}", source, 0));
            assert!(
                found.iter().any(|p| p.ends_with(".subjectToken.source")),
                "{found:?}"
            );
        }
        for (targets, field) in [
            ("audiences: [agw-plus-gateway]", "audiences"),
            (
                "audiences: [premium]\n                additionalParams: {resource: other}",
                "additionalParams",
            ),
            ("audiences: [premium, other]", "audiences"),
            ("audiences: ['   ']", "audiences"),
            (
                "audiences: [premium]\n                resources: [other]",
                "resources",
            ),
        ] {
            let found = settings(&edit("audiences: [premium]", targets, 0));
            let suffix = format!(".oauthTokenExchange.{field}");
            assert!(found.iter().any(|p| p.ends_with(&suffix)), "{found:?}");
        }
    }

    #[test]
    fn shared_routes_check_every_gateways_sign_in_audiences() {
        let (before, check) = EXAMPLE
            .split_once("\n    extAuthz:\n")
            .expect("gateway check");
        let (check, routes) = check.split_once("\nroutes:\n").expect("example routes");
        let other = format!(
            "  other:\n    port: 3001\n    jwtAuth:\n      mode: optional\n      issuer: http://keycloak:8080/realms/agw-plus\n      audiences: [premium]\n    extAuthz: &shared-check\n{check}"
        );
        let header = before.replace("gateways:\n", &format!("gateways:\n{other}\n"));
        let text = format!("{header}\n    extAuthz: *shared-check\n\nroutes:\n{routes}");
        assert!(
            settings(&text.replacen("audiences: [premium]", "audiences: [another]", 1)).is_empty()
        );
        let (header, routes) = text.split_once("\nroutes:\n").expect("example routes");
        let local = format!(
            "{header}\n    routes:\n{}",
            routes
                .lines()
                .map(|line| format!("    {line}\n"))
                .collect::<String>()
        );
        assert!(
            settings(&local)
                .iter()
                .any(|p| p.starts_with("gateways.default.routes")
                    && p.ends_with(".oauthTokenExchange.audiences"))
        );
        let multiple = local.replacen(
            "issuer: http://keycloak:8080/realms/agw-plus\n      audiences: [premium]",
            "providers: [{issuer: 'http://keycloak:8080/realms/agw-plus', audiences: [premium]}]",
            1,
        );
        assert!(
            settings(&multiple)
                .iter()
                .any(|p| p.ends_with(".oauthTokenExchange.audiences"))
        );
        assert!(
            settings(&multiple.replacen("audiences: [premium]", "audiences: [another]", 1))
                .is_empty()
        );
        let mixed = local
            .replacen("issuer: http://keycloak:8080/realms/agw-plus", "", 1)
            .replacen("host: keycloak:8080", "host: wrong:8080", 1);
        let errors = settings(&mixed);
        assert!(errors.iter().any(|p| p == "gateways.other.jwtAuth.issuer"));
        assert!(errors.iter().any(|p| p.ends_with(".oauthTokenExchange")));
        let ambiguous = mixed
            .replace("host: wrong:8080", "host: keycloak:8080")
            .replacen(
                "issuer: http://keycloak:8080/realms/agw-plus",
                "providers: []",
                1,
            );
        assert!(
            settings(&ambiguous)
                .iter()
                .any(|p| p == "gateways.default.jwtAuth.providers")
        );
        let independent = local.replacen(
            "issuer: http://keycloak:8080/realms/agw-plus",
            "issuer: http://keycloak:8080/realms/other",
            1,
        );
        assert!(settings(&independent).is_empty());
        let found = settings(&text);
        assert!(
            found
                .iter()
                .any(|p| p.ends_with(".oauthTokenExchange.audiences"))
        );
        assert!(!found.iter().any(|p| p.ends_with(".oauthTokenExchange")));
        assert!(
            settings(&text.replacen(
                "issuer: http://keycloak:8080/realms/agw-plus",
                "issuer: http://keycloak:8080/realms/other",
                1
            ))
            .iter()
            .any(|p| p.ends_with(".oauthTokenExchange"))
        );
    }

    #[test]
    fn companion_processor_metadata_keeps_the_verified_identity() {
        let policy = r#"mcpGuardrails: {processors: [{kind: remote, host: 'companion:9000', metadata: {claims: jwt, tokenType: 'unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ'}}]}"#;
        let text = with_route_policy(policy);
        assert_eq!(settings(&text), ["routes[0].policies.mcpGuardrails"]);
        assert!(
            settings(&text.replace("host: 'companion:9000'", "host: 'other:9000'"))
                .iter()
                .any(|p| p.ends_with(".processors[0].host"))
        );
        assert!(
            settings(&text.replace("claims: jwt", "claims: jwt.rawToken"))
                .iter()
                .any(|p| p.ends_with(".metadata.claims"))
        );
    }

    #[test]
    fn static_response_bodies_are_literals_but_dynamic_values_are_checked() {
        for policy in [
            "requestHeaderModifier: {remove: [x-jwt-claims]}",
            "responseHeaderModifier: {remove: [x-jwt-claims]}",
            "transformations: {request: {remove: [x-jwt-claims]}}",
        ] {
            assert!(settings(&with_route_policy(policy)).is_empty());
        }
        let fixed = with_route_policy("directResponse: {body: 'missing jwt'}");
        assert!(settings(&fixed).is_empty());
        for field in ["bodyExpression: jwt", "headers: {example: jwt}"] {
            for policy in [
                format!("directResponse: {{{field}}}"),
                format!("directResponse: {{conditional: [{{{field}}}]}}"),
            ] {
                assert!(
                    settings(&with_route_policy(&policy))
                        .iter()
                        .any(|p| p.contains(".directResponse."))
                );
            }
        }
    }

    #[test]
    fn missing_sign_in_settings_point_to_the_gateway_once() {
        let mixed = edit("    jwtAuth:\n", "    jwtAuth:\n      providers: []\n", 0);
        assert_eq!(settings(&mixed), ["gateways.default.jwtAuth.providers"]);
        let missing = edit("      issuer: http://keycloak:8080/realms/agw-plus", "", 0);
        assert_eq!(settings(&missing), ["gateways.default.jwtAuth.issuer"]);
        let text = edit(
            "      audiences: [\"http://127.0.0.1:3000\", agw-plus-gateway]",
            "",
            0,
        );
        assert_eq!(settings(&text), ["gateways.default.jwtAuth.audiences"]);
        let errors = settings(&text.replace("audiences: [premium]", ""));
        assert!(
            errors
                .iter()
                .any(|p| p == "gateways.default.jwtAuth.audiences")
        );
        assert!(
            errors
                .iter()
                .any(|p| p.ends_with(".oauthTokenExchange.audiences"))
        );
    }

    #[test]
    fn token_exchange_requires_explicit_audiences() {
        for field in [
            "",
            "audiences: []",
            "audiences: docs",
            "audiences: [docs, ' ']",
            "audiences: [null]",
        ] {
            let policy = format!("backendAuth: {{oauthTokenExchange: {{{field}}}}}");
            let found = settings(&with_route_policy(&policy));
            assert!(
                found
                    .iter()
                    .any(|p| p.ends_with(".oauthTokenExchange.audiences")),
                "{found:?}"
            );
        }
    }

    #[test]
    fn remote_processors_send_metadata_only_to_the_configured_companion() {
        let config = with_route_policy(
            "mcpGuardrails: {processors: [{kind: remote}, {kind: remote, host: 'companion:9000'}, {kind: remote, host: 'custom:9000'}]}",
        );
        let found = settings_for(&config, "custom:9000");
        for index in 0..3 {
            let path = format!("routes[0].policies.mcpGuardrails.processors[{index}].host");
            assert_eq!(found.contains(&path), index != 2, "{found:?}");
        }
    }

    #[test]
    fn credential_field_names_stay_out_of_diagnostics() {
        let found = settings(&with_route_policy(
            "backendAuth: {credentials: [{mcpExample: {a2a: true}, a2aExample: true}]}",
        ));
        assert!(found.iter().any(|path| path.ends_with("credentials[0]")));
        assert!(found.iter().all(|path| !path.contains("Example")));
        let found = settings(&with_route_policy(
            "backendAuth: {credentials: {mcpExample: true}, key: {a2aExample: true}}",
        ));
        assert!(found.iter().any(|path| path.ends_with(".credentials")));
        assert!(found.iter().all(|path| !path.contains("Example")));
    }

    /// Only `backendAuth` among policies is read as one: a log field of that name is not.
    #[test]
    fn a_field_named_backend_auth_is_not_a_policy() {
        let text = edit(
            "agw_plus.api_key.team: 'apiKey.team'",
            "backendAuth: jwt.sub",
            0,
        );
        assert_eq!(settings(&text), Vec::<String>::new());
    }

    /// An MCP server sent a stored key is reached only over verified HTTPS.
    #[test]
    fn a_stored_key_goes_to_an_mcp_server_only_over_https() {
        let backend = |target: &str| {
            let text = edit(
                "  - host: companion:9100",
                &format!("  - mcp: {{targets: [{target}]}}"),
                0,
            );
            settings(&text)
        };
        let key = "backendAuth: {key: {file: /run/secrets/k}}";
        let plain = backend(&format!(
            "{{name: tickets, mcp: {{host: 'http://tickets:8080/mcp'}}, policies: {{{key}}}}}"
        ));
        assert!(
            plain.contains(&"routes[0].backends[0].mcp.targets[0]".to_owned()),
            "{plain:?}"
        );
        let null_tls = backend(&format!(
            "{{name: tickets, mcp: {{host: 'http://tickets/mcp'}}, policies: {{{key}, backendTLS: null}}}}"
        ));
        assert!(
            null_tls.contains(&"routes[0].backends[0].mcp.targets[0]".to_owned()),
            "{null_tls:?}"
        );
        let insecure = backend(&format!(
            "{{name: tickets, mcp: {{host: 'https://tickets/mcp'}}, \
             policies: {{{key}, backendTLS: {{insecure: true}}}}}}"
        ));
        assert!(
            insecure.contains(
                &"routes[0].backends[0].mcp.targets[0].policies.backendTLS.insecure".to_owned()
            ),
            "{insecure:?}"
        );
        for target in [
            format!("{{name: tickets, mcp: {{host: 'https://tickets/mcp'}}, policies: {{{key}}}}}"),
            format!(
                "{{name: tickets, mcp: {{host: 'tickets:443'}}, policies: {{{key}, backendTLS: {{}}}}}}"
            ),
            // Token exchange may use plain HTTP inside the deployment's network.
            "{name: docs, mcp: {host: 'http://docs:8080/mcp'}, policies: {backendAuth: \
             {oauthTokenExchange: {host: 'keycloak:8080', path: /realms/agw-plus/protocol/openid-connect/token, subjectToken: \
             {source: {expression: jwt.rawToken.unredacted()}}, audiences: [docs]}}}}"
                .to_owned(),
        ] {
            let found = backend(&target);
            assert!(found.iter().any(|path| path == "routes[0].backends[0].mcp"));
            assert!(
                // The model listener still rejects MCP settings.
                !found.iter().any(|found| {
                    found.starts_with("routes[0].backends[0].mcp.targets")
                        && !found.ends_with("].mcp")
                }),
                "{target}: {found:?}"
            );
        }
    }

    /// agentgateway replaces environment references before reading the file, so the check cannot
    /// know what they become, wherever they are written.
    #[test]
    fn environment_references_are_refused() {
        for (from, to) in [
            (
                "agw_plus.api_key.team: 'apiKey.team'",
                "field: '${LOG_FIELD}'",
            ),
            ("- name: companion-paths", "- name: $ROUTE"),
            ("- name: companion-paths", "- name: companion-$1"),
            ("    port: 3000", "    port: 3000\n    ${POLICY}: {}"),
            ("    port: 3000", "    port: 3000 # $PORT"),
        ] {
            let problems = check(&edit(from, to, 0), DEFAULT_COMPANION_CHECK);
            assert!(
                problems
                    .iter()
                    .any(|found| found.setting == "(file)" && found.rule.contains("environment")),
                "{to}: {problems:?}"
            );
        }
        // The usual editor comment, and a dollar sign that starts no reference.
        let text = format!(
            "# yaml-language-server: $schema=https://example.test/schema.json\n{}",
            edit("agw_plus.api_key.team: 'apiKey.team'", "price: '$ 5'", 0)
        );
        assert_eq!(check(&text, DEFAULT_COMPANION_CHECK), vec![]);
    }

    #[test]
    fn sections_that_add_listeners_or_backends_are_refused() {
        // MCP, the `llm` section, TCP routes, agentgateway's web interface, and backends,
        // services, and policies written outside the routes.
        for section in [
            "mcp",
            "llm",
            "tcpRoutes",
            "ui",
            "backends",
            "services",
            "policies",
            "binds",
            "routeGroups",
            "workloads",
        ] {
            let text = format!("{EXAMPLE}\n{section}: {{}}\n");
            assert!(settings(&text).contains(&section.to_owned()), "{section}");
        }
    }

    #[test]
    fn a_gateway_must_serve_http_without_separate_listeners() {
        let text = edit(
            "    port: 3000\n",
            "    port: 3000\n    listeners: [{name: other, routes: []}]\n",
            0,
        );
        assert!(settings(&text).contains(&"gateways.default.listeners".to_owned()));
        for protocol in ["TCP", "TLS"] {
            let text = edit(
                "    port: 3000\n",
                &format!("    port: 3000\n    protocol: {protocol}\n"),
                0,
            );
            assert!(
                settings(&text).contains(&"gateways.default.protocol".to_owned()),
                "{protocol}"
            );
        }
        for protocol in ["HTTP", "HTTPS"] {
            let text = edit(
                "    port: 3000\n",
                &format!("    port: 3000\n    protocol: {protocol}\n"),
                0,
            );
            assert_eq!(check(&text, DEFAULT_COMPANION_CHECK), vec![], "{protocol}");
        }
    }

    #[test]
    fn the_companion_check_address_can_be_given() {
        let proxy = EXAMPLE.replace("companion:", "auth-jwt-proxy:");
        assert_eq!(check(&proxy, "auth-jwt-proxy:9000"), vec![]);
        let moved = EXAMPLE.replace("companion:", "authz.internal:");
        assert_eq!(check(&moved, "authz.internal:9000"), vec![]);
        // The example's checks and plain backend do not call the companion service there.
        let found = settings_for(EXAMPLE, "authz.internal:9000");
        for setting in [
            "gateways.default.extAuthz.conditional[0].host",
            "routes[1].backends[0].ai.groups[0].providers[0].policies.extAuthz.host",
            "routes[3].backends[0].ai.groups[1].providers[0].policies.extAuthz.host",
            "routes[0].backends[0].host",
        ] {
            assert!(
                found.iter().any(|found| found == setting),
                "{setting}: {found:?}"
            );
        }
    }

    #[test]
    fn an_ext_authz_anywhere_must_call_the_companion_service() {
        let text =
            format!("{EXAMPLE}\n- name: extra\n  policies:\n    extAuthz: {{host: other:9000}}\n");
        assert!(settings(&text).contains(&"routes[4].policies.extAuthz.host".to_owned()));
    }

    #[test]
    fn a_failure_mode_left_out_is_the_default_refusal() {
        let text: String = EXAMPLE
            .lines()
            .filter(|line| line.trim() != "failureMode: deny")
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(!text.contains("failureMode"));
        assert_eq!(check(&text, DEFAULT_COMPANION_CHECK), vec![]);
    }

    #[test]
    fn values_are_never_repeated() {
        let text = edit("failureMode: deny", "failureMode: FakeSecret123", 0)
            .replace("companion:9000", "FakeSecret123:9000")
            .replace("mode: optional", "mode: FakeSecret123");
        let problems = check(&text, DEFAULT_COMPANION_CHECK);
        assert!(problems.len() > 2, "{problems:?}");
        for problem in problems {
            assert!(!problem.to_string().contains("FakeSecret123"), "{problem}");
        }
        let broken = "config:\n  adminAddr: \"FakeSecret123\n";
        let problems = check(broken, DEFAULT_COMPANION_CHECK);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(!problems[0].to_string().contains("FakeSecret123"));
    }

    #[test]
    fn backends_that_are_not_a_list_are_refused() {
        let text = "routes:\n- name: odd\n  backends: {ai: {}}\n";
        assert!(settings(text).contains(&"routes[0].backends".to_owned()));
    }

    #[test]
    fn merge_keys_repeated_keys_and_several_documents_are_refused() {
        let merged = "gateways:\n  default:\n    <<: {extAuthz: {failureMode: deny}}\n";
        assert!(settings(merged).contains(&"gateways.default.<<".to_owned()));
        assert_eq!(settings("config: {}\n---\nconfig: {}\n"), ["(file)"]);
        // A key written twice could be read either way, so the parser refuses it.
        let repeated = "gateways:\n  a:\n    extAuthz: {failureMode: allow, failureMode: deny}\n";
        assert_eq!(settings(repeated), ["(file)"]);
    }

    #[test]
    fn loopback_admin_addresses_are_accepted() {
        for address in ["127.0.0.1:15000", "[::1]:15000", "localhost:15000"] {
            let text = edit(
                "adminAddr: 127.0.0.1:15000",
                &format!("adminAddr: \"{address}\""),
                0,
            );
            assert_eq!(check(&text, DEFAULT_COMPANION_CHECK), vec![], "{address}");
        }
    }
}
