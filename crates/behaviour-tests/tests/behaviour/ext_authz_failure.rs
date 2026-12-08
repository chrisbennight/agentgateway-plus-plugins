//! What agentgateway does when the external authorization service cannot answer in time.
//!
//! The deployment gives authorization checks 300 ms and keeps the default failure mode, which
//! must refuse the request (403) when the service is slow or unreachable. This must hold for the
//! route-level check and for the backend-level check that runs before each server attempt.

use std::time::{Duration, Instant};

use behaviour_tests::UNREACHABLE_FROM_GATEWAY;
use behaviour_tests::ext_authz::{Decision, ExtAuthzServer};
use behaviour_tests::gateway::Gateway;
use behaviour_tests::model_server::ModelServer;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::{config_with_routes, get};

/// The check timeout this deployment uses.
const CHECK_TIMEOUT: &str = "300ms";

/// How long the slow service waits before answering. It is longer than agentgateway's built-in
/// 2 second default, so a quick refusal proves the 300 ms setting is what applied.
const SLOW_ANSWER: Duration = Duration::from_secs(3);

/// The slowest acceptable refusal of a slow check: the 300 ms timeout plus generous headroom,
/// but well under the built-in 2 second default.
const REFUSAL_DEADLINE: Duration = Duration::from_millis(1500);

/// Where the ext_authz policy is attached.
#[derive(Clone, Copy)]
enum Level {
    /// On the route: checked once before a backend is chosen.
    Route,
    /// On the backend: checked before each attempt to reach that server.
    Backend,
}

/// An `extAuthz` policy calling `address` over gRPC with the deployment's timeout and the default
/// failure mode.
fn ext_authz(address: &str) -> Value {
    json!({
        "host": address,
        "policies": {"http": {"requestTimeout": CHECK_TIMEOUT}},
    })
}

/// A route at exact `path` that forwards to `model`, with an ext_authz policy calling
/// `authz_address` attached at `level`.
fn route(name: &str, path: &str, level: Level, authz_address: &str, model: &ModelServer) -> Value {
    let mut backend = json!({"host": model.address_from_gateway()});
    let mut route = json!({
        "name": name,
        "matches": [{"path": {"exact": path}}],
        "backends": [],
    });
    match level {
        Level::Route => route["policies"] = json!({"extAuthz": ext_authz(authz_address)}),
        Level::Backend => backend["policies"] = json!({"extAuthz": ext_authz(authz_address)}),
    }
    route["backends"] = json!([backend]);
    route
}

async fn check_failures_are_refused(level: Level) {
    let model = ModelServer::start().await.expect("start model server");
    let allowing = ExtAuthzServer::start()
        .await
        .expect("start allowing service");
    let slow = ExtAuthzServer::start_with(Decision::Allow, SLOW_ANSWER)
        .await
        .expect("start slow service");
    let gateway = Gateway::start(config_with_routes(json!([
        route(
            "allowed",
            "/allowed",
            level,
            &allowing.address_from_gateway(),
            &model
        ),
        route("slow", "/slow", level, &slow.address_from_gateway(), &model),
        route(
            "unreachable",
            "/unreachable",
            level,
            UNREACHABLE_FROM_GATEWAY,
            &model,
        ),
    ])))
    .await
    .expect("start gateway");

    // Control: with a service that answers at once, the request goes through, so the refusals
    // below come from the failures and not from a broken configuration.
    let (status, body) = get(&gateway, "/allowed", None).await;
    assert_eq!(status, StatusCode::OK, "allowed check; body: {body}");
    assert_eq!(allowing.check_count(), 1);
    assert_eq!(model.request_count(), 1);

    let started = Instant::now();
    let (status, body) = get(&gateway, "/slow", None).await;
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::FORBIDDEN, "slow service; body: {body}");
    assert!(
        slow.check_count() >= 1,
        "the slow service was never called, so the refusal has another cause"
    );
    assert!(
        elapsed < REFUSAL_DEADLINE,
        "a slow service was refused after {elapsed:?}, so the {CHECK_TIMEOUT} timeout did not apply"
    );

    let (status, body) = get(&gateway, "/unreachable", None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreachable service; body: {body}"
    );

    assert_eq!(
        model.request_count(),
        1,
        "a request whose check failed reached the server"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn route_level_ext_authz_refuses_when_the_service_is_slow_or_unreachable() {
    check_failures_are_refused(Level::Route).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn backend_level_ext_authz_refuses_when_the_service_is_slow_or_unreachable() {
    check_failures_are_refused(Level::Backend).await;
}
