//! The backend-level authorization check that runs before every server attempt.
//!
//! The companion service decides, before each attempt, whether the caller may use that server
//! and whether every budget that applies has money left. So agentgateway must call it again on
//! every retry and when it fails over to another priority group, and each call must say which
//! server is about to be tried and which model was requested.
//!
//! agentgateway gives every provider in an `ai` backend the same backend name, so the check
//! request cannot tell the servers apart by itself. Each provider therefore carries its own
//! `extAuthz` policy whose gRPC `context` holds a fixed server label; agentgateway sends it as the
//! check request's `context_extensions`. The requested model comes from the CEL variable
//! `llm.requestModel`, sent through the policy's gRPC `metadata` as `metadata_context`.
//!
//! The route-level check hands out one request id per request in a header. Every backend-level
//! check of that request must carry the same id, so the companion service can link the audit
//! record of each attempt to the request's single charge.

use std::time::Duration;

use behaviour_tests::ext_authz::{Decision, ExtAuthzServer, checked_header};
use behaviour_tests::gateway::Gateway;
use behaviour_tests::model_server::ModelServer;
use behaviour_tests::wait::Gate;
use envoy_types::ext_authz::v3::pb::CheckRequest;
use envoy_types::pb::google::protobuf::value::Kind;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::{
    config_with_routes_and_admin, open_once_out_of_rotation, send, with_long_eviction,
};

/// The `context_extensions` key that carries the server label.
const SERVER_LABEL_KEY: &str = "server";

/// The `metadata_context` namespace that carries values computed from the request.
const METADATA_NAMESPACE: &str = "companion";

/// The header in which the route-level check hands out the request id.
const REQUEST_ID_HEADER: &str = "x-agw-plus-request-id";

/// The model the caller asks for.
const REQUESTED_MODEL: &str = "requested-model";

/// How many times the gateway retries a failed attempt.
const RETRIES: usize = 2;

/// An `ai` provider for the OpenAI-compatible server at `server`, whose backend-level check
/// calls `authz_address` with `label` as its server label.
fn labelled_provider(label: &str, server: &ModelServer, authz_address: &str) -> Value {
    json!({
        "name": label,
        "provider": {"custom": {"formats": [{"type": "completions"}]}},
        "hostOverride": server.address_from_gateway(),
        "policies": {
            "extAuthz": {
                "host": authz_address,
                "protocol": {"grpc": {
                    "context": {SERVER_LABEL_KEY: label},
                    "metadata": {METADATA_NAMESPACE: "{'model': llm.requestModel}"},
                }},
            },
        },
    })
}

/// A route at exact `path` whose route-level check calls `route_authz_address`, that retries 503
/// answers, and that sends requests to these priority groups.
fn retrying_route(path: &str, route_authz_address: &str, groups: Value) -> Value {
    json!({
        "name": path.trim_start_matches('/'),
        "matches": [{"path": {"exact": path}}],
        "policies": {
            "extAuthz": {"host": route_authz_address},
            "retry": {"attempts": RETRIES, "codes": [503]},
        },
        "backends": [{"ai": {"groups": groups}}],
    })
}

async fn send_chat(gateway: &Gateway, path: &str) -> (StatusCode, String) {
    let request = gateway.client().post(gateway.url(path)).json(&json!({
        "model": REQUESTED_MODEL,
        "messages": [{"role": "user", "content": "Hello"}],
    }));
    send(request).await
}

/// The server label a check request carries, if any.
fn server_label(check: &CheckRequest) -> Option<&str> {
    check
        .attributes
        .as_ref()?
        .context_extensions
        .get(SERVER_LABEL_KEY)
        .map(String::as_str)
}

/// The requested model a check request carries, if any.
fn checked_model(check: &CheckRequest) -> Option<&str> {
    let fields = &check
        .attributes
        .as_ref()?
        .metadata_context
        .as_ref()?
        .filter_metadata
        .get(METADATA_NAMESPACE)?
        .fields;
    match fields.get("model")?.kind.as_ref()? {
        Kind::StringValue(model) => Some(model),
        _ => None,
    }
}

