//! A fake MCP server that speaks the Streamable HTTP transport.
//!
//! It serves a list of tools at [`MCP_PATH`]. The stateless server uses `server/discover`.
//! The legacy server requires a session ID from `initialize`. The default historical fixture
//! answers `initialize` with a new session ID but does not require it. The server accepts
//! notifications with 202, lists its tools, and answers each tool call with a text naming the
//! server and the tool, so a test can tell which server ran it. Answers are plain JSON
//! (`application/json`), which the transport allows in place of an event stream. It records
//! every request, including session deletions, so a test can check which headers, credentials,
//! and session ids reached it.

use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Value, json};

use crate::recording::{RecordedRequest, Recorder};
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

/// The path the server listens on.
pub const MCP_PATH: &str = "/mcp";

/// The header that carries the session id in the Streamable HTTP transport.
pub const SESSION_HEADER: &str = "mcp-session-id";
pub const STATELESS_VERSION: &str = "2026-07-28";

#[derive(Clone, Copy, PartialEq)]
pub enum Transport {
    /// Loose handshake rules used by the historical gateway behaviour tests.
    Historical,
    Stateless,
    /// Refuses discovery and requires an initialized session for subsequent requests.
    Legacy,
}

#[derive(Clone)]
struct ServerState {
    name: String,
    tools: Arc<Mutex<Vec<Value>>>,
    requests: Recorder<RecordedRequest>,
    sessions: Arc<Mutex<u32>>,
    transport: Transport,
}

/// A running fake MCP server. It stops when dropped.
pub struct McpServer {
    port: u16,
    name: String,
    tools: Arc<Mutex<Vec<Value>>>,
    requests: Recorder<RecordedRequest>,
    _task: AbortOnDrop,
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
            requests: Recorder::default(),
            sessions: Arc::default(),
            transport,
        };
        let requests = state.requests.clone();
        let tools = state.tools.clone();
        let app = Router::new()
            .route(MCP_PATH, any(serve))
            // How large a call may be is the gateway's to decide, so the server takes any size.
            .layer(DefaultBodyLimit::disable())
            .with_state(state);
        let task = tokio::spawn(async move {
            // The server only stops when the test drops it, so a serve error means the gateway
            // cannot reach it and the test reports that.
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            port,
            name: name.to_owned(),
            tools,
            requests,
            _task: AbortOnDrop(task),
        })
    }

    pub fn set_tools(&self, tools: Vec<Value>) {
        *self.tools.lock().unwrap_or_else(PoisonError::into_inner) = tools;
    }

    /// The server's name, which appears in every tool result.
    pub fn name(&self) -> &str {
        &self.name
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
        self.requests.all()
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
        result_text(&self.name, tool)
    }
}

fn result_text(server: &str, tool: &str) -> String {
    format!("{tool} ran on {server}")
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
    match state.transport {
        Transport::Historical => {}
        Transport::Stateless => {
            if headers.contains_key(SESSION_HEADER)
                || headers
                    .get("mcp-protocol-version")
                    .and_then(|h| h.to_str().ok())
                    != Some(STATELESS_VERSION)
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
        Transport::Legacy => {}
    }
    if id.is_null() {
        // Notifications get no answer.
        return StatusCode::ACCEPTED.into_response();
    }
    match rpc_method {
        "initialize" => {
            let version = message["params"]["protocolVersion"].clone();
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
            if state.transport == Transport::Stateless {
                rpc_result(
                    id,
                    json!({"resultType":"complete", "tools": tools, "ttlMs":0, "cacheScope":"private"}),
                )
            } else {
                rpc_result(id, json!({"tools": tools}))
            }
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
                let text = result_text(&state.name, tool);
                let mut result = json!({"content": [{"type": "text", "text": text}]});
                if state.transport == Transport::Stateless {
                    result["resultType"] = json!("complete");
                }
                rpc_result(id, result)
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

fn rpc_error(id: Value, code: i64, message: &str) -> Response {
    axum::Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
        .into_response()
}
