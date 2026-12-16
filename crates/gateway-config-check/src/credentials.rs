//! Keep the caller's access token inside the sign-in and exchange paths.
use super::{
    AUDIO_MODEL_EXPRESSION, AUDIO_ONLY, GATEWAY_MODEL_EXPRESSION, IDENTITY_METADATA, MEDIA,
    Problem, Yaml, problem,
};

const VERIFIED_SUBJECT: &str = "jwt.rawToken.unredacted()";

/// The two supported ways of declaring sign-in providers. Never ignore
/// one declaration if the configuration mixes both forms.
fn providers(gateway: &Yaml) -> Option<&[Yaml]> {
    let auth = &gateway["jwtAuth"];
    match &auth["providers"] {
        Yaml::BadValue => Some(std::slice::from_ref(auth)),
        Yaml::Array(list) if auth["issuer"].is_badvalue() && !list.is_empty() => Some(list),
        _ => None,
    }
}

fn issuer(gateway: &Yaml) -> Option<&str> {
    let [provider] = providers(gateway)? else {
        return None;
    };
    provider["issuer"].as_str()
}

/// Walk all gateways that can accept the exchanged token, even for a local
/// route. Report a missing sign-in setting once, regardless of exchange count.
fn check_sign_in(
    gateways: &[(&Yaml, &Yaml)],
    issuer: Option<&str>,
    target: Option<&str>,
    base: &str,
    problems: &mut Vec<Problem>,
) -> bool {
    let mut missing = false;
    for (name, gateway) in gateways {
        let name = name.as_str().unwrap_or("(non-text)");
        let Some(entries) = providers(gateway) else {
            let issue = problem(
                &format!("gateways.{name}.jwtAuth"),
                "use one unambiguous sign-in provider declaration".to_owned(),
            );
            if !problems.contains(&issue) {
                problems.push(issue);
            }
            continue;
        };
        for (i, provider) in entries.iter().enumerate() {
            let listed = !gateway["jwtAuth"]["providers"].is_badvalue();
            let path = if listed {
                format!("gateways.{name}.jwtAuth.providers[{i}]")
            } else {
                format!("gateways.{name}.jwtAuth")
            };
            let issue = match provider["issuer"].as_str() {
                None | Some("") => {
                    missing = true;
                    problem(
                        &format!("{path}.issuer"),
                        "specify the sign-in issuer".to_owned(),
                    )
                }
                Some(id) if Some(id) != issuer => continue,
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
    missing
}

/// Offline validation cannot discover arbitrary token endpoints. Accept a direct
/// connection to the issuer with a known token path beneath that exact realm.
fn targets_issuer(exchange: &Yaml, issuer: &str) -> bool {
    let Ok(uri) = issuer.parse::<http::Uri>() else {
        return false;
    };
    let (Some(authority), Some(host), Some(path)) = (
        uri.authority(),
        exchange["host"].as_str(),
        exchange["path"].as_str(),
    ) else {
        return false;
    };
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || uri.query().is_some()
        || authority.as_str().contains('@')
        || issuer.contains(['#', '%', '\\'])
        || uri.path().split('/').any(|s| matches!(s, "." | ".."))
        || !host.eq_ignore_ascii_case(authority.as_str())
        || !exchange["service"].is_badvalue()
        || !exchange["backend"].is_badvalue()
    {
        return false;
    }
    let policies = &exchange["policies"];
    let transport_ok = match uri.scheme_str() {
        Some("http") => policies.is_badvalue(),
        Some("https") => {
            policies.as_hash().is_some_and(|p| p.len() == 1)
                && policies["backendTLS"].as_hash().is_some_and(|tls| {
                    tls.iter().all(|(key, value)| {
                        matches!(key.as_str(), Some("insecure" | "insecureHost"))
                            && value.as_bool() == Some(false)
                    })
                })
        }
        _ => false,
    };
    transport_ok
        && matches!(
            path.strip_prefix(uri.path().trim_end_matches('/')),
            Some("/token" | "/oauth/token" | "/oauth2/token" | "/protocol/openid-connect/token")
        )
}

pub(super) fn check_exchange(
    auth: &Yaml,
    gateways: &[(&Yaml, &Yaml)],
    local: Option<&Yaml>,
    base: &str,
    problems: &mut Vec<Problem>,
) {
    let exchange = &auth["oauthTokenExchange"];
    if exchange.is_badvalue() {
        return;
    }
    let base = format!("{base}.oauthTokenExchange");
    let common = match local {
        Some(gateway) => issuer(gateway),
        None => gateways
            .first()
            .and_then(|(_, g)| issuer(g))
            .filter(|id| gateways.iter().all(|(_, g)| issuer(g) == Some(*id))),
    };
    let source = &exchange["subjectToken"]["source"];
    if source.as_hash().is_none_or(|fields| fields.len() != 1)
        || source["expression"].as_str() != Some(VERIFIED_SUBJECT)
    {
        problems.push(problem(
            &format!("{base}.subjectToken.source"),
            "use only the verified caller's access token as the exchange subject".to_owned(),
        ));
    }
    // RFC 8693 allows multiple targets through either audience or resource.
    // A second target would let one server use the token at another.
    let target = match exchange["audiences"].as_vec().map(Vec::as_slice) {
        Some([Yaml::String(value)])
            if !value.is_empty() && !value.contains(char::is_whitespace) =>
        {
            Some(value.as_str())
        }
        _ => {
            problems.push(problem(
                &format!("{base}.audiences"),
                "specify exactly one exchange audience".to_owned(),
            ));
            None
        }
    };
    let missing_issuer = check_sign_in(gateways, common, target, &base, problems);
    let destination_error = match common {
        Some(id) if !id.is_empty() => !targets_issuer(exchange, id),
        _ => !missing_issuer,
    };
    if destination_error {
        problems.push(problem(
            &base,
            "use the sign-in issuer's host, port and realm with verified TLS for HTTPS. \
             Shared routes require one common issuer. Percent-encoded issuers are unsupported"
                .to_owned(),
        ));
    }
    for field in ["resources", "additionalParams"] {
        if !exchange[field].is_badvalue() {
            problems.push(problem(
                &format!("{base}.{field}"),
                "omit extra exchange parameters that can add another target".to_owned(),
            ));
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
            ] if text == VERIFIED_SUBJECT => return false,
            [.., "protocol", "grpc", "metadata", name]
                if keys.contains(&"extAuthz") && IDENTITY_METADATA.contains(&(*name, text)) =>
            {
                return false;
            }
            ["gateways", _, "apiKey", "keys", _, "metadata", ..]
            | [.., "policies", "apiKey", "keys", _, "metadata", _] => return false,
            _ => {}
        }
        // Only expression-bearing settings in the supported configuration can
        // evaluate jwt. Literal route matches, addresses and labels cannot.
        let settings = match keys.as_slice() {
            ["gateways", _, rest @ ..] => rest,
            rest => rest,
        };
        let expression_field = settings
            .windows(2)
            .any(|pair| pair == ["ai", "transformations"])
            || matches!(
                settings,
                [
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
                ] | [.., "directResponse", "headers", _]
                    | [.., "directResponse", "conditional", _, "headers", _]
                    | [.., "protocol", "grpc", "metadata", _]
                    | [.., "protocol", "http", "body" | "path" | "redirect"]
                    | [.., "protocol", "http", "addRequestHeaders", _]
                    | [.., "mcpGuardrails", "processors", _, "metadata", _]
            );
        if !expression_field
            && !settings.iter().any(|key| {
                matches!(
                    *key,
                    "expression"
                        | "condition"
                        | "precondition"
                        | "customFunctions"
                        | "finalTransformations"
                        | "transformation"
                        | "authorization"
                        | "networkAuthorization"
                        | "sessionAffinity"
                        | "extProc"
                        | "bodyExpression"
                        | "remoteRateLimit"
                        | "localRateLimit"
                        | "callout"
                        | "unhealthyExpression"
                        | "delay"
                        | "webhook"
                        | "dynamic"
                        | "additionalParams"
                        | "cache"
                        | "jwtSign"
                        | "standardAttributes"
                )
            })
        {
            return false;
        }
    }
    // These fixed expressions test only whether a credential is present.
    if matches!(
        text,
        MEDIA | AUDIO_ONLY | GATEWAY_MODEL_EXPRESSION | AUDIO_MODEL_EXPRESSION
    ) {
        return false;
    }
    let identifier = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let code = super::without_string_literals(text);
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
            if (!word.is_empty() && word != "in") || receiver.ends_with([')', ']']) {
                return false;
            }
        }
        let Some(field) = rest.trim_start().strip_prefix('.') else {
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
