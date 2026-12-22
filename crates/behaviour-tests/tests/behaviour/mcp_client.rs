//! A minimal MCP client for the MCP behaviour tests, speaking the Streamable HTTP transport to
//! the gateway, and route configurations that put fake MCP servers behind it.

use behaviour_tests::gateway::{API_KEY_HEADER, Gateway};
use behaviour_tests::issuer::TokenIssuer;
use behaviour_tests::mcp_server::{McpServer, SESSION_HEADER, STATELESS_VERSION};
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

/// The path the MCP route serves on the gateway.
pub const GATEWAY_MCP_PATH: &str = "/mcp";

/// The protocol version the client asks for: the latest version that uses `initialize`.
pub const PROTOCOL_VERSION: &str = "2025-11-25";

/// Where the gateway publishes the protected resource metadata of [`GATEWAY_MCP_PATH`]
/// (RFC 9728, section 3.1: the well-known prefix followed by the resource's path).
pub const METADATA_PATH: &str = "/.well-known/oauth-protected-resource/mcp";

/// Strict MCP sign-in at `issuer` for tokens with `audience`, using only the settings any
/// standards-compliant authorization server needs: no `provider`, so the gateway neither proxies
/// nor rewrites the authorization server's metadata. `resource_metadata` is published as the
/// protected resource metadata.
pub fn mcp_sign_in(issuer: &TokenIssuer, audience: &str, resource_metadata: Value) -> Value {
    json!({
        "mode": "strict",
        "issuer": issuer.issuer(),
        "audiences": [audience],
        "jwks": {"url": issuer.jwks_url_from_gateway()},
        "resourceMetadata": resource_metadata,
    })
}

/// A route serving `servers` as one MCP endpoint at [`GATEWAY_MCP_PATH`], and its protected
/// resource metadata at [`METADATA_PATH`], each target named after its server, with `backend`
/// settings (such as `prefixMode`) merged into the `mcp` backend and `policies` on the route.
pub fn mcp_route(servers: &[&McpServer], backend: Value, policies: Value) -> Value {
    let targets: Vec<Value> = servers
        .iter()
        .map(|server| json!({"name": server.name(), "mcp": {"host": server.url_from_gateway()}}))
        .collect();
    let mut mcp = json!({"targets": targets});
    if let (Some(mcp), Some(extra)) = (mcp.as_object_mut(), backend.as_object()) {
        mcp.extend(extra.clone());
    }
    let mut route = json!({
        "name": "mcp",
        "matches": [
            {"path": {"exact": GATEWAY_MCP_PATH}},
            {"path": {"exact": METADATA_PATH}},
        ],
        "backends": [{"mcp": mcp}],
    });
    if !policies.is_null() {
        route["policies"] = policies;
    }
    route
}

/// One answer from the gateway: the HTTP status and headers, and the JSON-RPC message, if any.
#[derive(Debug)]
pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub message: Option<Value>,
    pub body: String,
}

impl Answer {
    /// The JSON-RPC `result`, failing the test if the answer is not a successful result.
    pub fn result(&self) -> &Value {
        let message = self
            .message
            .as_ref()
            .unwrap_or_else(|| panic!("no JSON-RPC message in {} {}", self.status, self.body));
        assert!(
            message.get("result").is_some() && message.get("error").is_none(),
            "expected a result and no error, got {message}"
        );
        &message["result"]
    }

    /// The JSON-RPC `error`, failing the test if the answer is not an error.
    pub fn error(&self) -> &Value {
        let message = self
            .message
            .as_ref()
            .unwrap_or_else(|| panic!("no JSON-RPC message in {} {}", self.status, self.body));
        assert!(
            message.get("error").is_some() && message.get("result").is_none(),
            "expected an error and no result, got {message}"
        );
        &message["error"]
    }

    /// The text of the first content block of a tool result, failing the test unless the tool
    /// succeeded.
    pub fn tool_text(&self) -> String {
        assert_ne!(
            self.result()["isError"],
            true,
            "expected a successful tool result"
        );
        self.content_text()
    }

