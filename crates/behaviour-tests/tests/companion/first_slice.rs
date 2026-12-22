//! The first working slice, end to end: the pinned agentgateway image, the companion service
//! started from the example settings (`examples/companion/companion.toml`) with its own database,
//! the Cedar policy service loaded with the example policies (`examples/cedar`), and the example
//! one-dollar team budget those settings give. One chat model and one KServe model sit behind it.
//!
//! The policy service runs inside the test process from the `cedar-pdp` crate: the same schema
//! and policy loader and the same HTTP router its binary serves, without the command line.

use std::time::Duration;

use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::{Gateway, LISTENER_PORT, http_client};
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, TokenIssuer};
use behaviour_tests::kserve::KServeServer;
use behaviour_tests::model_server::ModelServer;
use behaviour_tests::wait::poll_until;
use companion::charging::REQUEST_ID_ATTRIBUTE;
use companion::check::input::{
    CHECK_CONTEXT, GATEWAY_CHECK, KEY_ENTRY, MODEL_ENTRY, SERVER_CONTEXT, TOKEN_ENTRY,
    TOKEN_TYPE_ENTRY,
};
use companion::config::{CedarSettings, Config, Policy};
use companion::{MODEL_GROUP_HEADER, REQUEST_ID_HEADER};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::policy::PolicyService;
use crate::support::Database;

const MODEL_RESOURCE: &str = "http://127.0.0.1:3000";
const CHAT_MODEL: &str = "general-chat";
const CHAT_GROUP: &str = "general";
const CHAT_SERVER: &str = "general-primary";
const KSERVE_MODEL: &str = "fraud-detector";
const KSERVE_GROUP: &str = "kserve-fraud";
const KSERVE_SERVER: &str = "kserve-fraud-primary";
const INFER_PATH: &str = "/v2/models/fraud-detector/infer";

/// The token type header, read from the raw token, as the example configuration sends it.
const TOKEN_TYPE_EXPRESSION: &str =
    r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ"#;

/// An `extAuthz` policy calling the companion service as the example configuration does.
pub(crate) fn check_policy(host: &str, context: Value, model: &str) -> Value {
    json!({
        "host": host,
        "failureMode": "deny",
        "protocol": {"grpc": {
            "context": context,
            "metadata": {
                MODEL_ENTRY: format!("{{'model': {model}}}"),
                TOKEN_ENTRY: "{'claims': jwt}",
                TOKEN_TYPE_ENTRY: format!("{{'typ': {TOKEN_TYPE_EXPRESSION}}}"),
                KEY_ENTRY: "{'apiKey': apiKey}",
            },
        }},
        "policies": {"http": {"requestTimeout": "300ms"}},
    })
}

/// Everything the slice runs.
struct Slice {
    database: Database,
    policy: PolicyService,
    stop_companion: Option<oneshot::Sender<()>>,
    companion: Option<JoinHandle<Result<(), companion::Error>>>,
    chat_server: ModelServer,
    kserve_server: KServeServer,
    issuer: TokenIssuer,
    gateway: Gateway,
    /// The companion service's HTTP port, on the test machine.
    companion_http: u16,
}

impl Drop for Slice {
    fn drop(&mut self) {
        if let Some(companion) = self.companion.take() {
            companion.abort();
        }
    }
}

impl Slice {
    async fn start() -> Self {
        Self::with_voice(None).await
    }

