//! A minimal fake KServe v2 (Open Inference Protocol) server.
//!
//! It answers health, model metadata, model readiness, and inference requests, and records every
//! request so tests can check that the gateway passed the path and body through unchanged.

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::recording::{RecordedRequest, Recorder};
use crate::wait::Gate;
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

/// The value in every inference reply's only output.
pub const OUTPUT_VALUE: f64 = 0.5;

#[derive(Clone)]
struct ServerState {
    recorder: Recorder<RecordedRequest>,
    /// The HTTP status to fail every request with, or 0 to answer normally.
    failure_status: Arc<AtomicU16>,
    /// When set, every request after the first waits at this gate before it is answered.
    hold: Arc<Mutex<Option<Gate>>>,
}

/// A running fake KServe server. It stops when dropped.
pub struct KServeServer {
    port: u16,
    state: ServerState,
    _task: AbortOnDrop,
}

impl KServeServer {
    /// Starts the server on a port chosen by the operating system.
    pub async fn start() -> Result<Self> {
        let (listener, port) = bind_any_port().await?;
        let state = ServerState {
            recorder: Recorder::default(),
            failure_status: Arc::new(AtomicU16::new(0)),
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

    /// Every request received so far, oldest first.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state.recorder.all()
    }

    /// Makes every later request fail with `status`.
    pub fn fail_with(&self, status: StatusCode) {
        self.state
            .failure_status
            .store(status.as_u16(), Ordering::SeqCst);
    }

    /// Makes later requests succeed again.
    pub fn recover(&self) {
        self.state.failure_status.store(0, Ordering::SeqCst);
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
    let request = RecordedRequest::new(method.clone(), &uri, headers, body);
    let request_id = request
        .json()
        .and_then(|body| body.get("id").cloned())
        .unwrap_or(Value::Null);
    let segments: Vec<String> = request
        .path
        .trim_start_matches('/')
        .split('/')
        .map(str::to_owned)
        .collect();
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

    let failure = state.failure_status.load(Ordering::SeqCst);
    if failure != 0 {
        let status = StatusCode::from_u16(failure).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (
            status,
            Json(json!({"error": "The fake KServe server was told to fail."})),
        )
            .into_response();
    }

    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    match (method, segments.as_slice()) {
        (Method::GET, ["v2", "health", "live"]) => Json(json!({"live": true})).into_response(),
        (Method::GET, ["v2", "health", "ready"]) => Json(json!({"ready": true})).into_response(),
        (Method::GET, ["v2", "models", name, "ready"]) => {
            Json(json!({"name": name, "ready": true})).into_response()
        }
        (Method::GET, ["v2", "models", name]) => Json(json!({
            "name": name,
            "versions": ["1"],
            "platform": "fake",
            "inputs": [{"name": "input-0", "datatype": "FP32", "shape": [-1]}],
            "outputs": [{"name": "output-0", "datatype": "FP32", "shape": [1]}]
        }))
        .into_response(),
        (Method::POST, ["v2", "models", name, "infer"]) => Json(json!({
            "model_name": name,
            "id": request_id,
            "outputs": [{"name": "output-0", "datatype": "FP32", "shape": [1], "data": [OUTPUT_VALUE]}]
        }))
        .into_response(),
        _ => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "The fake KServe server has no handler for this path."})),
        )
            .into_response(),
    }
}
