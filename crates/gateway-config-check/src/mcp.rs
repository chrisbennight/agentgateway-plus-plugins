//! An MCP listener uses route sign-in and the companion's tool hook in place
//! of the model listener's gateway and server checks.

use std::collections::HashSet;

use serde::Deserialize;

use super::{Problem, Yaml, check_mcp_authentication, problem, require_timeout};

const TRANSPORT: &str = include_str!("../../../examples/agentgateway/mcp-transport.cel");
const METADATA: &str = "/.well-known/oauth-protected-resource/mcp";
const BACKEND: &str = "routes[0].backends[0].mcp";

/// Read only the fields shared with the gateway. The companion still validates
/// its entire configuration and decides which identities to accept.
#[derive(Deserialize)]
pub(super) struct Audiences {
    sign_in: SignIn,
    admin: Option<Admin>,
    policy: Policy,
}

#[derive(Deserialize)]
struct Policy {
    kind: String,
}

#[derive(Deserialize)]
struct SignIn {
    model_resource: String,
    mcp_resource: String,
    #[serde(default)]
    issuers: Vec<Issuer>,
}

#[derive(Deserialize)]
struct Admin {
    resource: String,
    issuers: Vec<Issuer>,
}

#[derive(Deserialize)]
struct Issuer {
    issuer: String,
    #[serde(default)]
    audiences: Vec<String>,
}

fn alias(entries: &[Issuer], issuer: &str, audience: &str) -> bool {
    entries
        .iter()
        .any(|i| i.issuer == issuer && i.audiences.iter().any(|a| a == audience))
}

impl Audiences {
    pub(super) fn check_model(&self, name: &Yaml, gateway: &Yaml, problems: &mut Vec<Problem>) {
        let covered = |provider: &Yaml| {
            let (Some(issuer), Some(list)) =
                (provider["issuer"].as_str(), provider["audiences"].as_vec())
            else {
                return false;
            };
            !list.is_empty()
                && list.iter().all(|aud| {
                    aud.as_str().is_some_and(|value| {
                        value == self.sign_in.model_resource
                            || alias(&self.sign_in.issuers, issuer, value)
                    })
                })
        };
        if !super::credentials::providers(gateway)
            .is_some_and(|entries| entries.iter().all(covered))
        {
            problems.push(problem(
                &format!(
                    "gateways.{}.jwtAuth.audiences",
                    name.as_str().unwrap_or("(non-text)")
                ),
                "use the companion's model resource or its model aliases for this issuer".into(),
            ));
        }
    }

    pub(super) fn reserved(&self, issuer: &str, audience: &str) -> bool {
        audience == self.sign_in.mcp_resource
            || audience == self.sign_in.model_resource
            || alias(&self.sign_in.issuers, issuer, audience)
            || self
                .admin
                .as_ref()
                .is_some_and(|a| a.resource == audience || alias(&a.issuers, issuer, audience))
    }
}

pub(super) fn route(root: &Yaml) -> Option<&Yaml> {
    let [route] = root["routes"].as_vec()?.as_slice() else {
        return None;
    };
    let [backend] = route["backends"].as_vec()?.as_slice() else {
        return None;
    };
    backend["mcp"].as_hash().map(|_| route)
}

fn only(node: &Yaml, names: &[&str]) -> bool {
    node.as_hash().is_some_and(|fields| {
        fields
            .keys()
            .all(|key| key.as_str().is_some_and(|s| names.contains(&s)))
    })
}