    async fn with_voice(voice: Option<String>) -> Self {
        let policy = PolicyService::start().await;

        // The example settings, with what only a test changes: free ports on all interfaces,
        // this test's database, the policy service's loopback address, no browser sign-in, and no
        // comparison with a gateway's metrics (there is none).
        let mut settings = Config::parse(include_str!(
            "../../../../examples/companion/companion.toml"
        ))
        .expect("the example settings are valid");
        // The example's models, approved as an admin would before using them.
        let models: Vec<(&str, &str)> = settings
            .model_groups
            .iter()
            .flat_map(|(group, models)| {
                models
                    .iter()
                    .map(move |model| (group.as_str(), model.as_str()))
            })
            .collect();
        let database = Database::migrated_with_models(&models).await;
        // The chat server reports 11 input and 7 output tokens. At these prices one request
        // costs $1.100007, more than the example's one-dollar budget. The KServe model has no
        // price.
        database
            .price(
                CHAT_MODEL,
                CHAT_SERVER,
                0,
                &[
                    ("input_text", json!({}), "100000"),
                    ("output", json!({}), "1"),
                ],
            )
            .await;
        if let Some(endpoint) = voice {
            settings.live_voice = Some(companion::realtime::Settings {
                model: CHAT_MODEL.into(),
                endpoint,
                max_seconds: 60.try_into().expect("positive"),
            });
            database
                .price(
                    CHAT_MODEL,
                    "realtime",
                    0,
                    &[
                        ("input_text", json!({}), "100000"),
                        ("output", json!({}), "1"),
                    ],
                )
                .await;
        }
        settings.listen.checks = "0.0.0.0:0".parse().expect("address");
        settings.listen.cost_reports = "0.0.0.0:0".parse().expect("address");
        settings.listen.http = "0.0.0.0:0".parse().expect("address");
        if let Some(admin) = settings.admin.as_mut() {
            admin.listen = "127.0.0.1:0".parse().expect("address");
            // Browser sign-in needs Keycloak and its client secret; the Compose tests cover it.
            admin.browser_sign_in = None;
        }
        settings.database.url = database.url.clone();
        settings.database.pool_size = 16;
        settings.database.audit_writers = 2;
        settings.reconciliation = None;
        let Policy::Cedar(cedar) = &settings.policy else {
            panic!("the example settings ask the Cedar policy service");
        };
        settings.policy = Policy::Cedar(CedarSettings {
            url: format!("http://{}", policy.address),
            ..cedar.clone()
        });
        // In live voice deployments the socket may reach a different instance from the checks.
        let relay = if settings.live_voice.is_some() {
            let instance = companion::server::start(settings.clone(), std::future::pending())
                .await
                .expect("voice relay");
            crate::support::wait_until_ready(&instance).await;
            Some(instance.http.port())
        } else {
            None
        };
        let (stop_companion, stopped) = oneshot::channel::<()>();
        let started = companion::server::start(settings, async {
            let _ = stopped.await;
        })
        .await
        .expect("the companion service starts");
        let readyz = format!("http://127.0.0.1:{}/readyz", started.http.port());
        let client = http_client();
        let ready = poll_until(Duration::from_secs(30), Duration::from_millis(100), || {
            let request = client.get(&readyz);
            async move {
                let response = request.send().await.ok()?;
                response.status().is_success().then_some(())
            }
        })
        .await;
        assert!(ready.is_some(), "the companion service never became ready");

        let host = address_from_gateway(started.checks.port());
        let chat_server = ModelServer::start().await.expect("chat server");
        let kserve_server = KServeServer::start().await.expect("KServe server");
        let issuer = TokenIssuer::start().await.expect("issuer");
        let gateway = Gateway::start(json!({
            "frontendPolicies": {"accessLog": {
                "add": {REQUEST_ID_ATTRIBUTE: format!("request.headers[\"{REQUEST_ID_HEADER}\"]")},
                "otlp": {
                    "host": address_from_gateway(started.cost_reports.port()),
                    "protocol": "grpc",
                },
            }},
            "gateways": {"default": {
                "port": LISTENER_PORT,
                "jwtAuth": {
                    "mode": "optional",
                    "issuer": issuer.issuer(),
                    "audiences": [MODEL_RESOURCE],
                    "jwks": {"url": issuer.jwks_url_from_gateway()},
                },
                "extAuthz": check_policy(
                    &host,
                    json!({CHECK_CONTEXT: GATEWAY_CHECK}),
                    "json(request.body).model",
                ),
            }},
            "routes": [{
                // The model list and KServe's server-level paths, served by the companion
                // service, as in the example configuration.
                "name": "companion-paths",
                "matches": [
                    {"path": {"exact": "/v1/realtime"}},
                    {"path": {"exact": "/v1/models"}},
                    {"path": {"exact": "/models"}},
                    {"path": {"exact": "/v2"}},
                    {"path": {"exact": "/v2/health/live"}},
                    {"path": {"exact": "/v2/health/ready"}},
                ],
                "backends": [{"host": address_from_gateway(relay.unwrap_or(started.http.port()))}],
            }, {
                "name": CHAT_GROUP,
                "matches": [{
                    "path": {"pathPrefix": "/v1/"},
                    "headers": [{"name": MODEL_GROUP_HEADER, "value": {"exact": CHAT_GROUP}}],
                }],
                // As in the example configuration: the Responses API is translated to chat
                // completions for this server, which accepts only those.
                "policies": {"ai": {"routes": {
                    "/v1/chat/completions": "completions",
                    "/v1/responses": "responses",
                }}},
                "backends": [{"ai": {"groups": [{"providers": [{
                    "name": CHAT_SERVER,
                    "provider": {"custom": {"formats": [{"type": "completions"}]}},
                    "hostOverride": chat_server.address_from_gateway(),
                    "policies": {"extAuthz": check_policy(
                        &host,
                        json!({SERVER_CONTEXT: CHAT_SERVER}),
                        "llm.requestModel",
                    )},
                }]}]}}],
            }, {
                "name": KSERVE_GROUP,
                "matches": [{
                    "path": {"pathPrefix": "/v2/"},
                    "headers": [{"name": MODEL_GROUP_HEADER, "value": {"exact": KSERVE_GROUP}}],
                }],
                "backends": [{"ai": {"groups": [{"providers": [{
                    "name": KSERVE_SERVER,
                    "provider": {"custom": {}},
                    "hostOverride": kserve_server.address_from_gateway(),
                    "policies": {
                        "ai": {"routes": {"*": "passthrough"}},
                        "extAuthz": check_policy(
                            &host,
                            json!({SERVER_CONTEXT: KSERVE_SERVER}),
                            "request.path.split('/')[3]",
                        ),
                    },
                }]}]}}],
            }],
        }))
        .await
        .expect("gateway");
        Self {
            database,
            policy,
            stop_companion: Some(stop_companion),
            companion: Some(started.finished),
            chat_server,
            kserve_server,
            issuer,
            gateway,
            companion_http: started.http.port(),
        }
    }