    /// The text of the first content block of a tool result, successful or not.
    pub fn content_text(&self) -> String {
        self.result()["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// The text of a tool call the gateway refused, and the request id at its end, failing the test
    /// unless the client got it as a tool result, which is what reaches the model.
    pub fn refusal(&self) -> (String, String) {
        assert_eq!(self.result()["isError"], true, "{self:?}");
        let text = self.content_text();
        let (text, id) = text
            .rsplit_once(" Request ID: ")
            .unwrap_or_else(|| panic!("no request id in {text}"));
        (text.to_owned(), id.to_owned())
    }

    /// The code of a tool call the gateway refused.
    pub fn refusal_code(&self) -> String {
        let (text, _) = self.refusal();
        let (code, _) = text.split_once(": ").expect("a code");
        code.to_owned()
    }

    /// The names of the tools in a `tools/list` result, sorted.
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.result()["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// A response header as text.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

/// An MCP client session with the gateway, or with another MCP endpoint (see [`McpClient::at`]).
pub struct McpClient<'a> {
    client: reqwest::Client,
    endpoint: String,
    _gateway: std::marker::PhantomData<&'a Gateway>,
    token: Option<String>,
    /// An API key to send as well, or instead of a token.
    pub api_key: Option<String>,
    /// The session id the gateway handed out, once initialized.
    pub session: Option<String>,
    next_id: u64,
    stateless: bool,
    /// The protocol version of a client that is not stateless.
    version: &'static str,
}

impl<'a> McpClient<'a> {
    /// A client that sends `token` as a bearer token, if given.
    pub fn new(gateway: &'a Gateway, token: Option<&str>) -> Self {
        Self::at(
            gateway.client().clone(),
            gateway.url(GATEWAY_MCP_PATH),
            token,
        )
    }

    /// A client of the MCP endpoint at `endpoint`, sending `token` as a bearer token, if given.
    pub fn at(client: reqwest::Client, endpoint: String, token: Option<&str>) -> Self {
        Self {
            client,
            endpoint,
            _gateway: std::marker::PhantomData,
            token: token.map(str::to_owned),
            api_key: None,
            session: None,
            next_id: 1,
            stateless: false,
            version: PROTOCOL_VERSION,
        }
    }

    /// A client of `version`, one of the versions that use `initialize`.
    pub fn older(gateway: &'a Gateway, token: Option<&str>, version: &'static str) -> Self {
        Self {
            version,
            ..Self::new(gateway, token)
        }
    }

    /// A 2026-07-28 client. Each request carries its own protocol metadata.
    pub fn stateless(gateway: &'a Gateway, token: Option<&str>) -> Self {
        Self::new(gateway, token).newest()
    }

    /// The same client, speaking 2026-07-28.
    pub fn newest(self) -> Self {
        Self {
            stateless: true,
            ..self
        }
    }

    /// Starts a session: `initialize`, then `notifications/initialized`. Fails the test unless
    /// the gateway accepts both and hands out a session id.
    pub async fn connect(gateway: &'a Gateway, token: Option<&str>) -> Self {
        Self::connect_with_answers(gateway, token).await.0
    }

    /// Keep both replies so tests can check the whole handshake for disclosure.
    pub async fn connect_with_answers(
        gateway: &'a Gateway,
        token: Option<&str>,
    ) -> (Self, [Answer; 2]) {
        let mut client = Self::new(gateway, token);
        let answer = client.initialize().await;
        assert_eq!(
            answer.status,
            StatusCode::OK,
            "initialize failed: {}",
            answer.body
        );
        answer.result();
        assert!(
            client.session.as_deref().is_some_and(|id| !id.is_empty()),
            "the gateway handed out no session id"
        );
        let notified = client
            .post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        assert_eq!(
            notified.status,
            StatusCode::ACCEPTED,
            "initialized notification: {}",
            notified.body
        );
        (client, [answer, notified])
    }

    /// Sends `initialize` and keeps the session id the gateway hands out.
    pub async fn initialize(&mut self) -> Answer {
        let answer = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": self.version,
                    "capabilities": {},
                    "clientInfo": {"name": "behaviour-tests", "version": "1.0.0"},
                }),
            )
            .await;
        if let Some(session) = answer.header(SESSION_HEADER) {
            self.session = Some(session.to_owned());
        }
        answer
    }

