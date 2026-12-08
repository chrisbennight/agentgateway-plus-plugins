//! A fake Envoy external authorization (ext_authz) service, spoken over gRPC.
//!
//! agentgateway calls it before a request (route-level policy) or before each server attempt
//! (backend-level policy). Each test chooses the answer (allow, or deny with a chosen HTTP status
//! and body) and an optional delay before answering, and can read every check request received.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use envoy_types::ext_authz::v3::pb::{
    Authorization, AuthorizationServer, CheckRequest, CheckResponse, DeniedHttpResponse,
    HttpResponse, HttpStatus, OkHttpResponse,
};
use envoy_types::pb::google::rpc;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Request, Response, Status};

use crate::recording::Recorder;
use crate::{AbortOnDrop, Result, address_from_gateway, bind_any_port};

/// The answer the fake gives to each check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Allow the request.
    Allow,
    /// Deny the request; the gateway answers the caller with this HTTP status and body.
    Deny { status: u16, body: String },
}

#[derive(Clone, Debug)]
struct Behaviour {
    decision: Decision,
    delay: Duration,
}

#[derive(Clone)]
struct Service {
    behaviour: Arc<Mutex<Behaviour>>,
    checks: Recorder<CheckRequest>,
}

impl Service {
    fn behaviour(&self) -> Behaviour {
        // Updates replace the whole value, so a panic while holding the lock cannot leave it
        // half changed.
        self.behaviour
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[tonic::async_trait]
impl Authorization for Service {
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> std::result::Result<Response<CheckResponse>, Status> {
        // Record before waiting, so a test can see the call arrived even when the gateway gives
        // up before the answer.
        self.checks.push(request.into_inner());
        let behaviour = self.behaviour();
        if !behaviour.delay.is_zero() {
            tokio::time::sleep(behaviour.delay).await;
        }
        Ok(Response::new(check_response(&behaviour.decision)))
    }
}

fn check_response(decision: &Decision) -> CheckResponse {
    let mut response = CheckResponse::default();
    let mut status = rpc::Status::default();
    match decision {
        Decision::Allow => {
            status.code = tonic::Code::Ok.into();
            response.http_response = Some(HttpResponse::OkResponse(OkHttpResponse::default()));
        }
        Decision::Deny {
            status: http_status,
            body,
        } => {
            status.code = tonic::Code::PermissionDenied.into();
            let mut code = HttpStatus::default();
            code.code = i32::from(*http_status);
            let mut denied = DeniedHttpResponse::default();
            denied.status = Some(code);
            denied.body = body.clone();
            response.http_response = Some(HttpResponse::DeniedResponse(denied));
        }
    }
    response.status = Some(status);
    response
}

/// A running fake authorization service. It stops when dropped.
pub struct ExtAuthzServer {
    port: u16,
    service: Service,
    _task: AbortOnDrop,
}

impl ExtAuthzServer {
    /// Starts a service that allows every request without delay.
    pub async fn start() -> Result<Self> {
        Self::start_with(Decision::Allow, Duration::ZERO).await
    }

    /// Starts a service that gives `decision` after waiting `delay`.
    pub async fn start_with(decision: Decision, delay: Duration) -> Result<Self> {
        let (listener, port) = bind_any_port().await?;
        let service = Service {
            behaviour: Arc::new(Mutex::new(Behaviour { decision, delay })),
            checks: Recorder::default(),
        };
        let server = Server::builder().add_service(AuthorizationServer::new(service.clone()));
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

    /// The local port the service listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The `host:port` address at which the gateway container reaches this service.
    pub fn address_from_gateway(&self) -> String {
        address_from_gateway(self.port)
    }

    /// Changes the answer to later checks.
    pub fn set_decision(&self, decision: Decision) {
        self.update(|behaviour| behaviour.decision = decision);
    }

    /// Changes how long the service waits before answering later checks.
    pub fn set_delay(&self, delay: Duration) {
        self.update(|behaviour| behaviour.delay = delay);
    }

    /// Every check request received so far, oldest first.
    pub fn checks(&self) -> Vec<CheckRequest> {
        self.service.checks.all()
    }

    /// The number of check requests received so far.
    pub fn check_count(&self) -> usize {
        self.service.checks.len()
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

/// Returns the path of the request a check was made for, if present.
pub fn checked_path(check: &CheckRequest) -> Option<&str> {
    let http = check.attributes.as_ref()?.request.as_ref()?.http.as_ref()?;
    Some(http.path.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use envoy_types::pb::envoy::service::auth::v3::authorization_client::AuthorizationClient;

    #[tokio::test]
    async fn answers_with_the_chosen_decision_and_records_each_check() {
        let server = ExtAuthzServer::start().await.expect("start");
        let mut client =
            AuthorizationClient::connect(format!("http://127.0.0.1:{}", server.port()))
                .await
                .expect("connect");

        let allowed = client
            .check(CheckRequest::default())
            .await
            .expect("check")
            .into_inner();
        assert_eq!(allowed.status.expect("status").code, 0);

        server.set_decision(Decision::Deny {
            status: 429,
            body: "budget used up".to_owned(),
        });
        let denied = client
            .check(CheckRequest::default())
            .await
            .expect("check")
            .into_inner();
        assert_eq!(
            denied.status.expect("status").code,
            i32::from(tonic::Code::PermissionDenied)
        );
        match denied.http_response {
            Some(HttpResponse::DeniedResponse(response)) => {
                assert_eq!(response.status.expect("http status").code, 429);
                assert_eq!(response.body, "budget used up");
            }
            other => panic!("expected a denied response, got {other:?}"),
        }
        assert_eq!(server.check_count(), 2);
    }
}
