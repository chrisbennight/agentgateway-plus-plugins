//! KServe v2 inference through agentgateway.
//!
//! A plain route does not fail over between backends (see `routing`), so each KServe server group
//! is configured as a priority group of an `ai` backend. Each provider passes every request
//! through unchanged (`routes: {"*": "passthrough"}`), so agentgateway does not try to read
//! inference requests as chat requests, and failover between the groups still works. Servers
//! that need the caller's identity get a token exchanged for their own audience.

use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::{
    ACCESS_TOKEN_TYPE_URN, DEFAULT_AUDIENCE, TOKEN_EXCHANGE_GRANT, TOKEN_PATH, TokenIssuer,
};
use behaviour_tests::kserve::{KServeServer, OUTPUT_VALUE};
use behaviour_tests::recording::RecordedRequest;
use behaviour_tests::wait::Gate;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::{
    config_with_routes, config_with_routes_and_admin, open_once_out_of_rotation, send,
    with_long_eviction,
};

/// The inference path every test calls.
pub(crate) const INFER_PATH: &str = "/v2/models/fraud-detector/infer";

/// How many requests after the first may still fail before failover must have applied.
const LATER_REQUEST_LIMIT: usize = 5;

/// How many times the gateway retries a failed attempt on routes that retry.
const RETRIES: usize = 2;

/// An `ai` provider that passes every request through unchanged to the KServe server at
/// `server`, with extra backend `policies` such as token exchange.
fn kserve_provider(name: &str, server: &KServeServer, mut policies: Value) -> Value {
    policies["ai"] = json!({"routes": {"*": "passthrough"}});
    json!({
        "name": name,
        "provider": {"custom": {}},
        "hostOverride": server.address_from_gateway(),
        "policies": policies,
    })
}

/// A route for every KServe path that sends requests to a failing primary group and a healthy
/// fallback group, with extra route `policies` such as retries.
fn kserve_route(primary: Value, fallback: Value, policies: Value) -> Value {
    json!({
        "name": "kserve",
        "matches": [{"path": {"pathPrefix": "/v2/"}}],
        "policies": policies,
        "backends": [{"ai": {"groups": [
            {"providers": [primary]},
            {"providers": [fallback]},
        ]}}],
    })
}

fn retry_policy() -> Value {
    json!({"retry": {"attempts": RETRIES, "codes": [500, 502, 503, 504]}})
}

/// A JSON inference request written with unusual spacing and key order, so any re-encoding by
/// the gateway would change its bytes.
pub(crate) const JSON_BODY: &[u8] = br#"{ "parameters" : {"z":1,"a":2},
  "inputs":[ {"name":"input-0","shape":[3],"datatype":"FP32","data":[1.5, 2.0,  -0.25]} ],
  "id" : "json-request" }"#;

/// A request using KServe's binary tensor extension: a JSON header whose length is given in the
/// `Inference-Header-Content-Length` header, followed by raw tensor bytes. Returns the header
/// length and the whole body.
pub(crate) fn binary_body() -> (usize, Vec<u8>) {
    let header = br#"{"id":"binary-request","inputs":[{"name":"input-0","shape":[4],"datatype":"FP32","parameters":{"binary_data_size":16}}]}"#;
    let mut body = header.to_vec();
    // Four little-endian 32-bit floats, including bytes that are not valid UTF-8 or JSON.
    for value in [1.0_f32, -2.5, f32::MAX, f32::from_bits(0xFFFF_FFFE)] {
        body.extend_from_slice(&value.to_le_bytes());
    }
    (header.len(), body)
}

/// Checks that a server received `body` at [`INFER_PATH`] exactly as sent.
fn assert_unchanged(request: &RecordedRequest, body: &[u8], what: &str) {
    assert_eq!(request.path, INFER_PATH, "{what}: path changed");
    assert_eq!(request.query, None, "{what}: a query string was added");
    assert!(
        request.body.as_ref() == body,
        "{what}: body changed; sent {} bytes, received {} bytes",
        body.len(),
        request.body.len()
    );
}

/// Checks that the reply came from a KServe server.
pub(crate) fn assert_inference_reply(status: StatusCode, body: &str, what: &str) {
    assert_eq!(status, StatusCode::OK, "{what}; body: {body}");
    let reply: Value = serde_json::from_str(body).expect("reply is JSON");
    assert_eq!(
        reply["outputs"][0]["data"][0], OUTPUT_VALUE,
        "{what}; body: {body}"
    );
}