    /// An access token for `subject`, with the claims the example identity provider gives.
    fn token(&self, subject: &str, team: &str, organization: &str, roles: &[&str]) -> String {
        let mut claims = self.issuer.standard_claims(subject);
        claims["aud"] = json!(MODEL_RESOURCE);
        claims["team"] = json!(team);
        claims["organization"] = json!(organization);
        // Keycloak leaves the claim out when the user has no role.
        if !roles.is_empty() {
            claims["roles"] = json!(roles);
        }
        self.issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token")
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> (StatusCode, Value) {
        let response = request.send().await.expect("gateway answers");
        let status = response.status();
        let body = response.text().await.expect("body");
        (
            status,
            serde_json::from_str(&body).unwrap_or(Value::String(body)),
        )
    }

    async fn chat(&self, token: &str) -> (StatusCode, Value) {
        self.send(
            self.gateway
                .client()
                .post(self.gateway.url("/v1/chat/completions"))
                .bearer_auth(token)
                .json(
                    &json!({"model": CHAT_MODEL, "messages": [{"role": "user", "content": "Hi"}]}),
                ),
        )
        .await
    }

    /// A Responses API request for `model`, streamed when `stream` is set. A streamed answer is
    /// returned as text.
    async fn responses(&self, token: &str, model: &str, stream: bool) -> (StatusCode, Value) {
        self.send(
            self.gateway
                .client()
                .post(self.gateway.url("/v1/responses"))
                .bearer_auth(token)
                .json(&json!({"model": model, "input": "Hi", "stream": stream})),
        )
        .await
    }

    /// The action each audit record names, oldest first.
    async fn actions(&self) -> Vec<Option<String>> {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query("SELECT action FROM audit_log ORDER BY id", &[])
            .await
            .expect("audit rows")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    async fn infer(&self, token: &str) -> (StatusCode, Value) {
        self.send(
            self.gateway
                .client()
                .post(self.gateway.url(INFER_PATH))
                .bearer_auth(token)
                .json(&json!({"inputs": [{
                    "name": "input-0", "shape": [1], "datatype": "FP32", "data": [1.5],
                }]})),
        )
        .await
    }

    /// The model list at `path` through the gateway, as the caller with `token` sees it: the
    /// status, and the model names when the answer is a list.
    async fn models(&self, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut request = self.gateway.client().get(self.gateway.url(path));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let (status, body) = self.send(request).await;
        match body["data"].as_array() {
            Some(models) if body["object"] == "list" => (
                status,
                models.iter().map(|model| model["id"].clone()).collect(),
            ),
            _ => (status, body),
        }
    }

    /// The audit records so far, oldest first.
    async fn audit(&self) -> Vec<AuditRow> {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query(
                "SELECT request_id, point, server_label, user_id, model, allowed, status, reason,
                        policy_version, policy_reason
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
                model: row.get(4),
                allowed: row.get(5),
                status: row.get(6),
                reason: row.get(7),
                policy_version: row.get(8),
                policy_reason: row.get(9),
            })
            .collect()
    }

    /// Waits until the request with `request_id` has been charged, and returns the charge.
    async fn charged(&self, request_id: &str) -> Option<i64> {
        poll_until(Duration::from_secs(15), Duration::from_millis(100), || {
            let pool = self.database.pool.clone();
            let request_id = request_id.to_owned();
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
        .await
    }

    /// Stops the companion service and checks it stopped cleanly.
    async fn stop_companion(&mut self) {
        if let Some(stop) = self.stop_companion.take() {
            let _ = stop.send(());
        }
        if let Some(companion) = self.companion.take() {
            companion
                .await
                .expect("task")
                .expect("the companion service stopped cleanly");
        }
    }
}

/// The model list through the gateway shows each caller only the models the example Cedar rules
/// let them use, chat and KServe models alike, from one batch question to the policy service per
/// list, and records the decision. alice (team ml-platform, researcher) sees all four models;
/// dave (team support, no role) sees only the general ones. A request without sign-in is refused
/// at the gateway check. Asked directly, without a request id the gateway check handed out, or
/// with one already used for a list, the companion service refuses with 403. While the policy
/// service is down the list is refused with 503, as every check is.
#[tokio::test(flavor = "multi_thread")]
async fn the_model_list_shows_each_caller_only_the_models_they_may_use() {
    let mut slice = Slice::start().await;
    let alice = slice.token("alice", "ml-platform", "acme", &["researcher"]);
    let dave = slice.token("dave", "support", "globex", &[]);
    let version = slice.policy.version.clone();

    let everything = json!([
        "fraud-detector",
        "frontier-large",
        "general-chat",
        "general-embed"
    ]);
    let general = json!(["general-chat", "general-embed"]);
    for path in ["/v1/models", "/models"] {
        assert_eq!(
            slice.models(path, Some(&alice)).await,
            (StatusCode::OK, everything.clone()),
            "{path}"
        );
        assert_eq!(
            slice.models(path, Some(&dave)).await,
            (StatusCode::OK, general.clone()),
            "{path}"
        );
    }
    let (status, body) = slice.models("/v1/models", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // Each list is a gateway check and one list record per model under the same request id,
    // naming the caller, the action, whether the model was shown, the policy service's reason,
    // and the policies' version.
    let client = slice.database.pool.get().await.expect("connection");
    let rows = client
        .query(
            "SELECT request_id, point, action, user_id, roles::text, model, allowed, status,
                    coalesce(policy_version, '-'), coalesce(policy_reason, '-'),
                    decision_id IS NOT NULL
             FROM audit_log ORDER BY id",
            &[],
        )
        .await
        .expect("audit rows");
    let alice_user = format!("{}#alice", slice.issuer.issuer());
    let dave_user = format!("{}#dave", slice.issuer.issuer());
    let request_ids: Vec<Option<String>> = rows.iter().map(|row| row.get(0)).collect();
    let summary: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.get::<_, &str>(1),
                row.get::<_, Option<&str>>(2),
                row.get::<_, Option<String>>(3),
                row.get::<_, Option<&str>>(4),
                row.get::<_, Option<&str>>(5),
                row.get::<_, bool>(6),
                row.get::<_, i16>(7),
                row.get::<_, &str>(8),
                row.get::<_, &str>(9),
                row.get::<_, bool>(10),
            )
        })
        .collect();
    let list = |user: &str, roles: &'static str, shown: [bool; 4]| {
        let mut records = vec![(
            "gateway",
            Some("list_models"),
            Some(user.to_owned()),
            Some(roles),
            None,
            true,
            200,
            "-",
            "-",
            true,
        )];
        for (model, shown) in [
            "fraud-detector",
            "frontier-large",
            "general-chat",
            "general-embed",
        ]
        .into_iter()
        .zip(shown)
        {
            records.push((
                "list",
                Some("list"),
                Some(user.to_owned()),
                Some(roles),
                Some(model),
                shown,
                200,
                version.as_str(),
                if shown {
                    "permitted"
                } else {
                    "no_permitting_policy"
                },
                true,
            ));
        }
        records
    };
    // Compared by request, each request's records in any order: two audit writers may commit a
    // list's records and the next gateway check's in either order.
    let mut expected = Vec::new();
    for _ in 0..2 {
        expected.push(list(&alice_user, r#"["researcher"]"#, [true; 4]));
        expected.push(list(&dave_user, "[]", [false, false, true, true]));
    }
    // The request without sign-in: refused at the gateway check, before any caller is known.
    expected.push(vec![(
        "gateway",
        Some("list_models"),
        None,
        None,
        None,
        false,
        401,
        "-",
        "-",
        true,
    )]);
    let mut by_request: std::collections::BTreeMap<_, Vec<_>> = std::collections::BTreeMap::new();
    for (id, record) in request_ids.iter().zip(summary) {
        by_request.entry(id.clone()).or_default().push(record);
    }
    let mut requests: Vec<_> = by_request.into_values().collect();
    for records in requests.iter_mut().chain(expected.iter_mut()) {
        records.sort();
    }
    requests.sort();
    expected.sort();
    assert_eq!(requests, expected);

    // Straight to the companion service, past the gateway: without a request id, with one no
    // gateway check handed out, or with one whose list was already served, the list is refused.
    let direct = format!("http://127.0.0.1:{}/v1/models", slice.companion_http);
    let used = request_ids
        .iter()
        .flatten()
        .next()
        .cloned()
        .expect("request id");
    let made_up = "0123456789abcdef0123456789abcdef".to_owned();
    for id in [None, Some(made_up), Some(used)] {
        let mut request = http_client().get(&direct);
        if let Some(id) = &id {
            request = request.header(REQUEST_ID_HEADER, id);
        }
        let (status, body) = slice.send(request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{id:?}: {body}");
        assert_eq!(body["error"]["type"], "forbidden", "{id:?}");
    }

    // The policy service stops: the gateway check of a list asks it nothing, but the list does,
    // so it is refused with 503.
    slice.policy.stop().await;
    let (status, body) = slice.models("/v1/models", Some(&alice)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["type"], "check_unavailable");

    slice.stop_companion().await;
}

/// KServe's metadata, readiness, and health paths through the gateway. Per model
/// (`/v2/models/{name}`, `.../ready`), they go to the model's server group after Cedar's `list`
/// action at both checks: alice gets the server's answers, dave, whom the example rules do not
/// allow the model, is refused with 403 at the gateway check and reaches no server. Server-level
/// (`/v2`, `/v2/health/live`, `/v2/health/ready`), they name no model: every signed-in caller gets
/// the companion service's answer, and a caller without sign-in is refused with 401. A request
/// that does not read them is refused with 405. None of them is charged. Asked directly, without
/// a request id the gateway check handed out or with one already used, the companion service
/// refuses with 403.
#[tokio::test(flavor = "multi_thread")]
async fn kserve_metadata_readiness_and_health_paths_check_access() {
    let mut slice = Slice::start().await;
    let alice = slice.token("alice", "ml-platform", "acme", &["researcher"]);
    let dave = slice.token("dave", "support", "globex", &[]);
    let get = |path: &str, token: Option<&str>| {
        let mut request = slice.gateway.client().get(slice.gateway.url(path));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        request
    };

    // Per model, through the KServe server group.
    let (status, body) = slice
        .send(get("/v2/models/fraud-detector", Some(&alice)))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "fraud-detector");
    let (status, body) = slice
        .send(get("/v2/models/fraud-detector/ready", Some(&alice)))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ready"], true);
    assert_eq!(slice.kserve_server.requests().len(), 2);
    for path in [
        "/v2/models/fraud-detector",
        "/v2/models/fraud-detector/ready",
    ] {
        let (status, body) = slice.send(get(path, Some(&dave))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        let (status, body) = slice.send(get(path, None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
    }
    assert_eq!(
        slice.kserve_server.requests().len(),
        2,
        "no server was tried"
    );

    // Server-level, answered by the companion service.
    for token in [&alice, &dave] {
        let (status, body) = slice.send(get("/v2", Some(token))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "agentgateway-plus-plugins", "{body}");
        assert_eq!(body["extensions"], json!([]), "{body}");
        assert!(body["version"].is_string(), "{body}");
        let (status, body) = slice.send(get("/v2/health/live", Some(token))).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"live": true})));
        let (status, body) = slice.send(get("/v2/health/ready", Some(token))).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"ready": true})));
    }
    for path in ["/v2", "/v2/health/live", "/v2/health/ready"] {
        let (status, body) = slice.send(get(path, None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
    }
    let (status, body) = slice
        .send(
            slice
                .gateway
                .client()
                .post(slice.gateway.url("/v2/health/live"))
                .bearer_auth(&alice),
        )
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{body}");
    assert_eq!(
        slice.kserve_server.requests().len(),
        2,
        "no server was tried"
    );

    // The gateway checks are recorded with their actions; nothing is charged.
    let client = slice.database.pool.get().await.expect("connection");
    let rows = client
        .query(
            "SELECT point, coalesce(action, '-'), coalesce(model, '-'), allowed, status
             FROM audit_log WHERE allowed ORDER BY id",
            &[],
        )
        .await
        .expect("audit rows");
    let allowed: Vec<(String, String, String)> = rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    let model_check = |point: &str| {
        (
            point.to_owned(),
            "list".to_owned(),
            "fraud-detector".to_owned(),
        )
    };
    let server_status = (
        "gateway".to_owned(),
        "server_status".to_owned(),
        "-".to_owned(),
    );
    let mut expected = vec![
        model_check("gateway"),
        model_check("server"),
        model_check("gateway"),
        model_check("server"),
    ];
    expected.extend(std::iter::repeat_n(server_status, 7));
    assert_eq!(allowed, expected);
    // The usage reports of these requests arrive within seconds; none may be charged.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let charges: i64 = client
        .query_one("SELECT count(*) FROM charges", &[])
        .await
        .expect("count")
        .get(0);
    assert_eq!(
        charges, 0,
        "metadata, readiness, and health calls are not charged"
    );

    // Straight to the companion service, past the gateway.
    let used: String = client
        .query_one(
            "SELECT request_id FROM audit_log WHERE action = 'server_status' ORDER BY id LIMIT 1",
            &[],
        )
        .await
        .expect("a server-level request")
        .get(0);
    let made_up = "0123456789abcdef0123456789abcdef".to_owned();
    let direct = format!("http://127.0.0.1:{}/v2/health/ready", slice.companion_http);
    for id in [None, Some(made_up), Some(used)] {
        let mut request = http_client().get(&direct);
        if let Some(id) = &id {
            request = request.header(REQUEST_ID_HEADER, id);
        }
        let (status, body) = slice.send(request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{id:?}: {body}");
        assert_eq!(body["error"]["type"], "forbidden", "{id:?}");
    }

    slice.stop_companion().await;
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuditRow {
    request_id: Option<String>,
    point: String,
    server_label: Option<String>,
    user: Option<String>,
    model: Option<String>,
    allowed: bool,
    status: i16,
    reason: String,
    policy_version: Option<String>,
    policy_reason: Option<String>,
}

/// The first slice: a signed-in caller allowed by the example Cedar rules reaches the chat model
/// and the KServe model; a caller the KServe rule does not allow is refused with 403 at the
/// gateway check, before any server is reached; the example one-dollar team budget refuses with
/// 429 once a charged request has used it up; and every decision is in the audit log with the
/// version of the policies that made it. Then the policy service stops, and every request is
/// refused with 503 before reaching a server.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_slice_runs_end_to_end_and_refuses_when_the_policy_service_is_down() {
    let mut slice = Slice::start().await;
    // alice: team ml-platform (which has the one-dollar budget), with the researcher role.
    let alice = slice.token("alice", "ml-platform", "acme", &["researcher"]);
    // dave: team support, no role, so the KServe rule does not allow him.
    let dave = slice.token("dave", "support", "globex", &[]);
    let alice_user = format!("{}#alice", slice.issuer.issuer());
    let version = slice.policy.version.clone();

    // alice reaches the KServe model and the chat model. The KServe request goes first: the
    // chat is priced above her whole budget, and once its charge lands, further requests are
    // refused.
    let (status, body) = slice.infer(&alice).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "alice runs the KServe model: {body}"
    );
    assert_eq!(slice.kserve_server.requests().len(), 1);
    let infer_id = slice.kserve_server.requests()[0]
        .header(REQUEST_ID_HEADER)
        .expect("the KServe server receives the request id")
        .to_owned();
    let (status, body) = slice.chat(&alice).await;
    assert_eq!(status, StatusCode::OK, "alice chats: {body}");
    let chat_id = slice.chat_server.requests()[0]
        .header(REQUEST_ID_HEADER)
        .expect("the chat server receives the request id")
        .to_owned();

    // dave may chat (everyone may use the general models), but not run the KServe model: the
    // gateway check refuses him, and no KServe server is reached.
    let (status, body) = slice.chat(&dave).await;
    assert_eq!(status, StatusCode::OK, "dave chats: {body}");
    let (status, body) = slice.infer(&dave).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["type"], "forbidden");
    assert_eq!(
        slice.kserve_server.requests().len(),
        1,
        "no server was tried"
    );

    let records = slice.audit().await;
    let allowed = |point: &str, label: Option<&str>, user: &str, model: &str| {
        (
            point.to_owned(),
            label.map(str::to_owned),
            Some(user.to_owned()),
            Some(model.to_owned()),
            true,
            200,
            Some(version.clone()),
            Some("permitted".to_owned()),
        )
    };
    let dave_user = format!("{}#dave", slice.issuer.issuer());
    let summary: Vec<_> = records
        .iter()
        .map(|record| {
            (
                record.point.clone(),
                record.server_label.clone(),
                record.user.clone(),
                record.model.clone(),
                record.allowed,
                record.status,
                record.policy_version.clone(),
                record.policy_reason.clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            allowed("gateway", None, &alice_user, KSERVE_MODEL),
            allowed("server", Some(KSERVE_SERVER), &alice_user, KSERVE_MODEL),
            allowed("gateway", None, &alice_user, CHAT_MODEL),
            allowed("server", Some(CHAT_SERVER), &alice_user, CHAT_MODEL),
            allowed("gateway", None, &dave_user, CHAT_MODEL),
            allowed("server", Some(CHAT_SERVER), &dave_user, CHAT_MODEL),
            (
                "gateway".to_owned(),
                None,
                Some(dave_user.clone()),
                Some(KSERVE_MODEL.to_owned()),
                false,
                403,
                Some(version.clone()),
                Some("no_permitting_policy".to_owned()),
            ),
        ]
    );
    assert_eq!(records[2].request_id.as_deref(), Some(chat_id.as_str()));
    assert_eq!(records[6].reason, "the policy does not allow the request");

    // alice's chat request costs more than her team's one-dollar budget. Once it is charged,
    // the server check refuses her next requests with 429, for either model.
    let charge = slice.charged(&chat_id).await.expect("the chat is charged");
    assert!(charge >= 1_000_000_000, "{charge}");
    // Her inference call is counted per request, but its model has no price: it costs nothing
    // and its request is recorded as unpriced usage.
    assert_eq!(slice.charged(&infer_id).await, Some(0));
    let unpriced: String = slice
        .database
        .pool
        .get()
        .await
        .expect("connection")
        .query_one(
            "SELECT usage_kind || ' ' || quantity || ' ' || reason FROM unpriced_usage
             WHERE request_id = $1",
            &[&infer_id],
        )
        .await
        .expect("the inference call is unpriced")
        .get(0);
    assert!(unpriced.starts_with("requests 1 no_"), "{unpriced}");
    let (status, body) = slice.chat(&alice).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["type"], "budget_exceeded");
    let (status, body) = slice.infer(&alice).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(
        slice.chat_server.request_count(),
        2,
        "alice's first and dave's"
    );
    assert_eq!(slice.kserve_server.requests().len(), 1);
    let records = slice.audit().await;
    let refusals: Vec<_> = records[7..]
        .iter()
        .map(|record| (record.point.as_str(), record.status))
        .collect();
    assert_eq!(
        refusals,
        [
            ("gateway", 200),
            ("server", 429),
            ("gateway", 200),
            ("server", 429)
        ]
    );
    assert!(
        records
            .iter()
            .all(|record| record.policy_version.as_deref() == Some(version.as_str())),
        "every decision names the policies' version: {records:?}"
    );

    // The policy service stops: every request is refused with 503 at the gateway check, whoever
    // asks and whatever the model, and no server is reached.
    slice.policy.stop().await;
    for (what, (status, body)) in [
        ("dave chats", slice.chat(&dave).await),
        ("dave runs the KServe model", slice.infer(&dave).await),
        ("alice chats", slice.chat(&alice).await),
    ] {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {body}");
        assert_eq!(body["error"]["type"], "check_unavailable", "{what}");
    }
    assert_eq!(slice.chat_server.request_count(), 2);
    assert_eq!(slice.kserve_server.requests().len(), 1);
    let records = slice.audit().await;
    let down: Vec<_> = records[11..]
        .iter()
        .map(|record| {
            (
                record.point.as_str(),
                record.status,
                record.reason.as_str(),
                record.policy_version.clone(),
                record.policy_reason.clone(),
            )
        })
        .collect();
    assert_eq!(
        down,
        vec![("gateway", 503, "the policy stage failed", None, None); 3]
    );

    slice.stop_companion().await;
}

