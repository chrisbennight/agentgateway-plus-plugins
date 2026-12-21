//! Reconciliation of the recorded usage counts against agentgateway's request and token
//! counters, the system health view, and the list of unpriced usage.
//!
//! A fake gateway serves the token usage histogram agentgateway 1.8.1 serves, with values the
//! test sets, so the test decides exactly what the gateway counted and when it restarts. Usage
//! reports are delivered to the companion as the collector delivers them. The reconciliation is
//! also checked against the real gateway's counters in [`crate::usage_charges`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::routing::get;
use behaviour_tests::issuer::TokenIssuer;
use behaviour_tests::wait::poll_until;
use companion::charging::{CACHE_READ_ATTRIBUTE, INPUT_TOKENS_ATTRIBUTE, OUTPUT_TOKENS_ATTRIBUTE};
use companion::reconcile::ReconciliationSettings;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::admin::admin_settings;
use crate::charging::{allowed, export, id, reported};
use crate::support::{Database, config_with, wait_until_ready};

/// What the fake gateway counted: per request, its input, output and cache read tokens.
#[derive(Default)]
struct Counted {
    requests: Vec<(i64, i64, i64)>,
}

impl Counted {
    /// The metrics page agentgateway 1.8.1 serves for these requests, all of one model and route.
    fn page(&self) -> String {
        if self.requests.is_empty() {
            return "# EOF\n".to_owned();
        }
        let labels = |kind: &str| {
            format!(
                "gen_ai_token_type=\"{kind}\",gen_ai_operation_name=\"chat\",\
                 gen_ai_system=\"openai\",gen_ai_request_model=\"model-a\",\
                 gen_ai_response_model=\"model-a\",gateway=\"default\",route=\"group-a\""
            )
        };
        let mut page = String::from(
            "# HELP agentgateway_gen_ai_client_token_usage Number of tokens used per request.\n\
             # TYPE agentgateway_gen_ai_client_token_usage histogram\n",
        );
        for (kind, pick) in [("input", 0_usize), ("output", 1), ("input_cache_read", 2)] {
            let tokens: i64 = self
                .requests
                .iter()
                .map(|request| [request.0, request.1, request.2][pick])
                .sum();
            let count = self.requests.len();
            page.push_str(&format!(
                "agentgateway_gen_ai_client_token_usage_bucket{{{},le=\"+Inf\"}} {count}\n\
                 agentgateway_gen_ai_client_token_usage_sum{{{}}} {tokens}\n\
                 agentgateway_gen_ai_client_token_usage_count{{{}}} {count}\n",
                labels(kind),
                labels(kind),
                labels(kind),
            ));
        }
        page.push_str(&format!(
            "agentgateway_requests_total{{method=\"POST\",status=\"200\",route=\"default/group-a\"}} {}\n", self.requests.len()
        ));
        // agentgateway's cost counter, which the reconciliation no longer reads.
        page.push_str(
            "agentgateway_gen_ai_client_cost_usd_total{gen_ai_request_model=\"model-a\"} 99.5\n",
        );
        page.push_str("# EOF\n");
        page
    }
}

/// A fake agentgateway metrics endpoint: the page of what it counted, and how often it was read.
#[derive(Clone, Default)]
struct FakeGateway {
    counted: Arc<Mutex<Counted>>,
    reads: Arc<AtomicU64>,
}