/// One inference request in a given format: its body and the headers that describe it.
struct InferenceRequest {
    what: &'static str,
    body: Vec<u8>,
    headers: Vec<(&'static str, String)>,
}

/// Sends `request` through a fresh gateway whose primary group fails, and checks that it failed
/// over within the same request and that every attempt, at the primary and at the fallback,
/// received the path, the body, and the describing headers byte for byte. Each format gets its
/// own gateway, so an earlier request cannot have marked the primary unhealthy and let this one
/// skip it.
///
/// The primary's answers after its first are held until the gateway has taken it out of rotation
/// (see `open_once_out_of_rotation`), so the request's last retry is always chosen after that.
async fn check_failover_keeps_the_request_unchanged(request: InferenceRequest) {
    let what = request.what;
    let primary = KServeServer::start().await.expect("start primary server");
    let fallback = KServeServer::start().await.expect("start fallback server");
    primary.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    let out_of_rotation = Gate::default();
    primary.hold_after_first(out_of_rotation.clone());
    let gateway = Gateway::start(config_with_routes_and_admin(json!([kserve_route(
        with_long_eviction(kserve_provider("primary", &primary, json!({}))),
        kserve_provider("fallback", &fallback, json!({})),
        retry_policy(),
    )])))
    .await
    .expect("start gateway");

    let mut call = gateway.client().post(gateway.url(INFER_PATH));
    for (name, value) in &request.headers {
        call = call.header(*name, value);
    }
    let ((status, body), ()) = tokio::join!(
        send(call.body(request.body.clone())),
        open_once_out_of_rotation(&gateway, "primary", &out_of_rotation),
    );
    assert_inference_reply(status, &body, what);

    // The first attempt goes to the primary. The first retry goes to it as well unless the
    // gateway has already taken it out of rotation; the next attempt goes to the fallback group.
    let primary_attempts = primary.requests();
    assert!(
        (1..=2).contains(&primary_attempts.len()),
        "{what}: the failing primary group should be tried once or twice before failover, \
         not {} times",
        primary_attempts.len()
    );
    let fallback_attempts = fallback.requests();
    assert_eq!(
        fallback_attempts.len(),
        1,
        "{what}: the fallback group should answer once"
    );
    let attempts = primary_attempts
        .iter()
        .map(|attempt| ("primary", attempt))
        .chain(
            fallback_attempts
                .iter()
                .map(|attempt| ("fallback", attempt)),
        );
    for (index, (group, attempt)) in attempts.enumerate() {
        let label = format!("{what}, attempt {index} at the {group}");
        assert_unchanged(attempt, &request.body, &label);
        for (name, value) in &request.headers {
            let received: Vec<_> = attempt.headers.get_all(*name).iter().collect();
            assert!(
                received.len() == 1 && received[0].as_bytes() == value.as_bytes(),
                "{label}: header {name} changed: {received:?}"
            );
        }
    }
}

/// With retries, an inference request to a failing group is passed to the next group in the
/// same request, and every attempt carries the caller's path and body byte for byte: a JSON body
/// and a binary tensor body alike.
#[tokio::test(flavor = "multi_thread")]
async fn kserve_groups_fail_over_and_pass_requests_through_unchanged() {
    let (header_length, binary) = binary_body();
    tokio::join!(
        check_failover_keeps_the_request_unchanged(InferenceRequest {
            what: "JSON body",
            body: JSON_BODY.to_vec(),
            headers: vec![("content-type", "application/json".to_owned())],
        }),
        check_failover_keeps_the_request_unchanged(InferenceRequest {
            what: "binary body",
            body: binary,
            headers: vec![
                ("content-type", "application/octet-stream".to_owned()),
                ("inference-header-content-length", header_length.to_string()),
            ],
        }),
    );
}

/// What happens to the first request sent to a failing group when the route has no retries.
///
/// agentgateway's documentation says the first request to a failing server returns its error
/// and failover applies from the next request. agentgateway 1.8.1 does that: the first request
/// is sent only to the failing primary group and the caller gets its 503, on every run, so the
/// test asserts it. The failure takes the primary out of rotation, and in 24 further runs, with
/// 24 gateways running at once, the very next request always went to the fallback group. The
/// gateway does that in background tasks, though, so a request sent straight after the failure
/// can still reach the primary (this happened once in a run of the whole suite), and the test
/// allows a few more requests before failover instead of asserting the very next one.
/// With retries configured, the first request also succeeds (see
/// `kserve_groups_fail_over_and_pass_requests_through_unchanged`), so the deployment configures
/// retries on KServe routes.
#[tokio::test(flavor = "multi_thread")]
async fn without_retries_the_first_request_to_a_failing_kserve_group_gets_its_error() {
    let primary = KServeServer::start().await.expect("start primary server");
    let fallback = KServeServer::start().await.expect("start fallback server");
    primary.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    let gateway = Gateway::start(config_with_routes(json!([kserve_route(
        kserve_provider("primary", &primary, json!({})),
        kserve_provider("fallback", &fallback, json!({})),
        json!({}),
    )])))
    .await
    .expect("start gateway");

    let infer = || {
        gateway
            .client()
            .post(gateway.url(INFER_PATH))
            .header("content-type", "application/json")
            .body(JSON_BODY)
    };

    let (status, body) = send(infer()).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "first request; body: {body}"
    );
    assert_eq!(primary.requests().len(), 1);
    assert!(
        fallback.requests().is_empty(),
        "the first request was passed on to the fallback group"
    );

