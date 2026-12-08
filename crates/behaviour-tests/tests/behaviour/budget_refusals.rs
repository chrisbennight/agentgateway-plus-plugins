//! How a budget refusal from the authorization service reaches the caller.
//!
//! When a budget is used up, the companion service denies the check with HTTP 429, a body
//! explaining which budget ran out, and a `retry-after` header saying when the period resets. The
//! caller must receive exactly that, from the route-level check and from the backend-level check,
//! and the model server must not be called.

use std::time::Duration;

use behaviour_tests::ext_authz::{Decision, ExtAuthzServer};
use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::model_server::ModelServer;
use reqwest::StatusCode;
use serde_json::json;

use crate::report_support::{chat, custom_ai_backend};

const REFUSAL_BODY: &str =
    r#"{"error":{"type":"budget_exceeded","message":"The team budget for this hour is used up."}}"#;
const RETRY_AFTER: &str = "1800";

/// Where the denying check is attached.
#[derive(Clone, Copy, Debug)]
enum Level {
    Route,
    Backend,
}

async fn refusal_reaches_the_caller_unchanged(level: Level) {
    let model = ModelServer::start().await.expect("start model server");
    let refusing = ExtAuthzServer::start_with(
        Decision::DenyWithHeaders {
            status: 429,
            body: REFUSAL_BODY.to_owned(),
            headers: vec![
                ("retry-after".to_owned(), RETRY_AFTER.to_owned()),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
        },
        Duration::ZERO,
    )
    .await
    .expect("start refusing service");
    let ext_authz = json!({"extAuthz": {"host": refusing.address_from_gateway()}});
    let mut backend = custom_ai_backend("self-hosted", &model);
    let mut route = json!({"name": "chat", "backends": []});
    match level {
        Level::Route => route["policies"] = ext_authz,
        Level::Backend => backend["ai"]["policies"] = ext_authz,
    }
    route["backends"] = json!([backend]);
    let gateway = Gateway::start(json!({
        "gateways": {"default": {"port": LISTENER_PORT}},
        "routes": [route],
    }))
    .await
    .expect("start gateway");

    let reply = chat(&gateway, "any-model", &[]).await;
    assert_eq!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{level:?}; body: {}",
        reply.body
    );
    assert_eq!(reply.body, REFUSAL_BODY, "{level:?}");
    assert_eq!(
        reply
            .headers
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some(RETRY_AFTER),
        "{level:?}; headers: {:?}",
        reply.headers
    );
    assert_eq!(refusing.check_count(), 1, "{level:?}");
    assert_eq!(
        model.request_count(),
        0,
        "{level:?}: a refused request reached the model server"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn route_level_budget_refusal_reaches_the_caller_unchanged() {
    refusal_reaches_the_caller_unchanged(Level::Route).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn backend_level_budget_refusal_reaches_the_caller_unchanged() {
    refusal_reaches_the_caller_unchanged(Level::Backend).await;
}
