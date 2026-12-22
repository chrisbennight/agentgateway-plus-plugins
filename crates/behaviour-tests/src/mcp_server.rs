//! A fake MCP server that speaks the Streamable HTTP transport.
//!
//! It serves a list of tools at [`MCP_PATH`]. The stateless server uses `server/discover`.
//! The legacy server requires a session ID from `initialize`. The dual server speaks whichever of
//! the two a request uses, as servers built with the current official libraries do. The default historical fixture
//! answers `initialize` with a new session ID but does not require it. The server accepts
//! notifications with 202, lists its tools, and answers each tool call with a text naming the
//! server and the tool, so a test can tell which server ran it. Answers are plain JSON
//! (`application/json`), which the transport allows in place of an event stream, except that a
//! call asking for progress gets a stream (see [`McpServer::finish_call`]), and lists and calls
//! do after [`McpServer::answer_in_events`]. It records
//! every request, including session deletions, so a test can check which headers, credentials,
//! and session ids reached it.

use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};

use crate::recording::{RecordedRequest, Recorder};
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

/// The path the server listens on.
pub const MCP_PATH: &str = "/mcp";

/// The header that carries the session id in the Streamable HTTP transport.
pub const SESSION_HEADER: &str = "mcp-session-id";
pub const STATELESS_VERSION: &str = "2026-07-28";

/// The challenge a server that refuses its credential sends. It is meant for the gateway, so it
/// must not reach a client.
pub const OWN_CHALLENGE: &str = r#"Bearer resource_metadata="https://server.example.test/.well-known/oauth-protected-resource/mcp""#;

/// What a server that [`Failure::Explains`] says.
pub const EXPLANATION: &str = "the query must not be empty";

#[derive(Clone, Copy, PartialEq)]
pub enum Transport {
    /// Loose handshake rules used by the historical gateway behaviour tests.
    Historical,
    Stateless,
    /// Refuses discovery and requires an initialized session for subsequent requests.
    Legacy,
    /// Stateless for a request that names [`STATELESS_VERSION`], legacy for any other.
    Dual,
    /// Like `Legacy`, but speaks only this version: `initialize` answers with it, and requests
    /// that name another version are refused.
    LegacyOnly(&'static str),
}

/// How a server fails while it still accepts connections.
#[derive(Clone, Copy, PartialEq)]
pub enum Failure {
    /// Takes requests and never answers.
    Hangs,
    /// Starts an event stream for every request with this method and sends nothing on it.
    /// Everything else works.
    GoesSilentIn(&'static str),
    /// Sends the headers and part of the answer to a list or call, then closes the connection, as
    /// a server that is killed does. The answer is an event stream or one JSON message.
    BreaksOff { stream: bool },
    /// Answers every request with this status and, for a 401, a sign-in challenge of its own.
    Refuses(StatusCode),
    /// Refuses every call with this status and a JSON-RPC error that says what is wrong, as a
    /// 2026-07-28 server does. Lists still work.
    Explains(StatusCode),
    /// Answers with a web page, as a proxy in front of a stopped server may do.
    SendsWebPage,
    /// Answers with JSON that is not an MCP message.
    SendsOtherJson,
    /// Answers correctly after this long.
    Slow(Duration),
}

#[derive(Clone)]
struct ServerState {
    name: String,
    tools: Arc<Mutex<Vec<Value>>>,
    page_size: Arc<Mutex<usize>>,
    /// Added to the text of every tool result.
    padding: Arc<Mutex<String>>,
    /// Whether lists and calls are answered with an event stream.
    events: Arc<Mutex<bool>>,
    requests: Recorder<RecordedRequest>,
    sessions: Arc<Mutex<u32>>,
    transport: Transport,
    finish: Arc<Notify>,
    failure: Arc<Mutex<Option<Failure>>>,
}

/// A running fake MCP server. It stops when dropped.
pub struct McpServer {
    port: u16,
    state: ServerState,
    running: Option<Running>,
}

struct Running {
    stop: oneshot::Sender<()>,
    task: AbortOnDrop,
}

impl Running {
    fn start(listener: TcpListener, state: ServerState) -> Self {
        let (stop, stopped) = oneshot::channel::<()>();
        let app = Router::new()
            .route(MCP_PATH, any(serve))
            // How large a call may be is the gateway's to decide, so the server takes any size.
            .layer(DefaultBodyLimit::disable())
            .with_state(state);
        let task = tokio::spawn(async move {
            // A serve error means the gateway cannot reach the server, and the test reports that.
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await;
        });
        Self {
            stop,
            task: AbortOnDrop(task),
        }
    }
}

impl McpServer {
    /// Starts a server called `name` that offers `tools`, each taking any arguments.
    pub async fn start(name: &str, tools: &[&str]) -> Result<Self> {
        Self::with_transport(name, tools, Transport::Historical).await
    }

