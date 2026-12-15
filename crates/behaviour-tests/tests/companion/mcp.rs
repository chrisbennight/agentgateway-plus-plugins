//! The companion service as agentgateway's MCP hook, end to end: the pinned agentgateway image
//! serving two fake MCP servers behind one endpoint with MCP sign-in, the companion service
//! answering the `mcpGuardrails` processor, and the Cedar policy service loaded with the example
//! policies (`examples/cedar`), whose `docs` and `tickets` servers these fakes stand in for.

use std::time::Duration;

use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::{Gateway, LISTENER_PORT, http_client};
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, DEFAULT_AUDIENCE, TOKEN_PATH, TokenIssuer};
use behaviour_tests::mcp_server::McpServer;
use behaviour_tests::wait::poll_until;
use companion::config::{CedarSettings, Policy};
use companion::mcp::{CLAIMS_ENTRY, REFUSED, TOKEN_TYPE_ENTRY};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::first_slice::PolicyService;
use crate::mcp_client::{McpClient, mcp_route, mcp_sign_in};
use crate::support::{Database, config};

/// The token type header, read from the raw token, as a deployment's processor sends it.
const TOKEN_TYPE_EXPRESSION: &str =
    r#"unvalidatedJwtPayload("x." + jwt.rawToken.unredacted().split(".")[0] + ".x").typ"#;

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

