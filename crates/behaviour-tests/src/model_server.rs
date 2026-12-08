//! A fake OpenAI-compatible model server.
//!
//! Its replies come from the `mock-model-server` crate, which the examples also run: chat
//! completions, embeddings, Responses API, Anthropic messages, and model list requests get fixed
//! replies that report token usage, and any other path gets a plain success. This wrapper records
//! every request so tests can check exactly what the gateway sent upstream, and can be told to
//! fail.

use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::recording::{RecordedRequest, Recorder};
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

pub use mock_model_server::{INPUT_TOKENS, OUTPUT_TOKENS, REPLY_TEXT};

/// The only model in this server's own model list, so tests can tell its list apart from one
/// the gateway builds.
pub const LISTED_MODEL: &str = "fake-model-server-listed-model";

#[derive(Clone)]
struct ServerState {
    recorder: Recorder<RecordedRequest>,
    /// The HTTP status to fail every request with, or 0 to answer normally.
    failure_status: Arc<AtomicU16>,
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
            failure_status: Arc::new(AtomicU16::new(0)),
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
        self.state
            .failure_status
            .store(status.as_u16(), Ordering::SeqCst);
    }

    /// Makes later requests succeed again.
    pub fn recover(&self) {
        self.state.failure_status.store(0, Ordering::SeqCst);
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
    state.recorder.push(request);

    let failure = state.failure_status.load(Ordering::SeqCst);
    if failure != 0 {
        let status = StatusCode::from_u16(failure).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = json!({"error": {"message": "The fake model server was told to fail.", "type": "server_error"}});
        return (status, Json(body)).into_response();
    }

    mock_model_server::reply(&method, &path, &body, &[LISTED_MODEL.to_owned()])
}
