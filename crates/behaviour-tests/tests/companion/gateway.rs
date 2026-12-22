//! The companion service behind the pinned agentgateway image: the gateway calls it at both
//! check points, and a request is refused whenever any step of its pipeline fails.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::{API_KEY_HEADER, Gateway, LISTENER_PORT};
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, DEFAULT_AUDIENCE, TokenIssuer};
use behaviour_tests::model_server::ModelServer;
use behaviour_tests::wait::poll_until;
use companion::charging::{REQUEST_ID_ATTRIBUTE, Receiver};
use companion::check::identity::Caller;
use companion::check::input::{
    CHECK_CONTEXT, CheckInput, GATEWAY_CHECK, KEY_ENTRY, MODEL_ENTRY, Point, SERVER_CONTEXT,
    TOKEN_ENTRY, TOKEN_TYPE_ENTRY,
};
use companion::check::pipeline::{
    AuditRecord, AuditStage, BudgetDecision, BudgetStage, Identified, IdentityStage, Pipeline,
    PolicyDecision, PolicyStage, Target,
};
use companion::check::service::CheckService;
use companion::metrics::Metrics;
use companion::server::ServicePipeline;
use companion::{Error, MODEL_GROUP_HEADER, REQUEST_ID_HEADER, ROUTED_MODEL_HEADER};
use deadpool_postgres::Pool;
use reqwest::StatusCode;
use serde_json::{Value, json};
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;

use crate::support::{Database, config};

/// The token type header, read from the raw token, as the deployment's policies send it.
const TOKEN_TYPE_EXPRESSION: &str =
    r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ"#;

const MODEL: &str = "model-a";
const GROUP: &str = "group-a";
const SERVER_LABEL: &str = "a-primary";

/// An API key the gateway accepts, written in its configuration only as its hash, and the team
/// it is charged to.
const API_KEY: &str = "companion-tests-api-key";
const API_KEY_TEAM: &str = "green";

/// The form agentgateway accepts for a key written as its hash: `sha256:<hex>`.
pub(crate) fn sha256_reference(key: &str) -> String {
    use sha2::{Digest, Sha256};
    let hex: String = Sha256::digest(key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256:{hex}")
}

/// A stage of the pipeline, and a check point, at which the test makes the companion fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Identity,
    Policy,
    Budget,
    Audit,
}

/// Which step fails, at which check point (`gateway` or `server`), if any.
#[derive(Clone, Default)]
struct Breaker(Arc<Mutex<Option<(Step, &'static str)>>>);

impl Breaker {
    fn set(&self, failure: Option<(Step, &'static str)>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = failure;
    }

    /// An error if `step` is set to fail at `point`.
    fn check(&self, step: Step, point: &str) -> Result<(), Error> {
        match *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            Some((failing, at)) if failing == step && at == point => {
                Err(format!("the test broke the {step:?} step").into())
            }
            _ => Ok(()),
        }
    }
}

fn point_name(point: &Point) -> &'static str {
    match point {
        Point::Gateway => "gateway",
        Point::Server { .. } => "server",
    }
}

/// One of the service's own stages, which fails when the breaker says so.
struct Breakable<S> {
    inner: S,
    step: Step,
    breaker: Breaker,
}

impl<S: IdentityStage> IdentityStage for Breakable<S> {
    async fn identify(&self, check: &CheckInput) -> Result<Identified, Error> {
        self.breaker.check(self.step, point_name(&check.point))?;
        self.inner.identify(check).await
    }
}

impl<S: PolicyStage> PolicyStage for Breakable<S> {
    async fn authorize(
        &self,
        caller: &Caller,
        target: &Target<'_>,
    ) -> Result<PolicyDecision, Error> {
        self.breaker.check(self.step, point_name(target.point))?;
        self.inner.authorize(caller, target).await
    }
}

impl<S: BudgetStage> BudgetStage for Breakable<S> {
    async fn check(
        &self,
        caller: &Caller,
        target: &Target<'_>,
        now: SystemTime,
    ) -> Result<BudgetDecision, Error> {
        self.breaker.check(self.step, point_name(target.point))?;
        self.inner.check(caller, target, now).await
    }
}

impl<S: AuditStage> AuditStage for Breakable<S> {
    async fn record(&self, record: AuditRecord) -> Result<(), Error> {
        self.breaker.check(self.step, record.point)?;
        self.inner.record(record).await
    }
}

/// An `extAuthz` policy calling the companion service with the deployment's timeout, the static
/// `context`, the model computed by the CEL expression `model`, and the verified identity.
fn check_policy(host: &str, context: Value, model: &str) -> Value {
    check_policy_with_entry(host, context, &format!("{{'model': {model}}}"))
}

/// Like [`check_policy`], with the whole model entry written as the CEL expression `entry`.
fn check_policy_with_entry(host: &str, context: Value, entry: &str) -> Value {
    json!({
        "host": host,
        "protocol": {"grpc": {
            "context": context,
            "metadata": {
                MODEL_ENTRY: entry,
                TOKEN_ENTRY: "{'claims': jwt}",
                TOKEN_TYPE_ENTRY: format!("{{'typ': {TOKEN_TYPE_EXPRESSION}}}"),
                KEY_ENTRY: "{'apiKey': apiKey}",
            },
        }},
        "policies": {"http": {"requestTimeout": "300ms"}},
    })
}

/// agentgateway with sign-in and the gateway check at the listener, one server group with a
/// server check, the companion service running in the test process with its own stages wrapped
/// so the test can break them, and its database.
struct Setup {
    database: Database,
    pool: Pool,
    breaker: Breaker,
    model_server: ModelServer,
    /// Stands in for the service's model list, behind an exact-path route.
    model_list: ModelServer,
    issuer: TokenIssuer,
    gateway: Gateway,
    companion: tokio::task::JoinHandle<()>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        self.companion.abort();
    }
}

