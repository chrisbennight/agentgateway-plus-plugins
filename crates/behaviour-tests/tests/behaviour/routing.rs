//! How agentgateway routes requests: exact-path routes, plain routes with several backends, and
//! the upstream paths chosen for LLM providers.

use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::model_server::{LISTED_MODEL, ModelServer, REPLY_TEXT};
use behaviour_tests::unreachable_address;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::{config_with_routes, get, send};

/// The model name the gateway's own model list should show.
const GATEWAY_MODEL: &str = "gateway-configured-model";

/// An `llm` section with one model served by a `custom` provider at `model`.
fn llm_with_one_model(model: &ModelServer) -> Value {
    json!({
        "models": [{
            "name": GATEWAY_MODEL,
            "provider": {"custom": {"formats": [{"type": "completions"}]}},
            "params": {"baseUrl": model.base_url_from_gateway()},
        }],
    })
}

/// Returns the model ids in an OpenAI-style model list.
fn listed_ids(body: &str) -> Vec<String> {
    let list: Value = serde_json::from_str(body).expect("model list is JSON");
    list["data"]
        .as_array()
        .expect("model list has a data array")
        .iter()
        .filter_map(|model| model["id"].as_str().map(str::to_owned))
        .collect()
}

/// The companion service serves the policy-filtered model list, so a route with the exact path
/// `/v1/models` must win over the model list agentgateway builds from its `llm` section.
#[tokio::test(flavor = "multi_thread")]
async fn exact_v1_models_route_takes_priority_over_the_built_in_model_list() {
    let llm_upstream = ModelServer::start().await.expect("start LLM upstream");
    let model_list_server = ModelServer::start().await.expect("start model list server");

    // Control: without the exact route, agentgateway answers `/v1/models` itself, so the check
    // below shows the route replacing a list that is really there.
    let built_in_only = Gateway::start(json!({
        "gateways": {"default": {"port": LISTENER_PORT}},
        "llm": llm_with_one_model(&llm_upstream),
    }));
    let with_route = Gateway::start(json!({
        "gateways": {"default": {"port": LISTENER_PORT}},
        "llm": llm_with_one_model(&llm_upstream),
        "routes": [{
            "name": "policy-filtered-model-list",
            "matches": [{"path": {"exact": "/v1/models"}}],
            "backends": [{"host": model_list_server.address_from_gateway()}],
        }],
    }));
    let (built_in_only, with_route) = tokio::join!(built_in_only, with_route);
    let built_in_only = built_in_only.expect("start gateway without the route");
    let with_route = with_route.expect("start gateway with the route");

    let (status, body) = get(&built_in_only, "/v1/models", None).await;
    assert_eq!(status, StatusCode::OK, "built-in list; body: {body}");
    assert!(
        listed_ids(&body).contains(&GATEWAY_MODEL.to_owned()),
        "the built-in list does not show the configured model: {body}"
    );

    let (status, body) = get(&with_route, "/v1/models", None).await;
    assert_eq!(status, StatusCode::OK, "routed list; body: {body}");
    assert_eq!(listed_ids(&body), vec![LISTED_MODEL.to_owned()]);
    let requests = model_list_server.requests();
    assert_eq!(
        requests.len(),
        1,
        "the model list server was not called once"
    );
    assert_eq!(requests[0].path, "/v1/models");
    assert!(
        llm_upstream.requests().is_empty(),
        "no request should reach the LLM upstream"
    );
}

/// Sends `count` requests to `path` and returns how many succeeded and the statuses of the rest.
async fn spread_requests(gateway: &Gateway, path: &str, count: usize) -> (usize, Vec<StatusCode>) {
    let mut successes = 0;
    let mut failures = Vec::new();
    for _ in 0..count {
        let (status, _) = get(gateway, path, None).await;
        if status == StatusCode::OK {
            successes += 1;
        } else {
            failures.push(status);
        }
    }
    (successes, failures)
}

