//! The companion service as agentgateway's MCP hook, end to end: the pinned agentgateway image
//! serving two fake MCP servers behind one endpoint with MCP sign-in, the companion service
//! answering the `mcpGuardrails` processor, and the Cedar policy service loaded with the example
//! policies (`examples/cedar`), whose `docs` and `tickets` servers these fakes stand in for.

mod tls;

use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, TokenIssuer};
use behaviour_tests::mcp_server::{McpServer, SESSION_HEADER, STATELESS_VERSION, Transport};
use companion::admin::store::{Actor, decide_tool, pending_tools};
use companion::mcp::{REFUSED, UNEXAMINED};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::mcp_client::{GATEWAY_MCP_PATH, METADATA_PATH, McpClient, PROTOCOL_VERSION};
use crate::policy::PolicyService;
use crate::support::{Database, config_with_policy, wait_until_ready};

const RESOURCE: &str = "https://mcp.example.test/mcp";
const METADATA_URL: &str = "https://mcp.example.test/.well-known/oauth-protected-resource/mcp";
const MODEL_RESOURCE: &str = "https://models.example.test";
const ADMIN_RESOURCE: &str = "https://admin.example.test";

/// An argument value that must never reach a log or the audit log.
const SECRET_ARGUMENT: &str = "argument-that-must-not-be-logged";

const MIB: usize = 1024 * 1024;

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
        let config = include_str!("../../../../examples/agentgateway/mcp.yaml");
        Self::start_with(docs_transport, config).await
    }

    /// Starts everything with `gateway_config`, a version of the example MCP configuration.
    async fn start_with(docs_transport: Transport, gateway_config: &str) -> Self {
        let database = Database::empty().await;
        let policy = PolicyService::start().await;
        let issuer = TokenIssuer::start().await.expect("issuer");
        let sign_in = format!(
            r#"
            [policy]
            kind = "cedar"
            url = "http://{}"
            timeout_ms = 250
            [sign_in]
            model_resource = "{MODEL_RESOURCE}"
            mcp_resource = "{RESOURCE}"
            [[sign_in.issuers]]
            issuer = "{}"
            [admin]
            resource = "{ADMIN_RESOURCE}"
            listen = "127.0.0.1:0"
            [[admin.issuers]]
            issuer = "{}"
            jwks_url = "http://127.0.0.1:{}/.well-known/jwks.json"
            allow_insecure_http_for_demo = true
            "#,
            policy.address,
            issuer.issuer(),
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
        let config = gateway_config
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
async fn mcp_sign_in_refuses_other_api_audiences_before_dispatch() {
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
        let answer = client.list_tools().await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        assert!(
            answer.header("www-authenticate").is_some_and(
                |value| value.contains(&format!("resource_metadata=\"{METADATA_URL}\""))
            )
        );

        // A gateway audience match alone is insufficient if the token also names another API.
        claims["aud"] = json!([RESOURCE, api]);
        let token = slice
            .issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token");
        let mut client = McpClient::stateless(&slice.gateway, Some(&token));
        let answer = client.request("server/discover", json!({})).await;
        assert_eq!(answer.error()["code"], -32001);
    }
    let records = slice.audit().await;
    assert_eq!(records.len(), 2);
    assert!(
        records.iter().all(|row| !row.allowed
            && row.reason == "the token audience is not valid for the MCP gateway")
    );
    assert!(slice.docs.requests().is_empty());
    assert!(slice.tickets.requests().is_empty());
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

/// A gateway may accept bodies of up to 16 MiB, as the model example does. gRPC services refuse
/// messages over 4 MiB unless told otherwise, so this call is larger than that. It is not the
/// full 16 MiB, and the gateway waits longer than usual, because unoptimized test builds are slow
/// to read such a body.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_too_large_for_the_default_grpc_limit_reaches_the_server() {
    let config = include_str!("../../../../examples/agentgateway/mcp.yaml")
        .replace("maxBufferSize: 1048576", "maxBufferSize: 16777216")
        .replace("requestTimeout: 300ms", "requestTimeout: 5s");
    assert!(config.contains("16777216") && config.contains("5s"));
    let slice = Slice::start_with(Transport::Stateless, &config).await;
    let token = slice.token("alice", "ml-platform");
    let mut alice = McpClient::stateless(&slice.gateway, Some(&token));
    alice.list_tools().await.result();
    slice.approve_new_definitions().await;

    let arguments = json!({"query": "q", "attachment": "x".repeat(4 * MIB + 1024)});
    let answer = alice.call_tool("docs_search", arguments.clone()).await;
    assert_eq!(answer.tool_text(), slice.docs.result_text("search"));
    let (_, received) = slice.docs.tool_calls().pop().expect("a call");
    assert!(received == arguments, "the call arrived changed");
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
