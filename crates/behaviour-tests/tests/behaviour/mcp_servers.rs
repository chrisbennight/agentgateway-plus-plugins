//! agentgateway's MCP features that the plan for MCP tool calls relies on: serving several MCP
//! servers behind one endpoint, sessions, credentials for each server, and what the gateway
//! records about each call.
//!
//! Every server is a fake MCP server in the test process, reached over Streamable HTTP.

use base64ct::{Base64, Base64UrlUnpadded, Encoding};
use behaviour_tests::address_from_gateway;
use behaviour_tests::gateway::Gateway;
use behaviour_tests::issuer::{DEFAULT_AUDIENCE, TokenIssuer};
use behaviour_tests::mcp_server::{McpServer, SESSION_HEADER};
use behaviour_tests::otlp::{OtlpLogsReceiver, string_attribute};
use behaviour_tests::recording::RecordedRequest;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::mcp_client::{McpClient, mcp_route, mcp_sign_in};
use crate::report_support::wait_for_otlp_records;
use crate::support::config_with_routes;
use crate::token_exchange::{CALLER_TOKEN_EXPRESSION, token_exchange_policy};

/// A 256-bit session key written as 64 hexadecimal digits, as `config.session.key` expects.
/// It only protects session ids inside one test.
const TEST_SESSION_KEY: &str = "5e55105e55105e55105e55105e55105e55105e55105e55105e55105e55105e55";

/// Decodes a session id the gateway handed out without a session key: a JSON object in base64url
/// without padding.
fn decode_session(id: &str) -> Option<Value> {
    let bytes = Base64UrlUnpadded::decode_vec(id).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Writes `state` as a session id in the form the gateway uses without a session key.
fn encode_session(state: &Value) -> String {
    Base64UrlUnpadded::encode_string(state.to_string().as_bytes())
}

/// Several MCP servers behind one endpoint: with more than one server, the default prefix mode
/// puts the server's name and `_` before each tool name, so two servers can offer a tool with the
/// same name. A call to a prefixed name reaches only that server, which sees its own tool name. A
/// name without a known prefix is refused without reaching any server. With one server, names are
/// listed as the server gives them.
#[tokio::test(flavor = "multi_thread")]
async fn servers_behind_one_endpoint_get_tool_names_prefixed_with_the_server_name() {
    let alpha = McpServer::start("alpha", &["search", "shared"])
        .await
        .expect("start alpha");
    let beta = McpServer::start("beta", &["fetch", "shared"])
        .await
        .expect("start beta");
    let solo = McpServer::start("solo", &["search"])
        .await
        .expect("start solo");
    let both = Gateway::start(config_with_routes(json!([mcp_route(
        &[&alpha, &beta],
        Value::Null,
        Value::Null
    )])))
    .await
    .expect("start gateway with two servers");
    let single = Gateway::start(config_with_routes(json!([mcp_route(
        &[&solo],
        Value::Null,
        Value::Null
    )])))
    .await
    .expect("start gateway with one server");

    let mut client = McpClient::connect(&both, None).await;
    assert_eq!(
        client.list_tools().await.tool_names(),
        ["alpha_search", "alpha_shared", "beta_fetch", "beta_shared"]
    );
    for (name, server) in [("alpha_shared", &alpha), ("beta_shared", &beta)] {
        let answer = client.call_tool(name, json!({"n": 1})).await;
        assert_eq!(answer.tool_text(), server.result_text("shared"), "{name}");
    }
    assert_eq!(alpha.tool_calls(), [("shared".to_owned(), json!({"n": 1}))]);
    assert_eq!(beta.tool_calls(), [("shared".to_owned(), json!({"n": 1}))]);

    for name in ["shared", "gamma_shared"] {
        let answer = client.call_tool(name, json!({})).await;
        assert_eq!(answer.error()["code"], -32603, "{name}");
    }
    assert_eq!(alpha.tool_calls().len(), 1, "alpha was called again");
    assert_eq!(beta.tool_calls().len(), 1, "beta was called again");

    let mut client = McpClient::connect(&single, None).await;
    assert_eq!(client.list_tools().await.tool_names(), ["search"]);
    assert_eq!(
        client.call_tool("search", json!({})).await.tool_text(),
        solo.result_text("search")
    );
}

/// Sessions without a session key. The gateway hands out one session id for all its servers,
/// and a request without it is refused. The id is the servers' own session ids, encoded in
/// base64 but not encrypted or signed, so a client can read them and can make up an id that the
/// gateway accepts and passes on to a server. `DELETE` is passed on to each server with its own
/// session id, but the gateway still accepts the same id afterwards and sends it on to the
/// servers.
#[tokio::test(flavor = "multi_thread")]
async fn session_ids_without_a_session_key_are_readable_and_can_be_made_up() {
    let alpha = McpServer::start("alpha", &["search"])
        .await
        .expect("start alpha");
    let beta = McpServer::start("beta", &["fetch"])
        .await
        .expect("start beta");
    let gateway = Gateway::start(config_with_routes(json!([mcp_route(
        &[&alpha, &beta],
        Value::Null,
        Value::Null
    )])))
    .await
    .expect("start gateway");

    let mut client = McpClient::connect(&gateway, None).await;
    let session = client.session.clone().expect("a session id");
    let decoded = decode_session(&session).expect("the session id is readable base64 JSON");
    let text = decoded.to_string();
    assert!(
        text.contains("alpha-session-1") && text.contains("beta-session-1"),
        "the session id should carry both servers' session ids: {decoded}"
    );

    let mut without = McpClient::new(&gateway, None);
    let answer = without.call_tool("alpha_search", json!({})).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.body);

    // A made-up id naming a server session the gateway never created.
    let made_up = json!({"t": "mcp", "s": [
        {"t": "alpha", "s": "made-up-session"},
        {"t": "beta", "s": "made-up-beta-session"},
    ]});
    let mut forger = McpClient::new(&gateway, None);
    forger.session = Some(encode_session(&made_up));
    let answer = forger.call_tool("alpha_search", json!({})).await;
    assert_eq!(answer.tool_text(), alpha.result_text("search"));
    let forged_call = alpha.requests_for("tools/call").pop().expect("a call");
    assert_eq!(forged_call.header(SESSION_HEADER), Some("made-up-session"));

    assert_eq!(client.delete().await, StatusCode::ACCEPTED);
    for (server, own_session) in [(&alpha, "alpha-session-1"), (&beta, "beta-session-1")] {
        let deletes: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "DELETE")
            .collect();
        assert_eq!(
            deletes.len(),
            1,
            "{} should be told the session ended",
            server.name()
        );
        assert_eq!(deletes[0].header(SESSION_HEADER), Some(own_session));
    }
    let answer = client.call_tool("alpha_search", json!({})).await;
    assert_eq!(answer.tool_text(), alpha.result_text("search"));
    let after_delete = alpha.requests_for("tools/call").pop().expect("a call");
    assert_eq!(after_delete.header(SESSION_HEADER), Some("alpha-session-1"));
}