/// 32 random bytes as hexadecimal: a session key or a stored key for a throwaway gateway.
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
    async fn start() -> Self {
        let database = Database::empty().await;
        let policy = PolicyService::start().await;
        let mut settings = config(&database.url);
        settings.policy = Policy::Cedar(CedarSettings {
            url: format!("http://{}", policy.address),
            timeout_ms: 150,
        });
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

        let issuer = TokenIssuer::start().await.expect("issuer");
        let docs = McpServer::start("docs", &["search"]).await.expect("docs");
        let tickets = McpServer::start("tickets", &["read", "close", "delete"])
            .await
            .expect("tickets");
        let policies = json!({
            "mcpAuthentication": mcp_sign_in(&issuer, DEFAULT_AUDIENCE, json!({})),
            "mcpGuardrails": {"processors": [{
                "kind": "remote",
                "host": address_from_gateway(started.checks.port()),
                // Every request is checked, and the tool list again when it comes back.
                // agentgateway checks three kinds of request only after the server answers.
                "methods": {
                    "*": "request",
                    "tools/list": "full",
                    "resources/subscribe": "response",
                    "resources/unsubscribe": "response",
                    "completion/complete": "response",
                },
                "metadata": {
                    CLAIMS_ENTRY: "jwt",
                    TOKEN_TYPE_ENTRY: TOKEN_TYPE_EXPRESSION,
                },
                "policies": {"http": {"requestTimeout": "300ms"}},
            }]},
        });
        // A session key, as a deployment must set: without one agentgateway accepts session ids
        // the client made up. A fresh random key for this throwaway gateway.
        let key = random_hex();
        // Each server gets a credential of its own: docs trusts the same identity provider and
        // gets a token exchanged for its audience; tickets gets a stored key, read from a file
        // as a deployment mounts it from its secret store (a fresh random one here).
        let mut route = mcp_route(&[&docs, &tickets], Value::Null, policies);
        route["backends"][0]["mcp"]["targets"][0]["policies"] = json!({"backendAuth": {
            "oauthTokenExchange": {
                "host": issuer.address_from_gateway(),
                "path": TOKEN_PATH,
                "subjectToken": {"source": {"expression": "jwt.rawToken.unredacted()"}},
                "audiences": [DOCS_AUDIENCE],
            },
        }});
        route["backends"][0]["mcp"]["targets"][1]["policies"] = json!({"backendAuth": {
            "key": {"file": format!("/etc/agentgateway/{TICKETS_KEY_FILE}")},
        }});
        let tickets_key = random_hex();
        let gateway = Gateway::start_with_files(
            json!({
                "config": {"session": {"key": key}},
                "gateways": {"default": {"port": LISTENER_PORT}},
                "routes": [route],
            }),
            &[(TICKETS_KEY_FILE, tickets_key.as_bytes())],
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
            tickets_key,
            gateway,
        }
    }

    /// An access token for the MCP endpoint, for a member of `team`.
    fn token(&self, subject: &str, team: &str) -> String {
        let mut claims = self.issuer.standard_claims(subject);
        claims["team"] = json!(team);
        self.issuer
            .mint(Some(ACCESS_TOKEN_TYPE), &claims)
            .expect("token")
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

/// Cedar decides every tool call and filters every tool list through the hook; a hidden tool and
/// a refused one get the same answer; a session serves only the caller who began it; every
/// decision is in the audit log, without the arguments; and when the hook cannot be reached,
/// calls are refused.
#[tokio::test(flavor = "multi_thread")]
async fn cedar_decides_every_mcp_tool_call_through_the_companion() {
    let mut slice = Slice::start().await;
    let support = slice.token("dave", "support");
    let platform = slice.token("alice", "ml-platform");
    let mut dave = McpClient::connect(&slice.gateway, Some(&support)).await;
    let mut alice = McpClient::connect(&slice.gateway, Some(&platform)).await;

    // Each caller sees only the tools a policy could permit: the docs server for everyone, the
    // tickets server for support, and never the undeclared `delete`. The close tool is shown to
    // support although some tickets may not be closed.
    let dave_list = dave.list_tools().await;
    assert_eq!(
        dave_list.tool_names(),
        ["docs_search", "tickets_close", "tickets_read"]
    );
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

    // Alice presenting dave's session is refused, and nothing reaches a server.
    let mut hijack = McpClient::new(&slice.gateway, Some(&platform));
    hijack.session.clone_from(&dave.session);
    let hijacked_answer = hijack.call_tool("docs_search", json!({"query": "x"})).await;
    assert_eq!(hijacked_answer.content_text(), REFUSED);
    let hijacked_list = hijack.list_tools().await;
    assert!(hijacked_list.message.is_some(), "{hijacked_list:?}");
    assert!(
        hijacked_list
            .message
            .as_ref()
            .unwrap()
            .get("error")
            .is_some(),
        "{hijacked_list:?}"
    );
    assert_eq!(slice.docs.tool_calls().len(), 1);
    // Dave's own session still works.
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
    // Every docs request, not only the calls, carries its own caller's token: within each of
    // docs' sessions, which agentgateway keeps for one client session, all tokens are exchanged
    // from one caller's token.
    let (alice_tokens, dave_tokens) = (issued_for(&platform), issued_for(&support));
    let mut sessions: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for request in slice.docs.requests() {
        if let Some(session) = request.header("mcp-session-id") {
            sessions.entry(session.to_owned()).or_default().push(
                request
                    .header("authorization")
                    .unwrap_or_default()
                    .to_owned(),
            );
        }
    }
    assert!(!sessions.is_empty(), "docs saw no session");
    // Requests before a session exists (dave connected first, then alice) carry dave's tokens,
    // then alice's, never the other way round.
    let unsessioned: Vec<String> = slice
        .docs
        .requests()
        .iter()
        .filter(|request| request.header("mcp-session-id").is_none())
        .map(|request| {
            request
                .header("authorization")
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    let switch = unsessioned
        .iter()
        .position(|token| alice_tokens.contains(token))
        .expect("alice's connection reached docs");
    assert!(
        switch > 0
            && unsessioned[..switch]
                .iter()
                .all(|token| dave_tokens.contains(token))
            && unsessioned[switch..]
                .iter()
                .all(|token| alice_tokens.contains(token)),
        "a docs request before its session carried another caller's token"
    );
    for tokens in sessions.values() {
        assert!(
            tokens.iter().all(|token| alice_tokens.contains(token))
                || tokens.iter().all(|token| dave_tokens.contains(token)),
            "a docs session carried another caller's token"
        );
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
            (Some("tickets"), Some("read"), false),
            (Some("tickets"), Some("read"), false),
            // The hijacked session's call, refused, still names what it asked for.
            (Some("docs"), Some("search"), false),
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
    let hijacked: Vec<&AuditRow> = records
        .iter()
        .filter(|row| row.reason == "the session belongs to another caller")
        .collect();
    assert_eq!(hijacked.len(), 2, "{records:?}");
    assert!(hijacked.iter().all(|row| {
        row.user
            .as_deref()
            .is_some_and(|user| user.ends_with("#alice"))
    }));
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
            .filter(|row| {
                row.action.as_deref() == Some("tools/call")
                    && row.reason != "the session belongs to another caller"
            })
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
        "the gateway's log of the tool calls was not read: {logs}"
    );
    assert!(
        !logs.contains(SECRET_ARGUMENT),
        "an argument reached the gateway's log"
    );
    assert!(
        !logs.contains(&slice.tickets_key),
        "the stored key reached the gateway's log"
    );
    // Nor did any answer the callers received carry it.
    // A fresh connection's answer to initialize too.
    let mut fresh = McpClient::new(&slice.gateway, Some(&support));
    let initialized = fresh.initialize().await;
    assert_eq!(
        initialized.status,
        reqwest::StatusCode::OK,
        "{}",
        initialized.body
    );
    initialized.result();
    for answer in [
        &initialized,
        &dave_list,
        &alice_list,
        &read,
        &close,
        &search,
        &hijacked_answer,
        &hijacked_list,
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
    let answer = dave.call_tool("docs_search", json!({"query": "x"})).await;
    assert!(
        !answer.body.contains(&slice.tickets_key)
            && !format!("{:?}", answer.headers).contains(&slice.tickets_key),
        "a refusal carried the stored key"
    );
    assert_eq!(
        answer.error(),
        &json!({"code": -32603, "message": "guardrail check failed"})
    );
    let answer = dave.list_tools().await;
    assert_eq!(
        answer.error(),
        &json!({"code": -32603, "message": "guardrail check failed"})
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
