//! Charging from usage counts, end to end: the pinned agentgateway checks every request at the
//! first of two companion instances sharing one Postgres and reports each request's usage, and
//! the instances charge every request from its counts and the price of the provider route that
//! answered, in effect when the gateway check allowed it:
//!
//! - every rate kind the gateway's reports or the companion's own gateway check can count, with
//!   service tier and input-size tiers;
//! - a price change that takes effect while a request is being answered does not change what
//!   that request is charged;
//! - usage without a route, price or rate is served, recorded as unpriced and counted, and not
//!   charged when a price is added later;
//! - the same reports delivered again, to either instance, charge nothing more;
//! - images are charged at the rate for the size and quality they asked for;
//! - the reconciliation, reading the gateway's own token counters, finds a dropped report.
//!
//! The gateway's reports go to a test receiver, which stands in for the deployment's collector,
//! so the test can deliver the very same reports to each instance.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::http::Uri;
use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, TokenIssuer};
use behaviour_tests::otlp::{OtlpLogsReceiver, string_attribute};
use behaviour_tests::wait::poll_until;
use companion::MODEL_GROUP_HEADER;
use companion::charging::REQUEST_ID_ATTRIBUTE;
use companion::check::input::{
    CHECK_CONTEXT, GATEWAY_CHECK, MODEL_ENTRY, SERVER_CONTEXT, TOKEN_ENTRY, TOKEN_TYPE_ENTRY,
};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::admin::admin_settings;
use crate::support::{Database, config_with, wait_until_ready};

/// The audience of tokens for the gateway's model APIs, as [`admin_settings`] names it.
const MODEL_AUDIENCE: &str = "https://models.example";

const GROUP: &str = "group-a";
const LABEL: &str = "a-primary";

/// The token type header, read from the raw token, as the example configuration sends it.
const TOKEN_TYPE_EXPRESSION: &str =
    r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ"#;

/// The gateway check's model entry, exactly as the example configuration writes it: the model,
/// and for speech the input text, for image generation the size, quality and number of images,
/// and otherwise the service tier the body asks for.
const MODEL_ENTRY_EXPRESSION: &str = "has(request.body) ? (request.path == '/v1/audio/speech' && (jwt != null || apiKey != null) ? (size(request.body) <= 16777216 ? {'model': json(request.body).model, 'input': json(request.body).input, 'service_tier': has(json(request.body).service_tier) ? json(request.body).service_tier : null} : {'bodyTooLarge': true}) : request.path == '/v1/images/generations' && (jwt != null || apiKey != null) ? {'model': json(request.body).model, 'size': has(json(request.body).size) ? json(request.body).size : 'auto', 'quality': has(json(request.body).quality) ? json(request.body).quality : 'auto', 'n': has(json(request.body).n) ? json(request.body).n : 1, 'service_tier': has(json(request.body).service_tier) ? json(request.body).service_tier : null} : {'model': json(request.body).model, 'service_tier': has(json(request.body).service_tier) ? json(request.body).service_tier : null}) : {'bodyTooLarge': true}";

/// The model whose answer the upstream holds until the test releases it.
const HELD: &str = "held-chat";

/// Every model the tests use, each in its own provider route through [`LABEL`].
const MODELS: [&str; 10] = [
    "tier-chat",
    "size-chat",
    "messages",
    "embed",
    "painter",
    "voice",
    "whisper",
    "no-price-chat",
    "no-route-chat",
    HELD,
];

/// The multipart boundary of the transcription upload.
const BOUNDARY: &str = "agw-plus-charges-boundary";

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

    /// Delivers `records` to this instance's usage report receiver, as the collector does.
    async fn deliver(&self, records: &[LogRecord]) {
        let mut client = LogsServiceClient::connect(format!(
            "http://127.0.0.1:{}",
            self.started.cost_reports.port()
        ))
        .await
        .expect("connect to the usage report receiver");
        client
            .export(ExportLogsServiceRequest {
                resource_logs: vec![ResourceLogs {
                    scope_logs: vec![ScopeLogs {
                        log_records: records.to_vec(),
                        ..ScopeLogs::default()
                    }],
                    ..ResourceLogs::default()
                }],
            })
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
}

