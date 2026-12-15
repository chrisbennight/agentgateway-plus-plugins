//! A fake MCP policy service: agentgateway's `ExtMcp` gRPC service, which an `mcpGuardrails`
//! processor of kind `remote` calls.
//!
//! agentgateway calls `CheckRequest` before it forwards an MCP request and `CheckResponse` with
//! the result before it returns it. Each test chooses the answers, fixed or computed from each
//! call, and an optional delay before answering, and can read every call received.
//!
//! The messages and the gRPC plumbing are the companion service's own
//! ([`companion::mcp::wire`]), so the fake and the real hook speak exactly the same protocol.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tonic::Status;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;

use crate::recording::Recorder;
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

pub use companion::mcp::wire::{
    AuthorizationError, ERROR_PERMISSION_DENIED, HeaderMutation, McpHeader, McpRequest,
    McpRequestResult, McpResponse, McpResponseResult, Outcome, Pass, SERVICE_NAME,
};
use companion::mcp::wire::{ExtMcp, ExtMcpService};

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
}

impl ExtMcp for Service {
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
        let server = Server::builder().add_service(ExtMcpService::new(Arc::new(service.clone())));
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
