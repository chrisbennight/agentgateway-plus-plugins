//! Helpers for the tests of cost reports, refusals, and API key metadata: sending chat requests
//! and reading the reports the gateway writes for them.

use std::time::Duration;

use behaviour_tests::gateway::Gateway;
use behaviour_tests::metrics::{Sample, samples, scrape};
use behaviour_tests::model_server::ModelServer;
use behaviour_tests::otlp::OtlpLogsReceiver;
use behaviour_tests::wait::poll_until;
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

/// How long to wait for a report. The gateway exports OTLP records in batches, every few
/// seconds; the rest is headroom for slow machines.
const REPORT_TIMEOUT: Duration = Duration::from_secs(30);

/// The access log field name of the cost of a priced request, also used in the OTLP export.
pub const COST_FIELD: &str = "agw.ai.usage.cost.total";

/// The Prometheus counter of the cost of priced requests, in US dollars.
pub const COST_METRIC: &str = "agentgateway_gen_ai_client_cost_usd_total";

/// A finished request as the caller saw it.
pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

/// Sends a chat completion request for `model` with extra request `headers`.
pub async fn chat(gateway: &Gateway, model: &str, headers: &[(&str, &str)]) -> Reply {
    let mut request = gateway
        .client()
        .post(gateway.url("/v1/chat/completions"))
        .json(&json!({"model": model, "messages": [{"role": "user", "content": "Hello"}]}));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.expect("request reaches the gateway");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.text().await.expect("response body is readable");
    Reply {
        status,
        headers,
        body,
    }
}

/// A `custom` provider route backend: an OpenAI-compatible server reached over plain HTTP at the
/// fake model server, as self-hosted models such as vLLM are configured.
pub fn custom_ai_backend(name: &str, model: &ModelServer) -> Value {
    json!({"ai": {
        "name": name,
        "provider": {"custom": {"formats": [{"type": "completions"}]}},
        "hostOverride": model.address_from_gateway(),
    }})
}

/// The `config.modelCatalog` entry for an overlay that prices `model` of `provider` at `input`
/// and `output` US dollars per million tokens. Without `metadata` the catalog is applied on top
/// of the built-in catalog.
pub fn price_overlay(provider: &str, model: &str, input: &str, output: &str) -> Value {
    json!({"inline": {"providers": {provider: {"models": {model: {
        "rates": {"input": input, "output": output},
    }}}}}})
}

/// The cost in US dollars of the fake model server's reported usage at these per-million-token
/// rates.
pub fn expected_cost(input_per_million: f64, output_per_million: f64) -> f64 {
    let input = behaviour_tests::model_server::INPUT_TOKENS as f64;
    let output = behaviour_tests::model_server::OUTPUT_TOKENS as f64;
    (input * input_per_million + output * output_per_million) / 1_000_000.0
}

/// Asserts that two costs in US dollars are equal up to rounding.
pub fn assert_cost(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() < 1e-12,
        "{what}: the cost is {actual}, expected {expected}"
    );
}

/// The request entries of the gateway's JSON access log, oldest first.
///
/// The gateway must use `config.logging.format: json`. Each output line is a timestamp added by
/// Docker followed by one JSON object; request entries have `"scope": "request"`.
pub async fn access_log(gateway: &Gateway) -> Vec<Value> {
    gateway
        .logs_now()
        .await
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(_, entry)| entry))
        .filter_map(|entry| serde_json::from_str::<Value>(entry).ok())
        .filter(|entry| entry["scope"] == "request")
        .collect()
}

/// Waits until the access log has at least `count` request entries and returns them.
pub async fn wait_for_access_log(gateway: &Gateway, count: usize) -> Vec<Value> {
    let found = poll_until(REPORT_TIMEOUT, Duration::from_millis(200), || async {
        let entries = access_log(gateway).await;
        (entries.len() >= count).then_some(entries)
    })
    .await;
    match found {
        Some(entries) => entries,
        None => panic!(
            "fewer than {count} access log entries after {REPORT_TIMEOUT:?}: {:?}",
            access_log(gateway).await
        ),
    }
}

/// Waits until the receiver has at least `count` log records and returns them.
pub async fn wait_for_otlp_records(receiver: &OtlpLogsReceiver, count: usize) -> Vec<LogRecord> {
    poll_until(REPORT_TIMEOUT, Duration::from_millis(200), || async {
        let records = receiver.records();
        (records.len() >= count).then_some(records)
    })
    .await
    .unwrap_or_else(|| {
        panic!(
            "fewer than {count} OTLP log records after {REPORT_TIMEOUT:?}: {:?}",
            receiver.records()
        )
    })
}

/// The samples of metric `name` for requests that asked for `model`.
pub fn model_samples(metrics: &str, name: &str, model: &str) -> Vec<Sample> {
    samples(metrics, name)
        .into_iter()
        .filter(|sample| {
            sample
                .labels
                .get("gen_ai_request_model")
                .map(String::as_str)
                == Some(model)
        })
        .collect()
}

/// Waits until the gateway's metrics have a sample of `name` for `model`, and returns the whole
/// metrics text and those samples.
pub async fn wait_for_model_metric(
    gateway: &Gateway,
    name: &str,
    model: &str,
) -> (String, Vec<Sample>) {
    poll_until(REPORT_TIMEOUT, Duration::from_millis(200), || async {
        let metrics = scrape(gateway).await.ok()?;
        let found = model_samples(&metrics, name, model);
        (!found.is_empty()).then_some((metrics, found))
    })
    .await
    .unwrap_or_else(|| panic!("no {name} sample for {model} after {REPORT_TIMEOUT:?}"))
}

/// Parses a cost the gateway wrote as text, as it does in the access log and the OTLP export.
pub fn parse_cost(value: &str) -> f64 {
    value
        .parse()
        .unwrap_or_else(|_| panic!("the cost {value:?} is not a number"))
}

/// Returns a random 128-bit value written as 32 lowercase hexadecimal digits, for API keys that
/// exist only in one test.
pub fn random_hex() -> String {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).expect("the operating system provides random bytes");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
