//! Price proposals with two companion instances sharing one Postgres, behind the pinned
//! agentgateway (the deployment of [`crate::registry`]):
//!
//! - a proposal is not in effect until it is approved, and then applies at both instances,
//!   recording who proposed it, who approved it and the proposal;
//! - whoever proposed a price may approve or reject it, a person or an agent with
//!   `approve_prices`, also in a bulk approval; an agent without that permission may not;
//! - a proposal approved for a future time lists as scheduled at both instances until then;
//! - an agent proposes through the MCP interface, and a person or the agent approves;
//! - agentgateway's built-in price list and the deployment's own entries are imported as
//!   proposals for the routes without a price.

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::mcp_client::{Answer, McpClient};
use crate::prices::{
    applied_at, database_time_in, listed_rates, price_in_effect, priced_deployment,
};
use crate::registry::{Deployment, SEEDED};

/// The second platform admin; the deployment's own admin is `ada`.
const BOB: &str = "bob";

/// The claim value the test's role mapping marks as an agent's.
const AGENT_ROLE: &str = "gateway-agent";

/// A pricing page as a proposal's source.
fn pricing_page() -> Value {
    json!({"kind": "pricing_page", "url": "https://example.com/pricing",
           "read_at": "2026-12-01T09:00:00Z", "evidence_sha256": "b".repeat(64)})
}

/// Two rates: input and output per million tokens.
fn rates(input: &str, output: &str) -> Value {
    json!([{"kind": "input_text", "rate": input}, {"kind": "output", "rate": output}])
}

/// Proposes `price` (rates and the rest of a proposal's body) for `route` with `token` at
/// instance `at`; returns the proposal, which must be created.
async fn propose(deployment: &Deployment, at: usize, token: &str, body: Value) -> Value {
    let (status, proposal) = deployment
        .api_as(at, token, "POST", "/price-proposals", Some(body))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{proposal}");
    assert_eq!(proposal["status"], "pending");
    proposal
}

/// Decides proposal `proposal` (`approve` or `reject`) with `token` at instance `at`; returns
/// the status and the answer.
async fn decide(
    deployment: &Deployment,
    at: usize,
    token: &str,
    proposal: &Value,
    decision: &str,
    body: Value,
) -> (StatusCode, Value) {
    deployment
        .api_as(
            at,
            token,
            "POST",
            &format!("/price-proposals/{}/{decision}", proposal["id"]),
            Some(body),
        )
        .await
}

