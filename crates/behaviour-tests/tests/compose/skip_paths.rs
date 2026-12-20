//! Paths around the checks, through the running stack: every way a caller could try to reach a
//! model, or agentgateway's admin interface, without sign-in, the Cedar check, and the budget
//! check is refused, or reaches a model only after both checks. docs/design.md ("Paths around
//! the checks") lists each path and the test that covers it.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use super::provider::IdentityProvider;
use super::{Stack, client};

/// A request that must be refused at the gateway check: its method, path, and JSON body, if any.
struct Refused {
    method: Method,
    path: &'static str,
    body: Option<Value>,
}

/// The requests a signed-in caller sends that the gateway check refuses with 404
/// (`unsupported_path`) before any route is chosen. The bodies name a model that has a server
/// group wherever a body fits, so the refusal is for the path, not for a missing model.
fn unsupported_requests() -> Vec<Refused> {
    let chat = json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]});
    let post = |path, body: &Value| Refused {
        method: Method::POST,
        path,
        body: Some(body.clone()),
    };
    let get = |path| Refused {
        method: Method::GET,
        path,
        body: None,
    };
    let mcp = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize", "model": "general-chat",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "1"}},
    });
    let a2a = json!({
        "jsonrpc": "2.0", "id": 1, "method": "message/send", "model": "general-chat",
        "params": {"message": {"role": "user", "messageId": "1",
                               "parts": [{"kind": "text", "text": "Hi"}]}},
    });
    let infer = json!({"model": "fraud-detector", "inputs": []});
    vec![
        // MCP: the streamable HTTP and the older SSE endpoints.
        post("/mcp", &mcp),
        get("/sse"),
        post("/sse", &mcp),
        // Agent-to-agent: a JSON-RPC call to the root path, and the agent cards.
        post("/", &a2a),
        get("/.well-known/agent.json"),
        get("/.well-known/agent-card.json"),
        // APIs agentgateway would pass on, or read as a chat completion, unchecked by price.
        post("/v1/images/variations", &chat),
        post("/v1/audio/translations", &chat),
        post("/v1/responses/compact", &chat),
        post("/v1/completions", &chat),
        post("/v1/moderations", &chat),
        post("/v1/files", &chat),
        post("/v1/uploads", &chat),
        post("/v1/batches", &chat),
        post("/v1/fine_tuning/jobs", &chat),
        post("/v1/vector_stores", &chat),
        post("/v1/rerank", &chat),
        post("/v1/realtime", &chat),
        post("/v1/messages/count_tokens", &chat),
        // Near misses of the supported paths.
        post("/v1/chat/completions/", &chat),
        post("/chat/completions", &chat),
        post("/v1/foo/v1/chat/completions", &chat),
        // One model by its id: not served (see the design).
        get("/v1/models/general-chat"),
        get("/models/general-chat"),
        // KServe paths other than inference, metadata, and readiness.
        post("/v2/models/fraud-detector/generate", &infer),
        get("/v2/repository/index"),
        // Admin paths, of agentgateway and of the companion service.
        get("/admin"),
        get("/budgets"),
        get("/config_dump"),
        get("/ui"),
    ]
}

/// Sends `request` through the gateway, with `credential` as the bearer token if given.
async fn send(gateway: &str, request: &Refused, credential: Option<&str>) -> (StatusCode, String) {
    let mut builder = client().request(
        request.method.clone(),
        format!("http://{gateway}{}", request.path),
    );
    if let Some(body) = &request.body {
        builder = builder.json(body);
    }
    if let Some(credential) = credential {
        builder = builder.bearer_auth(credential);
    }
    let response = builder.send().await.expect("the gateway answers");
    let status = response.status();
    (status, response.text().await.expect("body"))
}

/// The error type of a JSON refusal, or the body itself when it is not one.
fn error_type(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value["error"]["type"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.to_owned())
}