/// With `config.session.key` set, session ids do not reveal the servers' session ids, and a
/// made-up id, or the real id with one byte changed, is refused with 404 before any server is
/// called.
#[tokio::test(flavor = "multi_thread")]
async fn session_ids_with_a_session_key_are_opaque_and_cannot_be_made_up() {
    let alpha = McpServer::start("alpha", &["search"])
        .await
        .expect("start alpha");
    let mut config = config_with_routes(json!([mcp_route(&[&alpha], Value::Null, Value::Null)]));
    config["config"] = json!({"session": {"key": TEST_SESSION_KEY}});
    let gateway = Gateway::start(config).await.expect("start gateway");

    let mut client = McpClient::connect(&gateway, None).await;
    let session = client.session.clone().expect("a session id");
    // Encrypted ids are standard base64; neither the id nor its decoded bytes may name the
    // server session.
    let bytes = Base64::decode_vec(&session).expect("the id is base64");
    assert!(
        !session.contains("alpha-session")
            && !bytes
                .windows(b"alpha-session".len())
                .any(|window| window == b"alpha-session"),
        "the id reveals the server session"
    );
    assert_eq!(
        client.call_tool("search", json!({})).await.tool_text(),
        alpha.result_text("search")
    );

    let made_up = json!({"t": "mcp", "s": [{"t": "alpha", "s": "alpha-session-1"}]});
    let mut forger = McpClient::new(&gateway, None);
    forger.session = Some(encode_session(&made_up));
    let answer = forger.call_tool("search", json!({})).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.body);

    // The real id with one byte of its encrypted form changed.
    let mut altered = Base64::decode_vec(&session).expect("the id is base64");
    let last = altered.len() - 1;
    altered[last] ^= 1;
    forger.session = Some(Base64::encode_string(&altered));
    let answer = forger.call_tool("search", json!({})).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.body);
    assert_eq!(
        alpha.tool_calls().len(),
        1,
        "a made-up or altered session reached alpha"
    );
}

