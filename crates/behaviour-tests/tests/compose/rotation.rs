//! Signing-key rotation at Keycloak, through the running stack, as an administrator would do it:
//! a new key provider added through Keycloak's admin API, then the old one removed.
//!
//! agentgateway fetches Keycloak's key set again every 15 minutes, because Keycloak answers it
//! with `Cache-Control: no-cache` and no lifetime. So each step waits up to that long for the
//! gateway, and the test takes up to about half an hour after the stack is up. It is left out of
//! the per-push end-to-end job and runs on a schedule of its own
//! (`.github/workflows/key-rotation.yml`):
//!
//! ```sh
//! cargo test -p behaviour-tests --locked --test compose -- --ignored --exact \
//!     rotation::keycloak_key_rotation_is_picked_up_without_a_restart --nocapture
//! ```

use std::future::Future;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{
    Stack, assert_compose_runs_the_pinned_agentgateway_image, client, example_setting,
    gateway_container_state, token, token_request,
};

/// How long each step waits for the gateway to fetch Keycloak's key set again: its 15-minute
/// refresh, and a minute to spare.
const KEY_REFRESH_BOUND: Duration = Duration::from_secs(16 * 60);

/// How often the gateway is asked while waiting.
const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// The demo realm's key provider, and the one the test adds with a higher priority, so Keycloak
/// signs new tokens with its key.
const OLD_PROVIDER: &str = "rsa-signing-1";
const NEW_PROVIDER: &str = "rsa-signing-2";

/// A test-only access token lifetime, long enough that a token signed with the old key is still
/// valid when the test checks that the gateway refuses it once the key is gone. The demo realm's
/// five minutes would let the token expire first, and the test could not tell why it was refused.
const TEST_TOKEN_LIFESPAN_SECONDS: u64 = 3600;

/// Signs in as the demo administrator and returns an access token for Keycloak's admin API. Each
/// call signs in again, because the administrator's tokens last only a minute.
async fn admin_token(keycloak: &str) -> String {
    let password = example_setting("KEYCLOAK_ADMIN_PASSWORD");
    let form = [
        ("grant_type", "password"),
        ("client_id", "admin-cli"),
        ("username", "admin"),
        ("password", password.as_str()),
    ];
    token_request(keycloak, "master", &form, "administrator sign-in").await
}

/// Sends a request to the demo realm's admin API at `path`, as the demo administrator, and
/// returns the status and the body (JSON, or null when empty).
async fn admin(
    keycloak: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = client()
        .request(
            method,
            format!("http://{keycloak}/admin/realms/agw-plus{path}"),
        )
        .bearer_auth(admin_token(keycloak).await);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("Keycloak answers");
    let status = response.status();
    let text = response.text().await.expect("body");
    let body = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    (status, body)
}

