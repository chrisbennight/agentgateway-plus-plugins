//! The companion service as agentgateway's MCP hook, end to end: the pinned agentgateway image
//! serving two fake MCP servers behind one endpoint with MCP sign-in, the companion service
//! answering the `mcpGuardrails` processor, and the Cedar policy service loaded with the example
//! policies (`examples/cedar`), whose `docs` and `tickets` servers these fakes stand in for.

mod tls;

use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::{API_KEY_HEADER, Gateway, LISTENER_PORT};
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, REGISTERED_CLIENT_ID, TokenIssuer};
use behaviour_tests::mcp_server::{McpServer, SESSION_HEADER, STATELESS_VERSION, Transport};
use companion::admin::store::{Actor, Records, decide_tool, pending_tools, set_blocked};
use companion::check::input::{CHECK_CONTEXT, GATEWAY_CHECK};
use companion::mcp::{REFUSED, UNEXAMINED};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::first_slice::check_policy;
use crate::gateway::sha256_reference;
use crate::mcp_client::{GATEWAY_MCP_PATH, METADATA_PATH, McpClient, PROTOCOL_VERSION};
use crate::policy::PolicyService;
use crate::support::{Database, config_with_policy, wait_until_ready};

const RESOURCE: &str = "https://mcp.example.test/mcp";
const METADATA_URL: &str = "https://mcp.example.test/.well-known/oauth-protected-resource/mcp";
const MODEL_RESOURCE: &str = "https://models.example.test";
const ADMIN_RESOURCE: &str = "https://admin.example.test";

/// An argument value that must never reach a log or the audit log.
const SECRET_ARGUMENT: &str = "argument-that-must-not-be-logged";

/// Everything the test runs.
struct Slice {
    database: Database,
    _policy: PolicyService,
    stop_companion: Option<oneshot::Sender<()>>,
    companion: Option<JoinHandle<Result<(), companion::Error>>>,
    issuer: TokenIssuer,
    docs: McpServer,
    tickets: McpServer,
    _tls: tls::Listener,
    /// The stored key the tickets server is sent.
    tickets_key: String,
    gateway: Gateway,
    /// The companion's check and HTTP ports, for a second gateway.
    checks_port: u16,
    http_port: u16,
}

