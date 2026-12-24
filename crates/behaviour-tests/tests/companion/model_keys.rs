//! API keys made in the companion, on every model API: two companion instances sharing one
//! Postgres, the Cedar policy service with the example policies, and the pinned agentgateway
//! running the example gateway configuration, with only the addresses changed. The KServe servers
//! here need no user token, so the example's token exchange is left out for them; the premium
//! server keeps it.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, Uri};
use axum::response::IntoResponse;
use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, DEFAULT_AUDIENCE, TokenIssuer};
use behaviour_tests::kserve::KServeServer;
use behaviour_tests::media_server::RealtimeServer;
use behaviour_tests::wait::poll_until;
use companion::check::input::build::check_request;
use companion::check::input::{
    CHECK_CONTEXT, GATEWAY_CHECK, MODEL_ENTRY, SERVER_CONTEXT, SERVER_IDENTITY_ENTRY,
};
use companion::keys::KEY_PREFIX;
use envoy_types::ext_authz::v3::pb::{CheckRequest, HttpResponse};
use envoy_types::pb::envoy::service::auth::v3::authorization_client::AuthorizationClient;
use futures_util::{SinkExt, StreamExt};
use reqwest::{Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::foundations::Instance;
use crate::policy::PolicyService;
use crate::support::{Database, config_with_policy, random_secret};
use crate::upgrade::Captured;

/// The model API's own address, which the example names as a token audience.
const RESOURCE: &str = "http://127.0.0.1:3000";
const ADMIN_RESOURCE: &str = "https://admin.example";
const EXAMPLE_CONFIG: &str = include_str!("../../../../examples/agentgateway/config.yaml");
const EXAMPLE_JWKS_URL: &str = "http://keycloak:8080/realms/agw-plus/protocol/openid-connect/certs";

/// The models of the general group, which the example settings and this test register.
const GENERAL: [&str; 5] = [
    "general-chat",
    "general-embed",
    "painter",
    "voice",
    "whisper",
];

const BOUNDARY: &str = "agw-plus-key-boundary";

/// What a model server received: the path, and every header and the body as one text.
type Received = Arc<Mutex<Vec<(String, String)>>>;

#[derive(Clone, Copy)]
struct Setup {
    /// Whether callers can also sign in with an identity provider.
    sign_in: bool,
    /// A second gateway, asking the second instance.
    both: bool,
}

const SIGN_IN: Setup = Setup {
    sign_in: true,
    both: false,
};

struct Deployment {
    database: Database,
    issuer: TokenIssuer,
    _policy: PolicyService,
    instances: [Instance; 2],
    /// The first asks the first instance; a second, if asked for, the second.
    gateways: Vec<Gateway>,
    received: Received,
    kserve: KServeServer,
    voice: RealtimeServer,
    _upstream: tokio::task::JoinHandle<()>,
}

/// A model server that answers every API with full usage and keeps what it was sent.
async fn upstream(received: Received) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0))
        .await
        .expect("bind the model server");
    let port = listener.local_addr().expect("an address").port();
    let app = Router::new()
        .fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
            let received = received.clone();
            async move {
                let sent = format!("{headers:?} {}", String::from_utf8_lossy(&body));
                received
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((uri.path().to_owned(), sent));
                if uri.path().ends_with("/images/edits") {
                    return axum::Json(json!({"created": 1, "data": [{"b64_json": "aW1hZ2U="}]}))
                        .into_response();
                }
                behaviour_tests::usage_server::answer(uri, body).await
            }
        })
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024));
    let task = tokio::spawn(async move {
        // Serves until the test ends; a serve error fails the test's requests.
        let _ = axum::serve(listener, app).await;
    });
    (port, task)
}

/// The example gateway configuration with its addresses changed to this test's.
fn gateway_config(
    instance: &Instance,
    issuer: &TokenIssuer,
    upstream: u16,
    kserve: &KServeServer,
    sign_in: bool,
) -> String {
    let mut config = EXAMPLE_CONFIG.to_owned();
    let mut replace = |old: &str, new: &str| {
        assert!(config.contains(old), "the example has no {old:?}");
        config = config.replace(old, new);
    };
    let test_host = behaviour_tests::HOST_FROM_GATEWAY;
    replace(EXAMPLE_JWKS_URL, &issuer.jwks_url_from_gateway());
    replace(
        "issuer: http://keycloak:8080/realms/agw-plus",
        &format!("issuer: {}", issuer.issuer()),
    );
    replace(
        "host: keycloak:8080",
        &format!("host: {}", issuer.address_from_gateway()),
    );
    let started = &instance.started;
    replace(
        "      9000: 9000\n      9100: 9100\n      9200: 9200\n",
        &format!(
            "      9000: {}\n      9100: {}\n      9200: {}\n",
            started.checks.port(),
            started.http.port(),
            started.admin.expect("an admin interface").port()
        ),
    );
    for name in ["companion-1", "companion-2"] {
        replace(
            &format!("hostname: {name}\n"),
            &format!("hostname: {test_host}\n"),
        );
    }
    replace(
        "otel-collector:4317",
        &address_from_gateway(instance.cost_reports_port()),
    );
    for server in [
        "mock-model-general-primary:8000",
        "mock-model-general-fallback:8000",
        "mock-model-premium:8000",
    ] {
        replace(server, &address_from_gateway(upstream));
    }
    for server in ["kserve-fraud-primary", "kserve-fraud-fallback"] {
        replace(
            &format!("hostOverride: {server}:8080"),
            &format!("hostOverride: {}", kserve.address_from_gateway()),
        );
        replace(
            &format!(
                "            backendAuth:
              oauthTokenExchange:
                host: {}
                path: /realms/agw-plus/protocol/openid-connect/token
                subjectToken:
                  source: {{expression: jwt.rawToken.unredacted()}}
                audiences: [{server}]
                clientAuth: *gateway-client
",
                issuer.address_from_gateway()
            ),
            "",
        );
    }
    if !sign_in {
        let from = config.find("    jwtAuth:\n").expect("token sign-in");
        let to = config
            .find("    # The gateway check, which runs on every request")
            .expect("the gateway check");
        config.replace_range(from..to, "");
        let before = config.lines().count();
        config = config
            .lines()
            .filter(|line| !line.trim_start().starts_with("agw-plus-token"))
            .map(|line| format!("{line}\n"))
            .collect();
        assert_eq!(before - config.lines().count(), 2, "the two token entries");
    }
    config
}

