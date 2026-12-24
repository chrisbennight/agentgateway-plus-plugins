//! The companion service as agentgateway's MCP hook, end to end: the pinned agentgateway image
//! serving two fake MCP servers behind one endpoint with MCP sign-in, the companion service
//! answering the `mcpGuardrails` processor, and the Cedar policy service loaded with the example
//! policies (`examples/cedar`), whose `docs` and `tickets` servers these fakes stand in for.

mod failures;
mod generations;
mod lists;
mod official_libraries;
mod refusals;
mod tls;
mod tool_names;

use behaviour_tests::gateway::{API_KEY_HEADER, Gateway, LISTENER_PORT};
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, REGISTERED_CLIENT_ID, TokenIssuer};
use behaviour_tests::mcp_server::{McpServer, SESSION_HEADER, STATELESS_VERSION, Transport};
use behaviour_tests::recording::RecordedRequest;
use behaviour_tests::{address_from_gateway, with_check_instances_at};
use companion::admin::store::{
    Actor, Records, ReviewFilter, decide_tool, set_blocked, tool_reviews,
};
use companion::check::input::{CHECK_CONTEXT, GATEWAY_CHECK};
use companion::config::ToolReviewSettings;
use companion::mcp::SKIPPED;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::first_slice::check_policy;
use crate::mcp_client::{Answer, GATEWAY_MCP_PATH, METADATA_PATH, McpClient};
use crate::policy::PolicyService;
use crate::support::{Database, config_with_policy, wait_until_ready};
use generations::OLDER_VERSIONS;

const RESOURCE: &str = "https://mcp.example.test/mcp";
const METADATA_URL: &str = "https://mcp.example.test/.well-known/oauth-protected-resource/mcp";
const MODEL_RESOURCE: &str = "https://models.example.test";
const ADMIN_RESOURCE: &str = "https://admin.example.test";

/// An argument value that must never reach a log or the audit log.
const SECRET_ARGUMENT: &str = "argument-that-must-not-be-logged";

/// Everything the test runs.
pub(crate) struct Slice {
    pub(crate) database: Database,
    policy: PolicyService,
    /// Where the companion service serves its metrics.
    companion_http: std::net::SocketAddr,
    stop_companion: Option<oneshot::Sender<()>>,
    companion: Option<JoinHandle<Result<(), companion::Error>>>,
    issuer: TokenIssuer,
    pub(crate) docs: McpServer,
    pub(crate) tickets: McpServer,
    _tls: tls::Listener,
    /// The stored key the tickets server is sent.
    tickets_key: String,
    pub(crate) gateway: Gateway,
    /// The companion's check and HTTP ports, for a second gateway.
    checks_port: u16,
    http_port: u16,
    /// What the companion and the gateway were started with, for a second instance of both.
    settings: String,
    config: String,
    files: Vec<(&'static str, Vec<u8>)>,
}

/// What a test changes in the example configuration, as an operator would. By default nothing.
#[derive(Default)]
struct Setup {
    /// No identity provider, so callers have only API keys.
    keys_only: bool,
    /// API keys that may use tools: the secret, the name and the team of each.
    keys: Vec<(String, &'static str, &'static str)>,
    /// Lines added to the issuer under `[[sign_in.issuers]]`.
    issuer: &'static str,
    /// Cedar policies added to the example's.
    policies: &'static str,
    /// Text of `mcp.yaml` and what replaces it. Each must be in the file.
    gateway: Vec<(&'static str, String)>,
}

/// Stops a slice's companion service, so no request can be checked any more. Takes the two
/// fields it changes, because clients borrow the slice's gateway.
async fn stop_companion(
    stop: &mut Option<oneshot::Sender<()>>,
    companion: &mut Option<JoinHandle<Result<(), companion::Error>>>,
) {
    if let Some(stop) = stop.take() {
        let _ = stop.send(());
    }
    if let Some(companion) = companion.take() {
        let _ = companion.await;
    }
}

/// The audience docs' exchanged tokens are issued for.
const DOCS_AUDIENCE: &str = "docs-audience";
/// The file, in the gateway's configuration directory, holding the tickets server's key.
const TICKETS_KEY_FILE: &str = "tickets.key";

/// The `sub` claim of a token, read without checking its signature.
fn subject_of(token: &str) -> Option<String> {
    use base64ct::{Base64UrlUnpadded, Encoding};
    let payload = token.split('.').nth(1)?;
    let claims: Value =
        serde_json::from_slice(&Base64UrlUnpadded::decode_vec(payload).ok()?).ok()?;
    claims["sub"].as_str().map(str::to_owned)
}

/// The secret of a made-up API key.
fn new_key() -> String {
    format!("{}{}", companion::keys::KEY_PREFIX, random_hex())
}

/// A stored key for a throwaway gateway.
fn random_hex() -> String {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).expect("random bytes");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Drop for Slice {
    fn drop(&mut self) {
        if let Some(companion) = self.companion.take() {
            companion.abort();
        }
    }
}

impl Slice {
    /// Both servers speak `transport`.
    pub(crate) async fn start(transport: Transport) -> Self {
        Self::start_with(transport, transport, str::to_owned).await
    }

    /// The checked example with `edit` applied to its text once the test's addresses are in it.
    async fn start_with(
        docs_transport: Transport,
        tickets_transport: Transport,
        edit: impl FnOnce(&str) -> String,
    ) -> Self {
        let transports = (docs_transport, tickets_transport);
        Self::start_set_up(transports, Setup::default(), edit).await
    }

    /// Both servers speak `transport`, and the example is changed as `setup` says.
    async fn configured(transport: Transport, setup: Setup) -> Self {
        Self::start_set_up((transport, transport), setup, str::to_owned).await
    }

    async fn start_set_up(
        (docs_transport, tickets_transport): (Transport, Transport),
        setup: Setup,
        edit: impl FnOnce(&str) -> String,
    ) -> Self {
        let database = Database::migrated_with_models(&[("general", "general-chat")]).await;
        let policy = PolicyService::start_with(setup.policies).await;
        let issuer = TokenIssuer::start().await.expect("issuer");
        let sign_in = format!(
            r#"
            [policy]
            kind = "cedar"
            url = "http://{}"
            timeout_ms = 150
            [sign_in]
            model_resource = "{MODEL_RESOURCE}"
            {}
            [[sign_in.issuers]]
            issuer = "{}"
            {}
            [admin]
            resource = "{ADMIN_RESOURCE}"
            listen = "127.0.0.1:0"
            [[admin.issuers]]
            issuer = "{}"
            jwks_url = "http://127.0.0.1:{}/.well-known/jwks.json"
            allow_insecure_http_for_demo = true
            "#,
            policy.address,
            if setup.keys_only {
                String::new()
            } else {
                format!("mcp_resource = \"{RESOURCE}\"")
            },
            issuer.issuer(),
            setup.issuer,
            issuer.issuer(),
            issuer.port()
        );
        let settings = config_with_policy(&database.url, &sign_in);
        let (stop_companion, stopped) = oneshot::channel::<()>();
        let started = companion::server::start(settings, async {
            let _ = stopped.await;
        })
        .await
        .expect("the companion service starts");
        wait_until_ready(&started).await;
        for (secret, name, team) in &setup.keys {
            add_key(&database, secret, name, team).await;
        }

        let docs = McpServer::with_transport("docs", &["search"], docs_transport)
            .await
            .expect("docs");
        let tickets =
            McpServer::with_transport("tickets", &["read", "close", "delete"], tickets_transport)
                .await
                .expect("tickets");
        let tls = tls::Listener::start(tickets.port()).await;
        let check = address_from_gateway(started.checks.port());
        let jwks = json!({"keys": [issuer.current_public_key()]}).to_string();
        // Only the local issuer uses cleartext. The external target keeps HTTPS.
        let mut example = include_str!("../../../../examples/agentgateway/mcp.yaml").to_owned();
        for (old, new) in &setup.gateway {
            assert!(example.contains(old), "the example has no {old}");
            example = example.replace(old, new);
        }
        let config = example
            .replace(
                "url: https://identity.example.test/jwks",
                "file: /etc/agentgateway/jwks.json",
            )
            .replace("https://identity.example.test", &issuer.issuer())
            .replace("identity.example.test:443", &issuer.address_from_gateway())
            .replace("policies: {backendTLS: {}}", "");
        let config = with_check_instances_at(&config, &check)
            .replace("http://docs:8080/mcp", &docs.url_from_gateway())
            .replace("https://tickets.example.test/mcp", &tls.url);
        let config = edit(&config);
        let tickets_key = random_hex();
        let files = vec![
            (TICKETS_KEY_FILE, tickets_key.clone().into_bytes()),
            ("jwks.json", jwks.into_bytes()),
            ("tickets.crt", tls.certificate.clone().into_bytes()),
        ];
        let gateway = start_gateway(&config, &files).await;
        Self {
            database,
            policy,
            companion_http: started.http,
            stop_companion: Some(stop_companion),
            companion: Some(started.finished),
            issuer,
            docs,
            tickets,
            _tls: tls,
            tickets_key,
            gateway,
            checks_port: started.checks.port(),
            http_port: started.http.port(),
            settings: sign_in,
            config,
            files,
        }
    }

