//! Keep the caller's access token inside the sign-in and exchange paths.
use super::{IDENTITY_METADATA, Problem, Yaml, join, problem};

const VERIFIED_SUBJECT: &str = "jwt.rawToken.unredacted()";
pub(super) const PROCESSOR_TOKEN_TYPE: &str =
    r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ"#;

/// The two supported ways of declaring sign-in providers. Never ignore
/// one declaration if the configuration mixes both forms.
pub(super) fn providers(gateway: &Yaml) -> Option<&[Yaml]> {
    providers_from_auth(&gateway["jwtAuth"])
}

fn providers_from_auth(auth: &Yaml) -> Option<&[Yaml]> {
    match &auth["providers"] {
        Yaml::BadValue => Some(std::slice::from_ref(auth)),
        Yaml::Array(list) if auth["issuer"].is_badvalue() && !list.is_empty() => Some(list),
        _ => None,
    }
}

fn endpoint_matches(exchange: &Yaml, url: &http::Uri) -> bool {
    let (Some(authority), Some(host)) = (url.authority(), exchange["host"].as_str()) else {
        return false;
    };
    if !exchange["service"].is_badvalue()
        || !exchange["backend"].is_badvalue()
        || exchange["path"].as_str().unwrap_or("/")
            != url.path_and_query().map_or("/", |p| p.as_str())
    {
        return false;
    }
    let policies = &exchange["policies"];
    let tls = &policies["backendTLS"];
    let Ok(destination) = host.parse::<http::Uri>() else {
        return false;
    };
    let (port, auto_tls) = match (destination.scheme_str(), destination.port_u16()) {
        (Some("https"), port) => (port.unwrap_or(443), true),
        (Some("http"), port) => (port.unwrap_or(80), false),
        (None, Some(port)) => (port, false),
        _ => return false,
    };
    let secure = auto_tls || tls.as_hash().is_some();
    let scheme = if secure { "https" } else { "http" };
    !host.contains(['@', '#'])
        && !host.starts_with("unix:")
        && destination
            .path_and_query()
            .is_none_or(|path| path.as_str() == "/")
        && destination
            .host()
            .is_some_and(|name| name.eq_ignore_ascii_case(authority.host()))
        && url.scheme_str() == Some(scheme)
        && port == url.port_u16().unwrap_or(if secure { 443 } else { 80 })
        && !["insecure", "insecureHost"]
            .iter()
            .any(|key| tls[*key].as_bool() == Some(true))
        && tls["hostname"]
            .as_str()
            .is_none_or(|name| name.eq_ignore_ascii_case(authority.host()))
        && tls["subjectAltNames"].as_vec().is_none_or(|names| {
            names.iter().all(|value| {
                value
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(authority.host()))
            })
        })
        && tls["spiffe"].is_badvalue()
        && (policies.is_badvalue()
            || policies.as_hash().is_some_and(|p| {
                p.keys()
                    .all(|name| matches!(name.as_str(), Some("backendTLS" | "http" | "tcp")))
            }))
}

