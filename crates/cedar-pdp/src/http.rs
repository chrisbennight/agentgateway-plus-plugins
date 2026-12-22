//! The HTTP interface: the AuthZEN evaluation endpoints, the metadata document, and a health
//! check.
//!
//! Status codes follow the AuthZEN HTTPS binding: a decision, allow or deny, is always `200`. A
//! body that is not a JSON object of the right shape is `400` with a plain-text message, and a
//! request with another content type is `415`. A request is never allowed because of an error.
//!
//! Logs record the method and route name (standard values only), status, and time taken. They
//! never contain request bodies, headers, or any other text the caller chose.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::authzen::{
    EvaluationRequest, EvaluationsRequest, EvaluationsResponse, EvaluationsSemantic,
    ExpandedRequest, Metadata, check_batch_shape, check_single_shape,
};
use crate::policy::PolicyStore;

/// Path of the single evaluation endpoint.
pub const EVALUATION_PATH: &str = "/access/v1/evaluation";
/// Path of the batch evaluation endpoint.
pub const EVALUATIONS_PATH: &str = "/access/v1/evaluations";
/// Path of the PDP metadata document.
pub const METADATA_PATH: &str = "/.well-known/authzen-configuration";
/// Path of the health check.
pub const HEALTH_PATH: &str = "/healthz";
/// Largest request body accepted unless the service is told otherwise. A tool call's question
/// carries the call's arguments, so this must be at least the largest request the gateway accepts,
/// or a permitted call would be refused for its size. The example gateway accepts 16 MiB at most;
/// the rest is room for the question around the arguments.
pub const DEFAULT_MAX_BODY_BYTES: usize = 17 * 1024 * 1024;

static REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// Everything the handlers share.
#[derive(Debug)]
pub struct AppState {
    /// The policy set in use. A reload replaces it whole; each request takes the set current
    /// when it starts and answers every question in it from that one set.
    store: RwLock<Arc<PolicyStore>>,
    pub metadata: Metadata,
    /// Largest request body accepted, in bytes.
    pub max_body_bytes: usize,
}