    /// A gateway that asks a second companion instance, with the same settings and database.
    async fn second_instance(&self) -> Gateway {
        let settings = config_with_policy(&self.database.url, &self.settings);
        let started = companion::server::start(settings, std::future::pending())
            .await
            .expect("a second companion instance starts");
        wait_until_ready(&started).await;
        let first = address_from_gateway(self.checks_port);
        let second = address_from_gateway(started.checks.port());
        let (first, second) = (port_of(&first), port_of(&second));
        assert!(self.config.contains(first));
        start_gateway(&self.config.replace(first, second), &self.files).await
    }

    /// An access token for the MCP endpoint, for a member of `team`.
    pub(crate) fn token(&self, subject: &str, team: &str) -> String {
        let mut claims = self.issuer.standard_claims(subject);
        claims["aud"] = json!(RESOURCE);
        claims["team"] = json!(team);
        self.issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token")
    }

    /// A 2026-07-28 client that sends `key`, and `token` beside it if given.
    fn with_key(&self, key: &str, token: Option<&str>) -> McpClient<'_> {
        let mut client = McpClient::stateless(&self.gateway, token);
        client.api_key = Some(key.to_owned());
        client
    }

    /// Lists the tools as `client`, then approves every tool waiting for review.
    async fn list_and_approve(&self, client: &mut McpClient<'_>) {
        client.list_tools().await;
        let settings = ToolReviewSettings::default();
        let filter = ReviewFilter::default();
        let pending = tool_reviews(&self.database.pool, &settings, &filter)
            .await
            .expect("reviews");
        let mut client = self.database.pool.get().await.expect("connection");
        let transaction = client.transaction().await.expect("transaction");
        let actor = Actor::person("https://issuer#ada");
        for review in pending["items"].as_array().expect("reviews") {
            let id = review["id"].as_i64().expect("an id");
            decide_tool(&transaction, &settings, &actor, id, true, None)
                .await
                .expect("approved");
        }
        transaction.commit().await.expect("committed");
    }

    /// Blocks or unblocks a user or team, as an admin would.
    async fn set_blocked(&self, records: Records, id: &str, blocked: bool) {
        let mut client = self.database.pool.get().await.expect("connection");
        let transaction = client.transaction().await.expect("transaction");
        // Each change raises the version by one, from one.
        let version = 1 + i64::from(!blocked);
        let actor = Actor::person("https://issuer#ada");
        assert!(
            set_blocked(&transaction, &actor, records, id, blocked, version)
                .await
                .expect("the record exists")
        );
        transaction.commit().await.expect("committed");
    }

    /// The MCP audit records, oldest first: point, user, server, tool, allowed, reason.
    async fn audit(&self) -> Vec<AuditRow> {
        let client = self.database.pool.get().await.expect("connection");
        client
            .query(
                "SELECT point, user_id, server_label, tool, allowed, reason, action,
                        policy_version, tool_counts::text
                 FROM audit_log WHERE point IN ('mcp', 'mcp_list') ORDER BY id",
                &[],
            )
            .await
            .expect("audit records")
            .iter()
            .map(|row| AuditRow {
                point: row.get(0),
                user: row.get(1),
                server: row.get(2),
                tool: row.get(3),
                allowed: row.get(4),
                reason: row.get(5),
                action: row.get(6),
                policy_version: row.get(7),
                tool_counts: row.get::<_, Option<String>>(8).map_or(Value::Null, |text| {
                    serde_json::from_str(&text).expect("JSON")
                }),
            })
            .collect()
    }
}

async fn start_gateway(config: &str, files: &[(&'static str, Vec<u8>)]) -> Gateway {
    let files: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, content)| (*name, content.as_slice()))
        .collect();
    Gateway::start_with_text(config, &files)
        .await
        .expect("gateway")
}

fn port_of(address: &str) -> &str {
    address.rsplit_once(':').expect("an address with a port").1
}

/// Adds an API key of `team` that may use models and tools, as creating it through the admin API
/// does.
pub(crate) async fn add_key(database: &Database, secret: &str, name: &str, team: &str) {
    let client = database.pool.get().await.expect("connection");
    let id = companion::keys::key_id(name);
    client
        .execute(
            "INSERT INTO teams (id) VALUES ($1) ON CONFLICT DO NOTHING",
            &[&team],
        )
        .await
        .expect("a team");
    client
        .execute(
            "INSERT INTO users (id, kind, team_id, model_access, tool_access)
             VALUES ($1, 'key', $2, true, true)",
            &[&id, &team],
        )
        .await
        .expect("a key");
    client
        .execute(
            "INSERT INTO key_secrets (hash, key_id, hint) VALUES ($1, $2, $3)",
            &[
                &companion::keys::hash(secret),
                &id,
                &companion::keys::hint(secret),
            ],
        )
        .await
        .expect("a secret");
}

#[derive(Debug)]
#[allow(dead_code)]
struct AuditRow {
    point: String,
    user: Option<String>,
    server: Option<String>,
    tool: Option<String>,
    allowed: bool,
    reason: String,
    action: Option<String>,
    policy_version: Option<String>,
    tool_counts: Value,
}

/// The recorded counts of one server's tools in a list: offered, shown, hidden by policy. The
/// others, awaiting review and rejected, are zero.
fn counts(server: &str, [offered, shown, hidden]: [usize; 3]) -> Value {
    json!({"server": server, "offered": offered, "shown": shown, "hidden_by_policy": hidden,
           "awaiting_review": 0, "rejected": 0})
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_accepts_a_token_that_names_it_and_refuses_one_that_names_only_another_api() {
    let slice = Slice::start(Transport::Dual).await;
    for (api, version) in [
        (MODEL_RESOURCE, STATELESS_VERSION),
        (ADMIN_RESOURCE, STATELESS_VERSION),
        (MODEL_RESOURCE, OLDER_VERSIONS[0]),
        (ADMIN_RESOURCE, OLDER_VERSIONS[0]),
    ] {
        let mut claims = slice.issuer.standard_claims("dave");
        claims["team"] = json!("support");
        claims["aud"] = json!(api);
        let token = slice
            .issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token");
        let mut client = generations::client(&slice, Some(&token), version);
        let before = (slice.docs.requests().len(), slice.tickets.requests().len());
        for answer in [
            client.list_tools().await,
            client.call_tool("tickets_read", json!({"id": "T-1"})).await,
        ] {
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{version}");
            assert!(answer.header("www-authenticate").is_some_and(|value| {
                value.contains(&format!("resource_metadata=\"{METADATA_URL}\""))
            }));
        }
        assert_eq!(
            (slice.docs.requests().len(), slice.tickets.requests().len()),
            before
        );

        // Tokens with several audiences are normal. One that names MCP is for MCP.
        claims["aud"] = json!([RESOURCE, api]);
        let token = slice
            .issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token");
        let mut client = generations::client(&slice, Some(&token), version);
        let read = client.call_tool("tickets_read", json!({"id": "T-1"})).await;
        assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    }
}

/// One client ID as the audience of every token, as some providers issue them. Listed for both
/// APIs, it works for both.
#[tokio::test(flavor = "multi_thread")]
async fn one_client_id_listed_for_models_and_mcp_works_for_both() {
    const CLIENT_ID: &str = "one-client-id";
    let slice = Slice::configured(
        Transport::Stateless,
        Setup {
            issuer: r#"token_types = ["JWT"]
            audiences = ["one-client-id"]
            mcp_audiences = ["one-client-id"]
            mcp_required_claims = { scope = "tools" }"#,
            gateway: vec![(
                "audiences: [*resource]",
                format!("audiences: [*resource, {CLIENT_ID}]"),
            )],
            ..Setup::default()
        },
    )
    .await;
    let mut claims = slice.issuer.standard_claims("dave");
    claims["team"] = json!("support");
    claims["aud"] = json!(CLIENT_ID);
    // This issuer's ID tokens have the same audience and type. Only the scope tells them apart.
    let id_token = slice.issuer.mint(Some("JWT"), &claims).expect("token");
    claims["scope"] = json!("openid tools");
    let token = slice.issuer.mint(Some("JWT"), &claims).expect("token");

    let mut client = McpClient::stateless(&slice.gateway, Some(&token));
    assert_eq!(
        client.list_tools().await.tool_names(),
        ["docs_search", "tickets_close", "tickets_read"]
    );
    let read = client.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));