pub(super) fn check(
    root: &Yaml,
    route: &Yaml,
    companion_check: &str,
    audiences: &Audiences,
    internal: &[String],
    problems: &mut Vec<Problem>,
) {
    let key = &root["config"]["session"]["key"];
    if !key.is_badvalue() && key.as_str() != Some("disabled") {
        problems.push(problem(
            "config.session.key",
            "omit the session key or set it to disabled on the stateless MCP listener".into(),
        ));
    }
    if root["gateways"].as_hash().is_none_or(|g| {
        g.len() != 1
            || !g.values().all(|gateway| {
                only(gateway, &["port", "protocol"])
                    && (gateway["protocol"].is_badvalue()
                        || gateway["protocol"].as_str() == Some("HTTP"))
                    && gateway["port"]
                        .as_i64()
                        .is_some_and(|p| (1..=65535).contains(&p))
            })
    }) {
        problems.push(problem(
            "gateways",
            "use a dedicated HTTP listener with MCP sign-in on its route".into(),
        ));
    }
    let policies = &route["policies"];
    let auth = &policies["mcpAuthentication"];
    check_mcp_authentication(
        auth,
        route,
        "routes[0].policies.mcpAuthentication",
        problems,
    );
    let keys = &auth["jwks"];
    let secure_url = keys["url"]
        .as_str()
        .and_then(|url| url.parse::<http::Uri>().ok())
        .is_some_and(|url| {
            url.scheme_str() == Some("https")
                && url
                    .authority()
                    .is_some_and(|host| !host.host().is_empty() && !host.as_str().contains('@'))
        });
    if !secure_url && !super::is_file_reference(keys) {
        problems.push(problem(
            "routes[0].policies.mcpAuthentication.jwks",
            "fetch MCP signing keys over HTTPS or mount the public keys in a file".into(),
        ));
    }
    let resource = &audiences.sign_in.mcp_resource;
    let overlaps = |entries: &[Issuer]| entries.iter().any(|i| i.audiences.contains(resource));
    if resource == &audiences.sign_in.model_resource
        || overlaps(&audiences.sign_in.issuers)
        || audiences
            .admin
            .as_ref()
            .is_some_and(|admin| resource == &admin.resource || overlaps(&admin.issuers))
    {
        problems.push(problem(
            "sign_in.mcp_resource",
            "keep the MCP resource separate from model and admin audiences".into(),
        ));
    }
    if audiences.policy.kind != "cedar" {
        problems.push(problem(
            "policy.kind",
            "use Cedar to decide which tools callers may see and use".into(),
        ));
    }
    if auth["resourceMetadata"]["resource"].as_str() != Some(resource.as_str())
        || super::http_resource(resource).is_none_or(|uri| uri.path() != "/mcp")
    {
        problems.push(problem(
            "routes[0].policies.mcpAuthentication.resourceMetadata.resource",
            "use the companion's sign_in.mcp_resource ending in /mcp".into(),
        ));
    }
    if !only(route, &["name", "matches", "policies", "backends"])
        || route["matches"].as_vec().is_none_or(|paths| {
            paths.len() != 2
                || !["/mcp", METADATA].iter().all(|path| {
                    paths.iter().any(|entry| {
                        only(entry, &["path"])
                            && only(&entry["path"], &["exact"])
                            && entry["path"]["exact"].as_str() == Some(*path)
                    })
                })
        })
    {
        problems.push(problem(
            "routes[0].matches",
            "serve /mcp and /.well-known/oauth-protected-resource/mcp with exact path matches"
                .into(),
        ));
    }
    let authorization = &policies["authorization"];
    if !only(
        policies,
        &["mcpAuthentication", "authorization", "mcpGuardrails"],
    ) || !only(authorization, &["rules"])
        || !matches!(authorization["rules"].as_vec().map(Vec::as_slice),
            Some([rule]) if only(rule, &["allow"]) && rule["allow"].as_str().map(str::trim) == Some(TRANSPORT.trim()))
    {
        problems.push(problem("routes[0].policies", "use MCP sign-in, the companion hook and the stateless transport rule from examples/agentgateway/mcp-transport.cel".into()));
    }
    check_hook(&policies["mcpGuardrails"], companion_check, problems);
    let backend = &route["backends"][0];
    let mcp = &backend["mcp"];
    if !only(backend, &["mcp"]) || mcp["statefulMode"].as_str() != Some("stateless") {
        problems.push(problem(
            BACKEND,
            "use a stateless MCP backend with credentials on each target".into(),
        ));
    }
    let Some(targets) = mcp["targets"].as_vec().filter(|t| !t.is_empty()) else {
        problems.push(problem(BACKEND, "list at least one MCP target".into()));
        return;
    };
    if let Some(mode) = mcp["prefixMode"].as_str()
        && mode != "conditional"
        && mode
            != if targets.len() == 1 {
                "never"
            } else {
                "always"
            }
    {
        problems.push(problem(
            &format!("{BACKEND}.prefixMode"),
            "prefix tool names only when there is more than one server, as the companion expects"
                .into(),
        ));
    }
    let mut names = HashSet::new();
    for (index, target) in targets.iter().enumerate() {
        let path = format!("{BACKEND}.targets[{index}]");
        let name = target["name"].as_str().unwrap_or_default();
        // The pinned gateway uses SectionName syntax and splits tool names on '_'.
        if name.len() > 253
            || !name.split('.').all(|label| {
                !label.is_empty()
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
            || !names.insert(name)
        {
            problems.push(problem(&format!("{path}.name"), "choose a unique gateway target name with lowercase letters, digits, dots or hyphens".into()));
        }
        let host = target["mcp"]["host"].as_str();
        if !only(target, &["name", "mcp", "policies"])
            || host.and_then(super::http_resource).is_none()
        {
            problems.push(problem(
                &format!("{path}.mcp.host"),
                "set a Streamable HTTP server URL".into(),
            ));
        }
        let auth = &target["policies"]["backendAuth"];
        if auth.as_hash().is_none_or(|a| a.len() != 1)
            || !(super::sends_stored_key(auth) || auth["oauthTokenExchange"].as_hash().is_some())
        {
            problems.push(problem(
                &format!("{path}.policies.backendAuth"),
                "choose token exchange or a stored key from a file for this server".into(),
            ));
        }
        if !internal.iter().any(|n| n == name) && !super::sends_stored_key(auth) {
            super::require_target_tls(target, &path, problems);
        }
    }
    if internal.iter().any(|name| !names.contains(name.as_str())) {
        problems.push(problem(
            "--internal-mcp-target",
            "name a configured MCP target".into(),
        ));
    }
}

fn check_hook(hook: &Yaml, address: &str, problems: &mut Vec<Problem>) {
    let path = "routes[0].policies.mcpGuardrails.processors";
    let Some([processor]) = hook["processors"].as_vec().map(Vec::as_slice) else {
        problems.push(problem(
            path,
            "configure the companion service as the only processor".into(),
        ));
        return;
    };
    let methods = &processor["methods"];
    let metadata = &processor["metadata"];
    if metadata["claims"].as_str().map(str::trim) != Some("jwt")
        || metadata["tokenType"].as_str().map(str::trim)
            != Some(super::credentials::PROCESSOR_TOKEN_TYPE)
    {
        problems.push(problem(
            &format!("{path}[0].metadata"),
            "pass the verified claims and token type to the companion service".into(),
        ));
    }
    if processor["kind"].as_str() != Some("remote")
        || processor["host"].as_str() != Some(address)
        || methods["server/discover"].as_str() != Some("request")
        || methods["tools/list"].as_str() != Some("full")
        || methods["tools/call"].as_str() != Some("request")
    {
        problems.push(problem(
            path,
            "send discovery, tool calls and both phases of listing to the companion service".into(),
        ));
    }
    require_timeout(processor, &format!("{path}[0]"), problems);
}