/// The Responses API end to end: alice's streamed request reaches the chat model's group (as a
/// chat completion, which agentgateway translates), both checks record the `responses` action,
/// and it is charged from the usage agentgateway reports, more than her team's one-dollar budget,
/// so her next Responses request is refused with 429 at the server check, as a chat would be. The
/// example Cedar rules let only researchers use the KServe model, and not through the Responses
/// API: dave's Responses request for it is refused with 403 at the gateway check.
#[tokio::test(flavor = "multi_thread")]
async fn responses_api_requests_are_checked_charged_and_budgeted() {
    let slice = Slice::start().await;
    let alice = slice.token("alice", "ml-platform", "acme", &["researcher"]);
    let dave = slice.token("dave", "support", "globex", &[]);

    let (status, body) = slice.responses(&alice, CHAT_MODEL, true).await;
    assert_eq!(status, StatusCode::OK, "alice's streamed request: {body}");
    let text = body.as_str().expect("an event stream");
    assert!(text.contains("response.completed"), "{text}");
    let received = slice.chat_server.requests();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].path, "/v1/chat/completions");
    let request_id = received[0]
        .header(REQUEST_ID_HEADER)
        .expect("the chat server receives the request id")
        .to_owned();
    assert_eq!(
        slice.actions().await,
        [Some("responses".to_owned()), Some("responses".to_owned())],
        "both checks record the responses action"
    );
    // 11 input tokens at $100,000 and 7 output tokens at $1 per million: $1.100007.
    assert_eq!(slice.charged(&request_id).await, Some(1_100_007_000));

    let (status, body) = slice.responses(&alice, CHAT_MODEL, false).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["type"], "budget_exceeded", "{body}");

    let (status, body) = slice.responses(&dave, KSERVE_MODEL, false).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["type"], "forbidden", "{body}");
    assert_eq!(slice.chat_server.request_count(), 1, "only alice's first");
    assert!(slice.kserve_server.requests().is_empty());

    let records = slice.audit().await;
    let summary: Vec<_> = records
        .iter()
        .map(|record| (record.point.as_str(), record.status))
        .collect();
    assert_eq!(
        summary,
        [
            ("gateway", 200),
            ("server", 200),
            ("gateway", 200),
            ("server", 429),
            ("gateway", 403),
        ]
    );
}

