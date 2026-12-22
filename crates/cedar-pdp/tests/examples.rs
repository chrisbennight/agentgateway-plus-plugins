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
    decide_with(&examples(), body).await
}

/// What the schema and policies in `directory` decide.
async fn decide_with(directory: &Path, body: Value) -> bool {
    let store = PolicyStore::load(
        &directory.join("schema.cedarschema"),
        &directory.join("policies"),
    )
    .expect("the policies load");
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

/// A question about calling an MCP tool with these arguments, or, with `None`, whether the tool
/// could be permitted (which decides whether the caller is shown it).
fn about_tool(subject: &Value, server: &str, tool: &str, arguments: Option<Value>) -> Value {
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

async fn tool(subject: &Value, server: &str, tool: &str, arguments: Option<Value>) -> bool {
    decide_body(about_tool(subject, server, tool, arguments)).await
}

#[tokio::test]
async fn example_tool_rules_decide_as_documented() {
    let alice = user("ml-platform", "acme", &["researcher"]);
    let dave = user("support", "globex", &[]);

    // Everyone may use every tool of the docs server, which the schema does not declare.
    for (name, arguments) in [
        ("search", json!({"query": "budgets"})),
        (
            "ask",
            json!({"filter": {"price": 1.5, "tags": ["a", null]}, "cursor": null}),
        ),
    ] {
        assert!(tool(&alice, "docs", name, Some(arguments)).await);
        assert!(tool(&dave, "docs", name, None).await);
    }
    // Only support may use the tickets server, and no other server.
    let ticket = || Some(json!({"id": "T-1"}));
    assert!(tool(&dave, "tickets", "read", ticket()).await);
    assert!(tool(&dave, "tickets", "a-new-tool", ticket()).await);
    for arguments in [ticket(), None] {
        assert!(!tool(&alice, "tickets", "read", arguments.clone()).await);
        assert!(!tool(&dave, "payments", "read", arguments.clone()).await);
        // Nobody may delete a ticket, or sees the tool.
        assert!(!tool(&dave, "tickets", "delete", arguments).await);
    }
    // An API key is in its team, and one key can be permitted by itself.
    let key = |team: &str, name: &str| {
        json!({"type": "user", "id": format!("key:{team}#{name}"),
               "properties": {"team": team, "roles": []}})
    };
    assert!(tool(&key("support", "bot"), "tickets", "read", ticket()).await);
    let digest = key("reports", "ticket-digest");
    assert!(tool(&digest, "tickets", "read", ticket()).await);
    assert!(!tool(&digest, "tickets", "close", ticket()).await);
    assert!(!tool(&key("reports", "other"), "tickets", "read", ticket()).await);
    // Support is shown the close tool. Security tickets are never closed, and other tickets only
    // with a reason. An id that is no text cannot be compared, so that call is refused.
    assert!(tool(&dave, "tickets", "close", None).await);
    for (arguments, expected) in [
        (json!({"id": "T-1", "reason": "done"}), true),
        (
            json!({"id": "T-1", "reason": "done", "notify": [1.5]}),
            true,
        ),
        (json!({"id": "SEC-1", "reason": "done"}), false),
        (json!({"id": 7, "reason": "done"}), false),
        (json!({"id": "T-1"}), false),
        (json!({"id": "T-1", "reason": null}), false),
    ] {
        assert_eq!(
            tool(&dave, "tickets", "close", Some(arguments.clone())).await,
            expected,
            "{arguments}"
        );
    }
}

/// A schema and policies written when every tool and argument had to be declared.
#[tokio::test]
async fn rules_for_declared_tools_keep_working() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/declared-tools");
    let alice = user("ml-platform", "acme", &[]);
    let dave = user("support", "globex", &[]);
    for (subject, server, tool, arguments, expected) in [
        (&alice, "docs", "search", json!({"query": "budgets"}), true),
        (&dave, "tickets", "read", json!({"id": "T-1"}), true),
        (&alice, "tickets", "read", json!({"id": "T-1"}), false),
        (&dave, "tickets", "close", json!({"id": "T-1"}), true),
        (&dave, "tickets", "close", json!({"id": "SEC-1"}), false),
        // A group of tools still holds only the tools declared in it.
        (&dave, "tickets", "delete", json!({"id": "T-1"}), false),
    ] {
        let body = about_tool(subject, server, tool, Some(arguments));
        assert_eq!(
            decide_with(&directory, body.clone()).await,
            expected,
            "{body}"
        );
    }
}
