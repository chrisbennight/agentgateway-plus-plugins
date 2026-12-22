//! Checks the example schema and policies in `examples/cedar`: they must pass the service's own
//! startup check, and the rules must decide as the examples README describes for the demo users.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use cedar_pdp::authzen::Metadata;
use cedar_pdp::http::{AppState, router};
use cedar_pdp::policy::PolicyStore;
use serde_json::{Value, json};
use tower::ServiceExt;

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/cedar")
}

#[test]
fn example_policies_pass_the_check() {
    let output = Command::new(env!("CARGO_BIN_EXE_cedar-pdp"))
        .arg("--schema")
        .arg(examples().join("schema.cedarschema"))
        .arg("--policies")
        .arg(examples().join("policies"))
        .arg("--check")
        .env_remove("CEDAR_PDP_URL")
        .env_remove("CEDAR_PDP_LISTEN")
        .env_remove("CEDAR_PDP_LOG_LEVEL")
        .output()
        .expect("binary runs");
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("WARN"),
        "the example policies produced validator warnings: {stderr}"
    );
}

/// A demo user as the companion service would describe them, from the claims the example
/// Keycloak realm puts in their token.
fn user(team: &str, organization: &str, roles: &[&str]) -> Value {
    json!({"type": "user", "id": format!("http://keycloak:8080/realms/agw-plus|{team}-user"),
           "properties": {"team": team, "organization": organization, "roles": roles}})
}

/// An API key of a team, as the companion service names it.
fn key(team: &str, name: &str) -> Value {
    json!({"type": "user", "id": format!("key:{team}#{name}"),
           "properties": {"team": team, "roles": []}})
}

/// The model groups the companion service would look up for each example model.
fn model(name: &str) -> Value {
    let group = match name {
        "general-chat" | "general-embed" => "general",
        "frontier-large" => "premium",
        "fraud-detector" => "kserve-fraud",
        other => panic!("not an example model: {other}"),
    };
    json!({"type": "model", "id": name, "properties": {"group": group}})
}

async fn decide(subject: &Value, action: &str, resource: &Value) -> bool {
    decide_body(json!({"subject": subject, "action": {"name": action}, "resource": resource})).await
}

async fn decide_body(body: Value) -> bool {
    decide_with(&examples(), "policies", body).await
}

/// Decides with the schema and policies under `directory`.
async fn decide_with(directory: &Path, policies: &str, body: Value) -> bool {
    let store = PolicyStore::load(
        &directory.join("schema.cedarschema"),
        &directory.join(policies),
    )
    .expect("policies load");
    let metadata = Metadata::new("https://pdp.example.com").expect("valid URL");
    let app = router(Arc::new(AppState::new(store, metadata)));
    let request = Request::builder()
        .method(Method::POST)
        .uri("/access/v1/evaluation")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request builds");
    let response = app.oneshot(request).await.expect("infallible");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let decision: Value = serde_json::from_slice(&bytes).expect("JSON");
    decision["decision"].as_bool().expect("a decision")
}

#[tokio::test]
async fn example_rules_decide_as_documented() {
    // The demo users of examples/keycloak.
    let alice = user("ml-platform", "acme", &["researcher"]);
    let bob = user("ml-platform", "acme", &[]);
    let carol = user("support", "globex", &["researcher"]);
    let dave = user("support", "globex", &[]);

    let cases = [
        // Everyone may use the general models.
        (&dave, "chat", "general-chat", true),
        (&dave, "embeddings", "general-embed", true),
        // Only the ml-platform team may use the expensive model.
        (&bob, "chat", "frontier-large", true),
        (&carol, "chat", "frontier-large", false),
        // Only researchers may run the KServe model.
        (&alice, "infer", "fraud-detector", true),
        (&carol, "infer", "fraud-detector", true),
        (&bob, "infer", "fraud-detector", false),
        // Nobody may run inference on a chat model.
        (&alice, "infer", "general-chat", false),
    ];
    for (subject, action, name, expected) in cases {
        assert_eq!(
            decide(subject, action, &model(name)).await,
            expected,
            "{action} {name} for {subject}"
        );
    }
}

/// A call to an example MCP tool with these arguments, or, with `None`, the question whether the
/// tool could be permitted (which decides whether the caller is shown it).
fn tool_question(subject: &Value, server: &str, tool: &str, arguments: Option<Value>) -> Value {
    let mut body = json!({
        "subject": subject,
        "action": {"name": tool},
        "resource": {"type": "mcp_server", "id": server},
    });
    if let Some(arguments) = arguments {
        body["context"] = json!({"input": arguments});
    }
    body
}

