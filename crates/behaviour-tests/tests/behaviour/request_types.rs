//! How agentgateway handles the request types beyond chat completions and embeddings: the
//! Responses API, realtime over WebSocket, image generation and edits, speech, and transcription.
//!
//! The deployment will check, route, and price these requests (issues for images, speech and
//! transcription, and realtime build on this), so these tests pin what agentgateway does with
//! each in the deployment's routes form: a group route whose `ai` backend is a `custom` provider,
//! with `policies.ai.routes` naming each path's API type, and a server check before the server
//! that reads agentgateway's parsed model (`llm.requestModel`). For each type they check what
//! reaches the server, which model the server check sees, and what usage and cost agentgateway
//! reports in its access log. `docs/design.md` records the findings.

use std::time::Duration;

use behaviour_tests::ext_authz::{ExtAuthzServer, checked_metadata, checked_path};
use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::media_server::{
    IMAGE_INPUT_IMAGE_TOKENS, IMAGE_INPUT_TEXT_TOKENS, IMAGE_OUTPUT_TOKENS, MediaServer,
    REALTIME_RESPONSES, RESPONSES_INPUT_TOKENS, RESPONSES_OUTPUT_TOKENS,
    RESPONSES_STREAM_OUTPUT_TOKENS, RealtimeServer, SPEECH_AUDIO, TRANSCRIPTION_SECONDS,
    expected_responses_stream,
};
use behaviour_tests::model_server::{INPUT_TOKENS, ModelServer, OUTPUT_TOKENS, REPLY_TEXT};
use behaviour_tests::otlp::{OtlpLogsReceiver, string_attribute};
use behaviour_tests::wait::poll_until;
use futures_util::{SinkExt, StreamExt};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::report_support::{
    access_log, assert_cost, parse_cost, wait_for_access_log, wait_for_otlp_records,
};
use crate::support::send;

/// The metadata entry the server check's policy sends agentgateway's parsed model in.
const MODEL_ENTRY: &str = "agw-plus";

/// The models of each request type, each with its own price, in US dollars: per million tokens
/// (`input`, `output`) or per minute of input audio (`perAudioMinute`).
const RESPONSES_MODEL: &str = "responses-model";
const IMAGE_MODEL: &str = "image-model";
const SPEECH_MODEL: &str = "speech-model";
const TRANSCRIPTION_MODEL: &str = "transcription-model";
/// A transcription model priced by tokens only, with no per-minute rate.
const TRANSCRIPTION_TOKEN_MODEL: &str = "transcription-token-model";
const REALTIME_MODEL: &str = "realtime-model";

/// The header that sends a request to the route whose provider accepts only chat completions.
const TRANSLATE_HEADER: &str = "x-test-chat-only";

/// The multipart boundary of the uploads the tests send.
const BOUNDARY: &str = "agw-plus-test-boundary";

/// One `form-data` part: a plain field, or a file with its name and content type.
enum Part<'a> {
    Field(&'a str, &'a str),
    File(&'a str, &'a str, &'a str, &'a [u8]),
}

/// A multipart/form-data body of `parts`, in order.
fn multipart(parts: &[Part<'_>]) -> Vec<u8> {
    let mut body = Vec::new();
    for part in parts {
        body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        match part {
            Part::Field(name, value) => {
                body.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}")
                        .as_bytes(),
                );
            }
            Part::File(name, file_name, content_type, content) => {
                body.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{name}\"; filename=\"{file_name}\"\r\n\
                         Content-Type: {content_type}\r\n\r\n"
                    )
                    .as_bytes(),
                );
                body.extend_from_slice(content);
            }
        }
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

/// The gateway in front of the fakes, and the server check before each server.
struct Setup {
    media: MediaServer,
    /// A chat-completions-only server, as the example's `custom` providers are.
    chat: ModelServer,
    realtime: RealtimeServer,
    server_checks: ExtAuthzServer,
    gateway: Gateway,
    otlp: OtlpLogsReceiver,
}

