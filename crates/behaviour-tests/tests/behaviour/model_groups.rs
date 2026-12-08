//! Sending each model to its own server group through one entry point, with a check before every
//! server attempt.
//!
//! agentgateway's `llm` section chooses a server by the model named in the request body, but its
//! models accept no backend-level `extAuthz`, so nothing could check each server attempt. The
//! general `routes` form accepts backend-level `extAuthz` on every provider of an `ai` backend,
//! but routes match only on the path, headers, query and method.
//!
//! The two are joined by a gateway-level `extAuthz` check. Gateway-level policies run before a
//! route is chosen, and headers set by an allowing answer are visible to route matching. The check
//! receives the requested model (computed from the body by a CEL expression), answers with a
//! header naming the model's server group, and refuses models that belong to no group. Each group
//! is a route matching that header, whose `ai` backend lists the group's servers with a
//! backend-level check carrying the server's label.

use behaviour_tests::ext_authz::{
    Decision, ExtAuthzServer, checked_header, checked_metadata, checked_path, context_value,
};
use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::model_server::{INPUT_TOKENS, ModelServer, REPLY_TEXT};
use behaviour_tests::otlp::{OtlpLogsReceiver, int_attribute, string_attribute};
use envoy_types::ext_authz::v3::pb::CheckRequest;
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::report_support::{COST_FIELD, assert_cost, parse_cost, wait_for_otlp_records};
use crate::support::send;

/// The header the gateway check sets to name the requested model's server group.
const GROUP_HEADER: &str = "x-agw-plus-model-group";

/// The metadata entry both checks put the requested model in.
const METADATA_ENTRY: &str = "agw-plus";

/// The check timeout this deployment uses.
const CHECK_TIMEOUT: &str = "300ms";

const MODEL_A: &str = "model-a";
const MODEL_B: &str = "model-b";
/// An embedding model, priced so its cost appears in the request's log record.
const MODEL_E: &str = "model-e";
const GROUP_A: &str = "group-a";
const GROUP_B: &str = "group-b";
const GROUP_E: &str = "group-e";

/// The price of `MODEL_E` in dollars per million input tokens.
const MODEL_E_DOLLARS_PER_MILLION_INPUT_TOKENS: u64 = 2;

/// The header the gateway check sets to a new id for each request, which links the request's
/// cost report to the audit records of all its checks.
const REQUEST_ID_HEADER: &str = "x-agw-plus-request-id";

/// The access log field that carries the request id.
const REQUEST_ID_FIELD: &str = "agw_plus.request_id";

/// Labels of the servers, sent with each server check.
const A_PRIMARY: &str = "a-primary";
const A_FALLBACK: &str = "a-fallback";
const B_ONLY: &str = "b-only";
const E_ONLY: &str = "e-only";

/// The body the gateway check refuses an unknown model with.
const UNKNOWN_MODEL_BODY: &str = "no server group serves this model";

/// The body the gateway check refuses a request that names no model with, unless its path is one
/// of `PATHS_WITHOUT_A_MODEL`.
const NO_MODEL_BODY: &str = "this request names no model";

/// The exact paths a request may use without naming a model. Each has an exact-path route to the
/// companion service, which serves the policy-filtered model list.
const PATHS_WITHOUT_A_MODEL: [&str; 2] = ["/v1/models", "/models"];

/// What the gateway check does: map the requested model to its server group and name the group
/// in a header, replacing any value the caller sent, and give the request a new id; or refuse a
/// model that has no group.
///
/// A request that names no model is allowed only on the exact paths in `PATHS_WITHOUT_A_MODEL`,
/// and then with the group and request id headers removed, so a group header the caller forged
/// can never choose a group route.
fn route_by_model(check: &CheckRequest) -> Decision {
    let group = match checked_model(check).as_deref() {
        Some(MODEL_A) => GROUP_A,
        Some(MODEL_B) => GROUP_B,
        Some(MODEL_E) => GROUP_E,
        Some(_) => {
            return Decision::Deny {
                status: 404,
                body: UNKNOWN_MODEL_BODY.to_owned(),
            };
        }
        None if checked_path(check).is_some_and(|path| PATHS_WITHOUT_A_MODEL.contains(&path)) => {
            return Decision::AllowRemovingHeaders(vec![
                GROUP_HEADER.to_owned(),
                REQUEST_ID_HEADER.to_owned(),
            ]);
        }
        None => {
            return Decision::Deny {
                status: 400,
                body: NO_MODEL_BODY.to_owned(),
            };
        }
    };
    Decision::AllowWithHeadersAndNewId {
        headers: vec![(GROUP_HEADER.to_owned(), group.to_owned())],
        id_header: REQUEST_ID_HEADER.to_owned(),
    }
}

