//! Restarting the companion service one instance at a time, and then stopping each copy of the
//! policy service in turn, under steady traffic, refuses no request (crates/companion/README.md,
//! "Restarting and upgrading").
//!
//! The test sends model requests and model list requests with an API key from several clients
//! at once for the whole run, and checks afterwards that every one was answered, that each was
//! checked exactly once (one gateway audit record each, so the check relay never had an instance
//! answer a check twice), that every chat was charged once, and that the cost agentgateway
//! counted at the same example prices equals the cost charged, so the relay's own requests
//! reached neither side.
//!
//! With Keycloak it also lists and calls tools through the MCP demo's gateway, which has the same
//! relay, and checks that those are answered and checked once too.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::json;

use crate::mcp_client::McpClient;
use crate::slow_writes::Watch;
use crate::{
    API_KEY_TEAM, COMPANIONS, Credential, EXAMPLE_API_KEY, Stack, client, made_up_api_key,
    provider, provider::IdentityProvider, write_config,
};

/// Clients sending requests at the same time.
const CLIENTS: usize = 4;

/// How long to wait after an instance is healthy before the next is stopped: agentgateway's
/// check relay sends checks to an instance again once the 2 seconds it leaves out an instance
/// whose connection failed have passed (see "Restarting and upgrading").
const BACK_IN_ROTATION: Duration = Duration::from_secs(10);

/// The MCP demo's gateway, and an API key that may use tools there.
struct Tools {
    gateway: String,
    key: String,
}

/// A tool of the demo's memory server that only reads.
const TOOL: &str = "demo-memory_read_graph";

/// Steady traffic through the gateways until stopped.
struct Traffic {
    running: Arc<AtomicBool>,
    clients: Vec<tokio::task::JoinHandle<Outcome>>,
}

/// What one client saw.
#[derive(Default)]
struct Outcome {
    chats: u64,
    lists: u64,
    tool_lists: u64,
    tool_calls: u64,
    refused: Vec<String>,
}