#[tokio::test]
async fn example_tool_rules_decide_as_documented() {
    let alice = user("ml-platform", "acme", &["researcher"]);
    let dave = user("support", "globex", &[]);
    let bot = key("support", "bot");
    let (digest, other) = (key("reports", "ticket-digest"), key("reports", "other"));
    let open_ended = json!({"id": "T-1", "options": {"rows": [1, null, 2.5]}, "limit": null});

    let cases = [
        // Everyone may use every tool of the docs server, whatever its name and arguments.
        (&alice, "docs", "search", json!({"query": "budgets"}), true),
        (&dave, "docs", "anything", open_ended.clone(), true),
        // Only support may use the tickets server.
        (&dave, "tickets", "read", open_ended.clone(), true),
        (&alice, "tickets", "read", json!({"id": "T-1"}), false),
        // An API key is in its team, and one key can be permitted by itself, for one tool.
        (&bot, "tickets", "read", json!({"id": "T-1"}), true),
        (&digest, "tickets", "read", json!({"id": "T-1"}), true),
        (&digest, "tickets", "close", json!({"id": "T-1"}), false),
        (&digest, "tickets", "list", json!({}), false),
        (&digest, "tickets", "delete", json!({"id": "T-1"}), false),
        (&digest, "other", "read", json!({"id": "T-1"}), false),
        (&other, "tickets", "read", json!({"id": "T-1"}), false),
        // Nobody may delete.
        (&dave, "tickets", "delete", json!({"id": "T-1"}), false),
        // Security tickets are never closed, whatever else the call says.
        (&dave, "tickets", "close", open_ended, true),
        (&dave, "tickets", "close", json!({"id": "SEC-1"}), false),
        (
            &dave,
            "tickets",
            "close",
            json!({"id": "SEC-1", "extra": 1.5}),
            false,
        ),
        // An id the rule cannot read does not get around it.
        (&dave, "tickets", "close", json!({"id": ["SEC-1"]}), false),
        (&dave, "tickets", "close", json!({}), false),
        // A server no policy names.
        (&dave, "other", "read", json!({}), false),
    ];
    for (subject, server, tool, arguments, expected) in cases {
        let question = tool_question(subject, server, tool, Some(arguments));
        assert_eq!(decide_body(question.clone()).await, expected, "{question}");
    }

    for (subject, server, tool, expected) in [
        (&alice, "docs", "search", true),
        (&dave, "tickets", "read", true),
        // Support is shown the close tool, because some tickets may be closed.
        (&dave, "tickets", "close", true),
        (&dave, "tickets", "delete", false),
        (&digest, "tickets", "read", true),
        (&digest, "tickets", "close", false),
        (&other, "tickets", "read", false),
        (&alice, "tickets", "read", false),
        (&alice, "tickets", "close", false),
    ] {
        let question = tool_question(subject, server, tool, None);
        assert_eq!(decide_body(question.clone()).await, expected, "{question}");
    }
}

/// The example schema and policies from when every tool had to be declared decide as they did,
/// except that arguments they do not declare no longer refuse a call.
#[tokio::test]
async fn a_schema_that_declares_every_tool_keeps_working() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/declared-tools");
    let alice = user("ml-platform", "acme", &["researcher"]);
    let dave = user("support", "globex", &[]);
    let (digest, other) = (key("reports", "ticket-digest"), key("reports", "other"));
    for (subject, server, tool, arguments, expected) in [
        (&digest, "tickets", "read", Some(json!({"id": "T-1"})), true),
        (&digest, "tickets", "read", None, true),
        (
            &digest,
            "tickets",
            "close",
            Some(json!({"id": "T-1"})),
            false,
        ),
        (&other, "tickets", "read", Some(json!({"id": "T-1"})), false),
        (&alice, "docs", "search", Some(json!({"query": "a"})), true),
        (&dave, "docs", "search", None, true),
        (&dave, "tickets", "read", Some(json!({"id": "T-1"})), true),
        (&alice, "tickets", "read", Some(json!({"id": "T-1"})), false),
        (&alice, "tickets", "read", None, false),
        (&dave, "tickets", "close", Some(json!({"id": "T-1"})), true),
        (&dave, "tickets", "close", None, true),
        (
            &dave,
            "tickets",
            "close",
            Some(json!({"id": "SEC-1"})),
            false,
        ),
        (&dave, "tickets", "close", Some(json!({"id": 7})), false),
        (&dave, "tickets", "close", Some(json!({})), false),
        (
            &dave,
            "tickets",
            "close",
            Some(json!({"id": "T-1", "reason": 1.5})),
            false,
        ),
        // These policies permit the tools in a group, so not one that is in none.
        (
            &dave,
            "tickets",
            "delete",
            Some(json!({"id": "T-1"})),
            false,
        ),
        // Refused before: an argument nobody declared, and null for an optional one.
        (
            &dave,
            "tickets",
            "close",
            Some(json!({"id": "T-1", "extra": true, "reason": null})),
            true,
        ),
    ] {
        let question = tool_question(subject, server, tool, arguments);
        assert_eq!(
            decide_with(&fixture, "mcp.cedar", question.clone()).await,
            expected,
            "{question}"
        );
    }
}
