//! Which usage counts the pinned agentgateway reports for each request, and whether its report
//! can say which provider route answered.
//!
//! The companion service is to charge every request itself, from the usage counts in the
//! request's report and its own prices per provider route. These tests send one request of each
//! kind through the gateway to a fake upstream that reports every usage detail its real
//! counterpart reports (OpenAI chat completions with cached, audio and reasoning tokens and a
//! service tier, unary and streamed; Anthropic messages with cache writes and reads and web
//! searches; embeddings; image generation with text and image tokens and two images;
//! transcription by duration and by tokens; speech), and record exactly which counts reach the
//! OpenTelemetry (OTLP) export of the access log, both as the gateway writes them on its own and
//! as extra fields the access log can add from the gateway's request data (`llm.*`).
//! `docs/design/system-v1.md` records the findings.

use std::collections::BTreeMap;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::http::{StatusCode as AxumStatus, Uri, header};
use axum::response::{IntoResponse, Response};
use behaviour_tests::ext_authz::{Decision, ExtAuthzServer, context_value};
use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::otlp::OtlpLogsReceiver;
use opentelemetry_proto::tonic::common::v1::{AnyValue, any_value};
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use reqwest::StatusCode;
use serde_json::{Map, Value, json};

use crate::report_support::wait_for_otlp_records;

/// The header that picks the route of each request in these tests.
const ROUTE_HEADER: &str = "x-test-route";

/// The header each server check sets to its own provider label, so the access log can show
/// which provider was tried last.
const ANSWERED_BY_HEADER: &str = "x-agw-plus-route";

/// Fields the access log adds to every report, from the gateway's own request data. Each
/// expression that has no value for a request is left out of that request's report.
const ADDED_FIELDS: &[(&str, &str)] = &[
    ("agw_plus.backend.name", "backend.name"),
    ("agw_plus.backend.endpoint", "backend.endpoint"),
    (
        "agw_plus.answered_by",
        "request.headers[\"x-agw-plus-route\"]",
    ),
    ("agw_plus.llm.provider", "llm.provider"),
    ("agw_plus.llm.response_model", "llm.responseModel"),
    ("agw_plus.llm.input_tokens", "llm.inputTokens"),
    (
        "agw_plus.llm.provider_input_tokens",
        "llm.providerInputTokens",
    ),
    ("agw_plus.llm.input_text_tokens", "llm.inputTextTokens"),
    ("agw_plus.llm.input_image_tokens", "llm.inputImageTokens"),
    ("agw_plus.llm.input_audio_tokens", "llm.inputAudioTokens"),
    ("agw_plus.llm.cached_input_tokens", "llm.cachedInputTokens"),
    (
        "agw_plus.llm.cache_creation_input_tokens",
        "llm.cacheCreationInputTokens",
    ),
    ("agw_plus.llm.output_tokens", "llm.outputTokens"),
    ("agw_plus.llm.output_text_tokens", "llm.outputTextTokens"),
    ("agw_plus.llm.output_image_tokens", "llm.outputImageTokens"),
    ("agw_plus.llm.output_audio_tokens", "llm.outputAudioTokens"),
    ("agw_plus.llm.reasoning_tokens", "llm.reasoningTokens"),
    ("agw_plus.llm.audio_seconds", "llm.audioSeconds"),
    ("agw_plus.llm.service_tier", "llm.serviceTier"),
];

/// The usage the fake OpenAI chat completion reports: 1,000 prompt tokens of which 300 were read
/// from the cache and 7 were audio, and 200 completion tokens of which 50 were reasoning and 9
/// were audio, served under the priority tier.
fn openai_chat_usage() -> Value {
    json!({
        "prompt_tokens": 1000,
        "completion_tokens": 200,
        "total_tokens": 1200,
        "prompt_tokens_details": {"cached_tokens": 300, "audio_tokens": 7},
        "completion_tokens_details": {"reasoning_tokens": 50, "audio_tokens": 9},
    })
}