impl Traffic {
    /// Model requests through `gateway`, and tool lists and calls through `tools`, the MCP
    /// gateway, if there is one.
    fn start(gateway: &str, key: &str, tools: Option<Tools>) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let mut clients: Vec<_> = (0..CLIENTS)
            .map(|client_index| {
                let running = running.clone();
                let gateway = gateway.to_owned();
                let key = key.to_owned();
                tokio::spawn(async move {
                    let client = client();
                    let mut outcome = Outcome::default();
                    let mut turn = client_index;
                    while running.load(Ordering::Relaxed) {
                        let chat = turn % 2 == 0;
                        turn += 1;
                        let request = if chat {
                            client
                                .post(format!("http://{gateway}/v1/chat/completions"))
                                .json(&json!({
                                    "model": "general-chat",
                                    "messages": [{"role": "user", "content": "Hello"}],
                                }))
                        } else {
                            client.get(format!("http://{gateway}/v1/models"))
                        };
                        let response = Credential::Key(&key).add_to(request).send().await;
                        match response {
                            Ok(response) if response.status() == StatusCode::OK => {
                                // Answered only once the whole body arrived, as a client
                                // reads it.
                                match response.bytes().await {
                                    Ok(_) if chat => outcome.chats += 1,
                                    Ok(_) => outcome.lists += 1,
                                    Err(error) => outcome
                                        .refused
                                        .push(format!("{} body lost: {error}", now())),
                                }
                            }
                            Ok(response) => {
                                let status = response.status();
                                let body = response.text().await.unwrap_or_default();
                                outcome.refused.push(format!("{} {status}: {body}", now()));
                            }
                            Err(error) => outcome.refused.push(format!("{} {error}", now())),
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    outcome
                })
            })
            .collect();
        if let Some(tools) = tools {
            clients.push(tokio::spawn(use_tools(tools, running.clone())));
        }
        Self { running, clients }
    }

    async fn stop(self) -> Outcome {
        self.running.store(false, Ordering::Relaxed);
        let mut total = Outcome::default();
        for client in self.clients {
            let outcome = client.await.expect("client");
            total.chats += outcome.chats;
            total.lists += outcome.lists;
            total.tool_lists += outcome.tool_lists;
            total.tool_calls += outcome.tool_calls;
            total.refused.extend(outcome.refused);
        }
        total
    }
}

/// Lists the tools of the MCP gateway and calls one, over and over, until `running` is false.
async fn use_tools(Tools { gateway, key }: Tools, running: Arc<AtomicBool>) -> Outcome {
    let mut tools = McpClient::at(client(), format!("http://{gateway}/mcp"), None);
    tools.api_key = Some(key);
    let mut outcome = Outcome::default();
    while running.load(Ordering::Relaxed) {
        let list = tools.list_tools().await;
        let listed = list.message.as_ref().is_some_and(|message| {
            message["result"]["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == TOOL))
        });
        if list.status == StatusCode::OK && listed {
            outcome.tool_lists += 1;
        } else {
            outcome.refused.push(format!(
                "{} tool list {}: {}",
                now(),
                list.status,
                list.body
            ));
        }
        let call = tools.call_tool(TOOL, json!({})).await;
        let answered = call.message.as_ref().is_some_and(|message| {
            message["result"].is_object() && message["result"]["isError"] != true
        });
        if call.status == StatusCode::OK && answered {
            outcome.tool_calls += 1;
        } else {
            outcome.refused.push(format!(
                "{} tool call {}: {}",
                now(),
                call.status,
                call.body
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    outcome
}

/// The time of day, in UTC, as the services' logs write it, to match a refusal with them.
pub fn now() -> String {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970");
    let seconds = since_epoch.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        since_epoch.subsec_millis()
    )
}

/// Says what the test is doing, with the time, in its output.
fn step(what: &str) {
    eprintln!("{} {what}", now());
}

/// Starts the MCP demo's gateway and its memory server beside the stack, and has an admin create
/// an API key that may use tools. None with the Navikt provider, whose stack has no MCP demo.
async fn start_tools(stack: &Stack) -> Option<Tools> {
    if provider::use_navikt() {
        return None;
    }
    stack.compose_ok(&[
        "up",
        "--wait",
        "--wait-timeout",
        "600",
        "agentgateway-mcp",
        "memory-mcp",
    ]);
    let admin = IdentityProvider::discover(stack)
        .await
        .admin_token("erin")
        .await;
    let created = client()
        .post(format!(
            "http://{}/api/v1/keys",
            stack.published("agentgateway", "9200")
        ))
        .bearer_auth(admin)
        .json(&json!({"name": "rolling-tools", "team": API_KEY_TEAM, "tool_access": true}))
        .send()
        .await
        .expect("the admin API");
    assert_eq!(created.status(), StatusCode::CREATED);
    let created: serde_json::Value = created.json().await.expect("JSON");
    Some(Tools {
        gateway: stack.published("agentgateway-mcp", "3000"),
        key: created["secret"].as_str().expect("the secret").to_owned(),
    })
}

/// Starts the stack with a made-up API key in the team `support`, which has no budget, and
/// returns the gateway's address and the key.
fn start(stack: &mut Stack) -> (String, String) {
    let example = provider::gateway_config();
    let (key, digest) = made_up_api_key();
    assert!(example.contains(EXAMPLE_API_KEY), "the placeholder API key");
    let configured = example.replacen(
        EXAMPLE_API_KEY,
        &format!(
            "keyHash: sha256:{digest}\n        metadata:\n          name: rolling\n          \
             team: {API_KEY_TEAM}"
        ),
        1,
    );
    stack.gateway_config = Some(write_config(&stack.project, "gateway", &configured));
    stack.build_and_pull();
    stack.up();
    (stack.published("agentgateway", "3000"), key)
}

/// Waits until `instance` is healthy, and then until the check relay uses it again.
async fn wait_until_serving(stack: &Stack, instance: &str) {
    stack.compose_ok(&[
        "up",
        "--wait",
        "--wait-timeout",
        "180",
        "--no-recreate",
        "--no-deps",
        instance,
    ]);
    tokio::time::sleep(BACK_IN_ROTATION).await;
}

/// The value of `metric` (with its labels) in `metrics`, or 0 when it is absent.
fn sample(metrics: &str, metric: &str) -> f64 {
    metrics
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{metric} ")))
        .map_or(0.0, |value| value.parse().expect("a number"))
}

/// The cost agentgateway counted, in dollars, over all its series.
fn gateway_cost(stack: &Stack) -> f64 {
    let metrics = stack.compose_ok(&[
        "exec",
        "-T",
        "agentgateway",
        "/probe/busybox",
        "wget",
        "-q",
        "-O",
        "-",
        "http://127.0.0.1:15020/metrics",
    ]);
    metrics
        .lines()
        .filter(|line| line.starts_with("agentgateway_gen_ai_client_cost_usd_total"))
        .filter_map(|line| line.rsplit_once(' '))
        .map(|(_, value)| value.parse::<f64>().expect("a number"))
        .sum()
}

/// Checks what the traffic and the database show after a roll (see the top of this file).
async fn assert_nothing_refused_and_everything_counted_once(stack: &Stack, outcome: &Outcome) {
    if !outcome.refused.is_empty() {
        // A failed test prints only the end of each log, which may leave these lines out.
        let log = stack.compose_ok(&["logs", "--no-color", "agentgateway"]);
        for line in log
            .lines()
            .filter(|line| !line.contains("\"http.status\":200"))
        {
            eprintln!("{line}");
        }
        if outcome.refused.iter().any(|line| line.contains("tool ")) {
            eprintln!(
                "{}",
                stack.compose_ok(&["logs", "--no-color", "--tail", "200", "agentgateway-mcp"])
            );
        }
    }
    assert!(
        outcome.refused.is_empty(),
        "{} requests were refused, of {} answered: {:?}",
        outcome.refused.len(),
        outcome.chats + outcome.lists + outcome.tool_lists + outcome.tool_calls,
        &outcome.refused[..outcome.refused.len().min(10)]
    );
    assert!(
        outcome.chats > 50 && outcome.lists > 50,
        "too little traffic to show anything: {} chats, {} model lists",
        outcome.chats,
        outcome.lists
    );
    // One gateway check, so one gateway audit record, for each request.
    let requests = outcome.chats + outcome.lists;
    let checked = stack.sql("SELECT count(*) FROM audit_log WHERE point = 'gateway'");
    assert_eq!(
        checked.trim(),
        requests.to_string(),
        "gateway audit records"
    );
    // Every chat charged once, as its usage report arrives.
    crate::prices::sql_until(
        stack,
        "SELECT count(*) FROM charges",
        &outcome.chats.to_string(),
    )
    .await;
    // The relay's requests reached no usage report: the companion service received none without
    // a request id (every request here was allowed, so it had one).
    let metrics = stack.companion_metrics();
    assert_eq!(
        sample(
            &metrics,
            "companion_cost_report_records_total{outcome=\"without_id\"}"
        ),
        0.0,
        "{metrics}"
    );
    // And agentgateway's own cost metric, from its catalog's copy of the example prices, counted
    // exactly what was charged.
    let charged: f64 = stack
        .sql("SELECT coalesce(sum(cost_nanos), 0) FROM charges")
        .trim()
        .parse::<f64>()
        .expect("a number")
        / 1e9;
    let counted = gateway_cost(stack);
    assert!(
        (charged - counted).abs() < 1e-9,
        "charged {charged} dollars, agentgateway counted {counted}"
    );
    // Both instances answered the model gateway's checks after the roll. MCP checks are left out,
    // so that they cannot hide a model relay that stopped using an instance.
    for instance in COMPANIONS {
        let metrics = stack.companion_metrics_of(instance);
        let answered: f64 = metrics
            .lines()
            .filter(|line| line.starts_with("companion_checks_total{"))
            .filter(|line| !line.contains("point=\"mcp\""))
            .filter_map(|line| line.rsplit_once(' '))
            .map(|(_, value)| value.parse::<f64>().expect("a number"))
            .sum();
        assert!(answered > 0.0, "{instance} answered no check");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn a_rolling_restart_refuses_no_request() {
    crate::assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("restart");
    let (gateway, key) = start(&mut stack);
    let _watch = Watch::start(&stack);
    let tools = start_tools(&stack).await;
    let with_tools = tools.is_some();
    let traffic = Traffic::start(&gateway, &key, tools);
    tokio::time::sleep(Duration::from_secs(5)).await;
    for instance in COMPANIONS {
        step(&format!("restarting {instance}"));
        stack.compose_ok(&["restart", instance]);
        wait_until_serving(&stack, instance).await;
        step(&format!("{instance} serves again"));
    }
    for copy in ["cedar-pdp-1", "cedar-pdp-2"] {
        step(&format!("stopping {copy}"));
        crate::docker(&["stop", &format!("{}-{copy}", stack.project)]);
        tokio::time::sleep(Duration::from_secs(5)).await;
        wait_until_serving(&stack, "cedar-pdp").await;
        step(&format!("{copy} serves again"));
    }
    let outcome = traffic.stop().await;
    assert_nothing_refused_and_everything_counted_once(&stack, &outcome).await;
    if with_tools {
        assert_tools_were_used_and_checked_once(&stack, &outcome);
    }
}

/// Each tool list was checked once as a request and once as an answer, and each tool call once,
/// so the check relay never had an instance answer a check twice.
fn assert_tools_were_used_and_checked_once(stack: &Stack, outcome: &Outcome) {
    assert!(
        outcome.tool_lists > 20 && outcome.tool_calls > 20,
        "too little traffic to show anything: {} tool lists, {} tool calls",
        outcome.tool_lists,
        outcome.tool_calls
    );
    // Records of the handshakes agentgateway makes name no tool.
    for (of, answered) in [
        (
            "point = 'mcp' AND action = 'tools/list'",
            outcome.tool_lists,
        ),
        ("point = 'mcp_list'", outcome.tool_lists),
        ("point = 'mcp' AND tool IS NOT NULL", outcome.tool_calls),
    ] {
        let checked = stack.sql(&format!("SELECT count(*) FROM audit_log WHERE {of}"));
        assert_eq!(checked.trim(), answered.to_string(), "audit records: {of}");
    }
}