/// The gateway check's model entry, as in the example configuration: the model from the body, or
/// a mark that the body is larger than the gateway holds before choosing a route.
const GATEWAY_MODEL_ENTRY: &str =
    "has(request.body) ? {'model': json(request.body).model} : {'bodyTooLarge': true}";

/// The gateway's body size limit in these tests (`frontendPolicies.http.maxBufferSize`).
const BODY_LIMIT: usize = 64 * 1024;

impl Setup {
    async fn start() -> Self {
        Self::start_with_server_model("llm.requestModel").await
    }

    /// Like [`Setup::start`], with the server check's model computed by the CEL expression
    /// `server_model` instead of agentgateway's parsed model.
    async fn start_with_server_model(server_model: &str) -> Self {
        let database = Database::migrated().await;
        let pool = database.pool.clone();
        let metrics = Arc::new(Metrics::default());
        let settings = config(&database.url);
        // The model server reports 11 input and 7 output tokens, so each request costs
        // 11 x 1 + 7 x 2 = 25 dollars per million: 25,000 nano-dollars.
        database
            .price(
                MODEL,
                SERVER_LABEL,
                0,
                &[("input_text", json!({}), "1"), ("output", json!({}), "2")],
            )
            .await;
        let groups = Arc::new(companion::groups::ModelGroups::new(
            settings.model_routes().expect("routes"),
        ));
        let service: ServicePipeline =
            companion::server::pipeline(&settings, &pool, &metrics, &groups).expect("pipeline");
        let breaker = Breaker::default();
        let pipeline = Pipeline {
            identity: breaker.wrap(Step::Identity, service.identity),
            routing: service.routing,
            policy: breaker.wrap(Step::Policy, service.policy),
            budget: breaker.wrap(Step::Budget, service.budget),
            audit: breaker.wrap(Step::Audit, service.audit),
        };
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0))
            .await
            .expect("bind");
        let port = listener.local_addr().expect("address").port();
        let reports_listener = tokio::net::TcpListener::bind(("0.0.0.0", 0))
            .await
            .expect("bind");
        let reports_port = reports_listener.local_addr().expect("address").port();
        let receiver = Receiver {
            pool: pool.clone(),
            metrics: metrics.clone(),
            zone: companion::period::Zone::utc(),
            prices: Arc::new(companion::prices::PriceCatalog::default()),
            health: None,
        };
        let checks = Server::builder()
            .add_service(CheckService::new(Arc::new(pipeline), metrics).into_server())
            .serve_with_incoming(TcpIncoming::from(listener));
        let reports = Server::builder()
            .add_service(receiver.into_server())
            .serve_with_incoming(TcpIncoming::from(reports_listener));
        let companion = tokio::spawn(async move {
            // The test fails on its own if the service stops answering.
            let _ = tokio::join!(checks, reports);
        });
        let host = address_from_gateway(port);

        let model_server = ModelServer::start().await.expect("model server");
        let model_list = ModelServer::start().await.expect("model list server");
        let issuer = TokenIssuer::start().await.expect("issuer");
        let gateway = Gateway::start(json!({
            // Usage reports go straight to the service here; a deployment sends them through an
            // OpenTelemetry Collector with a disk-backed queue.
            "frontendPolicies": {"http": {"maxBufferSize": BODY_LIMIT}, "accessLog": {
                "add": {REQUEST_ID_ATTRIBUTE: format!("request.headers[\"{REQUEST_ID_HEADER}\"]")},
                "otlp": {"host": address_from_gateway(reports_port), "protocol": "grpc"},
            }},
            "gateways": {"default": {
                "port": LISTENER_PORT,
                "jwtAuth": {
                    "mode": "optional",
                    "issuer": issuer.issuer(),
                    "audiences": [DEFAULT_AUDIENCE],
                    "jwks": {"url": issuer.jwks_url_from_gateway()},
                },
                "apiKey": {
                    "mode": "optional",
                    "location": {"header": {"name": API_KEY_HEADER}},
                    "keys": [{
                        "keyHash": sha256_reference(API_KEY),
                        "metadata": {"team": API_KEY_TEAM},
                    }],
                },
                "extAuthz": check_policy_with_entry(
                    &host,
                    json!({CHECK_CONTEXT: GATEWAY_CHECK}),
                    GATEWAY_MODEL_ENTRY,
                ),
            }},
            "routes": [{
                "name": "model-list",
                "matches": [{"path": {"exact": "/v1/models"}}],
                "backends": [{"host": model_list.address_from_gateway()}],
            }, {
                "name": GROUP,
                "matches": [{
                    "path": {"pathPrefix": "/v1/"},
                    "headers": [{"name": MODEL_GROUP_HEADER, "value": {"exact": GROUP}}],
                }],
                "policies": {"ai": {"routes": {"/v1/chat/completions": "completions"}}},
                "backends": [{"ai": {"groups": [{"providers": [{
                    "name": SERVER_LABEL,
                    "provider": {"custom": {"formats": [{"type": "completions"}]}},
                    "hostOverride": model_server.address_from_gateway(),
                    "policies": {"extAuthz": check_policy(
                        &host,
                        json!({SERVER_CONTEXT: SERVER_LABEL}),
                        server_model,
                    )},
                }]}]}}],
            }],
        }))
        .await
        .expect("gateway");
        Self {
            database,
            pool,
            breaker,
            model_server,
            model_list,
            issuer,
            gateway,
            companion,
        }
    }

    /// A valid access token for `subject` in team `blue` of organization `acme`, with the claim
    /// names the example identity provider (`examples/keycloak`) uses.
    fn token(&self, subject: &str) -> String {
        let mut claims = self.issuer.standard_claims(subject);
        claims["team"] = json!("blue");
        claims["organization"] = json!("acme");
        claims["roles"] = json!(["analyst"]);
        self.issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token")
    }

    /// Sends a chat request for `model`, with `token` if given; returns the status and body.
    async fn chat(&self, model: &str, token: Option<&str>) -> (StatusCode, Value) {
        self.chat_with(model, token, None).await
    }

    /// Sends a chat request for `model`, with `token` and the API key `key` if given; returns the
    /// status and body.
    async fn chat_with(
        &self,
        model: &str,
        token: Option<&str>,
        key: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .gateway
            .client()
            .post(self.gateway.url("/v1/chat/completions"))
            .json(&json!({"model": model, "messages": [{"role": "user", "content": "Hi"}]}));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(key) = key {
            request = request.header(API_KEY_HEADER, key);
        }
        let response = request.send().await.expect("gateway answers");
        let status = response.status();
        let body = response.text().await.expect("body");
        (
            status,
            serde_json::from_str(&body).unwrap_or(Value::String(body)),
        )
    }

    /// The audit records so far: (request id, point, server label, user, model, group,
    /// allowed, status), oldest first.
    async fn audit(&self) -> Vec<AuditRow> {
        let client = self.pool.get().await.expect("connection");
        client
            .query(
                "SELECT request_id, point, server_label, user_id, team_id, model, model_group,
                        allowed, status, reason
                 FROM audit_log ORDER BY id",
                &[],
            )
            .await
            .expect("audit rows")
            .iter()
            .map(|row| AuditRow {
                request_id: row.get(0),
                point: row.get(1),
                server_label: row.get(2),
                user: row.get(3),
                team: row.get(4),
                model: row.get(5),
                group: row.get(6),
                allowed: row.get(7),
                status: row.get(8),
                reason: row.get(9),
            })
            .collect()
    }
}

