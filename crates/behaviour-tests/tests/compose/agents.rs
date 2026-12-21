//! An agent through the running stack, as an operator registers one: the Keycloak client
//! `agw-plus-demo-agent` signs in with the OAuth client credentials grant, and the example
//! settings' role mapping marks its service account's `gateway-agent` role as an agent's. It
//! uses the MCP interface of both companion instances with an MCP client.

use companion::admin::OPERATIONS;
use companion::admin::operations::Permission;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::admin::api;
use crate::mcp_client::{Answer, McpClient};
use crate::provider::{IdentityProvider, token_request, use_navikt};
use crate::{Stack, client};

/// The demo agent's client at Keycloak, and its secret: the demo value published in
/// examples/keycloak/agw-plus-realm.json.
const AGENT_CLIENT: &str = "agw-plus-demo-agent";
const AGENT_SECRET: &str = "demo-agent-secret-change-me";

/// An MCP client of the companion instance whose admin port is published at `admin`.
fn mcp(admin: &str, token: &str) -> McpClient<'static> {
    McpClient::at(client(), format!("http://{admin}/mcp"), Some(token))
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

/// The demo agent signs in with its client credentials, lists only the tools of its default
/// permission sets (read and propose prices), reads budgets, spending and the audit log, and is
/// refused a budget change with a clear reason. An admin grants it managing budgets; it then
/// creates a budget through one instance and repeats the call through the other, and the one
/// change is recorded under its own identity with the interface `mcp`. It proposes a price through
/// MCP, which a person approves. Changing role mappings and agents' permissions is refused, and
/// not listed, even after the database grants it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn an_agent_uses_the_mcp_interface_with_client_credentials_from_keycloak() {
    if use_navikt() {
        eprintln!("agents' client credentials are tested with the stack's Keycloak only");
        return;
    }
    crate::assert_compose_runs_the_pinned_agentgateway_image();
    let stack = Stack::new("agents");
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);
    let provider = IdentityProvider::discover(&stack).await;
    let first = stack.published("companion-1", "9200");
    let second = stack.published("companion-2", "9200");

    let agent = token_request(
        provider.request(reqwest::Method::POST, provider.token_url()),
        &[
            ("grant_type", "client_credentials"),
            ("client_id", AGENT_CLIENT),
            ("client_secret", AGENT_SECRET),
        ],
        "the demo agent's client credentials grant",
    )
    .await;
    let erin = provider.admin_token("erin").await;
    let agent_id = provider.user_id(&agent);

    let mut one = mcp(&first, &agent);
    let mut two = mcp(&second, &agent);
    let answer = one.initialize().await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert!(answer.header("mcp-session-id").is_none(), "stateless");

    // The default permission sets: reading and proposing prices.
    let listed = two.list_tools().await.tool_names();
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
    let (is_error, me) = outcome(&two.call_tool("show_me", json!({})).await);
    assert!(!is_error, "{me}");
    assert_eq!(me["admin"], agent_id);
    assert_eq!(me["role"], "agent");
    for (tool, arguments) in [
        ("list_budgets", json!({"owner": "team"})),
        ("list_teams", json!({})),
        ("list_decisions", json!({"team": "ml-platform"})),
        ("list_changes", json!({})),
        ("list_models", json!({})),
        ("list_prices", json!({})),
    ] {
        let (is_error, body) = outcome(&one.call_tool(tool, arguments).await);
        assert!(!is_error, "{tool}: {body}");
    }
    // The agent proposes a price through one instance; it is not in effect until a person
    // approves it at the other, and the version records both.
    let route = api(
        &first,
        &erin,
        "POST",
        "/models/general-chat/routes",
        Some(json!({"server_label": "agent-test-route", "upstream_provider": "custom"})),
        StatusCode::CREATED,
    )
    .await;
    let proposal_body = json!({"route_id": route["id"],
                               "rates": [{"kind": "input_text", "rate": "0.15"},
                                         {"kind": "output", "rate": "0.60"}],
                               "evidence": "general-chat: $0.15 in, $0.60 out"});
    let (is_error, proposal) = outcome(
        &one.call_tool(
            "propose_price",
            json!({"body": proposal_body, "idempotency_key": "compose-proposal-1"}),
        )
        .await,
    );
    assert!(!is_error, "{proposal}");
    assert_eq!(proposal["status"], "pending");
    assert_eq!(proposal["proposed_by"], agent_id);
    let prices = api(
        &second,
        &erin,
        "GET",
        "/prices?model=general-chat",
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(prices["items"][0]["price"], Value::Null, "{prices}");
    let approved = api(
        &second,
        &erin,
        "POST",
        &format!("/price-proposals/{}/approve", proposal["id"]),
        Some(json!({"version": proposal["version"]})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(approved["price_version"]["set_by"], agent_id);
    assert_eq!(approved["price_version"]["proposal_id"], proposal["id"]);
    assert_eq!(
        approved["price_version"]["approved_by"],
        provider.user_id(&erin)
    );

    let budget = json!({"owner": "team", "id": "agent-team", "period": "day", "limit": "3.00"});
    let (is_error, body) = outcome(
        &one.call_tool("create_budget", json!({"body": budget.clone()}))
            .await,
    );
    assert!(is_error);
    assert_eq!(body["error"]["type"], "forbidden", "{body}");

    // The admin grants managing budgets.
    let agents = api(&first, &erin, "GET", "/agents", None, StatusCode::OK).await;
    let record = agents["items"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|item| {
            format!(
                "{}#{}",
                item["issuer"].as_str().unwrap(),
                item["subject"].as_str().unwrap()
            ) == agent_id
        })
        .expect("the agent is recorded on first use")
        .clone();
    assert_eq!(record["display_name"], AGENT_CLIENT);
    assert_eq!(record["permission_sets"], json!(["read", "propose_prices"]));
    let path = format!("/agents/{}", record["id"]);
    api(
        &second,
        &erin,
        "PATCH",
        &path,
        Some(json!({"version": record["version"],
                    "permission_sets": ["read", "propose_prices", "manage_budgets"]})),
        StatusCode::OK,
    )
    .await;

    // The permitted change, under the agent's own identity, applied once.
    let arguments = json!({"body": budget, "idempotency_key": "compose-agent-1"});
    let (is_error, created) = outcome(&two.call_tool("create_budget", arguments.clone()).await);
    assert!(!is_error, "{created}");
    let (is_error, repeated) = outcome(&one.call_tool("create_budget", arguments).await);
    assert!(!is_error, "{repeated}");
    assert_eq!(repeated, created);
    let changes = api(
        &first,
        &erin,
        "GET",
        "/changes?target_kind=budget",
        None,
        StatusCode::OK,
    )
    .await;
    let items = changes["items"].as_array().expect("changes");
    assert_eq!(items.len(), 1, "{changes}");
    assert_eq!(items[0]["admin"], agent_id);
    assert_eq!(items[0]["actor_kind"], "agent");
    assert_eq!(items[0]["interface"], "mcp");
    let call = items[0]["mcp_call"]
        .as_str()
        .expect("the call that made it");
    assert_eq!(
        stack
            .sql(&format!(
                "SELECT tool, status FROM agent_calls WHERE call_id = '{call}'"
            ))
            .trim(),
        "create_budget|201"
    );

    // Any permission but changing role mappings and agents' permissions can be granted; those two
    // stay refused when the database grants them.
    stack.sql(
        "UPDATE agents SET permission_sets = '{read, manage_budgets, review_tool_definitions, \
         manage_role_mappings, manage_agents, approve_models, read_access, remove_budgets, \
         remove_models}'",
    );
    let listed = one.list_tools().await.tool_names();
    assert_eq!(
        listed,
        operations_needing(&[
            Permission::Read,
            Permission::ReadSpending,
            Permission::ReadPrices,
            Permission::ReadOwnUsage,
            Permission::ReadIdentity,
            Permission::ManageBudgets,
            Permission::ReviewToolDefinitions,
            Permission::ApproveModels,
            Permission::ReadAccess,
            Permission::RemoveBudgets,
            Permission::RemoveModels,
        ])
    );
    for (tool, arguments) in [
        (
            "create_role_mapping",
            json!({"body": {"issuer": provider.issuer(), "claim": "roles",
                            "value": "gateway-admin", "role": "admin", "roles": ["admin"]}}),
        ),
        (
            "change_agent",
            json!({"id": record["id"], "body": {"version": 2, "permission_sets": ["read"]}}),
        ),
    ] {
        let (is_error, body) = outcome(&two.call_tool(tool, arguments).await);
        assert!(is_error, "{tool}: {body}");
        assert_eq!(body["error"]["type"], "forbidden", "{tool}: {body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("never available to agents")),
            "{tool}: {body}"
        );
    }
}
