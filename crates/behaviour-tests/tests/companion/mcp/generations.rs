//! Clients and servers of every supported protocol version through the checked example: which
//! combinations work, what the gateway answers itself, and what happens when a server is down.

use std::time::Duration;

use super::*;
use crate::mcp_client::{Answer, GATEWAY_MCP_PATH, METADATA_PATH};

/// The versions that start with `initialize`, newest first.
const OLDER_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

/// A client of `version`.
fn client<'a>(slice: &'a Slice, token: Option<&str>, version: &'static str) -> McpClient<'a> {
    if version == STATELESS_VERSION {
        McpClient::stateless(&slice.gateway, token)
    } else {
        McpClient::older(&slice.gateway, token, version)
    }
}

/// Connects as a client of `version` does: by discovery, or by `initialize` and its notification.
async fn connect(client: &mut McpClient<'_>, version: &str) -> Answer {
    if version == STATELESS_VERSION {
        return client.request("server/discover", json!({})).await;
    }
    let answer = client.initialize().await;
    assert_eq!(answer.result()["protocolVersion"], version);
    let notified = client
        .post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;
    assert_eq!(notified.status, StatusCode::ACCEPTED, "{}", notified.body);
    answer
}

/// Dave may use both servers and Alice only docs. Each connects with `version`, sees exactly the
/// tools they may use, calls one, and is refused another.
async fn assert_works(slice: &Slice, version: &'static str) {
    let (support, platform) = (
        slice.token("dave", "support"),
        slice.token("alice", "ml-platform"),
    );
    let mut dave = client(slice, Some(&support), version);
    let mut alice = client(slice, Some(&platform), version);
    for client in [&mut dave, &mut alice] {
        connect(client, version).await.result();
        assert!(client.session.is_none(), "a session ID was handed out");
    }
    // The first list asks for the tools to be reviewed.
    dave.list_tools().await;
    slice.approve_all().await;
    assert_eq!(
        dave.list_tools().await.tool_names(),
        ["docs_search", "tickets_close", "tickets_read"],
        "{version}"
    );
    assert_eq!(alice.list_tools().await.tool_names(), ["docs_search"]);
    let search = dave.call_tool("docs_search", json!({"query": "x"})).await;
    assert_eq!(search.tool_text(), slice.docs.result_text("search"));
    let read = dave.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));

    let calls = slice.tickets.tool_calls().len();
    let refused = alice.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(refused.content_text(), REFUSED);
    assert_eq!(slice.tickets.tool_calls().len(), calls);
}