impl AppState {
    pub fn new(store: PolicyStore, metadata: Metadata) -> Self {
        Self {
            store: RwLock::new(Arc::new(store)),
            metadata,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    /// The policy set in use now.
    pub fn store(&self) -> Arc<PolicyStore> {
        // The lock only guards a pointer swap, which cannot leave it half written, so a panic
        // elsewhere while it was held leaves a usable value.
        Arc::clone(&self.store.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Puts a new, already validated policy set in use for every request that starts after this
    /// returns. Requests already running finish with the set they started with.
    pub fn replace_store(&self, store: PolicyStore) {
        *self.store.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(store);
    }
}

/// Builds the router for the service.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route(EVALUATION_PATH, post(evaluation))
        .route(EVALUATIONS_PATH, post(evaluations))
        .route(METADATA_PATH, get(metadata))
        .route(HEALTH_PATH, get(health))
        .layer(DefaultBodyLimit::max(state.max_body_bytes))
        .layer(middleware::from_fn_with_state(
            state.max_body_bytes,
            request_id_and_log,
        ))
        .with_state(state)
}

async fn evaluation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request: EvaluationRequest = match parse_json(&headers, &body, check_single_shape) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let decision = state.store().decide(request.view());
    log_decision(decision.decision, &decision.context);
    Json(decision).into_response()
}

async fn evaluations(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request: EvaluationsRequest = match parse_json(&headers, &body, check_batch_shape) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let store = state.store();
    match request.expand() {
        Err(message) => bad_request(message),
        Ok(ExpandedRequest::Single(request)) => {
            let decision = store.decide(request);
            log_decision(decision.decision, &decision.context);
            Json(decision).into_response()
        }
        Ok(ExpandedRequest::Batch { entries, semantic }) => {
            // Entries are evaluated one at a time, stopping as soon as the semantic allows.
            let mut evaluations = Vec::with_capacity(entries.len());
            for request in entries {
                let decision = store.decide(request);
                log_decision(decision.decision, &decision.context);
                let allowed = decision.decision;
                evaluations.push(decision);
                let stop = match semantic {
                    EvaluationsSemantic::ExecuteAll => false,
                    EvaluationsSemantic::DenyOnFirstDeny => !allowed,
                    EvaluationsSemantic::PermitOnFirstPermit => allowed,
                };
                if stop {
                    break;
                }
            }
            Json(EvaluationsResponse { evaluations }).into_response()
        }
    }
}

async fn metadata(State(state): State<Arc<AppState>>) -> Response {
    Json(&state.metadata).into_response()
}

async fn health(State(state): State<Arc<AppState>>) -> Response {
    Json(json!({"status": "ok", "policy_version": state.store().version()})).into_response()
}

/// Checks the content type and parses the body. On failure returns the error response to send.
/// `check_shape` is the endpoint's own shape rule, applied before the typed parse.
fn parse_json<T: DeserializeOwned>(
    headers: &HeaderMap,
    body: &[u8],
    check_shape: fn(&serde_json::Value) -> Result<(), String>,
) -> Result<T, Response> {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return Err(plain_text(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json".to_owned(),
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|error| {
        // The parse error goes back to the caller but is not logged, because it can quote the
        // body.
        tracing::debug!(
            line = error.line(),
            column = error.column(),
            "rejected a malformed request body"
        );
        bad_request(format!("invalid request body: {error}"))
    })?;
    // The endpoint's shape rule runs once here, so no field the specification defines as an
    // object can arrive as an array read by position or as a null read as absent.
    check_shape(&value)
        .map_err(|message| bad_request(format!("invalid request body: {message}")))?;
    serde_json::from_value(value)
        .map_err(|error| bad_request(format!("invalid request body: {error}")))
}

fn bad_request(message: String) -> Response {
    plain_text(StatusCode::BAD_REQUEST, message)
}

fn plain_text(status: StatusCode, message: String) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        message,
    )
        .into_response()
}

/// Records one decision. Only the outcome and its fixed reason are logged, never values from the
/// request, because any request field can carry text the caller chose.
fn log_decision(allowed: bool, context: &serde_json::Map<String, serde_json::Value>) {
    let reason = context
        .get("reason")
        .and_then(|reason| reason.as_str())
        .unwrap_or_default();
    tracing::debug!(decision = allowed, reason, "decision");
}

/// Copies `X-Request-ID` from the request to the response, as the specification requires, and
/// logs one line per request. The log names only this service's own routes and never the request
/// ID or any other text the caller chose.
async fn request_id_and_log(
    State(max_body_bytes): State<usize>,
    request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let method = known_method(request.method());
    let route = known_route(request.uri().path());
    let request_id: Option<HeaderValue> = request.headers().get(&REQUEST_ID).cloned();
    let size: Option<u64> = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok()?.parse().ok());
    let mut response = next.run(request).await;
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        tracing::warn!(
            limit = max_body_bytes,
            size,
            "a request is over --max-request-bytes; refusing it"
        );
    }
    let status = response.status().as_u16();
    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    if let Some(value) = request_id {
        response.headers_mut().insert(REQUEST_ID.clone(), value);
    }
    tracing::debug!(method, route, status, elapsed_us, "request");
    response
}

/// The method to log: a standard HTTP method, or `other` for an extension method the caller named.
fn known_method(method: &axum::http::Method) -> &'static str {
    use axum::http::Method;
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::HEAD => "HEAD",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        Method::PATCH => "PATCH",
        _ => "other",
    }
}

/// The route name to log for a request path: one of this service's routes, or `other`.
fn known_route(path: &str) -> &'static str {
    match path {
        "/access/v1/evaluation" => "/access/v1/evaluation",
        "/access/v1/evaluations" => "/access/v1/evaluations",
        "/.well-known/authzen-configuration" => "/.well-known/authzen-configuration",
        "/healthz" => "/healthz",
        _ => "other",
    }
}