    // Later requests fail over once the gateway has recorded the failure.
    let mut later_errors = Vec::new();
    loop {
        let (status, body) = send(infer()).await;
        if status == StatusCode::OK {
            assert_inference_reply(status, &body, "request after failover");
            break;
        }
        later_errors.push(format!("{status}: {body}"));
        assert!(
            later_errors.len() < LATER_REQUEST_LIMIT,
            "no request failed over to the fallback group: {later_errors:?}"
        );
    }
    assert_eq!(
        fallback.requests().len(),
        1,
        "only the successful request should reach the fallback group"
    );
}

/// Reads the caller's token for token exchange. `jwt.rawToken` is redacted unless unwrapped with
/// `unredacted()`.
const CALLER_TOKEN_EXPRESSION: &str = "jwt.rawToken.unredacted()";

/// A backend policy that exchanges the token read by `expression` at `issuer` for one with
/// `audience`.
fn token_exchange_policy(issuer: &TokenIssuer, expression: &str, audience: &str) -> Value {
    json!({"backendAuth": {"oauthTokenExchange": {
        "host": issuer.address_from_gateway(),
        "path": TOKEN_PATH,
        "subjectToken": {"source": {"expression": expression}},
        "audiences": [audience],
    }}})
}

/// A strict-mode `jwtAuth` policy that trusts `issuer`.
fn strict_jwt_auth(issuer: &TokenIssuer) -> Value {
    json!({
        "mode": "strict",
        "issuer": issuer.issuer(),
        "audiences": [DEFAULT_AUDIENCE],
        "jwks": {"url": issuer.jwks_url_from_gateway()},
    })
}