impl Setup {
    async fn start() -> Self {
        let media = MediaServer::start().await.expect("start media server");
        let chat = ModelServer::start().await.expect("start chat server");
        let realtime = RealtimeServer::start()
            .await
            .expect("start realtime server");
        let server_checks = ExtAuthzServer::start().await.expect("start server checks");
        // The server check of the deployment, without identity: it only records the model.
        let server_check = json!({"extAuthz": {
            "host": server_checks.address_from_gateway(),
            "protocol": {"grpc": {"metadata": {MODEL_ENTRY: "{'model': llm.requestModel}"}}},
        }});
        let otlp = OtlpLogsReceiver::start().await.expect("start log receiver");
        let gateway = Gateway::start(json!({
            "config": {
                "logging": {"format": "json"},
                // `custom` is the provider name agentgateway reports for `custom` providers.
                "modelCatalog": [{"inline": {"providers": {"custom": {"models": {
                    RESPONSES_MODEL: {"rates": {"input": "1", "output": "2"}},
                    IMAGE_MODEL: {"rates": {"input": "5", "output": "40"}},
                    SPEECH_MODEL: {"rates": {"input": "15", "output": "15"}},
                    TRANSCRIPTION_MODEL: {"rates": {"perAudioMinute": "0.006"}},
                    TRANSCRIPTION_TOKEN_MODEL: {"rates": {"input": "2.5", "output": "10"}},
                    REALTIME_MODEL: {"rates": {"input": "1", "output": "2"}},
                }}}}}],
            },
            "frontendPolicies": {"accessLog": {"otlp": {"host": behaviour_tests::address_from_gateway(otlp.port()), "protocol": "grpc"}}},
            "gateways": {"default": {"port": LISTENER_PORT}},
            "routes": [
                {
                    "name": "realtime",
                    "matches": [{"path": {"exact": "/v1/realtime"}}],
                    "policies": {"ai": {"routes": {"/v1/realtime": "realtime"}}},
                    "backends": [{"ai": {
                        "name": "realtime-server",
                        "provider": {"custom": {"formats": [{"type": "realtime"}]}},
                        "hostOverride": realtime.address_from_gateway(),
                        "policies": server_check.clone(),
                    }}],
                },
                {
                    // A provider that accepts only chat completions, as the example's are.
                    "name": "chat-only",
                    "matches": [{
                        "path": {"pathPrefix": "/v1/"},
                        "headers": [{"name": TRANSLATE_HEADER, "value": {"exact": "yes"}}],
                    }],
                    "policies": {"ai": {"routes": {"/v1/responses": "responses"}}},
                    "backends": [{"ai": {
                        "name": "chat-server",
                        "provider": {"custom": {"formats": [{"type": "completions"}]}},
                        "hostOverride": chat.address_from_gateway(),
                    }}],
                },
                {
                    "name": "media",
                    "matches": [{"path": {"pathPrefix": "/v1/"}}],
                    // Images, speech and transcription have no API type of their own: `detect`
                    // passes the request on as it is and reads what it can from it and its reply.
                    "policies": {"ai": {"routes": {
                        "/v1/responses": "responses",
                        "/v1/images/generations": "detect",
                        "/v1/images/edits": "detect",
                        "/v1/audio/speech": "detect",
                        "/v1/audio/transcriptions": "detect",
                    }}},
                    "backends": [{"ai": {
                        "name": "media-server",
                        "provider": {"custom": {"formats": [{"type": "responses"}]}},
                        "hostOverride": media.address_from_gateway(),
                        "policies": server_check,
                    }}],
                },
            ],
        }))
        .await
        .expect("start gateway");
        Self {
            media,
            chat,
            realtime,
            server_checks,
            gateway,
            otlp,
        }
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.gateway.client().post(self.gateway.url(path))
    }

    /// The model the server check saw for the request just sent to `path`, after checking that
    /// it was the `count`th check, so each request had its own.
    fn checked_model(&self, count: usize, path: &str) -> Option<String> {
        let checks = self.server_checks.checks();
        assert_eq!(checks.len(), count, "one server check per request");
        let check = checks.last().expect("a server check");
        assert!(
            checked_path(check).is_some_and(|checked| checked.starts_with(path)),
            "the last server check was not for {path}"
        );
        checked_metadata(check, MODEL_ENTRY)
            .and_then(|entry| entry["model"].as_str().map(str::to_owned))
    }
}

