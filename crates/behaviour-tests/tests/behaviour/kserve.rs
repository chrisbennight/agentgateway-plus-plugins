//! KServe v2 inference through agentgateway.
//!
//! A plain route does not fail over between backends (see `routing`), so each KServe server group
//! is configured as a priority group of an `ai` backend. Each provider passes every request
//! through unchanged (`routes: {"*": "passthrough"}`), so agentgateway does not try to read
//! inference requests as chat requests, and failover between the groups still works. Servers
//! that need the caller's identity get a token exchanged for their own audience.

use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE_URN, TOKEN_EXCHANGE_GRANT, TokenIssuer};
use behaviour_tests::kserve::{KServeServer, OUTPUT_VALUE};
use behaviour_tests::otlp::{OtlpLogsReceiver, attribute, int_attribute, string_attribute};
use behaviour_tests::recording::RecordedRequest;
use behaviour_tests::wait::Gate;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::report_support::{COST_FIELD, wait_for_otlp_records};
use crate::support::{
    config_with_routes, config_with_routes_and_admin, open_once_out_of_rotation, send,
    with_long_eviction,
};
use crate::token_exchange::{
    CALLER_TOKEN_EXPRESSION, assert_only_exchanged_tokens, strict_jwt_auth, token_exchange_policy,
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
        assert_only_exchanged_tokens(
            &server.requests(),
            &exchanges,
            &caller_token,
            audience,
            name,
        );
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

/// Headers describing a request body.
type Headers = Vec<(&'static str, String)>;

/// What the companion service charges KServe inference calls by. agentgateway passes the calls
/// through unchanged and reads no token counts, so the access log record it exports for each
/// request carries no cost and no token counts; it does carry the request id the access log
/// copies from the header, the path without its query (`url.path`), and the status answered to
/// the caller (`http.response.status_code`), for inference, metadata, and failed calls alike. The
/// companion service charges a price per request on a record for an inference path with a 2xx
/// status. The answers, JSON and binary alike, reach the caller byte for byte as the server sent
/// them.
#[tokio::test(flavor = "multi_thread")]
async fn kserve_access_log_records_carry_the_path_and_status_and_no_cost() {
    const REQUEST_ID_HEADER: &str = "x-agw-plus-request-id";
    let server = KServeServer::start().await.expect("start KServe server");
    let otlp = OtlpLogsReceiver::start().await.expect("start receiver");
    let provider = |name: &str| kserve_provider(name, &server, json!({}));
    let mut config = config_with_routes(json!([kserve_route(
        provider("primary"),
        provider("fallback"),
        json!({}),
    )]));
    config["frontendPolicies"] = json!({"accessLog": {
        "add": {"agw_plus.request_id": format!("request.headers[\"{REQUEST_ID_HEADER}\"]")},
        "otlp": {"host": address_from_gateway(otlp.port())},
    }});
    let gateway = Gateway::start(config).await.expect("start gateway");

    // The answer the server gives each request directly, and through the gateway.
    let (header_length, binary) = binary_body();
    let direct = reqwest::Client::new();
    let calls: [(&str, Vec<u8>, Headers); 2] = [
        (
            "a",
            JSON_BODY.to_vec(),
            vec![("content-type", "application/json".to_owned())],
        ),
        (
            "b",
            binary,
            vec![
                ("content-type", "application/octet-stream".to_owned()),
                ("inference-header-content-length", header_length.to_string()),
            ],
        ),
    ];
    for (id, body, headers) in &calls {
        let mut through = gateway
            .client()
            .post(gateway.url(&format!("{INFER_PATH}?trace=1")))
            .header(REQUEST_ID_HEADER, id.repeat(32));
        let mut straight = direct.post(format!("http://127.0.0.1:{}{INFER_PATH}", server.port()));
        for (name, value) in headers {
            through = through.header(*name, value);
            straight = straight.header(*name, value);
        }
        let through = through.body(body.clone()).send().await.expect("gateway");
        let straight = straight.body(body.clone()).send().await.expect("server");
        assert_eq!(through.status(), StatusCode::OK);
        assert_eq!(
            through.headers().get("content-type"),
            straight.headers().get("content-type")
        );
        let (through, straight) = (
            through.bytes().await.expect("body"),
            straight.bytes().await.expect("body"),
        );
        assert_eq!(through, straight, "the answer to request {id} changed");
    }
    let (status, _) = send(
        gateway
            .client()
            .get(gateway.url("/v2/models/fraud-detector"))
            .header(REQUEST_ID_HEADER, "c".repeat(32)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    server.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    let (status, _) = send(
        gateway
            .client()
            .post(gateway.url(INFER_PATH))
            .header(REQUEST_ID_HEADER, "d".repeat(32))
            .header("content-type", "application/json")
            .body(JSON_BODY),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let records = wait_for_otlp_records(&otlp, 4).await;
    let mut seen: Vec<(String, String, i64)> = records
        .iter()
        .map(|record| {
            for absent in [
                COST_FIELD,
                "gen_ai.usage.input_tokens",
                "gen_ai.usage.output_tokens",
            ] {
                assert!(
                    attribute(record, absent).is_none(),
                    "a KServe record carries {absent}: {record:?}"
                );
            }
            (
                string_attribute(record, "agw_plus.request_id")
                    .expect("the request id")
                    .chars()
                    .take(1)
                    .collect(),
                string_attribute(record, "url.path")
                    .expect("the path")
                    .to_owned(),
                int_attribute(record, "http.response.status_code").expect("the status"),
            )
        })
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        [
            ("a".to_owned(), INFER_PATH.to_owned(), 200),
            ("b".to_owned(), INFER_PATH.to_owned(), 200),
            ("c".to_owned(), "/v2/models/fraud-detector".to_owned(), 200),
            ("d".to_owned(), INFER_PATH.to_owned(), 503),
        ]
    );
}