/// The usage the fake Anthropic message reports: 100 uncached input tokens, 40 written to the
/// cache (10 for five minutes, 30 for an hour), 60 read from it, 20 output tokens, and two web
/// searches.
fn anthropic_usage() -> Value {
    json!({
        "input_tokens": 100,
        "cache_creation_input_tokens": 40,
        "cache_read_input_tokens": 60,
        "cache_creation": {"ephemeral_5m_input_tokens": 10, "ephemeral_1h_input_tokens": 30},
        "output_tokens": 20,
        "server_tool_use": {"web_search_requests": 2},
        "service_tier": "standard",
    })
}

/// A fake upstream that answers every API with the full usage its real counterpart reports.
async fn upstream(uri: Uri, body: Bytes) -> Response {
    let path = uri.path().to_owned();
    let text = String::from_utf8_lossy(&body).into_owned();
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let model = request["model"].as_str().unwrap_or_default().to_owned();
    if path.ends_with("/chat/completions") {
        if request["stream"] == true {
            let chunk = |choices: Value, usage: Value| {
                json!({"id": "c1", "object": "chat.completion.chunk", "created": 0,
                    "model": format!("{model}-served"), "service_tier": "priority",
                    "choices": choices, "usage": usage})
            };
            let events = [
                chunk(
                    json!([{"index": 0, "delta": {"role": "assistant", "content": "Hi"}}]),
                    Value::Null,
                ),
                chunk(
                    json!([{"index": 0, "delta": {}, "finish_reason": "stop"}]),
                    Value::Null,
                ),
                chunk(json!([]), openai_chat_usage()),
            ];
            let mut stream: String = events
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect();
            stream.push_str("data: [DONE]\n\n");
            return ([(header::CONTENT_TYPE, "text/event-stream")], stream).into_response();
        }
        return Json(json!({
            "id": "c1", "object": "chat.completion", "created": 0,
            // A dated model name, as providers answer for an alias.
            "model": format!("{model}-served"),
            "service_tier": "priority",
            "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": "Hi"}}],
            "usage": openai_chat_usage(),
        }))
        .into_response();
    }
    if path.ends_with("/responses") {
        return Json(json!({
            "id": "r1", "object": "response", "status": "completed",
            "model": format!("{model}-served"), "service_tier": "priority",
            "output": [{"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "Hi"}]}],
            "usage": {
                "input_tokens": 1000,
                "input_tokens_details": {"cached_tokens": 300},
                "output_tokens": 200,
                "output_tokens_details": {"reasoning_tokens": 50},
                "total_tokens": 1200,
            },
        }))
        .into_response();
    }
    if path.ends_with("/messages") {
        return Json(json!({
            "id": "m1", "type": "message", "role": "assistant", "model": format!("{model}-served"),
            "content": [{"type": "text", "text": "Hi"}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": anthropic_usage(),
        }))
        .into_response();
    }
    if path.ends_with("/embeddings") {
        return Json(json!({
            "object": "list", "model": model,
            "data": [{"object": "embedding", "index": 0, "embedding": [0.5]}],
            "usage": {"prompt_tokens": 8, "total_tokens": 8},
        }))
        .into_response();
    }
    if path.ends_with("/images/generations") {
        return Json(json!({
            "created": 1,
            "data": [{"b64_json": "aW1hZ2U="}, {"b64_json": "aW1hZ2U="}],
            "usage": {
                "input_tokens": 50,
                "input_tokens_details": {"text_tokens": 40, "image_tokens": 10},
                "output_tokens": 4160,
                "total_tokens": 4210,
            },
        }))
        .into_response();
    }
    if path.ends_with("/audio/transcriptions") {
        let usage = if text.contains("token-transcribe") {
            json!({"type": "tokens", "input_tokens": 120,
                "input_token_details": {"text_tokens": 20, "audio_tokens": 100},
                "output_tokens": 30, "total_tokens": 150})
        } else {
            json!({"type": "duration", "seconds": 90})
        };
        return Json(json!({"text": "Hello", "usage": usage})).into_response();
    }
    if path.ends_with("/audio/speech") {
        return (
            [(header::CONTENT_TYPE, "audio/mpeg")],
            b"ID3fake".as_slice(),
        )
            .into_response();
    }
    (AxumStatus::NOT_FOUND, "no such path").into_response()
}

/// Starts the fake upstream and returns its port and the task serving it. A `failing` upstream
/// answers every request with 503, so a route can fail over from it.
async fn start_upstream(failing: bool) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0))
        .await
        .expect("bind the fake upstream");
    let port = listener.local_addr().expect("a local address").port();
    let app = if failing {
        Router::new().fallback(|| async { (AxumStatus::SERVICE_UNAVAILABLE, "failing on purpose") })
    } else {
        Router::new().fallback(upstream)
    };
    let app = app.layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024));
    let task = tokio::spawn(async move {
        // Serves until the test ends; a serve error fails the test's requests.
        let _ = axum::serve(listener, app).await;
    });
    (port, task)
}