impl Deployment {
    async fn start(setup: Setup) -> Self {
        let policy = PolicyService::start().await;
        let mut models: Vec<(&str, &str)> = GENERAL.map(|model| ("general", model)).to_vec();
        models.push(("premium", "frontier-large"));
        models.push(("kserve-fraud", "fraud-detector"));
        let database = Database::migrated_with_models(&models).await;
        // Every request costs one dollar, so a one-dollar budget allows one.
        let per_request = [("requests", json!({}), "1")];
        for model in GENERAL {
            database
                .price(model, "general-primary", 0, &per_request)
                .await;
        }
        database
            .price("frontier-large", "premium", 0, &per_request)
            .await;
        database
            .price("fraud-detector", "kserve-fraud-primary", 0, &per_request)
            .await;
        database
            .price(
                "general-chat",
                "realtime",
                0,
                &[
                    ("input_text", json!({}), "100000"),
                    ("output", json!({}), "1"),
                ],
            )
            .await;
        let issuer = TokenIssuer::start().await.expect("issuer");
        let voice = RealtimeServer::start().await.expect("voice server");
        let settings = format!(
            r#"
            [policy]
            kind = "cedar"
            url = "http://{policy}"
            timeout_ms = 150
            [sign_in]
            model_resource = "{RESOURCE}"
            [admin]
            resource = "{ADMIN_RESOURCE}"
            listen = "0.0.0.0:0"
            [[admin.issuers]]
            issuer = "{name}"
            jwks_url = "http://127.0.0.1:{port}/.well-known/jwks.json"
            audiences = ["{DEFAULT_AUDIENCE}"]
            allow_insecure_http_for_demo = true
            [[sign_in.admin_claims]]
            issuer = "{name}"
            claim = "roles"
            value = "gateway-admin"
            role = "admin"
            [live_voice]
            model = "general-chat"
            endpoint = "{voice}"
            max_seconds = 60
            "#,
            policy = policy.address,
            name = issuer.issuer(),
            port = issuer.port(),
            voice = voice.local_endpoint(),
        );
        let settings = || config_with_policy(&database.url, &settings);
        let instances = [
            Instance::start(settings(), &[]).await,
            Instance::start(settings(), &[]).await,
        ];
        let received = Received::default();
        let (upstream_port, upstream) = upstream(received.clone()).await;
        let kserve = KServeServer::start().await.expect("KServe server");
        let mut gateways = Vec::new();
        for instance in instances.iter().take(if setup.both { 2 } else { 1 }) {
            let config = gateway_config(instance, &issuer, upstream_port, &kserve, setup.sign_in);
            let secret = (
                "secrets/token-exchange-client-secret",
                b"demo-gateway-secret-change-me".as_slice(),
            );
            gateways.push(
                Gateway::start_with_text(&config, &[secret])
                    .await
                    .expect("gateway"),
            );
        }
        Self {
            database,
            issuer,
            _policy: policy,
            instances,
            gateways,
            received,
            kserve,
            voice,
            _upstream: upstream,
        }
    }

    fn gateway(&self) -> &Gateway {
        &self.gateways[0]
    }

    /// An access token of `subject`, in `team` when given.
    fn person(&self, subject: &str, team: Option<&str>) -> String {
        let mut claims = self.issuer.standard_claims(subject);
        claims["aud"] = json!(RESOURCE);
        if let Some(team) = team {
            claims["team"] = json!(team);
        }
        self.issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token")
    }

    /// Calls the admin API of the first instance, which must answer with success.
    async fn admin(&self, method: Method, path: &str, body: Value) -> Value {
        let mut claims = self.issuer.standard_claims("ada");
        claims["roles"] = json!(["gateway-admin"]);
        let token = self
            .issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token");
        let url = format!(
            "{}{}{path}",
            self.instances[0].admin().replace("0.0.0.0", "127.0.0.1"),
            companion::admin::API
        );
        let response = reqwest::Client::new()
            .request(method, url)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .expect("the admin API answers");
        let status = response.status();
        let body: Value = response.json().await.expect("a JSON body");
        assert!(status.is_success(), "{path}: {status} {body}");
        body
    }

