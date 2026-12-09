//! The HTTP server: health, readiness, metrics, and the routes later work fills in.
//!
//! | Path | Answer |
//! |---|---|
//! | `GET /healthz` | 200 while the process runs (liveness). |
//! | `GET /readyz` | 200 once migrations are applied, Postgres answers, and audit records can be written; 503 otherwise. |
//! | `GET /metrics` | Prometheus metrics. |
//! | `/v1/models`, `/models` | The policy-filtered model list. Not built yet: 501. |
//! | `/v2`, `/v2/health/live`, `/v2/health/ready` | KServe's server-level paths. Not built yet: 501. |
//! | `/budgets`, `/budgets/...` | Reading budgets. Not built yet: 501. |
//! | `/admin`, `/admin/...` | The admin interface. Not built yet: 501. |
//!
//! The routes not built yet answer 501 with a JSON error, so a deployment wired to them fails
//! visibly instead of getting an empty answer.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use deadpool_postgres::Pool;

use crate::audit::AuditHealth;
use crate::metrics::Metrics;

/// How long the readiness probe waits for Postgres.
const READINESS_TIMEOUT: Duration = Duration::from_secs(1);

/// What the HTTP routes need.
#[derive(Clone)]
pub struct HttpState {
    pub metrics: Arc<Metrics>,
    pub readiness: Arc<Readiness>,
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
        .route("/v1/models", any(not_built_yet))
        .route("/models", any(not_built_yet))
        // KServe's server-level paths, which name no model.
        .route("/v2", any(not_built_yet))
        .route("/v2/health/live", any(not_built_yet))
        .route("/v2/health/ready", any(not_built_yet))
        // Reading budgets.
        .route("/budgets", any(not_built_yet))
        .route("/budgets/{*rest}", any(not_built_yet))
        // The admin API and web interface.
        .route("/admin", any(not_built_yet))
        .route("/admin/{*rest}", any(not_built_yet))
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
        for path in [
            "/v1/models",
            "/models",
            "/v2",
            "/v2/health/ready",
            "/budgets",
            "/budgets/team/blue",
            "/admin",
            "/admin/users",
        ] {
            let (status, body) = get(router(state.clone()), path).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{path}");
            assert!(body.contains("not_implemented"), "{path}: {body}");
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