/// One OTLP attribute value as JSON.
fn json_value(value: &AnyValue) -> Value {
    match value.value.as_ref() {
        Some(any_value::Value::StringValue(text)) => json!(text),
        Some(any_value::Value::IntValue(number)) => json!(number),
        Some(any_value::Value::DoubleValue(number)) => json!(number),
        Some(any_value::Value::BoolValue(flag)) => json!(flag),
        Some(any_value::Value::ArrayValue(array)) => {
            Value::Array(array.values.iter().map(json_value).collect())
        }
        Some(other) => json!(format!("{other:?}")),
        None => Value::Null,
    }
}

/// A record's attributes as a JSON object.
fn attributes(record: &LogRecord) -> Map<String, Value> {
    record
        .attributes
        .iter()
        .filter_map(|kv| Some((kv.key.clone(), json_value(kv.value.as_ref()?))))
        .collect()
}

/// The usage-related attributes of a record: everything about usage, models, providers and
/// routes, leaving out timings and request details that do not bear on charging.
fn usage_view(record: &Map<String, Value>) -> BTreeMap<String, Value> {
    record
        .iter()
        .filter(|(key, _)| {
            key.starts_with("gen_ai.usage")
                || key.starts_with("agw.ai.usage")
                || key.starts_with("agw_plus.")
                || matches!(
                    key.as_str(),
                    "gen_ai.provider.name"
                        | "gen_ai.request.model"
                        | "gen_ai.response.model"
                        | "gen_ai.operation.name"
                        | "route"
                        | "endpoint"
                        | "retry.attempt"
                        | "http.status"
                        | "http.response.status_code"
                )
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// The multipart boundary of the uploads.
const BOUNDARY: &str = "agw-plus-usage-boundary";

/// A transcription upload for `model`.
fn transcription_upload(model: &str) -> Vec<u8> {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
         Content-Type: audio/wav\r\n\r\nRIFFnot really audio\r\n\
         --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n\
         --{BOUNDARY}--\r\n"
    )
    .into_bytes()
}

/// The gateway and fakes for every case.
struct Setup {
    gateway: Gateway,
    otlp: OtlpLogsReceiver,
    /// The address at which the gateway reaches the upstream that answers.
    answering_address: String,
    _upstreams: [tokio::task::JoinHandle<()>; 2],
    _server_checks: ExtAuthzServer,
}

impl Setup {
    async fn start() -> Self {
        let (port, upstream) = start_upstream(false).await;
        let upstream_address = behaviour_tests::address_from_gateway(port);
        let (failing_port, failing) = start_upstream(true).await;
        let failing_address = behaviour_tests::address_from_gateway(failing_port);
        let otlp = OtlpLogsReceiver::start().await.expect("start log receiver");
        // Each server check allows the attempt and sets the provider label it was configured
        // with on the request, as the companion service's server check could.
        let server_checks = ExtAuthzServer::start().await.expect("start server checks");
        server_checks.answer_with(|check| {
            let label = context_value(check, "server").unwrap_or("none").to_owned();
            Decision::AllowWithHeaders(vec![(ANSWERED_BY_HEADER.to_owned(), label)])
        });
        let server_check = |label: &str| {
            json!({"extAuthz": {
                "host": server_checks.address_from_gateway(),
                "protocol": {"grpc": {"context": {"server": label}}},
            }})
        };
        let ai_paths = json!({
            "/v1/chat/completions": "completions",
            "/v1/messages": "messages",
            "/v1/responses": "responses",
            "/v1/embeddings": "embeddings",
            "/v1/images/generations": "detect",
            "/v1/audio/transcriptions": "detect",
            "/v1/audio/speech": "detect",
        });
        let route = |name: &str, backend: Value| {
            json!({
                "name": name,
                "matches": [{
                    "path": {"pathPrefix": "/v1/"},
                    "headers": [{"name": ROUTE_HEADER, "value": {"exact": name}}],
                }],
                "policies": {
                    "ai": {"routes": ai_paths.clone()},
                    "retry": {"attempts": 2, "codes": [503]},
                },
                "backends": [backend],
            })
        };
        let provider_at = |label: &str, provider: Value, address: &str| {
            json!({
                "name": label,
                "provider": provider,
                // Plain HTTP to the fake instead of TLS to the real provider.
                "hostOverride": address,
                "policies": server_check(label),
            })
        };
        let provider =
            |label: &str, provider: Value| provider_at(label, provider, &upstream_address);
        let custom = json!({"custom": {"formats": [
            {"type": "completions"}, {"type": "messages"}, {"type": "responses"},
            {"type": "embeddings"},
        ]}});
        let mut add = Map::new();
        for (field, expression) in ADDED_FIELDS {
            add.insert((*field).to_owned(), json!(expression));
        }
        let gateway = Gateway::start(json!({
            "config": {"logging": {"format": "json"}},
            "frontendPolicies": {"accessLog": {
                "add": add,
                "otlp": {"host": behaviour_tests::address_from_gateway(otlp.port()), "protocol": "grpc"},
            }},
            "gateways": {"default": {"port": LISTENER_PORT}},
            "routes": [
                // The example deployment's form: a `custom` provider for every API.
                route("custom", json!({"ai": {"groups": [{"providers": [
                    provider("custom-route", custom.clone()),
                ]}]}})),
                // Hosted providers, each with its own response parsing.
                route("openai", json!({"ai": {"groups": [{"providers": [
                    provider("openai-route", json!({"openAI": {}})),
                ]}]}})),
                route("anthropic", json!({"ai": {"groups": [{"providers": [
                    provider("anthropic-route", json!({"anthropic": {}})),
                ]}]}})),
                // Two priority groups: the first provider fails every request, and the second
                // answers it.
                route("failover", json!({"ai": {"groups": [
                    {"providers": [provider_at("primary-route", custom.clone(), &failing_address)]},
                    {"providers": [provider("fallback-route", custom)]},
                ]}})),
            ],
        }))
        .await
        .expect("start gateway");
        Self {
            gateway,
            otlp,
            answering_address: upstream_address.clone(),
            _upstreams: [upstream, failing],
            _server_checks: server_checks,
        }
    }

    fn post(&self, route: &str, path: &str) -> reqwest::RequestBuilder {
        self.gateway
            .client()
            .post(self.gateway.url(path))
            .header(ROUTE_HEADER, route)
    }
}

/// One request of each kind, by the model name it uses, which also names its report.
async fn send_every_kind(setup: &Setup) {
    let chat = |model: &str, stream: bool| {
        json!({"model": model, "stream": stream,
            "messages": [{"role": "user", "content": "Hello"}]})
    };
    let message = |model: &str| {
        json!({"model": model, "max_tokens": 16,
            "messages": [{"role": "user", "content": "Hello"}]})
    };
    let mut requests = vec![
        setup
            .post("custom", "/v1/chat/completions")
            .json(&chat("custom-chat", false)),
        setup
            .post("custom", "/v1/chat/completions")
            .json(&chat("custom-chat-stream", true)),
        setup
            .post("openai", "/v1/chat/completions")
            .json(&chat("openai-chat", false)),
        setup
            .post("openai", "/v1/chat/completions")
            .json(&chat("openai-chat-stream", true)),
        setup
            .post("openai", "/v1/responses")
            .json(&json!({"model": "openai-responses", "input": "Hello"})),
        setup
            .post("custom", "/v1/messages")
            .json(&message("custom-messages")),
        setup
            .post("anthropic", "/v1/messages")
            .json(&message("anthropic-messages")),
        setup
            .post("custom", "/v1/embeddings")
            .json(&json!({"model": "custom-embed", "input": "Hello"})),
        setup
            .post("openai", "/v1/embeddings")
            .json(&json!({"model": "openai-embed", "input": "Hello"})),
        setup
            .post("custom", "/v1/images/generations")
            .json(&json!({"model": "custom-image", "prompt": "a cat", "n": 2})),
        setup
            .post("custom", "/v1/audio/speech")
            .json(&json!({"model": "custom-speech", "input": "Hello there", "voice": "alloy"})),
        // The first priority group fails this one, so the fallback answers it.
        setup
            .post("failover", "/v1/chat/completions")
            .json(&json!({"model": "failover-chat",
                "messages": [{"role": "user", "content": "Hello"}]})),
    ];
    for model in ["custom-transcribe", "custom-token-transcribe"] {
        requests.push(
            setup
                .post("custom", "/v1/audio/transcriptions")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={BOUNDARY}"),
                )
                .body(transcription_upload(model)),
        );
    }
    for request in requests {
        let response = request.send().await.expect("the gateway answers");
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        // The failover request ends at the fallback, so every request succeeds.
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

/// What each report carries, by the model of its request, without the upstream addresses,
/// which change from run to run. Recorded from agentgateway v1.8.1.
const EXPECTED: &str = include_str!("usage_kinds.expected.json");

/// One request of each kind gets exactly one report, and each report carries exactly the usage
/// counts and route fields in `usage_kinds.expected.json`. In short:
///
/// - `gen_ai.usage.input_tokens` counts every input token, cache reads and writes included, for
///   OpenAI and Anthropic alike; cache reads, cache writes, reasoning, and input and output audio
///   tokens are reported on their own. Image input tokens split into text and image only in the
///   added fields (`llm.inputImageTokens`, `llm.inputTextTokens`).
/// - Never reported: the number of images, the characters of a speech request, web searches,
///   Anthropic's split of cache writes by how long they are kept, and image output tokens apart
///   from other output tokens. The service tier only in an added field (`llm.serviceTier`), and
///   only for the hosted providers' own formats, not for a `custom` provider.
/// - The route that answered: a header the server check sets on the attempt reaches the report
///   from the last attempt (`agw_plus.answered_by`), and `endpoint` names the server that
///   answered; `route` and `backend.name` name only the gateway route and its backend, shared by
///   every provider in it.
#[tokio::test(flavor = "multi_thread")]
async fn reports_show_which_usage_counts_and_route_reach_the_companion() {
    let setup = Setup::start().await;
    send_every_kind(&setup).await;
    let expected: BTreeMap<String, BTreeMap<String, Value>> =
        serde_json::from_str(EXPECTED).expect("the expected reports are JSON");
    // Every request has been answered, so its report is written; give a late extra report (a
    // second one for the failed-over request, say) time to arrive before counting.
    wait_for_otlp_records(&setup.otlp, expected.len()).await;
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    let records: Vec<Map<String, Value>> = setup.otlp.records().iter().map(attributes).collect();
    assert_eq!(
        records.len(),
        expected.len(),
        "one report per request: {records:#?}"
    );

    let mut actual = BTreeMap::new();
    for record in &records {
        let model = record["gen_ai.request.model"]
            .as_str()
            .expect("every report names its model")
            .to_owned();
        let mut view = usage_view(record);
        // The address of the server that answered.
        let endpoint = view
            .remove("endpoint")
            .expect("every report names its endpoint");
        assert_eq!(
            view.remove("agw_plus.backend.endpoint").as_ref(),
            Some(&endpoint),
            "{model}"
        );
        assert_eq!(
            endpoint.as_str(),
            Some(setup.answering_address.as_str()),
            "{model}: the report names a server that did not answer"
        );
        actual.insert(model, view);
    }
    assert_eq!(
        actual,
        expected,
        "the reports changed; actual:\n{}",
        serde_json::to_string_pretty(&actual).expect("printable")
    );
}
