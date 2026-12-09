//! Small helpers shared by the behaviour tests.

use std::time::Duration;

use behaviour_tests::gateway::{ADMIN_PORT, Gateway, LISTENER_PORT};
use behaviour_tests::wait::{Gate, poll_until};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};

/// How long to wait for the gateway to take a failing provider out of rotation. It normally
/// takes a few milliseconds; the rest is headroom for a heavily loaded machine.
const OUT_OF_ROTATION_TIMEOUT: Duration = Duration::from_secs(10);

/// A configuration with one HTTP gateway named `default` on [`LISTENER_PORT`] and these routes.
pub fn config_with_routes(routes: Value) -> Value {
    json!({
        "gateways": {"default": {"port": LISTENER_PORT}},
        "routes": routes,
    })
}

/// Like [`config_with_routes`], with the admin API open to the test, as
/// [`open_once_out_of_rotation`] needs.
pub fn config_with_routes_and_admin(routes: Value) -> Value {
    let mut config = config_with_routes(routes);
    config["config"] = json!({"adminAddr": format!("0.0.0.0:{ADMIN_PORT}")});
    config
}

/// Adds to the `ai` provider `provider` a `health` policy that keeps it out of rotation for a
/// minute after a failure, instead of agentgateway's default of 3 seconds. A test that uses
/// [`open_once_out_of_rotation`] needs this for the provider it waits on: on a heavily loaded
/// machine the test can take longer than 3 seconds to see the provider out of rotation and let
/// the request go on, and by then the provider would be back. How long a provider stays out
/// does not change which provider agentgateway chooses while it is out.
pub fn with_long_eviction(mut provider: Value) -> Value {
    provider["policies"]["health"] = json!({"eviction": {"duration": "60s"}});
    provider
}

/// Opens `gate` once the gateway has taken the `ai` provider `provider` out of rotation. Fails the
/// test if that is not seen within [`OUT_OF_ROTATION_TIMEOUT`], opening the gate first so the
/// request in progress can finish.
///
/// A failed attempt does not take its server out of rotation at once: agentgateway records the
/// failure and moves the server out of rotation in background tasks. A retry chosen before those
/// tasks have run still goes to the failed server; on a heavily loaded machine every retry can be
/// chosen that early. To check failover within one request, a test holds the failing server's
/// answers to every attempt after the first at `gate` (see `hold_after_first` on the fake
/// servers) and runs this alongside the request, so the request's next attempt is chosen only
/// once the server is out of rotation. The provider must be configured
/// [`with_long_eviction`].
pub async fn open_once_out_of_rotation(gateway: &Gateway, provider: &str, gate: &Gate) {
    let seen = poll_until(
        OUT_OF_ROTATION_TIMEOUT,
        Duration::from_millis(10),
        || async {
            // A failed read counts as "not yet": on a loaded machine one can fail now and then.
            let out = gateway.provider_out_of_rotation(provider).await;
            matches!(out, Ok(true)).then_some(())
        },
    )
    .await;
    gate.open();
    assert!(
        seen.is_some(),
        "the gateway did not report {provider} out of rotation within {OUT_OF_ROTATION_TIMEOUT:?}"
    );
}

/// Sends a request and returns its status and body, failing the test if it cannot be sent.
pub async fn send(request: RequestBuilder) -> (StatusCode, String) {
    let response: Response = request.send().await.expect("request reaches the gateway");
    let status = response.status();
    let body = response.text().await.expect("response body is readable");
    (status, body)
}

/// Sends `GET path` to the gateway with an optional bearer token.
pub async fn get(gateway: &Gateway, path: &str, token: Option<&str>) -> (StatusCode, String) {
    let mut request = gateway.client().get(gateway.url(path));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    send(request).await
}
