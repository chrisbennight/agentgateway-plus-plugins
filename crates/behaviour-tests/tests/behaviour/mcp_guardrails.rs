//! agentgateway's MCP policy hook (`mcpGuardrails` with a `remote` processor), which the plan
//! uses to have Cedar decide every tool call and filter every tool list. The policy service is
//! a fake `ExtMcp` gRPC service in the test process.

use std::time::{Duration, Instant};

use behaviour_tests::UNREACHABLE_FROM_GATEWAY;
use behaviour_tests::ext_mcp::{ExtMcpServer, RequestVerdict, ResponseVerdict};
use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::{DEFAULT_AUDIENCE, TokenIssuer};
use behaviour_tests::mcp_server::McpServer;
use serde_json::{Value, json};

use crate::mcp_client::{McpClient, PROTOCOL_VERSION, mcp_route, mcp_sign_in};
use crate::support::config_with_routes;

/// A route policy with one remote processor at `host`, run on the methods and phases in
/// `methods`, with `extra` processor settings.
fn hook(host: &str, methods: Value, extra: Value) -> Value {
    let mut processor = json!({"kind": "remote", "host": host, "methods": methods});
    if let (Some(processor), Some(extra)) = (processor.as_object_mut(), extra.as_object()) {
        processor.extend(extra.clone());
    }
    json!({"mcpGuardrails": {"processors": [processor]}})
}

/// The request hook runs before every tool call, with the tool name as the server knows it
/// (without the prefix), the one server it goes to, the arguments, and the values of the
/// processor's `metadata` expressions, such as the caller's subject. A refusal reaches the caller
/// as a tool result with `isError: true` and the reason as its text, not as a JSON-RPC error,
/// and the server is not called. The hook can also replace the arguments, or set headers on the
/// request sent to the server.
#[tokio::test(flavor = "multi_thread")]
async fn the_hook_sees_every_tool_call_and_can_refuse_or_change_it() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let alpha = McpServer::start("alpha", &["search", "other"])
        .await
        .expect("start alpha");
    let beta = McpServer::start("beta", &["fetch"])
        .await
        .expect("start beta");
    let policy = ExtMcpServer::start().await.expect("start policy service");
    policy.answer_requests_with(|call| match call.params()["name"].as_str() {
        Some("search") => RequestVerdict::Deny("search is not allowed".to_owned()),
        Some("fetch") => RequestVerdict::Mutate(json!({
            "name": "fetch",
            "arguments": {"url": "https://rewritten.example.test"},
        })),
        _ => RequestVerdict::PassWithHeaders(vec![(
            "x-policy-decision".to_owned(),
            "allowed".to_owned(),
        )]),
    });
    let mut policies = hook(
        &policy.address_from_gateway(),
        json!({"tools/call": "request"}),
        json!({"metadata": {"subject": "jwt.sub"}}),
    );
    policies["mcpAuthentication"] = mcp_sign_in(&issuer, DEFAULT_AUDIENCE, json!({}));
    let gateway = Gateway::start(config_with_routes(json!([mcp_route(
        &[&alpha, &beta],
        Value::Null,
        policies
    )])))
    .await
    .expect("start gateway");
    let token = issuer.access_token("alice").expect("mint token");
    let mut client = McpClient::connect(&gateway, Some(&token)).await;

    let refused = client
        .call_tool("alpha_search", json!({"query": "secrets"}))
        .await;
    assert_eq!(refused.result()["isError"], true);
    assert_eq!(refused.content_text(), "search is not allowed");
    let checks = policy.requests();
    assert_eq!(checks.len(), 1, "only the call is checked: {checks:?}");
    assert_eq!(checks[0].method, "tools/call");
    assert_eq!(checks[0].service_names, ["alpha"]);
    assert_eq!(
        checks[0].params(),
        json!({"name": "search", "arguments": {"query": "secrets"}})
    );

    let allowed = client.call_tool("alpha_other", json!({})).await;
    assert_eq!(allowed.tool_text(), alpha.result_text("other"));
    let changed = client
        .call_tool(
            "beta_fetch",
            json!({"url": "https://original.example.test"}),
        )
        .await;
    assert_eq!(changed.tool_text(), beta.result_text("fetch"));

    assert_eq!(alpha.tool_calls(), [("other".to_owned(), json!({}))]);
    let other_call = alpha.requests_for("tools/call").pop().expect("a call");
    assert_eq!(other_call.header("x-policy-decision"), Some("allowed"));
    let checks = policy.requests();
    let servers: Vec<_> = checks
        .iter()
        .map(|check| check.service_names.clone())
        .collect();
    assert_eq!(servers, [["alpha"], ["alpha"], ["beta"]]);
    for check in &checks {
        assert_eq!(check.metadata(), json!({"subject": "alice"}));
        assert_eq!(check.header("mcp-protocol-version"), Some(PROTOCOL_VERSION));
        // No header at all may carry the token; not assert_eq!, so a failure does not print it.
        assert!(
            check
                .headers
                .iter()
                .all(|header| !String::from_utf8_lossy(&header.value).contains(&token)),
            "the hook received the caller's token"
        );
    }
    assert_eq!(
        beta.tool_calls(),
        [(
            "fetch".to_owned(),
            json!({"url": "https://rewritten.example.test"})
        )]
    );
}