    /// Creates a key and returns its secret.
    async fn key(&self, settings: Value) -> String {
        let created = self.admin(Method::POST, "/keys", settings).await;
        created["secret"].as_str().expect("a secret").to_owned()
    }

    async fn count(&self, sql: &str, value: &str) -> i64 {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query_one(sql, &[&value])
            .await
            .expect("count")
            .get(0)
    }

    /// Waits until `user` has `count` charges.
    async fn charged(&self, user: &str, count: i64) {
        let sql = "SELECT count(*) FROM charges WHERE user_id = $1";
        let found = poll_until(
            Duration::from_secs(20),
            Duration::from_millis(100),
            || async { (self.count(sql, user).await == count).then_some(()) },
        )
        .await;
        let now = self.count(sql, user).await;
        assert!(found.is_some(), "{user} has {now} charges, not {count}");
    }

    /// The team and organization of each of `user`'s charges, oldest first.
    async fn owners(&self, user: &str) -> Vec<(Option<String>, Option<String>)> {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query(
                "SELECT team_id, org_id FROM charges WHERE user_id = $1 ORDER BY charged_at",
                &[&user],
            )
            .await
            .expect("charges")
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    }

    async fn audit_records(&self) -> i64 {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query_one("SELECT count(*) FROM audit_log", &[])
            .await
            .expect("count")
            .get(0)
    }

    /// Every row of every table, as text.
    async fn whole_database(&self) -> String {
        let client = self.database.pool.get().await.expect("connection");
        let tables = client
            .query(
                "SELECT tablename::text FROM pg_tables WHERE schemaname = 'public'",
                &[],
            )
            .await
            .expect("tables");
        let mut text = String::new();
        for table in tables {
            let table: String = table.get(0);
            let rows = client
                .query(&format!("SELECT t::text FROM \"{table}\" t"), &[])
                .await
                .expect("rows");
            for row in rows {
                text.push_str(row.get::<_, &str>(0));
                text.push('\n');
            }
        }
        text
    }

    fn received(&self) -> Vec<(String, String)> {
        self.received
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn url(&self, path: &str) -> String {
        self.gateway().url(path)
    }

    fn post(&self, path: &str, body: Value) -> RequestBuilder {
        self.gateway().client().post(self.url(path)).json(&body)
    }

    fn chat(&self) -> RequestBuilder {
        self.post("/v1/chat/completions", chat_body("general-chat"))
    }

    fn upload(&self, path: &str, model: &str) -> RequestBuilder {
        self.gateway()
            .client()
            .post(self.url(path))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(upload_body(model, 16))
    }

    /// The model ids in the list at `/v1/models`, sorted.
    async fn models(&self, key: &str) -> Vec<String> {
        let request = self.gateway().client().get(self.url("/v1/models"));
        let (status, body) = send(request.header("x-api-key", key)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut names: Vec<String> = body["data"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|model| model["id"].as_str().expect("an id").to_owned())
            .collect();
        names.sort();
        names
    }
}

fn chat_body(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "Hi"}]})
}

fn infer_body() -> Value {
    json!({"inputs": [{"name": "input-0", "shape": [1], "datatype": "FP32", "data": [1.5]}]})
}

/// A multipart upload for `model` with a file of `bytes` bytes.
fn upload_body(model: &str, bytes: usize) -> Vec<u8> {
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
         Content-Type: audio/wav\r\n\r\n"
    )
    .into_bytes();
    body.resize(body.len() + bytes, b'a');
    body.extend(
        format!(
            "\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n\
             --{BOUNDARY}--\r\n"
        )
        .into_bytes(),
    );
    body
}

async fn send(request: RequestBuilder) -> (StatusCode, Value) {
    let response = request.send().await.expect("the gateway answers");
    let status = response.status();
    let body = response.text().await.expect("body");
    (
        status,
        serde_json::from_str(&body).unwrap_or(Value::String(body)),
    )
}

fn assert_absent(text: &str, secret: &str, place: &str) {
    let random = &secret[KEY_PREFIX.len()..];
    assert!(!text.contains(random), "the secret is in {place}");
}

/// A live voice session's handshake with `key` in `x-api-key`.
fn voice_request(
    deployment: &Deployment,
    key: &str,
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let url = deployment
        .url("/v1/realtime?model=general-chat")
        .replacen("http://", "ws://", 1);
    let mut request = url.into_client_request().expect("voice URL");
    request
        .headers_mut()
        .insert("x-api-key", key.parse().expect("header"));
    request
}

