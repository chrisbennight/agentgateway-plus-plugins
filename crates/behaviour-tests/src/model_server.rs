//! A fake OpenAI-compatible model server.
//!
//! It answers chat completions, embeddings, Responses API, Anthropic messages, and model list
//! requests with fixed replies that report token usage, answers any other path with a plain
//! success, and records every request so tests can check exactly what the gateway sent upstream.

use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::recording::{RecordedRequest, Recorder};
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

/// Input tokens reported in every reply.
pub const INPUT_TOKENS: u64 = 11;
/// Output tokens reported in every reply.
pub const OUTPUT_TOKENS: u64 = 7;
/// The text of every generated reply.
pub const REPLY_TEXT: &str = "Reply from the fake model server.";
/// The only model in this server's own model list, so tests can tell its list apart from one
/// the gateway builds.
pub const LISTED_MODEL: &str = "fake-model-server-listed-model";

#[derive(Clone)]
struct ServerState {
    recorder: Recorder<RecordedRequest>,
    failure: Arc<Mutex<Failure>>,
}

/// Which requests the server fails, and with what status.
#[derive(Clone, Copy, Debug, Default)]
struct Failure {
    /// The status to fail with, or `None` to answer normally.
    status: Option<StatusCode>,
    /// How many more requests fail; `None` means every request.
    remaining: Option<usize>,
}

impl ServerState {
    /// The status the current request should fail with, if any, counting it against the
    /// remaining failures.
    fn take_failure(&self) -> Option<StatusCode> {
        // Each update leaves the value whole, so a panic while holding the lock cannot leave it
        // half changed.
        let mut failure = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
        let status = failure.status?;
        match failure.remaining {
            None => Some(status),
            Some(0) => None,
            Some(left) => {
                failure.remaining = Some(left - 1);
                Some(status)
            }
        }
    }

    fn set_failure(&self, failure: Failure) {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = failure;
    }
}

/// A running fake model server. It stops when dropped.
pub struct ModelServer {
    port: u16,
    state: ServerState,
    _task: AbortOnDrop,
}

impl ModelServer {
    /// Starts the server on a port chosen by the operating system.
    pub async fn start() -> Result<Self> {
        let (listener, port) = bind_any_port().await?;
        let state = ServerState {
            recorder: Recorder::default(),
            failure: Arc::default(),
        };
        let app = Router::new().fallback(handle).with_state(state.clone());
        let task = tokio::spawn(async move {
            // The server only stops when the test drops it, so a serve error means the test's
            // requests fail and the test reports that.
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            port,
            state,
            _task: AbortOnDrop(task),
        })
    }

    /// The local port the server listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The `host:port` address at which the gateway container reaches this server.
    pub fn address_from_gateway(&self) -> String {
        address_from_gateway(self.port)
    }

    /// The base URL, including `/v1`, at which the gateway container reaches this server.
    pub fn base_url_from_gateway(&self) -> String {
        format!("http://{}/v1", self.address_from_gateway())
    }

    /// Every request received so far, oldest first.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state.recorder.all()
    }

    /// The number of requests received so far.
    pub fn request_count(&self) -> usize {
        self.state.recorder.len()
    }

    /// Makes every later request fail with `status` and an error body.
    pub fn fail_with(&self, status: StatusCode) {
        self.state.set_failure(Failure {
            status: Some(status),
            remaining: None,
        });
    }

    /// Makes the next `count` requests fail with `status` and an error body; later requests
    /// succeed.
    pub fn fail_next(&self, count: usize, status: StatusCode) {
        self.state.set_failure(Failure {
            status: Some(status),
            remaining: Some(count),
        });
    }

    /// Makes later requests succeed again.
    pub fn recover(&self) {
        self.state.set_failure(Failure::default());
    }
}

async fn handle(
    State(state): State<ServerState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request = RecordedRequest::new(method.clone(), &uri, headers, body);
    let requested_model = request
        .json()
        .and_then(|body| body.get("model").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "fake-model".to_owned());
    let path = request.path.clone();
    state.recorder.push(request);

    if let Some(status) = state.take_failure() {
        let body = json!({"error": {"message": "The fake model server was told to fail.", "type": "server_error"}});
        return (status, Json(body)).into_response();
    }

    let reply = if path.ends_with("/chat/completions") {
        chat_completion(&requested_model)
    } else if path.ends_with("/embeddings") {
        embeddings(&requested_model)
    } else if path.ends_with("/responses") {
        responses(&requested_model)
    } else if path.ends_with("/messages") {
        anthropic_message(&requested_model)
    } else if path.ends_with("/models") && method == Method::GET {
        model_list()
    } else {
        // Any other path gets a plain success, so the server can also stand in for an ordinary
        // HTTP backend.
        json!({"server": "fake model server", "path": path})
    };
    Json(reply).into_response()
}

fn chat_completion(model: &str) -> Value {
    json!({
        "id": "chatcmpl-fake",
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": REPLY_TEXT},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": INPUT_TOKENS,
            "completion_tokens": OUTPUT_TOKENS,
            "total_tokens": INPUT_TOKENS + OUTPUT_TOKENS
        }
    })
}

fn embeddings(model: &str) -> Value {
    json!({
        "object": "list",
        "data": [{"object": "embedding", "index": 0, "embedding": [0.25, 0.5, 0.75]}],
        "model": model,
        "usage": {"prompt_tokens": INPUT_TOKENS, "total_tokens": INPUT_TOKENS}
    })
}

fn responses(model: &str) -> Value {
    json!({
        "id": "resp_fake",
        "object": "response",
        "created_at": 0,
        "status": "completed",
        "model": model,
        "output": [{
            "type": "message",
            "id": "msg_fake",
            "status": "completed",
            "role": "assistant",
            "content": [{"type": "output_text", "text": REPLY_TEXT, "annotations": []}]
        }],
        "usage": {
            "input_tokens": INPUT_TOKENS,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": OUTPUT_TOKENS,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": INPUT_TOKENS + OUTPUT_TOKENS
        }
    })
}

fn anthropic_message(model: &str) -> Value {
    json!({
        "id": "msg_fake",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{"type": "text", "text": REPLY_TEXT}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": INPUT_TOKENS, "output_tokens": OUTPUT_TOKENS}
    })
}

fn model_list() -> Value {
    json!({
        "object": "list",
        "data": [{"id": LISTED_MODEL, "object": "model", "created": 0, "owned_by": "fake"}]
    })
}