/// Sends one HTTP/1.1 request, written out byte for byte, to `gateway` and returns the status
/// and the rest of the answer (headers and body). This sends headers an HTTP client library
/// manages itself, such as `Connection` and `Upgrade`. The answer is read until its declared
/// length, the end of a chunked body, or the connection closing.
async fn raw_request(gateway: &str, request: String) -> (u16, String) {
    let gateway = gateway.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut stream = TcpStream::connect(&gateway).expect("connect to the gateway");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("read timeout");
        stream
            .write_all(request.as_bytes())
            .expect("send the request");
        let mut answer = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let read = stream.read(&mut buffer).expect("read the answer");
            if read == 0 {
                break;
            }
            answer.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&answer);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let head = head.to_ascii_lowercase();
            let length = head.lines().find_map(|line| {
                line.strip_prefix("content-length:")
                    .and_then(|value| value.trim().parse::<usize>().ok())
            });
            let finished = match length {
                Some(length) => body.len() >= length,
                None if head.contains("transfer-encoding: chunked") => body.ends_with("0\r\n\r\n"),
                // An answer with neither, such as a switch of protocols, ends with its head.
                None => true,
            };
            if finished {
                break;
            }
        }
        let text = String::from_utf8_lossy(&answer).into_owned();
        let status = text
            .split(' ')
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("an HTTP status line: {text:?}"));
        let rest = text.split_once("\r\n").map(|(_, rest)| rest.to_owned());
        (status, rest.unwrap_or_default())
    })
    .await
    .expect("the request runs")
}

/// The body of an answer read by [`raw_request`].
fn raw_body(rest: &str) -> &str {
    rest.split_once("\r\n\r\n").map_or("", |(_, body)| body)
}

/// An HTTP/1.1 chat request asking to upgrade to HTTP/2 without TLS (h2c), as `curl --http2`
/// sends it to a plain HTTP address.
fn h2c_upgrade_chat(credential: Option<&str>) -> String {
    let body = json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]})
        .to_string();
    let authorization = credential
        .map(|credential| format!("Authorization: Bearer {credential}\r\n"))
        .unwrap_or_default();
    format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: gateway\r\n\
         Connection: Upgrade, HTTP2-Settings\r\nUpgrade: h2c\r\n\
         HTTP2-Settings: AAMAAABkAAQAAP__\r\n{authorization}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// A WebSocket handshake for the KServe inference path, which names its model in the path and
/// so needs no body.
fn websocket_upgrade(credential: Option<&str>) -> String {
    let authorization = credential
        .map(|credential| format!("Authorization: Bearer {credential}\r\n"))
        .unwrap_or_default();
    format!(
        "GET /v2/models/fraud-detector/infer HTTP/1.1\r\nHost: gateway\r\n\
         Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{authorization}\r\n"
    )
}

/// A CONNECT request asking the gateway for a tunnel to the companion service's check port.
fn connect_tunnel(credential: Option<&str>) -> String {
    let authorization = credential
        .map(|credential| format!("Authorization: Bearer {credential}\r\n"))
        .unwrap_or_default();
    format!("CONNECT companion:9000 HTTP/1.1\r\nHost: companion:9000\r\n{authorization}\r\n")
}

/// Sends a chat request over HTTP/2 without TLS, starting with HTTP/2's own connection preface
/// rather than an upgrade, and returns the status and body.
async fn http2_chat(gateway: &str, credential: Option<&str>) -> (u16, String) {
    use http_body_util::{BodyExt, Full};
    use hyper::body::Bytes;

    let stream = tokio::net::TcpStream::connect(gateway)
        .await
        .expect("connect to the gateway");
    let (mut sender, connection) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(stream),
    )
    .await
    .expect("an HTTP/2 connection");
    let connection = tokio::spawn(connection);
    let body = json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]});
    let mut request = hyper::Request::post(format!("http://{gateway}/v1/chat/completions"))
        .header("content-type", "application/json");
    if let Some(credential) = credential {
        request = request.header("authorization", format!("Bearer {credential}"));
    }
    let request = request
        .body(Full::<Bytes>::from(body.to_string()))
        .expect("a request");
    let response = tokio::time::timeout(Duration::from_secs(30), sender.send_request(request))
        .await
        .expect("the gateway answers in time")
        .expect("the gateway answers HTTP/2");
    assert_eq!(response.version(), hyper::Version::HTTP_2);
    let status = response.status().as_u16();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("the body")
        .to_bytes();
    connection.abort();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// The id of the newest audit record.
fn last_id(stack: &Stack) -> i64 {
    stack
        .sql("SELECT coalesce(max(id), 0) FROM audit_log")
        .trim()
        .parse()
        .expect("an id")
}

/// `(point, allowed, status)` of every audit record after `cutoff`, oldest first.
fn records_since(stack: &Stack, cutoff: i64) -> Vec<String> {
    stack
        .sql(&format!(
            "SELECT point || ' ' || allowed || ' ' || status FROM audit_log \
             WHERE id > {cutoff} ORDER BY id"
        ))
        .lines()
        .map(|line| line.trim().to_owned())
        .collect()
}

