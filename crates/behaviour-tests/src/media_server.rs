//! Fake upstreams for the request types beyond chat completions and embeddings.
//!
//! [`MediaServer`] answers the OpenAI Responses API (unary and streaming), image generation and
//! edits, speech, and transcription over HTTP, with the usage each real API reports.
//! [`RealtimeServer`] answers the realtime API over WebSocket. Both record what they receive.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response as HandshakeResponse};

use crate::recording::{RecordedRequest, Recorder};
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

/// Token usage the Responses API replies report, unary and streaming alike.
pub const RESPONSES_INPUT_TOKENS: u64 = 21;
pub const RESPONSES_OUTPUT_TOKENS: u64 = 13;
/// Output tokens a streamed Responses API reply reports instead, so a test can tell the records
/// of a unary and a streamed request apart.
pub const RESPONSES_STREAM_OUTPUT_TOKENS: u64 = 14;

/// Token usage the image replies report, as `gpt-image-1` does: text and image input tokens, and
/// image output tokens.
pub const IMAGE_INPUT_TEXT_TOKENS: u64 = 40;
pub const IMAGE_INPUT_IMAGE_TOKENS: u64 = 10;
pub const IMAGE_OUTPUT_TOKENS: u64 = 4160;

/// The audio length the transcription replies report, in seconds, as `whisper-1` does
/// (`usage.type: duration`).
pub const TRANSCRIPTION_SECONDS: u64 = 90;

/// The bytes of every speech reply: an audio file, with no usage anywhere.
pub const SPEECH_AUDIO: &[u8] = &[0xff, 0xf3, 0x44, 0xc4, 0x00, 0x01, 0x02, 0x03];

/// A running fake media server. It stops when dropped.
pub struct MediaServer {
    port: u16,
    recorder: Recorder<RecordedRequest>,
    _task: AbortOnDrop,
}

impl MediaServer {
    /// Starts the server on a port chosen by the operating system.
    pub async fn start() -> Result<Self> {
        let (listener, port) = bind_any_port().await?;
        let recorder = Recorder::default();
        let app = Router::new()
            .fallback(handle)
            .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
            .with_state(recorder.clone());
        let task = tokio::spawn(async move {
            // The server only stops when the test drops it; a serve error fails the test's
            // requests, which the test reports.
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            port,
            recorder,
            _task: AbortOnDrop(task),
        })
    }

    /// The `host:port` address at which the gateway container reaches this server.
    pub fn address_from_gateway(&self) -> String {
        address_from_gateway(self.port)
    }

    /// Every request received so far, oldest first.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.recorder.all()
    }
}

async fn handle(
    State(recorder): State<Recorder<RecordedRequest>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request = RecordedRequest::new(method, &uri, headers, body);
    let path = request.path.clone();
    let streaming = request
        .json()
        .and_then(|body| body["stream"].as_bool())
        .unwrap_or(false);
    let model = request
        .json()
        .and_then(|body| body["model"].as_str().map(str::to_owned))
        .unwrap_or_default();
    recorder.push(request);

    if path.ends_with("/responses") {
        let output_tokens = if streaming {
            RESPONSES_STREAM_OUTPUT_TOKENS
        } else {
            RESPONSES_OUTPUT_TOKENS
        };
        let usage = json!({
            "input_tokens": RESPONSES_INPUT_TOKENS,
            "output_tokens": output_tokens,
            "total_tokens": RESPONSES_INPUT_TOKENS + output_tokens,
        });
        let response = json!({
            "id": "resp_fake", "object": "response", "status": "completed", "model": model,
            "output": [{"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "Hello"}]}],
            "usage": usage,
        });
        if !streaming {
            return Json(response).into_response();
        }
        let stream = responses_stream(&model, &response);
        return ([(header::CONTENT_TYPE, "text/event-stream")], stream).into_response();
    }
    if path.ends_with("/images/generations") || path.ends_with("/images/edits") {
        return Json(json!({
            "created": 1,
            "data": [{"b64_json": "aW1hZ2U="}],
            "usage": {
                "input_tokens": IMAGE_INPUT_TEXT_TOKENS + IMAGE_INPUT_IMAGE_TOKENS,
                "input_tokens_details": {
                    "text_tokens": IMAGE_INPUT_TEXT_TOKENS,
                    "image_tokens": IMAGE_INPUT_IMAGE_TOKENS,
                },
                "output_tokens": IMAGE_OUTPUT_TOKENS,
                "total_tokens": IMAGE_INPUT_TEXT_TOKENS + IMAGE_INPUT_IMAGE_TOKENS + IMAGE_OUTPUT_TOKENS,
            },
        }))
        .into_response();
    }
    if path.ends_with("/audio/speech") {
        return ([(header::CONTENT_TYPE, "audio/mpeg")], SPEECH_AUDIO).into_response();
    }
    if path.ends_with("/audio/transcriptions") {
        return Json(json!({
            "text": "Hello",
            "usage": {"type": "duration", "seconds": TRANSCRIPTION_SECONDS},
        }))
        .into_response();
    }
    Json(json!({"server": "fake media server", "path": path})).into_response()
}

/// The server-sent events of a streamed Responses API reply for `model` ending in `response`,
/// exactly as the server sends them.
fn responses_stream(model: &str, response: &Value) -> String {
    let events = [
        json!({"type": "response.created",
            "response": {"id": "resp_fake", "status": "in_progress", "model": model}}),
        json!({"type": "response.output_text.delta", "delta": "Hello"}),
        json!({"type": "response.completed", "response": response}),
    ];
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap_or("")
            )
        })
        .collect()
}