/// The id of the demo realm's key provider named `name`.
async fn provider_id(keycloak: &str, name: &str) -> String {
    let (status, found) = admin(
        keycloak,
        reqwest::Method::GET,
        &format!("/components?type=org.keycloak.keys.KeyProvider&name={name}"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "finding the key provider {name}: {found}"
    );
    let found = found.as_array().expect("a list of key providers");
    assert_eq!(found.len(), 1, "one key provider named {name}: {found:?}");
    found[0]["id"].as_str().expect("a provider id").to_owned()
}

/// The key ids Keycloak publishes in the demo realm's key set, and the answer's `Cache-Control`
/// header.
async fn published_keys(keycloak: &str) -> (Vec<String>, String) {
    let response = client()
        .get(format!(
            "http://{keycloak}/realms/agw-plus/protocol/openid-connect/certs"
        ))
        .send()
        .await
        .expect("Keycloak answers");
    assert_eq!(response.status(), StatusCode::OK, "the key set");
    let cache_control = response
        .headers()
        .get(reqwest::header::CACHE_CONTROL)
        .map(|value| value.to_str().unwrap_or("(not text)").to_owned())
        .unwrap_or_else(|| "(none)".to_owned());
    let keys: Value = response.json().await.expect("a key set");
    let kids = keys["keys"]
        .as_array()
        .expect("a list of keys")
        .iter()
        .filter_map(|key| key["kid"].as_str().map(str::to_owned))
        .collect();
    (kids, cache_control)
}

/// The key id in a token's header.
fn kid(token: &str) -> String {
    jsonwebtoken::decode_header(token)
        .expect("a JWT")
        .kid
        .expect("Keycloak names its signing key")
}

/// The status the gateway answers a model list with `token` with: 200 once it holds the token's
/// signing key, 401 while it does not. A model list reaches no model server and is not charged.
async fn list_status(gateway: &str, token: &str) -> StatusCode {
    let response = client()
        .get(format!("http://{gateway}/v1/models"))
        .bearer_auth(token)
        .send()
        .await
        .expect("the gateway answers");
    response.status()
}

/// Asks `status` every few seconds until it answers `wanted`, for at most [`KEY_REFRESH_BOUND`],
/// and returns how long that took, or `None` if it never did. Any answer other than 200 or 401
/// fails the test at once.
async fn wait_for<F, Fut>(wanted: StatusCode, mut status: F) -> Option<Duration>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = StatusCode>,
{
    let start = Instant::now();
    loop {
        let answer = status().await;
        assert!(
            answer == StatusCode::OK || answer == StatusCode::UNAUTHORIZED,
            "the gateway answers 200 or 401, not {answer}"
        );
        if answer == wanted {
            return Some(start.elapsed());
        }
        if start.elapsed() >= KEY_REFRESH_BOUND {
            return None;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Minutes and seconds, for the measurements the test prints.
fn minutes(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!("{}m{:02}s", seconds / 60, seconds % 60)
}

/// Keycloak rotates its signing key while the stack runs, and the gateway follows without a
/// restart. With the example configuration and realm, and the access token lifetime raised to an
/// hour through the admin API (test only):
///
/// - alice's token, signed with the realm's key, is accepted;
/// - an administrator adds a new RSA key provider with a higher priority through the admin API:
///   Keycloak publishes both keys and signs alice's next token with the new one. Within 16
///   minutes the gateway accepts it, and the token signed with the old key is still accepted;
/// - the administrator removes the old provider: Keycloak stops publishing its key, and within 16
///   minutes the gateway refuses the token signed with it, with 401, while the new key's token is
///   still accepted;
/// - agentgateway's container was never recreated or restarted.
///
/// The test prints how long the gateway took for each step, and Keycloak's `Cache-Control` answer
/// for the key set, which is why it takes that long.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "waits up to half an hour for the gateway's key refresh; run with the key rotation workflow"]
async fn keycloak_key_rotation_is_picked_up_without_a_restart() {
    assert_compose_runs_the_pinned_agentgateway_image();
    let stack = Stack::new("rotation");
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);
    let gateway = stack.published("agentgateway", "3000");
    let keycloak = stack.published("keycloak", "8080");
    let gateway_state = gateway_container_state(&stack);

    let (status, realm) = admin(
        &keycloak,
        reqwest::Method::PUT,
        "",
        Some(json!({"accessTokenLifespan": TEST_TOKEN_LIFESPAN_SECONDS})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "raising the token lifetime: {realm}"
    );

    // A token signed with the realm's key, valid for the rest of the test.
    let old_token = token(&keycloak, "alice").await;
    let old_kid = kid(&old_token);
    let claims: Value =
        jsonwebtoken::dangerous::insecure_decode_claims(&old_token).expect("claims");
    let lifetime = claims["exp"].as_u64().expect("exp") - claims["iat"].as_u64().expect("iat");
    assert_eq!(
        lifetime, TEST_TOKEN_LIFESPAN_SECONDS,
        "the old key's token lasts an hour"
    );
    let (published, cache_control) = published_keys(&keycloak).await;
    assert!(
        published.contains(&old_kid),
        "Keycloak publishes {old_kid}: {published:?}"
    );
    println!("Keycloak's key set answer has Cache-Control: {cache_control}");
    assert_eq!(
        list_status(&gateway, &old_token).await,
        StatusCode::OK,
        "a token signed with the realm's key is accepted"
    );

    // The rotation: a new key provider with a higher priority, so Keycloak signs with its key
    // and keeps publishing the old one.
    let (status, realm) = admin(&keycloak, reqwest::Method::GET, "", None).await;
    assert_eq!(status, StatusCode::OK, "reading the realm: {realm}");
    let realm_id = realm["id"].as_str().expect("the realm's id").to_owned();
    let (status, added) = admin(
        &keycloak,
        reqwest::Method::POST,
        "/components",
        Some(json!({
            "name": NEW_PROVIDER,
            "providerId": "rsa-generated",
            "providerType": "org.keycloak.keys.KeyProvider",
            "parentId": realm_id,
            "config": {
                "priority": ["200"],
                "keySize": ["2048"],
                "algorithm": ["RS256"],
                "active": ["true"],
                "enabled": ["true"],
            },
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "adding a key provider: {added}"
    );
    let (status, keys) = admin(&keycloak, reqwest::Method::GET, "/keys", None).await;
    assert_eq!(status, StatusCode::OK, "reading the realm's keys: {keys}");
    let new_kid = keys["active"]["RS256"]
        .as_str()
        .expect("an active RS256 key")
        .to_owned();
    assert_ne!(new_kid, old_kid, "Keycloak signs with the new key");
    let new_token = token(&keycloak, "alice").await;
    assert_eq!(
        kid(&new_token),
        new_kid,
        "alice's next token is signed with the new key"
    );
    let (published, _) = published_keys(&keycloak).await;
    assert!(
        published.contains(&old_kid) && published.contains(&new_kid),
        "Keycloak publishes both keys: {published:?}"
    );

    // The gateway accepts the new key's token once it has fetched the key set again.
    let picked_up = wait_for(StatusCode::OK, || list_status(&gateway, &new_token))
        .await
        .unwrap_or_else(|| {
            panic!("the gateway did not accept the new key within {KEY_REFRESH_BOUND:?}")
        });
    println!(
        "the gateway accepted a token signed with the new key {} after it was added",
        minutes(picked_up)
    );
    assert_eq!(
        list_status(&gateway, &old_token).await,
        StatusCode::OK,
        "the old key's token is still accepted while Keycloak publishes the old key"
    );

    // The old key is retired: its provider is removed, and Keycloak stops publishing it.
    let old_provider = provider_id(&keycloak, OLD_PROVIDER).await;
    let (status, removed) = admin(
        &keycloak,
        reqwest::Method::DELETE,
        &format!("/components/{old_provider}"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "removing the old key provider: {removed}"
    );
    let (published, _) = published_keys(&keycloak).await;
    assert!(
        !published.contains(&old_kid) && published.contains(&new_kid),
        "Keycloak publishes only the new key: {published:?}"
    );

    // The gateway refuses the old key's token, still unexpired, once it has fetched the key set
    // again.
    let retired = wait_for(StatusCode::UNAUTHORIZED, || {
        list_status(&gateway, &old_token)
    })
    .await
    .unwrap_or_else(|| {
        panic!("the gateway still accepted the retired key after {KEY_REFRESH_BOUND:?}")
    });
    println!(
        "the gateway refused a token signed with the retired key {} after it was removed",
        minutes(retired)
    );
    let claims: Value =
        jsonwebtoken::dangerous::insecure_decode_claims(&old_token).expect("claims");
    assert!(
        claims["exp"].as_u64().expect("exp") > crate::now(),
        "the old key's token had not expired, so it was refused for its key"
    );
    assert_eq!(
        list_status(&gateway, &new_token).await,
        StatusCode::OK,
        "the new key's token is still accepted"
    );

    assert_eq!(
        gateway_container_state(&stack),
        gateway_state,
        "agentgateway was not restarted"
    );
}
