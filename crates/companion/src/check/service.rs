//! The Envoy external authorization (`ext_authz`) gRPC service agentgateway calls for both
//! checks.

use std::sync::Arc;
use std::time::{Instant, SystemTime};

use envoy_types::ext_authz::v3::pb::{
    Authorization, AuthorizationServer, CheckRequest, CheckResponse, DeniedHttpResponse,
    HttpResponse, HttpStatus, OkHttpResponse,
};
use envoy_types::pb::envoy::config::core::v3::header_value_option::HeaderAppendAction;
use envoy_types::pb::envoy::config::core::v3::{HeaderValue, HeaderValueOption};
use envoy_types::pb::google::rpc;
use tonic::{Request, Response, Status};

use crate::check::input::CheckInput;
use crate::check::pipeline::{
    Answer, AuditStage, BudgetStage, IdentityStage, Pipeline, PolicyStage, Refusal,
};
use crate::metrics::{Metrics, Stage};

/// Checks slower than this are logged, to explain slow answers.
const SLOW_CHECK: std::time::Duration = std::time::Duration::from_millis(100);

/// The gRPC service around a [`Pipeline`].
pub struct CheckService<I, P, B, A> {
    pipeline: Arc<Pipeline<I, P, B, A>>,
    metrics: Arc<Metrics>,
}

impl<I, P, B, A> CheckService<I, P, B, A> {
    pub fn new(pipeline: Arc<Pipeline<I, P, B, A>>, metrics: Arc<Metrics>) -> Self {
        Self { pipeline, metrics }
    }

    /// The service, ready to add to a tonic server.
    pub fn into_server(self) -> AuthorizationServer<Self>
    where
        Self: Authorization,
    {
        AuthorizationServer::new(self)
    }
}

#[tonic::async_trait]
impl<I, P, B, A> Authorization for CheckService<I, P, B, A>
where
    I: IdentityStage,
    P: PolicyStage,
    B: BudgetStage,
    A: AuditStage,
{
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> Result<Response<CheckResponse>, Status> {
        let started = Instant::now();
        let input = match CheckInput::read(request.get_ref()) {
            Ok(input) => input,
            Err(error) => {
                // A fault in the gateway's configuration: nothing identifies the check, so there
                // is nothing to file an audit record under.
                self.metrics.count_stage_error(Stage::Request);
                tracing::warn!(%error, "cannot read the check request; refusing");
                return Ok(Response::new(denied(&Refusal::failed(
                    "the check request cannot be read",
                ))));
            }
        };
        let outcome = self.pipeline.check(&input, SystemTime::now()).await;
        let elapsed = started.elapsed();
        if let Some(stage) = outcome.failed_stage {
            self.metrics.count_stage_error(stage);
        }
        self.metrics
            .count_check(input.point.metric(), outcome.outcome, elapsed.as_secs_f64());
        if elapsed > SLOW_CHECK {
            tracing::warn!(
                point = input.point.metric().name(),
                took = ?elapsed,
                "slow check"
            );
        }
        Ok(Response::new(match &outcome.answer {
            Answer::Allow { set, remove } => allowed(set, remove),
            Answer::Refuse(refusal) => denied(refusal),
        }))
    }
}

/// An allowing answer that sets `set` (replacing any value the caller sent) and removes `remove`.
pub fn allowed(set: &[(String, String)], remove: &[String]) -> CheckResponse {
    let mut ok = OkHttpResponse::default();
    ok.headers = header_options(set);
    ok.headers_to_remove = remove.to_vec();
    let mut status = rpc::Status::default();
    status.code = tonic::Code::Ok.into();
    let mut response = CheckResponse::default();
    response.status = Some(status);
    response.http_response = Some(HttpResponse::OkResponse(ok));
    response
}

/// A refusing answer: the gateway answers the caller with the refusal's status, body, and
/// headers.
pub fn denied(refusal: &Refusal) -> CheckResponse {
    let mut code = HttpStatus::default();
    code.code = i32::from(refusal.status);
    let mut denied = DeniedHttpResponse::default();
    denied.status = Some(code);
    denied.body = refusal.body.to_string();
    let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    headers.extend(refusal.headers.iter().cloned());
    denied.headers = header_options(&headers);
    let mut status = rpc::Status::default();
    status.code = tonic::Code::PermissionDenied.into();
    let mut response = CheckResponse::default();
    response.status = Some(status);
    response.http_response = Some(HttpResponse::DeniedResponse(denied));
    response
}

/// Headers that replace any header of the same name, so a caller cannot slip in its own value
/// next to the service's.
fn header_options(headers: &[(String, String)]) -> Vec<HeaderValueOption> {
    headers
        .iter()
        .map(|(key, value)| {
            let mut header = HeaderValue::default();
            header.key.clone_from(key);
            header.value.clone_from(value);
            let mut option = HeaderValueOption::default();
            option.header = Some(header);
            option.append_action = HeaderAppendAction::OverwriteIfExistsOrAdd.into();
            option
        })
        .collect()
}
