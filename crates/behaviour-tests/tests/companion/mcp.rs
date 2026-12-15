//! The companion service as agentgateway's MCP hook, end to end: the pinned agentgateway image
//! serving two fake MCP servers behind one endpoint with MCP sign-in, the companion service
//! answering the `mcpGuardrails` processor, and the Cedar policy service loaded with the example
//! policies (`examples/cedar`), whose `docs` and `tickets` servers these fakes stand in for.

use std::time::Duration;

use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::{Gateway, LISTENER_PORT, http_client};
use behaviour_tests::issuer::{ACCESS_TOKEN_TYPE, DEFAULT_AUDIENCE, TokenIssuer};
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
    gateway: Gateway,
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
        let mut key = [0_u8; 32];
        getrandom::fill(&mut key).expect("random key");
        let key: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        let gateway = Gateway::start(json!({
            "config": {"session": {"key": key}},
            "gateways": {"default": {"port": LISTENER_PORT}},
            "routes": [mcp_route(&[&docs, &tickets], Value::Null, policies)],
        }))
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
    assert_eq!(
        dave.list_tools().await.tool_names(),
        ["docs_search", "tickets_close", "tickets_read"]
    );
    assert_eq!(alice.list_tools().await.tool_names(), ["docs_search"]);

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
    let answer = hijack.call_tool("docs_search", json!({"query": "x"})).await;
    assert_eq!(answer.content_text(), REFUSED);
    let listed = hijack.list_tools().await;
    assert!(listed.message.is_some(), "{listed:?}");
    assert!(
        listed.message.as_ref().unwrap().get("error").is_some(),
        "{listed:?}"
    );
    assert_eq!(slice.docs.tool_calls().len(), 1);
    // Dave's own session still works.
    assert_eq!(
        dave.call_tool("docs_search", json!({"query": "x"}))
            .await
            .tool_text(),
        slice.docs.result_text("search")
    );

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
    let logs = slice.gateway.logs_now().await;
    assert!(
        logs.contains("tools/call"),
        "the gateway's log of the tool calls was not read: {logs}"
    );
    assert!(
        !logs.contains(SECRET_ARGUMENT),
        "an argument reached the gateway's log"
    );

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