pub(super) fn check_exchange(
    auth: &Yaml,
    within: super::Within<'_>,
    path: &[String],
    problems: &mut Vec<Problem>,
) {
    let exchange = &auth["oauthTokenExchange"];
    if exchange.is_badvalue() {
        return;
    }
    let base = format!("{}.oauthTokenExchange", join(path));
    let secret = &exchange["clientAuth"]["clientSecret"];
    if !secret.is_badvalue() && !super::is_file_reference(secret) {
        problems.push(problem(
            &format!("{base}.clientAuth.clientSecret"),
            "read the exchange client secret from a file".into(),
        ));
    }
    let source = &exchange["subjectToken"]["source"];
    if source.as_hash().is_none_or(|fields| fields.len() != 1)
        || source["expression"].as_str().map(str::trim) != Some(VERIFIED_SUBJECT)
    {
        problems.push(problem(
            &format!("{base}.subjectToken.source"),
            "use only the verified caller's access token as the exchange subject".to_owned(),
        ));
    }
    // RFC 8693 allows multiple targets through either audience or resource.
    // A second target would let one server use the token at another.
    let target = match exchange["audiences"].as_vec().map(Vec::as_slice) {
        Some([Yaml::String(value)]) if !value.trim().is_empty() => Some(value.as_str()),
        _ => {
            problems.push(problem(
                &format!("{base}.audiences"),
                "specify exactly one exchange audience".to_owned(),
            ));
            None
        }
    };
    if !exchange["resources"].is_badvalue()
        && !exchange["resources"].as_vec().is_some_and(Vec::is_empty)
    {
        problems.push(problem(
            &format!("{base}.resources"),
            "use only the intended audience as the exchange target".to_owned(),
        ));
    }
    let overrides = [
        "client_secret",
        "client_assertion",
        "actor_token",
        "subject_token",
        "subject_token_type",
        "requested_subject",
        "assertion",
        "grant_type",
        "audience",
        "resource",
    ];
    if exchange["additionalParams"]
        .as_hash()
        .is_some_and(|params| {
            params
                .keys()
                .filter_map(Yaml::as_str)
                .any(|key| overrides.iter().any(|name| key.eq_ignore_ascii_case(name)))
        })
    {
        problems.push(problem(
            &format!("{base}.additionalParams"),
            "remove credentials and overrides of the exchange subject or target".to_owned(),
        ));
    }

    let sources: Vec<_> = within
        .gateways
        .iter()
        .filter(|(_, gateway)| {
            within
                .gateway
                .is_none_or(|local| std::ptr::eq(local, *gateway))
        })
        .flat_map(|(_, gateway)| providers(gateway).unwrap_or_default())
        .chain(within.mcp_auth)
        .filter_map(|provider| provider["issuer"].as_str())
        .collect();
    if let Some((route, depth)) = within.route_auth
        && (!route["location"].is_badvalue()
            || route["mode"].as_str() == Some("permissive")
            || providers_from_auth(route).is_none_or(|entries| {
                entries.iter().any(|p| {
                    p["issuer"].as_str().is_none_or(|id| !sources.contains(&id))
                        || p["audiences"].as_vec().is_none_or(|a| {
                            a.is_empty() || a.iter().any(|value| value.as_str() == target)
                        })
                })
            }))
    {
        let issue = problem(&format!("{}.policies.jwtAuth", join(&path[..depth])),
            "keep the gateway's verified caller and sign-in issuer for token exchange and exclude the upstream audience".to_owned());
        if !problems.contains(&issue) {
            problems.push(issue);
        }
    }
    for (name, gateway) in within.gateways {
        let path = format!("gateways.{}.jwtAuth", name.as_str().unwrap_or("(non-text)"));
        let Some(entries) = providers(gateway) else {
            let issue = problem(
                &format!("{path}.providers"),
                "use a nonempty provider list or a single inline issuer".to_owned(),
            );
            if !problems.contains(&issue) {
                problems.push(issue);
            }
            continue;
        };
        for (i, provider) in entries.iter().enumerate() {
            let path = if gateway["jwtAuth"]["providers"].is_badvalue() {
                path.clone()
            } else {
                format!("{path}.providers[{i}]")
            };
            let issue = match provider["issuer"].as_str() {
                None | Some("") => problem(
                    &format!("{path}.issuer"),
                    "specify the sign-in issuer".to_owned(),
                ),
                Some(id) if !sources.contains(&id) => continue,
                _ => match provider["audiences"].as_vec() {
                    Some(list)
                        if !list.is_empty()
                            && list
                                .iter()
                                .all(|v| v.as_str().is_some_and(|aud| !aud.trim().is_empty())) =>
                    {
                        if !list.iter().any(|v| v.as_str() == target) {
                            continue;
                        }
                        problem(
                            &format!("{base}.audiences"),
                            format!("choose a target outside {path}.audiences"),
                        )
                    }
                    _ => problem(
                        &format!("{path}.audiences"),
                        "list explicit sign-in audiences so the gateway rejects exchanged tokens"
                            .to_owned(),
                    ),
                },
            };
            if !problems.contains(&issue) {
                problems.push(issue);
            }
        }
    }
    for issuer in sources.iter().filter(|id| !id.is_empty()) {
        if let (Some(audiences), Some(target)) = (within.audiences, target)
            && audiences.reserved(issuer, target)
        {
            problems.push(problem(
                &format!("{base}.audiences"),
                "choose an upstream audience separate from the model, admin and MCP APIs".into(),
            ));
            break;
        }
        let Some((_, approved)) = within.endpoints.iter().find(|(id, _)| id == issuer) else {
            problems.push(problem(
                &base,
                "provide --token-endpoint ISSUER URL for every sign-in issuer on this route"
                    .to_owned(),
            ));
            break;
        };
        if !endpoint_matches(exchange, approved) {
            problems.push(problem(&base, "match host, port, path and connection policies to the approved endpoint. For HTTPS check policies.backendTLS, including hostname and certificate verification".to_owned()));
            break;
        }
    }
}

