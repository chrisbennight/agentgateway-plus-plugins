//! The MCP interface for agents, with two companion instances sharing one Postgres and a fake
//! identity provider: an agent signs in with a token a role mapping marks as an agent's, lists
//! only the tools its permission sets allow, reads, makes a permitted change under its own
//! identity, safe to repeat, and is refused everything else with a clear reason. Granted every
//! permission, it approves models and edits prices directly, and is still refused changing role
//! mappings and agents' permissions, even when the data grants them. Every tool call is recorded.
//! The end-to-end test with Keycloak's client credentials grant is in the Compose tests.

use companion::admin::OPERATIONS;
use companion::admin::operations::Permission;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::foundations::Pair;
use crate::mcp_client::{Answer, McpClient};

/// The claim value the test's role mapping marks as an agent's.
const AGENT_ROLE: &str = "gateway-agent";

/// A client of instance `at`'s MCP interface with `token`.
fn client(pair: &Pair, at: usize, token: Option<&str>) -> McpClient<'static> {
    McpClient::at(
        reqwest::Client::new(),
        format!("{}/mcp", pair.instances[at].admin()),
        token,
    )
}

/// An agent's access token: the client `client` acting as itself, as a client credentials grant
/// gives it, marked as an agent's.
fn agent_token(pair: &Pair, subject: &str, client: &str) -> String {
    let mut claims = pair.issuer.standard_claims(subject);
    claims["roles"] = json!([AGENT_ROLE]);
    claims["azp"] = json!(client);
    pair.issuer
        .mint(Some(behaviour_tests::issuer::ACCESS_TOKEN_TYPE), &claims)
        .expect("token")
}

/// The names of the tools a `tools/list` answer lists, sorted.
fn tool_names(answer: &Answer) -> Vec<String> {
    answer.tool_names()
}

/// The names of the operations needing one of `permissions`, sorted.
fn operations_needing(permissions: &[Permission]) -> Vec<String> {
    let mut names: Vec<String> = OPERATIONS
        .iter()
        .filter(|operation| permissions.contains(&operation.permission))
        .map(|operation| operation.name.to_owned())
        .collect();
    names.sort();
    names
}

/// A tool call's result: whether it is an error, and the operation's answer.
fn outcome(answer: &Answer) -> (bool, Value) {
    let result = answer.result();
    let text = result["content"][0]["text"].as_str().expect("a text block");
    (
        result["isError"] == true,
        serde_json::from_str(text).expect("the operation's JSON answer"),
    )
}