/// An `extAuthz` check at the companion service at `host` with `context` and the model `entry`.
fn check_policy(host: &str, context: Value, entry: &str) -> Value {
    json!({
        "host": host,
        "failureMode": "deny",
        "protocol": {"grpc": {
            "context": context,
            "metadata": {
                MODEL_ENTRY: entry,
                TOKEN_ENTRY: "{'claims': jwt}",
                TOKEN_TYPE_ENTRY: format!("{{'typ': {TOKEN_TYPE_EXPRESSION}}}"),
            },
        }},
        "policies": {"http": {"requestTimeout": "600ms"}},
    })
}

/// The gateway, two companion instances on one database, the fake upstream that reports full
/// usage and can hold the answer to [`HELD`], and the receiver of the gateway's reports.
struct Deployment {
    database: Database,
    issuer: TokenIssuer,
    instances: [Instance; 2],
    gateway: Gateway,
    reports: OtlpLogsReceiver,
    /// A permit lets one held answer go.
    gate: Arc<Semaphore>,
    _upstream: tokio::task::JoinHandle<()>,
}

impl Deployment {
    async fn start() -> Self {
        let database = Database::migrated_with_models(&MODELS.map(|model| (GROUP, model))).await;
        let issuer = TokenIssuer::start().await.expect("issuer");
        let settings = || config_with(&database.url, &admin_settings(&issuer));
        let (first, second) =
            tokio::join!(Instance::start(settings()), Instance::start(settings()));

        let gate = Arc::new(Semaphore::new(0));
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0))
            .await
            .expect("bind the fake upstream");
        let upstream_port = listener.local_addr().expect("an address").port();
        let held = gate.clone();
        let app = Router::new().fallback(move |uri: Uri, body: Bytes| {
            let held = held.clone();
            async move {
                if String::from_utf8_lossy(&body).contains(HELD) {
                    // A closed gate would end the test anyway; the answer then goes at once.
                    if let Ok(permit) = held.acquire().await {
                        permit.forget();
                    }
                }
                behaviour_tests::usage_server::answer(uri, body).await
            }
        });
        let upstream = tokio::spawn(async move {
            // Serves until the test ends; a serve error fails the test's requests.
            let _ = axum::serve(listener, app).await;
        });

        let reports = OtlpLogsReceiver::start().await.expect("report receiver");
        let host = address_from_gateway(first.started.checks.port());
        let gateway_check =
            |entry: &str| check_policy(&host, json!({CHECK_CONTEXT: GATEWAY_CHECK}), entry);
        // As in the example configuration: a multipart upload reaches the check as bytes, and
        // the companion service reads the model from it.
        let mut upload_check = gateway_check("{'model': null}");
        upload_check["condition"] = json!(
            "request.path == '/v1/audio/transcriptions' && 'content-type' in request.headers \
             && request.headers['content-type'].matches('(?i)^multipart/form-data[[:space:]]*;')"
        );
        upload_check["includeRequestBody"] = json!({
            "maxRequestBytes": 16_777_216,
            "packAsBytes": true,
            "allowPartialMessage": false,
        });
        let gateway = Gateway::start(json!({
            "frontendPolicies": {
                "http": {"maxBufferSize": 16_777_216},
                "accessLog": {
                    "add": {
                        REQUEST_ID_ATTRIBUTE: "request.headers[\"x-agw-plus-request-id\"]",
                        "agw_plus.llm.input_text_tokens": "llm.inputTextTokens",
                        "agw_plus.llm.input_image_tokens": "llm.inputImageTokens",
                        "agw_plus.llm.service_tier": "llm.serviceTier",
                    },
                    "otlp": {"host": address_from_gateway(reports.port()), "protocol": "grpc"},
                },
            },
            "gateways": {"default": {
                "port": LISTENER_PORT,
                "jwtAuth": {
                    "mode": "strict",
                    "issuer": issuer.issuer(),
                    "audiences": [MODEL_AUDIENCE],
                    "jwks": {"url": issuer.jwks_url_from_gateway()},
                },
                "extAuthz": {"conditional": [
                    upload_check,
                    gateway_check(MODEL_ENTRY_EXPRESSION),
                ]},
            }},
            "routes": [{
                "name": GROUP,
                "matches": [{
                    "path": {"pathPrefix": "/v1/"},
                    "headers": [{"name": MODEL_GROUP_HEADER, "value": {"exact": GROUP}}],
                }],
                "policies": {"ai": {"routes": {
                    "/v1/chat/completions": "completions",
                    "/v1/messages": "messages",
                    "/v1/embeddings": "embeddings",
                    "/v1/images/generations": "detect",
                    "/v1/audio/speech": "detect",
                    "/v1/audio/transcriptions": "detect",
                }}},
                "backends": [{"ai": {"groups": [{"providers": [{
                    "name": LABEL,
                    "provider": {"custom": {"formats": [
                        {"type": "completions"}, {"type": "messages"}, {"type": "embeddings"},
                    ]}},
                    "hostOverride": address_from_gateway(upstream_port),
                    "policies": {"extAuthz": check_policy(
                        &host,
                        json!({SERVER_CONTEXT: LABEL}),
                        "{'model': llm.requestModel}",
                    )},
                }]}]}}],
            }],
        }))
        .await
        .expect("gateway");
        Self {
            database,
            issuer,
            instances: [first, second],
            gateway,
            reports,
            gate,
            _upstream: upstream,
        }
    }

    fn caller(&self) -> String {
        let mut claims = self.issuer.standard_claims("alice");
        claims["aud"] = json!(MODEL_AUDIENCE);
        self.issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token")
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.gateway
            .client()
            .post(self.gateway.url(path))
            .bearer_auth(self.caller())
    }

    fn chat(&self, model: &str, extra: Value) -> reqwest::RequestBuilder {
        let mut body = json!({"model": model, "messages": [{"role": "user", "content": "Hi"}]});
        if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            body.extend(extra.clone());
        }
        self.post("/v1/chat/completions").json(&body)
    }

    /// Waits for `count` reports, and a moment more for any extra one, and returns them all.
    async fn records(&self, count: usize) -> Vec<LogRecord> {
        poll_until(
            Duration::from_secs(20),
            Duration::from_millis(200),
            || async { (self.reports.records().len() >= count).then_some(()) },
        )
        .await
        .unwrap_or_else(|| panic!("fewer than {count} reports: {:?}", self.reports.records()));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let records = self.reports.records();
        assert_eq!(records.len(), count, "one report per request: {records:?}");
        records
    }

    /// Waits for `count` reports and returns them by the model each request asked for.
    async fn reports(&self, count: usize) -> BTreeMap<String, LogRecord> {
        self.records(count)
            .await
            .into_iter()
            .map(|record| {
                let model = string_attribute(&record, "gen_ai.request.model")
                    .expect("every report names its model")
                    .to_owned();
                (model, record)
            })
            .collect()
    }

    /// Each charge: its cost, price version, and priced parts with quantity and amount.
    async fn charges(&self) -> BTreeMap<String, (i64, Option<i64>)> {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query(
                "SELECT a.model, c.cost_nanos, c.price_version_id
                 FROM charges c JOIN audit_log a
                   ON a.request_id = c.request_id AND a.point = 'gateway'",
                &[],
            )
            .await
            .expect("charges")
            .iter()
            .map(|row| (row.get(0), (row.get(1), row.get(2))))
            .collect()
    }

    /// Each unpriced usage: model, usage kind, quantity and reason.
    async fn unpriced(&self) -> Vec<(String, String, String, String)> {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query(
                "SELECT model, usage_kind, quantity::text, reason FROM unpriced_usage
                 ORDER BY 1, 2",
                &[],
            )
            .await
            .expect("unpriced usage")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect()
    }
}