/// One key, in no team, works for every model API. Each request is charged to the key and its
/// organization, no model server, log or record ever holds the secret, and the model list shows
/// each key only what it may use. A server that needs the caller's own token says why it refuses.
#[tokio::test(flavor = "current_thread")]
async fn a_key_works_for_every_model_api_and_reaches_nothing_past_the_first_check() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    // With a single subscriber in the process, `tracing` lets whichever thread reaches a line
    // first decide whether it is ever logged. A second one makes it ask every subscriber.
    let _asked_too = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(subscriber);
    let deployment = Deployment::start(SIGN_IN).await;
    let key = deployment
        .key(json!({"name": "all", "organization": "acme", "roles": ["researcher"]}))
        .await;

    let requests = [
        ("chat", deployment.chat()),
        (
            "a streamed chat",
            deployment.post("/v1/chat/completions", {
                let mut body = chat_body("general-chat");
                body["stream"] = json!(true);
                body
            }),
        ),
        (
            "embeddings",
            deployment.post(
                "/v1/embeddings",
                json!({"model": "general-embed", "input": "Hi"}),
            ),
        ),
        (
            "responses",
            deployment.post(
                "/v1/responses",
                json!({"model": "general-chat", "input": "Hi"}),
            ),
        ),
        (
            "messages",
            deployment.post(
                "/v1/messages",
                json!({"model": "general-chat", "max_tokens": 16,
                       "messages": [{"role": "user", "content": "Hi"}]}),
            ),
        ),
        (
            "image generation",
            deployment.post(
                "/v1/images/generations",
                json!({"model": "painter", "prompt": "a cat", "n": 2, "size": "1024x1024"}),
            ),
        ),
        (
            "image editing",
            deployment.upload("/v1/images/edits", "painter"),
        ),
        (
            "speech",
            deployment.post(
                "/v1/audio/speech",
                json!({"model": "voice", "input": "Hello", "voice": "alloy"}),
            ),
        ),
        (
            "transcription",
            deployment.upload("/v1/audio/transcriptions", "whisper"),
        ),
        (
            "KServe",
            deployment.post("/v2/models/fraud-detector/infer", infer_body()),
        ),
    ];
    let count = requests.len();
    for (what, request) in requests {
        let response = request
            .header("x-api-key", &key)
            .send()
            .await
            .expect("the gateway answers");
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        assert_eq!(status, StatusCode::OK, "{what}: {body}");
    }

    // Live voice has no server check of its own at the gateway.
    let (mut socket, _) = connect_async(voice_request(&deployment, &key))
        .await
        .expect("an approved session");
    socket
        .send(Message::text(
            json!({"type": "response.create"}).to_string(),
        ))
        .await
        .expect("request");
    for _ in 0..2 {
        let frame = tokio::time::timeout(Duration::from_secs(8), socket.next())
            .await
            .expect("an answer in time")
            .expect("an answer")
            .expect("a message");
        let event: Value = serde_json::from_str(frame.to_text().expect("text")).expect("an event");
        assert_eq!(event["type"], "response.done", "{event}");
    }
    let _ = socket.close(None).await;

    // One charge for each request, and one for each response of the voice session.
    let total = i64::try_from(count).expect("small") + 2;
    deployment.charged("key:all", total).await;
    for owners in deployment.owners("key:all").await {
        assert_eq!(owners, (None, Some("acme".to_owned())));
    }
    let recorded = "SELECT count(*) FROM audit_log
                    WHERE user_id = $1 AND caller_kind = 'api_key' AND allowed
                      AND team_id IS NULL AND org_id = 'acme'";
    // A gateway and a server check for each request and for the voice session.
    assert_eq!(
        deployment.count(recorded, "key:all").await,
        2 * (i64::try_from(count).expect("small") + 1)
    );

    // What each may use, by the example policies.
    // Its role would let this key run the KServe model, and `platform`'s team the premium one,
    // but their servers need a token, so neither list names them.
    let general: Vec<String> = GENERAL.map(str::to_owned).to_vec();
    assert_eq!(deployment.models(&key).await, general);
    let platform = deployment
        .key(json!({"name": "platform", "team": "ml-platform"}))
        .await;
    assert_eq!(deployment.models(&platform).await, general);
    // A person of the same team, who has a token, is shown it.
    let person = deployment.person("max", Some("ml-platform"));
    let request = deployment
        .gateway()
        .client()
        .get(deployment.url("/v1/models"));
    let (status, body) = send(request.bearer_auth(&person)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let names = body["data"].as_array().expect("a list");
    assert!(
        names.iter().any(|model| model["id"] == "frontier-large"),
        "{body}"
    );

    // The premium server needs the caller's own token.
    let request = deployment.post("/v1/chat/completions", chat_body("frontier-large"));
    let (status, body) = send(request.header("x-api-key", &platform)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["type"], "token_required", "{body}");

    // With token sign-in on, a key does not go in `Authorization`.
    let (status, body) = send(deployment.chat().bearer_auth(&key)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // No server received a credential, in a header or the body.
    let received = deployment.received();
    assert!(received.len() >= count - 1, "{received:?}");
    for (path, sent) in &received {
        assert_absent(sent, &key, path);
        assert!(!sent.contains("x-api-key"), "{path}: {sent}");
        assert!(!sent.contains("authorization"), "{path}: {sent}");
    }
    let kserve = deployment.kserve.requests();
    assert_eq!(kserve.len(), 1);
    for request in &kserve {
        assert_absent(&format!("{request:?}"), &key, "a KServe request");
        assert_eq!(request.header("x-api-key"), None);
        assert_eq!(request.header("authorization"), None);
    }
    let handshakes = deployment.voice.handshake_headers();
    assert_eq!(handshakes.len(), 1);
    assert_absent(&format!("{handshakes:?}"), &key, "the voice handshake");
    assert!(!handshakes[0].contains_key("x-api-key"));

    // The gateway's access log names the key, and nothing holds its secret.
    let fields = [
        r#""agw_plus.api_key.id":"key:all""#,
        r#""agw_plus.api_key.team":"ml-platform""#,
    ];
    let found = poll_until(
        Duration::from_secs(10),
        Duration::from_millis(200),
        || async {
            let logs = deployment.gateway().logs_now().await;
            fields
                .iter()
                .all(|field| logs.contains(field))
                .then_some(())
        },
    )
    .await;
    let logs = deployment.gateway().logs_now().await;
    assert!(found.is_some(), "{logs}");
    for secret in [&key, &platform] {
        assert_absent(&logs, secret, "the gateway's log");
        assert_absent(
            &deployment.whole_database().await,
            secret,
            "the database, its audit log included",
        );
    }
    let service_logs = captured.text();
    assert!(
        !service_logs.is_empty(),
        "the service's log was not captured"
    );
    for secret in [&key, &platform] {
        assert_absent(&service_logs, secret, "the companion's log");
    }
}

/// Every budget that applies holds: a key's own, and its team's. A key without a team has only
/// its own, and using it up touches no other key; a person without a team likewise. A key that
/// moves takes later spending to its new team and keeps its own budget and history.
#[tokio::test(flavor = "multi_thread")]
async fn each_key_is_held_to_its_own_budget_and_its_teams() {
    let deployment = Deployment::start(SIGN_IN).await;
    let daily = |limit: &str| json!([{"period": "day", "limit": limit}]);
    let chat = |key: &str| send(deployment.chat().header("x-api-key", key));
    let used_up = |(status, body): (StatusCode, Value), owner: &str| {
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["error"]["budget"]["owner"], owner, "{body}");
    };
    let allowed = |(status, body): (StatusCode, Value)| {
        assert_eq!(status, StatusCode::OK, "{body}");
    };

    let solo = deployment
        .key(json!({"name": "solo", "budgets": daily("1.00")}))
        .await;
    let other = deployment
        .key(json!({"name": "other", "budgets": daily("1.00")}))
        .await;
    allowed(chat(&solo).await);
    deployment.charged("key:solo", 1).await;
    used_up(chat(&solo).await, "user");
    allowed(chat(&other).await);
    assert_eq!(deployment.owners("key:solo").await, [(None, None)]);

    // Its own budget has room, its team's does not.
    let ci = deployment
        .key(json!({"name": "ci", "team": "tiny", "organization": "acme",
                    "budgets": daily("10.00")}))
        .await;
    deployment
        .admin(
            Method::POST,
            "/budgets",
            json!({"owner": "team", "id": "tiny", "period": "day", "limit": "1.00"}),
        )
        .await;
    allowed(chat(&ci).await);
    deployment.charged("key:ci", 1).await;
    used_up(chat(&ci).await, "team");
    assert_eq!(
        deployment.owners("key:ci").await,
        [(Some("tiny".to_owned()), Some("acme".to_owned()))]
    );

    // Its team's budget has room, its own does not.
    let capped = deployment
        .key(json!({"name": "capped", "team": "roomy", "budgets": daily("1.00")}))
        .await;
    allowed(chat(&capped).await);
    deployment.charged("key:capped", 1).await;
    used_up(chat(&capped).await, "user");

    // A person without a team, the same way. Their record appears with their first request.
    let pat = deployment.person("pat", None);
    let sam = deployment.person("sam", None);
    let as_person = |token: &str| send(deployment.chat().bearer_auth(token));
    let id = format!("{}#pat", deployment.issuer.issuer());
    allowed(as_person(&pat).await);
    deployment.charged(&id, 1).await;
    deployment
        .admin(
            Method::POST,
            "/budgets",
            json!({"owner": "user", "id": id, "period": "day", "limit": "1.00"}),
        )
        .await;
    allowed(as_person(&pat).await);
    deployment.charged(&id, 2).await;
    used_up(as_person(&pat).await, "user");
    allowed(as_person(&sam).await);
    assert_eq!(deployment.owners(&id).await, [(None, None), (None, None)]);

    // A person's team comes from their token. In a team they are held to its budget too, and
    // moving keeps their own budget and what they have spent of it.
    let sam_in_team = deployment.person("sam", Some("tiny"));
    used_up(as_person(&sam_in_team).await, "team");
    let pat_moved = deployment.person("pat", Some("blue"));
    used_up(as_person(&pat_moved).await, "user");

    // A move. The key's own budget allows three requests in all.
    let mover = deployment
        .key(json!({"name": "mover", "team": "red", "budgets": daily("3.00")}))
        .await;
    allowed(chat(&mover).await);
    deployment.charged("key:mover", 1).await;
    deployment
        .admin(
            Method::PATCH,
            "/keys/mover",
            json!({"version": 1, "team": "blue"}),
        )
        .await;
    allowed(chat(&mover).await);
    deployment.charged("key:mover", 2).await;
    allowed(chat(&mover).await);
    deployment.charged("key:mover", 3).await;
    used_up(chat(&mover).await, "user");
    let team = |name: &str| (Some(name.to_owned()), None);
    assert_eq!(
        deployment.owners("key:mover").await,
        [team("red"), team("blue"), team("blue")]
    );
}