/// Only the checked companion metadata and the exchange subject may use the
/// complete token. A field with the same name in a log or transformation is
/// still an expression, even when it has the same value.
pub(super) fn unsafe_token_read(path: &[String], text: &str, telemetry: bool) -> bool {
    if !text.contains("jwt") {
        return false;
    }
    let keys: Vec<_> = path.iter().map(String::as_str).collect();
    if !telemetry {
        match keys.as_slice() {
            [
                ..,
                "policies",
                "backendAuth",
                "oauthTokenExchange",
                "subjectToken",
                "source",
                "expression",
            ] if text.trim() == VERIFIED_SUBJECT => return false,
            [.., "mcpGuardrails", "processors", _, "metadata", name]
                if matches!(
                    (*name, text.trim()),
                    ("claims", "jwt") | ("tokenType", PROCESSOR_TOKEN_TYPE)
                ) =>
            {
                return false;
            }
            [.., "protocol", "grpc", "metadata", name]
                if keys.contains(&"extAuthz") && IDENTITY_METADATA.contains(&(*name, text)) =>
            {
                return false;
            }
            _ if keys
                .windows(4)
                .any(|p| matches!(p, ["apiKey", "keys", _, "metadata"]))
                || keys.windows(2).any(|p| p == ["jwtSign", "claims"]) =>
            {
                return false;
            }
            _ => {}
        }
        // Only expression-bearing settings in the supported configuration can
        // evaluate jwt. Literal route matches, addresses and labels cannot.
        let settings = match keys.as_slice() {
            ["gateways", _, rest @ ..] => rest,
            rest => rest,
        };
        let expression = matches!(
            settings,
            [
                ..,
                "expression"
                    | "condition"
                    | "precondition"
                    | "bodyExpression"
                    | "unhealthyExpression"
            ] | [
                ..,
                "requestHeaderModifier" | "responseHeaderModifier",
                "set" | "add",
                _
            ] | [
                ..,
                "request" | "response" | "requestTransformation",
                "body" | "replace"
            ] | [
                ..,
                "request" | "response" | "requestTransformation",
                "add" | "set" | "metadata",
                _
            ] | [.., "directResponse" | "webhook" | "callout", "headers", _]
                | [.., "directResponse", "conditional", _, "headers", _]
                | [.., "callout", "body"]
                | [.., "protocol", "grpc", "metadata", _]
                | [.., "protocol", "http", "body" | "path" | "redirect"]
                | [.., "protocol", "http", "addRequestHeaders", _]
                | [.., "mcpGuardrails", "processors", _, "metadata", _]
                | [.., "delay", "duration"]
                | [.., "dynamic", "target"]
                | [.., "sessionAffinity", "source"]
                | [.., "cache", "key" | "ttl"]
                | [.., "cache", "key", _]
                | [.., "localRateLimit", _, "key"]
                | [.., "localRateLimit", "conditional", _, "key"]
                | [.., "entries", _, "value"]
                | [
                    ..,
                    "additionalParams"
                        | "customFunctions"
                        | "metadataContext"
                        | "requestAttributes"
                        | "responseAttributes",
                    _
                ]
        ) || settings.windows(2).any(|pair| {
            matches!(
                pair,
                ["ai", "transformations" | "finalTransformations"] | ["callout", "transformation"]
            )
        });
        if !expression {
            return false;
        }
    }
    let identifier = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let code = super::without_string_literals(text, true);
    code.match_indices("jwt").any(|(at, _)| {
        let rest = &code[at + 3..];
        if code[..at].ends_with(identifier) || rest.starts_with(identifier) {
            return false;
        }
        // A selected field belongs to another object. Keep checking absolute
        // names such as .jwt and the right operand of the CEL operator in.
        if let Some(before) = code[..at].trim_end().strip_suffix('.') {
            let receiver = before.trim_end();
            let word = receiver
                .rsplit(|c| !identifier(c))
                .next()
                .unwrap_or_default();
            let operator = word == "in"
                || (word.as_bytes().first().is_some_and(u8::is_ascii_digit)
                    && &word[super::after_number(word.as_bytes(), 0)..] == "in");
            if (!word.is_empty() && !operator) || receiver.ends_with([')', ']']) {
                return false;
            }
        }
        let rest = rest.trim_start();
        let before = code[..at].trim_end();
        if let Some(lhs) = before
            .strip_suffix("!=")
            .or_else(|| before.strip_suffix("=="))
            && lhs
                .trim_end()
                .strip_suffix("null")
                .is_some_and(|prior| !prior.ends_with(identifier))
            && !rest.starts_with(['.', '[', '('])
        {
            return false;
        }
        if let Some(key) = rest.strip_prefix('[') {
            let key = key.trim_start();
            return !key
                .strip_prefix("'#'")
                .or_else(|| key.strip_prefix("\"#\""))
                .is_some_and(|tail| tail.trim_start().starts_with(']'));
        }
        if let Some(rhs) = rest.strip_prefix("!=").or_else(|| rest.strip_prefix("=="))
            && rhs
                .trim_start()
                .strip_prefix("null")
                .is_some_and(|tail| !tail.starts_with(identifier))
        {
            return false;
        }
        let Some(field) = rest.strip_prefix('.') else {
            return true;
        };
        let claim = field
            .trim_start()
            .split(|c| !identifier(c))
            .next()
            .unwrap_or_default();
        claim.is_empty()
            || claim == "rawToken"
            || field.trim_start()[claim.len()..]
                .trim_start()
                .starts_with('(')
    })
}