/// Seconds since 1970, now.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs() as i64
}

/// A transcription upload for `model`.
fn transcription_upload(model: &str) -> Vec<u8> {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
         Content-Type: audio/wav\r\n\r\nRIFFnot really audio\r\n\
         --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n\
         --{BOUNDARY}--\r\n"
    )
    .into_bytes()
}

/// Every rate kind, with service tier and input-size tiers, is charged from the counts the
/// gateway reports and those the companion's gateway check reads; usage without a route, price
/// or rate is served and recorded as unpriced; the same reports delivered again to either
/// instance, after a price for the unpriced model is added, change nothing.
#[tokio::test(flavor = "multi_thread")]
async fn requests_are_charged_from_their_counts_once_and_unpriced_usage_never_refuses() {
    let deployment = Deployment::start().await;
    let database = &deployment.database;
    let since = now() - 86_400;
    let rate = |kind: &'static str, value: &'static str| (kind, json!({}), value);
    // The upstream reports 1,000 input tokens (300 cache reads, 7 audio) and 200 output
    // tokens (50 reasoning, 9 audio) for every chat.
    let tier_version = database
        .price(
            "tier-chat",
            LABEL,
            since,
            &[
                rate("input_text", "1"),
                ("input_text", json!({"service_tier": "priority"}), "2"),
                rate("cache_read", "0.5"),
                rate("input_audio", "10"),
                rate("output", "4"),
                rate("reasoning", "8"),
                rate("output_audio", "20"),
            ],
        )
        .await;
    // No reasoning rate: reasoning tokens are charged as output. No cache read or audio rates.
    database
        .price(
            "size-chat",
            LABEL,
            since,
            &[
                rate("input_text", "1"),
                ("input_text", json!({"min_input_tokens": 1000}), "3"),
                rate("output", "4"),
            ],
        )
        .await;
    // 200 input tokens: 100 uncached, 40 cache writes, 60 cache reads; 20 output tokens.
    database
        .price(
            "messages",
            LABEL,
            since,
            &[
                rate("input_text", "1"),
                rate("cache_write", "2"),
                rate("cache_read", "0.5"),
                rate("output", "4"),
            ],
        )
        .await;
    // 8 input tokens, and a rate per request.
    database
        .price(
            "embed",
            LABEL,
            since,
            &[rate("input_text", "1"), rate("requests", "0.001")],
        )
        .await;
    // Two images; 50 input tokens (10 image), 4,160 output tokens.
    database
        .price(
            "painter",
            LABEL,
            since,
            &[
                rate("images", "0.04"),
                rate("input_text", "5"),
                rate("input_image", "10"),
                rate("output", "40"),
            ],
        )
        .await;
    database
        .price("voice", LABEL, since, &[rate("characters", "0.000015")])
        .await;
    // 90 seconds of audio.
    database
        .price("whisper", LABEL, since, &[rate("audio_seconds", "0.0001")])
        .await;
    // A route without any price.
    database
        .execute(&format!(
            "INSERT INTO provider_routes (model, server_label, upstream_provider, upstream_model)
             VALUES ('no-price-chat', '{LABEL}', 'custom', 'no-price-chat')"
        ))
        .await;
    // Let both instances read the prices.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let requests = [
        deployment.chat("tier-chat", json!({"service_tier": "priority"})),
        deployment.chat("size-chat", json!({"stream": true})),
        deployment.post("/v1/messages").json(&json!({
            "model": "messages", "max_tokens": 16,
            "messages": [{"role": "user", "content": "Hi"}],
        })),
        deployment
            .post("/v1/embeddings")
            .json(&json!({"model": "embed", "input": "Hi"})),
        deployment.post("/v1/images/generations").json(&json!({
            "model": "painter", "prompt": "a cat", "n": 2, "size": "1024x1024",
        })),
        deployment.post("/v1/audio/speech").json(&json!({
            "model": "voice", "input": "Hello there", "voice": "alloy",
        })),
        deployment
            .post("/v1/audio/transcriptions")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(transcription_upload("whisper")),
        deployment.chat("no-price-chat", json!({})),
        deployment.chat("no-route-chat", json!({})),
    ];
    let count = requests.len();
    for request in requests {
        let response = request.send().await.expect("the gateway answers");
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        // Unpriced usage is served like any other.
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let reports = deployment.reports(count).await;
    let records: Vec<LogRecord> = reports.values().cloned().collect();
    for (model, record) in &reports {
        assert!(
            string_attribute(record, REQUEST_ID_ATTRIBUTE).is_some(),
            "{model}: the report carries the request id"
        );
    }

    let [first, second] = &deployment.instances;
    first.deliver(&records).await;
    let expected = BTreeMap::from(
        [
            // 693 input text tokens at the priority tier's $2, 300 cache reads at $0.5, 7 audio
            // at $10; 141 output tokens at $4, 50 reasoning at $8, 9 audio at $20, per million.
            ("tier-chat", 2_750_000),
            // 693 at the 1,000-token tier's $3, 191 output tokens at $4.
            ("size-chat", 2_843_000),
            ("messages", 290_000),
            // 8 tokens at $1 per million, and $0.001 for the request.
            ("embed", 1_008_000),
            // Two images at $0.04; 40 text and 10 image input tokens; 4,160 output tokens.
            ("painter", 246_700_000),
            // Eleven characters.
            ("voice", 165_000),
            ("whisper", 9_000_000),
            ("no-price-chat", 0),
            ("no-route-chat", 0),
        ]
        .map(|(model, nanos)| (model.to_owned(), nanos)),
    );
    let charged = deployment.charges().await;
    let costs: BTreeMap<String, i64> = charged
        .iter()
        .map(|(model, (cost, _))| (model.clone(), *cost))
        .collect();
    assert_eq!(costs, expected);
    assert_eq!(charged["tier-chat"].1, Some(tier_version));
    assert_eq!(charged["no-price-chat"].1, None);

    let unpriced = |model: &str, kind: &str, quantity: &str, reason: &str| {
        (
            model.to_owned(),
            kind.to_owned(),
            quantity.to_owned(),
            reason.to_owned(),
        )
    };
    let expected_unpriced = vec![
        unpriced("no-price-chat", "cache_read", "300", "no_price"),
        unpriced("no-price-chat", "input_audio", "7", "no_price"),
        unpriced("no-price-chat", "input_text", "693", "no_price"),
        unpriced("no-price-chat", "output", "191", "no_price"),
        unpriced("no-price-chat", "output_audio", "9", "no_price"),
        unpriced("no-route-chat", "cache_read", "300", "no_route"),
        unpriced("no-route-chat", "input_audio", "7", "no_route"),
        unpriced("no-route-chat", "input_text", "693", "no_route"),
        unpriced("no-route-chat", "output", "191", "no_route"),
        unpriced("no-route-chat", "output_audio", "9", "no_route"),
        unpriced("size-chat", "cache_read", "300", "no_rate"),
        unpriced("size-chat", "input_audio", "7", "no_rate"),
        unpriced("size-chat", "output_audio", "9", "no_rate"),
    ];
    assert_eq!(deployment.unpriced().await, expected_unpriced);
    let metrics = first.metrics().await;
    for (kind, reason, times) in [
        ("cache_read", "no_rate", 1),
        ("cache_read", "no_price", 1),
        ("input_text", "no_route", 1),
    ] {
        let line = format!(
            "companion_unpriced_usage_total{{usage_kind=\"{kind}\",reason=\"{reason}\"}} {times}"
        );
        assert!(metrics.contains(&line), "{line} in:\n{metrics}");
    }

    // Recorded unpriced usage does not refuse the model's later requests.
    for model in ["no-price-chat", "no-route-chat"] {
        let response = deployment
            .chat(model, json!({}))
            .send()
            .await
            .expect("the gateway answers");
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
    }

    // A price for the unpriced route, and the same reports again, to each instance: nothing is
    // charged twice, and the unpriced usage stays unpriced.
    database
        .price("no-price-chat", LABEL, now(), &[rate("input_text", "100")])
        .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    second.deliver(&records).await;
    first.deliver(&records).await;
    assert_eq!(deployment.charges().await, charged);
    assert_eq!(deployment.unpriced().await, expected_unpriced);
}