/// The requested model a check received in its metadata, if any.
fn checked_model(check: &CheckRequest) -> Option<String> {
    let metadata = checked_metadata(check, METADATA_ENTRY)?;
    metadata["model"].as_str().map(str::to_owned)
}

/// An `extAuthz` policy calling `authz` with the deployment's timeout, the static `context`, and
/// the requested model computed by the CEL expression `model`.
fn check_policy(authz: &ExtAuthzServer, context: Value, model: &str) -> Value {
    json!({
        "host": authz.address_from_gateway(),
        "protocol": {"grpc": {
            "context": context,
            "metadata": {METADATA_ENTRY: format!("{{'model': {model}}}")},
        }},
        "policies": {"http": {"requestTimeout": CHECK_TIMEOUT}},
    })
}

/// One OpenAI-compatible server in a group that serves chat completions, with the server check
/// carrying its label.
fn provider(label: &str, server: &ModelServer, server_checks: &ExtAuthzServer) -> Value {
    provider_with_formats(label, server, server_checks, &["completions"])
}

/// Like [`provider`], for a server that accepts the API `formats` listed.
fn provider_with_formats(
    label: &str,
    server: &ModelServer,
    server_checks: &ExtAuthzServer,
    formats: &[&str],
) -> Value {
    let formats: Vec<Value> = formats
        .iter()
        .map(|format| json!({"type": format}))
        .collect();
    json!({
        "name": label,
        "provider": {"custom": {"formats": formats}},
        "hostOverride": server.address_from_gateway(),
        "policies": {"extAuthz": check_policy(
            server_checks,
            json!({"server": label}),
            // After a route is chosen, the gateway has parsed the body as an LLM request.
            "llm.requestModel",
        )},
    })
}

/// A route for one server group: it matches the group header, retries a failed attempt up to
/// twice, and sends requests to the group's servers. `priorities` lists the servers in order of preference;
/// a later entry is used only when the earlier ones fail.
fn group_route(group: &str, priorities: Vec<Vec<Value>>) -> Value {
    let groups: Vec<Value> = priorities
        .into_iter()
        .map(|providers| json!({"providers": providers}))
        .collect();
    json!({
        "name": group,
        "matches": [{
            "path": {"pathPrefix": "/v1/"},
            "headers": [{"name": GROUP_HEADER, "value": {"exact": group}}],
        }],
        // Two retries, because a failed server is still chosen for the first retry; see
        // `server_check_runs_before_every_attempt_including_retries_and_failover`.
        "policies": {
            "retry": {"attempts": 2, "codes": [500, 502, 503, 504]},
            // Without these, an `ai` backend on a route parses every request as a chat
            // completion. Keys are path suffixes.
            "ai": {"routes": {
                "/v1/chat/completions": "completions",
                "/v1/embeddings": "embeddings",
            }},
        },
        "backends": [{"ai": {"groups": groups}}],
    })
}

/// A gateway with three server groups behind one listener, and the fakes it calls.
struct Setup {
    gateway: Gateway,
    gateway_checks: ExtAuthzServer,
    server_checks: ExtAuthzServer,
    logs: OtlpLogsReceiver,
    a_primary: ModelServer,
    a_fallback: ModelServer,
    b_only: ModelServer,
    e_only: ModelServer,
    /// Stands in for the companion service's model list, behind exact-path routes.
    model_list: ModelServer,
}

impl Setup {
    async fn start() -> Self {
        Self::start_with(json!({})).await
    }