impl FakeGateway {
    /// Serves the page, and returns its address.
    async fn start(&self) -> String {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind the fake gateway");
        let port = listener.local_addr().expect("an address").port();
        let fake = self.clone();
        let app = Router::new().route(
            "/metrics",
            get(move || {
                let fake = fake.clone();
                async move {
                    let page = fake.counted.lock().expect("lock").page();
                    fake.reads.fetch_add(1, Ordering::SeqCst);
                    page
                }
            }),
        );
        tokio::spawn(async move {
            // Serves until the test ends.
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}/metrics")
    }

    fn count(&self, input: i64, output: i64, cache_read: i64) {
        self.counted
            .lock()
            .expect("lock")
            .requests
            .push((input, output, cache_read));
    }

    /// A new process: everything counted so far is gone.
    fn restart(&self) {
        self.counted.lock().expect("lock").requests.clear();
    }

    /// Waits for the next read of the page.
    async fn next_read(&self) {
        let seen = self.reads.load(Ordering::SeqCst);
        poll_until(
            Duration::from_secs(10),
            Duration::from_millis(10),
            || async { (self.reads.load(Ordering::SeqCst) > seen).then_some(()) },
        )
        .await
        .expect("the reconciliation reads the gateway's metrics");
    }
}

/// One running companion instance, stopped when dropped.
struct Instance {
    started: companion::server::Started,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Instance {
    async fn start(settings: companion::config::Config) -> Self {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let started = companion::server::start(settings, async {
            let _ = stopped.await;
        })
        .await
        .expect("starts");
        wait_until_ready(&started).await;
        Self {
            started,
            stop: Some(stop),
        }
    }

    async fn deliver(&self, records: Vec<LogRecord>) {
        LogsServiceClient::connect(format!(
            "http://127.0.0.1:{}",
            self.started.cost_reports.port()
        ))
        .await
        .expect("connect to the usage report receiver")
        .export(export(records))
        .await
        .expect("the reports are accepted");
    }

    async fn metrics(&self) -> String {
        reqwest::get(format!(
            "http://127.0.0.1:{}/metrics",
            self.started.http.port()
        ))
        .await
        .expect("metrics answer")
        .text()
        .await
        .expect("metrics text")
    }

    async fn get(&self, token: &str, path: &str) -> (StatusCode, Value) {
        let admin = self.started.admin.expect("an admin interface");
        let response = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{}{path}", admin.port()))
            .bearer_auth(token)
            .send()
            .await
            .expect("the admin interface answers");
        let status = response.status();
        (status, response.json().await.expect("a JSON answer"))
    }
}

/// A viewer's access token, which may read the health view and unpriced usage.
fn viewer(issuer: &TokenIssuer) -> String {
    let mut claims = issuer.standard_claims("vera");
    claims["roles"] = json!(["gateway-viewer"]);
    issuer.mint(Some("at+jwt"), &claims).expect("token")
}

/// The report of request `index`: `input` tokens of which `cache_read` were cache reads, and
/// `output` tokens.
fn report(index: u32, input: i64, output: i64, cache_read: i64) -> LogRecord {
    reported(
        index,
        200,
        &[
            (INPUT_TOKENS_ATTRIBUTE, input),
            (OUTPUT_TOKENS_ATTRIBUTE, output),
            (CACHE_READ_ATTRIBUTE, cache_read),
        ],
    )
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs() as i64
}

/// The entry of the instance `id` in a health view, or null.
fn entry_of(view: &Value, id: &str) -> Value {
    view["instances"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["id"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

/// Waits until the entry of the instance `id` in the health view satisfies `done`, and returns
/// the whole view.
async fn health_until(
    instance: &Instance,
    token: &str,
    id: &str,
    what: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let found = poll_until(
        Duration::from_secs(40),
        Duration::from_millis(250),
        || async {
            let (status, body) = instance.get(token, "/api/v1/health").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            done(&entry_of(&body, id)).then_some(body)
        },
    )
    .await;
    match found {
        Some(view) => view,
        None => {
            let (_, last) = instance.get(token, "/api/v1/health").await;
            panic!("{what}; the last health view: {last:#}")
        }
    }
}

/// The differences of one counter in an instance's reconciliation.
fn difference(instance: &Value, counter: &str) -> (i64, i64) {
    let counter = &instance["reconciliation"]["counters"][counter];
    (
        counter["shortfall"].as_i64().unwrap_or(-1),
        counter["excess"].as_i64().unwrap_or(-1),
    )
}

/// A dropped report raises a shortfall of one report and its tokens, cleared once the report
/// arrives late; the same report delivered again to either instance changes nothing; a gateway
/// restart leaves out the interval it happened in, on both sides, so the usage it lost raises
/// nothing; and one report's usage recorded a second time, under another request, is an excess.
/// The health view shows both instances, each one's report delay, reconciliation and jobs.
#[tokio::test(flavor = "multi_thread")]
async fn lost_and_twice_recorded_reports_are_found_and_a_gateway_restart_is_left_out() {
    let database = Database::migrated().await;
    let issuer = TokenIssuer::start().await.expect("issuer");
    let fake = FakeGateway::default();
    let metrics_url = fake.start().await;
    let mut reconciling_settings = config_with(&database.url, &admin_settings(&issuer));
    reconciling_settings.reconciliation = Some(ReconciliationSettings {
        gateways: vec![metrics_url],
        interval_seconds: 2,
        settle_seconds: 2,
        horizon_seconds: 300,
        tolerance_reports: 0,
        tolerance_tokens: 0,
    });
    let (reconciling, other) = tokio::join!(
        Instance::start(reconciling_settings),
        Instance::start(config_with(&database.url, &admin_settings(&issuer))),
    );
    let token = viewer(&issuer);
    let mut setup = String::new();
    for index in 1..=10 {
        setup.push_str(&allowed(index, now(), Some("alice"), "NULL"));
    }
    database.execute(&setup).await;

    // Find the reconciling instance: the one whose entry has a reconciliation.
    let view = poll_until(
        Duration::from_secs(30),
        Duration::from_millis(250),
        || async {
            let (_, body) = reconciling.get(&token, "/api/v1/health").await;
            let instances = body["instances"].as_array()?;
            (instances.len() == 2
                && instances
                    .iter()
                    .any(|entry| entry["reconciliation"]["last_round_at"].is_string()))
            .then_some(body)
        },
    )
    .await
    .expect("both instances and a reconciliation round in the health view");
    let instances = view["instances"].as_array().expect("instances");
    let reconciling_id = instances
        .iter()
        .find(|entry| entry["reconciliation"].is_object())
        .expect("the reconciling instance")["id"]
        .as_str()
        .expect("an id")
        .to_owned();
    for entry in instances {
        assert_eq!(entry["up"], true, "{entry}");
        assert!(entry["version"].is_string(), "{entry}");
        if entry["id"] != reconciling_id.as_str() {
            assert_eq!(entry["reconciliation"], Value::Null, "{entry}");
        }
    }

    // Three requests counted; the second report is dropped.
    for _ in 0..3 {
        fake.count(100, 20, 30);
    }
    let mut timed = report(1, 100, 20, 30);
    // agentgateway wrote this report three seconds ago.
    timed.time_unix_nano = u64::try_from(
        (SystemTime::now() - Duration::from_secs(3))
            .duration_since(UNIX_EPOCH)
            .expect("after 1970")
            .as_nanos(),
    )
    .expect("fits");
    reconciling
        .deliver(vec![timed, report(3, 100, 20, 30)])
        .await;
    let view = health_until(
        &reconciling,
        &token,
        &reconciling_id,
        "a dropped report raises a shortfall",
        |entry| {
            difference(entry, "reports") == (1, 0)
                && difference(entry, "input_tokens") == (100, 0)
                && difference(entry, "output_tokens") == (20, 0)
                && difference(entry, "cache_read_tokens") == (30, 0)
                && entry["reconciliation"]["alert"] == true
        },
    )
    .await;
    let entry = entry_of(&view, &reconciling_id);
    assert_eq!(
        entry["reconciliation"]["counters"]["reports"]["counted"], 3,
        "{entry}"
    );
    let delay = entry["usage_reports"]["max_delay_seconds"]
        .as_f64()
        .expect("a report delay");
    assert!((3.0..60.0).contains(&delay), "{entry}");
    assert!(entry["usage_reports"]["last_charged_at"].is_string());
    let jobs = entry["jobs"].as_array().expect("jobs");
    for job in ["reload_data", "reconciliation"] {
        assert!(
            jobs.iter()
                .any(|entry| entry["name"] == job && entry["last_success_at"].is_string()),
            "{job} in {jobs:?}"
        );
    }
    assert!(view["last_charged_at"].is_string(), "{view}");
    let metrics = reconciling.metrics().await;
    for line in [
        "companion_reconciliation_shortfall{counter=\"reports\"} 1",
        "companion_reconciliation_shortfall{counter=\"input_tokens\"} 100",
        "companion_reconciliation_alert 1",
    ] {
        assert!(metrics.contains(line), "{line} in:\n{metrics}");
    }
    assert!(
        !metrics.contains("reconciliation_shortfall_dollars"),
        "{metrics}"
    );

    // The dropped report arrives late, to the other instance: everything agrees again.
    other.deliver(vec![report(2, 100, 20, 30)]).await;
    health_until(
        &reconciling,
        &token,
        &reconciling_id,
        "a late report clears the shortfall",
        |entry| {
            [
                "reports",
                "input_tokens",
                "output_tokens",
                "cache_read_tokens",
            ]
            .iter()
            .all(|counter| difference(entry, counter) == (0, 0))
                && entry["reconciliation"]["alert"] == false
        },
    )
    .await;

    // The same reports delivered again, to both instances, charge nothing more.
    reconciling
        .deliver(vec![report(1, 100, 20, 30), report(2, 100, 20, 30)])
        .await;
    other.deliver(vec![report(3, 100, 20, 30)]).await;
    let client = database.pool.get().await.expect("connection");
    let charges: i64 = client
        .query_one("SELECT count(*) FROM charges", &[])
        .await
        .expect("charges")
        .get(0);
    assert_eq!(charges, 3);

    // The gateway restarts just after a reading: the two requests it counted since then are
    // lost with the old process (the next reading never shows them), but their reports are
    // charged. The interval is left out on
    // both sides, so nothing disagrees.
    fake.next_read().await;
    // The reading's interval ends when the database's time is taken, just after the read.
    tokio::time::sleep(Duration::from_millis(200)).await;
    reconciling
        .deliver(vec![report(4, 100, 20, 30), report(5, 100, 20, 30)])
        .await;
    fake.restart();
    // After the restart: one more request, counted by the new process and charged.
    fake.next_read().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    fake.count(50, 10, 0);
    reconciling.deliver(vec![report(6, 50, 10, 0)]).await;
    let view = health_until(
        &reconciling,
        &token,
        &reconciling_id,
        "a restart is left out",
        |entry| {
            entry["reconciliation"]["intervals_not_compared"]
                .as_i64()
                .is_some_and(|skipped| skipped >= 1)
                && entry["reconciliation"]["counters"]["reports"]["recorded"]
                    .as_i64()
                    .is_some_and(|recorded| recorded >= 4)
        },
    )
    .await;
    // Give the last interval time to settle, then nothing disagrees.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let settled = health_until(
        &reconciling,
        &token,
        &reconciling_id,
        "nothing disagrees after the restart",
        |entry| {
            [
                "reports",
                "input_tokens",
                "output_tokens",
                "cache_read_tokens",
            ]
            .iter()
            .all(|counter| difference(entry, counter) == (0, 0))
                && entry["reconciliation"]["alert"] == false
        },
    )
    .await;
    let metrics = reconciling.metrics().await;
    assert!(
        metrics.contains("companion_reconciliation_intervals_not_compared_total 1"),
        "one interval left out: {metrics}\n{view:#}\n{settled:#}"
    );
    assert!(
        metrics.contains("companion_reconciliation_alerts_total 1"),
        "only the dropped report raised the alert: {metrics}"
    );

    // One report's usage recorded a second time, under a request the gateway never counted.
    reconciling.deliver(vec![report(7, 100, 20, 30)]).await;
    health_until(
        &reconciling,
        &token,
        &reconciling_id,
        "usage recorded twice is an excess",
        |entry| {
            difference(entry, "reports") == (0, 1)
                && difference(entry, "input_tokens") == (0, 100)
                && entry["reconciliation"]["alert"] == true
        },
    )
    .await;
    let metrics = reconciling.metrics().await;
    assert!(
        metrics.contains("companion_reconciliation_excess{counter=\"reports\"} 1"),
        "{metrics}"
    );
}

/// Unpriced usage is listed newest first with its reason, route and model, one page at a time,
/// filtered by reason, model, route or usage kind; a bad cursor or reason is refused.
#[tokio::test(flavor = "multi_thread")]
async fn unpriced_usage_is_listed_in_pages_with_its_reason_route_and_model() {
    let database =
        Database::migrated_with_models(&[("group-a", "model-a"), ("group-a", "model-b")]).await;
    let issuer = TokenIssuer::start().await.expect("issuer");
    let instance = Instance::start(config_with(&database.url, &admin_settings(&issuer))).await;
    let token = viewer(&issuer);
    // model-a has no route through a-primary; model-b has one without a price.
    let mut setup = String::from(
        "INSERT INTO provider_routes (model, server_label, upstream_provider, upstream_model)
         VALUES ('model-b', 'a-primary', 'custom', 'model-b');",
    );
    for index in 1..=3 {
        setup.push_str(&allowed(index, now(), Some("alice"), "NULL"));
    }
    setup.push_str(&allowed(4, now(), Some("alice"), "NULL").replace("'model-a'", "'model-b'"));
    database.execute(&setup).await;
    let route: i64 = database
        .pool
        .get()
        .await
        .expect("connection")
        .query_one(
            "SELECT id FROM provider_routes WHERE model = 'model-b'",
            &[],
        )
        .await
        .expect("route")
        .get(0);
    // One report at a time, so each is recorded at its own moment.
    for index in 1..=4 {
        instance
            .deliver(vec![reported(
                index,
                200,
                &[(INPUT_TOKENS_ATTRIBUTE, 10), (OUTPUT_TOKENS_ATTRIBUTE, 5)],
            )])
            .await;
    }

    // Eight rows: input text and output for each request, newest first.
    let mut seen = Vec::new();
    let mut path = "/api/v1/unpriced-usage?limit=3".to_owned();
    loop {
        let (status, body) = instance.get(&token, &path).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body["items"].as_array().expect("items");
        assert!(items.len() <= 3, "{body}");
        seen.extend(items.iter().cloned());
        match body["next_cursor"].as_str() {
            Some(cursor) => {
                path = format!("/api/v1/unpriced-usage?limit=3&cursor={cursor}");
            }
            None => break,
        }
    }
    assert_eq!(seen.len(), 8, "{seen:#?}");
    let order: Vec<(String, String)> = seen
        .iter()
        .map(|item| {
            (
                item["request_id"].as_str().expect("id").to_owned(),
                item["usage_kind"].as_str().expect("kind").to_owned(),
            )
        })
        .collect();
    let expected: Vec<(String, String)> = (1..=4)
        .rev()
        .flat_map(|index| {
            [
                (id(index), "output".to_owned()),
                (id(index), "input_text".to_owned()),
            ]
        })
        .collect();
    assert_eq!(order, expected);
    assert_eq!(
        seen[0],
        json!({
            "request_id": id(4),
            "recorded_at": seen[0]["recorded_at"],
            "model": "model-b",
            "server_label": "a-primary",
            "route_id": route,
            "usage_kind": "output",
            "quantity": "5",
            "reason": "no_price",
        })
    );
    assert_eq!(seen[7]["reason"], "no_route");
    assert_eq!(seen[7]["route_id"], Value::Null);
    assert_eq!(seen[7]["quantity"], "10");

    let by_route = format!("route_id={route}");
    for (query, count) in [
        ("reason=no_price", 2),
        ("reason=no_route", 6),
        ("model=model-a", 6),
        (by_route.as_str(), 2),
        ("usage_kind=input_text", 4),
        ("reason=no_rate", 0),
    ] {
        let (status, body) = instance
            .get(&token, &format!("/api/v1/unpriced-usage?{query}"))
            .await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        assert_eq!(
            body["items"].as_array().expect("items").len(),
            count,
            "{query}: {body}"
        );
        assert_eq!(body["next_cursor"], Value::Null, "{query}");
    }
    for query in [
        "reason=expensive",
        "cursor=not-a-cursor",
        "limit=0",
        "colour=red",
    ] {
        let (status, body) = instance
            .get(&token, &format!("/api/v1/unpriced-usage?{query}"))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_eq!(body["error"]["type"], "invalid", "{query}: {body}");
    }
}
