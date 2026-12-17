//! Check the same example the gateway integration tests use.

use gateway_config_check::{DEFAULT_COMPANION_CHECK, Problem, check_deployment};

const EXAMPLE: &str = include_str!("../../../examples/agentgateway/mcp.yaml");
const ISSUER: &str = "https://identity.example.test";
const COMPANION: &str = r#"
[policy]
kind = "cedar"
[sign_in]
model_resource = "https://models.example.test"
mcp_resource = "https://mcp.example.test/mcp"
[[sign_in.issuers]]
issuer = "https://identity.example.test"
audiences = ["model-client"]
[admin]
resource = "https://admin.example.test"
[[admin.issuers]]
issuer = "https://identity.example.test"
audiences = ["admin-client"]
"#;

fn check(text: &str, internal: &[String]) -> Vec<Problem> {
    check_deployment(
        text,
        DEFAULT_COMPANION_CHECK,
        &[(ISSUER.to_owned(), format!("{ISSUER}/token"))],
        Some(COMPANION),
        internal,
    )
}

#[test]
fn require_cedar_and_a_distinct_resource_for_the_mcp_listener() {
    let check = |shared: &str| {
        check_deployment(
            EXAMPLE,
            DEFAULT_COMPANION_CHECK,
            &[(ISSUER.to_owned(), format!("{ISSUER}/token"))],
            Some(shared),
            &["docs".to_owned()],
        )
    };
    for value in [
        "https://models.example.test",
        "https://admin.example.test",
        "model-client",
        "admin-client",
    ] {
        let shared = COMPANION.replace(value, "https://mcp.example.test/mcp");
        assert!(
            check(&shared)
                .iter()
                .any(|p| p.setting == "sign_in.mcp_resource")
        );
    }
    assert!(
        check(&COMPANION.replace("cedar", "allow-signed-in"))
            .iter()
            .any(|p| p.setting == "policy.kind")
    );
}

#[test]
fn an_optional_exchange_secret_must_come_from_a_file() {
    let name = EXAMPLE.replace("default:", "mcp-public:");
    let with_secret = |source: &str| {
        let auth = format!(
            "host: identity.example.test:443
              clientAuth:
                clientId: docs
                clientSecret: {source}"
        );
        check(
            &name.replace("host: identity.example.test:443", &auth),
            &["docs".to_owned()],
        )
    };
    assert_eq!(with_secret("{file: /run/secrets/exchange}"), []);
    for parameter in ["client_secret", "client_assertion", "actor_token"] {
        let text = name.replace(
            "host: identity.example.test:443",
            &format!("host: identity.example.test:443\n              additionalParams: {{{parameter}: inline}}"),
        );
        assert!(
            check(&text, &["docs".to_owned()])
                .iter()
                .any(|p| p.setting.ends_with(".additionalParams"))
        );
    }
    assert!(
        with_secret("inline")
            .iter()
            .any(|p| p.setting.ends_with(".clientAuth.clientSecret"))
    );
}

#[test]
fn mcp_log_labels_do_not_change_which_expressions_are_safe() {
    let config = EXAMPLE.replace(
        "frontendPolicies:",
        "frontendPolicies:\n  accessLog:\n    add:\n      mcp_tool_name: mcp.tool.name\n      mcpAuthorization: mcp.tool.name",
    );
    let internal = ["docs".to_owned()];
    assert_eq!(check(&config, &internal), []);
    let problems = check(
        &config.replace("mcp.tool.name", "mcp.tool.arguments"),
        &internal,
    );
    for key in [".mcp_tool_name", ".mcpAuthorization"] {
        assert!(problems.iter().any(|p| p.setting.ends_with(key)));
    }
}

