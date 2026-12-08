//! Embedding requests are routed and priced like chat requests.
//!
//! The companion service charges budgets from the cost agentgateway reports for each request, so
//! an embedding request must reach its model server and its cost must appear in the request's
//! log record when the model has a price.

use std::time::Duration;

use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::model_server::{INPUT_TOKENS, ModelServer};
use behaviour_tests::otlp::{OtlpLogsReceiver, attribute, string_attribute};
use behaviour_tests::wait::poll_until;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::support::send;

/// A model with a configured price.
const PRICED_MODEL: &str = "embedding-model-with-price";

/// A model with no price anywhere, as a control: its requests must carry no cost.
const UNPRICED_MODEL: &str = "embedding-model-without-price";

/// The configured price in dollars per million input tokens.
const DOLLARS_PER_MILLION_INPUT_TOKENS: u64 = 2;

/// The log attribute that carries a request's total cost in dollars.
const COST_ATTRIBUTE: &str = "agw.ai.usage.cost.total";

/// How long to wait for log records to arrive. The gateway exports them in batches.
const LOG_EXPORT_TIMEOUT: Duration = Duration::from_secs(15);

/// A `custom` provider model entry that serves embeddings from `server`.
fn embedding_model(name: &str, server: &ModelServer) -> Value {
    json!({
        "name": name,
        "provider": {"custom": {"formats": [{"type": "embeddings"}]}},
        "params": {"baseUrl": server.base_url_from_gateway()},
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn embedding_requests_are_routed_and_priced() {
    let server = ModelServer::start().await.expect("start model server");
    let logs = OtlpLogsReceiver::start().await.expect("start log receiver");
    let gateway = Gateway::start(json!({
        "config": {
            // Prices are per million tokens, as decimal text. `custom` is the provider name
            // agentgateway reports for models served by a `custom` provider.
            "modelCatalog": [{"inline": {"providers": {"custom": {"models": {
                PRICED_MODEL: {
                    "endpoints": ["embeddings"],
                    "rates": {"input": DOLLARS_PER_MILLION_INPUT_TOKENS.to_string()},
                },
            }}}}}],
        },
        "frontendPolicies": {"accessLog": {"otlp": {
            "host": logs.url_from_gateway().trim_start_matches("http://"),
            "protocol": "grpc",
        }}},
        "gateways": {"default": {"port": LISTENER_PORT}},
        "llm": {"models": [
            embedding_model(PRICED_MODEL, &server),
            embedding_model(UNPRICED_MODEL, &server),
        ]},
    }))
    .await
    .expect("start gateway");

    for model in [PRICED_MODEL, UNPRICED_MODEL] {
        let request = gateway
            .client()
            .post(gateway.url("/v1/embeddings"))
            .json(&json!({"model": model, "input": "Hello"}));
        let (status, body) = send(request).await;
        assert_eq!(status, StatusCode::OK, "{model}; body: {body}");
        let reply: Value = serde_json::from_str(&body).expect("reply is JSON");
        assert_eq!(reply["object"], "list", "{model}; body: {body}");
        assert!(
            reply["data"][0]["embedding"].is_array(),
            "{model}; the reply carries no embedding: {body}"
        );
    }

    // Both requests reached the model server as embedding requests for their own model.
    let requests = server.requests();
    let routed: Vec<(String, Option<String>)> = requests
        .iter()
        .map(|request| {
            let model = request
                .json()
                .and_then(|body| body["model"].as_str().map(str::to_owned));
            (request.path.clone(), model)
        })
        .collect();
    assert_eq!(
        routed,
        vec![
            ("/v1/embeddings".to_owned(), Some(PRICED_MODEL.to_owned())),
            ("/v1/embeddings".to_owned(), Some(UNPRICED_MODEL.to_owned())),
        ]
    );

    let records = poll_until(LOG_EXPORT_TIMEOUT, Duration::from_millis(200), || async {
        let records = logs.records();
        (records.len() >= 2).then_some(records)
    })
    .await
    .expect("the gateway exported a log record for each request");
    let record_for = |model: &str| {
        records
            .iter()
            .find(|record| string_attribute(record, "gen_ai.request.model") == Some(model))
            .unwrap_or_else(|| panic!("no log record for {model}: {records:?}"))
    };

    // The fake server reports INPUT_TOKENS input tokens, so the expected cost is
    // INPUT_TOKENS * price / 1,000,000 dollars.
    let priced = record_for(PRICED_MODEL);
    assert_eq!(
        string_attribute(priced, "gen_ai.operation.name"),
        Some("embeddings")
    );
    let cost_text = string_attribute(priced, COST_ATTRIBUTE)
        .unwrap_or_else(|| panic!("the priced request has no cost: {priced:?}"));
    let cost: f64 = cost_text.parse().expect("the cost is a decimal number");
    let expected = (INPUT_TOKENS * DOLLARS_PER_MILLION_INPUT_TOKENS) as f64 / 1_000_000.0;
    assert!(
        (cost - expected).abs() < 1e-12,
        "cost {cost}, expected {expected}"
    );

    // Control: the cost comes from the configured price, not from a default.
    let unpriced = record_for(UNPRICED_MODEL);
    // Checked as any attribute of that name, whatever its type.
    assert!(
        attribute(unpriced, COST_ATTRIBUTE).is_none(),
        "a model without a price was given a cost: {unpriced:?}"
    );

    // The access log on standard output carries the same cost, and none for the unpriced model.
    // Neither model name contains the other, so each line belongs to one model.
    let logged = gateway.logs_now().await;
    let priced_costs: Vec<&str> = logged
        .lines()
        .filter(|line| line.contains(PRICED_MODEL))
        .filter_map(logged_cost)
        .collect();
    assert_eq!(
        priced_costs,
        vec![cost_text],
        "the stdout access log should show the priced request's cost once:\n{logged}"
    );
    let unpriced_lines: Vec<&str> = logged
        .lines()
        .filter(|line| line.contains(UNPRICED_MODEL))
        .collect();
    assert!(
        !unpriced_lines.is_empty(),
        "the stdout access log has no line for {UNPRICED_MODEL}:\n{logged}"
    );
    assert!(
        unpriced_lines
            .iter()
            .all(|line| logged_cost(line).is_none()),
        "the stdout access log shows a cost for {UNPRICED_MODEL}: {unpriced_lines:?}"
    );
}

/// The value of the cost field in a stdout access log line, which is written as
/// space-separated `name=value` fields.
fn logged_cost(line: &str) -> Option<&str> {
    line.split_whitespace()
        .find_map(|field| field.strip_prefix(COST_ATTRIBUTE)?.strip_prefix('='))
}