/// The calls recorded as `(user, tool, allowed)`, and whether connecting was recorded as `action`.
async fn assert_recorded(slice: &Slice, action: &str) {
    let records = slice.audit().await;
    assert!(
        records
            .iter()
            .any(|row| row.action.as_deref() == Some(action) && row.allowed && row.user.is_some()),
        "no record of {action}"
    );
    let calls: Vec<(String, &str, bool)> = records
        .iter()
        .filter(|row| row.action.as_deref() == Some("tools/call"))
        .map(|row| {
            let user = row.user.as_deref().unwrap_or_default();
            (
                user.rsplit('#').next().unwrap_or_default().to_owned(),
                row.tool.as_deref().unwrap_or_default(),
                row.allowed,
            )
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("dave".to_owned(), "search", true),
            ("dave".to_owned(), "read", true),
            ("alice".to_owned(), "read", false),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn every_client_version_works_when_the_servers_speak_both_generations() {
    for version in [STATELESS_VERSION].into_iter().chain(OLDER_VERSIONS) {
        let slice = Slice::start(Transport::Dual).await;
        assert_works(&slice, version).await;
        let connected_with = if version == STATELESS_VERSION {
            "server/discover"
        } else {
            "initialize"
        };
        assert_recorded(&slice, connected_with).await;
    }
}

/// A server that only speaks an older version, with sessions, beside one that speaks both. A
/// client that tries discovery first is told the method is not found, which is what makes the
/// official clients fall back to `initialize`; the same address then serves both servers.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_server_is_served_with_a_newer_one() {
    let slice = Slice::start_with(Transport::Legacy, Transport::Dual, str::to_owned).await;
    let token = slice.token("dave", "support");
    let mut newer = client(&slice, Some(&token), STATELESS_VERSION);
    let discover = connect(&mut newer, STATELESS_VERSION).await;
    assert_eq!(discover.error()["code"], -32601);
    assert!(
        ![StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN].contains(&discover.status),
        "clients do not fall back after {}",
        discover.status
    );
    assert_works(&slice, OLDER_VERSIONS[0]).await;
    assert!(
        slice
            .docs
            .requests_for("tools/call")
            .iter()
            .all(|request| request.header(SESSION_HEADER).is_some()),
        "the older server was called without the session it requires"
    );
}

/// Two servers with no version in common cannot be served to one client: each generation sees
/// only the server that speaks it. The example's README says to put them on separate routes.
#[tokio::test(flavor = "multi_thread")]
async fn servers_without_a_common_version_are_not_served_together() {
    let slice = Slice::start_with(Transport::Legacy, Transport::Stateless, str::to_owned).await;
    let token = slice.token("dave", "support");
    let mut older = client(&slice, Some(&token), OLDER_VERSIONS[0]);
    connect(&mut older, OLDER_VERSIONS[0]).await.result();
    older.list_tools().await;
    slice.approve_all().await;
    assert_eq!(older.list_tools().await.tool_names(), ["docs_search"]);
    let mut newer = client(&slice, Some(&token), STATELESS_VERSION);
    assert_eq!(
        connect(&mut newer, STATELESS_VERSION).await.error()["code"],
        -32601
    );
}

/// A server that only speaks the newest version, beside one that speaks both: a client of the
/// newest version sees both servers, and an older one sees the server it can talk to.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_client_is_served_by_the_servers_that_speak_its_version() {
    let slice = Slice::start_with(Transport::Stateless, Transport::Dual, str::to_owned).await;
    assert_works(&slice, STATELESS_VERSION).await;
    let token = slice.token("dave", "support");
    let mut older = client(&slice, Some(&token), OLDER_VERSIONS[0]);
    connect(&mut older, OLDER_VERSIONS[0]).await.result();
    assert_eq!(
        older.list_tools().await.tool_names(),
        ["tickets_close", "tickets_read"]
    );
}

/// One server is down. The others are still served to both generations, and the access check is
/// still required: skipping a failed server must not let anything past it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_server_does_not_stop_the_others_or_the_checks() {
    let mut slice = Slice::start_with(Transport::Dual, Transport::Dual, |config| {
        let docs = config
            .lines()
            .find(|line| line.contains("mcp: {host: http://"))
            .expect("the docs server");
        // A port nothing listens on.
        config.replace(docs, "        mcp: {host: http://127.0.0.1:9/mcp}")
    })
    .await;
    let token = slice.token("dave", "support");
    for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
        let mut dave = client(&slice, Some(&token), version);
        connect(&mut dave, version).await.result();
        dave.list_tools().await;
        slice.approve_all().await;
        assert_eq!(
            dave.list_tools().await.tool_names(),
            ["tickets_close", "tickets_read"],
            "{version}"
        );
        let read = dave.call_tool("tickets_read", json!({"id": "T-1"})).await;
        assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    }
    stop_companion(&mut slice.stop_companion, &mut slice.companion).await;
    let calls = slice.tickets.tool_calls().len();
    let lists = slice.tickets.requests_for("tools/list").len();
    for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
        let mut dave = client(&slice, Some(&token), version);
        for answer in [
            dave.list_tools().await,
            dave.call_tool("tickets_read", json!({"id": "T-1"})).await,
        ] {
            assert_eq!(answer.error()["message"], "guardrail check failed");
        }
    }
    assert_eq!(slice.tickets.tool_calls().len(), calls);
    assert_eq!(slice.tickets.requests_for("tools/list").len(), lists);
}