    /// Sends a JSON-RPC request and returns the answer to it.
    pub async fn request(&mut self, method: &str, mut params: Value) -> Answer {
        let id = self.next_id;
        self.next_id += 1;
        self.add_metadata(&mut params);
        self.post(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await
    }

    /// Calls `tool` asking for progress, and returns the answer unread, so a test can see what
    /// arrives while the tool is still running.
    pub async fn call_tool_with_progress(
        &mut self,
        tool: &str,
        arguments: Value,
    ) -> reqwest::Response {
        let id = self.next_id;
        self.next_id += 1;
        let mut params =
            json!({"name": tool, "arguments": arguments, "_meta": {"progressToken": "progress"}});
        self.add_metadata(&mut params);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params}))
            .await
    }

    /// Adds the protocol metadata a 2026-07-28 request carries.
    fn add_metadata(&self, params: &mut Value) {
        if self.stateless {
            let meta = &mut params["_meta"];
            meta["io.modelcontextprotocol/protocolVersion"] = json!(STATELESS_VERSION);
            meta["io.modelcontextprotocol/clientInfo"] =
                json!({"name": "behaviour-tests", "version": "1.0.0"});
            meta["io.modelcontextprotocol/clientCapabilities"] = json!({});
        }
    }

    /// Lists the tools.
    pub async fn list_tools(&mut self) -> Answer {
        self.request("tools/list", json!({})).await
    }

    /// Calls `tool` with `arguments`.
    pub async fn call_tool(&mut self, tool: &str, arguments: Value) -> Answer {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
            .await
    }

    /// Ends the session with `DELETE`, returning the status.
    pub async fn delete(&self) -> StatusCode {
        let mut request = self.client.delete(&self.endpoint);
        request = self.with_credentials(request);
        request
            .send()
            .await
            .expect("request reaches the gateway")
            .status()
    }

    /// Posts one JSON-RPC message and reads the answer, which the gateway may send as JSON or as
    /// an event stream.
    pub async fn post(&self, message: &Value) -> Answer {
        let response = self.send(message).await;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.text().await.expect("response body is readable");
        let message = parse_message(&body, message.get("id"));
        Answer {
            status,
            headers,
            message,
            body,
        }
    }

    /// Posts one JSON-RPC message and returns the answer unread.
    async fn send(&self, message: &Value) -> reqwest::Response {
        let mut request = self
            .client
            .post(&self.endpoint)
            .header("accept", "application/json, text/event-stream")
            .json(message);
        if self.stateless {
            request = request
                .header("mcp-protocol-version", STATELESS_VERSION)
                .header("mcp-method", message["method"].as_str().expect("method"));
            if let Some(name) = message["params"]["name"].as_str() {
                request = request.header("mcp-name", name);
            }
        } else {
            request = request.header("mcp-protocol-version", self.version);
        }
        let response = self
            .with_credentials(request)
            .send()
            .await
            .expect("request reaches the gateway");
        if self.stateless {
            assert!(
                !response.headers().contains_key(SESSION_HEADER),
                "unexpected MCP session"
            );
        }
        response
    }

    fn with_credentials(&self, mut request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        if let Some(key) = &self.api_key {
            request = request.header(API_KEY_HEADER, key);
        }
        if let Some(session) = &self.session {
            request = request.header(SESSION_HEADER, session);
        }
        request
    }
}

/// Reads the JSON-RPC answer with `id` from a JSON body or from the `data` lines of an event
/// stream; a message with another id, or none, is not the answer.
fn parse_message(body: &str, id: Option<&Value>) -> Option<Value> {
    let answers = |message: &Value| id.is_none_or(|id| message.get("id") == Some(id));
    if let Ok(message) = serde_json::from_str::<Value>(body) {
        return answers(&message).then_some(message);
    }
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
        .find(answers)
}
