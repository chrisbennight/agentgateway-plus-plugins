//! The HTTP server: health, readiness, metrics, the model list, KServe's server-level paths, and
//! the routes later work fills in.
//!
//! | Path | Answer |
//! |---|---|
//! | `GET /healthz` | 200 while the process runs (liveness). |
//! | `GET /readyz` | 200 once migrations are applied, Postgres answers, and audit records can be written; 503 otherwise. |
//! | `GET /metrics` | Prometheus metrics. |
//! | `GET /v1/models`, `GET /models` | The model list, showing only the models the caller may use (see [`crate::models`]). |
//! | `GET /v2`, `GET /v2/health/live`, `GET /v2/health/ready` | KServe's server-level paths (see [`kserve_server_path`]). |
//! | `/budgets`, `/budgets/...` | Reading budgets. Not built yet: 501. |
//!
//! The routes not built yet answer 501 with a JSON error, so a deployment wired to them fails
//! visibly instead of getting an empty answer. The admin interface has a port of its own (see
//! [`crate::admin`]); nothing of it is served here.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use deadpool_postgres::Pool;

use crate::REQUEST_ID_HEADER;
use crate::audit::AuditHealth;
use crate::check::pipeline::Refusal;
use crate::metrics::Metrics;
use crate::models::{ListAnswer, ModelList};

/// How long the readiness probe waits for Postgres.
const READINESS_TIMEOUT: Duration = Duration::from_secs(1);

/// What the HTTP routes need.
#[derive(Clone)]
pub struct HttpState {
    pub metrics: Arc<Metrics>,
    pub readiness: Arc<Readiness>,
    /// The model list, set once migrations are applied and the audit log runs.
    pub models: Arc<OnceLock<ModelList>>,
}

/// Whether the service is ready to take checks.
pub struct Readiness {
    migrated: AtomicBool,
    pool: Pool,
    audit: OnceLock<Arc<AuditHealth>>,
}

impl Readiness {
    pub fn new(pool: Pool) -> Self {
        Self {
            migrated: AtomicBool::new(false),
            pool,
            audit: OnceLock::new(),
        }
    }

    /// Makes readiness also require that audit records can be written.
    pub fn watch_audit(&self, health: Arc<AuditHealth>) {
        let _ = self.audit.set(health);
    }

    /// Called once every migration is applied.
    pub fn mark_migrated(&self) {
        self.migrated.store(true, Ordering::SeqCst);
    }

    /// Whether every migration is applied and the service has started taking checks.
    pub fn is_migrated(&self) -> bool {
        self.migrated.load(Ordering::SeqCst)
    }

    /// `Ok` when migrations are applied, Postgres answers a query within a second, and audit
    /// records can be written; otherwise why not.
    pub async fn check(&self) -> Result<(), &'static str> {
        if !self.migrated.load(Ordering::SeqCst) {
            return Err("migrations are not applied yet");
        }
        let probe = async {
            let client = self.pool.get().await.ok()?;
            client.simple_query("SELECT 1").await.ok()
        };
        match tokio::time::timeout(READINESS_TIMEOUT, probe).await {
            Ok(Some(_)) => {}
            _ => return Err("Postgres does not answer"),
        }
        match self.audit.get() {
            Some(audit) => audit.check().await,
            None => Ok(()),
        }
    }
}

/// Every HTTP route.
pub fn router(state: HttpState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/readyz", get(ready))
        .route("/metrics", get(metrics))
        // The model list, served through exact-path routes on the gateway.
        // Every method, so a request that does not read the list still uses up its id.
        .route("/v1/models", any(model_list))
        .route("/models", any(model_list))
        // KServe's server-level paths, which name no model. Every method, so a request that
        // does not read them still uses up its id.
        .route("/v2", any(kserve_server_path))
        .route("/v2/health/live", any(kserve_server_path))
        .route("/v2/health/ready", any(kserve_server_path))
        // Reading budgets.
        .route("/budgets", any(not_built_yet))
        .route("/budgets/{*rest}", any(not_built_yet))
        .with_state(state)
}

async fn ready(State(state): State<HttpState>) -> (StatusCode, String) {
    match state.readiness.check().await {
        Ok(()) => (StatusCode::OK, "ready\n".to_owned()),
        Err(reason) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("not ready: {reason}\n"),
        ),
    }
}