    // The same call without the scope is refused.
    let calls = slice.tickets.tool_calls().len();
    let mut refused = McpClient::stateless(&slice.gateway, Some(&id_token));
    let answer = refused
        .call_tool("tickets_read", json!({"id": "T-1"}))
        .await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(slice.tickets.tool_calls().len(), calls);

    // The same token at a model gateway that uses the same companion service.
    let models = Gateway::start(json!({
        "gateways": {"default": {
            "port": LISTENER_PORT,
            "jwtAuth": {
                "mode": "optional",
                "issuer": slice.issuer.issuer(),
                "audiences": [MODEL_RESOURCE, CLIENT_ID],
                "jwks": {"url": slice.issuer.jwks_url_from_gateway()},
            },
            "extAuthz": check_policy(
                &address_from_gateway(slice.checks_port),
                json!({CHECK_CONTEXT: GATEWAY_CHECK}),
                "json(request.body).model",
            ),
        }},
        "routes": [{
            "name": "models",
            "matches": [{"path": {"exact": "/v1/models"}}],
            "backends": [{"host": address_from_gateway(slice.http_port)}],
        }],
    }))
    .await
    .expect("model gateway");
    let answer = models
        .client()
        .get(models.url("/v1/models"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("models");
    assert_eq!(answer.status(), StatusCode::OK);
    let list: Value = answer.json().await.expect("JSON");
    assert_eq!(list["data"][0]["id"], "general-chat", "{list}");
}

/// Keys use the same address as people, by team and by the key's own name, with the same policy,
/// blocking, and audit rules.
#[tokio::test(flavor = "multi_thread")]
async fn api_keys_use_tools_under_their_own_identity() {
    let [team_key, named_key, other_key, unknown_key] = [(); 4].map(|()| new_key());
    let slice = Slice::configured(
        Transport::Stateless,
        Setup {
            keys: vec![
                (team_key.clone(), "ticket-bot", "support"),
                (named_key.clone(), "ticket-digest", "reports"),
                (other_key.clone(), "other", "reports"),
            ],
            ..Setup::default()
        },
    )
    .await;
    // Where approval is required, one approval is enough for every caller.
    slice
        .database
        .execute("INSERT INTO mcp_review_modes (server, mode) VALUES ('', 'require')")
        .await;
    let mut bot = slice.with_key(&team_key, None);
    slice.list_and_approve(&mut bot).await;

    // The team's policy. The docs server needs a user's token, so keys are not offered it.
    assert_eq!(
        bot.list_tools().await.tool_names(),
        ["tickets_close", "tickets_read"]
    );
    let read = bot.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    let refused = bot.call_tool("tickets_close", json!({"id": "SEC-1"})).await;
    assert_eq!(refused.refusal_code(), "not_permitted");

    // The policy that names one key permits that key, and not another of its team.
    let mut digest = slice.with_key(&named_key, None);
    assert_eq!(digest.list_tools().await.tool_names(), ["tickets_read"]);
    let read = digest.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    let mut other = slice.with_key(&other_key, None);
    assert!(other.list_tools().await.tool_names().is_empty());
    let refused = other.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(refused.refusal_code(), "unknown_tool");

    // A key beside a person's token is refused, because it is not clear who is calling.
    let token = slice.token("dave", "ml-platform");
    let calls = slice.tickets.tool_calls().len();
    let mut both = slice.with_key(&team_key, Some(&token));
    let refused = both.call_tool("tickets_read", json!({"id": "T-2"})).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert!(refused.body.contains("not both"), "{}", refused.body);
    assert_eq!(slice.tickets.tool_calls().len(), calls);

    // The server got its stored key every time, and neither credential of the caller.
    let requests = slice.tickets.requests();
    assert!(!requests.is_empty());
    let stored = format!("Bearer {}", slice.tickets_key);
    for request in requests {
        let authorization: Vec<_> = request.headers.get_all("authorization").iter().collect();
        assert!(
            authorization.len() == 1 && authorization[0] == stored.as_str(),
            "tickets did not get exactly its stored key"
        );
        assert!(!request.headers.contains_key(API_KEY_HEADER));
        let sent = format!(
            "{:?} {:?} {}",
            request.headers,
            request.query,
            String::from_utf8_lossy(&request.body)
        );
        for secret in [&team_key, &named_key, &other_key, &token] {
            assert!(
                !sent.contains(secret.as_str()),
                "a caller's credential was sent on"
            );
        }
    }

    // Every call is recorded under the key that made it.
    let calls: Vec<(Option<String>, bool)> = slice
        .audit()
        .await
        .into_iter()
        .filter(|row| row.action.as_deref() == Some("tools/call"))
        .map(|row| (row.user, row.allowed))
        .collect();
    let by = |key: &str, allowed| (Some(key.to_owned()), allowed);
    assert_eq!(
        calls,
        [
            by("key:ticket-bot", true),
            by("key:ticket-bot", false),
            by("key:ticket-digest", true),
            by("key:other", false),
            // The request with two credentials, which names nobody because it could be either.
            (None, false),
        ]
    );

    // Blocking one key stops that key, and blocking a team stops all of its keys.
    let calls = slice.tickets.tool_calls().len();
    let id = "key:ticket-bot";
    slice.set_blocked(Records::Users, id, true).await;
    let blocked = bot.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(told(&blocked)["data"]["code"], "caller_blocked");
    assert_eq!(slice.tickets.tool_calls().len(), calls);
    digest
        .call_tool("tickets_read", json!({"id": "T-1"}))
        .await
        .tool_text();
    slice.set_blocked(Records::Users, id, false).await;
    bot.call_tool("tickets_read", json!({"id": "T-1"}))
        .await
        .tool_text();
    slice.set_blocked(Records::Teams, "reports", true).await;
    let blocked = digest.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(blocked.refusal_code(), "caller_blocked");

    // A key that nobody made is refused, and a client without a credential still gets the
    // standard answer that starts sign-in.
    let mut unknown = slice.with_key(&unknown_key, None);
    assert_eq!(unknown.list_tools().await.status, StatusCode::UNAUTHORIZED);
    let mut anonymous = McpClient::stateless(&slice.gateway, None);
    let answer = anonymous.list_tools().await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert!(
        answer
            .header("www-authenticate")
            .is_some_and(|value| value.contains(&format!("resource_metadata=\"{METADATA_URL}\"")))
    );
    let support = slice.token("dave", "support");
    let mut dave = McpClient::stateless(&slice.gateway, Some(&support));
    // Tools reviewed for keys are the same tools for people, under the same names.
    assert_eq!(
        dave.list_tools().await.tool_names(),
        ["tickets_close", "tickets_read"]
    );
    slice.list_and_approve(&mut dave).await;
    assert_eq!(
        dave.list_tools().await.tool_names(),
        ["docs_search", "tickets_close", "tickets_read"]
    );
    assert_eq!(
        bot.list_tools().await.tool_names(),
        ["tickets_close", "tickets_read"]
    );
    let logs = slice.gateway.logs_now().await;
    assert!(
        [&team_key, &named_key, &other_key]
            .iter()
            .all(|key| !logs.contains(key.as_str())),
        "a key reached the gateway's log"
    );
}

/// The error in which the route check says why it refused a request. It does not know the
/// request's id.
fn told(answer: &Answer) -> Value {
    let body: Value = serde_json::from_str(&answer.body).expect("JSON");
    assert_eq!(
        (&body["jsonrpc"], &body["id"]),
        (&json!("2.0"), &Value::Null)
    );
    body["error"].clone()
}

/// A key that may not be used is refused on every request, and its holder is told why. Changes
/// apply from the next request. The refusal is recorded with the key's name.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_may_not_use_tools_is_refused_and_told_why() {
    let key = new_key();
    let setup = generations::with_support_key(&key);
    let slice = Slice::configured(Transport::Dual, setup).await;
    // A refused message would arrive as a POST. The gateway's DELETE, which ends the session of an
    // answered call, can come at any time after that answer.
    let messages = || {
        let requests = slice.tickets.requests();
        requests.iter().filter(|r| r.method == "POST").count()
    };
    let set = |change: &str| {
        let change = format!("UPDATE users SET {change} WHERE id = 'key:ticket-bot'");
        async { slice.database.execute(&{ change }).await }
    };
    for (change, undo, status, code, message, reason) in [
        (
            "tool_access = false",
            "tool_access = true",
            StatusCode::FORBIDDEN,
            "no_tool_access",
            "This API key may not use tools. Ask an administrator to allow it.",
            "the API key may not use tools",
        ),
        (
            "blocked = true",
            "blocked = false",
            StatusCode::FORBIDDEN,
            "caller_blocked",
            "This API key is blocked. Ask an administrator to unblock it.",
            "the API key is blocked",
        ),
        (
            "expires_at = now() - interval '1 second'",
            "expires_at = NULL",
            StatusCode::UNAUTHORIZED,
            "credential_not_valid",
            "This API key has expired or was replaced. Ask an administrator for a new one.",
            "the API key has expired or its secret was replaced",
        ),
        (
            "revoked_at = now()",
            "revoked_at = NULL",
            StatusCode::UNAUTHORIZED,
            "credential_not_valid",
            "This API key was revoked. Ask an administrator for a new one.",
            "the API key is revoked",
        ),
    ] {
        for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
            let mut bot = generations::client(&slice, None, version);
            bot.api_key = Some(key.clone());
            let read = bot.call_tool("tickets_read", json!({"id": "T-1"})).await;
            assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
            let reached = messages();
            let recorded = slice.audit().await.len();
            set(change).await;
            for answer in [
                bot.list_tools().await,
                bot.call_tool("tickets_read", json!({"id": "T-1"})).await,
            ] {
                assert_eq!(answer.status, status, "{change} {version}");
                let error = told(&answer);
                let text = error["message"].as_str().expect("a message");
                assert!(text.contains(message), "{text}");
                assert!(text.starts_with(&format!("{code}: ")), "{text}");
                assert_eq!(error["data"]["code"], code);
                let id = error["data"]["requestId"].as_str().expect("a request ID");
                assert!(text.ends_with(id), "{text}");
                // Only a 401 leads to a sign-in, and each one does.
                assert_eq!(
                    answer.header("www-authenticate").is_some(),
                    status == StatusCode::UNAUTHORIZED
                );
            }
            let records = slice.audit().await.split_off(recorded);
            assert_eq!(records.len(), 2, "{change}: one record for each request");
            for record in records {
                assert_eq!(record.user.as_deref(), Some("key:ticket-bot"));
                assert!(!record.allowed);
                assert_eq!(record.reason, reason);
            }
            assert_eq!(messages(), reached, "{change}");
            set(undo).await;
        }
    }
}

