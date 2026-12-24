//! Tool lists as servers give them, with odd, broken and very large definitions, and what an
//! administrator can find out about a list afterwards.

use std::sync::Arc;
use std::time::{Duration, Instant};

use behaviour_tests::mcp_server::Transport;
use companion::admin::store::{Caller, StoreError, decisions_of_caller, search_decisions};
use companion::admin::tool_access::explain;
use companion::check::policy::ConfiguredPolicy;
use companion::config::ReviewMode;

use super::generations::{OLDER_VERSIONS, client};
use super::*;

fn tool(name: &str) -> Value {
    json!({"name": name, "description": "A tool", "inputSchema": {"type": "object"}})
}

/// A definition that is odd or very large costs nobody the other tools.
#[tokio::test(flavor = "multi_thread")]
async fn an_unusual_definition_costs_no_other_tool() {
    let slice = Slice::start(Transport::Stateless).await;
    let token = slice.token("dave", "support");
    let mut client = McpClient::stateless(&slice.gateway, Some(&token));
    let object = json!({"type": "object"});
    let long = "n".repeat(5000);
    for (label, odd, usable) in [
        (
            "a schema without a type",
            json!({"name": "odd", "inputSchema": {}}),
            true,
        ),
        (
            "a null description",
            json!({"name": "odd", "description": null, "inputSchema": object}),
            true,
        ),
        (
            "a zero character in the text",
            json!({"name": "odd", "description": "a\u{0}b", "inputSchema": object}),
            true,
        ),
        (
            "three megabytes",
            json!({"name": "odd", "description": "d".repeat(3_000_000), "inputSchema": object}),
            true,
        ),
        (
            "an unknown field",
            json!({"name": "odd", "price": {"a": [1]}, "inputSchema": object}),
            true,
        ),
        (
            "an empty name",
            json!({"name": "", "inputSchema": object}),
            false,
        ),
        (
            "a name nobody can store",
            json!({"name": long, "inputSchema": object}),
            false,
        ),
        (
            "a zero character in the name",
            json!({"name": "a\u{0}b", "inputSchema": object}),
            false,
        ),
    ] {
        slice
            .docs
            .set_tools(vec![tool("before"), odd, tool("after")]);
        let mut expected = vec!["docs_after", "docs_before", "tickets_close", "tickets_read"];
        if usable {
            expected.insert(2, "docs_odd");
        }
        assert_eq!(client.list_tools().await.tool_names(), expected, "{label}");
    }
}

/// agentgateway 1.8.1 cannot read a list in which one definition breaks the protocol, and then
/// answers with an error for all servers together, before the companion service sees the list. The
/// README says how to find that server. When an upgrade of agentgateway changes this, change the
/// README too.
#[tokio::test(flavor = "multi_thread")]
async fn a_definition_the_gateway_cannot_read_fails_the_whole_list() {
    let slice = Slice::start(Transport::Dual).await;
    let token = slice.token("dave", "support");
    let mut newest = client(&slice, Some(&token), STATELESS_VERSION);
    let mut older = client(&slice, Some(&token), OLDER_VERSIONS[0]);
    let object = json!({"type": "object"});
    for (label, broken) in [
        ("no input schema", json!({"name": "broken"})),
        (
            "an input schema that is no object",
            json!({"name": "broken", "inputSchema": "x"}),
        ),
        ("no name", json!({"inputSchema": object})),
        (
            "a description that is a number",
            json!({"name": "broken", "description": 5, "inputSchema": object}),
        ),
        ("no object at all", json!("broken")),
    ] {
        slice.docs.set_tools(vec![tool("search"), broken]);
        for client in [&mut newest, &mut older] {
            let answer = client.list_tools().await;
            let message = answer.error()["message"].as_str().unwrap_or_default();
            assert!(
                message.contains("upstream stream failed"),
                "{label}: {message}"
            );
        }
        // Calls do not depend on the list.
        let answer = newest.call_tool("tickets_read", json!({"id": "T-1"})).await;
        assert_eq!(answer.tool_text(), slice.tickets.result_text("read"));
    }
    let logs = slice.gateway.logs_now().await;
    assert!(
        logs.contains("upstream returned a result incompatible with `tools/list`"),
        "{logs}"
    );
    // The alert for this counts these outcomes of each route, by these names.
    let counted = |metrics: &str, outcome: &str| {
        metrics.lines().any(|line| {
            line.starts_with("agentgateway_mcp_requests_total{")
                && line.contains("method=\"tools/list\"")
                && line.contains("route=\"default/tools\"")
                && line.contains(&format!("outcome=\"{outcome}\""))
        })
    };
    let metrics = super::failures::gateway_metrics(&slice).await;
    assert!(counted(&metrics, "protocol_error"), "{metrics}");
    assert!(!counted(&metrics, "success"), "{metrics}");
    slice.docs.set_tools(vec![tool("search")]);
    assert_eq!(
        newest.list_tools().await.tool_names(),
        ["docs_search", "tickets_close", "tickets_read"]
    );
    let metrics = super::failures::gateway_metrics(&slice).await;
    assert!(counted(&metrics, "success"), "{metrics}");
}