/// The `error.type` an open voice session is ended with, which has to reach it within a few
/// seconds of `since`, before the session closes.
async fn ended(socket: &mut WebSocketStream<MaybeTlsStream<TcpStream>>, since: Instant) -> String {
    let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("the session is ended in time")
        .expect("told why")
        .expect("a message");
    assert!(
        since.elapsed() < Duration::from_secs(3),
        "the session ended only after {:?}",
        since.elapsed()
    );
    let event: Value = serde_json::from_str(frame.to_text().expect("text")).expect("an event");
    assert_eq!(event["type"], "error", "{event}");
    event["error"]["type"].as_str().expect("a type").to_owned()
}

/// A revoked, expired or blocked key, and a key of a blocked team, is refused by both instances
/// from the next request, and recorded by its id. Its open voice session is ended too, as is one
/// of a key moved to another team or given other roles. A limit given to a key holds at both
/// instances at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_key_is_refused_by_both_instances_at_once() {
    let deployment = Deployment::start(Setup {
        sign_in: true,
        both: true,
    })
    .await;
    let revoked = deployment.key(json!({"name": "revoked"})).await;
    let blocked = deployment.key(json!({"name": "blocked"})).await;
    let teamed = deployment
        .key(json!({"name": "teamed", "team": "green"}))
        .await;
    let expiring = deployment.key(json!({"name": "expiring"})).await;
    let limited = deployment.key(json!({"name": "limited"})).await;
    let moved = deployment
        .key(json!({"name": "moved", "team": "red"}))
        .await;
    let reroled = deployment
        .key(json!({"name": "reroled", "roles": ["researcher", "auditor"]}))
        .await;

    let chat = |at: usize, key: &str| {
        let gateway = &deployment.gateways[at];
        send(
            gateway
                .client()
                .post(gateway.url("/v1/chat/completions"))
                .header("x-api-key", key)
                .json(&chat_body("general-chat")),
        )
    };
    let works = async |key: &str| {
        for at in 0..2 {
            let (status, body) = chat(at, key).await;
            assert_eq!(status, StatusCode::OK, "instance {at}: {body}");
        }
    };
    let refused = async |key: &str, expected: StatusCode, since: Instant| {
        for at in 0..2 {
            let (status, body) = chat(at, key).await;
            assert_eq!(status, expected, "instance {at}: {body}");
        }
        assert!(
            since.elapsed() < Duration::from_secs(1),
            "both instances refused only after {:?}",
            since.elapsed()
        );
    };
    for key in [&revoked, &blocked, &teamed, &expiring, &limited] {
        works(key).await;
    }
    let open = async |key: &str| {
        connect_async(voice_request(&deployment, key))
            .await
            .expect("an approved session")
            .0
    };
    let mut revoked_voice = open(&revoked).await;
    let mut blocked_voice = open(&blocked).await;
    let mut teamed_voice = open(&teamed).await;
    let mut expiring_voice = open(&expiring).await;
    let mut moved_voice = open(&moved).await;
    let mut reroled_voice = open(&reroled).await;

    deployment
        .admin(
            Method::POST,
            "/budgets",
            json!({"owner": "user", "id": "key:limited", "period": "day", "limit": "0"}),
        )
        .await;
    let since = Instant::now();
    refused(&limited, StatusCode::TOO_MANY_REQUESTS, since).await;

    deployment
        .admin(Method::POST, "/keys/revoked/revoke", json!({"version": 1}))
        .await;
    let since = Instant::now();
    refused(&revoked, StatusCode::UNAUTHORIZED, since).await;
    assert_eq!(ended(&mut revoked_voice, since).await, "unauthenticated");

    deployment
        .admin(
            Method::POST,
            "/users/key%3Ablocked/block",
            json!({"version": 1}),
        )
        .await;
    let since = Instant::now();
    refused(&blocked, StatusCode::FORBIDDEN, since).await;
    assert_eq!(ended(&mut blocked_voice, since).await, "blocked");

    let green = deployment
        .admin(Method::GET, "/teams/green", json!({}))
        .await;
    deployment
        .admin(
            Method::POST,
            "/teams/green/block",
            json!({"version": green["version"]}),
        )
        .await;
    let since = Instant::now();
    refused(&teamed, StatusCode::FORBIDDEN, since).await;
    assert_eq!(ended(&mut teamed_voice, since).await, "blocked");

    deployment
        .admin(
            Method::PATCH,
            "/keys/moved",
            json!({"version": 1, "team": "blue"}),
        )
        .await;
    assert_eq!(ended(&mut moved_voice, Instant::now()).await, "key_changed");

    // The same roles in another order change nothing; the session is checked about once a second.
    deployment
        .admin(
            Method::PATCH,
            "/keys/reroled",
            json!({"version": 1, "roles": ["auditor", "researcher"]}),
        )
        .await;
    let told = tokio::time::timeout(Duration::from_millis(1500), reroled_voice.next()).await;
    assert!(told.is_err(), "{told:?}");
    deployment
        .admin(
            Method::PATCH,
            "/keys/reroled",
            json!({"version": 2, "roles": ["auditor"]}),
        )
        .await;
    assert_eq!(
        ended(&mut reroled_voice, Instant::now()).await,
        "key_changed"
    );

    deployment
        .database
        .execute(
            "UPDATE users SET expires_at = now() + interval '2 seconds' WHERE id = 'key:expiring'",
        )
        .await;
    works(&expiring).await;
    let ends = "SELECT count(*) FROM users WHERE id = $1 AND expires_at <= now()";
    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || async { (deployment.count(ends, "key:expiring").await == 1).then_some(()) },
    )
    .await
    .expect("the key expires");
    let since = Instant::now();
    refused(&expiring, StatusCode::UNAUTHORIZED, since).await;
    assert_eq!(ended(&mut expiring_voice, since).await, "unauthenticated");

    let records = "SELECT count(*) FROM audit_log
                   WHERE user_id = $1 AND NOT allowed AND caller_kind = 'api_key'";
    for (id, reason) in [
        ("key:revoked", "the API key is revoked"),
        ("key:blocked", "the API key is blocked"),
        ("key:teamed", "the team is blocked"),
        (
            "key:expiring",
            "the API key has expired or its secret was replaced",
        ),
    ] {
        // One for the request to each instance, and one for the voice session.
        assert_eq!(deployment.count(records, id).await, 3, "{id}");
        let why = "SELECT count(*) FROM audit_log WHERE reason = $1";
        assert_eq!(deployment.count(why, reason).await, 3, "{reason}");
    }
    for id in ["key:moved", "key:reroled"] {
        assert_eq!(deployment.count(records, id).await, 1, "{id}");
    }
    let database = deployment.whole_database().await;
    for key in [
        &revoked, &blocked, &teamed, &expiring, &limited, &moved, &reroled,
    ] {
        assert_absent(&database, key, "the database, its audit log included");
    }
}