/// A change to a key reaches both instances at once, because nothing is remembered between requests.
/// Whatever a client then sends is refused before the gateway asks any server, also the handshake
/// that the gateway makes for clients of older versions.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_key_is_refused_at_both_instances_within_a_second() {
    use companion::admin::keys;
    let names = ["blocked", "expiring", "revoked"];
    let keys: Vec<_> = names.map(|name| (new_key(), name, "support")).to_vec();
    let setup = Setup {
        keys: keys.clone(),
        ..Setup::default()
    };
    let slice = Slice::configured(Transport::Dual, setup).await;
    let second = slice.second_instance().await;
    // Every message for a server is a POST. The DELETE that ends the session of an answered call
    // can still arrive later.
    let messages = || {
        let mut requests = slice.tickets.requests();
        requests.extend(slice.docs.requests());
        requests.iter().filter(|r| r.method == "POST").count()
    };
    for (key, name, _) in &keys {
        let mut clients = Vec::new();
        for gateway in [&slice.gateway, &second] {
            for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
                let mut client = if version == STATELESS_VERSION {
                    McpClient::stateless(gateway, None)
                } else {
                    McpClient::older(gateway, None, version)
                };
                client.api_key = Some(key.clone());
                let read = client.call_tool("tickets_read", json!({"id": "T-1"})).await;
                assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
                clients.push((version, client));
            }
        }
        let reached = messages();
        match *name {
            "blocked" => slice.set_blocked(Records::Users, "key:blocked", true).await,
            "expiring" => {
                slice
                    .database
                    .execute(
                        "UPDATE users SET expires_at = now() + interval '500 milliseconds'
                         WHERE id = 'key:expiring'",
                    )
                    .await;
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            _ => {
                let mut client = slice.database.pool.get().await.expect("connection");
                let transaction = client.transaction().await.expect("transaction");
                let actor = Actor::person("https://issuer#ada");
                let (shown, changed) = keys::revoke(&transaction, &actor, name, 1, true)
                    .await
                    .expect("revoked");
                assert!(changed, "{shown}");
                transaction.commit().await.expect("committed");
            }
        }
        let status = if *name == "blocked" {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::UNAUTHORIZED
        };
        let stopped = std::time::Instant::now();
        for (version, client) in &mut clients {
            let answer = client.call_tool("tickets_read", json!({"id": "T-1"})).await;
            assert_eq!(answer.status, status, "{name} {version}");
        }
        let waited = stopped.elapsed();
        assert!(waited < std::time::Duration::from_secs(1), "{waited:?}");
        let recorded = slice.audit().await.len();
        for (version, client) in &mut clients {
            let connecting = if *version == STATELESS_VERSION {
                client.request("server/discover", json!({})).await
            } else {
                client.initialize().await
            };
            for answer in [connecting, client.list_tools().await] {
                assert_eq!(answer.status, status, "{name} {version}");
            }
        }
        let records = slice.audit().await.split_off(recorded);
        assert_eq!(records.len(), 2 * clients.len(), "{name}");
        for record in records {
            assert_eq!(record.user, Some(format!("key:{name}")));
            assert!(!record.allowed);
        }
        assert_eq!(messages(), reached, "{name}: no server was asked");
    }
}

/// Anyone can send a request without a credential, or with a made-up key. Those are refused and
/// counted, and leave nothing in the audit log.
#[tokio::test(flavor = "multi_thread")]
async fn refused_strangers_cannot_fill_the_audit_log() {
    let slice = Slice::start(Transport::Dual).await;
    let made_up = new_key();
    for key in [None, Some(made_up.as_str()), Some("sk-of-another-product")] {
        let mut stranger = McpClient::stateless(&slice.gateway, None);
        stranger.api_key = key.map(str::to_owned);
        for answer in [
            stranger.list_tools().await,
            stranger.call_tool("tickets_read", json!({})).await,
        ] {
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
            assert_eq!(
                answer.header("www-authenticate"),
                Some(format!("Bearer resource_metadata=\"{METADATA_URL}\"").as_str())
            );
            assert!(!answer.body.contains(&made_up));
        }
    }
    let refused = ["point=\"mcp\"", "outcome=\"refused\""];
    let refused = failures::metric(&slice, "companion_checks_total", &refused).await;
    assert!((refused - 6.0).abs() < f64::EPSILON, "{refused}");
    assert!(slice.audit().await.is_empty());
    assert!(slice.tickets.requests().is_empty() && slice.docs.requests().is_empty());
}