/// Credentials for each server. A server with `backendAuth.key` receives that key on every
/// request, and one with token exchange receives a token the issuer minted for its audience; the
/// caller's own token reaches neither.
///
/// A session is not bound to the caller who started it: another signed-in caller who presents
/// the session id is served on it, and their call reaches the server within the first caller's
/// server session, though with a token exchanged from their own token.
#[tokio::test(flavor = "multi_thread")]
async fn each_server_gets_its_own_credential_and_sessions_are_not_bound_to_the_caller() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let alpha = McpServer::start("alpha", &["search"])
        .await
        .expect("start alpha");
    let beta = McpServer::start("beta", &["fetch"])
        .await
        .expect("start beta");
    let mut route = mcp_route(
        &[&alpha, &beta],
        Value::Null,
        json!({"mcpAuthentication": mcp_sign_in(&issuer, DEFAULT_AUDIENCE, json!({}))}),
    );
    route["backends"][0]["mcp"]["targets"][0]["policies"] =
        json!({"backendAuth": {"key": "alpha-static-key"}});
    route["backends"][0]["mcp"]["targets"][1]["policies"] =
        token_exchange_policy(&issuer, CALLER_TOKEN_EXPRESSION, "beta-audience");
    let mut config = config_with_routes(json!([route]));
    config["config"] = json!({"session": {"key": TEST_SESSION_KEY}});
    let gateway = Gateway::start(config).await.expect("start gateway");

    let alice = issuer.access_token("alice").expect("mint token");
    let bob = issuer.access_token("bob").expect("mint token");
    let mut client = McpClient::connect(&gateway, Some(&alice)).await;
    assert_eq!(
        client
            .call_tool("alpha_search", json!({}))
            .await
            .tool_text(),
        alpha.result_text("search")
    );
    assert_eq!(
        client.call_tool("beta_fetch", json!({})).await.tool_text(),
        beta.result_text("fetch")
    );

    // Every request carries exactly one credential: its server's own.
    let only = |request: &RecordedRequest, expected: &str| {
        let values: Vec<_> = request.headers.get_all("authorization").iter().collect();
        values.len() == 1 && values[0].to_str().ok() == Some(expected)
    };
    for request in alpha.requests() {
        assert!(
            only(&request, "Bearer alpha-static-key"),
            "alpha did not receive exactly its key"
        );
    }
    let exchanges = issuer.exchanges();
    let alice_exchange = exchanges
        .iter()
        .find(|exchange| exchange.subject_token.as_deref() == Some(alice.as_str()))
        .expect("alice's token was exchanged");
    assert_eq!(alice_exchange.audiences, ["beta-audience"]);
    let alice_beta_token = format!(
        "Bearer {}",
        alice_exchange.issued_token.as_deref().expect("a token")
    );
    for request in beta.requests() {
        // Compared without assert_eq!, so a failure does not print tokens.
        assert!(
            only(&request, &alice_beta_token),
            "beta did not receive exactly alice's exchanged token on {} {:?}",
            request.method,
            request.json().map(|body| body["method"].clone())
        );
    }
    for server in [&alpha, &beta] {
        for request in server.requests() {
            for value in request.headers.values() {
                assert!(
                    !String::from_utf8_lossy(value.as_bytes()).contains(&alice),
                    "the caller's token reached {}",
                    server.name()
                );
            }
        }
    }

    let mut intruder = McpClient::new(&gateway, Some(&bob));
    intruder.session = client.session.clone();
    assert_eq!(
        intruder
            .call_tool("beta_fetch", json!({}))
            .await
            .tool_text(),
        beta.result_text("fetch")
    );
    let bob_call = beta.requests_for("tools/call").pop().expect("a call");
    assert_eq!(bob_call.header(SESSION_HEADER), Some("beta-session-1"));
    let bob_exchange = issuer
        .exchanges()
        .into_iter()
        .find(|exchange| exchange.subject_token.as_deref() == Some(bob.as_str()))
        .expect("bob's token was exchanged");
    let bob_beta_token = format!(
        "Bearer {}",
        bob_exchange.issued_token.as_deref().expect("a token")
    );
    assert_eq!(bob_exchange.audiences, ["beta-audience"]);
    let authorizations: Vec<_> = bob_call.headers.get_all("authorization").iter().collect();
    // Compared without assert_eq!, so a failure does not print tokens.
    assert!(
        authorizations.len() == 1
            && authorizations[0].to_str().ok() == Some(bob_beta_token.as_str()),
        "bob's call should reach beta with exactly one authorization header, bob's exchanged token"
    );
    for value in bob_call.headers.values() {
        assert!(
            !String::from_utf8_lossy(value.as_bytes()).contains(&bob),
            "bob's own token reached beta"
        );
    }
}