/// The access log entries of requests to `path`, oldest first, once there are `count` of them.
async fn log_entries(gateway: &Gateway, path: &str, count: usize) -> Vec<Value> {
    poll_until(
        Duration::from_secs(30),
        Duration::from_millis(200),
        || async {
            let entries: Vec<Value> = access_log(gateway)
                .await
                .into_iter()
                .filter(|entry| {
                    entry["http.path"]
                        .as_str()
                        .is_some_and(|logged| logged.starts_with(path))
                })
                .collect();
            (entries.len() >= count).then_some(entries)
        },
    )
    .await
    .unwrap_or_else(|| panic!("fewer than {count} access log entries for {path}"))
}

/// The cost an access log entry reports, in US dollars.
fn cost(entry: &Value) -> f64 {
    parse_cost(entry["agw.ai.usage.cost.total"].as_str().expect("a cost"))
}

/// The Responses API, unary and streaming, goes to the server's `/v1/responses` unchanged in
/// meaning, and the reply comes back with the server's text. agentgateway reads the token usage
/// from the reply (from `response.completed` when streaming) and prices it like a chat.
#[tokio::test(flavor = "multi_thread")]
async fn responses_api_requests_pass_through_and_are_priced_by_tokens() {
    let setup = Setup::start().await;
    for (count, stream) in [(1, false), (2, true)] {
        let request = json!({"model": RESPONSES_MODEL, "input": "Hello", "stream": stream});
        let (status, body) = send(setup.post("/v1/responses").json(&request)).await;
        assert_eq!(status, StatusCode::OK, "stream {stream}: {body}");
        if stream {
            // The caller receives the server's events byte for byte.
            assert_eq!(body, expected_responses_stream(RESPONSES_MODEL));
        } else {
            let reply: Value = serde_json::from_str(&body).expect("JSON reply");
            assert_eq!(reply["output"][0]["content"][0]["text"], "Hello", "{body}");
        }
        let received = setup.media.requests();
        let last = received.last().expect("the server received the request");
        assert_eq!(last.path, "/v1/responses");
        assert_eq!(last.json(), Some(request), "stream {stream}");
        assert_eq!(
            setup.checked_model(count, "/v1/responses").as_deref(),
            Some(RESPONSES_MODEL)
        );
    }
    // One record per request, unary first: the streamed reply reports other output tokens.
    let entries = log_entries(&setup.gateway, "/v1/responses", 2).await;
    assert_eq!(entries.len(), 2, "{entries:?}");
    for (entry, output) in entries
        .iter()
        .zip([RESPONSES_OUTPUT_TOKENS, RESPONSES_STREAM_OUTPUT_TOKENS])
    {
        assert_eq!(entry["gen_ai.operation.name"], "chat", "{entry}");
        assert_eq!(entry["gen_ai.request.model"], RESPONSES_MODEL, "{entry}");
        assert_eq!(
            entry["gen_ai.usage.input_tokens"], RESPONSES_INPUT_TOKENS,
            "{entry}"
        );
        assert_eq!(entry["gen_ai.usage.output_tokens"], output, "{entry}");
        let expected = (RESPONSES_INPUT_TOKENS + 2 * output) as f64 / 1e6;
        assert_cost(cost(entry), expected, "a Responses API request");
    }
}