/// The server-sent events the server streams for a Responses API request for `model`, byte for
/// byte.
pub fn expected_responses_stream(model: &str) -> String {
    let response = json!({
        "id": "resp_fake", "object": "response", "status": "completed", "model": model,
        "output": [{"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "Hello"}]}],
        "usage": {
            "input_tokens": RESPONSES_INPUT_TOKENS,
            "output_tokens": RESPONSES_STREAM_OUTPUT_TOKENS,
            "total_tokens": RESPONSES_INPUT_TOKENS + RESPONSES_STREAM_OUTPUT_TOKENS,
        },
    });
    responses_stream(model, &response)
}

/// The token usage of one `response.done` event a [`RealtimeServer`] sends.
pub type RealtimeUsage = (u64, u64);

/// The usage of the two responses a [`RealtimeServer`] sends for each `response.create` event:
/// (input tokens, output tokens) of each.
pub const REALTIME_RESPONSES: [RealtimeUsage; 2] = [(5, 3), (8, 6)];

/// A fake realtime server. It accepts WebSocket connections, records the request target of each
/// handshake, and answers every `response.create` event with one `response.done` event per entry
/// of [`REALTIME_RESPONSES`], each with that usage. It stops when dropped.
pub struct RealtimeServer {
    port: u16,
    targets: Recorder<String>,
    handshake_headers: Recorder<HeaderMap>,
    _task: AbortOnDrop,
}

impl RealtimeServer {
    /// Starts the server on a port chosen by the operating system.
    pub async fn start() -> Result<Self> {
        let (listener, port) = bind_any_port().await?;
        let targets = Recorder::default();
        let recorded = targets.clone();
        let handshake_headers = Recorder::default();
        let recorded_headers = handshake_headers.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let recorded = recorded.clone();
                let recorded_headers = recorded_headers.clone();
                tokio::spawn(async move {
                    // A failed connection only fails the test's own WebSocket, which it reports.
                    let _ = serve_connection(stream, recorded, recorded_headers).await;
                });
            }
        });
        Ok(Self {
            port,
            targets,
            handshake_headers,
            _task: AbortOnDrop(task),
        })
    }

    /// Private endpoint for the companion service running alongside the test.
    pub fn local_endpoint(&self) -> String {
        format!("ws://127.0.0.1:{}/v1/realtime", self.port)
    }

    /// The `host:port` address at which the gateway container reaches this server.
    pub fn address_from_gateway(&self) -> String {
        address_from_gateway(self.port)
    }

    /// The request target (path and query) of every handshake so far, oldest first.
    pub fn targets(&self) -> Vec<String> {
        self.targets.all()
    }

    /// The request headers of every handshake so far, oldest first.
    pub fn handshake_headers(&self) -> Vec<HeaderMap> {
        self.handshake_headers.all()
    }
}

async fn serve_connection(
    stream: tokio::net::TcpStream,
    targets: Recorder<String>,
    handshake_headers: Recorder<HeaderMap>,
) -> Result<()> {
    let record = Arc::new((targets, handshake_headers));
    let callback = |request: &Request, response: HandshakeResponse| {
        record.0.push(request.uri().to_string());
        record.1.push(request.headers().clone());
        Ok(response)
    };
    let mut socket = tokio_tungstenite::accept_hdr_async(stream, callback).await?;
    while let Some(message) = socket.next().await {
        let Message::Text(text) = message? else {
            continue;
        };
        let event: Value = serde_json::from_str(&text).unwrap_or_default();
        if event["type"] != "response.create" {
            continue;
        }
        for (index, (input, output)) in REALTIME_RESPONSES.into_iter().enumerate() {
            // Each response has its own id, as separate responses of a session do.
            let done = json!({"type": "response.done", "response": {
                "id": format!("resp_realtime_{index}"), "status": "completed",
                "usage": {
                    "total_tokens": input + output,
                    "input_tokens": input,
                    "output_tokens": output,
                    "input_token_details": {"cached_tokens": 0, "text_tokens": input, "audio_tokens": 0},
                    "output_token_details": {"text_tokens": output, "audio_tokens": 0},
                },
            }});
            socket.send(Message::text(done.to_string())).await?;
        }
    }
    Ok(())
}