/// A server whose own list is over the gateway's `maxBufferSize` is left out like one that is down,
/// the others stay, and the gateway's log names the server and the reason.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_whose_list_is_too_large_is_left_out() {
    let slice = Slice::start(Transport::Dual).await;
    let token = slice.token("dave", "support");
    let mut large = tool("search");
    large["description"] = json!("d".repeat(17 << 20));
    slice.docs.set_tools(vec![large]);
    for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
        assert_eq!(
            client(&slice, Some(&token), version)
                .list_tools()
                .await
                .tool_names(),
            ["tickets_close", "tickets_read"]
        );
    }
    let logs = slice.gateway.logs_now().await;
    assert!(
        logs.lines().any(|line| {
            line.contains("upstream 'docs' failed during fanout, skipping")
                && line.contains("body exceeded buffer limit")
        }),
        "{logs}"
    );
}

/// An admin can ask why one caller does not see one tool, and finds the lists that hold a server's
/// tools in the audit log.
#[tokio::test(flavor = "multi_thread")]
async fn an_admin_finds_out_why_a_caller_does_not_see_a_tool() {
    let named = new_key();
    let setup = Setup {
        keys: vec![(named.clone(), "ticket-digest", "reports")],
        ..Setup::default()
    };
    let slice = Slice::configured(Transport::Stateless, setup).await;
    let pool = &slice.database.pool;
    let settings = config_with_policy(
        &slice.database.url,
        &format!(
            "[policy]\nkind = \"cedar\"\nurl = \"http://{}\"\n",
            slice.policy.address
        ),
    );
    let policy = ConfiguredPolicy::new(&settings.policy).expect("policy");
    let mut users = Vec::new();
    for (subject, team) in [("dave", "support"), ("alice", "ml-platform")] {
        let token = slice.token(subject, team);
        let mut client = McpClient::stateless(&slice.gateway, Some(&token));
        client.list_tools().await.result();
        let user = slice.audit().await.pop().and_then(|row| row.user);
        users.push(user.expect("a user"));
    }
    let [dave, alice] = [&users[0], &users[1]];
    let digest = "key:ticket-digest";
    let ask = async |caller: &str, server: &str, tool: &str, mode: ReviewMode| {
        let settings = ToolReviewSettings {
            mode: Some(mode),
            ..Default::default()
        };
        explain(pool, &policy, &settings, caller, server, tool)
            .await
            .expect("an answer")
    };
    let record = ReviewMode::Record;
    let tool_reviews = ToolReviewSettings::default();

    let seen = ask(dave, "tickets", "read", record).await;
    assert_eq!(seen["visible"], true, "{seen}");
    assert_eq!(seen["caller"]["team"], "support");
    assert_eq!(seen["policy"]["allowed"], true);
    assert!(seen["policy"]["version"].is_string());
    assert_eq!(
        (&seen["review"], &seen["recorded"]),
        (&Value::Null, &json!(true))
    );

    let explained = async |caller, server, tool, mode, expected: &str| {
        let answer = ask(caller, server, tool, mode).await;
        assert_eq!(answer["visible"], false, "{answer}");
        let explanation = answer["explanation"].as_str().expect("a text");
        assert!(explanation.contains(expected), "{explanation}");
    };
    let policy_says = "The policy does not allow";
    explained(alice, "tickets", "read", record, policy_says).await;
    explained(dave, "tickets", "delete", record, policy_says).await;
    explained(dave, "nowhere", "read", record, policy_says).await;
    // A key is a caller of its own. What its record says counts, before it is ever used and after
    // it moves.
    let seen = ask(digest, "tickets", "read", record).await;
    assert_eq!(seen["visible"], true, "{seen}");
    assert_eq!(seen["caller"]["seen_at"], Value::Null);
    explained(digest, "tickets", "close", record, policy_says).await;
    let mut client = slice.with_key(&named, None);
    client.list_tools().await.result();
    slice
        .database
        .execute("INSERT INTO teams (id) VALUES ('moved')")
        .await;
    slice
        .database
        .execute("UPDATE users SET team_id = 'moved' WHERE id = 'key:ticket-digest'")
        .await;
    let seen = ask(digest, "tickets", "read", record).await;
    assert_eq!(seen["caller"]["team"], "moved", "{seen}");
    for (change, why) in [
        ("tool_access = false", "the API key may not use tools"),
        ("blocked = true", "the API key is blocked"),
        ("expires_at = now()", "the API key has expired"),
        ("revoked_at = now()", "the API key is revoked"),
    ] {
        let change = format!("UPDATE users SET {change} WHERE id = 'key:ticket-digest'");
        slice.database.execute(&change).await;
        explained(digest, "tickets", "read", record, why).await;
    }
    // Unblocking the team would not help a revoked key, so the key's own refusal is named.
    slice
        .database
        .execute("UPDATE teams SET blocked = true WHERE id = 'moved'")
        .await;
    explained(digest, "tickets", "read", record, "the API key is revoked").await;
    let waits = "waits for approval";
    explained(dave, "tickets", "read", ReviewMode::Require, waits).await;
    slice
        .database
        .execute("UPDATE mcp_tool_reviews SET state = 'rejected' WHERE tool = 'read'")
        .await;
    explained(
        dave,
        "tickets",
        "read",
        record,
        "rejected the tool in review",
    )
    .await;
    let misspelt = ask(dave, "tickets", "raed", record).await;
    assert!(
        misspelt["explanation"]
            .as_str()
            .is_some_and(|text| text.contains("No definition of this tool is recorded")),
        "{misspelt}"
    );
    slice
        .database
        .execute("UPDATE users SET blocked = true")
        .await;
    explained(dave, "docs", "search", record, "the user is blocked").await;
    // Lists leave out a tool with such a name whatever the policy says.
    for unusable in [String::new(), "n".repeat(5000), "a\u{0}b".to_owned()] {
        let answer = explain(pool, &policy, &tool_reviews, dave, "docs", &unusable).await;
        assert!(matches!(answer, Err(StoreError::Invalid(_))));
    }
    let nobody = "https://issuer.example#nobody";
    let unknown = explain(pool, &policy, &tool_reviews, nobody, "docs", "search").await;
    assert!(matches!(unknown, Err(StoreError::NotFound(_))));
    // A key of an earlier release, which is known only from old records, no longer works.
    slice
        .database
        .execute(
            "INSERT INTO audit_log (recorded_at, point, caller_kind, user_id, team_id, allowed, status, reason)
             VALUES (now(), 'mcp', 'api_key', 'key:support#old', 'support', true, 200, 'allowed')",
        )
        .await;
    let old = explain(
        pool,
        &policy,
        &tool_reviews,
        "key:support#old",
        "tickets",
        "read",
    )
    .await;
    assert!(matches!(old, Err(StoreError::NotFound(_))));
    // Asking records nothing.
    assert_eq!(slice.audit().await.len(), 7);

    let history = decisions_of_caller(pool, &Caller::User(dave.clone()), None, i64::MAX, 10)
        .await
        .expect("history");
    assert_eq!(history[0]["point"], "mcp_list");
    assert_eq!(history[0]["tool_counts"][1]["server"], "tickets");
    let search = async |filters: &[(&str, &str)]| {
        let filters = filters
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        search_decisions(pool, &filters, None, None, None, i64::MAX, 10)
            .await
            .expect("decisions")
    };
    let lists = search(&[("server", "tickets")]).await;
    let lists = lists["items"].as_array().expect("decisions").iter();
    assert_eq!(lists.filter(|row| row["point"] == "mcp_list").count(), 3);
    let none = search(&[("server", "ticket")]).await;
    assert_eq!(none["items"], json!([]));
    // A hidden tool is no refusal.
    assert_eq!(search(&[("view", "refusals")]).await["refusals"], json!([]));
}