/// The proposal as it is now.
async fn shown(deployment: &Deployment, proposal: &Value) -> Value {
    let (status, shown) = deployment
        .api(
            0,
            "GET",
            &format!("/price-proposals/{}", proposal["id"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    shown
}

/// A second provider route of the seeded model, at a server label the gateway does not use.
async fn second_route(deployment: &Deployment) -> i64 {
    let (status, route) = deployment
        .api(
            0,
            "POST",
            &format!("/models/{SEEDED}/routes"),
            Some(json!({"server_label": "a-spare", "upstream_provider": "custom"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{route}");
    route["id"].as_i64().expect("a route id")
}

/// A proposal stays out of effect, at both instances and in the model list callers get through
/// the gateway, until it is approved. Its proposer may reject or approve it. Approved, it applies
/// at both instances two seconds later, recording the proposer, the approver and the proposal.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_is_not_in_effect_until_it_is_approved() {
    let (deployment, route) = priced_deployment().await;
    let ada = deployment.token("ada", &["gateway-admin"], None);
    let ada_id = format!("{}#ada", deployment.issuer());

    let proposal = propose(
        &deployment,
        0,
        &ada,
        json!({"route_id": route, "rates": rates("1.00", "4.00"), "source": pricing_page(),
               "evidence": "Input $1.00 / 1M tokens, output $4.00 / 1M tokens"}),
    )
    .await;
    assert_eq!(proposal["proposed_by"], ada_id);
    assert_eq!(proposal["proposed_by_kind"], "person");
    assert_eq!(proposal["effective_at"], Value::Null);

    // Well past the two seconds a saved version would take: nothing is in effect or scheduled,
    // at either instance, and callers see no price.
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    for at in [0, 1] {
        assert_eq!(price_in_effect(&deployment, at, route, None).await, None);
        let (_, scheduled) = deployment.api(at, "GET", "/scheduled-prices", None).await;
        assert_eq!(scheduled["items"], json!([]), "instance {at}");
    }
    let (status, models) = deployment
        .api(1, "GET", &format!("/models/{SEEDED}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{models}");
    assert_eq!(models["routes"][0]["price"], Value::Null, "{models}");
    assert_eq!(listed_rates(&deployment, SEEDED).await, []);

    // The review shows the change rate by rate against the current price, which is none.
    let review = shown(&deployment, &proposal).await;
    assert_eq!(review["current"], Value::Null);
    let changes: Vec<&str> = review["differences"]
        .as_array()
        .expect("differences")
        .iter()
        .map(|difference| difference["change"].as_str().expect("a change"))
        .collect();
    assert_eq!(changes, ["added", "added"], "{review}");
    assert_eq!(review["source"]["kind"], "pricing_page");

    // An unpriced route with a proposal can be removed, and its proposal goes with it.
    let spare = second_route(&deployment).await;
    let spare_proposal = propose(
        &deployment,
        0,
        &ada,
        json!({"route_id": spare, "rates": rates("1", "1")}),
    )
    .await;
    let (status, removed) = deployment
        .api(
            0,
            "DELETE",
            &format!("/provider-routes/{spare}?version=1"),
            None,
        )
        .await;
    assert!(status.is_success(), "{status}: {removed}");
    let (status, _) = deployment
        .api(
            0,
            "GET",
            &format!("/price-proposals/{}", spare_proposal["id"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Its proposer turns another of their proposals down.
    let turned_down = propose(
        &deployment,
        0,
        &ada,
        json!({"route_id": route, "rates": rates("2.00", "8.00")}),
    )
    .await;
    let (status, rejected) = decide(
        &deployment,
        1,
        &ada,
        &turned_down,
        "reject",
        json!({"version": turned_down["version"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rejected}");
    assert_eq!(rejected["proposal"]["status"], "rejected");
    assert_eq!(rejected["proposal"]["proposed_by"], ada_id);
    assert_eq!(rejected["proposal"]["decided_by"], ada_id);
    assert_eq!(rejected["price_version"], Value::Null);

    // And approves this one at the other instance; it applies at both.
    let (status, approved) = decide(
        &deployment,
        1,
        &ada,
        &proposal,
        "approve",
        json!({"version": proposal["version"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["proposal"]["proposed_by"], ada_id);
    assert_eq!(approved["proposal"]["decided_by"], ada_id);
    let version = &approved["price_version"];
    assert_eq!(version["standing"], "scheduled");
    assert_eq!(version["set_by"], ada_id);
    assert_eq!(version["approved_by"], ada_id);
    assert_eq!(version["proposal_id"], proposal["id"]);
    assert_eq!(version["source"]["kind"], "pricing_page");
    assert_eq!(approved["proposal"]["price_version_id"], version["id"]);
    let id = version["id"].as_i64().expect("an id");
    for at in [0, 1] {
        applied_at(&deployment, at, route, id, Duration::from_secs(5)).await;
    }
    let (_, history) = deployment
        .api(0, "GET", &format!("/provider-routes/{route}/prices"), None)
        .await;
    assert_eq!(history["versions"][0]["proposal_id"], proposal["id"]);
    assert_eq!(history["versions"][0]["standing"], "in_effect");
    assert_eq!(
        listed_rates(&deployment, SEEDED).await,
        [
            ("input_text".to_owned(), "1.00".to_owned()),
            ("output".to_owned(), "4.00".to_owned())
        ]
    );
    // A priced route keeps its history: it cannot be removed.
    let (status, refused) = deployment
        .api(
            0,
            "DELETE",
            &format!("/provider-routes/{route}?version=1"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");

    // Decided once: a second decision at the old version is refused.
    let (status, _) = decide(
        &deployment,
        0,
        &ada,
        &proposal,
        "reject",
        json!({"version": proposal["version"]}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, changes) = deployment
        .api(0, "GET", "/changes?target_kind=price_proposal", None)
        .await;
    let actions: Vec<&str> = changes["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|change| change["action"].as_str().expect("an action"))
        .collect();
    assert_eq!(
        actions,
        [
            "price_proposal.approve",
            "price_proposal.reject",
            "price_proposal.create",
            "price_proposal.create",
            "price_proposal.create"
        ]
    );
}

/// A bulk approval for a future time, holding one of the approver's own proposals: both list as
/// scheduled at both instances until then, and then apply. One stale version approves none, and
/// approving one proposal supersedes the route's others.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_approved_for_a_future_time_lists_as_scheduled() {
    let (deployment, first) = priced_deployment().await;
    let second = second_route(&deployment).await;
    let ada = deployment.token("ada", &["gateway-admin"], None);
    let bob = deployment.token(BOB, &["gateway-admin"], None);

    let one = propose(
        &deployment,
        0,
        &ada,
        json!({"route_id": first, "rates": rates("1", "2")}),
    )
    .await;
    let two = propose(
        &deployment,
        1,
        &ada,
        json!({"route_id": second, "rates": rates("3", "6")}),
    )
    .await;
    let own = propose(
        &deployment,
        1,
        &bob,
        json!({"route_id": second, "rates": rates("9", "9")}),
    )
    .await;

    // One proposal read at another version: nothing in the batch is approved.
    let read = |proposal: &Value| json!({"id": proposal["id"], "version": proposal["version"]});
    let (status, refused) = deployment
        .api_as(
            0,
            &bob,
            "POST",
            "/price-proposal-approvals",
            Some(json!({"proposals": [read(&one), {"id": own["id"], "version": 2}]})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(shown(&deployment, &one).await["status"], "pending");

    // Ada's and Bob's own, approved by Bob together for six seconds from now: scheduled at both
    // instances.
    let effective_at = database_time_in(&deployment, 6.0).await;
    let (status, approved) = deployment
        .api_as(
            1,
            &bob,
            "POST",
            "/price-proposal-approvals",
            Some(json!({"proposals": [read(&own), read(&one)], "effective_at": effective_at})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let bob_id = format!("{}#{BOB}", deployment.issuer());
    let by_himself = &approved["items"][1];
    assert_eq!(by_himself["proposal"]["id"], own["id"], "{approved}");
    assert_eq!(by_himself["price_version"]["set_by"], bob_id);
    assert_eq!(by_himself["price_version"]["approved_by"], bob_id);
    let (_, history) = deployment
        .api(
            0,
            "GET",
            &format!(
                "/changes?target_kind=price_proposal&target_id={}",
                own["id"]
            ),
            None,
        )
        .await;
    let decided = &history["items"][0];
    assert_eq!(decided["action"], "price_proposal.approve", "{history}");
    assert_eq!(decided["admin"], bob_id);
    assert_eq!(decided["after"]["proposed_by"], bob_id);
    assert_eq!(decided["after"]["decided_by"], bob_id);
    // The other proposal for the same route was compared with an older price.
    assert_eq!(shown(&deployment, &two).await["status"], "superseded");
    let saved: Vec<i64> = approved["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| {
            assert_eq!(item["proposal"]["status"], "approved", "{item}");
            item["price_version"]["id"].as_i64().expect("a version")
        })
        .collect();
    assert_eq!(saved.len(), 2);
    for at in [0, 1] {
        let mut listed = Vec::new();
        for _ in 0..40 {
            let (_, scheduled) = deployment.api(at, "GET", "/scheduled-prices", None).await;
            listed = scheduled["items"]
                .as_array()
                .expect("items")
                .iter()
                .map(|version| {
                    assert_eq!(version["standing"], "scheduled");
                    (
                        version["id"].as_i64().expect("an id"),
                        version["proposal_id"].clone(),
                    )
                })
                .collect();
            if listed.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            listed,
            [(saved[0], one["id"].clone()), (saved[1], own["id"].clone())],
            "instance {at} lists both as scheduled"
        );
        assert_eq!(price_in_effect(&deployment, at, first, None).await, None);
    }
    // At their effective time both apply at both instances.
    for at in [0, 1] {
        applied_at(&deployment, at, first, saved[0], Duration::from_secs(10)).await;
        applied_at(&deployment, at, second, saved[1], Duration::from_secs(2)).await;
    }

    // Two proposals for one route, compared with its current price: approving one supersedes
    // the other, which can no longer be approved.
    let current = json!(saved[0]);
    let ada_change = propose(
        &deployment,
        0,
        &ada,
        json!({"route_id": first, "based_on": current, "rates": rates("1", "3")}),
    )
    .await;
    let bob_change = propose(
        &deployment,
        0,
        &bob,
        json!({"route_id": first, "based_on": current, "rates": rates("1", "4")}),
    )
    .await;
    let review = shown(&deployment, &bob_change).await;
    let changes: Vec<&str> = review["differences"]
        .as_array()
        .expect("differences")
        .iter()
        .map(|difference| difference["change"].as_str().expect("a change"))
        .collect();
    assert_eq!(changes, ["unchanged", "changed"], "{review}");
    let (status, approved) = decide(
        &deployment,
        1,
        &ada,
        &bob_change,
        "approve",
        json!({"version": bob_change["version"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let superseded = shown(&deployment, &ada_change).await;
    assert_eq!(superseded["status"], "superseded");
    let (_, changes) = deployment
        .api(
            0,
            "GET",
            &format!(
                "/changes?target_kind=price_proposal&target_id={}",
                ada_change["id"]
            ),
            None,
        )
        .await;
    assert_eq!(
        changes["items"][0]["action"], "price_proposal.supersede",
        "{changes}"
    );
    let (status, _) = decide(
        &deployment,
        0,
        &bob,
        &ada_change,
        "approve",
        json!({"version": superseded["version"]}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, pending) = deployment
        .api(0, "GET", "/price-proposals?status=pending", None)
        .await;
    assert_eq!(pending["items"], json!([]));
}

/// An MCP client of instance `at` with `token`.
fn mcp(deployment: &Deployment, at: usize, token: &str) -> McpClient<'static> {
    McpClient::at(
        reqwest::Client::new(),
        format!("{}/mcp", deployment.admin_url(at)),
        Some(token),
    )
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

/// An agent with the default permission sets proposes a price through the MCP interface, for a
/// model whose name holds `/`; the proposal is not in effect, the agent may not decide it, and a
/// person approves it. Granted approving prices, the agent approves its own proposal and a
/// person's.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_proposes_through_mcp_and_approves_once_permitted() {
    let (deployment, _) = priced_deployment().await;
    let ada = deployment.token("ada", &["gateway-admin"], None);
    let agent = deployment.token("agent-7", &[AGENT_ROLE], Some("price-bot"));
    let agent_id = format!("{}#agent-7", deployment.issuer());
    let (status, mapping) = deployment
        .api(
            0,
            "POST",
            "/role-mappings",
            Some(
                json!({"issuer": deployment.issuer(), "claim": "roles", "value": AGENT_ROLE,
                        "role": "agent"}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{mapping}");

    // A model whose name holds `/`, with a route.
    let model = "acme/chat";
    let (status, created) = deployment
        .api(
            0,
            "POST",
            "/models",
            Some(json!({"name": model, "group": "group-a"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, route) = deployment
        .api(
            0,
            "POST",
            "/models/acme%2Fchat/routes",
            Some(json!({"server_label": "a-primary", "upstream_provider": "custom"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{route}");
    let route = route["id"].as_i64().expect("a route id");

    let mut client = mcp(&deployment, 1, &agent);
    let mut initialized = false;
    for _ in 0..40 {
        if client.initialize().await.status == StatusCode::OK {
            initialized = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(initialized, "the agent signs in once the mapping applies");
    let tools = client.list_tools().await.tool_names();
    for tool in [
        "propose_price",
        "import_price_proposals",
        "list_price_proposals",
    ] {
        assert!(tools.iter().any(|name| name == tool), "{tool}: {tools:?}");
    }
    assert!(!tools.iter().any(|name| name == "approve_price_proposal"));

    // The model's name is given as it is; the tool encodes it once.
    let (is_error, shown_model) =
        outcome(&client.call_tool("show_model", json!({"name": model})).await);
    assert!(!is_error, "{shown_model}");
    assert_eq!(shown_model["name"], model);

    // The agent proposes, with its source and evidence.
    let arguments = json!({
        "body": {"route_id": route, "rates": rates("0.50", "1.50"), "source": pricing_page(),
                 "evidence": "Chat: $0.50 in, $1.50 out per million tokens"},
        "idempotency_key": "agent-proposal-1",
    });
    let (is_error, proposal) = outcome(&client.call_tool("propose_price", arguments).await);
    assert!(!is_error, "{proposal}");
    assert_eq!(proposal["status"], "pending");
    assert_eq!(proposal["proposed_by"], agent_id);
    assert_eq!(proposal["proposed_by_kind"], "agent");
    let (_, prices) = deployment
        .api(0, "GET", "/prices?model=acme%2Fchat", None)
        .await;
    assert_eq!(prices["items"][0]["price"], Value::Null, "{prices}");

    // Without approving prices, the agent can neither approve nor reject, its own included.
    let decision =
        |proposal: &Value| json!({"id": proposal["id"], "body": {"version": proposal["version"]}});
    let (is_error, refused) = outcome(
        &client
            .call_tool("approve_price_proposal", decision(&proposal))
            .await,
    );
    assert!(is_error, "{refused}");
    assert_eq!(refused["error"]["type"], "forbidden", "{refused}");
    let version = json!({"version": proposal["version"]});
    for decision in ["approve", "reject"] {
        let (status, refused) =
            decide(&deployment, 1, &agent, &proposal, decision, version.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{decision}: {refused}");
    }
    let (status, refused) = deployment
        .api_as(
            1,
            &agent,
            "POST",
            "/price-proposal-approvals",
            Some(json!({"proposals": [{"id": proposal["id"], "version": proposal["version"]}]})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(shown(&deployment, &proposal).await["status"], "pending");

    // A person approves the agent's proposal.
    let (status, approved) = decide(&deployment, 0, &ada, &proposal, "approve", version).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["price_version"]["set_by"], agent_id);
    assert_eq!(approved["price_version"]["set_by_kind"], "agent");
    assert_eq!(
        approved["price_version"]["approved_by"],
        format!("{}#ada", deployment.issuer())
    );

    // Granted approving prices, the agent approves its own proposal.
    let (_, agents) = deployment.api(0, "GET", "/agents", None).await;
    let record = agents["items"][0].clone();
    let (status, changed) = deployment
        .api(
            1,
            "PATCH",
            &format!("/agents/{}", record["id"]),
            Some(json!({"version": record["version"],
                        "permission_sets": ["read", "propose_prices", "approve_prices"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    let arguments = json!({
        "body": {"route_id": route, "based_on": approved["price_version"]["id"],
                 "rates": rates("0.45", "1.50")},
        "idempotency_key": "agent-proposal-2",
    });
    let (is_error, own) = outcome(&client.call_tool("propose_price", arguments).await);
    assert!(!is_error, "{own}");
    let (is_error, by_itself) = outcome(
        &client
            .call_tool("approve_price_proposal", decision(&own))
            .await,
    );
    assert!(!is_error, "{by_itself}");
    assert_eq!(by_itself["proposal"]["proposed_by"], agent_id);
    assert_eq!(by_itself["proposal"]["decided_by"], agent_id);
    assert_eq!(by_itself["price_version"]["set_by"], agent_id);
    assert_eq!(by_itself["price_version"]["approved_by"], agent_id);

    // The agent approves a person's proposal, under its own identity.
    let current = by_itself["price_version"]["id"].clone();
    let person = propose(
        &deployment,
        0,
        &ada,
        json!({"route_id": route, "based_on": current, "rates": rates("0.40", "1.50")}),
    )
    .await;
    let (is_error, by_agent) = outcome(
        &client
            .call_tool("approve_price_proposal", decision(&person))
            .await,
    );
    assert!(!is_error, "{by_agent}");
    assert_eq!(by_agent["proposal"]["decided_by"], agent_id);
    assert_eq!(by_agent["proposal"]["decided_by_kind"], "agent");
    assert_eq!(by_agent["price_version"]["approved_by"], agent_id);
    let (_, changes) = deployment
        .api(0, "GET", "/changes?target_kind=price_proposal", None)
        .await;
    let latest = &changes["items"][0];
    assert_eq!(latest["action"], "price_proposal.approve");
    assert_eq!(latest["admin"], agent_id);
    assert_eq!(latest["interface"], "mcp");
    let client = deployment.database.pool.get().await.expect("connection");
    let recorded: Vec<(String, i16)> = client
        .query(
            "SELECT tool, status FROM agent_calls
             WHERE tool IN ('propose_price', 'approve_price_proposal') ORDER BY recorded_at",
            &[],
        )
        .await
        .expect("calls")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        recorded,
        [
            ("propose_price".to_owned(), 201),
            ("approve_price_proposal".to_owned(), 403),
            ("propose_price".to_owned(), 201),
            ("approve_price_proposal".to_owned(), 200),
            ("approve_price_proposal".to_owned(), 200),
        ]
    );
}

/// agentgateway's built-in price list and the deployment's own entries become proposals for the
/// routes with no price, matched by upstream provider and model, the deployment's entries laid over the built-in ones.
/// A second import adds nothing. The importer may approve the built-in list's proposals and those
/// of the deployment's entries, which are their own.
#[tokio::test(flavor = "multi_thread")]
async fn the_gateway_price_lists_are_imported_as_proposals() {
    let (deployment, unmatched) = priced_deployment().await;
    let ada = deployment.token("ada", &["gateway-admin"], None);
    let bob = deployment.token(BOB, &["gateway-admin"], None);
    let mut routes = Vec::new();
    for (label, provider, model) in [
        ("openai-route", "openai", "gpt-4o-mini"),
        ("house-route", "custom", "house-model"),
        ("shadowed-route", "openai", "gpt-4o"),
    ] {
        let (status, route) = deployment
            .api(
                0,
                "POST",
                &format!("/models/{SEEDED}/routes"),
                Some(json!({"server_label": label, "upstream_provider": provider,
                            "upstream_model": model})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{route}");
        routes.push(route["id"].as_i64().expect("a route id"));
    }
    let catalog = json!({"providers": {
        "custom": {"models": {"house-model": {"rates": {"input": "0.5", "output": 1}}}},
        "openai": {"models": {"gpt-4o": {"rates": {"input": "2", "output": "8"},
                                         "tiers": [{"serviceTier": "priority",
                                                    "rates": {"input": "4"}}]}}},
    }});
    let (status, imported) = deployment
        .api_as(
            1,
            &ada,
            "POST",
            "/price-proposal-imports",
            Some(json!({"deployment_catalog": catalog})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!(
        imported["skipped"],
        json!([{"route_id": unmatched, "reason": "not_in_catalog"}])
    );
    let created = imported["created"].as_array().expect("created");
    assert_eq!(created.len(), 3, "{imported}");
    let by_route = |route: i64| {
        created
            .iter()
            .find(|proposal| proposal["route_id"] == route)
            .expect("a proposal")
            .clone()
    };
    let built_in = by_route(routes[0]);
    let release = companion::admin::proposals::BUILT_IN_RELEASE;
    assert_eq!(
        built_in["proposed_by"],
        format!("agentgateway {release} built-in price list")
    );
    assert_eq!(built_in["proposed_by_kind"], "source");
    assert_eq!(built_in["source"]["kind"], "gateway_catalog");
    assert_eq!(
        built_in["source"]["url"],
        format!(
            "https://github.com/agentgateway/agentgateway/blob/{release}/catalog/model-catalog.json"
        )
    );
    assert!(
        built_in["rates"]
            .as_array()
            .expect("rates")
            .contains(&json!({"kind": "input_text", "condition": {}, "rate": "0.15"})),
        "{built_in}"
    );
    let house = by_route(routes[1]);
    let shadowed = by_route(routes[2]);
    for own in [&house, &shadowed] {
        assert_eq!(own["proposed_by"], format!("{}#ada", deployment.issuer()));
    }
    assert_eq!(house["source"]["url"], Value::Null);
    assert_eq!(shadowed["source"]["url"], built_in["source"]["url"]);
    // The deployment's entry is laid over the built-in one as agentgateway does: its base rates
    // replace the built-in ones field by field, keeping the built-in rates it does not give, and
    // its priority tier replaces the built-in priority tier whole.
    let shadowed_rates = shadowed["rates"].as_array().expect("rates");
    for kept in [
        json!({"kind": "input_text", "condition": {"service_tier": "priority"}, "rate": "4"}),
        json!({"kind": "input_text", "condition": {}, "rate": "2"}),
        json!({"kind": "output", "condition": {}, "rate": "8"}),
        json!({"kind": "cache_read", "condition": {}, "rate": "1.25"}),
    ] {
        assert!(shadowed_rates.contains(&kept), "{kept} in {shadowed}");
    }
    assert_eq!(shadowed_rates.len(), 4, "{shadowed}");

    // Imported again: nothing new.
    let (status, again) = deployment
        .api_as(0, &bob, "POST", "/price-proposal-imports", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["created"], json!([]));
    assert_eq!(again["skipped"].as_array().map(Vec::len), Some(4));

    // Ada approves the built-in list's proposal, and her own entry's.
    let (status, approved) = decide(
        &deployment,
        0,
        &ada,
        &built_in,
        "approve",
        json!({"version": built_in["version"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["price_version"]["set_by_kind"], "source");
    assert_eq!(
        approved["price_version"]["source"]["kind"],
        "gateway_catalog"
    );
    let (status, approved) = decide(
        &deployment,
        1,
        &ada,
        &house,
        "approve",
        json!({"version": house["version"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(
        approved["price_version"]["approved_by"],
        approved["price_version"]["set_by"]
    );
    applied_at(
        &deployment,
        1,
        routes[1],
        approved["price_version"]["id"].as_i64().expect("an id"),
        Duration::from_secs(5),
    )
    .await;
}