    pub async fn with_transport(name: &str, tools: &[&str], transport: Transport) -> Result<Self> {
        let (listener, port) = bind_any_port().await?;
        let state = ServerState {
            name: name.to_owned(),
            tools: Arc::new(Mutex::new(
                tools
                    .iter()
                    .map(|tool| {
                        json!({
                            "name": tool,
                            "description": format!("{tool} on {name}"),
                            "inputSchema": {"type": "object"},
                        })
                    })
                    .collect(),
            )),
            page_size: Arc::new(Mutex::new(usize::MAX)),
            padding: Arc::default(),
            events: Arc::default(),
            requests: Recorder::default(),
            sessions: Arc::default(),
            transport,
            finish: Arc::default(),
            failure: Arc::default(),
        };
        Ok(Self {
            port,
            running: Some(Running::start(listener, state.clone())),
            state,
        })
    }

    /// Stops listening and closes the connections, so new ones are refused.
    pub async fn stop(&mut self) {
        if let Some(Running { stop, mut task }) = self.running.take() {
            let _ = stop.send(());
            // Ends early only if a connection stays busy, and then dropping the task is enough.
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut task.0).await;
        }
    }

    /// Listens again on the same port after [`McpServer::stop`].
    pub async fn restart(&mut self) -> Result<()> {
        let listener = TcpListener::bind(("0.0.0.0", self.port)).await?;
        self.running = Some(Running::start(listener, self.state.clone()));
        Ok(())
    }

    /// Makes every later request fail this way, or answers normally again.
    pub fn fail(&self, failure: Option<Failure>) {
        *self
            .state
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = failure;
    }

    pub fn set_tools(&self, tools: Vec<Value>) {
        *self
            .state
            .tools
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = tools;
    }

    /// Adds `padding` to the text of every later tool result.
    pub fn pad_results(&self, padding: String) {
        *self
            .state
            .padding
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = padding;
    }

    /// Answers later lists and calls with an event stream of one message, or with plain JSON
    /// again.
    pub fn answer_in_events(&self, events: bool) {
        *self
            .state
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = events;
    }

    /// Lists at most `size` tools at a time from now on.
    pub fn set_page_size(&self, size: usize) {
        *self
            .state
            .page_size
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = size;
    }

    /// Lets one call that asked for progress finish. Until then the server has sent one progress
    /// notification and keeps the stream open.
    pub fn finish_call(&self) {
        self.state.finish.notify_one();
    }

    /// The server's name, which appears in every tool result.
    pub fn name(&self) -> &str {
        &self.state.name
    }

    /// The URL at which the gateway container reaches the server.
    pub fn url_from_gateway(&self) -> String {
        format!("http://{}{MCP_PATH}", address_from_gateway(self.port))
    }

    /// The local port where a test TLS listener can reach this server.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Every request received, in order.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state.requests.all()
    }

    /// The JSON-RPC requests received with method `method`, in order.
    pub fn requests_for(&self, method: &str) -> Vec<RecordedRequest> {
        self.requests()
            .into_iter()
            .filter(|request| {
                request
                    .json()
                    .is_some_and(|body| body["method"].as_str() == Some(method))
            })
            .collect()
    }