/// Without an identity provider the same address works with keys alone, sent in either header.
#[tokio::test(flavor = "multi_thread")]
async fn without_an_identity_provider_keys_alone_work() {
    let key = new_key();
    let setup = Setup {
        keys_only: true,
        ..generations::with_support_key(&key)
    };
    let slice =
        Slice::start_set_up((Transport::Dual, Transport::Dual), setup, without_sign_in).await;
    for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
        let in_header = {
            let mut client = generations::client(&slice, None, version);
            client.api_key = Some(key.clone());
            client
        };
        for mut bot in [in_header, generations::client(&slice, Some(&key), version)] {
            generations::connect(&mut bot, version).await.result();
            assert_eq!(
                bot.list_tools().await.tool_names(),
                ["tickets_close", "tickets_read"]
            );
            let read = bot.call_tool("tickets_read", json!({"id": "T-1"})).await;
            assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
        }
    }
    assert!(slice.docs.requests().is_empty());
    for request in slice.tickets.requests() {
        let sent = format!("{:?}", request.headers);
        assert!(!sent.contains(&key), "the key was sent on");
    }
    // Nobody verifies a token here, so none counts. There is no sign-in to lead anyone to.
    let token = slice.token("dave", "support");
    for (token, key) in [
        (None, None),
        (Some(&token), None),
        (Some(&key), Some(&key)),
        (Some(&token), Some(&key)),
    ] {
        let mut caller = McpClient::stateless(&slice.gateway, token.map(String::as_str));
        caller.api_key = key.cloned();
        let refused = caller.list_tools().await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
        assert_eq!(refused.header("www-authenticate"), Some("Bearer"));
    }
    let metadata = slice.gateway.client().get(slice.gateway.url(METADATA_PATH));
    let metadata = metadata.send().await.expect("answered");
    assert_eq!(metadata.status(), StatusCode::NOT_FOUND);
}

/// The example as its comment on `mcpAuthentication` says to change it without an identity
/// provider.
fn without_sign_in(config: &str) -> String {
    let mut kept = String::new();
    let mut skipping = false;
    for line in config.lines() {
        if line.contains("/.well-known/oauth-") {
            continue;
        }
        let setting = line.starts_with("    ") && !line.starts_with("     ") && !line.contains('#');
        if setting {
            skipping = line.starts_with("    mcpAuthentication:");
        }
        if !skipping {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    assert!(!kept.contains("*sign-in") && kept.contains("extAuthz: &who"));
    kept
}

/// Nothing a caller sends can name the caller: not the entry the check answers with, as a header
/// or in the request, and not a header the gateway sets.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_cannot_name_another() {
    let slice = Slice::start(Transport::Stateless).await;
    let token = slice.token("alice", "ml-platform");
    let forged = json!({"kind": "token", "user": "someone", "team": "support", "roles": []});
    let body = |id: i64| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "identity": forged,
               "params": {"name": "tickets_read", "arguments": {"id": "T-1"}, "identity": forged,
                          "_meta": {"identity": forged,
                                    "io.modelcontextprotocol/protocolVersion": STATELESS_VERSION,
                                    "io.modelcontextprotocol/clientInfo":
                                        {"name": "test", "version": "1"},
                                    "io.modelcontextprotocol/clientCapabilities": {}}}})
    };
    for token in [Some(&token), None] {
        let mut request = slice
            .gateway
            .client()
            .post(slice.gateway.url(GATEWAY_MCP_PATH))
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", STATELESS_VERSION)
            .header("mcp-method", "tools/call")
            .header("mcp-name", "tickets_read")
            .header("identity", forged.to_string())
            .header("extauthz", json!({"identity": forged}).to_string())
            .json(&body(1));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let answer = request.send().await.expect("answered");
        let status = answer.status();
        let text = answer.text().await.expect("text");
        if token.is_some() {
            assert!(text.contains("unknown_tool"), "{status}: {text}");
        } else {
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
        }
    }
    let records = slice.audit().await;
    let alice = format!("{}#alice", slice.issuer.issuer());
    assert!(
        records
            .iter()
            .all(|row| row.user.as_deref() == Some(&alice) && !row.allowed),
        "{records:?}"
    );
    assert!(slice.tickets.tool_calls().is_empty());
}

/// The address of the authorization server metadata that the gateway serves for sign-in.
const SIGN_IN_PATH: &str = "/.well-known/oauth-authorization-server/mcp";

/// Sign-in needs four addresses that answer without a token, besides the resource metadata.
/// Nothing else does.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_sign_in_addresses_answer_without_a_token() {
    let slice = Slice::start(Transport::Stateless).await;
    let gateway = &slice.gateway;
    let ask = |method: &str, path: String| {
        let method = Method::from_bytes(method.as_bytes()).expect("method");
        async move {
            let answer = gateway
                .client()
                .request(method, gateway.url(&path))
                .json(&json!({"redirect_uris": ["http://127.0.0.1/callback"]}))
                .send()
                .await
                .expect("answered");
            (answer.status(), answer.json::<Value>().await.ok())
        }
    };
    let (status, metadata) = ask("GET", SIGN_IN_PATH.to_owned()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(metadata.expect("JSON")["issuer"], slice.issuer.issuer());
    // A registration goes on to the issuer, which decides about it.
    let (status, client) = ask("POST", format!("{SIGN_IN_PATH}/client-registration")).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(client.expect("JSON")["client_id"], REGISTERED_CLIENT_ID);

    let open = [
        ("GET", METADATA_PATH.to_owned()),
        ("GET", SIGN_IN_PATH.to_owned()),
        ("GET", format!("{SIGN_IN_PATH}/authorize")),
        ("POST", format!("{SIGN_IN_PATH}/token")),
        ("POST", format!("{SIGN_IN_PATH}/client-registration")),
    ];
    // The resource metadata answers any method alike, with the same public text.
    let mut paths: Vec<String> = open[1..].iter().map(|(_, path)| path.clone()).collect();
    paths.extend(
        [
            GATEWAY_MCP_PATH,
            "/",
            "/mcp/client-registration",
            "/client-registration",
            "/.well-known/oauth-authorization-server",
            "/.well-known/oauth-authorization-server/mcp/",
            "/.well-known/oauth-authorization-server/mcp/other",
            "/.well-known/oauth-authorization-server/mcp/x/client-registration",
            "/.well-known/oauth-authorization-server/other/client-registration",
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-protected-resource/mcp/client-registration",
            "/.well-known/openid-configuration",
        ]
        .map(str::to_owned),
    );
    for path in paths {
        for method in ["GET", "POST", "PUT", "DELETE", "PATCH"] {
            let (status, body) = ask(method, path.clone()).await;
            if open.contains(&(method, path.clone())) {
                assert_ne!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
                assert_ne!(status, StatusCode::FORBIDDEN, "{method} {path}");
                // Not one of the answers the gateway gives to MCP requests.
                assert!(
                    body.is_none_or(|body| body.get("jsonrpc").is_none()),
                    "{method} {path}"
                );
                continue;
            }
            assert!(
                [
                    StatusCode::UNAUTHORIZED,
                    StatusCode::FORBIDDEN,
                    StatusCode::NOT_FOUND
                ]
                .contains(&status),
                "{method} {path} answered {status}"
            );
        }
    }
    assert!(slice.docs.requests().is_empty() && slice.tickets.requests().is_empty());
}

