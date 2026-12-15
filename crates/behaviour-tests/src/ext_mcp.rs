//! A fake MCP policy service: agentgateway's `ExtMcp` gRPC service, which an `mcpGuardrails`
//! processor of kind `remote` calls.
//!
//! agentgateway calls `CheckRequest` before it forwards an MCP request and `CheckResponse` with
//! the result before it returns it. Each test chooses the answers, fixed or computed from each
//! call, and an optional delay before answering, and can read every call received.
//!
//! The messages and the service are written out here from agentgateway's
//! `crates/protos/proto/ext_mcp.proto` (package `agentgateway.dev.ext_mcp`) instead of being
//! generated, so the tests need no protocol buffer compiler. Field numbers and names follow that
//! file exactly; if a new agentgateway release changes it, update this module to match.

use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http;
use envoy_types::pb::google::protobuf::Struct;
use serde_json::Value;
use tonic::codegen::{Body, BoxFuture, StdError};
use tonic::server::{Grpc, NamedService, UnaryService};
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Code, Request, Response, Status};

use crate::recording::Recorder;
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

/// The gRPC service name agentgateway calls.
pub const SERVICE_NAME: &str = "agentgateway.dev.ext_mcp.ExtMcp";

/// One MCP request agentgateway asks about (`McpRequest`).
#[derive(Clone, PartialEq, prost::Message)]
pub struct McpRequest {
    /// The names of the servers (targets) the call goes to, without any prefix.
    #[prost(string, repeated, tag = "1")]
    pub service_names: Vec<String>,
    /// The JSON-RPC method, such as `tools/call`.
    #[prost(string, tag = "2")]
    pub method: String,
    /// The values of the processor's `metadata` expressions.
    #[prost(message, optional, tag = "3")]
    pub metadata_context: Option<Struct>,
    /// The JSON-RPC `params`, as JSON text, when the method has any.
    #[prost(bytes = "vec", optional, tag = "4")]
    pub mcp_request: Option<Vec<u8>>,
    /// The caller's HTTP request headers.
    #[prost(message, repeated, tag = "5")]
    pub headers: Vec<McpHeader>,
}

/// One MCP result agentgateway asks about before returning it (`McpResponse`).
#[derive(Clone, PartialEq, prost::Message)]
pub struct McpResponse {
    #[prost(string, repeated, tag = "1")]
    pub service_names: Vec<String>,
    #[prost(string, tag = "2")]
    pub method: String,
    #[prost(message, optional, tag = "3")]
    pub metadata_context: Option<Struct>,
    /// The JSON-RPC `result`, as JSON text.
    #[prost(bytes = "vec", tag = "4")]
    pub mcp_response: Vec<u8>,
}

/// The answer to a [`McpRequest`] (`McpRequestResult`).
#[derive(Clone, PartialEq, prost::Message)]
pub struct McpRequestResult {
    #[prost(oneof = "Outcome", tags = "1, 2, 3")]
    pub result: Option<Outcome>,
    #[prost(message, optional, tag = "4")]
    pub header_mutation: Option<HeaderMutation>,
    #[prost(message, optional, tag = "5")]
    pub metadata: Option<Struct>,
}

/// The answer to a [`McpResponse`] (`McpResponseResult`).
#[derive(Clone, PartialEq, prost::Message)]
pub struct McpResponseResult {
    #[prost(oneof = "Outcome", tags = "1, 2, 3")]
    pub result: Option<Outcome>,
}