/// Two responses with five and eight input tokens carry the team past its one-dollar limit.
#[tokio::test(flavor = "multi_thread")]
async fn live_voice_charges_each_response_and_stops_at_the_team_budget() {
    use behaviour_tests::media_server::RealtimeServer;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Error, Message, client::IntoClientRequest},
    };

    let provider = RealtimeServer::start().await.expect("voice server");
    let slice = Slice::with_voice(Some(provider.local_endpoint())).await;
    let url = slice
        .gateway
        .url("/v1/realtime?model=general-chat")
        .replacen("http://", "ws://", 1);
    assert!(matches!(connect_async(&url).await, Err(Error::Http(r)) if r.status() == 401));
    let token = slice.token("alice", "ml-platform", "acme", &["researcher"]);
    let request = || {
        let mut request = url.as_str().into_client_request().expect("voice URL");
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {token}").parse().expect("header"),
        );
        request
    };
    let (mut socket, _) = connect_async(request()).await.expect("approved session");
    assert_eq!(provider.targets(), ["/v1/realtime?model=general-chat"]);
    socket
        .send(Message::text(json!({"type":"response.create"}).to_string()))
        .await
        .expect("request");
    let client = slice.database.pool.get().await.expect("connection");
    for _ in 0..2 {
        let frame = tokio::time::timeout(Duration::from_secs(8), socket.next())
            .await
            .expect("response deadline")
            .expect("response")
            .expect("message");
        let event: Value = serde_json::from_str(frame.to_text().expect("text")).expect("event");
        assert_eq!(event["type"], "response.done");
    }
    let error = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("budget deadline")
        .expect("error frame")
        .expect("message");
    let error: Value = serde_json::from_str(error.to_text().expect("text")).expect("error");
    assert_eq!(error["error"]["type"], "budget_exceeded");
    assert!(error["error"]["budget"]["resets_at"].is_string());
    let rows = client
        .query(
            "SELECT c.cost_nanos FROM charges c
         JOIN audit_log a ON a.request_id = split_part(c.request_id, ':', 1)
         WHERE a.point='server' AND a.allowed AND a.action='realtime'
         AND a.server_label='realtime' AND c.price_version_id IS NOT NULL
         AND c.team_id='ml-platform' AND c.model_group='general'
         ORDER BY c.cost_nanos",
            &[],
        )
        .await
        .expect("billed responses");
    assert_eq!(
        rows.iter()
            .map(|row| row.get::<_, i64>(0))
            .collect::<Vec<_>>(),
        [500_003_000, 800_006_000]
    );
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("closed at budget"),
        Some(Ok(Message::Close(_))) | None
    ));
    assert!(matches!(connect_async(request()).await, Err(Error::Http(r)) if r.status()==429));
    let refusal = client
        .query_one(
            "SELECT count(*) FROM audit_log a JOIN realtime_sessions s USING (request_id)
        WHERE a.point='server' AND a.action='realtime' AND NOT a.allowed AND a.status=429",
            &[],
        )
        .await
        .expect("session refusal");
    assert_eq!(refusal.get::<_, i64>(0), 1);
}