/// What a test changes in the example configuration, as an operator would. By default nothing.
#[derive(Default)]
struct Setup {
    /// Lines added under `[sign_in]` of the companion's settings.
    sign_in: &'static str,
    /// Lines added to the issuer under `[[sign_in.issuers]]`.
    issuer: &'static str,
    /// Text of `mcp.yaml` and what replaces it. Each must be in the file.
    gateway: Vec<(&'static str, String)>,
}

/// The empty list of API keys in the example gateway configuration.
const NO_KEYS: &str = "keys: []";

/// The gateway's list of `keys`, each a key with its metadata.
fn keys(keys: &[(&str, Value)]) -> String {
    let entries: Vec<Value> = keys
        .iter()
        .map(|(key, metadata)| json!({"keyHash": sha256_reference(key), "metadata": metadata}))
        .collect();
    format!("keys: {}", json!(entries))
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
    async fn start(docs_transport: Transport) -> Self {
        Self::start_with(docs_transport, Setup::default()).await
    }

    async fn start_with(docs_transport: Transport, setup: Setup) -> Self {
        let database = Database::migrated_with_models(&[("general", "general-chat")]).await;
        let policy = PolicyService::start().await;
        let issuer = TokenIssuer::start().await.expect("issuer");
        let sign_in = format!(
            r#"
            [policy]
            kind = "cedar"
            url = "http://{}"
            timeout_ms = 150
            [sign_in]
            model_resource = "{MODEL_RESOURCE}"
            mcp_resource = "{RESOURCE}"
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
            setup.sign_in,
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

        let docs = McpServer::with_transport("docs", &["search"], docs_transport)
            .await
            .expect("docs");
        let tickets = McpServer::with_transport(
            "tickets",
            &["read", "close", "delete"],
            Transport::Stateless,
        )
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
            .replace("policies: {backendTLS: {}}", "")
            .replace("companion:9000", &check)
            .replace("http://docs:8080/mcp", &docs.url_from_gateway())
            .replace("https://tickets.example.test/mcp", &tls.url);
        let tickets_key = random_hex();
        let gateway = Gateway::start_with_text(
            &config,
            &[
                (TICKETS_KEY_FILE, tickets_key.as_bytes()),
                ("jwks.json", jwks.as_bytes()),
                ("tickets.crt", tls.certificate.as_bytes()),
            ],
        )
        .await
        .expect("gateway");
        Self {
            database,
            _policy: policy,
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
        }
    }

    /// An access token for the MCP endpoint, for a member of `team`.
    fn token(&self, subject: &str, team: &str) -> String {
        let mut claims = self.issuer.standard_claims(subject);
        claims["aud"] = json!(RESOURCE);
        claims["team"] = json!(team);
        self.issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token")
    }

    /// Approves every tool definition waiting for review and returns how many there were. A tool
    /// stays hidden until its definition has been seen in a list and approved.
    async fn approve_new_definitions(&self) -> usize {
        let pool = &self.database.pool;
        let reviews = pending_tools(pool, i64::MAX, 100).await.expect("pending");
        for item in &reviews {
            decide(pool, item["id"].as_i64().expect("review id"), true).await;
        }
        reviews.len()
    }

    /// A 2026-07-28 client that sends `key`, and `token` beside it if given.
    fn with_key(&self, key: &str, token: Option<&str>) -> McpClient<'_> {
        let mut client = McpClient::stateless(&self.gateway, token);
        client.api_key = Some(key.to_owned());
        client
    }

    /// Lists the tools as `client`, then approves every tool waiting for review.
    async fn approve_all(&self, client: &mut McpClient<'_>) {
        client.list_tools().await;
        self.approve_new_definitions().await;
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
                        policy_version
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
            })
            .collect()
    }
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
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_accepts_a_token_that_names_it_and_refuses_one_that_names_only_another_api() {
    let slice = Slice::start(Transport::Stateless).await;
    for api in [MODEL_RESOURCE, ADMIN_RESOURCE] {
        let mut claims = slice.issuer.standard_claims("dave");
        claims["team"] = json!("support");
        claims["aud"] = json!(api);
        let token = slice
            .issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token");
        let mut client = McpClient::stateless(&slice.gateway, Some(&token));
        let before = (slice.docs.requests().len(), slice.tickets.requests().len());
        let answer = client.list_tools().await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        assert!(
            answer.header("www-authenticate").is_some_and(
                |value| value.contains(&format!("resource_metadata=\"{METADATA_URL}\""))
            )
        );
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
        let mut client = McpClient::stateless(&slice.gateway, Some(&token));
        slice.approve_all(&mut client).await;
        let read = client.call_tool("tickets_read", json!({"id": "T-1"})).await;
        assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    }
}

