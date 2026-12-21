//! A trusted price source, OpenRouter's model listing, served by a fake listing in the test
//! process, with two companion instances sharing one Postgres:
//!
//! - listed prices apply automatically as new versions, only to OpenRouter routes, with the
//!   source as provenance, and at both instances;
//! - a listing that cannot be read, and a route the listing drops, are flagged with when the
//!   source last succeeded, and routes keep their last price;
//! - each due run is run by one instance only.
//!
//! No test reaches the real OpenRouter or any other outside service.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, TokenIssuer};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::admin::admin_settings;
use crate::foundations::Instance;
use crate::support::{Database, config_with};

/// What the fake listing answers, and how often it was asked.
#[derive(Default)]
struct Answer {
    status: u16,
    body: String,
    /// How long it takes to answer.
    delay: Duration,
    requests: usize,
}

/// A fake of OpenRouter's model listing, at `/api/v1/models` on a local port.
struct FakeListing {
    answer: Arc<Mutex<Answer>>,
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeListing {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeListing {
    async fn start() -> Self {
        let answer = Arc::new(Mutex::new(Answer {
            status: 200,
            body: listing(&[]).to_string(),
            ..Answer::default()
        }));
        let shared = answer.clone();
        let router = axum::Router::new().route(
            "/api/v1/models",
            axum::routing::get(move || {
                let shared = shared.clone();
                async move {
                    let (status, body, delay) = {
                        let mut answer = shared.lock().expect("lock");
                        answer.requests += 1;
                        (answer.status, answer.body.clone(), answer.delay)
                    };
                    tokio::time::sleep(delay).await;
                    (
                        axum::http::StatusCode::from_u16(status).expect("a status"),
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        body,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("address").port();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self { answer, port, task }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/api/v1/models", self.port)
    }

    fn set(&self, status: u16, body: String) {
        let mut answer = self.answer.lock().expect("lock");
        answer.status = status;
        answer.body = body;
    }

    fn set_delay(&self, delay: Duration) {
        self.answer.lock().expect("lock").delay = delay;
    }

    fn requests(&self) -> usize {
        self.answer.lock().expect("lock").requests
    }
}

/// A listing of `models`, each `(id, pricing)`, as OpenRouter writes it.
fn listing(models: &[(&str, Value)]) -> Value {
    json!({"data": models.iter().map(|(id, pricing)| json!({
        "id": id,
        "name": id,
        "description": "A model.",
        "context_length": 128000,
        "pricing": pricing,
    })).collect::<Vec<_>>()})
}

/// Prices of `prompt` and `completion` dollars per token, with a long-prompt tier and an input
/// image price the mapping does not know.
fn chat_pricing(prompt: &str, completion: &str) -> Value {
    json!({
        "prompt": prompt,
        "completion": completion,
        "input_cache_read": "0.0000003",
        "internal_reasoning": "0",
        "request": "0",
        "image": "0.001",
        "overrides": [{"min_prompt_tokens": 200000, "prompt": "0.000006"}],
    })
}

/// Two instances running the source `openrouter` against `fake` every `interval` seconds, the
/// settings' models approved, and three routes: an OpenRouter route of `model-a` listed as
/// `acme/chat`, a route of the same model from its maker under the same upstream name, and an
/// OpenRouter route of `fraud-detector` the listing does not have.
struct Setup {
    database: Database,
    issuer: TokenIssuer,
    instances: [Instance; 2],
    fake: FakeListing,
    openrouter: i64,
    direct: i64,
    unlisted: i64,
}

impl Setup {
    async fn start(interval: u64) -> Self {
        let database = Database::empty().await;
        let issuer = TokenIssuer::start().await.expect("issuer");
        let fake = FakeListing::start().await;
        let settings = || {
            config_with(
                &database.url,
                &format!(
                    "{}\n[price_sources.openrouter]\nkind = \"openrouter\"\nurl = \"{}\"\n\
                     interval_seconds = {interval}\n",
                    admin_settings(&issuer),
                    fake.url()
                ),
            )
        };
        let (first, second) = tokio::join!(
            Instance::start(settings(), &[]),
            Instance::start(settings(), &[])
        );
        let mut setup = Self {
            database,
            issuer,
            instances: [first, second],
            fake,
            openrouter: 0,
            direct: 0,
            unlisted: 0,
        };
        for model in ["model-a", "fraud-detector"] {
            let (status, shown) = setup.api(0, "GET", &format!("/models/{model}"), None).await;
            assert_eq!(status, StatusCode::OK, "{shown}");
            let (status, decided) = setup
                .api(
                    0,
                    "POST",
                    &format!("/models/{model}/approve"),
                    Some(json!({"version": shown["version"]})),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{decided}");
        }
        setup.openrouter = setup
            .route("model-a", "a-openrouter", "openrouter", "acme/chat")
            .await;
        setup.direct = setup
            .route("model-a", "a-direct", "acme", "acme/chat")
            .await;
        setup.unlisted = setup
            .route("fraud-detector", "k-openrouter", "openrouter", "acme/fraud")
            .await;
        setup
    }

    /// Adds a route; returns its id.
    async fn route(&self, model: &str, label: &str, provider: &str, upstream: &str) -> i64 {
        let (status, route) = self
            .api(
                0,
                "POST",
                &format!("/models/{model}/routes"),
                Some(json!({"server_label": label, "upstream_provider": provider,
                            "upstream_model": upstream})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{route}");
        route["id"].as_i64().expect("a route id")
    }

    /// Sends `method path` with `body` to instance `at`'s admin API as an admin.
    async fn api(
        &self,
        at: usize,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut claims = self.issuer.standard_claims("ada");
        claims["roles"] = json!(["gateway-admin"]);
        let token = self
            .issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token");
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("a method");
        let mut request = reqwest::Client::new()
            .request(
                method,
                format!(
                    "{}{}{path}",
                    self.instances[at].admin(),
                    companion::admin::API
                ),
            )
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("the admin API answers");
        let status = response.status();
        let text = response.text().await.expect("body");
        let body = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).expect("a JSON body")
        };
        (status, body)
    }

    /// The newest finished run, read at instance `at`.
    async fn last_finished(&self, at: usize) -> Option<Value> {
        let (status, runs) = self
            .api(at, "GET", "/price-source-runs?source=openrouter", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{runs}");
        runs["items"]
            .as_array()
            .expect("runs")
            .iter()
            .find(|run| run["status"] != "running")
            .cloned()
    }

    /// Waits for a run claimed after now to finish; returns it.
    async fn next_run(&self) -> Value {
        let since = self.newest().await.unwrap_or(0);
        self.run_after(since).await
    }

    /// Makes the listing answer `status` with `body`, and waits for the first run that reads
    /// it to finish; returns that run. A run under way could read either answer, so the change
    /// waits for it to end first; every run claimed after the change reads the new answer.
    async fn change(&self, status: u16, body: String) -> Value {
        // A run claimed while this waits is newer than `since`, so it is caught by the recheck.
        let started = Instant::now();
        let since = loop {
            let since = self.newest().await.unwrap_or(0);
            if self.running_count().await == 0 && self.newest().await.unwrap_or(0) == since {
                break since;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "a run is still under way after 20 seconds"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        self.fake.set(status, body);
        self.run_after(since).await
    }

    /// Waits for a run newer than run `since` to finish; returns the newest finished one.
    async fn run_after(&self, since: i64) -> Value {
        let started = Instant::now();
        loop {
            if let Some(run) = self.last_finished(1).await
                && run["id"].as_i64().unwrap_or(0) > since
            {
                return run;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "no run finished within 20 seconds"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The time `seconds` from now by the database's clock, as the API writes times.
    async fn database_time_in(&self, seconds: f64) -> String {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query_one(
                "SELECT to_char((clock_timestamp() + make_interval(secs => $1)) AT TIME ZONE 'UTC',
                                'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
                &[&seconds],
            )
            .await
            .expect("the time")
            .get(0)
    }

    /// How many runs are under way.
    async fn running_count(&self) -> i64 {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query_one(
                "SELECT count(*) FROM price_source_runs WHERE status = 'running'",
                &[],
            )
            .await
            .expect("runs")
            .get(0)
    }

    /// The id of the newest run, finished or not.
    async fn newest(&self) -> Option<i64> {
        let (status, runs) = self
            .api(
                0,
                "GET",
                "/price-source-runs?source=openrouter&limit=1",
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{runs}");
        runs["items"].as_array()?.first()?["id"].as_i64()
    }

    /// The source as the API shows it at instance `at`.
    async fn source(&self, at: usize) -> Value {
        let (status, sources) = self.api(at, "GET", "/price-sources", None).await;
        assert_eq!(status, StatusCode::OK, "{sources}");
        let items = sources["items"].as_array().expect("sources");
        assert_eq!(items.len(), 1, "{sources}");
        items[0].clone()
    }

    /// `route`'s versions at instance `at`.
    async fn versions(&self, at: usize, route: i64) -> Vec<Value> {
        let (status, prices) = self
            .api(at, "GET", &format!("/provider-routes/{route}/prices"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{prices}");
        prices["versions"].as_array().expect("versions").clone()
    }

    /// `route`'s versions at instance `at` once it holds `count` of them, waiting up to five
    /// seconds for the catalog it holds in memory to follow the database.
    async fn versions_once(&self, at: usize, route: i64, count: usize) -> Vec<Value> {
        let since = Instant::now();
        loop {
            let versions = self.versions(at, route).await;
            if versions.len() >= count {
                return versions;
            }
            assert!(
                since.elapsed() < Duration::from_secs(5),
                "instance {at} did not hold {count} versions of route {route}: {versions:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The id of `route`'s version in effect now at instance `at`, if any.
    async fn in_effect(&self, at: usize, route: i64) -> Option<i64> {
        let (status, prices) = self.api(at, "GET", "/prices?model=model-a", None).await;
        assert_eq!(status, StatusCode::OK, "{prices}");
        prices["items"]
            .as_array()
            .expect("routes")
            .iter()
            .find(|item| item["route_id"] == route)
            .and_then(|item| item["price"]["id"].as_i64())
    }

    /// Waits up to five seconds for `route`'s version `id` to be in effect at instance `at`.
    async fn wait_in_effect(&self, at: usize, route: i64, id: i64) {
        let since = Instant::now();
        while self.in_effect(at, route).await != Some(id) {
            assert!(
                since.elapsed() < Duration::from_secs(5),
                "instance {at} did not apply version {id}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// The rates of `version` as `(kind, condition, rate)`, with rates written without needless
/// zeros.
fn rates(version: &Value) -> Vec<(String, String, String)> {
    let mut rates: Vec<_> = version["rates"]
        .as_array()
        .expect("rates")
        .iter()
        .map(|rate| {
            let text = rate["rate"].as_str().expect("a rate");
            let text = if text.contains('.') {
                text.trim_end_matches('0').trim_end_matches('.')
            } else {
                text
            };
            (
                rate["kind"].as_str().expect("a kind").to_owned(),
                rate["condition"].to_string(),
                text.to_owned(),
            )
        })
        .collect();
    rates.sort();
    rates
}

fn rate(kind: &str, condition: Value, rate: &str) -> (String, String, String) {
    (kind.to_owned(), condition.to_string(), rate.to_owned())
}

/// Listed prices apply automatically, only to OpenRouter routes, as versions recording the
/// source; an unchanged listing saves nothing; a changed price applies at both instances.
#[tokio::test(flavor = "multi_thread")]
async fn listed_prices_apply_automatically_and_only_to_openrouter_routes() {
    let setup = Setup::start(1).await;
    let run = setup
        .change(
            200,
            listing(&[
                ("acme/chat", chat_pricing("0.000003", "0.000015")),
                (
                    "openrouter/auto",
                    json!({"prompt": "-1", "completion": "-1"}),
                ),
            ])
            .to_string(),
        )
        .await;
    assert_eq!(run["status"], "succeeded", "{run}");
    assert_eq!(run["models_listed"], 2, "{run}");
    let changed = run["changed"].as_array().expect("changed");
    assert_eq!(changed.len(), 1, "{run}");
    assert_eq!(changed[0]["route_id"], setup.openrouter, "{run}");
    let fields: Vec<&Value> = run["not_mapped"]
        .as_array()
        .expect("not mapped")
        .iter()
        .filter(|item| item["route_id"] == setup.openrouter)
        .map(|item| &item["fields"])
        .collect();
    assert_eq!(fields, [&json!(["image"])], "{run}");

    // The OpenRouter route has a version set by the source, with its evidence; the maker's
    // route of the same model, under the same upstream name, has none.
    let versions = setup.versions_once(1, setup.openrouter, 1).await;
    assert_eq!(versions.len(), 1, "{versions:?}");
    let version = &versions[0];
    assert_eq!(version["id"], changed[0]["price_version_id"]);
    assert_eq!(version["set_by"], "openrouter");
    assert_eq!(version["set_by_kind"], "source");
    assert_eq!(version["approved_by"], Value::Null);
    assert_eq!(version["source"]["kind"], "provider_list");
    assert_eq!(version["source"]["url"], setup.fake.url());
    assert!(version["source"]["read_at"].is_string(), "{version}");
    let evidence = changed[0]["evidence"].as_str().expect("evidence");
    let digest: String = Sha256::digest(evidence.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(version["source"]["evidence_sha256"], digest);
    assert_eq!(
        serde_json::from_str::<Value>(evidence).expect("JSON")["pricing"],
        chat_pricing("0.000003", "0.000015")
    );
    assert_eq!(
        rates(version),
        [
            rate("cache_read", json!({}), "0.3"),
            rate("input_text", json!({"min_input_tokens": 200001}), "6"),
            rate("input_text", json!({}), "3"),
            rate("output", json!({}), "15"),
            rate("requests", json!({}), "0"),
        ]
    );
    assert!(setup.versions(0, setup.direct).await.is_empty());
    assert!(setup.versions(0, setup.unlisted).await.is_empty());

    // The change history records the source as the actor, through its scheduled job.
    let (status, changes) = setup
        .api(
            0,
            "GET",
            &format!(
                "/changes?target_kind=price_version&target_id={}",
                version["id"]
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changes}");
    let change = &changes["items"][0];
    assert_eq!(change["admin"], "openrouter", "{changes}");
    assert_eq!(change["actor_kind"], "source", "{changes}");
    assert_eq!(change["interface"], "source_job", "{changes}");

    // The same listing again changes nothing.
    let run = setup.next_run().await;
    assert_eq!(run["status"], "succeeded", "{run}");
    assert_eq!(run["changed"], json!([]), "{run}");
    assert_eq!(run["unchanged"], 1, "{run}");
    assert_eq!(setup.versions(0, setup.openrouter).await.len(), 1);

    // A price scheduled by hand for a few seconds from now is not compared before it applies;
    // once it is about to apply and differs from the listing, a run restores the listed price.
    let first = version["id"].as_i64().expect("an id");
    setup.wait_in_effect(0, setup.openrouter, first).await;
    let (status, scheduled) = setup
        .api(
            0,
            "POST",
            &format!("/provider-routes/{}/prices", setup.openrouter),
            Some(json!({
                "based_on": first,
                "effective_at": setup.database_time_in(4.0).await,
                "rates": [{"kind": "input_text", "rate": "9"}, {"kind": "output", "rate": "9"}],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{scheduled}");
    let scheduled = scheduled["id"].as_i64().expect("an id");
    let run = setup.next_run().await;
    assert_eq!(run["changed"], json!([]), "{run}");
    // Runs compare the price in effect two seconds ahead, so the listed price follows the
    // scheduled one at once.
    let since = Instant::now();
    loop {
        let current = setup.in_effect(0, setup.openrouter).await.unwrap_or(0);
        if current > scheduled {
            let restored = setup
                .versions_once(0, setup.openrouter, 3)
                .await
                .into_iter()
                .find(|version| version["id"] == current)
                .expect("the restored version");
            assert_eq!(restored["set_by"], "openrouter", "{restored}");
            assert_eq!(rates(&restored), rates(version));
            break;
        }
        assert!(
            since.elapsed() < Duration::from_secs(10),
            "the listed price was not restored"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // A new price applies as a new version, at both instances, with no review.
    let run = setup
        .change(
            200,
            listing(&[("acme/chat", chat_pricing("0.000004", "0.000015"))]).to_string(),
        )
        .await;
    assert_eq!(run["status"], "succeeded", "{run}");
    let id = run["changed"][0]["price_version_id"]
        .as_i64()
        .expect("a new version");
    for at in [0, 1] {
        setup.wait_in_effect(at, setup.openrouter, id).await;
    }
    let versions = setup.versions_once(1, setup.openrouter, 4).await;
    assert_eq!(versions.len(), 4);
    let new = versions
        .iter()
        .find(|version| version["id"] == id)
        .expect("the new version");
    assert!(
        rates(new).contains(&rate("input_text", json!({}), "4")),
        "{new}"
    );
    assert_eq!(setup.in_effect(0, setup.direct).await, None);

    // The database refuses a source's version of a route of another provider.
    let client = setup.database.pool.get().await.expect("connection");
    let refused = client
        .execute(
            "INSERT INTO price_versions (route_id, effective_at, saved_at, set_by, set_by_kind,
                                         source_kind)
             VALUES ($1, now() + interval '1 minute', now(), 'openrouter', 'source',
                     'provider_list')",
            &[&setup.direct],
        )
        .await;
    assert!(refused.is_err(), "the database refused the version");
}

/// A listing that cannot be read fails the run, and a dropped route is flagged; both show in the
/// source's health with when it last succeeded, and routes keep their last price.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_listing_or_a_dropped_route_is_flagged_and_the_last_price_kept() {
    let setup = Setup::start(1).await;
    let complete = || {
        listing(&[
            ("acme/chat", chat_pricing("0.000003", "0.000015")),
            ("acme/fraud", json!({"prompt": "0", "completion": "0"})),
        ])
        .to_string()
    };
    let run = setup.change(200, complete()).await;
    assert_eq!(run["status"], "succeeded", "{run}");
    assert_eq!(run["dropped"], json!([]), "{run}");
    let kept = setup.versions_once(0, setup.openrouter, 1).await[0]["id"]
        .as_i64()
        .expect("a version");
    setup.wait_in_effect(1, setup.openrouter, kept).await;
    setup.versions_once(1, setup.unlisted, 1).await;
    let source = setup.source(1).await;
    assert_eq!(source["standing"], "ok", "{source}");
    assert_eq!(source["routes"], 2, "{source}");
    assert!(source["last_success_at"].is_string(), "{source}");
    // While the listing is unchanged, runs keep succeeding; after a failing or dropping run
    // starts, the last success stays before it.
    let succeeded_before = |source: &Value, run: &Value| {
        let succeeded = source["last_success_at"].as_str().expect("a last success");
        let started = run["started_at"].as_str().expect("a start");
        assert!(succeeded < started, "{source} {run}");
        succeeded.to_owned()
    };

    for (status, body, error) in [
        (500, "{}".to_owned(), "the listing answered 500"),
        (
            200,
            "<html>maintenance</html>".to_owned(),
            "the listing is not JSON",
        ),
        (
            200,
            json!({"models": []}).to_string(),
            "the listing has no data array",
        ),
        (
            200,
            listing(&[
                (
                    "acme/chat",
                    json!({"prompt": "cheap", "completion": "0.00001"}),
                ),
                (
                    "acme/fraud",
                    json!({"prompt": "0.000001", "completion": "0.000001"}),
                ),
            ])
            .to_string(),
            "the listing's prices cannot be read for 1 of the source's routes (model-a \
             (acme/chat)); nothing was applied",
        ),
        (
            200,
            listing(&[(
                "acme/chat",
                json!({
                    "prompt": "0.000001",
                    "completion": "0.00001",
                    "overrides": [{"min_prompt_tokens": 200000, "prompt": "cheap"}],
                }),
            )])
            .to_string(),
            "the listing's prices cannot be read for 1 of the source's routes (model-a \
             (acme/chat)); nothing was applied",
        ),
    ] {
        let run = setup.change(status, body).await;
        assert_eq!(run["status"], "failed", "{run}");
        assert_eq!(run["error"], error, "{run}");
        let source = setup.source(0).await;
        assert_eq!(source["standing"], "failing", "{source}");
        assert_eq!(source["last_error"], error, "{source}");
        succeeded_before(&source, &run);
        assert!(source["last_failure_at"].is_string(), "{source}");
        // Nothing was applied, not even the readable price of the fraud model's route.
        assert_eq!(setup.versions(1, setup.unlisted).await.len(), 1);
        assert_eq!(setup.in_effect(1, setup.openrouter).await, Some(kept));
    }

    // The fraud model's route is served but no longer listed: flagged as dropped, and the
    // source's last success stays where it was.
    let run = setup
        .change(
            200,
            listing(&[("acme/chat", chat_pricing("0.000003", "0.000015"))]).to_string(),
        )
        .await;
    assert_eq!(run["status"], "succeeded", "{run}");
    let dropped = run["dropped"].as_array().expect("dropped");
    assert_eq!(dropped.len(), 1, "{run}");
    assert_eq!(dropped[0]["route_id"], setup.unlisted);
    assert_eq!(dropped[0]["upstream_model"], "acme/fraud");
    let source = setup.source(1).await;
    assert_eq!(source["standing"], "routes_dropped", "{source}");
    let succeeded = succeeded_before(&source, &run);
    assert_eq!(setup.versions(0, setup.unlisted).await.len(), 1);

    // The listing drops the OpenRouter route too: it is flagged and keeps its last price.
    let run = setup.change(200, listing(&[]).to_string()).await;
    assert_eq!(run["status"], "succeeded", "{run}");
    assert_eq!(
        run["dropped"].as_array().expect("dropped").len(),
        2,
        "{run}"
    );
    assert_eq!(setup.source(1).await["standing"], "routes_dropped");
    assert_eq!(setup.versions(0, setup.openrouter).await.len(), 1);
    assert_eq!(setup.in_effect(0, setup.openrouter).await, Some(kept));

    // Listed again, the source is healthy, with a new last success.
    let run = setup.change(200, complete()).await;
    assert_eq!(run["dropped"], json!([]), "{run}");
    let source = setup.source(0).await;
    assert_eq!(source["standing"], "ok", "{source}");
    assert!(
        source["last_success_at"].as_str().expect("a last success") > succeeded.as_str(),
        "{source}"
    );

    // Both instances export when the source last succeeded.
    for instance in &setup.instances {
        let metrics = reqwest::get(format!(
            "http://127.0.0.1:{}/metrics",
            instance.started.http.port()
        ))
        .await
        .expect("metrics")
        .text()
        .await
        .expect("body");
        assert!(
            metrics
                .contains("companion_price_source_last_success_timestamp{source=\"openrouter\"}"),
            "{metrics}"
        );
    }
}

/// With both instances looking for due runs every second, each due run is run once: the listing
/// is read once per run, even while a run takes longer than the interval.
#[tokio::test(flavor = "multi_thread")]
async fn each_due_run_is_run_by_one_instance() {
    let setup = Setup::start(1).await;
    setup.fake.set_delay(Duration::from_millis(1_500));
    tokio::time::sleep(Duration::from_secs(8)).await;
    setup.fake.set_delay(Duration::ZERO);
    let client = setup.database.pool.get().await.expect("connection");
    let row = client
        .query_one(
            "SELECT count(*), count(DISTINCT scheduled_for),
                    count(*) FILTER (WHERE status = 'abandoned')
             FROM price_source_runs",
            &[],
        )
        .await
        .expect("runs");
    let (runs, due_times, abandoned): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
    assert!(runs >= 3, "{runs} runs");
    assert_eq!(due_times, runs);
    assert_eq!(abandoned, 0);
    // Every request the listing answered belongs to exactly one run. Runs keep starting, so the
    // requests are counted between two counts of runs: at least every run finished before, and
    // at most every run claimed after.
    let count = async |sql: &str| -> i64 { client.query_one(sql, &[]).await.expect("runs").get(0) };
    let finished_before =
        count("SELECT count(*) FROM price_source_runs WHERE status <> 'running'").await;
    let requests = setup.fake.requests() as i64;
    let claimed_after = count("SELECT count(*) FROM price_source_runs").await;
    assert!(
        finished_before <= requests && requests <= claimed_after,
        "{finished_before} finished runs, {requests} requests, {claimed_after} runs"
    );
    // No two runs overlapped.
    let overlapping: i64 = client
        .query_one(
            "SELECT count(*) FROM price_source_runs a JOIN price_source_runs b
             ON a.id < b.id AND b.started_at < a.finished_at",
            &[],
        )
        .await
        .expect("overlaps")
        .get(0);
    assert_eq!(overlapping, 0);

    // An instance started with settings that no longer name the source retires it: it is shown
    // as inactive, and no instance runs it again.
    let _third = Instance::start(
        config_with(&setup.database.url, &admin_settings(&setup.issuer)),
        &[],
    )
    .await;
    let source = setup.source(0).await;
    assert_eq!(source["active"], false, "{source}");
    assert_eq!(source["standing"], "inactive", "{source}");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let newest = setup.newest().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(setup.newest().await, newest);
    assert_eq!(setup.running_count().await, 0);
}