/// Pass, replace the body, or refuse (the `result` oneof of both answers).
#[derive(Clone, PartialEq, prost::Oneof)]
pub enum Outcome {
    #[prost(message, tag = "1")]
    Pass(Pass),
    /// The replacement `params` or `result`, as JSON text.
    #[prost(bytes = "vec", tag = "2")]
    Mutated(Vec<u8>),
    #[prost(message, tag = "3")]
    Error(AuthorizationError),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Pass {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HeaderMutation {
    #[prost(message, repeated, tag = "1")]
    pub set: Vec<McpHeader>,
    #[prost(string, repeated, tag = "2")]
    pub remove: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct McpHeader {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(bytes = "vec", tag = "2")]
    pub value: Vec<u8>,
}

/// A refusal. `code` is one of the `ERROR_*` constants.
#[derive(Clone, PartialEq, prost::Message)]
pub struct AuthorizationError {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(string, tag = "2")]
    pub reason: String,
    #[prost(bytes = "vec", optional, tag = "3")]
    pub mcp_error: Option<Vec<u8>>,
}

/// `AuthorizationError.Code.PERMISSION_DENIED`.
pub const ERROR_PERMISSION_DENIED: i32 = 1;

/// What the fake answers to a request check.
#[derive(Clone, Debug)]
pub enum RequestVerdict {
    /// Let the request go on unchanged.
    Pass,
    /// Let it go on, setting these headers on the request sent to the MCP server.
    PassWithHeaders(Vec<(String, String)>),
    /// Replace the request's `params` with this value.
    Mutate(Value),
    /// Refuse with `PERMISSION_DENIED` and this reason.
    Deny(String),
    /// Answer with a gRPC error instead of a result.
    Fail,
}

/// What the fake answers to a response check.
#[derive(Clone, Debug)]
pub enum ResponseVerdict {
    /// Return the result unchanged.
    Pass,
    /// Return this value as the result instead.
    Mutate(Value),
    /// Refuse with `PERMISSION_DENIED` and this reason.
    Deny(String),
}

type RequestAnswer = Arc<dyn Fn(&McpRequest) -> RequestVerdict + Send + Sync>;
type ResponseAnswer = Arc<dyn Fn(&McpResponse) -> ResponseVerdict + Send + Sync>;

#[derive(Clone)]
struct Behaviour {
    request: RequestAnswer,
    response: ResponseAnswer,
    delay: Duration,
}

#[derive(Clone)]
struct Service {
    behaviour: Arc<Mutex<Behaviour>>,
    requests: Recorder<McpRequest>,
    responses: Recorder<McpResponse>,
}

impl Service {
    fn behaviour(&self) -> Behaviour {
        // Every update is a single assignment, so a panic while holding the lock cannot leave the
        // value half changed.
        self.behaviour
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn check_request(
        &self,
        call: McpRequest,
    ) -> std::result::Result<McpRequestResult, Status> {
        let behaviour = self.behaviour();
        let verdict = (behaviour.request)(&call);
        // Record before waiting, so a test can see the call arrived even when the gateway gives
        // up before the answer.
        self.requests.push(call);
        if !behaviour.delay.is_zero() {
            tokio::time::sleep(behaviour.delay).await;
        }
        let mut answer = McpRequestResult::default();
        answer.result = Some(match verdict {
            RequestVerdict::Pass => Outcome::Pass(Pass {}),
            RequestVerdict::PassWithHeaders(headers) => {
                answer.header_mutation = Some(HeaderMutation {
                    set: headers
                        .into_iter()
                        .map(|(key, value)| McpHeader {
                            key,
                            value: value.into_bytes(),
                        })
                        .collect(),
                    remove: Vec::new(),
                });
                Outcome::Pass(Pass {})
            }
            RequestVerdict::Mutate(params) => Outcome::Mutated(params.to_string().into_bytes()),
            RequestVerdict::Deny(reason) => denied(reason),
            RequestVerdict::Fail => return Err(Status::internal("the policy service failed")),
        });
        Ok(answer)
    }

    async fn check_response(
        &self,
        call: McpResponse,
    ) -> std::result::Result<McpResponseResult, Status> {
        let behaviour = self.behaviour();
        let verdict = (behaviour.response)(&call);
        self.responses.push(call);
        if !behaviour.delay.is_zero() {
            tokio::time::sleep(behaviour.delay).await;
        }
        let result = match verdict {
            ResponseVerdict::Pass => Outcome::Pass(Pass {}),
            ResponseVerdict::Mutate(result) => Outcome::Mutated(result.to_string().into_bytes()),
            ResponseVerdict::Deny(reason) => denied(reason),
        };
        Ok(McpResponseResult {
            result: Some(result),
        })
    }
}

fn denied(reason: String) -> Outcome {
    Outcome::Error(AuthorizationError {
        code: ERROR_PERMISSION_DENIED,
        reason,
        mcp_error: None,
    })
}

/// A running fake MCP policy service. It stops when dropped.
pub struct ExtMcpServer {
    port: u16,
    service: Service,
    _task: AbortOnDrop,
}

impl ExtMcpServer {
    /// Starts a service that passes every request and response without delay.
    pub async fn start() -> Result<Self> {
        let (listener, port) = bind_any_port().await?;
        let service = Service {
            behaviour: Arc::new(Mutex::new(Behaviour {
                request: Arc::new(|_| RequestVerdict::Pass),
                response: Arc::new(|_| ResponseVerdict::Pass),
                delay: Duration::ZERO,
            })),
            requests: Recorder::default(),
            responses: Recorder::default(),
        };
        let server = Server::builder().add_service(ExtMcpService(service.clone()));
        let task = tokio::spawn(async move {
            // The server only stops when the test drops it, so a serve error means checks fail
            // and the test reports that.
            let _ = server
                .serve_with_incoming(TcpIncoming::from(listener))
                .await;
        });
        Ok(Self {
            port,
            service,
            _task: AbortOnDrop(task),
        })
    }