/// Each check's server label, oldest first, failing the test if a check has none or does not
/// carry the requested model.
fn labels_of(checks: &[CheckRequest]) -> Vec<String> {
    checks
        .iter()
        .map(|check| {
            assert_eq!(
                checked_model(check),
                Some(REQUESTED_MODEL),
                "a check did not carry the requested model: {check:?}"
            );
            server_label(check)
                .unwrap_or_else(|| panic!("a check carried no server label: {check:?}"))
                .to_owned()
        })
        .collect()
}

/// Checks that every check carries exactly the request id `id`.
fn assert_all_carry_id(checks: &[CheckRequest], id: &str, what: &str) {
    for (index, check) in checks.iter().enumerate() {
        assert_eq!(
            checked_header(check, REQUEST_ID_HEADER),
            Some(id),
            "{what}: backend check {index} does not carry the request's id"
        );
    }
}

/// `count` copies of `label`.
fn repeated(label: &str, count: usize) -> Vec<String> {
    vec![label.to_owned(); count]
}

#[tokio::test(flavor = "multi_thread")]
async fn backend_ext_authz_runs_on_every_retry_and_failover_with_the_server_label_and_model() {
    // Two routes, each with its own check service so their checks are counted apart.
    // `/retry`: one group holding one failing server, so every retry goes back to that server.
    // `/failover`: a failing first group and a healthy second group.
    let lone = ModelServer::start().await.expect("start lone server");
    let primary = ModelServer::start().await.expect("start primary server");
    let fallback = ModelServer::start().await.expect("start fallback server");
    lone.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    primary.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    // So the failover request reaches the fallback however loaded the machine is; see
    // `open_once_out_of_rotation`.
    let out_of_rotation = Gate::default();
    primary.hold_after_first(out_of_rotation.clone());
    let route_checks = ExtAuthzServer::start_with(
        Decision::AllowWithNewId {
            header: REQUEST_ID_HEADER.to_owned(),
        },
        Duration::ZERO,
    )
    .await
    .expect("start route-level check service");
    let route_authz = route_checks.address_from_gateway();
    let retry_checks = ExtAuthzServer::start().await.expect("start check service");
    let failover_checks = ExtAuthzServer::start().await.expect("start check service");
    let retry_authz = retry_checks.address_from_gateway();
    let failover_authz = failover_checks.address_from_gateway();
    let gateway = Gateway::start(config_with_routes_and_admin(json!([
        retrying_route(
            "/retry",
            &route_authz,
            json!([{"providers": [labelled_provider("lone", &lone, &retry_authz)]}]),
        ),
        retrying_route(
            "/failover",
            &route_authz,
            json!([
                {"providers": [with_long_eviction(labelled_provider(
                    "primary",
                    &primary,
                    &failover_authz,
                ))]},
                {"providers": [labelled_provider("fallback", &fallback, &failover_authz)]},
            ]),
        ),
    ])))
    .await
    .expect("start gateway");

    // Retries on the same server: the first attempt and each retry are checked.
    let (status, body) = send_chat(&gateway, "/retry").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert_eq!(
        lone.request_count(),
        1 + RETRIES,
        "the gateway did not retry as configured"
    );
    assert_eq!(
        labels_of(&retry_checks.checks()),
        repeated("lone", 1 + RETRIES),
        "each attempt should be checked once, with the lone server's label"
    );
    let ids = route_checks.issued_ids();
    assert_eq!(ids.len(), 1, "the route check should run once per request");
    assert_all_carry_id(&retry_checks.checks(), &ids[0], "retries");

    // Failover: the failing primary is tried (and possibly retried), then the fallback group
    // answers. Every attempt is checked just before it is made, so the checks name the primary
    // once per attempt on it and then the fallback once.
    let ((status, body), ()) = tokio::join!(
        send_chat(&gateway, "/failover"),
        open_once_out_of_rotation(&gateway, "primary", &out_of_rotation),
    );
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let primary_attempts = primary.request_count();
    assert!(primary_attempts >= 1, "the primary group was never tried");
    assert_eq!(
        fallback.request_count(),
        1,
        "the fallback should answer once"
    );
    let mut expected = repeated("primary", primary_attempts);
    expected.extend(repeated("fallback", 1));
    assert_eq!(
        labels_of(&failover_checks.checks()),
        expected,
        "each attempt should be checked once, with the label of the server tried"
    );
    let ids = route_checks.issued_ids();
    assert_eq!(ids.len(), 2, "the route check should run once per request");
    assert_ne!(ids[0], ids[1], "two requests were given the same id");
    assert_all_carry_id(&failover_checks.checks(), &ids[1], "failover");
}