impl Breaker {
    /// Wraps a stage so it fails whenever this breaker names `step`.
    fn wrap<S>(&self, step: Step, inner: S) -> Breakable<S> {
        Breakable {
            inner,
            step,
            breaker: self.clone(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct AuditRow {
    request_id: Option<String>,
    point: String,
    server_label: Option<String>,
    user: Option<String>,
    team: Option<String>,
    model: Option<String>,
    group: Option<String>,
    allowed: bool,
    status: i16,
    reason: String,
}

/// agentgateway calls the companion service at the gateway and before the server attempt: a
/// signed-in request reaches its group's server with the group header and a new request id, and
/// both checks are recorded under that id with the caller, model, and group. The request's cost
/// report reaches the service and is charged under the same id. A request without sign-in, or
/// for a model in no group, is refused and recorded, and reaches no server. A used-up budget
/// refuses the server attempt with 429.
#[tokio::test(flavor = "multi_thread")]
async fn agentgateway_calls_the_companion_at_both_check_points() {
    let setup = Setup::start().await;
    let token = setup.token("alice");
    let user = format!("{}#alice", setup.issuer.issuer());

    let (status, body) = setup.chat(MODEL, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let forwarded = setup.model_server.requests();
    assert_eq!(forwarded.len(), 1);
    let header = |name: &str| {
        forwarded[0]
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    assert_eq!(header(MODEL_GROUP_HEADER).as_deref(), Some(GROUP));
    let request_id = header(REQUEST_ID_HEADER).expect("the server receives the request id");
    assert!(companion::is_request_id(&request_id), "{request_id}");
    assert_eq!(
        header("authorization"),
        None,
        "the token does not go upstream"
    );

    let records = setup.audit().await;
    let expected = |point: &str, label: Option<&str>| AuditRow {
        request_id: Some(request_id.clone()),
        point: point.to_owned(),
        server_label: label.map(str::to_owned),
        user: Some(user.clone()),
        team: Some("blue".to_owned()),
        model: Some(MODEL.to_owned()),
        group: Some(GROUP.to_owned()),
        allowed: true,
        status: 200,
        reason: "allowed".to_owned(),
    };
    assert_eq!(
        records,
        vec![
            expected("gateway", None),
            expected("server", Some(SERVER_LABEL))
        ]
    );
    let charged = poll_until(Duration::from_secs(15), Duration::from_millis(100), || {
        let pool = setup.pool.clone();
        let request_id = request_id.clone();
        async move {
            let client = pool.get().await.ok()?;
            let row = client
                .query_opt(
                    "SELECT cost_nanos FROM charges WHERE request_id = $1",
                    &[&request_id],
                )
                .await
                .ok()??;
            Some(row.get::<_, i64>(0))
        }
    })
    .await;
    assert_eq!(
        charged,
        Some(25_000),
        "the request's cost report is charged under its id"
    );

    // No sign-in: refused at the gateway with 401, recorded, and no server is called.
    let (status, body) = setup.chat(MODEL, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"]["type"], "unauthenticated");
    // A model the registry lacks: refused with 403 and a reason the caller can read.
    let (status, body) = setup.chat("model-without-a-group", Some(&token)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["type"], "model_not_registered");
    assert_eq!(setup.model_server.request_count(), 1);
    let records = setup.audit().await;
    assert_eq!(records.len(), 4);
    assert_eq!(
        (
            records[2].point.as_str(),
            records[2].allowed,
            records[2].status
        ),
        ("gateway", false, 401)
    );
    assert_eq!(records[2].user, None);
    assert_eq!((records[3].allowed, records[3].status), (false, 403));
    assert_eq!(
        records[3].model.as_deref(),
        Some("model-without-a-group"),
        "the model the registry lacks is recorded, for the list of unregistered models"
    );

    // A used-up budget: the server check refuses the attempt with 429 and a retry-after.
    setup
        .database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
             VALUES ('user', '{user}', 'hour', 0)"
        ))
        .await;
    let (status, body) = setup.chat(MODEL, Some(&token)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["type"], "budget_exceeded");
    assert_eq!(
        setup.model_server.request_count(),
        1,
        "the server is not called"
    );
    let records = setup.audit().await;
    let last = records.last().expect("records");
    assert_eq!(
        (last.point.as_str(), last.allowed, last.status),
        ("server", false, 429)
    );
}

/// Breaking any step of the pipeline (identity, policy, budget, or the audit record), at the
/// gateway check or at the server check, gets the request refused with 503 before it reaches the
/// server; once the step works again the same request succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_is_refused_when_any_pipeline_step_fails() {
    let setup = Setup::start().await;
    let token = setup.token("alice");
    let (status, body) = setup.chat(MODEL, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "before breaking anything: {body}");
    let mut served = 1;
    for step in [Step::Identity, Step::Policy, Step::Budget, Step::Audit] {
        for point in ["gateway", "server"] {
            setup.breaker.set(Some((step, point)));
            let (status, body) = setup.chat(MODEL, Some(&token)).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{step:?} broken at the {point} check: {body}"
            );
            assert_eq!(
                body["error"]["type"], "check_unavailable",
                "{step:?} at {point}"
            );
            assert_eq!(
                setup.model_server.request_count(),
                served,
                "{step:?} broken at the {point} check let the request reach the server"
            );
            setup.breaker.set(None);
            let (status, body) = setup.chat(MODEL, Some(&token)).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "after repairing {step:?} at {point}: {body}"
            );
            served += 1;
        }
    }
    // Every refusal caused by a failure that could still be recorded says which stage failed.
    let failures: Vec<String> = setup
        .audit()
        .await
        .into_iter()
        .filter(|record| record.status == 503)
        .map(|record| format!("{} {}", record.point, record.reason))
        .collect();
    assert_eq!(
        failures,
        [
            "gateway the identity stage failed",
            "server the identity stage failed",
            "gateway the policy stage failed",
            "server the policy stage failed",
            "gateway the budget stage failed",
            "server the budget stage failed",
        ]
    );
}

/// Values of `name` a recorded request carried.
fn header_values(request: &behaviour_tests::recording::RecordedRequest, name: &str) -> Vec<String> {
    request
        .headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
        .collect()
}

/// Against the service itself: a caller cannot choose the group or the request id. On a model
/// request, forged headers are replaced, so the server receives exactly one of each, the
/// service's; on a path that needs no model the group header is removed, so only the exact-path
/// route can match, and the request id is replaced by a new one. An API key with a team reaches its model, and its cost is
/// charged to its team's budget.
#[tokio::test(flavor = "multi_thread")]
async fn forged_routing_headers_are_replaced_or_removed_and_api_keys_are_charged_to_their_team() {
    let setup = Setup::start().await;
    let token = setup.token("alice");
    const FORGED_ID: &str = "ffffffffffffffffffffffffffffffff";

    let response = setup
        .gateway
        .client()
        .post(setup.gateway.url("/v1/chat/completions"))
        .bearer_auth(&token)
        .header(MODEL_GROUP_HEADER, "group-forged")
        .header(ROUTED_MODEL_HEADER, "model-forged")
        .header(REQUEST_ID_HEADER, FORGED_ID)
        .json(&json!({"model": MODEL, "messages": [{"role": "user", "content": "Hi"}]}))
        .send()
        .await
        .expect("gateway answers");
    assert_eq!(response.status(), StatusCode::OK);
    let forwarded = setup.model_server.requests();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(
        header_values(&forwarded[0], MODEL_GROUP_HEADER),
        vec![GROUP]
    );
    assert_eq!(
        header_values(&forwarded[0], ROUTED_MODEL_HEADER),
        vec![MODEL]
    );
    let ids = header_values(&forwarded[0], REQUEST_ID_HEADER);
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert_ne!(ids[0], FORGED_ID);
    let gateway_ids: Vec<Option<String>> = setup
        .audit()
        .await
        .into_iter()
        .map(|record| record.request_id)
        .collect();
    assert_eq!(
        gateway_ids,
        vec![Some(ids[0].clone()), Some(ids[0].clone())]
    );

    let response = setup
        .gateway
        .client()
        .get(setup.gateway.url("/v1/models"))
        .bearer_auth(&token)
        .header(MODEL_GROUP_HEADER, GROUP)
        .header(ROUTED_MODEL_HEADER, MODEL)
        .header(REQUEST_ID_HEADER, FORGED_ID)
        .send()
        .await
        .expect("gateway answers");
    assert_eq!(response.status(), StatusCode::OK);
    let listed = setup.model_list.requests();
    assert_eq!(listed.len(), 1, "the model list route answered");
    assert!(header_values(&listed[0], MODEL_GROUP_HEADER).is_empty());
    assert!(header_values(&listed[0], ROUTED_MODEL_HEADER).is_empty());
    // The model list route receives the service's own new request id, which names the caller in
    // the gateway check's audit record, never the forged one.
    let ids = header_values(&listed[0], REQUEST_ID_HEADER);
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert_ne!(ids[0], FORGED_ID);
    assert_eq!(
        setup
            .audit()
            .await
            .last()
            .map(|record| record.request_id.clone()),
        Some(Some(ids[0].clone()))
    );
    assert_eq!(
        setup.model_server.request_count(),
        1,
        "no group server was reached"
    );

    // An API key: charged to its team, which has a budget.
    setup
        .database
        .execute(&format!(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
             VALUES ('team', '{API_KEY_TEAM}', 'day', 1000000000)"
        ))
        .await;
    let (status, body) = setup.chat_with(MODEL, None, Some(API_KEY)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(setup.model_server.request_count(), 2);
    let records = setup.audit().await;
    let key_records: Vec<_> = records
        .iter()
        .filter(|record| record.team.as_deref() == Some(API_KEY_TEAM))
        .collect();
    assert_eq!(key_records.len(), 2, "both checks of the key's request");
    assert!(
        key_records
            .iter()
            .all(|record| record.allowed && record.user.is_none())
    );
    let spent = poll_until(Duration::from_secs(15), Duration::from_millis(100), || {
        let pool = setup.pool.clone();
        async move {
            let client = pool.get().await.ok()?;
            let row = client
                .query_opt(
                    "SELECT u.spent_nanos FROM budget_usage u JOIN budgets b ON b.id = u.budget_id
                     WHERE b.owner_kind = 'team' AND b.owner_id = $1",
                    &[&API_KEY_TEAM],
                )
                .await
                .ok()??;
            Some(row.get::<_, i64>(0))
        }
    })
    .await;
    assert_eq!(
        spent,
        Some(25_000),
        "the key's request is charged to its team"
    );

    // A valid token and the known key together: agentgateway verifies both, and the companion
    // service refuses the request, because whose identity and budget count would be ambiguous.
    let (status, body) = setup.chat_with(MODEL, Some(&token), Some(API_KEY)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        setup.model_server.request_count(),
        2,
        "no server was reached"
    );
}

/// With the example identity provider's claim names, the caller's organization is recorded with
/// both checks, and the organization's budgets apply: a used-up organization budget refuses the
/// server attempt with 429.
#[tokio::test(flavor = "multi_thread")]
async fn the_example_realms_claims_name_the_organization_and_its_budgets_apply() {
    let setup = Setup::start().await;
    let token = setup.token("alice");
    let (status, body) = setup.chat(MODEL, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let client = setup.pool.get().await.expect("connection");
    let orgs: Vec<Option<String>> = client
        .query("SELECT org_id FROM audit_log ORDER BY id", &[])
        .await
        .expect("audit")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(orgs, vec![Some("acme".to_owned()), Some("acme".to_owned())]);

    setup
        .database
        .execute(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
             VALUES ('org', 'acme', 'month', 0)",
        )
        .await;
    let (status, body) = setup.chat(MODEL, Some(&token)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["budget"]["owner"], "organization");
    assert_eq!(setup.model_server.request_count(), 1);
}

/// A token whose team claim holds several values is charged to the first of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_team_claim_with_several_values_is_charged_to_the_first() {
    let setup = Setup::start().await;
    setup
        .database
        .execute(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos) VALUES
                 ('team', 'ml-platform', 'day', 1000000000),
                 ('team', 'other', 'day', 1000000000)",
        )
        .await;
    let mut claims = setup.issuer.standard_claims("alice");
    claims["team"] = json!(["ml-platform", "other"]);
    let token = setup
        .issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &claims)
        .expect("token");
    let (status, body) = setup.chat(MODEL, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let charged = poll_until(Duration::from_secs(15), Duration::from_millis(100), || {
        let pool = setup.pool.clone();
        async move {
            let client = pool.get().await.ok()?;
            let rows = client
                .query(
                    "SELECT b.owner_id, u.spent_nanos FROM budget_usage u
                     JOIN budgets b ON b.id = u.budget_id ORDER BY 1",
                    &[],
                )
                .await
                .ok()?;
            let rows: Vec<(String, i64)> =
                rows.iter().map(|row| (row.get(0), row.get(1))).collect();
            (!rows.is_empty()).then_some(rows)
        }
    })
    .await;
    assert_eq!(charged, Some(vec![("ml-platform".to_owned(), 25_000)]));
}

/// Behind agentgateway: a signed-in caller's first request creates their user, team, and
/// organization records; once the user is blocked their next request is refused with 403 at the
/// gateway check, recorded under their name, and reaches no server.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_request_creates_the_callers_records_and_a_blocked_user_is_refused() {
    let setup = Setup::start().await;
    let token = setup.token("alice");
    let user = format!("{}#alice", setup.issuer.issuer());
    let (status, body) = setup.chat(MODEL, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let client = setup.pool.get().await.expect("connection");
    let records: Vec<(String, String, String)> = client
        .query(
            "SELECT u.id, t.id, o.id FROM users u, teams t, organizations o",
            &[],
        )
        .await
        .expect("records")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(
        records,
        vec![(user.clone(), "blue".to_owned(), "acme".to_owned())]
    );

    client
        .execute("UPDATE users SET blocked = true WHERE id = $1", &[&user])
        .await
        .expect("block");
    let (status, body) = setup.chat(MODEL, Some(&token)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["type"], "blocked");
    assert_eq!(setup.model_server.request_count(), 1);
    let last = setup.audit().await.pop().expect("records");
    assert_eq!(
        (
            last.point.as_str(),
            last.user.as_deref(),
            last.status,
            last.reason.as_str()
        ),
        ("gateway", Some(user.as_str()), 403, "the user is blocked")
    );
}

/// A body larger than the gateway's body size limit is refused with 413 by the gateway check,
/// which records the refusal, and reaches no server.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_over_the_size_limit_is_refused_with_413() {
    let setup = Setup::start().await;
    let token = setup.token("alice");
    let response = setup
        .gateway
        .client()
        .post(setup.gateway.url("/v1/chat/completions"))
        .bearer_auth(&token)
        .json(&json!({
            "model": MODEL,
            "messages": [{"role": "user", "content": "x".repeat(BODY_LIMIT * 2)}],
        }))
        .send()
        .await
        .expect("gateway answers");
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body: Value = response.json().await.expect("a JSON refusal");
    assert_eq!(body["error"]["type"], "body_too_large", "{body}");
    assert_eq!(setup.model_server.request_count(), 0);
    let records = setup.audit().await;
    assert_eq!(records.len(), 1, "only the gateway check ran");
    assert_eq!(
        (
            records[0].point.as_str(),
            records[0].status,
            records[0].allowed
        ),
        ("gateway", 413, false)
    );
}

/// The server check refuses a request whose model, as the server's policy computes it, differs
/// from the model the gateway check routed on. Here the server's policy names another model, as a
/// body rewritten between the checks would.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_other_than_the_routed_one_is_refused_at_the_server_check() {
    let setup = Setup::start_with_server_model("'model-other'").await;
    let token = setup.token("alice");
    let (status, body) = setup.chat(MODEL, Some(&token)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["type"], "model_mismatch", "{body}");
    assert_eq!(setup.model_server.request_count(), 0);
    let records = setup.audit().await;
    let points: Vec<(&str, i16)> = records
        .iter()
        .map(|record| (record.point.as_str(), record.status))
        .collect();
    assert_eq!(points, [("gateway", 200), ("server", 400)]);
}