/// With `clientId`, the gateway gives every client the ID registered with the provider, so a
/// client that knows only the MCP address can find where and how to sign in.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_finds_sign_in_from_the_mcp_address_alone() {
    let slice = Slice::configured(
        Transport::Stateless,
        Setup {
            gateway: vec![(
                "      mode: optional\n      issuer:",
                "      mode: optional\n      clientId: registered-id\n      issuer:".to_owned(),
            )],
            ..Setup::default()
        },
    )
    .await;
    // Requests arrive as from the HTTPS proxy in front of the gateway, which passes on the public
    // host. A client goes where each answer sends it, so every address must be on that host.
    let public = reqwest::Url::parse(RESOURCE).expect("a URL");
    let gateway = &slice.gateway;
    let ask = |method: Method, url: &str| {
        let url = reqwest::Url::parse(url).expect("a URL");
        assert_eq!(url.origin(), public.origin(), "{url}");
        gateway
            .client()
            .request(method, gateway.url(url.path()))
            .header("host", public.host_str().expect("a host"))
            .header("x-forwarded-proto", public.scheme())
    };
    let get = |url: String| {
        let request = ask(Method::GET, &url);
        async move {
            let answer = request.send().await.expect("answered");
            assert_eq!(answer.status(), StatusCode::OK, "{url}");
            answer.json::<Value>().await.expect("JSON")
        }
    };
    let refused = McpClient::stateless(gateway, None).list_tools().await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    let challenge = refused.header("www-authenticate").expect("a challenge");
    let metadata_url = challenge
        .split_once("resource_metadata=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .expect("the metadata address")
        .0;
    let resource = get(metadata_url.to_owned()).await;
    assert_eq!(resource["resource"], RESOURCE);
    // The metadata of an issuer is at a well-known address before the issuer's path.
    let mut server_url = reqwest::Url::parse(
        resource["authorization_servers"][0]
            .as_str()
            .expect("an issuer"),
    )
    .expect("a URL");
    let path = format!(
        "/.well-known/oauth-authorization-server{}",
        server_url.path()
    );
    server_url.set_path(&path);
    let server = get(server_url.into()).await;
    assert_eq!(
        server["token_endpoint"],
        format!("{}/token", slice.issuer.issuer())
    );
    let registration = server["registration_endpoint"].as_str().expect("a URL");
    let registered: Value = ask(Method::POST, registration)
        .json(&json!({"redirect_uris": ["http://127.0.0.1/callback"]}))
        .send()
        .await
        .expect("answered")
        .json()
        .await
        .expect("JSON");
    assert_eq!(registered["client_id"], "registered-id");
}

/// Microsoft Entra ID needs the gateway to take a parameter off sign-in requests, on addresses
/// of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_that_needs_the_gateway_for_sign_in_gets_its_requests() {
    const TENANT: &str = "https://login.microsoftonline.com/11111111-2222-3333-4444-555555555555";
    let slice = Slice::configured(
        Transport::Stateless,
        Setup {
            gateway: vec![(
                "      mode: optional\n      issuer: https://identity.example.test",
                format!(
                    "      mode: optional\n      provider: {{entra: {{}}}}\n      \
                     clientId: registered-id\n      issuer: {TENANT}/v2.0"
                ),
            )],
            ..Setup::default()
        },
    )
    .await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let answer = client
        .get(slice.gateway.url(&format!(
            "{SIGN_IN_PATH}/authorize?client_id=registered-id&state=s\
             &resource=https%3A%2F%2Fmcp.example.test%2Fmcp"
        )))
        .send()
        .await
        .expect("answered");
    assert!(answer.status().is_redirection(), "{}", answer.status());
    let location = answer.headers()["location"].to_str().expect("text");
    assert!(location.starts_with(TENANT), "{location}");
    assert!(location.contains("state=s") && !location.contains("resource="));
    // The test gateway cannot reach the provider, so this shows only that the request gets as
    // far as being sent on, and is not refused for having no token.
    let answer = client
        .post(slice.gateway.url(&format!("{SIGN_IN_PATH}/token")))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("grant_type=authorization_code&code=c")
        .send()
        .await
        .expect("answered");
    assert!(answer.status().is_server_error(), "{}", answer.status());
}