/// The answer a refusing backend check gives.
fn refusal(body: &str) -> Decision {
    Decision::Deny {
        status: 403,
        body: body.to_owned(),
    }
}

/// A backend check that refuses an attempt stops that attempt before it reaches the server, on a
/// retry and on failover alike. This is what keeps a model the caller may not use out of reach
/// through a fallback group: the check before the fallback attempt refuses, and the fallback
/// server never sees the request.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_backend_check_stops_a_retry_or_failover_before_it_reaches_the_server() {
    // `/retry`: one failing server whose check allows the first attempt and refuses the retry.
    // `/failover`: a failing primary whose check allows, and a fallback whose check refuses.
    let lone = ModelServer::start().await.expect("start lone server");
    let primary = ModelServer::start().await.expect("start primary server");
    let fallback = ModelServer::start().await.expect("start fallback server");
    lone.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    primary.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    // So the failover request reaches the fallback's check however loaded the machine is; see
    // `open_once_out_of_rotation`.
    let out_of_rotation = Gate::default();
    primary.hold_after_first(out_of_rotation.clone());
    let route_checks = ExtAuthzServer::start().await.expect("start route check");
    let lone_checks = ExtAuthzServer::start().await.expect("start lone check");
    lone_checks.queue_decisions([Decision::Allow, refusal("retry refused")]);
    let primary_checks = ExtAuthzServer::start().await.expect("start primary check");
    let fallback_checks = ExtAuthzServer::start_with(refusal("fallback refused"), Duration::ZERO)
        .await
        .expect("start fallback check");
    let route_authz = route_checks.address_from_gateway();
    let gateway = Gateway::start(config_with_routes_and_admin(json!([
        retrying_route(
            "/retry",
            &route_authz,
            json!([{"providers": [
                labelled_provider("lone", &lone, &lone_checks.address_from_gateway()),
            ]}]),
        ),
        retrying_route(
            "/failover",
            &route_authz,
            json!([
                {"providers": [
                    with_long_eviction(labelled_provider(
                        "primary",
                        &primary,
                        &primary_checks.address_from_gateway(),
                    )),
                ]},
                {"providers": [
                    labelled_provider("fallback", &fallback, &fallback_checks.address_from_gateway()),
                ]},
            ]),
        ),
    ])))
    .await
    .expect("start gateway");

    let (status, body) = send_chat(&gateway, "/retry").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "retry; body: {body}");
    assert_eq!(body, "retry refused");
    assert_eq!(
        lone_checks.check_count(),
        2,
        "the first attempt and the retry should each be checked"
    );
    assert_eq!(
        lone.request_count(),
        1,
        "the refused retry reached the server"
    );

    let ((status, body), ()) = tokio::join!(
        send_chat(&gateway, "/failover"),
        open_once_out_of_rotation(&gateway, "primary", &out_of_rotation),
    );
    assert_eq!(status, StatusCode::FORBIDDEN, "failover; body: {body}");
    assert_eq!(body, "fallback refused");
    assert!(primary.request_count() >= 1, "the primary was never tried");
    assert_eq!(
        primary_checks.check_count(),
        primary.request_count(),
        "each primary attempt should be checked once"
    );
    assert_eq!(
        fallback_checks.check_count(),
        1,
        "the fallback check did not run"
    );
    assert_eq!(
        fallback.request_count(),
        0,
        "the refused failover attempt reached the fallback server"
    );
}