/// One client ID as the audience of every token, as some providers issue them. Listed for both
/// APIs, it works for both.
#[tokio::test(flavor = "multi_thread")]
async fn one_client_id_listed_for_models_and_mcp_works_for_both() {
    const CLIENT_ID: &str = "one-client-id";
    let slice = Slice::start_with(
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
    slice.approve_all(&mut client).await;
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
    assert_eq!(answer.result()["isError"], true);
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

/// The example works with keys added in both places, by team and by the key's own name, with the
/// same policy, blocking, and audit rules as for people.
#[tokio::test(flavor = "multi_thread")]
async fn api_keys_use_tools_under_their_own_identity() {
    let [team_key, named_key, other_key, unknown_key] = [(); 4].map(|()| random_hex());
    let slice = Slice::start_with(
        Transport::Stateless,
        Setup {
            sign_in: "mcp_api_keys = true",
            gateway: vec![(
                NO_KEYS,
                keys(&[
                    (&team_key, json!({"team": "support", "name": "ticket-bot"})),
                    (
                        &named_key,
                        json!({"team": "reports", "name": "ticket-digest"}),
                    ),
                    (&other_key, json!({"team": "reports", "name": "other"})),
                ]),
            )],
            ..Setup::default()
        },
    )
    .await;
    let mut bot = slice.with_key(&team_key, None);
    slice.approve_all(&mut bot).await;

    // The team's policy. The docs server needs a user's token, so keys are not offered it.
    // With one server for keys, its tools have no prefix.
    assert_eq!(bot.list_tools().await.tool_names(), ["close", "read"]);
    let read = bot.call_tool("read", json!({"id": "T-1"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    let refused = bot.call_tool("close", json!({"id": "SEC-1"})).await;
    assert_eq!(refused.content_text(), REFUSED);

    // The policy that names one key permits that key, and not another of its team.
    let mut digest = slice.with_key(&named_key, None);
    assert_eq!(digest.list_tools().await.tool_names(), ["read"]);
    let read = digest.call_tool("read", json!({"id": "T-1"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    let mut other = slice.with_key(&other_key, None);
    assert!(other.list_tools().await.tool_names().is_empty());
    let refused = other.call_tool("read", json!({"id": "T-1"})).await;
    assert_eq!(refused.content_text(), REFUSED);

    // A key beside a person's token: the key is the caller, and the token goes nowhere.
    let token = slice.token("dave", "ml-platform");
    let mut both = slice.with_key(&team_key, Some(&token));
    let read = both.call_tool("read", json!({"id": "T-2"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));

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
            by("key:support#ticket-bot", true),
            by("key:support#ticket-bot", false),
            by("key:reports#ticket-digest", true),
            by("key:reports#other", false),
            by("key:support#ticket-bot", true),
        ]
    );

    // Blocking one key stops that key, and blocking a team stops all of its keys.
    let calls = slice.tickets.tool_calls().len();
    let id = "key:support#ticket-bot";
    slice.set_blocked(Records::Users, id, true).await;
    let blocked = bot.call_tool("read", json!({"id": "T-1"})).await;
    assert_eq!(blocked.result()["isError"], true);
    assert_eq!(slice.tickets.tool_calls().len(), calls);
    digest
        .call_tool("read", json!({"id": "T-1"}))
        .await
        .tool_text();
    slice.set_blocked(Records::Users, id, false).await;
    bot.call_tool("read", json!({"id": "T-1"}))
        .await
        .tool_text();
    slice.set_blocked(Records::Teams, "reports", true).await;
    let blocked = digest.call_tool("read", json!({"id": "T-1"})).await;
    assert_eq!(blocked.result()["isError"], true);

    // A key that is not listed is refused, and a client without a credential still gets the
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
    // Tools reviewed on the route for keys are the same tools here, under longer names.
    assert_eq!(
        dave.list_tools().await.tool_names(),
        ["tickets_close", "tickets_read"]
    );
    slice.approve_all(&mut dave).await;
    assert_eq!(
        dave.list_tools().await.tool_names(),
        ["docs_search", "tickets_close", "tickets_read"]
    );
    assert_eq!(bot.list_tools().await.tool_names(), ["close", "read"]);
    let logs = slice.gateway.logs_now().await;
    assert!(
        [&team_key, &named_key, &other_key]
            .iter()
            .all(|key| !logs.contains(key.as_str())),
        "a key reached the gateway's log"
    );
}

/// A key works only when it is on in both places: as shipped, the gateway lists none, and a key
/// it does list is refused until the companion's setting turns keys on.
#[tokio::test(flavor = "multi_thread")]
async fn api_keys_are_off_until_both_places_turn_them_on() {
    let key = random_hex();
    let shipped = Slice::start_with(
        Transport::Stateless,
        Setup {
            sign_in: "mcp_api_keys = true",
            ..Setup::default()
        },
    );
    let listed = Slice::start_with(
        Transport::Stateless,
        Setup {
            gateway: vec![(
                NO_KEYS,
                keys(&[(&key, json!({"team": "support", "name": "ticket-bot"}))]),
            )],
            ..Setup::default()
        },
    );
    let (shipped, listed) = tokio::join!(shipped, listed);
    let answer = shipped
        .with_key(&key, None)
        .call_tool("tickets_read", json!({"id": "T-1"}))
        .await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    let answer = listed
        .with_key(&key, None)
        .call_tool("tickets_read", json!({"id": "T-1"}))
        .await;
    assert_eq!(answer.result()["isError"], true);
    let records = listed.audit().await;
    assert_eq!(records.len(), 1);
    assert!(!records[0].allowed);
    assert_eq!(
        records[0].reason,
        "API keys are not turned on for MCP (sign_in.mcp_api_keys)"
    );
    for slice in [&shipped, &listed] {
        assert!(slice.docs.requests().is_empty() && slice.tickets.requests().is_empty());
        // People sign in as before.
        let token = slice.token("dave", "support");
        let mut dave = McpClient::stateless(&slice.gateway, Some(&token));
        slice.approve_all(&mut dave).await;
        assert_eq!(
            dave.list_tools().await.tool_names(),
            ["docs_search", "tickets_close", "tickets_read"]
        );
    }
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
            let (status, _) = ask(method, path.clone()).await;
            if open.contains(&(method, path.clone())) {
                assert_ne!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
                assert_ne!(status, StatusCode::FORBIDDEN, "{method} {path}");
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
    let slice = Slice::start_with(
        Transport::Stateless,
        Setup {
            gateway: vec![(
                "      mode: strict\n      issuer:",
                "      mode: strict\n      clientId: registered-id\n      issuer:".to_owned(),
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
    let slice = Slice::start_with(
        Transport::Stateless,
        Setup {
            gateway: vec![(
                "      mode: strict\n      issuer: https://identity.example.test",
                format!(
                    "      mode: strict\n      provider: {{entra: {{}}}}\n      \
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

#[tokio::test(flavor = "multi_thread")]
async fn only_stateless_requests_reach_servers() {
    let slice = Slice::start(Transport::Stateless).await;
    let token = slice.token("dave", "support");
    let gateway = &slice.gateway;
    let metadata = gateway
        .client()
        .get(gateway.url(METADATA_PATH))
        .header("host", "elsewhere.example.test")
        .send()
        .await
        .expect("metadata");
    assert_eq!(metadata.status(), StatusCode::OK);
    let metadata: Value = metadata.json().await.expect("JSON metadata");
    assert_eq!(metadata["resource"], RESOURCE);
    assert_eq!(metadata["mcp_protocol_version"], STATELESS_VERSION);
    assert_eq!(
        metadata["authorization_servers"],
        json!([slice.issuer.issuer()])
    );
    // Without this list, the official client asks for every scope the provider advertises.
    assert_eq!(metadata["scopes_supported"], json!(["openid"]));
    let mut legacy = McpClient::new(gateway, Some(&token));
    let init = legacy.initialize().await;
    assert!(init.status.is_client_error());
    assert!(legacy.session.is_none());
    let old_version = gateway
        .client()
        .post(gateway.url(GATEWAY_MCP_PATH))
        .bearer_auth(&token)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", PROTOCOL_VERSION)
        .header("mcp-method", "tools/list")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}))
        .send()
        .await
        .expect("old protocol");
    assert_eq!(old_version.status(), StatusCode::FORBIDDEN);
    legacy.session = Some("old-session".into());
    assert!(legacy.list_tools().await.status.is_client_error());
    // The route must refuse DELETE before MCP can decode a session or contact a target.
    // An invalid session alone would produce a different response.
    assert_eq!(legacy.delete().await, StatusCode::FORBIDDEN);
    let stream = gateway
        .client()
        .get(gateway.url(GATEWAY_MCP_PATH))
        .bearer_auth(&token)
        .header("accept", "text/event-stream")
        .send()
        .await
        .expect("GET");
    assert!(stream.status().is_client_error());
    let mut client = McpClient::stateless(gateway, Some(&token));
    client.session = legacy.session;
    assert!(client.list_tools().await.status.is_client_error());
    client.session = None;
    let notification = client
        .post(&json!({"jsonrpc":"2.0", "method":"tools/list", "params":{}}))
        .await;
    assert!(notification.status.is_client_error());
    for (method, params) in [
        ("resources/subscribe", json!({"uri":"docs+file:///a"})),
        ("resources/unsubscribe", json!({"uri":"docs+file:///a"})),
        (
            "subscriptions/listen",
            json!({"notifications":{"toolsListChanged":true}}),
        ),
        (
            "completion/complete",
            json!({"ref":{"type":"ref/prompt","name":"docs_search"},"argument":{"name":"text","value":"a"}}),
        ),
    ] {
        let answer = client.request(method, params).await;
        assert!(answer.status.is_client_error(), "{method}");
    }
    // Both methods are supported. Only the mismatch should prevent dispatch.
    let mismatch = gateway.client().post(gateway.url(GATEWAY_MCP_PATH))
        .bearer_auth(&token)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", STATELESS_VERSION)
        .header("mcp-method", "tools/list")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{
            "_meta":{
                "io.modelcontextprotocol/protocolVersion":STATELESS_VERSION,
                "io.modelcontextprotocol/clientInfo":{"name":"behaviour-tests","version":"1.0.0"},
                "io.modelcontextprotocol/clientCapabilities":{}
            }
        }})).send().await.expect("POST");
    assert!(mismatch.status().is_client_error());
    assert!(slice.docs.requests().is_empty());
    assert!(slice.tickets.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn modern_requests_cannot_initialize_a_legacy_only_target() {
    let slice = Slice::start(Transport::Legacy).await;
    let token = slice.token("dave", "support");
    let mut client = McpClient::stateless(&slice.gateway, Some(&token));
    let discover = client.request("server/discover", json!({})).await;
    assert_eq!(discover.error()["code"], -32601);
    let list = client.list_tools().await;
    assert!(
        list.message
            .as_ref()
            .is_some_and(|m| m.get("error").is_some())
    );
    assert_eq!(slice.docs.requests_for("server/discover").len(), 1);
    assert_eq!(slice.docs.requests_for("tools/list").len(), 1);
    assert!(slice.docs.requests_for("initialize").is_empty());
    assert!(slice.tickets.requests_for("initialize").is_empty());
    assert!(
        slice
            .docs
            .requests()
            .iter()
            .all(|r| r.header(SESSION_HEADER).is_none())
    );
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
    assert_eq!(dave_first, 1);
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

    let before = dave.call_tool("docs_search", json!({"query":"x"})).await;
    assert_eq!(before.content_text(), REFUSED);
    assert!(dave.list_tools().await.tool_names().is_empty());
    let pending = dave.call_tool("docs_search", json!({"query":"x"})).await;
    assert_eq!(pending.content_text(), REFUSED);
    assert!(slice.docs.tool_calls().is_empty());
    let pool = &slice.database.pool;
    assert_eq!(slice.approve_new_definitions().await, 4);

    // Each caller sees only the tools a policy could permit: the docs server for everyone, the
    // tickets server for support, and never `delete`, which is forbidden to all. The close tool
    // is shown to support although some tickets may not be closed.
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

    // A refused call, a call to a hidden tool, and a call whose declared argument has the wrong
    // type all get the same answer, and none reaches the server.
    let before = slice.tickets.tool_calls().len();
    let refused = [
        dave.call_tool("tickets_close", json!({"id": "SEC-1"}))
            .await,
        dave.call_tool("tickets_delete", json!({"id": "T-1"})).await,
        dave.call_tool("tickets_close", json!({"id": 7})).await,
        alice.call_tool("tickets_read", json!({"id": "T-1"})).await,
    ];
    for answer in &refused {
        assert_eq!(answer.result()["isError"], true, "{answer:?}");
        assert_eq!(answer.content_text(), REFUSED);
        assert_eq!(answer.result(), refused[0].result());
    }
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
    assert_eq!(slice.docs.requests_for("tools/list").len(), 3);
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
            (Some("docs"), Some("search"), false),
            (Some("docs"), Some("search"), false),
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
    // The audit says which argument was wrong, and that others were not examined, without a value.
    let reasons: Vec<&str> = records
        .iter()
        .filter(|row| {
            row.action.as_deref() == Some("tools/call") && row.tool.as_deref() == Some("close")
        })
        .map(|row| row.reason.as_str())
        .collect();
    assert_eq!(
        reasons,
        [
            format!("allowed{UNEXAMINED}").as_str(),
            "the policy does not allow the call",
            "the policy does not allow the call: argument \"id\" must be a string",
        ]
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
    assert!(
        records
            .iter()
            .any(|row| row.action.as_deref() == Some("server/discover")
                && row.allowed
                && row.user.as_deref() == Some(&dave_user))
    );
    let mut listed: Vec<(&str, Option<&str>, bool)> = records
        .iter()
        .filter(|row| {
            row.point == "mcp_list"
                && row
                    .user
                    .as_deref()
                    .is_some_and(|user| user.ends_with("#alice"))
        })
        .map(|row| {
            (
                row.server.as_deref().unwrap_or(""),
                row.tool.as_deref(),
                row.allowed,
            )
        })
        .collect();
    // The gateway may merge the servers' lists in either order.
    listed.sort();
    assert_eq!(
        listed,
        [
            ("docs", Some("search"), true),
            ("tickets", Some("close"), false),
            ("tickets", Some("delete"), false),
            ("tickets", Some("read"), false),
        ]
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
    let mut definition = json!({
        "name":"search", "description":"Changed", "inputSchema":{"type":"object"}
    });
    slice.docs.set_tools(vec![definition.clone()]);
    let changed = dave.list_tools().await;
    assert_eq!(changed.tool_names(), ["tickets_close", "tickets_read"]);
    assert!(!changed.result().to_string().contains("Changed"));
    let count = slice.docs.tool_calls().len();
    let unapproved = dave.call_tool("docs_search", json!({"query":"x"})).await;
    assert_eq!(unapproved.content_text(), REFUSED);
    assert_eq!(slice.docs.tool_calls().len(), count);
    let pending = pending_tools(pool, i64::MAX, 10).await.unwrap();
    assert_eq!(pending.len(), 1);
    decide(pool, pending[0]["id"].as_i64().unwrap(), true).await;
    assert!(
        dave.list_tools()
            .await
            .result()
            .to_string()
            .contains("Changed")
    );
    definition["inputSchema"]["required"] = json!(["query"]);
    slice.docs.set_tools(vec![definition]);
    assert_eq!(
        dave.list_tools().await.tool_names(),
        ["tickets_close", "tickets_read"]
    );
    let pending = pending_tools(pool, i64::MAX, 10).await.unwrap();
    assert_eq!(pending.len(), 1);
    decide(pool, pending[0]["id"].as_i64().unwrap(), false).await;
    let rejected = dave.call_tool("docs_search", json!({"query":"x"})).await;
    assert_eq!(rejected.content_text(), REFUSED);
    assert_eq!(slice.docs.tool_calls().len(), count);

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
    if let Some(stop) = slice.stop_companion.take() {
        let _ = stop.send(());
    }
    if let Some(companion) = slice.companion.take() {
        let _ = companion.await;
    }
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
        &unapproved,
        &rejected,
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
        assert_eq!(
            answer.error(),
            &json!({"code": -32603, "message": "guardrail check failed"})
        );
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

/// A policy that permits a server is enough to use its tools. The example schema declares none of
/// the docs server's tools, and of the tickets server only one argument of `close`.
#[tokio::test(flavor = "multi_thread")]
async fn a_permit_for_a_server_is_enough_to_use_tools_nobody_declared() {
    let slice = Slice::start(Transport::Stateless).await;
    let support = slice.token("dave", "support");
    let platform = slice.token("alice", "ml-platform");
    let mut dave = McpClient::stateless(&slice.gateway, Some(&support));
    let mut alice = McpClient::stateless(&slice.gateway, Some(&platform));

    // The docs server is replaced by one that takes the arguments real servers do.
    let open_object = json!({"type": "object", "additionalProperties": true});
    slice.docs.set_tools(vec![
        json!({"name": "run_operation", "description": "Runs any operation", "inputSchema": {
            "type": "object",
            "properties": {"operation": {"type": "string"}, "arguments": open_object},
            "required": ["operation"],
        }}),
        json!({"name": "query", "description": "Queries", "inputSchema": open_object}),
    ]);
    dave.list_tools().await.result();
    slice.approve_new_definitions().await;

    // Whoever the policy permits the server to is shown its tools, and nobody else.
    assert_eq!(
        dave.list_tools().await.tool_names(),
        [
            "docs_query",
            "docs_run_operation",
            "tickets_close",
            "tickets_read"
        ]
    );
    assert_eq!(
        alice.list_tools().await.tool_names(),
        ["docs_query", "docs_run_operation"]
    );

    // Every call arrives as it was made.
    let calls = [
        (
            "run_operation",
            json!({"operation": "get_repository", "arguments": {"owner": "o", "repo": "r"}}),
        ),
        (
            "query",
            json!({"filter": {"any": [{"price": 12.75}, {"tags": ["a", null, 3, true]}]}}),
        ),
        ("query", json!({"cursor": null, "limit": 10, "weight": 0.1})),
        ("query", json!({"text": "x".repeat(700 * 1024)})),
        ("query", json!({})),
    ];
    for (tool, arguments) in &calls {
        let answer = alice
            .call_tool(&format!("docs_{tool}"), arguments.clone())
            .await;
        assert_eq!(answer.tool_text(), slice.docs.result_text(tool));
        let (reached, received) = slice.docs.tool_calls().pop().expect("a call");
        assert_eq!(reached, *tool);
        assert!(received == *arguments, "{tool} got other arguments");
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

    // A tool with one declared argument takes others too, and the rule on that one still holds.
    let nested = json!({"id": "T-1", "options": {"notify": [null, 1.5]}, "reason": null});
    let closed = dave.call_tool("tickets_close", nested).await;
    assert_eq!(closed.tool_text(), slice.tickets.result_text("close"));
    let before = (
        slice.docs.tool_calls().len(),
        slice.tickets.tool_calls().len(),
    );
    for answer in [
        dave.call_tool("tickets_close", json!({"id": "SEC-1", "options": {}}))
            .await,
        dave.call_tool("tickets_close", json!({"id": ["SEC-1"]}))
            .await,
        dave.call_tool("tickets_delete", json!({"id": "T-1"})).await,
        alice.call_tool("tickets_read", json!({"id": "T-1"})).await,
        alice.call_tool("tickets_close", json!({"id": "T-1"})).await,
    ] {
        assert_eq!(answer.content_text(), REFUSED);
    }
    assert_eq!(
        (
            slice.docs.tool_calls().len(),
            slice.tickets.tool_calls().len()
        ),
        before,
        "a refused call reached a server"
    );

    let records = slice.audit().await;
    let docs_calls: Vec<&str> = records
        .iter()
        .filter(|row| {
            row.action.as_deref() == Some("tools/call") && row.server.as_deref() == Some("docs")
        })
        .map(|row| row.reason.as_str())
        .collect();
    let unexamined = format!("allowed{UNEXAMINED}");
    assert_eq!(
        docs_calls,
        [
            &unexamined,
            &unexamined,
            &unexamined,
            &unexamined,
            "allowed",
            "allowed",
            "allowed"
        ]
    );
    let client = slice.database.pool.get().await.expect("connection");
    let named: i64 = client
        .query_one(
            "SELECT count(*) FROM audit_log
             WHERE row_to_json(audit_log)::text ~ 'get_repository|owner|weight|xxxx|notify'",
            &[],
        )
        .await
        .expect("search")
        .get(0);
    assert_eq!(named, 0, "an undeclared argument reached the audit log");
}

/// Approves or rejects tool review `id` as the admin ada, as the admin API does.
async fn decide(pool: &deadpool_postgres::Pool, id: i64, approve: bool) {
    let mut client = pool.get().await.expect("connection");
    let transaction = client.transaction().await.expect("transaction");
    decide_tool(
        &transaction,
        &Actor::person("https://issuer#ada"),
        id,
        approve,
    )
    .await
    .expect("decided");
    transaction.commit().await.expect("committed");
}
