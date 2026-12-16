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

fn separate_audience(gateway: &Yaml, source: Option<&str>, target: &str) -> bool {
    providers(gateway).is_some_and(|entries| {
        entries.iter().all(|provider| {
            provider["issuer"]
                .as_str()
                .is_some_and(|id| Some(id) != source || excludes_target(provider, target))
        })
    })
}

fn excludes_target(provider: &Yaml, target: &str) -> bool {
    // With an empty audience list the gateway accepts tokens for any target.
    provider["audiences"].as_vec().is_some_and(|accepted| {
        !accepted.is_empty()
            && accepted.iter().all(|v| {
                v.as_str()
                    .is_some_and(|aud| !aud.trim().is_empty() && aud != target)
            })
    })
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
        || issuer.contains(['@', '#', '%', '\\'])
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
    gateways: &[&Yaml],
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
            .and_then(|g| issuer(g))
            .filter(|id| gateways.iter().all(|g| issuer(g) == Some(*id))),
    };
    if !common.is_some_and(|id| targets_issuer(exchange, id)) {
        problems.push(problem(
            &base,
            "use the sign-in issuer's host, port and realm with verified TLS for HTTPS. \
             Shared routes require one common issuer"
                .to_owned(),
        ));
    }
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
    if !matches!(exchange["audiences"].as_vec().map(Vec::as_slice), Some([Yaml::String(value)])
        if !value.is_empty() && !value.contains(char::is_whitespace)
            && gateways.iter().all(|g| separate_audience(g,common,value)))
        || !exchange["resources"].is_badvalue()
        || !exchange["additionalParams"].is_badvalue()
    {
        problems.push(problem(&format!("{base}.audiences"),
            "use one audience distinct from all gateway sign-in audiences and omit resources and additionalParams".to_owned()));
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
            _ => {}
        }
        // Only expression-bearing settings in the supported configuration can
        // evaluate jwt. Literal route matches, addresses and labels cannot.
        let settings = match keys.as_slice() {
            ["gateways", _, rest @ ..] => rest,
            rest => rest,
        };
        let hook_expression = matches!(
            settings,
            [.., "protocol", "grpc", "metadata", _]
                | [.., "protocol", "http", "body" | "path" | "redirect"]
                | [.., "protocol", "http", "addRequestHeaders", _]
                | [.., "mcpGuardrails", "processors", _, "metadata", _]
        );
        if !hook_expression
            && !settings.iter().any(|key| {
                matches!(
                    *key,
                    "expression"
                        | "condition"
                        | "precondition"
                        | "customFunctions"
                        | "requestHeaderModifier"
                        | "responseHeaderModifier"
                        | "transformations"
                        | "finalTransformations"
                        | "requestTransformation"
                        | "authorization"
                        | "networkAuthorization"
                        | "sessionAffinity"
                        | "extProc"
                        | "directResponse"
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
