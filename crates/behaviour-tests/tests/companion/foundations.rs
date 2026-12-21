//! What every later kind of admin change builds on, with two companion instances sharing one
//! Postgres:
//!
//! - a change at one instance applies at the other within two seconds (data revisions);
//! - a change repeated with the same `Idempotency-Key` gets the stored answer, the same key with
//!   another request is refused, and a stale version is refused; each change records the kind of
//!   actor and the interface;
//! - an index step runs once between the two instances, after startup, and checks through the
//!   pinned agentgateway keep being answered and audited while it builds.

use std::time::{Duration, Instant};

use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::{Gateway, LISTENER_PORT};
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, DEFAULT_AUDIENCE, TokenIssuer};
use behaviour_tests::model_server::ModelServer;
use behaviour_tests::wait::poll_until;
use companion::check::input::build::check_request;
use companion::check::input::{
    CHECK_CONTEXT, GATEWAY_CHECK, MODEL_ENTRY, TOKEN_ENTRY, TOKEN_TYPE_ENTRY,
};
use companion::config::Config;
use companion::migrations::IndexStep;
use envoy_types::ext_authz::v3::pb::HttpResponse;
use envoy_types::pb::envoy::service::auth::v3::authorization_client::AuthorizationClient;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::admin::admin_settings;
use crate::charging::{export, id, with_tokens};
use crate::support::{Database, config, config_with, wait_until_ready};
use crate::unpriced::checked;

/// One running companion instance.
pub(crate) struct Instance {
    pub(crate) started: companion::server::Started,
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
    /// Starts an instance with `settings`, building `indexes` after startup, and waits until it
    /// is ready.
    pub(crate) async fn start(settings: Config, indexes: &'static [IndexStep]) -> Self {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let started = companion::server::start_with_indexes(
            settings,
            async {
                let _ = stopped.await;
            },
            indexes,
        )
        .await
        .expect("starts");
        wait_until_ready(&started).await;
        Self {
            started,
            stop: Some(stop),
        }
    }

    pub(crate) fn admin(&self) -> String {
        format!(
            "http://127.0.0.1:{}",
            self.started.admin.expect("an admin interface").port()
        )
    }
}

/// Two instances with an admin interface, and the identity provider of their admins.
pub(crate) struct Pair {
    pub(crate) database: Database,
    pub(crate) issuer: TokenIssuer,
    pub(crate) instances: [Instance; 2],
}

impl Pair {
    pub(crate) async fn start() -> Self {
        let database = Database::migrated().await;
        let issuer = TokenIssuer::start().await.expect("issuer");
        let settings = || config_with(&database.url, &admin_settings(&issuer));
        let first = Instance::start(settings(), &[]).await;
        let second = Instance::start(settings(), &[]).await;
        Self {
            database,
            issuer,
            instances: [first, second],
        }
    }

    /// An access token of `subject` with `roles`.
    pub(crate) fn token(&self, subject: &str, roles: &[&str]) -> String {
        let mut claims = self.issuer.standard_claims(subject);
        claims["roles"] = json!(roles);
        self.issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token")
    }

