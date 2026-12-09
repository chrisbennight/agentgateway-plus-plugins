//! A fake OpenAI-compatible model server.
//!
//! Its replies come from the `mock-model-server` crate, which the examples also run: chat
//! completions, embeddings, Responses API, Anthropic messages, and model list requests get fixed
//! replies that report token usage, and any other path gets a plain success. This wrapper records
//! every request so tests can check exactly what the gateway sent upstream, and can be told to
//! fail.

use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::recording::{RecordedRequest, Recorder};
use crate::wait::Gate;
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

pub use mock_model_server::{INPUT_TOKENS, OUTPUT_TOKENS, REPLY_TEXT};

/// The only model in this server's own model list, so tests can tell its list apart from one
/// the gateway builds.
pub const LISTED_MODEL: &str = "fake-model-server-listed-model";

#[derive(Clone)]
struct ServerState {
    recorder: Recorder<RecordedRequest>,
    failure: Arc<Mutex<Failure>>,
    /// When set, every request after the first waits at this gate before it is answered.
    hold: Arc<Mutex<Option<Gate>>>,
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
            hold: Arc::default(),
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

    /// Makes every request after the first wait until `gate` opens before it is answered. Each
    /// request is still recorded as soon as it arrives.
    pub fn hold_after_first(&self, gate: Gate) {
        *self
            .state
            .hold
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(gate);
    }
}

async fn handle(
    State(state): State<ServerState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request = RecordedRequest::new(method.clone(), &uri, headers, body.clone());
    let path = request.path.clone();
    let earlier_requests = state.recorder.len();
    state.recorder.push(request);
    let hold = state
        .hold
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(gate) = hold
        && earlier_requests > 0
    {
        gate.passed().await;
    }

    if let Some(status) = state.take_failure() {
        let body = json!({"error": {"message": "The fake model server was told to fail.", "type": "server_error"}});
        return (status, Json(body)).into_response();
    }

    mock_model_server::reply(&method, &path, &body, &[LISTED_MODEL.to_owned()])
}