/// An upload check request as the gateway sends one, for a caller with `key` or else `token`.
fn upload_check(key: Option<&str>, token: Option<Value>) -> CheckRequest {
    let headers: Vec<(&str, &str)> = key.map(|key| ("x-api-key", key)).into_iter().collect();
    let content_type = format!("multipart/form-data; boundary={BOUNDARY}");
    let mut headers = headers;
    headers.push(("content-type", &content_type));
    let mut metadata = vec![(MODEL_ENTRY, json!({"model": null}))];
    if let Some(claims) = token {
        metadata.push((
            companion::check::input::TOKEN_ENTRY,
            json!({"claims": claims}),
        ));
        metadata.push((
            companion::check::input::TOKEN_TYPE_ENTRY,
            json!({"typ": ACCESS_TOKEN_TYPE}),
        ));
    }
    let mut request = check_request(
        &[(CHECK_CONTEXT, GATEWAY_CHECK)],
        "/v1/audio/transcriptions",
        &headers,
        &metadata,
    );
    let http = request
        .attributes
        .as_mut()
        .and_then(|attributes| attributes.request.as_mut())
        .and_then(|request| request.http.as_mut())
        .expect("an HTTP request");
    // Just under the gateway's limit.
    http.raw_body = upload_body("whisper", 16 * 1024 * 1024 - 1024);
    request
}