/// A plain route with several backends spreads requests across them by weight, and a request
/// sent to a failing backend is not retried on another one: the caller gets the error even though
/// a healthy backend is listed. This is why KServe server groups are configured as AI providers,
/// which do support failover, instead of as plain routes.
///
/// Each route lists a broken backend and a healthy one with equal weight, and receives
/// `REQUESTS` requests. About half go to the broken backend; the chance that none do is 2^-20.
/// With failover, every request would succeed. Without it, some fail, and the healthy backend
/// receives exactly the requests that succeeded, so no failed request was passed on to it.
#[tokio::test(flavor = "multi_thread")]
async fn plain_route_with_several_backends_does_not_fail_over() {
    const REQUESTS: usize = 20;
    let healthy = ModelServer::start().await.expect("start healthy server");
    let failing = ModelServer::start().await.expect("start failing server");
    failing.fail_with(StatusCode::SERVICE_UNAVAILABLE);
    let unreachable = unreachable_address().await.expect("pick an unused port");
    let gateway = Gateway::start(config_with_routes(json!([
        {
            "name": "failing-and-healthy",
            "matches": [{"path": {"exact": "/failing"}}],
            "backends": [
                {"host": failing.address_from_gateway(), "weight": 1},
                {"host": healthy.address_from_gateway(), "weight": 1},
            ],
        },
        {
            "name": "unreachable-and-healthy",
            "matches": [{"path": {"exact": "/unreachable"}}],
            "backends": [
                {"host": unreachable, "weight": 1},
                {"host": healthy.address_from_gateway(), "weight": 1},
            ],
        },
    ])))
    .await
    .expect("start gateway");

    // A backend that answers with an error: the caller gets that error.
    let (successes, failures) = spread_requests(&gateway, "/failing", REQUESTS).await;
    assert!(
        !failures.is_empty(),
        "all {REQUESTS} requests succeeded, so failed requests were passed to the healthy backend"
    );
    assert!(
        failures
            .iter()
            .all(|status| *status == StatusCode::SERVICE_UNAVAILABLE),
        "the failing backend's own status should reach the caller: {failures:?}"
    );
    assert_eq!(failing.request_count(), failures.len());
    assert_eq!(healthy.request_count(), successes);

    // A backend that cannot be reached: the caller gets a server error.
    let healthy_before = healthy.request_count();
    let (successes, failures) = spread_requests(&gateway, "/unreachable", REQUESTS).await;
    assert!(
        !failures.is_empty(),
        "all {REQUESTS} requests succeeded, so requests were passed on from the unreachable backend"
    );
    assert!(
        failures.iter().all(StatusCode::is_server_error),
        "an unreachable backend should give the caller a server error: {failures:?}"
    );
    assert_eq!(healthy.request_count() - healthy_before, successes);
}

/// An Anthropic-format request for `model`, sent to the gateway's `/v1/messages` endpoint.
async fn send_messages_request(gateway: &Gateway, model: &str) -> (StatusCode, String) {
    let request = gateway
        .client()
        .post(gateway.url("/v1/messages"))
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": model,
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "Hello"}],
        }));
    send(request).await
}

/// Anthropic-format requests are translated to the upstream format the provider accepts. A
/// `custom` provider that declares only chat completions and embeddings receives
/// `/v1/chat/completions`, while the `openAI` provider receives the Responses API at
/// `/v1/responses`. This is why OpenAI-compatible servers such as vLLM are configured as `custom`
/// providers: many do not implement the Responses API.
#[tokio::test(flavor = "multi_thread")]
async fn messages_requests_go_upstream_as_chat_completions_or_responses_by_provider() {
    let custom_upstream = ModelServer::start().await.expect("start custom upstream");
    let openai_upstream = ModelServer::start().await.expect("start OpenAI upstream");
    let gateway = Gateway::start(json!({
        "gateways": {"default": {"port": LISTENER_PORT}},
        "llm": {"models": [
            {
                "name": "custom-model",
                "provider": {"custom": {"formats": [{"type": "completions"}, {"type": "embeddings"}]}},
                "params": {"baseUrl": custom_upstream.base_url_from_gateway()},
            },
            {
                "name": "openai-model",
                "provider": "openAI",
                // Sends the provider's requests to the fake over plain HTTP instead of to OpenAI.
                // `baseUrl` is used rather than `hostOverride` alone: with only `hostOverride`,
                // agentgateway 1.8.1 still translates the body to the Responses format but keeps
                // the caller's path, `/v1/messages`.
                "params": {"baseUrl": openai_upstream.base_url_from_gateway()},
            },
        ]},
    }))
    .await
    .expect("start gateway");

    for (model, upstream, expected_path) in [
        ("custom-model", &custom_upstream, "/v1/chat/completions"),
        ("openai-model", &openai_upstream, "/v1/responses"),
    ] {
        let (status, body) = send_messages_request(&gateway, model).await;
        let requests = upstream.requests();
        let paths: Vec<String> = requests.iter().map(|r| r.path.clone()).collect();
        assert_eq!(
            paths,
            vec![expected_path.to_owned()],
            "{model}; upstream body: {:?}",
            requests
                .first()
                .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        );
        assert_eq!(status, StatusCode::OK, "{model}; body: {body}");
        // The reply is translated back to the Anthropic format.
        let reply: Value = serde_json::from_str(&body).expect("reply is JSON");
        assert_eq!(reply["type"], "message", "{model}; body: {body}");
        assert_eq!(
            reply["content"][0]["text"], REPLY_TEXT,
            "{model}; body: {body}"
        );
    }
}