/// Cedar decides every tool call and filters every tool list through the hook; a hidden tool and
/// a refused one get the same answer. Every request signs in independently. Every
/// decision is in the audit log, without the arguments; and when the hook cannot be reached,
/// calls are refused.
#[tokio::test(flavor = "multi_thread")]
async fn cedar_decides_every_mcp_tool_call_through_the_companion() {
    let mut slice = Slice::start(Transport::Stateless).await;
    let support = slice.token("dave", "support");
    let platform = slice.token("alice", "ml-platform");
    let mut dave = McpClient::stateless(&slice.gateway, Some(&support));
    let mut alice = McpClient::stateless(&slice.gateway, Some(&platform));
    let discover = dave.request("server/discover", json!({})).await;
    assert_eq!(
        discover.result()["supportedVersions"],
        json!([STATELESS_VERSION])
    );
    let dave_first = slice.docs.requests().len();
    assert_eq!(dave_first, 0, "the gateway answers discovery itself");
    let mut anonymous = McpClient::stateless(&slice.gateway, None);
    for answer in [
        anonymous.request("server/discover", json!({})).await,
        anonymous.list_tools().await,
        anonymous
            .call_tool("docs_search", json!({"query":"x"}))
            .await,
    ] {
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        assert!(
            answer.header("www-authenticate").is_some_and(
                |value| value.contains(&format!("resource_metadata=\"{METADATA_URL}\""))
            )
        );
    }
    assert_eq!(slice.docs.requests().len(), dave_first);

    // Each caller sees only the tools a policy could permit: the docs server for everyone, the
    // tickets server for support, and never `delete`, which is forbidden to all. The close tool is
    // shown to support although some tickets may not be closed.
    let dave_list = dave.list_tools().await;
    assert_eq!(
        dave_list.tool_names(),
        ["docs_search", "tickets_close", "tickets_read"]
    );
    let first_alice_request = slice.docs.requests().len();
    let alice_list = alice.list_tools().await;
    assert_eq!(alice_list.tool_names(), ["docs_search"]);

    // Calls are decided on the caller, server, tool, and arguments.
    let read = dave.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    let close = dave
        .call_tool(
            "tickets_close",
            json!({"id": "T-1", "reason": SECRET_ARGUMENT}),
        )
        .await;
    assert_eq!(close.tool_text(), slice.tickets.result_text("close"));
    let search = alice
        .call_tool("docs_search", json!({"query": "budgets"}))
        .await;
    assert_eq!(search.tool_text(), slice.docs.result_text("search"));

    // No refused call reaches the server.
    let before = slice.tickets.tool_calls().len();
    let refused = [
        dave.call_tool("tickets_close", json!({"id": "SEC-1", "reason": "done"}))
            .await,
        dave.call_tool("tickets_delete", json!({"id": "T-1"})).await,
        dave.call_tool("tickets_close", json!({"id": 7, "reason": SECRET_ARGUMENT}))
            .await,
        alice.call_tool("tickets_read", json!({"id": "T-1"})).await,
    ];
    assert_eq!(
        refused.each_ref().map(|answer| answer.refusal_code()),
        [
            "not_permitted",
            "unknown_tool",
            "invalid_argument",
            "unknown_tool"
        ]
    );
    assert_eq!(slice.tickets.tool_calls().len(), before);

    // A different caller can use the same tool on the next request.
    let before_dave_search = slice.docs.requests().len();
    let dave_search = dave.call_tool("docs_search", json!({"query": "x"})).await;
    assert_eq!(dave_search.tool_text(), slice.docs.result_text("search"));

    // Each server got its own credential on every request, never a caller's token: tickets its
    // stored key, docs a token exchanged for its audience from the caller's token. Compared
    // without assert_eq!, so a failure does not print credentials.
    let authorizations = |server: &McpServer| -> Vec<String> {
        server
            .requests()
            .iter()
            .map(|request| {
                let values: Vec<_> = request.headers.get_all("authorization").iter().collect();
                assert!(values.len() == 1, "{} got one credential", server.name());
                values[0].to_str().unwrap_or_default().to_owned()
            })
            .collect()
    };
    let stored = format!("Bearer {}", slice.tickets_key);
    assert!(
        authorizations(&slice.tickets)
            .iter()
            .all(|value| *value == stored),
        "tickets did not get exactly its stored key"
    );
    let exchanges = slice.issuer.exchanges();
    assert!(
        exchanges
            .iter()
            .all(|exchange| exchange.audiences == [DOCS_AUDIENCE]),
        "an exchange asked for another audience"
    );
    // Each call to docs carries a token exchanged from the token of the caller who made it,
    // naming that caller: alice's search first, then dave's.
    let issued_for = |caller: &str| -> Vec<String> {
        exchanges
            .iter()
            .filter(|exchange| exchange.subject_token.as_deref() == Some(caller))
            .filter_map(|exchange| exchange.issued_token.as_deref())
            .map(|token| format!("Bearer {token}"))
            .collect()
    };
    let docs_calls: Vec<String> = slice
        .docs
        .requests_for("tools/call")
        .iter()
        .map(|request| {
            request
                .header("authorization")
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert!(
        docs_calls.len() == 2
            && issued_for(&platform).contains(&docs_calls[0])
            && issued_for(&support).contains(&docs_calls[1]),
        "a docs call did not carry its own caller's exchanged token"
    );
    // Discovery and each list carry their own caller's exchanged token.
    let (alice_tokens, dave_tokens) = (issued_for(&platform), issued_for(&support));
    let requests = slice.docs.requests();
    assert_eq!(slice.docs.requests_for("tools/list").len(), 2);
    for (index, request) in requests.iter().enumerate() {
        let tokens = if (first_alice_request..before_dave_search).contains(&index) {
            &alice_tokens
        } else {
            &dave_tokens
        };
        assert!(
            tokens
                .iter()
                .any(|token| Some(token.as_str()) == request.header("authorization"))
        );
    }
    for server in [&slice.docs, &slice.tickets] {
        assert!(
            server
                .requests()
                .iter()
                .all(|request| request.header(SESSION_HEADER).is_none())
        );
        assert!(server.requests_for("initialize").is_empty());
    }
    for (token, user) in [(&docs_calls[0], "alice"), (&docs_calls[1], "dave")] {
        assert_eq!(
            subject_of(token.trim_start_matches("Bearer ")).as_deref(),
            Some(user)
        );
    }
    let issued: Vec<String> = exchanges
        .iter()
        .filter_map(|exchange| exchange.issued_token.as_deref())
        .map(|token| format!("Bearer {token}"))
        .collect();
    assert!(
        authorizations(&slice.docs)
            .iter()
            .all(|value| issued.contains(value)),
        "docs got a credential that was not exchanged for it"
    );
    for caller in [&support, &platform] {
        assert!(
            exchanges
                .iter()
                .any(|exchange| exchange.subject_token.as_deref() == Some(caller.as_str())),
            "a caller's token was not exchanged"
        );
    }
    // No part of any request to either server (headers, query, body) holds a caller's token or
    // the other server's credential; the authorization header was checked above.
    for (server, others) in [
        (&slice.docs, vec![slice.tickets_key.clone()]),
        (&slice.tickets, issued.clone()),
    ] {
        for request in server.requests() {
            let mut parts: Vec<String> = request
                .headers
                .iter()
                .filter(|(name, _)| *name != "authorization")
                .map(|(_, value)| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .collect();
            parts.push(request.query.clone().unwrap_or_default());
            parts.push(String::from_utf8_lossy(&request.body).into_owned());
            let secrets = [support.as_str(), platform.as_str()].into_iter().chain(
                others
                    .iter()
                    .map(|other| other.trim_start_matches("Bearer ")),
            );
            for secret in secrets {
                assert!(
                    parts.iter().all(|part| !part.contains(secret)),
                    "a credential not meant for {} reached it",
                    server.name()
                );
            }
        }
    }

    // Every decision is recorded, naming the caller, server, and tool, without the arguments.
    let records = slice.audit().await;
    let calls: Vec<(Option<&str>, Option<&str>, bool)> = records
        .iter()
        .filter(|row| row.action.as_deref() == Some("tools/call"))
        .map(|row| (row.server.as_deref(), row.tool.as_deref(), row.allowed))
        .collect();
    assert_eq!(
        calls,
        [
            (Some("tickets"), Some("read"), true),
            (Some("tickets"), Some("close"), true),
            (Some("docs"), Some("search"), true),
            (Some("tickets"), Some("close"), false),
            (Some("tickets"), Some("delete"), false),
            (Some("tickets"), Some("close"), false),
            (Some("tickets"), Some("read"), false),
            (Some("docs"), Some("search"), true),
        ]
    );
    // The audit says why a policy could not be decided, without the argument.
    let reasons: Vec<&str> = records
        .iter()
        .filter(|row| {
            row.action.as_deref() == Some("tools/call") && row.tool.as_deref() == Some("close")
        })
        .map(|row| row.reason.as_str())
        .collect();
    assert_eq!(
        reasons[..2],
        ["allowed", "the policy does not allow the call"]
    );
    assert!(
        reasons[2].starts_with(
            "the policy does not allow the call: policy mcp-tickets-keep-security-open cannot be \
             decided: "
        ),
        "{reasons:?}"
    );
    // Calls to the stored-key server are recorded under the caller who made them, though the
    // server only ever sees the gateway's key.
    let ticket_callers: Vec<&str> = records
        .iter()
        .filter(|row| {
            row.action.as_deref() == Some("tools/call") && row.server.as_deref() == Some("tickets")
        })
        .filter_map(|row| row.user.as_deref())
        .collect();
    let (dave_user, alice_user) = (
        format!("{}#dave", slice.issuer.issuer()),
        format!("{}#alice", slice.issuer.issuer()),
    );
    assert_eq!(
        ticket_callers,
        [
            &dave_user,
            &dave_user,
            &dave_user,
            &dave_user,
            &dave_user,
            &alice_user
        ]
    );
    let lists: Vec<&AuditRow> = records
        .iter()
        .filter(|row| {
            row.point == "mcp_list"
                && row
                    .user
                    .as_deref()
                    .is_some_and(|user| user.ends_with("#alice"))
        })
        .collect();
    let [list] = lists.as_slice() else {
        panic!("one record for one list: {lists:?}");
    };
    assert!(list.allowed && list.policy_version.is_some());
    assert_eq!((&list.server, &list.tool), (&None, &None));
    assert_eq!(
        list.tool_counts,
        json!([counts("docs", [1, 1, 0]), counts("tickets", [3, 0, 3])])
    );
    assert!(
        records
            .iter()
            .filter(|row| { row.action.as_deref() == Some("tools/call") })
            .all(|row| row.policy_version.is_some()),
        "every tool call that reached the policy names its version"
    );
    let client = slice.database.pool.get().await.expect("connection");
    let stored: i64 = client
        .query_one(
            "SELECT count(*) FROM audit_log WHERE row_to_json(audit_log)::text LIKE $1",
            &[&format!("%{SECRET_ARGUMENT}%")],
        )
        .await
        .expect("search")
        .get(0);
    assert_eq!(stored, 0, "an argument reached the audit log");
    // The admin history and lookup must agree with the decisions for the live calls.
    use companion::admin::store::{Caller, decisions_of_request, requests_of_caller};
    let pool = &slice.database.pool;
    let history = requests_of_caller(pool, &Caller::User(dave_user), None, i64::MAX, 50)
        .await
        .expect("MCP history");
    for allowed in [true, false] {
        let call = history
            .iter()
            .find(|item| {
                let last = &item["last_decision"];
                last["action"] == "tools/call"
                    && last["server"] == "tickets"
                    && last["tool"] == "close"
                    && last["allowed"] == allowed
            })
            .expect("a decision for closing a ticket");
        let decisions =
            decisions_of_request(pool, call["request_id"].as_str().expect("request ID"))
                .await
                .expect("MCP request lookup");
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0]["allowed"], allowed);
        assert_eq!(decisions[0]["tool"], "close");
        let views = json!([call, decisions]).to_string();
        assert!(
            !views.contains(SECRET_ARGUMENT)
                && !views.contains(&slice.tickets.result_text("close"))
        );
    }
    // With the companion service stopped, calls and lists are refused and reach no server.
    stop_companion(&mut slice.stop_companion, &mut slice.companion).await;
    let before = slice.docs.tool_calls().len();
    let lists_before = (
        slice.docs.requests_for("tools/list").len(),
        slice.tickets.requests_for("tools/list").len(),
    );
    let failed_call = dave.call_tool("docs_search", json!({"query": "x"})).await;
    let failed_list = dave.list_tools().await;
    for answer in [
        &failed_call,
        &failed_list,
        &dave_list,
        &alice_list,
        &read,
        &close,
        &search,
        &discover,
        &dave_search,
    ]
    .into_iter()
    .chain(refused.iter())
    {
        let headers = format!("{:?}", answer.headers);
        assert!(
            !answer.body.contains(&slice.tickets_key) && !headers.contains(&slice.tickets_key),
            "an answer carried the stored key"
        );
    }

    for answer in [&failed_call, &failed_list] {
        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    }
    // Read both logs after the final request.
    let stored_key: i64 = client
        .query_one(
            "SELECT count(*) FROM audit_log WHERE row_to_json(audit_log)::text LIKE $1",
            &[&format!("%{}%", slice.tickets_key)],
        )
        .await
        .expect("search")
        .get(0);
    assert!(stored_key == 0, "the stored key reached the audit log");
    let logs = slice.gateway.logs_now().await;
    assert!(
        logs.contains("tools/call"),
        "the gateway's log of the tool calls was not read"
    );
    assert!(
        !logs.contains(SECRET_ARGUMENT),
        "an argument reached the gateway's log"
    );
    assert!(
        !logs.contains(&slice.tickets_key),
        "the stored key reached the gateway's log"
    );
    assert_eq!(slice.docs.tool_calls().len(), before);
    assert_eq!(
        (
            slice.docs.requests_for("tools/list").len(),
            slice.tickets.requests_for("tools/list").len(),
        ),
        lists_before,
        "a tool list reached a server without its check"
    );
}

/// A policy that permits a server is all its tools need. The example schema declares none of the
/// docs server's tools.
#[tokio::test(flavor = "multi_thread")]
async fn a_permit_for_a_server_is_enough_to_use_tools_nobody_declared() {
    let slice = Slice::configured(
        Transport::Dual,
        Setup {
            policies: r#"@id("no-secrets") forbid (principal, action, resource == McpServer::"docs")
                when { context.input.filter.path like "*secret*" };"#,
            ..Setup::default()
        },
    )
    .await;
    let support = slice.token("dave", "support");
    let platform = slice.token("alice", "ml-platform");
    let mut dave = McpClient::stateless(&slice.gateway, Some(&support));
    let mut alice = McpClient::stateless(&slice.gateway, Some(&platform));

    // Both servers get new tools, with the arguments real servers take.
    let open_object = json!({"type": "object", "additionalProperties": true});
    let tool = |name: &str| json!({"name": name, "inputSchema": open_object});
    slice.docs.set_tools(vec![
        json!({"name": "run_operation", "inputSchema": {
            "type": "object",
            "properties": {"operation": {"type": "string"}, "arguments": open_object},
            "required": ["operation"],
        }}),
        tool("query"),
    ]);
    slice.tickets.set_tools(vec![tool("export")]);

    // Whoever the policy permits the server to is shown its tools, and nobody else.
    let docs_tools = ["docs_query", "docs_run_operation"];
    assert_eq!(
        dave.list_tools().await.tool_names(),
        ["docs_query", "docs_run_operation", "tickets_export"]
    );
    assert_eq!(alice.list_tools().await.tool_names(), docs_tools);
    let hidden = alice.call_tool("tickets_export", json!({})).await;
    assert_eq!(hidden.refusal_code(), "unknown_tool");
    assert!(slice.tickets.tool_calls().is_empty());

    // Every call arrives as it was made.
    let calls = [
        (
            "run_operation",
            json!({"operation": "get_repository", "arguments": {"owner": "o", "repo": "r"}}),
        ),
        (
            "query",
            json!({"filter": {"path": "/a", "any": [{"price": 12.75}, {"tags": ["a", null, 3, true]}]}}),
        ),
        ("query", json!({"cursor": null, "limit": 10, "weight": 0.1})),
        ("query", json!({})),
    ];
    for (tool, arguments) in &calls {
        let answer = alice
            .call_tool(&format!("docs_{tool}"), arguments.clone())
            .await;
        assert_eq!(answer.tool_text(), slice.docs.result_text(tool));
        let (reached, received) = slice.docs.tool_calls().pop().expect("a call");
        assert_eq!((reached.as_str(), &received), (*tool, arguments));
    }
    // Clients may also leave empty arguments out, or send null.
    for params in [
        json!({"name": "docs_query"}),
        json!({"name": "docs_query", "arguments": null}),
    ] {
        let answer = alice.request("tools/call", params.clone()).await;
        assert_eq!(
            answer.tool_text(),
            slice.docs.result_text("query"),
            "{params}"
        );
    }

    // The same holds for a client of an older version.
    let mut older = McpClient::older(&slice.gateway, Some(&platform), "2025-11-25");
    older.initialize().await.result();
    assert_eq!(older.list_tools().await.tool_names(), docs_tools);
    let arguments = json!({"operation": "search", "arguments": {"text": ["a", null, 1.5]}});
    let answer = older
        .call_tool("docs_run_operation", arguments.clone())
        .await;
    assert_eq!(answer.tool_text(), slice.docs.result_text("run_operation"));
    let received = slice.docs.tool_calls().pop().expect("a call");
    assert_eq!(received, ("run_operation".to_owned(), arguments));

    // The policy about one argument of a server's tools refuses a call it is about. An argument of
    // another type is no reason to refuse, and the audit says that the policy was skipped.
    let count = slice.docs.tool_calls().len();
    let secret = json!({"filter": {"path": "/secret/a"}, "limit": 1});
    let refused = alice.call_tool("docs_query", secret).await;
    assert_eq!(refused.refusal_code(), "not_permitted");
    assert_eq!(slice.docs.tool_calls().len(), count);
    let answer = alice
        .call_tool("docs_query", json!({"filter": {"path": ["/a"]}}))
        .await;
    assert_eq!(answer.tool_text(), slice.docs.result_text("query"));
    let records = slice.audit().await;
    let reasons: Vec<&str> = records
        .iter()
        .filter(|row| {
            row.action.as_deref() == Some("tools/call") && row.server.as_deref() == Some("docs")
        })
        .map(|row| row.reason.as_str())
        .collect();
    let skipped = format!("allowed; {SKIPPED}no-secrets");
    let (earlier, last) = reasons.split_at(reasons.len() - 2);
    assert!(
        earlier.iter().all(|reason| *reason == "allowed"),
        "{earlier:?}"
    );
    assert_eq!(last, ["the policy does not allow the call", &skipped]);
}

/// The example passes on a call of several megabytes, or with very many values, unchanged, and a
/// result of several megabytes too.
#[tokio::test(flavor = "multi_thread")]
async fn large_calls_pass_with_the_shipped_limits() {
    let slice = Slice::start(Transport::Stateless).await;
    let token = slice.token("alice", "ml-platform");
    let mut alice = McpClient::stateless(&slice.gateway, Some(&token));
    let numbers: Vec<usize> = (0..500_000).collect();
    for arguments in [
        json!({"attachment": "x".repeat(15 << 20)}),
        json!({"numbers": numbers}),
    ] {
        let answer = alice.call_tool("docs_search", arguments.clone()).await;
        assert_eq!(answer.tool_text(), slice.docs.result_text("search"));
        let (_, received) = slice.docs.tool_calls().pop().expect("a call");
        assert!(received == arguments, "the call arrived changed");
    }
    slice.docs.pad_results("x".repeat(8 << 20));
    let answer = alice.call_tool("docs_search", json!({})).await;
    let expected = slice.docs.result_text("search") + &"x".repeat(8 << 20);
    assert!(answer.tool_text() == expected, "the result arrived changed");
}