/// Every path around the checks, through the running stack. agentgateway's admin interface,
/// the companion service, and the other private services cannot be reached from a model server,
/// and only the gateway's port is published on the host. MCP and agent-to-agent paths, APIs the
/// deployment does not check and price, one model by its id, other KServe paths, and admin paths
/// are refused at the gateway check (401 without a credential, 404 with one) and reach no model
/// server. A WebSocket upgrade is refused, and a CONNECT tunnel is never opened. A request asking
/// to upgrade to HTTP/2 without TLS, and a request sent over HTTP/2 without TLS from the start,
/// are checked like any other: refused with 401 without a credential, and with one sent on only
/// after both checks. Anthropic messages, the one supported API not checked elsewhere, reach the
/// chat model after both checks and are charged.
pub(super) async fn paths_around_the_checks_are_closed(
    stack: &Stack,
    gateway: &str,
    provider: &IdentityProvider,
) {
    private_ports_cannot_be_reached(stack);

    // dave is in the support team, which has no budget, so nothing he sends is refused for money.
    let dave = provider.user_token("dave").await;
    let alice = provider.user_token("alice").await;
    let cutoff = last_id(stack);

    // Refused at the gateway check: without a credential for sign-in, with one for the path.
    let requests = unsupported_requests();
    for request in &requests {
        let (status, body) = send(gateway, request, None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{} {} without a credential: {body}",
            request.method,
            request.path
        );
        let (status, body) = send(gateway, request, Some(&dave)).await;
        assert_eq!(
            (status, error_type(&body)),
            (StatusCode::NOT_FOUND, "unsupported_path".to_owned()),
            "{} {}: {body}",
            request.method,
            request.path
        );
    }

    // A WebSocket upgrade is refused before the switch, even for a caller the policies allow the
    // KServe model (alice is a researcher).
    let (status, rest) = raw_request(gateway, websocket_upgrade(None)).await;
    assert_eq!(
        status, 401,
        "a WebSocket upgrade without a credential: {rest}"
    );
    let (status, rest) = raw_request(gateway, websocket_upgrade(Some(&alice))).await;
    assert_eq!(
        (status, error_type(raw_body(&rest))),
        (400, "upgrade_not_supported".to_owned()),
        "alice's WebSocket upgrade: {rest}"
    );

    // An h2c upgrade is ignored by agentgateway: the request carries on as HTTP/1.1 and is
    // checked like any other.
    let (status, rest) = raw_request(gateway, h2c_upgrade_chat(None)).await;
    assert_eq!(status, 401, "an h2c upgrade without a credential: {rest}");
    let (status, rest) = raw_request(gateway, h2c_upgrade_chat(Some(&dave))).await;
    assert_eq!(status, 200, "dave's h2c upgrade chat: {rest}");

    // Anthropic messages: translated to a chat completion for the chat server, after both
    // checks, and answered in Anthropic's format.
    let messages = json!({
        "model": "general-chat", "max_tokens": 32,
        "messages": [{"role": "user", "content": "Hi"}],
    });
    let response = client()
        .post(format!("http://{gateway}/v1/messages"))
        .header("anthropic-version", "2023-06-01")
        .bearer_auth(&dave)
        .json(&messages)
        .send()
        .await
        .expect("the gateway answers");
    let status = response.status();
    let body = response.text().await.expect("body");
    assert_eq!(status, StatusCode::OK, "dave's Anthropic message: {body}");
    let reply: Value = serde_json::from_str(&body).expect("a JSON reply");
    assert_eq!(reply["type"], "message", "{body}");

    // HTTP/2 without TLS from the first byte (prior knowledge), which the listener accepts, is
    // checked like any other request. agentgateway then speaks HTTP/2 to the model server too,
    // which the example servers do not, so each attempt fails after its server check and the
    // caller gets 503 once the route's two retries are used up. This runs last because the
    // failed attempts take the chat servers out of rotation for a few seconds.
    let (status, body) = http2_chat(gateway, None).await;
    assert_eq!(status, 401, "an HTTP/2 chat without a credential: {body}");
    let (status, body) = http2_chat(gateway, Some(&dave)).await;
    assert_eq!(status, 503, "dave's HTTP/2 chat: {body}");

    // The audit log: a gateway refusal for each refused request (each reached the companion
    // service, since none carried a credential that sign-in refuses by itself), and for each of
    // the allowed requests (the h2c upgrade, the message, and the HTTP/2 chat) the gateway check
    // and a server check before every attempt, in that order. No refused request has a server
    // check, so none reached a model server.
    let mut expected = Vec::new();
    for _ in &requests {
        expected.push("gateway false 401".to_owned());
        expected.push("gateway false 404".to_owned());
    }
    expected.extend(
        [
            "gateway false 401",
            "gateway false 400",
            "gateway false 401",
            "gateway true 200",
            "server true 200",
            "gateway true 200",
            "server true 200",
            "gateway false 401",
            "gateway true 200",
            "server true 200",
            "server true 200",
            "server true 200",
        ]
        .map(str::to_owned),
    );
    let records = records_since(stack, cutoff);
    assert_eq!(
        records, expected,
        "the audit log after the requests around the checks"
    );

    // The message is charged, under its request id.
    let messages_charge = format!(
        "SELECT count(*) FROM charges WHERE cost_nanos > 0 AND request_id = \
         (SELECT request_id FROM audit_log WHERE id > {cutoff} AND point = 'gateway' \
          AND action = 'messages' AND allowed)"
    );
    let mut charged = String::new();
    for _ in 0..60 {
        charged = stack.sql(&messages_charge);
        if charged.trim() == "1" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(charged.trim(), "1", "the Anthropic message is charged");

    // CONNECT asks for a tunnel to a host the caller names. The gateway never opens one, with a
    // credential or without, and nothing is allowed.
    let cutoff = last_id(stack);
    for credential in [None, Some(dave.as_str())] {
        let (status, rest) = raw_request(gateway, connect_tunnel(credential)).await;
        assert!(
            (400..500).contains(&status),
            "CONNECT is refused (with a credential: {}): {status} {rest}",
            credential.is_some()
        );
    }
    assert!(
        records_since(stack, cutoff)
            .iter()
            .all(|record| record.starts_with("gateway false ")),
        "no CONNECT request was allowed: {:?}",
        records_since(stack, cutoff)
    );
}

/// From a model server, which shares a network with agentgateway, agentgateway's admin interface
/// (bound to the container's loopback address) cannot be reached, nor can the companion service,
/// the collector, Postgres, or the Cedar policy service; agentgateway's readiness and metrics
/// ports, which are read-only, can. On the host, only the gateway's own port is published.
fn private_ports_cannot_be_reached(stack: &Stack) {
    let reach = stack.compose_ok(&[
        "exec",
        "-T",
        "kserve-model",
        "python",
        "-I",
        "-c",
        "import socket\n\
         for host, port in [('agentgateway', 15000), ('agentgateway', 15020), \
         ('agentgateway', 15021), ('companion-1', 9000), ('companion-1', 9100), \
         ('companion-1', 4317), ('companion-2', 9000), ('companion-2', 9100), \
         ('companion-2', 4317), ('otel-collector', 4317), ('postgres', 5432), \
         ('cedar-pdp', 8180)]:\n\
         \x20   try:\n\
         \x20       socket.create_connection((host, port), timeout=3).close()\n\
         \x20   except OSError:\n\
         \x20       print(host, port, 'unreachable')\n\
         \x20   else:\n\
         \x20       print(host, port, 'reachable')",
    ]);
    assert_eq!(
        reach.lines().map(str::trim).collect::<Vec<_>>(),
        [
            "agentgateway 15000 unreachable",
            "agentgateway 15020 reachable",
            "agentgateway 15021 reachable",
            "companion-1 9000 unreachable",
            "companion-1 9100 unreachable",
            "companion-1 4317 unreachable",
            "companion-2 9000 unreachable",
            "companion-2 9100 unreachable",
            "companion-2 4317 unreachable",
            "otel-collector 4317 unreachable",
            "postgres 5432 unreachable",
            "cedar-pdp 8180 unreachable",
        ],
        "what a model server can reach"
    );
    for port in ["15000", "15020", "15021"] {
        let output = stack.compose(&["port", "agentgateway", port]);
        let published = String::from_utf8_lossy(&output.stdout);
        assert!(
            !output.status.success() || published.trim().is_empty(),
            "agentgateway's port {port} is not published on the host: {published}"
        );
    }
}