/// To a provider that accepts only chat completions, as the example's `custom` providers are,
/// agentgateway translates a Responses API request into a chat completion at
/// `/v1/chat/completions`, unary and streaming, translates the reply back into the Responses
/// format, and reports and prices the chat completion's token usage.
#[tokio::test(flavor = "multi_thread")]
async fn responses_api_requests_are_translated_for_a_chat_completions_provider() {
    let setup = Setup::start().await;
    for stream in [false, true] {
        let request = json!({"model": RESPONSES_MODEL, "input": "Hello", "stream": stream});
        let (status, body) = send(
            setup
                .post("/v1/responses")
                .header(TRANSLATE_HEADER, "yes")
                .json(&request),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "stream {stream}: {body}");
        let received = setup.chat.requests();
        let last = received.last().expect("the server received the request");
        assert_eq!(last.path, "/v1/chat/completions", "stream {stream}");
        let sent = last.json().expect("a JSON chat completion");
        assert_eq!(sent["model"], RESPONSES_MODEL, "{sent}");
        assert_eq!(sent["messages"][0]["role"], "user", "{sent}");
        assert_eq!(sent["messages"][0]["content"][0]["text"], "Hello", "{sent}");
        if stream {
            // agentgateway asks for the usage chunk, without which a stream reports no usage.
            assert_eq!(sent["stream_options"]["include_usage"], true, "{sent}");
        }
        if stream {
            // The translated stream carries the Responses events in its `data:` lines, ending in
            // `response.completed` with the usage, but agentgateway v1.8.1 names every event
            // `event` in its `event:` lines instead of the event's type. Clients that read the
            // type from the data, as the OpenAI SDKs do, are unaffected.
            let data: Vec<Value> = body
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|data| serde_json::from_str(data).expect("JSON event"))
                .collect();
            let last = data.last().expect("events");
            assert_eq!(last["type"], "response.completed", "{body}");
            assert_eq!(
                last["response"]["output"][0]["content"][0]["text"], REPLY_TEXT,
                "{body}"
            );
            assert_eq!(
                last["response"]["usage"]["input_tokens"], INPUT_TOKENS,
                "{body}"
            );
            let names: Vec<&str> = body
                .lines()
                .filter_map(|line| line.strip_prefix("event: "))
                .collect();
            assert_eq!(names.len(), data.len(), "{body}");
            assert!(names.iter().all(|name| *name == "event"), "{body}");
        } else {
            let reply: Value = serde_json::from_str(&body).expect("JSON reply");
            assert_eq!(reply["object"], "response", "{body}");
            assert_eq!(
                reply["output"][0]["content"][0]["text"], REPLY_TEXT,
                "{body}"
            );
        }
    }
    let entries = log_entries(&setup.gateway, "/v1/responses", 2).await;
    assert_eq!(entries.len(), 2, "{entries:?}");
    for entry in &entries {
        assert_eq!(entry["gen_ai.request.model"], RESPONSES_MODEL, "{entry}");
        assert_eq!(entry["gen_ai.usage.input_tokens"], INPUT_TOKENS, "{entry}");
        assert_eq!(
            entry["gen_ai.usage.output_tokens"], OUTPUT_TOKENS,
            "{entry}"
        );
        let expected = (INPUT_TOKENS + 2 * OUTPUT_TOKENS) as f64 / 1e6;
        assert_cost(cost(entry), expected, "a translated Responses API request");
    }
}