/// While every connection of the audit log is busy for longer than its writers wait for one, a
/// tool list is refused. That happens well within the time the example gateway allows a list, so
/// the companion's log and metrics show it.
#[tokio::test(flavor = "current_thread")]
async fn a_tool_list_refused_for_a_busy_audit_log_is_logged_and_counted() {
    use companion::audit::{AuditLog, writer_pool};
    use companion::check::input::json_to_struct;
    use companion::mcp::wire::{ExtMcp, McpResponse, Outcome};
    use companion::mcp::{IDENTITY_ENTRY, McpHook, Records};

    let database = Database::migrated().await;
    let policy = PolicyService::start().await;
    let settings = config_with_policy(
        &database.url,
        &format!(
            "[policy]\nkind = \"cedar\"\nurl = \"http://{}\"\n\
             [sign_in]\nmodel_resource = \"https://models.example\"\n\
             mcp_resource = \"https://mcp.example/mcp\"\n",
            policy.address
        ),
    );
    let writers = settings.database.audit_writers;
    let audit_pool = writer_pool(database.url.parse().expect("url"), writers).expect("pool");
    let connections = audit_pool.status().max_size;
    let busy = futures_util::future::join_all((0..connections).map(|_| audit_pool.get())).await;
    assert!(busy.iter().all(Result::is_ok), "connections");
    let metrics = Arc::new(companion::metrics::Metrics::default());
    let hook = McpHook {
        standing: Records {
            pool: database.pool.clone(),
            reviews: ToolReviewSettings::default(),
            metrics: metrics.clone(),
        },
        policy: ConfiguredPolicy::new(&settings.policy).expect("policy"),
        audit: AuditLog::start(audit_pool, writers, metrics.clone()),
        metrics: metrics.clone(),
        max_tools_per_list: settings.mcp.max_tools_per_list,
    };
    let caller = json!({"kind": "token", "user": "https://issuer.example#alice", "roles": []});
    let metadata = json!({IDENTITY_ENTRY: caller});
    let metadata = json_to_struct(metadata.as_object().expect("an object"));

    let captured = crate::upgrade::Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let started = Instant::now();
    let refused = hook
        .check_response(McpResponse {
            service_names: vec!["docs".to_owned()],
            method: "tools/list".to_owned(),
            metadata_context: Some(metadata),
            mcp_response: json!({"tools": [tool("search")]}).to_string().into_bytes(),
        })
        .await;
    let took = started.elapsed();
    drop(guard);
    drop(busy);
    let refused = refused.expect("answered").result;
    let Some(Outcome::Error(refused)) = refused else {
        panic!("not refused: {refused:?}");
    };
    let reason = refused.reason;
    assert!(reason.starts_with("temporarily_unavailable: "), "{reason}");
    assert!(
        took >= Duration::from_secs(1) && took < Duration::from_secs(5),
        "{took:?}"
    );
    let logged = captured.text();
    assert!(
        logged.contains("an MCP tool list could not be filtered; refusing it")
            && logged.contains("audit"),
        "{logged}"
    );
    let exported = metrics.encode().expect("metrics");
    for line in [
        "companion_checks_total{point=\"mcp\",outcome=\"failed\"} 1",
        "companion_stage_errors_total{stage=\"audit\"} 1",
    ] {
        assert!(exported.contains(line), "{line}: {exported}");
    }
}