/// The status a check answers with, 200 for an allow, and a refusal's error type.
async fn answer(instance: &Instance, request: CheckRequest) -> (i32, String) {
    let mut client = AuthorizationClient::connect(format!(
        "http://127.0.0.1:{}",
        instance.started.checks.port()
    ))
    .await
    .expect("connect")
    .max_encoding_message_size(companion::check::service::MAX_CHECK_BYTES);
    let response = client.check(request).await.expect("answered").into_inner();
    match response.http_response.expect("an HTTP answer") {
        HttpResponse::OkResponse(_) => (200, String::new()),
        HttpResponse::DeniedResponse(denied) => {
            let body: Value = serde_json::from_str(&denied.body).expect("a JSON refusal");
            (
                denied.status.expect("a status").code,
                body["error"]["type"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        }
        other => panic!("another answer: {other:?}"),
    }
}

/// What anyone can send costs one lookup at most and leaves no record; an upload is not read for
/// an unknown key, and unknown keys cannot hold more than the limit on bodies held at once. A
/// caller cannot name an identity, and a server check refuses a request that carries none.
#[tokio::test(flavor = "multi_thread")]
async fn unknown_keys_and_forged_identities_get_nothing() {
    let deployment = Deployment::start(SIGN_IN).await;
    let known = deployment.key(json!({"name": "known"})).await;
    let records = deployment.audit_records().await;

    // Looks at the table of secrets so far, by any plan.
    let looks = "SELECT coalesce(seq_scan, 0) + coalesce(idx_scan, 0) FROM pg_stat_user_tables
                 WHERE relname = $1";
    let settle = || tokio::time::sleep(Duration::from_secs(2));
    settle().await;
    let before = deployment.count(looks, "key_secrets").await;
    for _ in 0..5 {
        let request = deployment.chat().header("x-api-key", random_secret());
        let (status, body) = send(request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }
    // A value without the prefix is not looked up at all.
    let request = deployment.chat().header("x-api-key", "another-product");
    assert_eq!(send(request).await.0, StatusCode::UNAUTHORIZED);
    settle().await;
    assert_eq!(deployment.count(looks, "key_secrets").await - before, 5);

    // The key is checked before the body is read: a broken form is not looked at.
    let broken = deployment
        .gateway()
        .client()
        .post(deployment.url("/v1/images/edits"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body("not a form");
    let (status, body) = send(broken.header("x-api-key", random_secret())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        deployment.audit_records().await,
        records,
        "nothing recorded"
    );

    // A token and a key together are refused, and that is recorded under no name.
    let token = deployment.person("alice", None);
    let request = deployment.chat().bearer_auth(&token);
    let (status, body) = send(request.header("x-api-key", &known)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(deployment.audit_records().await, records + 1);

    // Nothing a caller sends names an identity: without a credential they have none.
    let forged = json!({"kind": "api_key", "user": "key:known", "team": null, "org": null,
                        "roles": []});
    let request = deployment
        .chat()
        .header(SERVER_IDENTITY_ENTRY, forged.to_string())
        .header("x-agw-plus-request-id", "0123456789abcdef0123456789abcdef");
    let (status, body) = send(request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // A server check takes the identity from the first check's metadata only, even for a request
    // that carries a good key.
    let server = |identity: Option<&Value>| {
        let mut metadata = vec![(MODEL_ENTRY, json!({"model": "general-chat"}))];
        if let Some(identity) = identity {
            metadata.push((SERVER_IDENTITY_ENTRY, identity.clone()));
        }
        check_request(
            &[(SERVER_CONTEXT, "general-primary")],
            "/v1/chat/completions",
            &[
                ("x-api-key", &known),
                ("x-agw-plus-request-id", "0123456789abcdef0123456789abcdef"),
                ("x-agw-plus-model", "general-chat"),
                ("x-agw-plus-model-group", "general"),
            ],
            &metadata,
        )
    };
    let first = &deployment.instances[0];
    assert_eq!(answer(first, server(None)).await.0, 403);
    assert_eq!(answer(first, server(Some(&forged))).await.0, 200);

    // Uploads with unknown keys, held while their lookups wait, fill the limit on bodies held at
    // once: four of almost 16 MiB in 64 MiB. A further upload is refused without being held.
    let mut holder = deployment.database.pool.get().await.expect("connection");
    let lock = holder.transaction().await.expect("transaction");
    lock.batch_execute("LOCK TABLE key_secrets IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("locked");
    let waiting: Vec<_> = (0..4)
        .map(|_| {
            let request = upload_check(Some(&random_secret()), None);
            let port = first.started.checks.port();
            tokio::spawn(async move {
                let mut client = AuthorizationClient::connect(format!("http://127.0.0.1:{port}"))
                    .await
                    .expect("connect")
                    .max_encoding_message_size(companion::check::service::MAX_CHECK_BYTES);
                client.check(request).await.expect("answered").into_inner()
            })
        })
        .collect();
    let blocked =
        "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = $1::text::regclass";
    poll_until(
        Duration::from_secs(20),
        Duration::from_millis(50),
        || async { (deployment.count(blocked, "key_secrets").await == 4).then_some(()) },
    )
    .await
    .expect("four uploads wait for their lookups");
    let claims = json!({"iss": deployment.issuer.issuer(), "sub": "alice", "aud": RESOURCE});
    let refused = answer(first, upload_check(None, Some(claims))).await;
    assert_eq!(refused, (503, "upload_capacity".to_owned()));
    lock.rollback().await.expect("unlocked");
    for upload in waiting {
        let response = upload.await.expect("joined");
        let Some(HttpResponse::DeniedResponse(denied)) = response.http_response else {
            panic!("an unknown key was allowed");
        };
        assert_eq!(denied.status.expect("a status").code, 401);
    }
    let unnamed = "SELECT count(*) FROM audit_log WHERE user_id IS NULL AND model = $1";
    assert_eq!(deployment.count(unnamed, "whisper").await, 0);
}

/// Without an identity provider, a key also works in `Authorization: Bearer`.
#[tokio::test(flavor = "multi_thread")]
async fn without_an_identity_provider_a_key_works_as_a_bearer_token() {
    let deployment = Deployment::start(Setup {
        sign_in: false,
        both: false,
    })
    .await;
    let key = deployment.key(json!({"name": "bearer"})).await;
    let requests = [
        ("chat", deployment.chat()),
        (
            "speech",
            deployment.post(
                "/v1/audio/speech",
                json!({"model": "voice", "input": "Hello", "voice": "alloy"}),
            ),
        ),
        (
            "transcription",
            deployment.upload("/v1/audio/transcriptions", "whisper"),
        ),
    ];
    for (what, request) in requests {
        let response = request
            .bearer_auth(&key)
            .send()
            .await
            .expect("the gateway answers");
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        assert_eq!(status, StatusCode::OK, "{what}: {body}");
    }
    let (status, body) = send(deployment.chat().header("x-api-key", &key)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    deployment.charged("key:bearer", 4).await;
    for (path, sent) in deployment.received() {
        assert_absent(&sent, &key, &path);
        assert!(!sent.contains("authorization"), "{path}: {sent}");
    }
    let (status, body) = send(deployment.chat().bearer_auth(random_secret())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}