/// A request is charged at the price version in effect when the gateway check allowed it, even
/// when a new version takes effect while the request is being answered; the next request is
/// charged at the new version.
#[tokio::test(flavor = "multi_thread")]
async fn a_price_change_during_a_request_does_not_change_its_charge() {
    let deployment = Deployment::start().await;
    let database = &deployment.database;
    let all = |value: &'static str| {
        [
            "input_text",
            "cache_read",
            "input_audio",
            "output",
            "output_audio",
        ]
        .map(|kind| (kind, json!({}), value))
    };
    let old = database.price(HELD, LABEL, now() - 86_400, &all("1")).await;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let held = tokio::spawn(deployment.chat(HELD, json!({})).send());
    // Wait until the request has passed its server check and is waiting for its answer.
    let client = database.pool.get().await.expect("connection");
    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || async {
            let count: i64 = client
            .query_one(
                "SELECT count(*) FROM audit_log WHERE model = $1 AND point = 'server' AND allowed",
                &[&HELD],
            )
            .await
            .expect("audit")
            .get(0);
            (count == 1).then_some(())
        },
    )
    .await
    .expect("the request reaches the upstream");
    // A new version, saved now and in effect two seconds later, while the answer is held.
    let new = database.price(HELD, LABEL, now() + 2, &all("2")).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    deployment.gate.add_permits(2);
    let response = held
        .await
        .expect("the request task")
        .expect("the gateway answers");
    assert_eq!(response.status(), StatusCode::OK);
    let response = deployment
        .chat(HELD, json!({}))
        .send()
        .await
        .expect("the gateway answers");
    assert_eq!(response.status(), StatusCode::OK);

    let records = deployment.records(2).await;
    deployment.instances[1].deliver(&records).await;
    let charged: Vec<(i64, Option<i64>)> = client
        .query(
            "SELECT c.cost_nanos, c.price_version_id FROM charges c
             JOIN audit_log a ON a.request_id = c.request_id AND a.point = 'gateway'
             ORDER BY a.recorded_at",
            &[],
        )
        .await
        .expect("charges")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    // 1,000 input and 200 output tokens, at $1 and then $2 per million.
    assert_eq!(
        charged,
        [(1_200_000, Some(old)), (2_400_000, Some(new))],
        "the held request at the old version, the next at the new"
    );
}