/// A tool call that must be refused with the error `kind`; returns its message.
async fn refused(client: &mut McpClient<'_>, tool: &str, arguments: Value, kind: &str) -> String {
    let answer = client.call_tool(tool, arguments).await;
    let (is_error, body) = outcome(&answer);
    assert!(is_error, "{tool}: {body}");
    assert_eq!(body["error"]["type"], kind, "{tool}: {body}");
    body["error"]["message"]
        .as_str()
        .expect("a message")
        .to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_get_only_the_tools_their_permission_sets_allow() {
    let pair = Pair::configure_first(|config| {
        config
            .admin
            .as_mut()
            .expect("admin settings")
            .mcp_agents_only = true;
    })
    .await;
    let admin = pair.token("ada", &["gateway-admin"]);
    let agent = agent_token(&pair, "agent-7", "budget-bot");

    // Without a token: 401, naming the protected resource metadata, which names the issuer.
    let mut anonymous = client(&pair, 0, None);
    let answer = anonymous.initialize().await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{}", answer.body);
    assert_eq!(
        answer.header("www-authenticate"),
        Some(
            "Bearer resource_metadata=\"https://admin.example/.well-known/oauth-protected-resource\""
        )
    );
    let metadata: Value = reqwest::get(format!(
        "{}/.well-known/oauth-protected-resource",
        pair.instances[1].admin()
    ))
    .await
    .expect("metadata")
    .json()
    .await
    .expect("JSON");
    assert_eq!(metadata["resource"], "https://admin.example");
    assert!(
        metadata["authorization_servers"]
            .as_array()
            .expect("a list")
            .contains(&json!(pair.issuer.issuer())),
        "{metadata}"
    );
    // A valid token no role mapping matches: 403.
    let mut unmapped = client(&pair, 0, Some(&agent));
    assert_eq!(
        unmapped.initialize().await.status,
        StatusCode::FORBIDDEN,
        "no mapping marks the token as an agent's yet"
    );

    // A platform admin marks the claim value as an agent's.
    let (status, mapping) = pair
        .send(
            0,
            &admin,
            "POST",
            "/role-mappings",
            None,
            Some(
                json!({"issuer": pair.issuer.issuer(), "claim": "roles", "value": AGENT_ROLE,
                        "role": "agent"}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{mapping}");

    // Stateless: no session is handed out, any instance answers any request, and GET is refused.
    let mut first = client(&pair, 0, Some(&agent));
    let mut second = client(&pair, 1, Some(&agent));
    // Each instance applies the new mapping within about a second.
    for client in [&mut first, &mut second] {
        let since = std::time::Instant::now();
        loop {
            let answer = client.initialize().await;
            if answer.status == StatusCode::OK {
                assert_eq!(answer.result()["protocolVersion"], "2025-11-25");
                assert!(answer.header("mcp-session-id").is_none());
                break;
            }
            assert!(
                since.elapsed() < std::time::Duration::from_secs(2),
                "the agent signs in within two seconds of the mapping: {}",
                answer.body
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    let notified = second
        .post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;
    assert_eq!(notified.status, StatusCode::ACCEPTED);
    let streamed = reqwest::Client::new()
        .get(format!("{}/mcp", pair.instances[0].admin()))
        .bearer_auth(&agent)
        .send()
        .await
        .expect("answers");
    assert_eq!(streamed.status(), StatusCode::METHOD_NOT_ALLOWED);

    // The default permission sets: read and propose prices.
    let listed = tool_names(&second.list_tools().await);
    assert_eq!(
        listed,
        operations_needing(&[
            Permission::Read,
            Permission::ReadSpending,
            Permission::ReadPrices,
            Permission::ReadOwnUsage,
            Permission::ReadIdentity,
            Permission::ProposePrices
        ])
    );
    let (status, agents) = pair.send(1, &admin, "GET", "/agents", None, None).await;
    assert_eq!(status, StatusCode::OK, "{agents}");
    let recorded = agents["items"][0].clone();
    assert_eq!(recorded["subject"], "agent-7");
    assert_eq!(recorded["display_name"], "budget-bot");
    assert_eq!(
        recorded["permission_sets"],
        json!(["read", "propose_prices"])
    );
    let agent_id = format!("{}#agent-7", pair.issuer.issuer());

    // Reading.
    let (is_error, me) = outcome(&first.call_tool("show_me", json!({})).await);
    assert!(!is_error, "{me}");
    assert_eq!(
        me,
        json!({"admin": agent_id, "role": "agent", "roles": ["agent"], "permissions": ["read", "propose_prices", "read_spending", "read_prices", "read_own_usage", "read_identity"]})
    );
    let answer = second
        .call_tool("list_budgets", json!({"owner": "team"}))
        .await;
    assert!(answer.result()["structuredContent"]["items"].is_array());
    let (is_error, prices) = outcome(&second.call_tool("list_prices", json!({})).await);
    assert!(!is_error, "{prices}");
    assert!(prices["items"].is_array(), "{prices}");
    assert!(prices["at"].is_string(), "{prices}");

    // Refused, with a clear reason, and the same through the admin API.
    let message = refused(
        &mut first,
        "create_budget",
        json!({"body": {"owner": "team", "id": "blue", "period": "day", "limit": "5.00"}}),
        "forbidden",
    )
    .await;
    assert!(message.contains("manage_budgets"), "{message}");
    let message = refused(
        &mut first,
        "approve_tool_review",
        json!({"id": 1}),
        "forbidden",
    )
    .await;
    assert!(message.contains("review_tool_definitions"), "{message}");
    assert!(
        message.contains("A platform admin can grant it"),
        "{message}"
    );
    let unknown = first.call_tool("drop_everything", json!({})).await;
    assert_eq!(unknown.error()["code"], -32602);
    let (status, body) = pair
        .send(
            0,
            &agent,
            "POST",
            "/budgets",
            None,
            Some(json!({"owner": "team", "id": "blue", "period": "day", "limit": "5.00"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // A platform admin grants managing budgets; refusing to grant what is reserved for people.
    let path = format!("/agents/{}", recorded["id"]);
    let (status, body) = pair
        .send(
            0,
            &admin,
            "PATCH",
            &path,
            None,
            Some(json!({"version": 1, "permission_sets": ["read", "manage_agents"]})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = pair
        .send(
            0,
            &admin,
            "PATCH",
            &path,
            Some("grant-1"),
            Some(json!({"version": 1, "permission_sets": ["manage_budgets", "read", "manage_models"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["permission_sets"],
        json!(["read", "manage_budgets", "manage_models"])
    );
    assert_eq!(body["version"], 2);
    let listed = tool_names(&second.list_tools().await);
    assert_eq!(
        listed,
        operations_needing(&[
            Permission::Read,
            Permission::ReadSpending,
            Permission::ReadPrices,
            Permission::ReadOwnUsage,
            Permission::ReadIdentity,
            Permission::ManageBudgets,
            Permission::ManageModels
        ])
    );

    // A permitted change to the model registry, recorded under the agent.
    let (is_error, group) = outcome(
        &first
            .call_tool(
                "create_model_group",
                json!({"body": {"name": "agent-group", "description": "added by an agent"}}),
            )
            .await,
    );
    assert!(!is_error, "{group}");
    let (status, changes) = pair
        .send(
            0,
            &admin,
            "GET",
            "/changes?target_kind=model_group",
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changes}");
    let added = &changes["items"][0];
    assert_eq!(added["target_id"], "agent-group", "{changes}");
    assert_eq!(added["actor_kind"], "agent", "{changes}");
    assert_eq!(added["interface"], "mcp", "{changes}");

    // The agent makes the change it may make, under its own identity, safe to repeat at either
    // instance.
    let arguments = json!({
        "body": {"owner": "team", "id": "blue", "period": "day", "limit": "5.00"},
        "idempotency_key": "agent-budget-1",
    });
    let (is_error, created) = outcome(&first.call_tool("create_budget", arguments.clone()).await);
    assert!(!is_error, "{created}");
    let (is_error, repeated) = outcome(&second.call_tool("create_budget", arguments).await);
    assert!(!is_error, "{repeated}");
    assert_eq!(repeated, created, "the repeat gets the stored answer");
    refused(
        &mut second,
        "create_budget",
        json!({
            "body": {"owner": "team", "id": "green", "period": "day", "limit": "5.00"},
            "idempotency_key": "agent-budget-1",
        }),
        "idempotency_key_reused",
    )
    .await;
    // A stale version is refused with the budget as it is now.
    let id = created["id"].clone();
    let answer = first
        .call_tool(
            "change_budget",
            json!({"id": id, "body": {"version": 7, "limit": "6.00"}}),
        )
        .await;
    let (is_error, stale) = outcome(&answer);
    assert!(is_error);
    assert_eq!(stale["error"]["type"], "conflict", "{stale}");
    assert_eq!(stale["error"]["current"]["version"], 1, "{stale}");

    let (status, changes) = pair
        .send(1, &admin, "GET", "/changes?target_kind=budget", None, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{changes}");
    let items = changes["items"].as_array().expect("changes");
    assert_eq!(
        items.len(),
        1,
        "one change, however often it was sent: {changes}"
    );
    let change = &items[0];
    assert_eq!(change["admin"], agent_id);
    assert_eq!(change["actor_kind"], "agent");
    assert_eq!(change["interface"], "mcp");
    assert_eq!(change["idempotency_key"], "agent-budget-1");
    let call = change["mcp_call"].as_str().expect("the call that made it");
    let client_db = pair.database.pool.get().await.expect("connection");
    let row = client_db
        .query_one(
            "SELECT actor, actor_kind, tool, status, arguments->'body'->>'id'
             FROM agent_calls WHERE call_id = $1",
            &[&call],
        )
        .await
        .expect("the call is recorded");
    assert_eq!(row.get::<_, String>(0), agent_id);
    assert_eq!(row.get::<_, String>(1), "agent");
    assert_eq!(row.get::<_, String>(2), "create_budget");
    assert_eq!(row.get::<_, i16>(3), 201);
    assert_eq!(row.get::<_, String>(4), "blue");
    let refusals: i64 = client_db
        .query_one(
            "SELECT count(*) FROM agent_calls WHERE actor = $1 AND status = 403
               AND error_type = 'forbidden'",
            &[&agent_id],
        )
        .await
        .expect("count")
        .get(0);
    assert_eq!(refusals, 2, "both refused calls are recorded");
    let unknown_calls: i64 = client_db
        .query_one(
            "SELECT count(*) FROM agent_calls WHERE actor = $1 AND tool = 'drop_everything'
               AND status = 404 AND error_type = 'unknown_tool'",
            &[&agent_id],
        )
        .await
        .expect("count")
        .get(0);
    assert_eq!(unknown_calls, 1, "a call naming no tool is recorded too");
    let (status, grant) = pair
        .send(0, &admin, "GET", "/changes?target_kind=agent", None, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(grant["items"][0]["action"], "agent.change");
    assert_eq!(grant["items"][0]["interface"], "api");
    assert_eq!(
        grant["items"][0]["after"]["permission_sets"],
        json!(["read", "manage_budgets", "manage_models"])
    );

    // Granted every permission it may hold: it sees every tool but changing role mappings and
    // agents' permissions, approves a model it proposed, and edits a price directly.
    let every: Vec<&str> = Permission::AGENT_SETS
        .iter()
        .map(|permission| permission.name())
        .collect();
    let (status, body) = pair
        .send(
            0,
            &admin,
            "PATCH",
            &path,
            None,
            Some(json!({"version": 2, "permission_sets": every})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = tool_names(&first.list_tools().await);
    assert_eq!(listed, operations_needing(&Permission::AGENT_SETS));
    for reserved in ["create_role_mapping", "remove_role_mapping", "change_agent"] {
        assert!(!listed.iter().any(|name| name == reserved), "{reserved}");
    }
    let (is_error, proposed) = outcome(
        &first
            .call_tool(
                "propose_model",
                json!({"body": {"name": "agent-model", "group": "group-a"}}),
            )
            .await,
    );
    assert!(!is_error, "{proposed}");
    assert_eq!(proposed["status"], "pending");
    let (is_error, approved) = outcome(
        &second
            .call_tool(
                "approve_model",
                json!({"name": "agent-model", "body": {"version": proposed["version"]}}),
            )
            .await,
    );
    assert!(!is_error, "{approved}");
    assert_eq!(approved["status"], "approved");
    // It decides tool definitions one at a time and together, and reverses a decision. That needs
    // one permission, which does not reach the review modes: they have their own.
    pair.database
        .execute("UPDATE agents SET permission_sets = '{read, review_tool_definitions}'")
        .await;
    pair.database
        .execute(
            "INSERT INTO mcp_tool_reviews (server, tool, fingerprint, definition)
             SELECT 'docs', 'tool' || n, 'print', '{}' FROM generate_series(1, 3) AS n",
        )
        .await;
    let (_, shown) = outcome(
        &first
            .call_tool("list_tool_reviews", json!({"server": "docs"}))
            .await,
    );
    let id = &shown["items"][0]["id"];
    for (tool, arguments, state) in [
        ("reject_tool_review", json!({"id": id}), "rejected"),
        (
            "approve_tool_review",
            json!({"id": id, "body": {"version": 2}}),
            "approved",
        ),
    ] {
        let (is_error, decided) = outcome(&second.call_tool(tool, arguments).await);
        assert!(!is_error, "{decided}");
        assert_eq!(decided["state"], state);
    }
    let stale = json!({"body": {"server": "docs", "pending_set": shown["pending_set"]}});
    refused(
        &mut first,
        "approve_pending_tool_reviews",
        stale,
        "conflict",
    )
    .await;
    let (_, shown) = outcome(
        &first
            .call_tool("list_tool_reviews", json!({"server": "docs"}))
            .await,
    );
    let (is_error, decided) = outcome(
        &first
            .call_tool(
                "approve_pending_tool_reviews",
                json!({"body": {"server": "docs", "pending_set": shown["pending_set"]}}),
            )
            .await,
    );
    assert!(!is_error, "{decided}");
    assert_eq!(decided["approved"], 2);
    let message = refused(
        &mut first,
        "change_tool_review_mode",
        json!({"body": {"mode": "off", "version": "any"}}),
        "forbidden",
    )
    .await;
    assert!(message.contains("manage_tool_review_modes"), "{message}");
    pair.database
        .execute(&format!(
            "UPDATE agents SET permission_sets = '{{{}}}'",
            every.join(",")
        ))
        .await;
    let mut change = json!({"body": {"server": "docs", "mode": "require"}});
    let message = refused(
        &mut second,
        "change_tool_review_mode",
        change.clone(),
        "invalid",
    )
    .await;
    assert!(message.contains("show_tool_review_modes"), "{message}");
    let (_, modes) = outcome(&second.call_tool("show_tool_review_modes", json!({})).await);
    change["body"]["version"] = modes["version"].clone();
    let (is_error, mode) = outcome(&second.call_tool("change_tool_review_mode", change).await);
    assert!(!is_error, "{mode}");
    let (_, modes) = outcome(&first.call_tool("show_tool_review_modes", json!({})).await);
    assert_eq!(modes["servers"][0]["mode"], "require");
    let (status, changes) = pair
        .send(
            0,
            &admin,
            "GET",
            &format!(
                "/changes?action=mcp_tool.approve&admin={}",
                agent_id.replace('#', "%23")
            ),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changes}");
    assert_eq!(changes["items"].as_array().map(Vec::len), Some(3));
    assert_eq!(changes["items"][0]["actor_kind"], "agent");
    let (is_error, route) = outcome(
        &first
            .call_tool(
                "add_provider_route",
                json!({"name": "agent-model",
                       "body": {"server_label": "agent-label", "upstream_provider": "custom"}}),
            )
            .await,
    );
    assert!(!is_error, "{route}");
    let (is_error, price) = outcome(
        &second
            .call_tool(
                "save_route_price",
                json!({"id": route["id"],
                       "body": {"rates": [{"kind": "input_text", "rate": "1.00"}]}}),
            )
            .await,
    );
    assert!(!is_error, "{price}");
    assert_eq!(price["set_by"], agent_id);
    assert_eq!(price["set_by_kind"], "agent");
    assert_eq!(price["approved_by"], Value::Null);

    // Changing role mappings and agents' permissions stay refused, also when the data grants
    // them.
    pair.database
        .execute(
            "UPDATE agents SET permission_sets = permission_sets
                 || '{manage_role_mappings, manage_agents}'",
        )
        .await;
    assert_eq!(
        tool_names(&first.list_tools().await),
        operations_needing(&Permission::AGENT_SETS)
    );
    for (tool, arguments) in [
        (
            "create_role_mapping",
            json!({"body": {"issuer": pair.issuer.issuer(), "claim": "roles",
                            "value": "gateway-admin", "role": "admin", "roles": ["admin"]}}),
        ),
        ("remove_role_mapping", json!({"id": mapping["id"]})),
        (
            "change_agent",
            json!({"id": recorded["id"], "body": {"version": 3, "permission_sets": ["read"]}}),
        ),
    ] {
        let message = refused(&mut second, tool, arguments, "forbidden").await;
        assert!(
            message.contains("never available to agents"),
            "{tool}: {message}"
        );
    }
    let (status, body) = pair
        .send(
            1,
            &agent,
            "PATCH",
            &path,
            None,
            Some(json!({"version": 3, "permission_sets": ["read"]})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, mappings) = pair
        .send(0, &admin, "GET", "/role-mappings", None, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        mappings["items"].as_array().expect("mappings").len(),
        3,
        "the agent added no mapping: {mappings}"
    );

    // The admin used the first instance's HTTP API above, but only agents can use its MCP endpoint.
    let mut restricted = client(&pair, 0, Some(&admin));
    assert_eq!(restricted.list_tools().await.status, StatusCode::FORBIDDEN);

    // By default a person's token reaches every tool, recorded as a person's.
    let mut person = client(&pair, 1, Some(&admin));
    assert_eq!(
        tool_names(&person.list_tools().await).len(),
        OPERATIONS.len()
    );
    let (is_error, me) = outcome(&person.call_tool("show_me", json!({})).await);
    assert!(!is_error, "{me}");
    assert_eq!(me["role"], "admin");
}
