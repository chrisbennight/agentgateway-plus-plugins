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
    let store = PolicyStore::load(
        &examples().join("schema.cedarschema"),
        &examples().join("policies"),
    )
    .expect("example policies load");
    let metadata = Metadata::new("https://pdp.example.com").expect("valid URL");
    let app = router(Arc::new(AppState::new(store, metadata)));
    let body = json!({"subject": subject, "action": {"name": action}, "resource": resource});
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