#[test]
fn the_checked_endpoint_serves_both_paths_and_requires_the_companion() {
    let internal = ["docs".to_owned()];
    assert_eq!(check(EXAMPLE, &internal), []);
    let omitted = EXAMPLE
        .replace("  session: {key: disabled}\n", "")
        .replace("        mcp_protocol_version: \"2026-07-28\"\n", "");
    assert_eq!(check(&omitted, &internal), []);
    let keys = EXAMPLE.replace(
        "identity.example.test/jwks",
        "identity.example.test/@tenant/jwks?v=1",
    );
    assert_eq!(check(&keys, &internal), []);
    for (from, to, expected) in [
        ("key: disabled", "key: inline", "config.session.key"),
        (
            "https://identity.example.test/jwks",
            "https://user@identity.example.test/jwks",
            "mcpAuthentication.jwks",
        ),
        (
            "https://identity.example.test/jwks",
            "http://identity.example.test/jwks",
            "mcpAuthentication.jwks",
        ),
        (
            "  - path: {exact: /.well-known/oauth-protected-resource/mcp}",
            "",
            "matches",
        ),
        (
            "statefulMode: stateless",
            "statefulMode: stateful",
            "backends",
        ),
        ("== '2026-07-28'", "== '2025-11-25'", "policies"),
        ("mcpGuardrails:", "missing:", "processors"),
        ("host: companion:9000", "host: other:9000", "processors"),
        (
            "kind: remote",
            "kind: remote\n        failureMode: failOpen",
            "failureMode",
        ),
        ("tools/list: full", "tools/list: request", "processors"),
        ("tools/call: request", "tools/call: response", "processors"),
        ("claims: jwt", "claims: '{}'", "metadata"),
        ("tokenType:", "missing:", "metadata"),
        ("name: tickets", "name: docs", "name"),
        ("name: tickets", "name: more_tickets", "name"),
        ("name: tickets", "name: ''", "name"),
        ("http://docs:8080/mcp", "", "host"),
        (
            "backendAuth: {key: {file: /etc/agentgateway/tickets.key}}",
            "backendAuth: {}",
            "backendAuth",
        ),
        (
            "backendAuth: {key: {file: /etc/agentgateway/tickets.key}}",
            "backendAuth: passthrough",
            "backendAuth",
        ),
        (
            "root: /etc/agentgateway/tickets.crt",
            "insecure: true",
            "insecure",
        ),
        (
            "identity.example.test:443",
            "tickets.example.test:443",
            "oauthTokenExchange",
        ),
    ] {
        let candidate = EXAMPLE.replacen(from, to, 1);
        assert_ne!(candidate, EXAMPLE);
        let problems = check(&candidate, &internal);
        assert!(
            problems.iter().any(|p| p.setting.contains(expected)),
            "{from}: {problems:?}"
        );
    }
}

#[test]
fn external_servers_and_stored_keys_require_verified_https() {
    assert!(!check(EXAMPLE, &[]).is_empty());
    assert_eq!(
        check(
            &EXAMPLE.replace("http://docs:8080", "https://docs:8080"),
            &[]
        ),
        []
    );
    let text = EXAMPLE
        .replace("https://tickets", "http://tickets")
        .replace("backendTLS: {root: /etc/agentgateway/tickets.crt}", "");
    assert!(!check(&text, &["docs".to_owned(), "tickets".to_owned()]).is_empty());
}

#[test]
fn the_exchange_audience_is_separate_from_each_incoming_api() {
    for incoming in [
        "https://mcp.example.test/mcp",
        "https://models.example.test",
        "https://admin.example.test",
        "admin-client",
        "model-client",
    ] {
        let problems = check(
            &EXAMPLE.replace("docs-audience", incoming),
            &["docs".to_owned()],
        );
        assert!(
            problems.iter().any(|p| p.setting.ends_with(".audiences")),
            "{incoming}: {problems:?}"
        );
    }
}

#[test]
fn model_exchanges_also_respect_the_shared_audiences() {
    let model = include_str!("../../../examples/agentgateway/config.yaml");
    let issuer = "http://keycloak:8080/realms/agw-plus";
    let endpoints = [(
        issuer.to_owned(),
        format!("{issuer}/protocol/openid-connect/token"),
    )];
    let check = |text: &str, shared: &str| {
        check_deployment(text, DEFAULT_COMPANION_CHECK, &endpoints, Some(shared), &[])
    };
    let shared = COMPANION
        .replace("https://models.example.test", "http://127.0.0.1:3000")
        .replace("model-client", "agw-plus-gateway")
        .replacen(ISSUER, issuer, 1);
    let same = shared.replace(ISSUER, issuer);
    assert_eq!(check(model, &same), []);
    for missing in [
        same.replace("agw-plus-gateway", "other"),
        same.replacen(issuer, ISSUER, 1),
    ] {
        assert!(
            check(model, &missing)
                .iter()
                .any(|p| p.setting.ends_with(".jwtAuth.audiences"))
        );
    }
    for audience in ["https://mcp.example.test/mcp", "admin-client"] {
        let modified = model.replace("audiences: [premium]", &format!("audiences: [{audience}]"));
        assert!(
            check(&modified, &same)
                .iter()
                .any(|p| p.setting.ends_with(".audiences"))
        );
        if audience == "admin-client" {
            // The same alias at an unrelated issuer cannot make this a gateway token.
            assert_eq!(check(&modified, &shared), []);
        }
    }
}
