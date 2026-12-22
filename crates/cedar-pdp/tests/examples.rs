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
    let store = PolicyStore::load(
        &examples().join("schema.cedarschema"),
        &examples().join("policies"),
    )
    .expect("example policies load");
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
async fn tool(subject: &Value, server: &str, tool: &str, arguments: Option<Value>) -> bool {
    let mut body = json!({
        "subject": subject,
        "action": {"name": tool},
        "resource": {"type": "mcp_server", "id": server},
    });
    if let Some(arguments) = arguments {
        body["context"] = json!({"input": arguments});
    }
    decide_body(body).await
}

#[tokio::test]
async fn example_tool_rules_decide_as_documented() {
    let alice = user("ml-platform", "acme", &["researcher"]);
    let dave = user("support", "globex", &[]);

    // Everyone may search the docs server.
    assert!(tool(&alice, "docs", "search", Some(json!({"query": "budgets"}))).await);
    assert!(tool(&dave, "docs", "search", None).await);
    // Only support may use the tickets server.
    assert!(tool(&dave, "tickets", "read", Some(json!({"id": "T-1"}))).await);
    assert!(!tool(&alice, "tickets", "read", Some(json!({"id": "T-1"}))).await);
    assert!(!tool(&alice, "tickets", "read", None).await);
    // An API key is in its team, and one key can be permitted by itself.
    let key = |team: &str, name: &str| {
        json!({"type": "user", "id": format!("key:{team}#{name}"),
               "properties": {"team": team, "roles": []}})
    };
    let ticket = || Some(json!({"id": "T-1"}));
    assert!(tool(&key("support", "bot"), "tickets", "read", ticket()).await);
    let digest = key("reports", "ticket-digest");
    assert!(tool(&digest, "tickets", "read", ticket()).await);
    assert!(!tool(&digest, "tickets", "close", ticket()).await);
    assert!(!tool(&key("reports", "other"), "tickets", "read", ticket()).await);
    // Security tickets are never closed, but support is still shown the close tool.
    assert!(
        tool(
            &dave,
            "tickets",
            "close",
            Some(json!({"id": "T-1", "reason": "done"}))
        )
        .await
    );
    assert!(!tool(&dave, "tickets", "close", Some(json!({"id": "SEC-1"}))).await);
    assert!(tool(&dave, "tickets", "close", None).await);
    // A tool the schema does not declare, or one of another server, is refused.
    assert!(!tool(&dave, "tickets", "delete", Some(json!({"id": "T-1"}))).await);
    assert!(!tool(&dave, "tickets", "delete", None).await);
    assert!(!tool(&dave, "docs", "read", Some(json!({"id": "T-1"}))).await);
    // Arguments that do not match the declared types are refused.
    for arguments in [
        json!({}),
        json!({"id": 7}),
        json!({"id": "T-1", "extra": true}),
        json!({"id": "T-1", "reason": 1.5}),
    ] {
        assert!(
            !tool(&dave, "tickets", "close", Some(arguments.clone())).await,
            "{arguments}"
        );
    }
}