    /// Starts the gateway with `frontend_policies` added to its `frontendPolicies` section.
    async fn start_with(mut frontend_policies: Value) -> Self {
        let gateway_checks = ExtAuthzServer::start_answering(route_by_model)
            .await
            .expect("start gateway check service");
        let server_checks = ExtAuthzServer::start()
            .await
            .expect("start server check service");
        let a_primary = ModelServer::start().await.expect("start a-primary");
        let a_fallback = ModelServer::start().await.expect("start a-fallback");
        let b_only = ModelServer::start().await.expect("start b-only");
        let e_only = ModelServer::start().await.expect("start e-only");
        let model_list = ModelServer::start().await.expect("start model list server");
        let logs = OtlpLogsReceiver::start().await.expect("start log receiver");
        // Every request's log record carries the id the gateway check gave it.
        frontend_policies["accessLog"] = json!({
            "add": {REQUEST_ID_FIELD: format!("request.headers[\"{REQUEST_ID_HEADER}\"]")},
            "otlp": {"host": logs.url_from_gateway().trim_start_matches("http://"), "protocol": "grpc"},
        });
        let gateway = Gateway::start(json!({
            "config": {
                // Prices are per million tokens, as decimal text, under `custom`, the provider
                // name agentgateway reports for `custom` providers.
                "modelCatalog": [{"inline": {"providers": {"custom": {"models": {
                    MODEL_E: {
                        "endpoints": ["embeddings"],
                        "rates": {"input": MODEL_E_DOLLARS_PER_MILLION_INPUT_TOKENS.to_string()},
                    },
                }}}}}],
            },
            "frontendPolicies": frontend_policies,
            "gateways": {"default": {
                "port": LISTENER_PORT,
                // Runs before a route is chosen, so the header it sets can choose the route.
                "extAuthz": check_policy(
                    &gateway_checks,
                    json!({"check": "gateway"}),
                    "json(request.body).model",
                ),
            }},
            "routes": [
                {
                    "name": "model-list",
                    "matches": PATHS_WITHOUT_A_MODEL
                        .map(|path| json!({"path": {"exact": path}})),
                    "backends": [{"host": model_list.address_from_gateway()}],
                },
                group_route(GROUP_A, vec![
                    vec![provider(A_PRIMARY, &a_primary, &server_checks)],
                    vec![provider(A_FALLBACK, &a_fallback, &server_checks)],
                ]),
                group_route(GROUP_B, vec![
                    vec![provider(B_ONLY, &b_only, &server_checks)],
                ]),
                group_route(GROUP_E, vec![
                    vec![provider_with_formats(
                        E_ONLY,
                        &e_only,
                        &server_checks,
                        &["completions", "embeddings"],
                    )],
                ]),
            ],
        }))
        .await
        .expect("start gateway");
        Self {
            gateway,
            gateway_checks,
            server_checks,
            logs,
            a_primary,
            a_fallback,
            b_only,
            e_only,
            model_list,
        }
    }

    /// Sends a chat completion request for `model`, optionally with a group header of the
    /// caller's own.
    async fn chat(&self, model: &str, group_header: Option<&str>) -> (StatusCode, String) {
        self.chat_with_message(model, "Hello", group_header).await
    }

    /// Sends a chat completion request for `model` with `message` as the user's message.
    async fn chat_with_message(
        &self,
        model: &str,
        message: &str,
        group_header: Option<&str>,
    ) -> (StatusCode, String) {
        let mut request = self
            .gateway
            .client()
            .post(self.gateway.url("/v1/chat/completions"))
            .json(&json!({
                "model": model,
                "messages": [{"role": "user", "content": message}],
            }));
        if let Some(group) = group_header {
            request = request.header(GROUP_HEADER, group);
        }
        send(request).await
    }

    /// The `(server label, model)` pairs of the server checks so far, oldest first.
    fn server_checks(&self) -> Vec<(String, String)> {
        self.server_checks
            .checks()
            .iter()
            .map(|check| {
                (
                    context_value(check, "server")
                        .unwrap_or("(none)")
                        .to_owned(),
                    checked_model(check).unwrap_or_else(|| "(none)".to_owned()),
                )
            })
            .collect()
    }

    /// The number of requests each server has received: a-primary, a-fallback, b-only, e-only.
    fn server_requests(&self) -> [usize; 4] {
        [
            self.a_primary.request_count(),
            self.a_fallback.request_count(),
            self.b_only.request_count(),
            self.e_only.request_count(),
        ]
    }

    /// The request id each server check saw, oldest first.
    fn server_check_ids(&self) -> Vec<String> {
        self.server_checks
            .checks()
            .iter()
            .map(|check| {
                checked_header(check, REQUEST_ID_HEADER)
                    .unwrap_or("(none)")
                    .to_owned()
            })
            .collect()
    }
}

