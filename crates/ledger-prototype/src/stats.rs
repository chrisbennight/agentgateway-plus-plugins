//! Counters the measurements read over HTTP (`GET /stats`), and readiness (`GET /ready`).
//!
//! PROTOTYPE: the companion service will export metrics in Prometheus format instead.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use serde_json::{Value, json};

use crate::audit::Stage;
use crate::health::Health;
use crate::store::ChargeOutcome;

#[derive(Default)]
pub struct Stats {
    route_allowed: AtomicU64,
    route_refused: AtomicU64,
    backend_allowed: AtomicU64,
    backend_refused: AtomicU64,
    check_failures: AtomicU64,
    reports_received: AtomicU64,
    reports_charged: AtomicU64,
    reports_duplicate: AtomicU64,
    reports_unmatched: AtomicU64,
    reports_without_id: AtomicU64,
    reports_without_cost: AtomicU64,
    reports_rejected: AtomicU64,
    exports_failed: AtomicU64,
}

fn add(counter: &AtomicU64, amount: u64) {
    counter.fetch_add(amount, Ordering::Relaxed);
}

impl Stats {
    pub fn count_allow(&self, stage: Stage) {
        match stage {
            Stage::Route => add(&self.route_allowed, 1),
            Stage::Backend => add(&self.backend_allowed, 1),
        }
    }

    pub fn count_refusal(&self, stage: Stage) {
        match stage {
            Stage::Route => add(&self.route_refused, 1),
            Stage::Backend => add(&self.backend_refused, 1),
        }
    }

    pub fn count_check_failure(&self) {
        add(&self.check_failures, 1);
    }

    /// Counts the records of one export: how many arrived, how many lacked a request id or a
    /// cost, and how many were refused (see `charging::Parsed::rejected`).
    pub fn count_received(&self, received: u64, without_id: u64, without_cost: u64, rejected: u64) {
        add(&self.reports_received, received);
        add(&self.reports_without_id, without_id);
        add(&self.reports_without_cost, without_cost);
        add(&self.reports_rejected, rejected);
    }

    pub fn count_charged(&self, outcome: ChargeOutcome) {
        add(&self.reports_charged, outcome.charged);
        add(&self.reports_duplicate, outcome.duplicates);
        add(&self.reports_unmatched, outcome.unmatched);
    }

    pub fn count_failed_export(&self) {
        add(&self.exports_failed, 1);
    }

    pub fn snapshot(&self) -> Value {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        json!({
            "route_allowed": read(&self.route_allowed),
            "route_refused": read(&self.route_refused),
            "backend_allowed": read(&self.backend_allowed),
            "backend_refused": read(&self.backend_refused),
            "check_failures": read(&self.check_failures),
            "reports_received": read(&self.reports_received),
            "reports_charged": read(&self.reports_charged),
            "reports_duplicate": read(&self.reports_duplicate),
            "reports_unmatched": read(&self.reports_unmatched),
            "reports_without_id": read(&self.reports_without_id),
            "reports_without_cost": read(&self.reports_without_cost),
            "reports_rejected": read(&self.reports_rejected),
            "exports_failed": read(&self.exports_failed),
        })
    }
}

/// The HTTP routes serving the counters (`/stats`) and readiness (`/ready`).
pub fn router(stats: Arc<Stats>, health: Arc<Health>) -> Router {
    Router::new()
        .route("/stats", get(serve))
        .with_state(stats)
        .route("/ready", get(ready).with_state(health))
}

async fn serve(State(stats): State<Arc<Stats>>) -> Json<Value> {
    Json(stats.snapshot())
}

async fn ready(State(health): State<Arc<Health>>) -> (StatusCode, String) {
    match health.status() {
        Ok(()) => (StatusCode::OK, "ready\n".to_owned()),
        Err(reason) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("not ready: {reason}\n"),
        ),
    }
}