/// The hook takes calls and tool lists larger than the 4 MiB that a gRPC service accepts unless told
/// otherwise, so the gateway's own limits decide how large they can be.
#[tokio::test(flavor = "multi_thread")]
async fn the_hook_takes_calls_and_lists_over_4_mib() {
    let large = "x".repeat(5 * 1024 * 1024);
    let server = McpServer::start("alpha", &["search"])
        .await
        .expect("start alpha");
    let policy = ExtMcpServer::start().await.expect("start policy service");
    let mut config = config_with_routes(json!([mcp_route(
        &[&server],
        Value::Null,
        hook(
            &policy.address_from_gateway(),
            json!({"tools/call": "request", "tools/list": "response"}),
            json!({}),
        )
    )]));
    config["frontendPolicies"]["http"]["maxBufferSize"] = json!(16 * 1024 * 1024);
    let gateway = Gateway::start(config).await.expect("start gateway");
    let mut client = McpClient::connect(&gateway, None).await;

    let arguments = json!({"attachment": large});
    let answer = client.call_tool("search", arguments.clone()).await;
    assert_eq!(answer.tool_text(), server.result_text("search"));
    let (_, received) = server.tool_calls().pop().expect("a call");
    assert!(received == arguments, "the call arrived changed");

    server.set_tools(vec![json!({
        "name": "search", "description": large, "inputSchema": {"type": "object"}
    })]);
    assert_eq!(client.list_tools().await.tool_names(), ["search"]);
    let seen = policy.responses().pop().expect("a list");
    assert_eq!(seen.result()["tools"][0]["description"], large.as_str());
}

/// The response hook on `tools/list` runs once on the combined list, with prefixed names and
/// every server in `service_names`, and the list it returns is what the client sees. Hiding a
/// tool from the list does not stop calls to it: a client that knows the name can still call it
/// unless the request hook refuses the call.
#[tokio::test(flavor = "multi_thread")]
async fn the_hook_can_filter_the_tool_list_but_hidden_tools_stay_callable() {
    let alpha = McpServer::start("alpha", &["search"])
        .await
        .expect("start alpha");
    let beta = McpServer::start("beta", &["fetch"])
        .await
        .expect("start beta");
    let policy = ExtMcpServer::start().await.expect("start policy service");
    policy.answer_responses_with(|list| {
        let mut result = list.result();
        if let Some(tools) = result["tools"].as_array_mut() {
            tools.retain(|tool| tool["name"] != "beta_fetch");
        }
        ResponseVerdict::Mutate(result)
    });
    let policies = hook(
        &policy.address_from_gateway(),
        json!({"tools/list": "response"}),
        Value::Null,
    );
    let gateway = Gateway::start(config_with_routes(json!([mcp_route(
        &[&alpha, &beta],
        Value::Null,
        policies
    )])))
    .await
    .expect("start gateway");
    let mut client = McpClient::connect(&gateway, None).await;

    assert_eq!(client.list_tools().await.tool_names(), ["alpha_search"]);
    let lists = policy.responses();
    assert_eq!(lists.len(), 1, "{lists:?}");
    assert_eq!(lists[0].method, "tools/list");
    let mut servers = lists[0].service_names.clone();
    servers.sort();
    assert_eq!(servers, ["alpha", "beta"]);
    let mut seen: Vec<String> = lists[0].result()["tools"]
        .as_array()
        .expect("a tool list")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect();
    seen.sort();
    assert_eq!(seen, ["alpha_search", "beta_fetch"]);

    let hidden = client.call_tool("beta_fetch", json!({})).await;
    assert_eq!(hidden.tool_text(), beta.result_text("fetch"));
}