    /// The tool calls received, as `(tool name, arguments)`, in order.
    pub fn tool_calls(&self) -> Vec<(String, Value)> {
        self.requests_for("tools/call")
            .iter()
            .filter_map(RecordedRequest::json)
            .map(|body| {
                let name = body["params"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                (name, body["params"]["arguments"].clone())
            })
            .collect()
    }

    /// The text this server answers a call of `tool` with.
    pub fn result_text(&self, tool: &str) -> String {
        result_text(&self.state.name, tool)
    }
}

fn result_text(server: &str, tool: &str) -> String {
    format!("{tool} ran on {server}")
}

/// The method of a JSON-RPC message, or nothing.
fn method_of(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|message| message["method"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// An event stream on which nothing is sent.
fn silence() -> Response {
    let silence = Body::from_stream(stream::pending::<std::result::Result<Bytes, Infallible>>());
    ([("content-type", "text/event-stream")], silence).into_response()
}

/// An answer whose connection closes after its first part.
fn broken_off(event_stream: bool) -> Response {
    let (content_type, part) = if event_stream {
        (
            "text/event-stream",
            "event: message\ndata: {\"jsonrpc\": \"2.0\", ",
        )
    } else {
        ("application/json", "{\"jsonrpc\": \"2.0\", ")
    };
    let parts = stream::once(async move { Ok(Bytes::from_static(part.as_bytes())) }).chain(
        stream::once(async {
            // Gives the first part time to leave before the connection closes.
            tokio::time::sleep(Duration::from_millis(200)).await;
            Err(std::io::Error::other("the server was killed"))
        }),
    );
    let body = Body::from_stream(parts);
    ([("content-type", content_type)], body).into_response()
}

async fn serve(
    State(state): State<ServerState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    state.requests.push(RecordedRequest::new(
        method.clone(),
        &uri,
        headers.clone(),
        body.clone(),
    ));
    let failure = *state.failure.lock().unwrap_or_else(PoisonError::into_inner);
    match failure {
        None => {}
        Some(Failure::Slow(wait)) => tokio::time::sleep(wait).await,
        Some(Failure::Hangs) => std::future::pending().await,
        Some(Failure::GoesSilentIn(silent)) => {
            if method_of(&body) == silent {
                return silence();
            }
        }
        Some(Failure::BreaksOff { stream }) => {
            if ["tools/list", "tools/call"].contains(&method_of(&body).as_str()) {
                return broken_off(stream);
            }
        }
        Some(Failure::Refuses(status)) => {
            let mut response = status.into_response();
            if status == StatusCode::UNAUTHORIZED {
                // Its path is the gateway's own, so a client that follows it is misled.
                response
                    .headers_mut()
                    .insert("www-authenticate", HeaderValue::from_static(OWN_CHALLENGE));
            }
            return response;
        }
        Some(Failure::Explains(status)) => {
            let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            if message["method"] == "tools/call" {
                let error = json!({"code": -32602, "message": EXPLANATION});
                return (
                    status,
                    axum::Json(json!({"jsonrpc": "2.0", "id": message["id"], "error": error})),
                )
                    .into_response();
            }
        }
        Some(Failure::SendsWebPage) => {
            return axum::response::Html("<h1>Sorry</h1>").into_response();
        }
        Some(Failure::SendsOtherJson) => {
            return axum::Json(json!({"status": "ok"})).into_response();
        }
    }
    match method {
        Method::POST => {}
        // Ending a session: the server keeps no state, so there is nothing to forget.
        Method::DELETE => return StatusCode::OK.into_response(),
        // The server offers no stream of its own messages, which the transport allows.
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return rpc_error(Value::Null, -32700, "parse error");
    };
    let id = message["id"].clone();
    let Some(rpc_method) = message["method"].as_str() else {
        // A response to a request the server never sent.
        return StatusCode::ACCEPTED.into_response();
    };
    let names_stateless = headers
        .get("mcp-protocol-version")
        .is_some_and(|version| version == STATELESS_VERSION);
    let transport = match state.transport {
        Transport::Dual if names_stateless => Transport::Stateless,
        Transport::Dual => Transport::Legacy,
        Transport::LegacyOnly(only) => {
            let names_other = headers
                .get("mcp-protocol-version")
                .is_some_and(|version| version != only);
            if names_other && !["initialize", "server/discover"].contains(&rpc_method) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            Transport::Legacy
        }
        other => other,
    };
    match transport {
        Transport::Historical | Transport::Dual => {}
        Transport::Stateless => {
            if headers.contains_key(SESSION_HEADER)
                || !names_stateless
                || message["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"]
                    != STATELESS_VERSION
                || rpc_method == "initialize"
            {
                return StatusCode::BAD_REQUEST.into_response();
            }
            if rpc_method == "server/discover" {
                return rpc_result(
                    id,
                    json!({
                        "resultType": "complete",
                        "supportedVersions": [STATELESS_VERSION],
                        "ttlMs": 0,
                        "cacheScope": "private",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": state.name, "version": "1.0.0"},
                    }),
                );
            }
        }
        Transport::Legacy if rpc_method != "initialize" => {
            if rpc_method == "server/discover" {
                return rpc_error(id, -32601, "method not found");
            }
            let count = *state
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let session = headers.get(SESSION_HEADER).and_then(|h| h.to_str().ok());
            if !(1..=count).any(|n| session == Some(&format!("{}-session-{n}", state.name))) {
                return rpc_error(id, -32600, "initialize first");
            }
        }
        Transport::Legacy | Transport::LegacyOnly(_) => {}
    }
    if id.is_null() {
        // Notifications get no answer.
        return StatusCode::ACCEPTED.into_response();
    }
    let events = *state.events.lock().unwrap_or_else(PoisonError::into_inner);
    match rpc_method {
        "initialize" => {
            let version = match state.transport {
                Transport::LegacyOnly(only) => json!(only),
                _ => message["params"]["protocolVersion"].clone(),
            };
            let result = json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": state.name, "version": "1.0.0"},
            });
            let session = {
                let mut count = state
                    .sessions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *count += 1;
                format!("{}-session-{count}", state.name)
            };
            let mut response = rpc_result(id, result);
            if let Ok(value) = HeaderValue::from_str(&session) {
                response.headers_mut().insert(SESSION_HEADER, value);
            }
            response
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => {
            let tools = state
                .tools
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let page = *state
                .page_size
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // The cursor is the position of the first tool of the page.
            let start = message["params"]["cursor"]
                .as_str()
                .and_then(|cursor| cursor.parse().ok())
                .unwrap_or(0)
                .min(tools.len());
            let end = start.saturating_add(page).min(tools.len());
            let mut result = json!({"tools": tools[start..end]});
            if end < tools.len() {
                result["nextCursor"] = json!(end.to_string());
            }
            if transport == Transport::Stateless {
                result["resultType"] = json!("complete");
                result["ttlMs"] = json!(0);
                result["cacheScope"] = json!("private");
            }
            whole_result(events, id, result)
        }
        "tools/call" => {
            let tool = message["params"]["name"].as_str().unwrap_or_default();
            if state
                .tools
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|known| known["name"] == tool)
            {
                let mut text = result_text(&state.name, tool);
                text.push_str(&state.padding.lock().unwrap_or_else(PoisonError::into_inner));
                let mut result = json!({"content": [{"type": "text", "text": text}]});
                if transport == Transport::Stateless {
                    result["resultType"] = json!("complete");
                }
                let token = message["params"]["_meta"]["progressToken"].clone();
                if token.is_null() {
                    whole_result(events, id, result)
                } else {
                    streamed_result(&token, &id, &result, state.finish)
                }
            } else {
                rpc_error(id, -32602, &format!("unknown tool {tool}"))
            }
        }
        _ => rpc_error(id, -32601, "method not found"),
    }
}

fn rpc_result(id: Value, result: Value) -> Response {
    axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

/// The result as plain JSON or, with `events`, as the only message of an event stream.
fn whole_result(events: bool, id: Value, result: Value) -> Response {
    if !events {
        return rpc_result(id, result);
    }
    let message = json!({"jsonrpc": "2.0", "id": id, "result": result});
    (
        [("content-type", "text/event-stream")],
        format!("event: message\ndata: {message}\n\n"),
    )
        .into_response()
}

/// A progress notification at once, and the result when `finish` is notified.
fn streamed_result(token: &Value, id: &Value, result: &Value, finish: Arc<Notify>) -> Response {
    let event = |message: Value| Ok::<_, Infallible>(format!("data: {message}\n\n"));
    let progress = event(json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {"progressToken": token, "progress": 1},
    }));
    let result = event(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    let stream = stream::iter([progress]).chain(stream::once(async move {
        finish.notified().await;
        result
    }));
    (
        [("content-type", "text/event-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}

fn rpc_error(id: Value, code: i64, message: &str) -> Response {
    axum::Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
        .into_response()
}
