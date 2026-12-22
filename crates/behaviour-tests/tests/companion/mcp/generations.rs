//! Clients and servers of every supported protocol version through the checked example: which
//! combinations work, and what the gateway answers itself.

use std::collections::HashMap;
use std::time::Duration;

use behaviour_tests::mcp_server::Failure;

use super::failures::assert_names;
use super::*;
use crate::mcp_client::Answer;

/// The versions that start with `initialize`, newest first.
pub(super) const OLDER_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

/// A client of `version`.
pub(super) fn client<'a>(
    slice: &'a Slice,
    token: Option<&str>,
    version: &'static str,
) -> McpClient<'a> {
    if version == STATELESS_VERSION {
        McpClient::stateless(&slice.gateway, token)
    } else {
        McpClient::older(&slice.gateway, token, version)
    }
}

/// Connects as a client of `version` does: by discovery, or by `initialize` and its notification.
pub(super) async fn connect(client: &mut McpClient<'_>, version: &str) -> Answer {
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
    // Both connections are recorded before anything else is asked. A server that speaks only an
    // older version makes no difference: the record is of the caller's own request.
    let connected = slice.audit().await;
    let action = if version == STATELESS_VERSION {
        "server/discover"
    } else {
        "initialize"
    };
    for user in ["dave", "alice"] {
        assert!(
            connected.iter().any(|row| row.allowed
                && row.action.as_deref() == Some(action)
                && user_name(row) == user),
            "{user}'s {action} was not recorded"
        );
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

/// The user of a record, without the issuer.
fn user_name(row: &AuditRow) -> &str {
    let user = row.user.as_deref().unwrap_or_default();
    user.rsplit('#').next().unwrap_or_default()
}

/// The calls [`assert_works`] made are recorded as `(user, tool, allowed)`.
async fn assert_calls_recorded(slice: &Slice) {
    let records = slice.audit().await;
    let calls: Vec<(&str, &str, bool)> = records
        .iter()
        .filter(|row| row.action.as_deref() == Some("tools/call"))
        .map(|row| {
            (
                user_name(row),
                row.tool.as_deref().unwrap_or_default(),
                row.allowed,
            )
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("dave", "search", true),
            ("dave", "read", true),
            ("alice", "read", false),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn every_client_version_works_when_the_servers_speak_both_generations() {
    for version in [STATELESS_VERSION].into_iter().chain(OLDER_VERSIONS) {
        let slice = Slice::start(Transport::Dual).await;
        assert_works(&slice, version).await;
        assert_calls_recorded(&slice).await;
    }
}

/// A server that only speaks an older version, with sessions, beside one that speaks both, and
/// beside another older one. A client that tries discovery first is told the method is not found, which is what makes the
/// official clients fall back to `initialize`; the same address then serves both servers. No
/// session or credential at a server is shared between callers.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_server_is_served_with_a_newer_one() {
    for other in [Transport::Dual, Transport::Legacy] {
        let slice = Slice::start_with(Transport::Legacy, other, str::to_owned).await;
        let token = slice.token("dave", "support");
        let mut newer = client(&slice, Some(&token), STATELESS_VERSION);
        let discover = newer.request("server/discover", json!({})).await;
        assert_eq!(discover.error()["code"], -32601);
        assert!(
            ![StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN].contains(&discover.status),
            "clients do not fall back after {}",
            discover.status
        );
        assert_works(&slice, OLDER_VERSIONS[0]).await;

        // The server numbers its sessions in the order they were opened. Each is used only by the
        // caller who opened it, with a token issued for this server.
        let caller = |request: &RecordedRequest| {
            let credential = request.header("authorization").expect("a credential");
            let credential = credential.trim_start_matches("Bearer ");
            assert!(
                slice
                    .issuer
                    .exchanges()
                    .iter()
                    .any(|exchange| exchange.issued_token.as_deref() == Some(credential)),
                "the server got a credential that was not exchanged for it"
            );
            subject_of(credential).expect("a subject")
        };
        let opened: HashMap<String, String> = slice
            .docs
            .requests_for("initialize")
            .iter()
            .enumerate()
            .map(|(index, request)| (format!("docs-session-{}", index + 1), caller(request)))
            .collect();
        // Dave lists twice, Alice once, and only Dave calls the docs server.
        for (method, people) in [
            ("tools/list", vec!["dave", "dave", "alice"]),
            ("tools/call", vec!["dave"]),
        ] {
            let mut callers = Vec::new();
            for request in slice.docs.requests_for(method) {
                let session = request
                    .header(SESSION_HEADER)
                    .expect("the server's session");
                let caller = caller(&request);
                assert_eq!(opened.get(session), Some(&caller), "{method} in {session}");
                callers.push(caller);
            }
            assert_eq!(callers, people, "{method}");
        }
    }
}

/// Two servers with no version in common cannot be served to one client: each generation sees
/// only the server that speaks it. The example's README gives the servers that speak only the
/// newest version a path of their own, which the next test runs.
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

/// When no server speaks an older client's version, the client gets the servers' own refusal, not
/// a 401 or 403, which it would take for a failed sign-in.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_client_cannot_connect_when_no_server_speaks_its_version() {
    let slice = Slice::start(Transport::Stateless).await;
    let token = slice.token("dave", "support");
    let answer = client(&slice, Some(&token), OLDER_VERSIONS[0])
        .initialize()
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.body);
}

/// The routes the example's README adds for servers that speak only the newest version, for
/// callers with a token and for callers with an API key.
pub(super) fn routes_from_readme() -> String {
    ["- name: current-tools\n", "- name: current-tools-api-key\n"]
        .map(|name| {
            let route = include_str!("../../../../../examples/agentgateway/README.md")
                .split_once(name)
                .and_then(|(_, rest)| rest.split_once("```"))
                .map(|(route, _)| route)
                .expect("the README's route");
            format!("{name}{route}")
        })
        .concat()
}

/// A setup in which `key` is an API key of the support team.
pub(super) fn with_support_key(key: &str) -> Setup {
    Setup {
        sign_in: "mcp_api_keys = true",
        gateway: vec![(
            NO_KEYS,
            keys(&[(key, json!({"team": "support", "name": "ticket-bot"}))]),
        )],
        ..Setup::default()
    }
}

/// The README's second path serves a server that the main address cannot, with the same sign-in
/// and token, and the same checks.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_path_serves_the_servers_that_speak_only_the_newest_version() {
    // The tickets server stands in for the README's `notes`: it moves to the second path with its
    // name, address and credentials, and the main address keeps only the docs server.
    let key = random_hex();
    let transports = (Transport::Legacy, Transport::Stateless);
    let slice = Slice::start_set_up(transports, with_support_key(&key), |config| {
        let (before, rest) = config.split_once("      - &tickets\n").expect("tickets");
        let (target, calls) = rest.split_once("- name: tool-calls\n").expect("calls");
        let address = target
            .split_once("mcp: {host: ")
            .and_then(|(_, rest)| rest.split_once('}'))
            .map(|(address, _)| address)
            .expect("the tickets server's address");
        // The route for keys on the main address names the server by reference.
        let own = format!("      - {}", target.trim_start());
        let calls = calls.replace("      - *tickets\n", &own);
        let route = routes_from_readme()
            .replace("https://notes.example.test/mcp", address)
            .replace("- name: notes", "- name: tickets")
            .replace("/notes.", "/tickets.");
        format!("{before}- name: tool-calls\n{calls}{route}")
    })
    .await;
    let gateway = &slice.gateway;
    let address = gateway.url("/mcp/current");

    // The sign-in challenge leads to metadata that names the parent address.
    let challenge = McpClient::at(gateway.client().clone(), address.clone(), None)
        .newest()
        .list_tools()
        .await;
    assert_eq!(challenge.status, StatusCode::UNAUTHORIZED);
    let metadata_path = "/.well-known/oauth-protected-resource/mcp/current";
    assert!(
        challenge
            .header("www-authenticate")
            .is_some_and(|value| value.contains(metadata_path)),
        "{:?}",
        challenge.header("www-authenticate")
    );
    let metadata = gateway
        .client()
        .get(gateway.url(metadata_path))
        .send()
        .await
        .expect("metadata");
    assert_eq!(metadata.status(), StatusCode::OK);
    let metadata: Value = metadata.json().await.expect("JSON metadata");
    assert_eq!(metadata["resource"], RESOURCE);

    let token = slice.token("dave", "support");
    let at_second = |token: &str| {
        McpClient::at(gateway.client().clone(), address.clone(), Some(token)).newest()
    };
    let mut dave = at_second(&token);
    let mut main = client(&slice, Some(&token), OLDER_VERSIONS[0]);
    dave.list_tools().await;
    main.list_tools().await;
    slice.approve_all().await;
    assert_eq!(dave.list_tools().await.tool_names(), ["close", "read"]);
    assert_eq!(main.list_tools().await.tool_names(), ["search"]);
    let read = dave.call_tool("read", json!({"id": "T-1"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    // Alice may not use this server, here as on the main address.
    let mut alice = at_second(&slice.token("alice", "ml-platform"));
    assert!(alice.list_tools().await.tool_names().is_empty());
    let refused = alice.call_tool("read", json!({"id": "T-1"})).await;
    assert_eq!(refused.content_text(), REFUSED);
    assert_eq!(slice.tickets.tool_calls().len(), 1);
    // An API key works here too, and a wrong one is refused by the gateway.
    let with_key = |key: &str| {
        let mut bot = McpClient::at(gateway.client().clone(), address.clone(), None).newest();
        bot.api_key = Some(key.to_owned());
        bot
    };
    let mut bot = with_key(&key);
    assert_eq!(bot.list_tools().await.tool_names(), ["close", "read"]);
    let read = bot.call_tool("read", json!({"id": "T-1"})).await;
    assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
    let wrong = with_key(&random_hex()).list_tools().await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    // A failed server is named here as on the main address.
    slice
        .tickets
        .fail(Some(Failure::Refuses(StatusCode::INTERNAL_SERVER_ERROR)));
    for caller in [&mut dave, &mut bot] {
        let failed = caller.call_tool("read", json!({"id": "T-1"})).await;
        assert_names("tickets", &failed, STATELESS_VERSION, "second path");
    }
}

/// `config` with a docs server that needs no credential, so that callers with an API key can use
/// it too.
pub(super) fn docs_without_a_credential(config: &str) -> String {
    let (before, rest) = config.split_once("      - name: docs\n").expect("docs");
    let (docs, rest) = rest.split_once("      - &tickets\n").expect("tickets");
    let address = docs.lines().next().expect("the address");
    assert!(docs.contains("backendAuth") && !address.contains("backendAuth"));
    let rest = rest.replace("      - *tickets\n", "      - *docs\n      - *tickets\n");
    format!("{before}      - &docs\n        name: docs\n{address}\n      - &tickets\n{rest}")
}

/// A server that needs no credential can have none in the example. It gets nothing of the
/// caller's: not the token, and not the API key.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_a_credential_does_not_get_the_callers() {
    let key = random_hex();
    let transports = (Transport::Dual, Transport::Dual);
    let setup = with_support_key(&key);
    let slice = Slice::start_set_up(transports, setup, docs_without_a_credential).await;
    let token = slice.token("dave", "support");
    for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
        let mut bot = client(&slice, None, version);
        bot.api_key = Some(key.clone());
        for mut caller in [client(&slice, Some(&token), version), bot] {
            slice.list_and_approve(&mut caller).await;
            assert!(
                caller
                    .list_tools()
                    .await
                    .tool_names()
                    .contains(&"docs_search".to_owned())
            );
            let found = caller.call_tool("docs_search", json!({"query": "x"})).await;
            assert_eq!(found.tool_text(), slice.docs.result_text("search"));
        }
    }
    assert_eq!(slice.docs.tool_calls().len(), 4);
    for request in slice.docs.requests() {
        assert_eq!(request.header("authorization"), None);
        assert_eq!(request.header("x-api-key"), None);
    }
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
        assert_progress_arrives(&slice, &mut dave, "tickets_read", version).await;
    }
}

/// Calls `tool` of the tickets server, and checks that its progress arrives before its result.
async fn assert_progress_arrives(
    slice: &Slice,
    client: &mut McpClient<'_>,
    tool: &str,
    version: &str,
) {
    let mut text = String::new();
    let mut answer = tokio::time::timeout(
        Duration::from_secs(5),
        client.call_tool_with_progress(tool, json!({"id": "T-1"})),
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

/// An API key works for clients of both generations. Its tool calls go through the sign-in for
/// keys, not the one for tokens, and their progress arrives while the tool runs.
#[tokio::test(flavor = "multi_thread")]
async fn api_keys_work_for_clients_of_both_generations() {
    let key = random_hex();
    let slice = Slice::configured(Transport::Dual, with_support_key(&key)).await;
    // Alice may not use the tickets server. The key beside her token may.
    let token = slice.token("alice", "ml-platform");
    for version in [STATELESS_VERSION, OLDER_VERSIONS[0]] {
        let with_key = |key: &str, token: Option<&str>| {
            let mut bot = client(&slice, token, version);
            bot.api_key = Some(key.to_owned());
            bot
        };
        let mut bot = with_key(&key, None);
        connect(&mut bot, version).await.result();
        slice.list_and_approve(&mut bot).await;
        assert_eq!(bot.list_tools().await.tool_names(), ["close", "read"]);
        for mut bot in [bot, with_key(&key, Some(&token))] {
            let read = bot.call_tool("read", json!({"id": "T-1"})).await;
            assert_eq!(read.tool_text(), slice.tickets.result_text("read"));
            assert_progress_arrives(&slice, &mut bot, "read", version).await;
        }
        let records = slice.audit().await;
        let last = records.last().expect("a record of the call");
        assert_eq!(last.action.as_deref(), Some("tools/call"));
        assert_eq!(last.user.as_deref(), Some("key:support#ticket-bot"));

        let calls = slice.tickets.tool_calls().len();
        let mut wrong = with_key(&random_hex(), Some(&token));
        for answer in [
            wrong.list_tools().await,
            wrong.call_tool("read", json!({"id": "T-1"})).await,
        ] {
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{version}");
        }
        assert_eq!(slice.tickets.tool_calls().len(), calls);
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
        "resources/unsubscribe",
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
    // Without this list, the official client asks for every scope the provider advertises.
    assert_eq!(metadata["scopes_supported"], json!(["openid"]));
}

/// A server may speak only one version older than the client's and refuse requests that name
/// another. The gateway answers `initialize` with the oldest version among its servers, so the
/// client uses that one and gets the tools of all of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_uses_the_oldest_version_among_the_servers() {
    let old = OLDER_VERSIONS[1];
    let slice = Slice::start_with(Transport::Dual, Transport::LegacyOnly(old), str::to_owned).await;
    let token = slice.token("dave", "support");
    let discovery = client(&slice, Some(&token), STATELESS_VERSION)
        .request("server/discover", json!({}))
        .await;
    assert_eq!(discovery.error()["code"], -32601, "newer clients fall back");
    let mut dave = client(&slice, Some(&token), OLDER_VERSIONS[0]);
    assert_eq!(dave.initialize().await.result()["protocolVersion"], old);
    let mut dave = client(&slice, Some(&token), old);
    slice.list_and_approve(&mut dave).await;
    assert_eq!(
        dave.list_tools().await.tool_names(),
        ["docs_search", "tickets_close", "tickets_read"]
    );
    for (tool, arguments, server, name) in [
        ("docs_search", json!({"query": "x"}), &slice.docs, "search"),
        ("tickets_read", json!({"id": "T-1"}), &slice.tickets, "read"),
    ] {
        let answer = dave.call_tool(tool, arguments).await;
        assert_eq!(answer.tool_text(), server.result_text(name));
    }
}

/// Two servers may each speak only one older version, and not the same one. The client then uses
/// the older of the two, and the server that refuses it is left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_refuses_the_oldest_version_is_left_out() {
    let [new, old] = [OLDER_VERSIONS[0], OLDER_VERSIONS[1]];
    let slice = Slice::start_with(
        Transport::LegacyOnly(new),
        Transport::LegacyOnly(old),
        str::to_owned,
    )
    .await;
    let token = slice.token("dave", "support");
    let mut dave = client(&slice, Some(&token), new);
    assert_eq!(dave.initialize().await.result()["protocolVersion"], old);
    let mut dave = client(&slice, Some(&token), old);
    slice.list_and_approve(&mut dave).await;
    assert_eq!(
        dave.list_tools().await.tool_names(),
        ["tickets_close", "tickets_read"]
    );
    let answer = dave.call_tool("tickets_read", json!({"id": "T-1"})).await;
    assert_eq!(answer.tool_text(), slice.tickets.result_text("read"));
}