async fn metrics(State(state): State<HttpState>) -> Response {
    match state.metrics.encode() {
        Ok(text) => (
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            text,
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn model_list(
    State(state): State<HttpState>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> Response {
    let Some(models) = state.models.get() else {
        return starting();
    };
    let request_id = headers
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok());
    let read = method == axum::http::Method::GET || method == axum::http::Method::HEAD;
    match models.list(request_id, read, SystemTime::now()).await {
        ListAnswer::Listed(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response(),
        ListAnswer::Refused(refusal) => refused(&refusal),
    }
}

/// The name this deployment gives in KServe's server metadata.
pub const KSERVE_SERVER_NAME: &str = "agentgateway-plus-plugins";

/// KServe's server-level paths, which name no model, answered here for the whole deployment, in
/// the Open Inference Protocol's format, once the gateway check of the request is found (see
/// [`ModelList::admit_server_path`](crate::models::ModelList::admit_server_path)):
///
/// - `GET /v2`: the server metadata: this deployment's name and version, and no protocol
///   extensions, because each model's servers decide which they support.
/// - `GET /v2/health/live`: `{"live": true}`: the gateway and this service answer.
/// - `GET /v2/health/ready`: `{"ready": true}` while this service is ready to check requests
///   (see [`Readiness`]), so inference requests can be admitted; otherwise 503 with
///   `{"ready": false}`. Whether one model's servers are ready is `GET
///   /v2/models/{name}/ready`, which goes to that model's server group.
///
/// Another method is refused with 405. These paths reach no model server and are not charged.
async fn kserve_server_path(
    State(state): State<HttpState>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let Some(models) = state.models.get() else {
        return starting();
    };
    let request_id = headers
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok());
    if let Some(refusal) = models
        .admit_server_path(request_id, SystemTime::now())
        .await
    {
        return refused(&refusal);
    }
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        let mut refusal = Refusal::new(
            405,
            "method_not_allowed",
            "This path is read with GET.",
            "the request does not read the path",
        );
        refusal
            .headers
            .push(("allow".to_owned(), "GET, HEAD".to_owned()));
        return refused(&refusal);
    }
    let (status, body) = match uri.path() {
        "/v2/health/live" => (StatusCode::OK, serde_json::json!({"live": true})),
        "/v2/health/ready" => match state.readiness.check().await {
            Ok(()) => (StatusCode::OK, serde_json::json!({"ready": true})),
            Err(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"ready": false}),
            ),
        },
        _ => (
            StatusCode::OK,
            serde_json::json!({
                "name": KSERVE_SERVER_NAME,
                "version": env!("CARGO_PKG_VERSION"),
                "extensions": [],
            }),
        ),
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// The header marking an answer from an instance that has not finished starting, so it has
/// read nothing and used up no request id. agentgateway's route to these paths tries another
/// instance only on such an answer (see examples/agentgateway/config.yaml).
pub const STARTING_HEADER: &str = "x-agw-plus-starting";

/// The answer of a path that needs the database before the service is ready: 503, marked with
/// [`STARTING_HEADER`].
pub(crate) fn starting() -> Response {
    let mut refusal = Refusal::failed("the service is starting");
    refusal
        .headers
        .push((STARTING_HEADER.to_owned(), "true".to_owned()));
    refused(&refusal)
}

/// A refusal as an HTTP answer: its status, JSON body, and headers.
pub(crate) fn refused(refusal: &Refusal) -> Response {
    let mut response = (
        StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
        [(header::CONTENT_TYPE, "application/json")],
        refusal.body.to_string(),
    )
        .into_response();
    for (name, value) in &refusal.headers {
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::try_from(name.as_str()),
            header::HeaderValue::try_from(value.as_str()),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

async fn not_built_yet() -> Response {
    let body = serde_json::json!({"error": {
        "type": "not_implemented",
        "message": "This part of the companion service is not built yet.",
    }});
    (
        StatusCode::NOT_IMPLEMENTED,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    /// A pool that never connects: the port is closed and nothing is tried until it is used.
    fn unreachable_pool() -> Pool {
        let config: tokio_postgres::Config =
            "postgres://nobody@127.0.0.1:1/none".parse().expect("url");
        crate::db::pool(config, 1).expect("pool")
    }

    async fn get(router: Router, path: &str) -> (StatusCode, String) {
        let response = router
            .oneshot(Request::get(path).body(Body::empty()).expect("request"))
            .await
            .expect("answer");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    fn state() -> HttpState {
        HttpState {
            metrics: Arc::new(Metrics::default()),
            readiness: Arc::new(Readiness::new(unreachable_pool())),
            models: Arc::new(OnceLock::new()),
        }
    }

    #[tokio::test]
    async fn health_metrics_and_unbuilt_routes_answer() {
        let state = state();
        assert_eq!(
            get(router(state.clone()), "/healthz").await.0,
            StatusCode::OK
        );
        let (status, body) = get(router(state.clone()), "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("companion_ready"), "{body}");
        // The model list and KServe's server-level paths need the database, set up only once
        // migrations are applied.
        for path in [
            "/v1/models",
            "/models",
            "/v2",
            "/v2/health/live",
            "/v2/health/ready",
        ] {
            let (status, body) = get(router(state.clone()), path).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert!(body.contains("check_unavailable"), "{path}: {body}");
            let response = router(state.clone())
                .oneshot(Request::get(path).body(Body::empty()).expect("request"))
                .await
                .expect("answer");
            assert_eq!(
                response
                    .headers()
                    .get(STARTING_HEADER)
                    .map(|v| v.as_bytes()),
                Some(b"true".as_slice()),
                "{path}: a starting instance marks its answer"
            );
        }
        for path in ["/budgets", "/budgets/team/blue"] {
            let (status, body) = get(router(state.clone()), path).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{path}");
            assert!(body.contains("not_implemented"), "{path}: {body}");
        }
        // The admin interface is on its own port only.
        for path in ["/admin", "/admin/users", "/api/v1/me", "/api/v1/budgets"] {
            assert_eq!(
                get(router(state.clone()), path).await.0,
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
        assert_eq!(
            get(router(state), "/elsewhere").await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn not_ready_before_migrations_or_without_postgres() {
        let state = state();
        let (status, body) = get(router(state.clone()), "/readyz").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("migrations"), "{body}");
        state.readiness.mark_migrated();
        let (status, body) = get(router(state), "/readyz").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("Postgres"), "{body}");
    }
}