/// When the policy service cannot answer, the default failure mode (`failClosed`) refuses a tool
/// call with the JSON-RPC error -32603 `guardrail check failed` and calls no server: for an
/// unreachable service, a gRPC error, and an answer slower than the processor's `requestTimeout`
/// (300 ms here; agentgateway's own default is 10 seconds). A failing tool-list hook, which runs
/// on the servers' answers, gets the client the same error instead of the list. A two-second
/// answer without that setting is waited for. With `failureMode: failOpen` an unreachable
/// service lets the call through.
#[tokio::test(flavor = "multi_thread")]
async fn an_unavailable_hook_refuses_calls_unless_set_to_fail_open() {
    let alpha = McpServer::start("alpha", &["search"])
        .await
        .expect("start alpha");
    let failing = ExtMcpServer::start().await.expect("start policy service");
    failing.answer_requests_with(|_| RequestVerdict::Fail);
    let slow = ExtMcpServer::start().await.expect("start policy service");
    slow.set_delay(Duration::from_secs(2));
    let both_phases = json!({"tools/call": "request", "tools/list": "response"});
    let call_only = json!({"tools/call": "request"});
    let short_timeout = json!({"policies": {"http": {"requestTimeout": "300ms"}}});
    let refusing = [
        (
            "unreachable",
            hook(UNREACHABLE_FROM_GATEWAY, both_phases.clone(), Value::Null),
        ),
        (
            "failing",
            hook(
                &failing.address_from_gateway(),
                call_only.clone(),
                Value::Null,
            ),
        ),
        (
            "too slow",
            hook(
                &slow.address_from_gateway(),
                call_only.clone(),
                short_timeout,
            ),
        ),
    ];
    for (what, policies) in refusing {
        let gateway = Gateway::start(config_with_routes(json!([mcp_route(
            &[&alpha],
            Value::Null,
            policies
        )])))
        .await
        .expect("start gateway");
        let mut client = McpClient::connect(&gateway, None).await;
        let started = Instant::now();
        let answer = client.call_tool("search", json!({})).await;
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "{what}: took {:?}",
            started.elapsed()
        );
        assert_eq!(
            answer.error(),
            &json!({"code": -32603, "message": "guardrail check failed"}),
            "{what}"
        );
        match what {
            "unreachable" => {
                let list = client.list_tools().await;
                assert_eq!(
                    list.error(),
                    &json!({"code": -32603, "message": "guardrail check failed"}),
                    "tool list"
                );
            }
            // The call reached the service, so the refusal came from its error or its delay.
            "failing" => assert_eq!(failing.requests().len(), 1, "{what}"),
            _ => {
                assert_eq!(slow.requests().len(), 1, "{what}");
                assert!(started.elapsed() >= Duration::from_millis(300), "{what}");
            }
        }
    }
    assert!(
        alpha.tool_calls().is_empty(),
        "a refused call reached the server"
    );

    let passing = [
        (
            "unreachable, fail open",
            hook(
                UNREACHABLE_FROM_GATEWAY,
                call_only.clone(),
                json!({"failureMode": "failOpen"}),
            ),
        ),
        (
            "slow",
            hook(&slow.address_from_gateway(), call_only, Value::Null),
        ),
    ];
    for (what, policies) in passing {
        let gateway = Gateway::start(config_with_routes(json!([mcp_route(
            &[&alpha],
            Value::Null,
            policies
        )])))
        .await
        .expect("start gateway");
        let mut client = McpClient::connect(&gateway, None).await;
        let started = Instant::now();
        let answer = client.call_tool("search", json!({})).await;
        assert_eq!(answer.tool_text(), alpha.result_text("search"), "{what}");
        if what == "slow" {
            assert_eq!(slow.requests().len(), 2, "{what}");
            assert!(started.elapsed() >= Duration::from_secs(2), "{what}");
        }
    }
    assert_eq!(alpha.tool_calls().len(), 2);
}