/// An image charge item: the size and quality asked for, the quantity, rate, condition and
/// amount, and the price version.
type ImageItem = (String, String, String, String, String, String, Option<i64>);

/// Two image requests of different size and quality, checked by the gateway and reported by it,
/// are each charged at the image rate whose conditions match the size and quality they asked
/// for, not at the price's other image rates.
#[tokio::test(flavor = "multi_thread")]
async fn images_are_charged_at_the_rate_for_their_size_and_quality() {
    let deployment = Deployment::start().await;
    let database = &deployment.database;
    let since = now() - 86_400;
    let version = database
        .price(
            "painter",
            LABEL,
            since,
            &[
                ("images", json!({}), "0.5"),
                (
                    "images",
                    json!({"image_size": "1024x1024", "image_quality": "standard"}),
                    "0.04",
                ),
                ("images", json!({"image_size": "1024x1024"}), "0.06"),
                (
                    "images",
                    json!({"image_size": "1792x1024", "image_quality": "hd"}),
                    "0.12",
                ),
                ("input_text", json!({}), "5"),
                ("input_image", json!({}), "10"),
                ("output", json!({}), "40"),
            ],
        )
        .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (size, quality, n) in [("1024x1024", "standard", 1), ("1792x1024", "hd", 2)] {
        let response = deployment
            .post("/v1/images/generations")
            .json(&json!({
                "model": "painter", "prompt": "a cat", "n": n, "size": size, "quality": quality,
            }))
            .send()
            .await
            .expect("the gateway answers");
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let records = deployment.records(2).await;
    deployment.instances[0].deliver(&records).await;

    let client = database.pool.get().await.expect("connection");
    let images: Vec<ImageItem> = client
        .query(
            "SELECT a.image_size, a.image_quality, i.quantity::text, i.rate::text,
                    i.condition::text, i.amount::text, c.price_version_id
             FROM charge_items i
             JOIN charges c ON c.request_id = i.request_id
             JOIN audit_log a ON a.request_id = i.request_id AND a.point = 'gateway'
             WHERE i.part = 'images'
             ORDER BY a.image_size",
            &[],
        )
        .await
        .expect("image items")
        .iter()
        .map(|row| {
            (
                row.get(0),
                row.get(1),
                row.get(2),
                row.get(3),
                row.get(4),
                row.get(5),
                row.get(6),
            )
        })
        .collect();
    let item = |size: &str, quality: &str, quantity: &str, rate: &str, condition: &str, amount| {
        (
            size.to_owned(),
            quality.to_owned(),
            quantity.to_owned(),
            rate.to_owned(),
            condition.to_owned(),
            String::from(amount),
            Some(version),
        )
    };
    assert_eq!(
        images,
        [
            item(
                "1024x1024",
                "standard",
                "1",
                "0.04",
                r#"{"image_size": "1024x1024", "image_quality": "standard"}"#,
                "0.04",
            ),
            item(
                "1792x1024",
                "hd",
                "2",
                "0.12",
                r#"{"image_size": "1792x1024", "image_quality": "hd"}"#,
                "0.24",
            ),
        ]
    );
}

/// The reconciliation, reading the pinned agentgateway's request and token counters, detects
/// both a missing chat report and missing speech usage without tokens.
#[tokio::test(flavor = "multi_thread")]
async fn the_gateway_counters_reveal_a_dropped_report_and_agree_once_it_arrives() {
    let deployment = Deployment::start().await;
    let mut settings = config_with(
        &deployment.database.url,
        &admin_settings(&deployment.issuer),
    );
    settings.reconciliation = Some(companion::reconcile::ReconciliationSettings {
        gateways: vec![deployment.gateway.stats_url("/metrics")],
        interval_seconds: 1,
        settle_seconds: 2,
        horizon_seconds: 300,
        tolerance_reports: 0,
        tolerance_tokens: 0,
    });
    let reconciling = Instance::start(settings).await;
    let gauges = |metrics: &str, kind: &str| -> Vec<(String, i64)> {
        metrics
            .lines()
            .filter_map(|line| {
                let rest =
                    line.strip_prefix(&format!("companion_reconciliation_{kind}{{counter=\""))?;
                let (counter, value) = rest.split_once("\"} ")?;
                Some((counter.to_owned(), value.parse().ok()?))
            })
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .collect()
    };
    let until = |shortfall: [(&'static str, i64); 5], what: &'static str| {
        let reconciling = &reconciling;
        async move {
            let expected: Vec<(String, i64)> =
                BTreeMap::from(shortfall.map(|(counter, value)| (counter.to_owned(), value)))
                    .into_iter()
                    .collect();
            let none: Vec<(String, i64)> = expected
                .iter()
                .map(|(counter, _)| (counter.clone(), 0))
                .collect();
            let found = poll_until(
                Duration::from_secs(30),
                Duration::from_millis(250),
                || async {
                    let metrics = reconciling.metrics().await;
                    (gauges(&metrics, "shortfall") == expected
                        && gauges(&metrics, "excess") == none)
                        .then_some(())
                },
            )
            .await;
            if found.is_none() {
                panic!("{what}:\n{}", reconciling.metrics().await);
            }
        }
    };
    // The comparison runs, with nothing counted yet.
    until(
        [
            ("reports", 0),
            ("input_tokens", 0),
            ("output_tokens", 0),
            ("cache_read_tokens", 0),
            ("cache_write_tokens", 0),
        ],
        "the comparison starts",
    )
    .await;

    // A chat (1,000 input tokens, 300 of them cache reads; 200 output), an Anthropic message
    // (200 input tokens, 60 cache reads and 40 cache writes; 20 output) an embedding and speech.
    for request in [
        deployment.chat("tier-chat", json!({})),
        deployment.post("/v1/messages").json(&json!({
            "model": "messages", "max_tokens": 16,
            "messages": [{"role": "user", "content": "Hi"}],
        })),
        deployment
            .post("/v1/embeddings")
            .json(&json!({"model": "embed", "input": "Hi"})),
        deployment.post("/v1/audio/speech").json(&json!({
            "model": "voice", "input": "Hello there", "voice": "alloy",
        })),
    ] {
        let response = request.send().await.expect("the gateway answers");
        assert_eq!(response.status(), StatusCode::OK);
    }
    let reports = deployment.reports(4).await;
    let delivered: Vec<LogRecord> = ["messages", "embed"]
        .iter()
        .map(|model| reports[*model].clone())
        .collect();
    reconciling.deliver(&delivered).await;
    until(
        [
            ("reports", 2),
            ("input_tokens", 1_000),
            ("output_tokens", 200),
            ("cache_read_tokens", 300),
            ("cache_write_tokens", 0),
        ],
        "both chat and tokenless speech reports are missing",
    )
    .await;

    reconciling
        .deliver(&[reports["tier-chat"].clone(), reports["voice"].clone()])
        .await;
    until(
        [
            ("reports", 0),
            ("input_tokens", 0),
            ("output_tokens", 0),
            ("cache_read_tokens", 0),
            ("cache_write_tokens", 0),
        ],
        "everything agrees once the report arrives",
    )
    .await;
}
