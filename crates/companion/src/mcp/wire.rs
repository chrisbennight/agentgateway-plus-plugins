//! agentgateway's MCP policy service protocol (`ExtMcp`), which an `mcpGuardrails` processor of
//! kind `remote` calls over gRPC.
//!
//! agentgateway calls `CheckRequest` before it forwards an MCP request and `CheckResponse` with
//! the result before it returns it. The messages and the service are written out here from
//! agentgateway's `crates/protos/proto/ext_mcp.proto` (package `agentgateway.dev.ext_mcp`)
//! instead of being generated, so the build needs no protocol buffer compiler. Field numbers and
//! names follow that file exactly; if a new agentgateway release changes it, update this module
//! to match.

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::http;
use envoy_types::pb::google::protobuf::Struct;
use serde_json::Value;
use tonic::codegen::{Body, BoxFuture, StdError};
use tonic::server::{Grpc, NamedService, UnaryService};
use tonic::{Code, Request, Response, Status};

use crate::check::service::MAX_CHECK_BYTES;

/// The gRPC service name agentgateway calls.
pub const SERVICE_NAME: &str = "agentgateway.dev.ext_mcp.ExtMcp";

/// One MCP request agentgateway asks about (`McpRequest`).
#[derive(Clone, PartialEq, prost::Message)]
pub struct McpRequest {
    /// The names of the servers (targets) the call goes to, without any prefix: exactly one for
    /// a call to one server, such as `tools/call`, and every server for a list.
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

/// `AuthorizationError.Code.PERMISSION_DENIED`. agentgateway answers a refused tool call with a
/// tool result marked `isError` whose text is the reason, and other refused requests with the
/// JSON-RPC error -32001.
pub const ERROR_PERMISSION_DENIED: i32 = 1;

impl McpRequest {
    /// The first value of the caller's header `name`, as text, if it is UTF-8.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|header| header.key.eq_ignore_ascii_case(name))
            .and_then(|header| std::str::from_utf8(&header.value).ok())
    }

    /// The `params` as JSON, or `Value::Null` when there are none or they are not JSON.
    pub fn params(&self) -> Value {
        self.mcp_request
            .as_deref()
            .and_then(|bytes| serde_json::from_slice(bytes).ok())
            .unwrap_or(Value::Null)
    }

    /// The `metadata_context` as JSON, `Value::Null` when absent.
    pub fn metadata(&self) -> Value {
        metadata_json(self.metadata_context.as_ref())
    }
}

impl McpResponse {
    /// The `result` as JSON, or `Value::Null` when it is not JSON.
    pub fn result(&self) -> Value {
        serde_json::from_slice(&self.mcp_response).unwrap_or(Value::Null)
    }

    /// The `metadata_context` as JSON, `Value::Null` when absent.
    pub fn metadata(&self) -> Value {
        metadata_json(self.metadata_context.as_ref())
    }
}

fn metadata_json(metadata: Option<&Struct>) -> Value {
    metadata.map_or(Value::Null, |metadata| {
        Value::Object(crate::check::input::struct_to_json(metadata))
    })
}

/// A refusal answer with `reason` as its text.
pub fn refusal(reason: &str) -> Outcome {
    Outcome::Error(AuthorizationError {
        code: ERROR_PERMISSION_DENIED,
        reason: reason.to_owned(),
        mcp_error: None,
    })
}

/// What answers agentgateway's two checks.
pub trait ExtMcp: Send + Sync + 'static {
    fn check_request(
        &self,
        request: McpRequest,
    ) -> impl Future<Output = Result<McpRequestResult, Status>> + Send;

    fn check_response(
        &self,
        response: McpResponse,
    ) -> impl Future<Output = Result<McpResponseResult, Status>> + Send;
}

/// The gRPC service around an [`ExtMcp`], routing the two methods the way generated code would.
///
/// A request carries all of a call's arguments, and a response a whole tool list, so the size of the
/// messages it takes matters. Unless told otherwise it takes those the model check takes.
pub struct ExtMcpService<T> {
    inner: Arc<T>,
    max_message_bytes: usize,
}

impl<T> ExtMcpService<T> {
    pub fn new(inner: Arc<T>) -> Self {
        Self {
            inner,
            max_message_bytes: MAX_CHECK_BYTES,
        }
    }

    pub fn max_message_bytes(self, max_message_bytes: usize) -> Self {
        Self {
            max_message_bytes,
            ..self
        }
    }
}

impl<T> Clone for ExtMcpService<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            max_message_bytes: self.max_message_bytes,
        }
    }
}

impl<T> NamedService for ExtMcpService<T> {
    const NAME: &'static str = SERVICE_NAME;
}

struct CheckRequestMethod<T>(Arc<T>);

impl<T: ExtMcp> UnaryService<McpRequest> for CheckRequestMethod<T> {
    type Response = McpRequestResult;
    type Future = BoxFuture<Response<McpRequestResult>, Status>;

    fn call(&mut self, request: Request<McpRequest>) -> Self::Future {
        let inner = self.0.clone();
        Box::pin(async move {
            inner
                .check_request(request.into_inner())
                .await
                .map(Response::new)
        })
    }
}

struct CheckResponseMethod<T>(Arc<T>);

impl<T: ExtMcp> UnaryService<McpResponse> for CheckResponseMethod<T> {
    type Response = McpResponseResult;
    type Future = BoxFuture<Response<McpResponseResult>, Status>;

    fn call(&mut self, request: Request<McpResponse>) -> Self::Future {
        let inner = self.0.clone();
        Box::pin(async move {
            inner
                .check_response(request.into_inner())
                .await
                .map(Response::new)
        })
    }
}

impl<T, B> tonic::codegen::Service<http::Request<B>> for ExtMcpService<T>
where
    T: ExtMcp,
    B: Body + Send + 'static,
    B::Error: Into<StdError> + Send + 'static,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Infallible>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        let Self {
            inner,
            max_message_bytes,
        } = self.clone();
        let path = request.uri().path().to_owned();
        Box::pin(async move {
            let response = if path == format!("/{SERVICE_NAME}/CheckRequest") {
                Grpc::new(tonic_prost::ProstCodec::default())
                    .max_decoding_message_size(max_message_bytes)
                    .unary(CheckRequestMethod(inner), request)
                    .await
            } else if path == format!("/{SERVICE_NAME}/CheckResponse") {
                Grpc::new(tonic_prost::ProstCodec::default())
                    .max_decoding_message_size(max_message_bytes)
                    .unary(CheckResponseMethod(inner), request)
                    .await
            } else {
                Status::new(Code::Unimplemented, "unknown method").into_http()
            };
            // A message over the limit is refused before the hook sees it, so it is logged here.
            if let Some(status) = Status::from_header_map(response.headers())
                && status.code() == Code::OutOfRange
            {
                tracing::warn!(
                    error = status.message(),
                    "a message from the gateway is over mcp.max_message_bytes; refusing the MCP request"
                );
            }
            Ok(response)
        })
    }
}
