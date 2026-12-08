//! Small helpers shared by the behaviour tests.

use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};

/// A configuration with one HTTP gateway named `default` on [`LISTENER_PORT`] and these routes.
pub fn config_with_routes(routes: Value) -> Value {
    json!({
        "gateways": {"default": {"port": LISTENER_PORT}},
        "routes": routes,
    })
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