fn pair(label: &str, model: &str) -> (String, String) {
    (label.to_owned(), model.to_owned())
}

fn assert_reply(status: StatusCode, body: &str, what: &str) {
    assert_eq!(status, StatusCode::OK, "{what}; body: {body}");
    let reply: Value = serde_json::from_str(body).expect("reply is JSON");
    assert_eq!(
        reply["choices"][0]["message"]["content"], REPLY_TEXT,
        "{what}; body: {body}"
    );
}

/// Two models sent to the same address reach two different server groups, each server attempt
/// is checked once with the server's label and the model, and a model that belongs to no group
/// is refused before any server is called, even with a valid group header forged by the caller.
/// A group header sent by the caller is replaced, so a caller cannot pick another model's
/// servers.
#[tokio::test(flavor = "multi_thread")]
async fn each_model_reaches_its_own_server_group_through_one_entry_point() {
    let setup = Setup::start().await;

    let (status, body) = setup.chat(MODEL_A, None).await;
    assert_reply(status, &body, MODEL_A);
    assert_eq!(
        setup.server_requests(),
        [1, 0, 0, 0],
        "{MODEL_A} went elsewhere"
    );

    let (status, body) = setup.chat(MODEL_B, None).await;
    assert_reply(status, &body, MODEL_B);
    assert_eq!(
        setup.server_requests(),
        [1, 0, 1, 0],
        "{MODEL_B} went elsewhere"
    );

    // The caller names group A, but the gateway check replaces the header with model B's group.
    let (status, body) = setup.chat(MODEL_B, Some(GROUP_A)).await;
    assert_reply(status, &body, "model B with a forged group header");
    assert_eq!(
        setup.server_requests(),
        [1, 0, 2, 0],
        "the caller's own group header chose the servers"
    );
    let forwarded = setup.b_only.requests();
    let forwarded_groups: Vec<_> = forwarded[1].headers.get_all(GROUP_HEADER).iter().collect();
    assert_eq!(
        forwarded_groups,
        vec![GROUP_B],
        "the caller's group header was kept alongside the check's"
    );

    let (status, body) = setup.chat("model-without-a-group", Some(GROUP_A)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown model; body: {body}");
    assert_eq!(body, UNKNOWN_MODEL_BODY);
    assert_eq!(
        setup.server_requests(),
        [1, 0, 2, 0],
        "a model without a group reached a server through a forged group header"
    );

    // One gateway check per request, each seeing the model the caller asked for.
    let gateway_checks = setup.gateway_checks.checks();
    let checked_models: Vec<_> = gateway_checks.iter().map(checked_model).collect();
    assert_eq!(
        checked_models,
        [MODEL_A, MODEL_B, MODEL_B, "model-without-a-group"]
            .map(|model| Some(model.to_owned()))
            .to_vec()
    );
    assert!(
        gateway_checks
            .iter()
            .all(|check| context_value(check, "check") == Some("gateway"))
    );

    // One server check per attempt, after the group header was set.
    assert_eq!(
        setup.server_checks(),
        vec![
            pair(A_PRIMARY, MODEL_A),
            pair(B_ONLY, MODEL_B),
            pair(B_ONLY, MODEL_B),
        ]
    );
    let server_checks = setup.server_checks.checks();
    let checked_groups: Vec<_> = server_checks
        .iter()
        .map(|check| checked_header(check, GROUP_HEADER))
        .collect();
    assert_eq!(
        checked_groups,
        vec![Some(GROUP_A), Some(GROUP_B), Some(GROUP_B)]
    );
}

/// A request that names no model cannot reach a server group, even with a valid group header
/// forged by the caller: the gateway check refuses it unless its exact path is one of the model
/// list paths, and for those it removes the caller's group header, so only the exact-path model
/// list route matches.
#[tokio::test(flavor = "multi_thread")]
async fn requests_without_a_model_cannot_reach_a_server_group() {
    let setup = Setup::start().await;

    // Paths under the group routes' prefix, with no body and with a body that names no model.
    let forged = [
        setup.gateway.client().get(setup.gateway.url("/v1/foo")),
        setup
            .gateway
            .client()
            .post(setup.gateway.url("/v1/chat/completions"))
            .json(&json!({"messages": [{"role": "user", "content": "Hello"}]})),
    ];
    for request in forged {
        let (status, body) = send(request.header(GROUP_HEADER, GROUP_A)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(body, NO_MODEL_BODY);
    }
    assert_eq!(
        setup.server_requests(),
        [0, 0, 0, 0],
        "a request without a model reached a server group"
    );
    assert_eq!(setup.server_checks.check_count(), 0);
    assert_eq!(setup.model_list.request_count(), 0);

    // The model list is allowed without a model, and the forged header is removed on the way.
    for path in PATHS_WITHOUT_A_MODEL {
        let request = setup.gateway.client().get(setup.gateway.url(path));
        let (status, body) = send(request.header(GROUP_HEADER, GROUP_A)).await;
        assert_eq!(status, StatusCode::OK, "{path}; body: {body}");
    }
    let listed = setup.model_list.requests();
    let paths: Vec<&str> = listed.iter().map(|request| request.path.as_str()).collect();
    assert_eq!(paths, PATHS_WITHOUT_A_MODEL.to_vec());
    assert!(
        listed
            .iter()
            .all(|request| request.header(GROUP_HEADER).is_none()),
        "the caller's group header reached the model list"
    );
    assert_eq!(setup.server_requests(), [0, 0, 0, 0]);
    assert_eq!(setup.server_checks.check_count(), 0);
    assert_eq!(setup.gateway_checks.check_count(), 4);
}

/// The server check runs before every attempt, not once per request: a retry to the same server
/// is checked again, and so is a failover to the group's fallback server, each time with that
/// server's label and the model. The gateway check still runs once per request, and the id it
/// gives the request reaches every attempt's check and the request's log record, so the cost
/// charged after a failover links to the audit records of all its attempts.
///
/// After an attempt fails, the server is out of rotation for the second and later retries and
/// for later requests, but the first retry of the same request still goes to it. This held in
/// every run, with or without a retry backoff, which is why the group routes allow two retries.
#[tokio::test(flavor = "multi_thread")]
async fn server_check_runs_before_every_attempt_including_retries_and_failover() {
    let setup = Setup::start().await;

    // A retry: b-only fails once, and the retry goes to b-only again.
    setup.b_only.fail_next(1, StatusCode::SERVICE_UNAVAILABLE);
    let (status, body) = setup.chat(MODEL_B, None).await;
    assert_reply(status, &body, "model B after a retry");
    assert_eq!(setup.server_requests(), [0, 0, 2, 0]);
    assert_eq!(
        setup.server_checks(),
        vec![pair(B_ONLY, MODEL_B), pair(B_ONLY, MODEL_B)],
        "the retry was not checked"
    );

    // A failover within one request: a-primary fails twice, then the second retry goes to
    // a-fallback in the next priority group.
    setup.a_primary.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    let (status, body) = setup.chat(MODEL_A, None).await;
    assert_reply(status, &body, "model A after failover");
    assert_eq!(setup.server_requests(), [2, 1, 2, 0]);
    assert_eq!(
        setup.server_checks()[2..],
        [
            pair(A_PRIMARY, MODEL_A),
            pair(A_PRIMARY, MODEL_A),
            pair(A_FALLBACK, MODEL_A)
        ],
        "an attempt was not checked with its server's label"
    );

    // a-primary is now out of rotation, so the next request goes straight to a-fallback.
    let (status, body) = setup.chat(MODEL_A, None).await;
    assert_reply(status, &body, "model A while a-primary is out of rotation");
    assert_eq!(setup.server_requests(), [2, 2, 2, 0]);
    assert_eq!(setup.server_checks()[5..], [pair(A_FALLBACK, MODEL_A)]);

    assert_eq!(
        setup.gateway_checks.check_count(),
        3,
        "the gateway check should run once per request, not per attempt"
    );

    // Each request's id, from the gateway check, reached every check of its attempts and the
    // request's one log record.
    let ids = setup.gateway_checks.issued_ids();
    assert_eq!(ids.len(), 3, "one id per request: {ids:?}");
    let attempts_per_request = [2, 3, 1];
    let expected_check_ids: Vec<String> = ids
        .iter()
        .zip(attempts_per_request)
        .flat_map(|(id, attempts)| std::iter::repeat_n(id.clone(), attempts))
        .collect();
    assert_eq!(setup.server_check_ids(), expected_check_ids);
    let records = wait_for_otlp_records(&setup.logs, ids.len()).await;
    for id in &ids {
        let matching: Vec<&LogRecord> = records
            .iter()
            .filter(|record| string_attribute(record, REQUEST_ID_FIELD) == Some(id.as_str()))
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "request {id} should have one log record: {records:?}"
        );
    }
    let failover = records
        .iter()
        .find(|record| string_attribute(record, REQUEST_ID_FIELD) == Some(ids[1].as_str()))
        .expect("the failover request has a log record");
    assert_eq!(
        int_attribute(failover, "http.response.status_code"),
        Some(200),
        "the failover request's record should show its final answer: {failover:?}"
    );
    assert_eq!(
        int_attribute(failover, "retry.attempt"),
        Some(2),
        "the failover request's record should show its last attempt: {failover:?}"
    );
}

/// Embedding requests take the same path: the gateway check sends `/v1/embeddings` to the
/// model's group, the server check runs with the server's label and the model, and the request's
/// log record carries the cost of the priced model and the request's id.
#[tokio::test(flavor = "multi_thread")]
async fn embedding_requests_reach_their_group_with_a_server_check_and_a_cost() {
    let setup = Setup::start().await;

    let request = setup
        .gateway
        .client()
        .post(setup.gateway.url("/v1/embeddings"))
        .json(&json!({"model": MODEL_E, "input": "Hello"}));
    let (status, body) = send(request).await;
    assert_eq!(status, StatusCode::OK, "embedding request; body: {body}");
    let reply: Value = serde_json::from_str(&body).expect("reply is JSON");
    assert!(
        reply["data"][0]["embedding"].is_array(),
        "the reply carries no embedding: {body}"
    );
    assert_eq!(setup.server_requests(), [0, 0, 0, 1]);
    assert_eq!(setup.e_only.requests()[0].path, "/v1/embeddings");
    assert_eq!(setup.server_checks(), vec![pair(E_ONLY, MODEL_E)]);

    let ids = setup.gateway_checks.issued_ids();
    assert_eq!(setup.server_check_ids(), ids);
    let records = wait_for_otlp_records(&setup.logs, 1).await;
    let record = &records[0];
    assert_eq!(
        string_attribute(record, REQUEST_ID_FIELD),
        Some(ids[0].as_str())
    );
    assert_eq!(
        string_attribute(record, "gen_ai.operation.name"),
        Some("embeddings")
    );
    let cost = string_attribute(record, COST_FIELD)
        .unwrap_or_else(|| panic!("the priced embedding request has no cost: {record:?}"));
    let expected = (INPUT_TOKENS * MODEL_E_DOLLARS_PER_MILLION_INPUT_TOKENS) as f64 / 1_000_000.0;
    assert_cost(parse_cost(cost), expected, "embedding request");
}

/// The gateway check reads the model from the request body, which the gateway holds only up to
/// its frontend buffer limit (`frontendPolicies.http.maxBufferSize`, 2 MiB by default) before a
/// route is chosen. A larger body leaves the model unknown to the check, so the request is refused
/// as one that names no model. The limit must therefore be at least the largest request body the
/// deployment accepts. This test uses a 64 KiB limit to keep the bodies small.
#[tokio::test(flavor = "multi_thread")]
async fn gateway_check_sees_the_model_only_in_bodies_within_the_buffer_limit() {
    const LIMIT: usize = 64 * 1024;
    let setup = Setup::start_with(json!({"http": {"maxBufferSize": LIMIT}})).await;

    let (status, body) = setup
        .chat_with_message(MODEL_A, &"x".repeat(LIMIT / 2), None)
        .await;
    assert_reply(status, &body, "a body within the limit");
    assert_eq!(setup.server_requests(), [1, 0, 0, 0]);

    let (status, body) = setup
        .chat_with_message(MODEL_A, &"x".repeat(LIMIT * 2), None)
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "body over the limit: {body}"
    );
    assert_eq!(body, NO_MODEL_BODY);
    let checked_models: Vec<_> = setup
        .gateway_checks
        .checks()
        .iter()
        .map(checked_model)
        .collect();
    assert_eq!(
        checked_models,
        vec![Some(MODEL_A.to_owned()), None],
        "the check should see the model only in the body within the limit"
    );
    assert_eq!(setup.server_requests(), [1, 0, 0, 0]);
}
