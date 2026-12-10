//! Measures how long one access check takes, against the example schema and policies.
//!
//! Run with `cargo run --release -p cedar-pdp --example latency`. It reports the median and 99th
//! percentile for three cases: the policy decision alone (mapping plus Cedar evaluation), a
//! single evaluation through the HTTP router in-process (adds JSON parsing and serialising, but
//! no network), and a batch of 50 models through the router.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use cedar_pdp::authzen::{EvaluationRequest, Metadata};
use cedar_pdp::http::{AppState, router};
use cedar_pdp::policy::PolicyStore;
use serde_json::{Value, json};
use tower::ServiceExt;

const WARMUP: usize = 2_000;
const SAMPLES: usize = 20_000;
const BATCH_SAMPLES: usize = 2_000;
const BATCH_SIZE: usize = 50;

fn main() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let store = PolicyStore::load(
        &fixtures.join("schema.cedarschema"),
        &fixtures.join("policies"),
    )
    .expect("fixtures load");
    let single = json!({
        "subject": {"type": "user", "id": "https://idp.example|alice",
                    "properties": {"team": "ml-platform", "organization": "acme",
                                   "roles": ["researcher"]}},
        "action": {"name": "infer"},
        "resource": {"type": "model", "id": "llama-kserve",
                     "properties": {"group": "kserve", "server": "kserve-a"}}
    });

    let request: EvaluationRequest = serde_json::from_value(single.clone()).expect("request");
    assert!(store.decide(request.view()).decision);
    let decide = measure(SAMPLES, || {
        std::hint::black_box(store.decide(std::hint::black_box(request.view())));
    });
    report("decision only (mapping + Cedar)", &decide);

    let metadata = Metadata::new("https://pdp.example.com").expect("URL");
    let app = router(Arc::new(AppState::new(store, metadata)));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");

    let single_body = single.to_string();
    let http_single = measure(SAMPLES, || {
        runtime.block_on(call(&app, "/access/v1/evaluation", &single_body));
    });
    report("single evaluation via router", &http_single);

    let evaluations: Vec<Value> = (0..BATCH_SIZE)
        .map(|i| {
            let (id, group) = if i % 2 == 0 {
                (format!("general-{i}"), "general")
            } else {
                (format!("premium-{i}"), "premium")
            };
            json!({"resource": {"type": "model", "id": id, "properties": {"group": group}}})
        })
        .collect();
    let batch_body = json!({
        "subject": single["subject"],
        "action": {"name": "list"},
        "evaluations": evaluations
    })
    .to_string();
    let http_batch = measure(BATCH_SAMPLES, || {
        runtime.block_on(call(&app, "/access/v1/evaluations", &batch_body));
    });
    report(&format!("batch of {BATCH_SIZE} via router"), &http_batch);
}

async fn call(app: &Router, path: &str, body: &str) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("infallible");
    assert_eq!(response.status(), StatusCode::OK);
    std::hint::black_box(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body"),
    );
}

fn measure(samples: usize, mut f: impl FnMut()) -> Vec<Duration> {
    for _ in 0..WARMUP.min(samples) {
        f();
    }
    let mut times = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        f();
        times.push(start.elapsed());
    }
    times.sort_unstable();
    times
}

fn report(name: &str, sorted: &[Duration]) {
    let at = |fraction: f64| {
        let index = ((sorted.len() as f64 - 1.0) * fraction).round() as usize;
        sorted[index].as_secs_f64() * 1e6
    };
    println!(
        "{name}: median {:.1} µs, p99 {:.1} µs ({} samples)",
        at(0.5),
        at(0.99),
        sorted.len()
    );
}