/// What the gateway records about MCP calls. The access log record of a tool call, exported
/// over OTLP, names the method (`mcp.method.name`), the server (`mcp.target`), the tool as the
/// server knows it, without the prefix (`gen_ai.tool.name`), the session id the client holds
/// (`mcp.session.id`), and the caller (`jwt.sub`); the record of a call the gateway refuses also
/// carries `error`. The record of `initialize` carries a different session id from the one the
/// client receives. `agentgateway_mcp_requests_total` counts calls by
/// method, server, and tool.
#[tokio::test(flavor = "multi_thread")]
async fn tool_calls_are_recorded_with_the_server_tool_session_and_caller() {
    let issuer = TokenIssuer::start().await.expect("start issuer");
    let alpha = McpServer::start("alpha", &["search"])
        .await
        .expect("start alpha");
    let beta = McpServer::start("beta", &["fetch"])
        .await
        .expect("start beta");
    let otlp = OtlpLogsReceiver::start().await.expect("start receiver");
    let mut config = config_with_routes(json!([mcp_route(
        &[&alpha, &beta],
        Value::Null,
        json!({"mcpAuthentication": mcp_sign_in(&issuer, DEFAULT_AUDIENCE, json!({}))}),
    )]));
    config["frontendPolicies"] =
        json!({"accessLog": {"otlp": {"host": address_from_gateway(otlp.port())}}});
    let gateway = Gateway::start(config).await.expect("start gateway");

    let token = issuer.access_token("alice").expect("mint token");
    let mut client = McpClient::connect(&gateway, Some(&token)).await;
    client.call_tool("beta_fetch", json!({})).await.tool_text();
    // A name with no known server prefix, which the gateway refuses itself.
    client.call_tool("unknown", json!({})).await.error();
    let session = client.session.clone().expect("a session id");

    // initialize, notifications/initialized, and the two calls.
    let records = wait_for_otlp_records(&otlp, 4).await;
    let calls: Vec<_> = records
        .iter()
        .filter(|record| string_attribute(record, "mcp.method.name") == Some("tools/call"))
        .collect();
    let call = calls
        .iter()
        .find(|record| string_attribute(record, "mcp.target") == Some("beta"))
        .expect("a record of the call");
    assert_eq!(string_attribute(call, "error"), None);
    let refused = calls
        .iter()
        .find(|record| string_attribute(record, "mcp.target").is_none())
        .expect("a record of the refused call");
    assert!(
        string_attribute(refused, "error").is_some_and(|error| !error.is_empty()),
        "the refused call's record has no error"
    );
    for (key, expected) in [
        ("mcp.target", "beta"),
        ("gen_ai.tool.name", "fetch"),
        ("mcp.resource.type", "tool"),
        ("mcp.session.id", session.as_str()),
        ("jwt.sub", "alice"),
    ] {
        assert_eq!(string_attribute(call, key), Some(expected), "{key}");
    }
    let initialize = records
        .iter()
        .find(|record| string_attribute(record, "mcp.method.name") == Some("initialize"))
        .expect("a record of initialize");
    let initialize_session = string_attribute(initialize, "mcp.session.id");
    assert!(
        initialize_session.is_some_and(|id| !id.is_empty() && id != session),
        "initialize's record should carry a session id other than the client's: {initialize_session:?}"
    );

    let metrics = gateway
        .client()
        .get(gateway.stats_url("/metrics"))
        .send()
        .await
        .expect("metrics are served")
        .text()
        .await
        .expect("metrics are readable");
    let counted = metrics.lines().any(|line| {
        let Some(rest) = line.strip_prefix("agentgateway_mcp_requests_total{") else {
            return false;
        };
        let Some((labels, value)) = rest.split_once("} ") else {
            return false;
        };
        // Labels matched whole by name and value.
        let labels: Vec<&str> = labels.split(',').collect();
        value == "1"
            && [
                "method=\"tools/call\"",
                "server=\"beta\"",
                "resource=\"fetch\"",
            ]
            .iter()
            .all(|label| labels.contains(label))
    });
    assert!(counted, "no count of the call in:\n{metrics}");
}
