//! The companion service as agentgateway's MCP hook, end to end: the pinned agentgateway image
//! serving two fake MCP servers behind one endpoint with MCP sign-in, the companion service
//! answering the `mcpGuardrails` processor, and the Cedar policy service loaded with the example
//! policies (`examples/cedar`), whose `docs` and `tickets` servers these fakes stand in for.

mod failures;
mod generations;
mod official_libraries;
mod tls;

use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, TokenIssuer};
use behaviour_tests::mcp_server::{McpServer, SESSION_HEADER, STATELESS_VERSION, Transport};
use behaviour_tests::recording::RecordedRequest;
use companion::admin::store::{Actor, decide_tool, pending_tools};
use companion::mcp::REFUSED;
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::mcp_client::McpClient;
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
    policy: PolicyService,
    /// Where the companion service serves its metrics.
    companion_http: std::net::SocketAddr,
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
    async fn start(transport: Transport) -> Self {
        Self::start_with(transport, transport, str::to_owned).await
    }

    /// The checked example with `edit` applied to its text once the test's addresses are in it.
    async fn start_with(
        docs_transport: Transport,
        tickets_transport: Transport,
        edit: impl FnOnce(&str) -> String,
    ) -> Self {
        let database = Database::empty().await;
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
        let tickets =
            McpServer::with_transport("tickets", &["read", "close", "delete"], tickets_transport)
                .await
                .expect("tickets");
        let tls = tls::Listener::start(tickets.port()).await;
        let check = address_from_gateway(started.checks.port());
        let jwks = json!({"keys": [issuer.current_public_key()]}).to_string();
        // Only the local issuer uses cleartext. The external target keeps HTTPS.
        let config = include_str!("../../../../examples/agentgateway/mcp.yaml")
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
        let config = edit(&config);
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

    /// Approves every tool waiting for review.
    async fn approve_all(&self) {
        let pool = &self.database.pool;
        for item in pending_tools(pool, i64::MAX, 100).await.expect("pending") {
            decide(pool, item["id"].as_i64().expect("review id"), true).await;
        }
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
    let slice = Slice::start(Transport::Dual).await;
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

    // An older client is refused too. agentgateway greets the server before it asks about the
    // call, but the server never sees the call. The tool is approved and Dave may use it, so only
    // the audience can refuse the call.
    let support = slice.token("dave", "support");
    let mut permitted = McpClient::new(&slice.gateway, Some(&support));
    permitted.list_tools().await;
    slice.approve_all().await;
    let arguments = json!({"query": "x"});
    let allowed = permitted.call_tool("docs_search", arguments.clone()).await;
    assert_eq!(allowed.tool_text(), slice.docs.result_text("search"));
    let reached = |server: &McpServer| {
        (
            server.tool_calls().len(),
            server.requests_for("tools/list").len(),
        )
    };
    let before = [reached(&slice.docs), reached(&slice.tickets)];
    let mut claims = slice.issuer.standard_claims("dave");
    claims["aud"] = json!([RESOURCE, MODEL_RESOURCE]);
    let token = slice
        .issuer
        .mint(Some(ACCESS_TOKEN_TYPE), &claims)
        .expect("token");
    let mut older = McpClient::new(&slice.gateway, Some(&token));
    assert_eq!(older.initialize().await.error()["code"], -32001);
    assert_eq!(older.list_tools().await.error()["code"], -32001);
    let call = older.call_tool("docs_search", arguments).await;
    assert_eq!(call.result()["isError"], true);
    assert_ne!(call.content_text(), allowed.content_text());
    let records = slice.audit().await;
    let last = records.last().expect("a record of the call");
    assert_eq!(last.action.as_deref(), Some("tools/call"));
    assert_eq!(
        last.reason,
        "the token audience is not valid for the MCP gateway"
    );
    assert_eq!([reached(&slice.docs), reached(&slice.tickets)], before);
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
    let reviews = pending_tools(pool, i64::MAX, 10).await.expect("pending");
    assert_eq!(reviews.len(), 4);
    for item in reviews {
        decide(pool, item["id"].as_i64().unwrap(), true).await;
    }

    // Each caller sees only the tools a policy could permit: the docs server for everyone, the
    // tickets server for support, and never the undeclared `delete`. The close tool is shown to
    // support although some tickets may not be closed.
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

    // A refused call, a call to a hidden tool, and a call with arguments the schema does not
    // allow all get the same answer, and none reaches the server.
    let before = slice.tickets.tool_calls().len();
    let refused = [
        dave.call_tool("tickets_close", json!({"id": "SEC-1"}))
            .await,
        dave.call_tool("tickets_delete", json!({"id": "T-1"})).await,
        dave.call_tool("tickets_read", json!({"id": 7})).await,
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
            (Some("tickets"), Some("read"), false),
            (Some("tickets"), Some("read"), false),
            (Some("docs"), Some("search"), true),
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