    /// The `host:port` address at which the gateway container reaches the service.
    pub fn address_from_gateway(&self) -> String {
        address_from_gateway(self.port)
    }

    /// Answers each request check with what `answer` returns for it.
    pub fn answer_requests_with(
        &self,
        answer: impl Fn(&McpRequest) -> RequestVerdict + Send + Sync + 'static,
    ) {
        self.update(|behaviour| behaviour.request = Arc::new(answer));
    }

    /// Answers each response check with what `answer` returns for it.
    pub fn answer_responses_with(
        &self,
        answer: impl Fn(&McpResponse) -> ResponseVerdict + Send + Sync + 'static,
    ) {
        self.update(|behaviour| behaviour.response = Arc::new(answer));
    }

    /// Waits `delay` before every answer.
    pub fn set_delay(&self, delay: Duration) {
        self.update(|behaviour| behaviour.delay = delay);
    }

    /// Every request check received, in order.
    pub fn requests(&self) -> Vec<McpRequest> {
        self.service.requests.all()
    }

    /// Every response check received, in order.
    pub fn responses(&self) -> Vec<McpResponse> {
        self.service.responses.all()
    }

    fn update(&self, change: impl FnOnce(&mut Behaviour)) {
        let mut behaviour = self
            .service
            .behaviour
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        change(&mut behaviour);
    }
}

impl McpRequest {
    /// The `params` as JSON, or `Value::Null` when there are none or they are not JSON.
    pub fn params(&self) -> Value {
        self.mcp_request
            .as_deref()
            .and_then(|bytes| serde_json::from_slice(bytes).ok())
            .unwrap_or(Value::Null)
    }

    /// The first value of the caller's header `name`, as text.
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|header| header.key.eq_ignore_ascii_case(name))
            .map(|header| String::from_utf8_lossy(&header.value).into_owned())
    }

    /// The `metadata_context` as JSON.
    pub fn metadata(&self) -> Value {
        struct_to_json(self.metadata_context.as_ref())
    }
}

impl McpResponse {
    /// The `result` as JSON, or `Value::Null` when it is not JSON.
    pub fn result(&self) -> Value {
        serde_json::from_slice(&self.mcp_response).unwrap_or(Value::Null)
    }
}

/// Converts an optional protocol buffer `Struct` to JSON, `Value::Null` when absent.
fn struct_to_json(value: Option<&Struct>) -> Value {
    value.map_or(Value::Null, crate::ext_authz::struct_to_json)
}

/// The gRPC service, routing the two methods to [`Service`] the way generated code would.
#[derive(Clone)]
struct ExtMcpService(Service);

impl NamedService for ExtMcpService {
    const NAME: &'static str = SERVICE_NAME;
}

struct CheckRequestMethod(Service);

impl UnaryService<McpRequest> for CheckRequestMethod {
    type Response = McpRequestResult;
    type Future = BoxFuture<Response<McpRequestResult>, Status>;

    fn call(&mut self, request: Request<McpRequest>) -> Self::Future {
        let service = self.0.clone();
        Box::pin(async move {
            service
                .check_request(request.into_inner())
                .await
                .map(Response::new)
        })
    }
}

struct CheckResponseMethod(Service);

impl UnaryService<McpResponse> for CheckResponseMethod {
    type Response = McpResponseResult;
    type Future = BoxFuture<Response<McpResponseResult>, Status>;

    fn call(&mut self, request: Request<McpResponse>) -> Self::Future {
        let service = self.0.clone();
        Box::pin(async move {
            service
                .check_response(request.into_inner())
                .await
                .map(Response::new)
        })
    }
}

impl<B> tonic::codegen::Service<http::Request<B>> for ExtMcpService
where
    B: Body + Send + 'static,
    B::Error: Into<StdError> + Send + 'static,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Infallible>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<std::result::Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        let service = self.0.clone();
        let path = request.uri().path().to_owned();
        Box::pin(async move {
            let response = if path == format!("/{SERVICE_NAME}/CheckRequest") {
                Grpc::new(tonic_prost::ProstCodec::default())
                    .unary(CheckRequestMethod(service), request)
                    .await
            } else if path == format!("/{SERVICE_NAME}/CheckResponse") {
                Grpc::new(tonic_prost::ProstCodec::default())
                    .unary(CheckResponseMethod(service), request)
                    .await
            } else {
                Status::new(Code::Unimplemented, "unknown method").into_http()
            };
            Ok(response)
        })
    }
}