/// Image generation (JSON) and edits (a multipart upload) reach the server with the same body,
/// the upload byte for byte. agentgateway reads the model from the JSON body or the multipart
/// `model` field, which the server check sees, and prices the token usage the reply reports
/// (as `gpt-image-1` reports it): input tokens, text and image together, at the input rate, and
/// image output tokens at the output rate. There is no per-image price.
#[tokio::test(flavor = "multi_thread")]
async fn image_requests_pass_through_unchanged_and_are_priced_by_reported_tokens() {
    let setup = Setup::start().await;
    let generation = json!({
        "model": IMAGE_MODEL, "prompt": "A cat", "size": "1024x1024", "quality": "high",
    });
    let (status, body) = send(setup.post("/v1/images/generations").json(&generation)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let received = &setup.media.requests()[0];
    assert_eq!(received.path, "/v1/images/generations");
    assert_eq!(received.json(), Some(generation));
    assert_eq!(
        setup.checked_model(1, "/v1/images/generations").as_deref(),
        Some(IMAGE_MODEL)
    );

    // The file before the model, as the OpenAI Node SDK writes an object's fields in order.
    let edit = multipart(&[
        Part::File(
            "image",
            "cat.png",
            "image/png",
            b"\x89PNG\r\n\x1a\nnot really a png",
        ),
        Part::Field("prompt", "Add a hat"),
        Part::Field("model", IMAGE_MODEL),
    ]);
    let (status, body) = send(
        setup
            .post("/v1/images/edits")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(edit.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let received = &setup.media.requests()[1];
    assert_eq!(received.path, "/v1/images/edits");
    assert!(
        received.body == edit.as_slice(),
        "the upload changed on the way"
    );
    assert_eq!(
        received.header("content-type"),
        Some(format!("multipart/form-data; boundary={BOUNDARY}").as_str()),
        "the boundary changed on the way"
    );
    assert_eq!(
        setup.checked_model(2, "/v1/images/edits").as_deref(),
        Some(IMAGE_MODEL)
    );

    let input = IMAGE_INPUT_TEXT_TOKENS + IMAGE_INPUT_IMAGE_TOKENS;
    let records = wait_for_otlp_records(&setup.otlp, 2).await;
    for path in ["/v1/images/generations", "/v1/images/edits"] {
        let exported = records
            .iter()
            .find(|r| string_attribute(r, "url.path") == Some(path))
            .expect("image export");
        assert_eq!(
            string_attribute(exported, "gen_ai.provider.name"),
            Some("custom")
        );
        let entry = &log_entries(&setup.gateway, path, 1).await[0];
        assert_eq!(
            entry["gen_ai.operation.name"], "image_generation",
            "{entry}"
        );
        assert_eq!(entry["gen_ai.request.model"], IMAGE_MODEL, "{entry}");
        assert_eq!(entry["gen_ai.usage.input_tokens"], input, "{entry}");
        assert_eq!(
            entry["gen_ai.usage.output_tokens"], IMAGE_OUTPUT_TOKENS,
            "{entry}"
        );
        let expected = (input * 5 + IMAGE_OUTPUT_TOKENS * 40) as f64 / 1e6;
        assert_cost(cost(entry), expected, path);
    }
}

/// Speech and transcription reach the server with the same body, the transcription upload byte
/// for byte, and the server check sees the model of each, from the JSON body or the multipart
/// `model` field. A speech reply is audio with no usage, so agentgateway reports a cost of zero
/// even for a priced model: it cannot price speech, whose real price is per input character or
/// per audio token. A transcription reply that reports its length (`usage.type: duration`, as
/// `whisper-1` does) is priced per minute of audio (`perAudioMinute`); for a model priced by
/// tokens but with no minute rate it is reported with a cost of zero, not without a cost.
#[tokio::test(flavor = "multi_thread")]
async fn speech_is_not_priced_and_transcription_is_priced_by_audio_length() {
    let setup = Setup::start().await;
    let speech = json!({"model": SPEECH_MODEL, "input": "Hello there", "voice": "alloy"});
    let response = setup
        .post("/v1/audio/speech")
        .json(&speech)
        .send()
        .await
        .expect("the gateway answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.bytes().await.expect("audio").as_ref(),
        SPEECH_AUDIO,
        "the audio changed on the way"
    );
    let received = &setup.media.requests()[0];
    assert_eq!(received.path, "/v1/audio/speech");
    assert_eq!(received.json(), Some(speech));
    assert_eq!(
        setup.checked_model(1, "/v1/audio/speech").as_deref(),
        Some(SPEECH_MODEL)
    );

    let upload = multipart(&[
        Part::File(
            "file",
            "hello.wav",
            "audio/wav",
            b"RIFF\x24\x00\x00\x00WAVEnot really audio",
        ),
        Part::Field("model", TRANSCRIPTION_MODEL),
    ]);
    let (status, body) = send(
        setup
            .post("/v1/audio/transcriptions")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(upload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let received = &setup.media.requests()[1];
    assert_eq!(received.path, "/v1/audio/transcriptions");
    assert!(
        received.body == upload.as_slice(),
        "the upload changed on the way"
    );
    assert_eq!(
        received.header("content-type"),
        Some(format!("multipart/form-data; boundary={BOUNDARY}").as_str()),
        "the boundary changed on the way"
    );
    assert_eq!(
        setup
            .checked_model(2, "/v1/audio/transcriptions")
            .as_deref(),
        Some(TRANSCRIPTION_MODEL)
    );

    let entry = &log_entries(&setup.gateway, "/v1/audio/speech", 1).await[0];
    assert_eq!(entry["gen_ai.operation.name"], "speech", "{entry}");
    assert_eq!(entry["gen_ai.request.model"], SPEECH_MODEL, "{entry}");
    for usage in [
        "gen_ai.usage.input_tokens",
        "gen_ai.usage.output_tokens",
        "gen_ai.usage.audio_seconds",
    ] {
        assert!(
            entry.get(usage).is_none(),
            "speech reports no usage: {entry}"
        );
    }
    assert_eq!(cost(entry), 0.0, "speech is not priced: {entry}");

    let entry = &log_entries(&setup.gateway, "/v1/audio/transcriptions", 1).await[0];
    assert_eq!(entry["gen_ai.operation.name"], "transcription", "{entry}");
    assert_eq!(
        entry["gen_ai.request.model"], TRANSCRIPTION_MODEL,
        "{entry}"
    );
    assert_eq!(
        entry["gen_ai.usage.audio_seconds"].as_f64(),
        Some(TRANSCRIPTION_SECONDS as f64),
        "{entry}"
    );
    let expected = TRANSCRIPTION_SECONDS as f64 / 60.0 * 0.006;
    assert_cost(cost(entry), expected, "a transcription");

    // The same reply for a model priced by tokens but with no per-minute rate is reported with
    // its audio seconds and a cost of zero, not without a cost, so no report shows that the
    // model lacks the rate a transcription needs.
    let upload = multipart(&[
        Part::File("file", "hello.wav", "audio/wav", b"RIFFnot really audio"),
        Part::Field("model", TRANSCRIPTION_TOKEN_MODEL),
    ]);
    let (status, body) = send(
        setup
            .post("/v1/audio/transcriptions")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(upload),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entry = &log_entries(&setup.gateway, "/v1/audio/transcriptions", 2).await[1];
    assert_eq!(
        entry["gen_ai.request.model"], TRANSCRIPTION_TOKEN_MODEL,
        "{entry}"
    );
    assert_eq!(
        entry["gen_ai.usage.audio_seconds"].as_f64(),
        Some(TRANSCRIPTION_SECONDS as f64),
        "{entry}"
    );
    assert_eq!(cost(entry), 0.0, "no minute rate, cost zero: {entry}");
    let records = wait_for_otlp_records(&setup.otlp, 3).await;
    for model in [TRANSCRIPTION_MODEL, TRANSCRIPTION_TOKEN_MODEL] {
        let exported = records
            .iter()
            .find(|r| string_attribute(r, "gen_ai.request.model") == Some(model))
            .expect("transcription export");
        assert_eq!(
            string_attribute(exported, "gen_ai.provider.name"),
            Some("custom")
        );
    }
}

/// A realtime session: the WebSocket upgrade passes through to the server with the model in the
/// query string, which agentgateway reads for its log record. agentgateway v1.8.1 keeps only the
/// last `response.done` event's usage, so of a session with two responses only the second is
/// counted and priced, and it writes the session's one record only when the connection closes.
/// The server check sees no model: `llm.requestModel` is not set for a realtime request.
#[tokio::test(flavor = "multi_thread")]
async fn realtime_keeps_only_the_last_responses_usage_and_logs_when_the_session_ends() {
    let setup = Setup::start().await;
    let url = setup
        .gateway
        .url(&format!("/v1/realtime?model={REALTIME_MODEL}"))
        .replacen("http://", "ws://", 1);
    let (mut socket, response) = tokio::time::timeout(
        Duration::from_secs(30),
        tokio_tungstenite::connect_async(url),
    )
    .await
    .expect("the upgrade is answered in time")
    .expect("the gateway upgrades the connection");
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        setup.realtime.targets(),
        [format!("/v1/realtime?model={REALTIME_MODEL}")]
    );
    assert_eq!(setup.checked_model(1, "/v1/realtime"), None);

    socket
        .send(Message::text(
            json!({"type": "response.create"}).to_string(),
        ))
        .await
        .expect("send");
    for (input, _) in REALTIME_RESPONSES {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("an event in time")
            .expect("the connection is open")
            .expect("a message");
        let event: Value = serde_json::from_str(message.to_text().expect("text")).expect("JSON");
        assert_eq!(event["type"], "response.done", "{event}");
        assert_eq!(event["response"]["usage"]["input_tokens"], input, "{event}");
    }

    // Both responses are done, but the session is still open: no record yet. The other
    // requests' records arrive within a moment (see the other tests); this waits a little longer.
    tokio::time::sleep(Duration::from_secs(3)).await;
    // One read of the log: an empty result only means "no record yet" if this read worked.
    let log = setup.gateway.logs_now().await;
    assert!(
        log.contains("loaded config from"),
        "the gateway's log could not be read: {log}"
    );
    // Each line is a timestamp Docker added, then one JSON object; request records have
    // `"scope": "request"`.
    let open: Vec<Value> = log
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(_, entry)| entry))
        .filter_map(|entry| serde_json::from_str::<Value>(entry).ok())
        .filter(|entry| entry["scope"] == "request")
        .filter(|entry| {
            entry["http.path"]
                .as_str()
                .is_some_and(|path| path.starts_with("/v1/realtime"))
        })
        .collect();
    assert!(
        open.is_empty(),
        "a record before the session ended: {open:?}"
    );

    // Close the session, reading until the closing handshake is done, so the connection ends.
    socket.close(None).await.expect("close");
    while let Ok(Some(Ok(_))) = tokio::time::timeout(Duration::from_secs(10), socket.next()).await {
    }
    drop(socket);
    let entry = &log_entries(&setup.gateway, "/v1/realtime", 1).await[0];
    let (input, output) = REALTIME_RESPONSES[1];
    assert_eq!(entry["http.status"], 101, "{entry}");
    assert_eq!(entry["gen_ai.operation.name"], "realtime", "{entry}");
    assert_eq!(entry["gen_ai.request.model"], REALTIME_MODEL, "{entry}");
    assert_eq!(
        entry["gen_ai.usage.input_tokens"], input,
        "only the last response: {entry}"
    );
    assert_eq!(
        entry["gen_ai.usage.output_tokens"], output,
        "only the last response: {entry}"
    );
    assert_cost(
        cost(entry),
        (input + 2 * output) as f64 / 1e6,
        "a realtime session",
    );
    // One record for the whole session.
    assert_eq!(wait_for_access_log(&setup.gateway, 1).await.len(), 1);
}

/// An upload may put the model after binary data beyond the default 8 KiB body limit.
/// Only multipart requests should send their bodies to the gateway check.
#[tokio::test(flavor = "multi_thread")]
async fn gateway_check_receives_only_multipart_bodies_in_full() {
    let checks = ExtAuthzServer::start().await.expect("start checks");
    let media = MediaServer::start().await.expect("start media server");
    let gateway = Gateway::start(json!({
        "frontendPolicies": {"http":{"maxBufferSize":16777216}},
        "gateways": {"default": {"port": LISTENER_PORT, "extAuthz": {"conditional": [
            {
                "condition": "request.headers['content-type'].startsWith('multipart/form-data')",
                "host": checks.address_from_gateway(),
                "protocol": {"grpc": {}},
                "includeRequestBody": {"maxRequestBytes": 16777216, "packAsBytes": true, "allowPartialMessage": false}
            },
            {"host": checks.address_from_gateway(), "protocol": {"grpc": {}}}
        ]}}},
        "routes": [{"name": "media", "backends": [{"host": media.address_from_gateway()}]}]
    })).await.expect("start gateway");
    let upload = multipart(&[
        Part::File(
            "file",
            "sample.wav",
            "audio/wav",
            &vec![0xff; 5 * 1024 * 1024],
        ),
        Part::Field("model", TRANSCRIPTION_MODEL),
    ]);
    let (status, _) = send(
        gateway
            .client()
            .post(gateway.url("/v1/audio/transcriptions"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(upload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let response = gateway
        .client()
        .post(gateway.url("/v1/audio/speech"))
        .json(&json!({"model": SPEECH_MODEL, "input":"hello"}))
        .send()
        .await
        .expect("speech");
    assert_eq!(response.status(), StatusCode::OK);
    let records = checks.checks();
    assert_eq!(records.len(), 2);
    for (record, expected) in records.iter().zip([upload.as_slice(), &[]]) {
        let http = record
            .attributes
            .as_ref()
            .and_then(|a| a.request.as_ref())
            .and_then(|r| r.http.as_ref())
            .expect("HTTP check");
        assert!(http.raw_body == expected);
        assert!(http.body.is_empty());
    }
    assert!(media.requests()[0].body == upload.as_slice());
}