/// What a tool sends while it runs reaches the caller while it runs. The gateway must not hold a
/// call's answer back, for example to read its body in an expression.
#[tokio::test(flavor = "multi_thread")]
async fn progress_reaches_the_caller_while_the_tool_runs() {
    let slice = Slice::start(Transport::Dual).await;
    let token = slice.token("dave", "support");
    for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
        let mut dave = client(&slice, Some(&token), version);
        dave.list_tools().await;
        slice.approve_all().await;
        let mut text = String::new();
        let mut answer = tokio::time::timeout(
            Duration::from_secs(5),
            dave.call_tool_with_progress("tickets_read", json!({"id": "T-1"})),
        )
        .await
        .unwrap_or_else(|_| panic!("{version}: no answer began while the tool was running"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !text.contains("notifications/progress") {
                let chunk = answer.chunk().await.expect("readable");
                text.push_str(&String::from_utf8_lossy(
                    &chunk.expect("the stream is open"),
                ));
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{version}: no progress while the tool was running"));
        let result = slice.tickets.result_text("read");
        assert!(!text.contains(&result), "{version}: finished early");
        slice.tickets.finish_call();
        text.push_str(&answer.text().await.expect("readable"));
        assert!(text.contains(&result), "{version}: {text}");
    }
}

/// One request to the MCP path: HTTP method, extra headers, and body.
async fn send(
    slice: &Slice,
    token: Option<&str>,
    method: reqwest::Method,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, Value) {
    let gateway = &slice.gateway;
    let mut request = gateway
        .client()
        .request(method, gateway.url(GATEWAY_MCP_PATH))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(body.to_owned());
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.expect("request reaches the gateway");
    let status = response.status();
    assert!(!response.headers().contains_key(SESSION_HEADER));
    let text = response.text().await.expect("readable");
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// What a client sends that no server should see is answered by the gateway, after sign-in, with
/// the status and error the official clients act on. None of it is a 401 or 403, which they take
/// for a failed sign-in.
#[tokio::test(flavor = "multi_thread")]
async fn the_gateway_answers_what_no_server_should_see() {
    use reqwest::Method;
    let slice = Slice::start(Transport::Dual).await;
    let token = slice.token("dave", "support");
    let older = ("mcp-protocol-version", OLDER_VERSIONS[0]);
    let newer = ("mcp-protocol-version", STATELESS_VERSION);
    let ask = |method: &str| {
        json!({"jsonrpc": "2.0", "id": "a-7", "method": method, "params": {}}).to_string()
    };
    let error = |id: Value, code: i64, message: &str| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
    let result = |result: Value| json!({"jsonrpc": "2.0", "id": "a-7", "result": result});
    let not_found = error(json!("a-7"), -32601, "Method not found");
    let one_message = error(
        Value::Null,
        -32600,
        "Send one JSON-RPC request or notification at a time",
    );
    let needs_id = error(Value::Null, -32600, "The request needs an id");

    type Case = (
        Method,
        Vec<(&'static str, &'static str)>,
        String,
        u16,
        Option<Value>,
    );
    let mut cases: Vec<Case> = vec![
        // No session: no stream to open and nothing to end.
        (Method::GET, vec![older], String::new(), 405, None),
        (
            Method::DELETE,
            vec![older, (SESSION_HEADER, "left-over")],
            String::new(),
            405,
            None,
        ),
        // 404 tells a client with a leftover session to start again.
        (
            Method::POST,
            vec![older, (SESSION_HEADER, "left-over")],
            ask("tools/list"),
            404,
            Some(error(Value::Null, -32001, "Session not found")),
        ),
        (
            Method::POST,
            vec![older],
            ask("ping"),
            200,
            Some(result(json!({}))),
        ),
        // Ping was removed from the newest version.
        (
            Method::POST,
            vec![newer],
            ask("ping"),
            404,
            Some(not_found.clone()),
        ),
        (
            Method::POST,
            vec![older],
            json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "docs_search"}})
                .to_string(),
            400,
            Some(needs_id.clone()),
        ),
        (
            Method::POST,
            vec![newer],
            json!({"jsonrpc": "2.0", "id": null, "method": "tools/call", "params": {"name": "docs_search"}})
                .to_string(),
            400,
            Some(needs_id),
        ),
        (
            Method::POST,
            vec![("mcp-protocol-version", "2025-03-26")],
            format!("[{}]", ask("tools/list")),
            400,
            Some(one_message.clone()),
        ),
        (
            Method::POST,
            vec![older],
            "not JSON".to_owned(),
            400,
            Some(one_message),
        ),
        // Just larger than the example's `maxBufferSize`. With much more unread, the gateway can
        // close the connection before the client has read the answer.
        (
            Method::POST,
            vec![older],
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"x": "x".repeat(1 << 20)}})
                .to_string(),
            413,
            None,
        ),
    ];
    for notification in [
        "notifications/initialized",
        "notifications/cancelled",
        "notifications/roots/list_changed",
    ] {
        for version in [older, newer] {
            cases.push((
                Method::POST,
                vec![version],
                json!({"jsonrpc": "2.0", "method": notification}).to_string(),
                202,
                None,
            ));
        }
    }
    for (method, field) in [
        ("prompts/list", "prompts"),
        ("resources/list", "resources"),
        ("resources/templates/list", "resourceTemplates"),
    ] {
        cases.push((
            Method::POST,
            vec![older],
            ask(method),
            200,
            Some(result(json!({field: []}))),
        ));
        cases.push((
            Method::POST,
            vec![newer],
            ask(method),
            200,
            Some(result(json!({
                field: [], "resultType": "complete", "ttlMs": 0, "cacheScope": "private",
            }))),
        ));
    }
    for method in [
        "prompts/get",
        "resources/read",
        "resources/subscribe",
        "subscriptions/listen",
        "completion/complete",
        "logging/setLevel",
        "made/up",
    ] {
        // Older clients take 404 to mean that their session ended.
        cases.push((
            Method::POST,
            vec![older],
            ask(method),
            200,
            Some(not_found.clone()),
        ));
        cases.push((
            Method::POST,
            vec![newer],
            ask(method),
            404,
            Some(not_found.clone()),
        ));
    }
    for (method, headers, body, expected, message) in &cases {
        let shown = format!(
            "{method} {headers:?} {}",
            body.chars().take(90).collect::<String>()
        );
        let anonymous = send(&slice, None, method.clone(), headers, body).await;
        assert_eq!(anonymous.0, StatusCode::UNAUTHORIZED, "{shown}");
        let (status, answer) = send(&slice, Some(&token), method.clone(), headers, body).await;
        assert_eq!(status.as_u16(), *expected, "{shown}: {answer}");
        if let Some(message) = message {
            assert_eq!(&answer, message, "{shown}");
        }
    }
    // agentgateway names the versions it knows, so a client can choose another.
    let (status, answer) = send(
        &slice,
        Some(&token),
        Method::POST,
        &[("mcp-protocol-version", "2099-01-01")],
        &ask("tools/list"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(answer["error"]["code"], -32022);
    for version in [STATELESS_VERSION].iter().chain(&OLDER_VERSIONS) {
        assert!(
            answer["error"]["data"]["supported"]
                .as_array()
                .is_some_and(|versions| versions.contains(&json!(version)))
        );
    }
    // A header that names another method than the body must not decide anything.
    let mut mismatch: Value = serde_json::from_str(&ask("tools/list")).expect("JSON");
    mismatch["params"]["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": STATELESS_VERSION,
        "io.modelcontextprotocol/clientInfo": {"name": "behaviour-tests", "version": "1.0.0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let (status, _) = send(
        &slice,
        Some(&token),
        Method::POST,
        &[newer, ("mcp-method", "server/discover")],
        &mismatch.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    assert!(slice.docs.requests().is_empty());
    assert!(slice.tickets.requests().is_empty());
}

/// The sign-in metadata names the MCP address and the issuer whatever host a caller used.
#[tokio::test(flavor = "multi_thread")]
async fn the_sign_in_metadata_names_the_address_and_the_issuer() {
    let slice = Slice::start(Transport::Dual).await;
    let gateway = &slice.gateway;
    let metadata = gateway
        .client()
        .get(gateway.url(METADATA_PATH))
        .header("host", "elsewhere.example.test")
        .send()
        .await
        .expect("metadata");
    assert_eq!(metadata.status(), StatusCode::OK);
    let metadata: Value = metadata.json().await.expect("JSON metadata");
    assert_eq!(metadata["resource"], RESOURCE);
    assert_eq!(
        metadata["authorization_servers"],
        json!([slice.issuer.issuer()])
    );
    assert_eq!(metadata["mcp_protocol_version"], STATELESS_VERSION);
}