    /// Sends `method path` with `body` to instance `at`'s admin API, with `token` and the
    /// `Idempotency-Key` `key` if given; returns the status and the body (null when empty).
    pub(crate) async fn send(
        &self,
        at: usize,
        token: &str,
        method: &str,
        path: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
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
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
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

    /// A count from the database.
    async fn count(&self, sql: &str) -> i64 {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query_one(sql, &[])
            .await
            .expect("count")
            .get::<_, i64>(0)
    }
}

/// Instance `instance`'s answer to a gateway check of alice's chat request for `model`: true if
/// it is refused because the model has no price, false if it is allowed.
async fn refuses_unpriced(instance: &Instance, model: &str) -> bool {
    let mut checks = AuthorizationClient::connect(format!(
        "http://127.0.0.1:{}",
        instance.started.checks.port()
    ))
    .await
    .expect("connect");
    let metadata = [
        (
            TOKEN_ENTRY,
            json!({"claims": {
                "iss": "https://issuer",
                "sub": "alice",
                "aud": "https://models.example",
            }}),
        ),
        (TOKEN_TYPE_ENTRY, json!({"typ": ACCESS_TOKEN_TYPE})),
        (MODEL_ENTRY, json!({"model": model})),
    ];
    let request = check_request(
        &[(CHECK_CONTEXT, GATEWAY_CHECK)],
        "/v1/chat/completions",
        &[],
        &metadata,
    );
    let answer = checks.check(request).await.expect("answered").into_inner();
    match answer.http_response.expect("an HTTP answer") {
        HttpResponse::OkResponse(_) => false,
        HttpResponse::DeniedResponse(denied) => {
            let body: Value = serde_json::from_str(&denied.body).expect("a JSON refusal");
            assert_eq!(body["error"]["type"], "model_not_priced", "{body}");
            true
        }
        other => panic!("an unexpected answer: {other:?}"),
    }
}

/// How long after `since` `holds` first became true, polling every 50 ms for up to five seconds.
async fn became_true(since: Instant, mut holds: impl AsyncFnMut() -> bool) -> Duration {
    while since.elapsed() < Duration::from_secs(5) {
        if holds().await {
            return since.elapsed();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("it did not happen within five seconds");
}

/// A refusal recorded at one instance, and its lift through the admin API of that instance, each
/// apply at the other instance within two seconds, with no restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_at_one_instance_applies_at_the_other_within_two_seconds() {
    let pair = Pair::start().await;
    let [first, second] = &pair.instances;
    assert!(!refuses_unpriced(second, "model-a").await);

    // A cost report with token counts but no price reaches the first instance.
    pair.database.execute(&checked(1, "model-a")).await;
    let mut reports = LogsServiceClient::connect(format!(
        "http://127.0.0.1:{}",
        first.started.cost_reports.port()
    ))
    .await
    .expect("connect");
    reports
        .export(export(vec![with_tokens(
            companion::charging::record(Some(&id(1)), None),
            11,
            7,
        )]))
        .await
        .expect("acknowledged");
    let recorded = Instant::now();
    assert!(refuses_unpriced(first, "model-a").await);
    let took = became_true(recorded, async || refuses_unpriced(second, "model-a").await).await;
    assert!(
        took < Duration::from_secs(2),
        "the refusal reached the other instance after {took:?}"
    );

    // An admin lifts the refusal at the first instance.
    let admin = pair.token("ada", &["gateway-admin"]);
    let (status, answer) = pair
        .send(
            0,
            &admin,
            "POST",
            "/unpriced-models/model-a/lift",
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let lifted = Instant::now();
    let took = became_true(lifted, async || !refuses_unpriced(second, "model-a").await).await;
    assert!(
        took < Duration::from_secs(2),
        "the lift reached the other instance after {took:?}"
    );
    // The first instance's own watcher polls on its own schedule, within the same limit.
    let took = became_true(lifted, async || !refuses_unpriced(first, "model-a").await).await;
    assert!(
        took < Duration::from_secs(2),
        "the lift reached the first instance after {took:?}"
    );
}

/// A budget for `owner` with a limit of `limit` dollars a day.
fn daily_budget(owner: &str, limit: &str) -> Value {
    json!({"owner": "user", "id": owner, "period": "day", "limit": limit})
}

/// Changes requested with an `Idempotency-Key` apply once, whichever instance a repeat reaches
/// and however many arrive at once; the same key with another request is refused; a stale
/// version is refused and nothing is stored for it. Every change records that a person made it
/// through the admin API, with its key.
#[tokio::test(flavor = "multi_thread")]
async fn admin_changes_are_safe_to_repeat_and_record_who_made_them_and_how() {
    let pair = Pair::start().await;
    let admin = pair.token("ada", &["gateway-admin"]);
    let viewer = pair.token("vic", &["gateway-viewer"]);

    // A repeat at the other instance gets the stored answer and changes nothing.
    let create = daily_budget("https://issuer#alice", "5.00");
    let (status, created) = pair
        .send(
            0,
            &admin,
            "POST",
            "/budgets",
            Some("create-1"),
            Some(create.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, repeated) = pair
        .send(
            1,
            &admin,
            "POST",
            "/budgets",
            Some("create-1"),
            Some(create.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{repeated}");
    assert_eq!(repeated, created);
    let budgets_of_alice = "SELECT count(*) FROM budgets WHERE owner_id = 'https://issuer#alice' AND period_kind = 'day'";
    assert_eq!(pair.count(budgets_of_alice).await, 1);

    // The same key with another body, or on another path, is refused and changes nothing.
    let (status, refused) = pair
        .send(
            1,
            &admin,
            "POST",
            "/budgets",
            Some("create-1"),
            Some(daily_budget("https://issuer#alice", "6.00")),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["error"]["type"], "idempotency_key_reused");
    let (status, refused) = pair
        .send(
            0,
            &admin,
            "POST",
            "/default-budgets",
            Some("create-1"),
            Some(create),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    // Another admin's key of the same text is theirs alone.
    let other_admin = pair.token("eve", &["gateway-admin"]);
    let (status, answer) = pair
        .send(
            0,
            &other_admin,
            "POST",
            "/budgets",
            Some("create-1"),
            Some(daily_budget("https://issuer#erin", "1.00")),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");

    // Attempts arriving at once, at both instances, apply once and get the same answer.
    let bob = daily_budget("https://issuer#bob", "2.00");
    let attempts = (0..6).map(|attempt| {
        pair.send(
            attempt % 2,
            &admin,
            "POST",
            "/budgets",
            Some("create-bob"),
            Some(bob.clone()),
        )
    });
    let answers = futures_util::future::join_all(attempts).await;
    for (status, answer) in &answers {
        assert_eq!(*status, StatusCode::CREATED, "{answer}");
        assert_eq!(answer, &answers[0].1);
    }
    assert_eq!(
        pair.count("SELECT count(*) FROM budgets WHERE owner_id = 'https://issuer#bob'")
            .await,
        1
    );

    // A stale version is refused with the current state, and nothing is stored for its key, so
    // a repeat is decided again.
    let id = created["id"].as_i64().expect("an id");
    let version = created["version"].as_i64().expect("a version");
    let stale = json!({"version": version + 1, "limit": "9.00"});
    for _ in 0..2 {
        let (status, refused) = pair
            .send(
                1,
                &admin,
                "PATCH",
                &format!("/budgets/{id}"),
                Some("stale-1"),
                Some(stale.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["error"]["type"], "conflict");
        assert_eq!(refused["error"]["current"]["version"], version);
    }
    assert_eq!(
        pair.count("SELECT count(*) FROM idempotency_keys WHERE key = 'stale-1'")
            .await,
        0
    );

    // A change at the version read applies once; its repeat gets the first answer even though
    // the version has moved since.
    let change = json!({"version": version, "limit": "7.50"});
    let (status, changed) = pair
        .send(
            0,
            &admin,
            "PATCH",
            &format!("/budgets/{id}"),
            Some("change-1"),
            Some(change.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["limit"], "7.50");
    assert_eq!(changed["changed"], true);
    let (status, repeated) = pair
        .send(
            1,
            &admin,
            "PATCH",
            &format!("/budgets/{id}"),
            Some("change-1"),
            Some(change),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    assert_eq!(repeated, changed);

    // A removal answered with no body is repeated the same way.
    let path = format!("/budgets/{id}?version={}", changed["version"]);
    for at in [0, 1] {
        let (status, answer) = pair
            .send(at, &admin, "DELETE", &path, Some("remove-1"), None)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
    }

    // A key that is not short printable text is refused; a viewer is refused before any key is
    // looked at.
    let (status, answer) = pair
        .send(
            0,
            &admin,
            "POST",
            "/users/someone/block",
            Some("has space"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let (status, answer) = pair
        .send(
            0,
            &viewer,
            "POST",
            "/users/someone/block",
            Some("create-1"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");

    // Each change was recorded once, by a person through the API, with its key.
    let (status, changes) = pair
        .send(1, &viewer, "GET", "/changes?target_kind=budget", None, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{changes}");
    let recorded: Vec<(String, String, String, String)> = changes["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| {
            let text = |field: &str| item[field].as_str().unwrap_or("").to_owned();
            (
                text("action"),
                text("actor_kind"),
                text("interface"),
                text("idempotency_key"),
            )
        })
        .collect();
    let expected = |action: &str, key: &str| {
        (
            action.to_owned(),
            "person".to_owned(),
            "api".to_owned(),
            key.to_owned(),
        )
    };
    assert_eq!(
        recorded,
        [
            expected("budget.remove", "remove-1"),
            expected("budget.change", "change-1"),
            expected("budget.create", "create-bob"),
            expected("budget.create", "create-1"),
            expected("budget.create", "create-1"),
        ]
    );
}

/// The index step of [`the_index_step_runs_once_with_two_instances_and_does_not_block_checks`].
static AUDIT_INDEX: &[IndexStep] = &[IndexStep {
    version: 9001,
    name: "audit_log_test_by_reason",
    on: "audit_log (reason, id)",
}];

/// The token type header, read from the raw token, as the deployment's policies send it.
const TOKEN_TYPE_EXPRESSION: &str =
    r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ"#;

/// agentgateway with sign-in, the gateway check at `checks_port` of the test machine, and every
/// path below `/v1/` sent to `server`.
fn gateway_config(issuer: &TokenIssuer, checks_port: u16, server: &ModelServer) -> Value {
    json!({
        "frontendPolicies": {"http": {"maxBufferSize": 65536}},
        "gateways": {"default": {
            "port": LISTENER_PORT,
            "jwtAuth": {
                "mode": "strict",
                "issuer": issuer.issuer(),
                "audiences": [DEFAULT_AUDIENCE],
                "jwks": {"url": issuer.jwks_url_from_gateway()},
            },
            "extAuthz": {
                "host": address_from_gateway(checks_port),
                "failureMode": "deny",
                "protocol": {"grpc": {
                    "context": {CHECK_CONTEXT: GATEWAY_CHECK},
                    "metadata": {
                        MODEL_ENTRY: "has(request.body) ? {'model': json(request.body).model} \
                                      : {'bodyTooLarge': true}",
                        TOKEN_ENTRY: "{'claims': jwt}",
                        TOKEN_TYPE_ENTRY: format!("{{'typ': {TOKEN_TYPE_EXPRESSION}}}"),
                    },
                }},
                "policies": {"http": {"requestTimeout": "300ms"}},
            },
        }},
        "routes": [{
            "name": "models",
            "matches": [{"path": {"pathPrefix": "/v1/"}}],
            "backends": [{"host": server.address_from_gateway()}],
        }],
    })
}

/// The index build in progress: backends running `CREATE INDEX CONCURRENTLY`.
const BUILDING: &str = "SELECT count(*) FROM pg_stat_activity
    WHERE state = 'active' AND query LIKE 'CREATE INDEX CONCURRENTLY%'";

/// Two instances start while a transaction that has written to `audit_log` stays open, which
/// makes an index build on it wait. Both become ready without waiting for the index; exactly one
/// of them builds it; and requests through agentgateway are checked and audited meanwhile, which
/// a plain `CREATE INDEX` would block. Once the transaction ends the index is built and recorded
/// once, and an instance started later does not build it again.
#[tokio::test(flavor = "multi_thread")]
async fn the_index_step_runs_once_with_two_instances_and_does_not_block_checks() {
    let database = Database::migrated().await;
    let holder = database.pool.get().await.expect("connection");
    holder
        .batch_execute("BEGIN; LOCK TABLE audit_log IN ROW EXCLUSIVE MODE")
        .await
        .expect("an open writing transaction");

    let first = Instance::start(config(&database.url), AUDIT_INDEX).await;
    let second = Instance::start(config(&database.url), AUDIT_INDEX).await;
    let count = async |sql: &str| -> i64 {
        let client = database.pool.get().await.expect("connection");
        client.query_one(sql, &[]).await.expect("count").get(0)
    };
    let waiting = poll_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || async { (count(BUILDING).await > 0).then_some(()) },
    )
    .await;
    assert!(waiting.is_some(), "no instance started building the index");

    let server = ModelServer::start().await.expect("model server");
    let issuer = TokenIssuer::start().await.expect("issuer");
    let gateway = Gateway::start(gateway_config(
        &issuer,
        first.started.checks.port(),
        &server,
    ))
    .await
    .expect("gateway");
    let token = issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &issuer.standard_claims("alice"))
        .expect("token");
    let audited = "SELECT count(*) FROM audit_log WHERE point = 'gateway' AND allowed";
    for request in 0..10 {
        let response = gateway
            .client()
            .post(gateway.url("/v1/chat/completions"))
            .bearer_auth(&token)
            .json(&json!({"model": "model-a", "messages": [{"role": "user", "content": "Hi"}]}))
            .send()
            .await
            .expect("the gateway answers");
        assert_eq!(response.status(), StatusCode::OK, "request {request}");
    }
    assert_eq!(count(audited).await, 10, "every check was audited");
    assert_eq!(
        count(BUILDING).await,
        1,
        "one instance builds, the other left it"
    );
    assert_eq!(
        count("SELECT count(*) FROM schema_migrations WHERE version = 9001").await,
        0,
        "the index is still being built"
    );

    holder.batch_execute("COMMIT").await.expect("commit");
    let recorded = poll_until(
        Duration::from_secs(30),
        Duration::from_millis(100),
        || async {
            (count("SELECT count(*) FROM schema_migrations WHERE version = 9001").await == 1)
                .then_some(())
        },
    )
    .await;
    assert!(recorded.is_some(), "the index step was never recorded");
    assert_eq!(
        count(
            "SELECT count(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
             WHERE c.relname = 'audit_log_test_by_reason' AND i.indisvalid"
        )
        .await,
        1
    );

    // With the step recorded, a later instance does not run it again: the index, removed by
    // hand, is not built back (a build on this small table takes milliseconds).
    drop((first, second));
    database
        .execute("DROP INDEX audit_log_test_by_reason")
        .await;
    let third = Instance::start(config(&database.url), AUDIT_INDEX).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        count("SELECT count(*) FROM pg_class WHERE relname = 'audit_log_test_by_reason'").await,
        0,
        "the recorded index step ran again"
    );
    assert_eq!(
        count("SELECT count(*) FROM schema_migrations WHERE version = 9001").await,
        1
    );
    drop(third);
}
