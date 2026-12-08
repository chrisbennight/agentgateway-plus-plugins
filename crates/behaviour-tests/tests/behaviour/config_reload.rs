//! Configuration changes take effect without restarting agentgateway.

use std::time::Duration;

use behaviour_tests::gateway::Gateway;
use behaviour_tests::wait::poll_until;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::{config_with_routes, get};

/// Reload takes about 3 seconds; the rest is headroom for slow CI machines.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(20);

/// A configuration whose only route answers every request with `body`.
fn answering(body: &str) -> Value {
    config_with_routes(json!([{
        "name": "fixed-answer",
        "policies": {"directResponse": {"body": body, "status": 200}},
    }]))
}

/// The gateway watches its configuration file: rewriting the file in the mounted directory
/// changes its behaviour while the same container keeps running.
#[tokio::test(flavor = "multi_thread")]
async fn configuration_file_changes_apply_without_a_restart() {
    let gateway = Gateway::start(answering("before"))
        .await
        .expect("start gateway");
    let (status, body) = get(&gateway, "/", None).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "before"));

    gateway
        .replace_config(answering("after"))
        .await
        .expect("rewrite configuration");
    // A request can fail while the listener is being replaced; that only means "not yet".
    let reloaded = poll_until(RELOAD_TIMEOUT, Duration::from_millis(200), || async {
        let response = gateway.client().get(gateway.url("/")).send().await.ok()?;
        let status = response.status();
        let body = response.text().await.ok()?;
        (status == StatusCode::OK && body == "after").then_some(())
    })
    .await;
    assert!(
        reloaded.is_some(),
        "the new configuration did not apply within {RELOAD_TIMEOUT:?}"
    );
}