/// Each KServe group exchanges the caller's access token (read from `jwt.rawToken`) for a token
/// with that group's own audience, and the caller's token never reaches a KServe server.
#[tokio::test(flavor = "multi_thread")]
async fn kserve_groups_exchange_the_caller_token_for_their_own_audience() {
    const PRIMARY_AUDIENCE: &str = "kserve-primary";
    const FALLBACK_AUDIENCE: &str = "kserve-fallback";
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let primary = KServeServer::start().await.expect("start primary server");
    let fallback = KServeServer::start().await.expect("start fallback server");
    primary.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    // So the request fails over within itself however loaded the machine is; see
    // `open_once_out_of_rotation`.
    let out_of_rotation = Gate::default();
    primary.hold_after_first(out_of_rotation.clone());

    let token_exchange =
        |audience: &str| token_exchange_policy(&issuer, CALLER_TOKEN_EXPRESSION, audience);
    let mut policies = retry_policy();
    policies["jwtAuth"] = strict_jwt_auth(&issuer);
    let gateway = Gateway::start(config_with_routes_and_admin(json!([kserve_route(
        with_long_eviction(kserve_provider(
            "primary",
            &primary,
            token_exchange(PRIMARY_AUDIENCE),
        )),
        kserve_provider("fallback", &fallback, token_exchange(FALLBACK_AUDIENCE)),
        policies,
    )])))
    .await
    .expect("start gateway");

    let caller_token = issuer.access_token("alice").expect("mint token");
    let request = gateway
        .client()
        .post(gateway.url(INFER_PATH))
        .bearer_auth(&caller_token)
        .header("content-type", "application/json")
        .body(JSON_BODY);
    let ((status, body), ()) = tokio::join!(
        send(request),
        open_once_out_of_rotation(&gateway, "primary", &out_of_rotation),
    );
    assert_inference_reply(status, &body, "exchanged token");

    // Every exchange is a token exchange of the caller's own token for one audience.
    let exchanges = issuer.exchanges();
    for exchange in &exchanges {
        assert_eq!(exchange.grant_type.as_deref(), Some(TOKEN_EXCHANGE_GRANT));
        // Compared without `assert_eq!`, so a mismatch does not print tokens.
        assert!(
            exchange.subject_token.as_deref() == Some(caller_token.as_str()),
            "an exchange's subject token is not the caller's token"
        );
        assert_eq!(
            exchange.subject_token_type.as_deref(),
            Some(ACCESS_TOKEN_TYPE_URN)
        );
    }

    // Each server received only tokens the issuer minted for its own audience, and never the
    // caller's token, in any header.
    for (server, audience, name) in [
        (&primary, PRIMARY_AUDIENCE, "primary"),
        (&fallback, FALLBACK_AUDIENCE, "fallback"),
    ] {
        let requests = server.requests();
        assert!(!requests.is_empty(), "the {name} group was never tried");
        for request in &requests {
            for value in request.headers.values() {
                let value = String::from_utf8_lossy(value.as_bytes());
                assert!(
                    !value.contains(&caller_token),
                    "the caller's token reached the {name} server"
                );
            }
            let authorizations: Vec<_> = request.headers.get_all("authorization").iter().collect();
            assert_eq!(
                authorizations.len(),
                1,
                "the {name} server should receive exactly one authorization header"
            );
            let presented = authorizations[0]
                .to_str()
                .ok()
                .and_then(|value| value.strip_prefix("Bearer "))
                .unwrap_or_else(|| panic!("the {name} server received no bearer token"));
            let exchange = exchanges
                .iter()
                .find(|exchange| exchange.issued_token.as_deref() == Some(presented))
                .unwrap_or_else(|| {
                    panic!("the {name} server received a token the issuer did not mint")
                });
            assert_eq!(
                exchange.audiences,
                vec![audience.to_owned()],
                "the {name} server received a token for another audience"
            );
        }
    }
}

/// With the plain, redacted `jwt.rawToken` as the subject token, agentgateway does not call the
/// token endpoint and refuses the request with 400, so the configuration must use
/// `jwt.rawToken.unredacted()`. If an upgrade changes this, the configuration can be revisited.
#[tokio::test(flavor = "multi_thread")]
async fn token_exchange_from_the_redacted_raw_token_refuses_the_request() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let primary = KServeServer::start().await.expect("start primary server");
    let fallback = KServeServer::start().await.expect("start fallback server");
    let exchange = |audience: &str| token_exchange_policy(&issuer, "jwt.rawToken", audience);
    let gateway = Gateway::start(config_with_routes(json!([kserve_route(
        kserve_provider("primary", &primary, exchange("kserve-primary")),
        kserve_provider("fallback", &fallback, exchange("kserve-fallback")),
        json!({"jwtAuth": strict_jwt_auth(&issuer)}),
    )])))
    .await
    .expect("start gateway");

    let caller_token = issuer.access_token("alice").expect("mint token");
    let request = gateway
        .client()
        .post(gateway.url(INFER_PATH))
        .bearer_auth(&caller_token)
        .header("content-type", "application/json")
        .body(JSON_BODY);
    let (status, body) = send(request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
    assert!(
        issuer.exchanges().is_empty(),
        "the token endpoint was called: {:?}",
        issuer.exchanges()
    );
    assert!(
        primary.requests().is_empty() && fallback.requests().is_empty(),
        "a refused request reached a KServe server"
    );
}
