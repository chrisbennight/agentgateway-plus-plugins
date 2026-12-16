//! Keep the caller's access token inside the sign-in and exchange paths.
use super::{
    AUDIO_MODEL_EXPRESSION, AUDIO_ONLY, GATEWAY_MODEL_EXPRESSION, IDENTITY_METADATA, MEDIA,
    Problem, Yaml, problem,
};

pub(super) fn issuer(gateway: &Yaml) -> Option<&str> {
    let auth = &gateway["jwtAuth"];
    if !auth["providers"].is_badvalue() {
        return None;
    }
    auth["issuer"].as_str()
}

pub(super) fn shared_issuer(root: &Yaml) -> Option<&str> {
    let mut gateways = root["gateways"].as_hash()?.values();
    let first = issuer(gateways.next()?)?;
    gateways
        .all(|gateway| issuer(gateway) == Some(first))
        .then_some(first)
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
                && policies["backendTLS"]
                    .as_hash()
                    .is_some_and(|tls| tls.is_empty())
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
    issuer: Option<&str>,
    base: &str,
    problems: &mut Vec<Problem>,
) {
    let exchange = &auth["oauthTokenExchange"];
    if exchange.is_badvalue() {
        return;
    }
    let base = format!("{base}.oauthTokenExchange");
    if !issuer.is_some_and(|issuer| targets_issuer(exchange, issuer)) {
        problems.push(problem(&base,"use the sign-in issuer's exact host, port and realm with its token endpoint, and backendTLS: {} for HTTPS. Shared routes require one common issuer".to_owned()));
    }
    if !matches!(&exchange["audiences"], Yaml::Array(values)
        if !values.is_empty() && values.iter().all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())))
    {
        problems.push(problem(&format!("{base}.audiences"),
            "must list the intended audiences because an unrestricted exchange can issue a token for unrelated servers".to_owned()));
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
            ] if text == "jwt.rawToken.unredacted()" => return false,
            [.., "protocol", "grpc", "metadata", name]
                if keys.contains(&"extAuthz") && IDENTITY_METADATA.contains(&(*name, text)) =>
            {
                return false;
            }
            [.., "routes", _, "name"]
            | [.., "providers", _, "name"]
            | [.., "targets", _, "name"] => return false,
            _ => {}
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
    text.match_indices("jwt").any(|(at, _)| {
        let rest = &text[at + 3..];
        if text[..at].ends_with(identifier) || rest.starts_with(identifier) {
            return false;
        }
        let Some(field) = rest.trim_start().strip_prefix('.') else {
            return true;
        };
        let claim = field
            .trim_start()
            .split(|c| !identifier(c))
            .next()
            .unwrap_or_default();
        claim.is_empty() || claim == "rawToken"
    })
}
