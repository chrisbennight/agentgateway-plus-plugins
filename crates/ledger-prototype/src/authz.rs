//! The authorization checks agentgateway calls over gRPC (Envoy `ext_authz`).
//!
//! PROTOTYPE: this answers only budget questions. The companion service will also ask the Cedar
//! policy service, create users and teams, and handle API keys.
//!
//! agentgateway calls the same service twice per request. The policies tell the two calls apart
//! with a static context value `stage`: `route` for the check before a backend is chosen, and
//! `backend` for the check before each server attempt. Both read the caller's identity from the
//! check's metadata (namespace [`METADATA_NAMESPACE`]: `iss`, `sub`, `team`, `org` from the access
//! token), check every budget that applies, and write an audit record before answering. The route
//! check also hands out the request id that links the later checks and the cost report.
//!
//! Every failure refuses the request: missing identity, a missing request id, a database error, or
//! running out of time.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use deadpool_postgres::Pool;
use envoy_types::ext_authz::v3::pb::{
    Authorization, CheckRequest, CheckResponse, DeniedHttpResponse, HttpResponse, HttpStatus,
    OkHttpResponse,
};
use envoy_types::pb::envoy::config::core::v3::header_value_option::HeaderAppendAction;
use envoy_types::pb::envoy::config::core::v3::{HeaderValue, HeaderValueOption};
use envoy_types::pb::google::protobuf::value::Kind;
use envoy_types::pb::google::rpc;
use tonic::{Request, Response, Status};

use crate::audit::{AuditLog, AuditRecord, Stage};
use crate::money::format_dollars;
use crate::period::rfc3339;
use crate::stats::Stats;
use crate::store::{self, BudgetState, Identity};
use crate::{Error, REQUEST_ID_HEADER};

/// The metadata namespace the gateway's policies put the caller's identity in.
pub const METADATA_NAMESPACE: &str = "agw_plus";

/// Checks slower than this are logged with where the time went, to explain slow answers.
const SLOW_CHECK: Duration = Duration::from_millis(100);

/// The check service.
#[derive(Clone)]
pub struct Checks {
    pub pool: Pool,
    pub audit: AuditLog,
    pub stats: Arc<Stats>,
    /// How long a check may take before it refuses. Kept below the gateway's own timeout, so the
    /// caller gets this service's refusal rather than the gateway's.
    pub deadline: Duration,
}

#[tonic::async_trait]
impl Authorization for Checks {
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> Result<Response<CheckResponse>, Status> {
        let request = request.into_inner();
        let answer = match tokio::time::timeout(self.deadline, self.decide(&request)).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(error)) => {
                self.stats.count_check_failure();
                tracing::warn!(%error, "check failed; refusing");
                unavailable()
            }
            Err(_) => {
                self.stats.count_check_failure();
                tracing::warn!(deadline = ?self.deadline, "check ran out of time; refusing");
                unavailable()
            }
        };
        Ok(Response::new(answer))
    }
}

impl Checks {
    async fn decide(&self, request: &CheckRequest) -> Result<CheckResponse, Error> {
        let recorded_at = SystemTime::now();
        let started = Instant::now();
        let stage = match context_value(request, "stage") {
            Some("route") => Stage::Route,
            Some("backend") => Stage::Backend,
            other => {
                return Err(format!("the policy sent no known stage: {other:?}").into());
            }
        };
        let request_id = match stage {
            Stage::Route => new_request_id()?,
            Stage::Backend => header(request, REQUEST_ID_HEADER)
                .filter(|id| !id.is_empty())
                .ok_or("the backend check carries no request id")?
                .to_owned(),
        };
        let mut record = AuditRecord {
            recorded_at,
            request_id: request_id.clone(),
            stage,
            user: None,
            team: None,
            org: None,
            allowed: false,
            reason: String::new(),
        };
        let Some(identity) = identity(request) else {
            record.reason = "no identity in the check".to_owned();
            self.audit.record(record).await?;
            self.stats.count_refusal(stage);
            return Ok(denied(
                403,
                &error_body("forbidden", "The request carries no usable identity."),
                &[],
            ));
        };
        record.user = Some(identity.user.clone());
        record.team = Some(identity.team.clone());
        record.org = Some(identity.org.clone());

        let budgets =
            store::budgets_for(&self.pool, &identity, store::epoch_seconds(recorded_at)).await?;
        let budgets_read = started.elapsed();
        // When several budgets are used up, the caller must wait for the last of them to reset.
        let blocking = budgets
            .iter()
            .filter(|budget| budget.used_up())
            .max_by_key(|budget| budget.resets_at());
        let answer = match blocking {
            None => {
                record.allowed = true;
                record.reason = format!("{} budgets have money left", budgets.len());
                match stage {
                    Stage::Route => allowed(&[(REQUEST_ID_HEADER, &request_id)]),
                    Stage::Backend => allowed(&[]),
                }
            }
            Some(budget) => {
                record.reason = format!("budget {} used up", budget.id);
                refusal(budget, recorded_at)
            }
        };
        let allowed = record.allowed;
        self.audit.record(record).await?;
        let total = started.elapsed();
        if total > SLOW_CHECK {
            tracing::warn!(?budgets_read, audit_write = ?(total - budgets_read), "slow check");
        }
        if allowed {
            self.stats.count_allow(stage);
        } else {
            self.stats.count_refusal(stage);
        }
        Ok(answer)
    }
}

/// The 429 refusal naming the budget that is used up, its period, and when it resets.
fn refusal(budget: &BudgetState, now: SystemTime) -> CheckResponse {
    let resets_at = budget.resets_at();
    let wait = (resets_at - store::epoch_seconds(now)).max(1);
    let message = format!(
        "The {} budget of {} per {} for {} is used up. It resets at {}.",
        budget.owner_kind.name(),
        format_dollars(budget.limit_nanos),
        budget.period.name(),
        budget.owner_id,
        rfc3339(resets_at),
    );
    let body = serde_json::json!({"error": {
        "type": "budget_exceeded",
        "message": message,
        "budget": {
            "owner": budget.owner_kind.name(),
            "period": budget.period.name(),
            "limit": format_dollars(budget.limit_nanos),
            "resets_at": rfc3339(resets_at),
        },
    }});
    denied(
        429,
        &body.to_string(),
        &[("retry-after", &wait.to_string())],
    )
}

/// The refusal when the ledger cannot decide, for example because Postgres is unavailable.
fn unavailable() -> CheckResponse {
    denied(
        503,
        &error_body(
            "budget_check_unavailable",
            "Budgets cannot be checked right now, so the request is refused. Try again shortly.",
        ),
        &[("retry-after", "1")],
    )
}

fn error_body(kind: &str, message: &str) -> String {
    serde_json::json!({"error": {"type": kind, "message": message}}).to_string()
}

/// The caller's identity from the check's metadata, if it is complete.
fn identity(request: &CheckRequest) -> Option<Identity> {
    let fields = &request
        .attributes
        .as_ref()?
        .metadata_context
        .as_ref()?
        .filter_metadata
        .get(METADATA_NAMESPACE)?
        .fields;
    let text = |name: &str| match fields.get(name)?.kind.as_ref()? {
        Kind::StringValue(value) if !value.is_empty() => Some(value.as_str()),
        _ => None,
    };
    Some(Identity {
        user: format!("{}#{}", text("iss")?, text("sub")?),
        team: text("team")?.to_owned(),
        org: text("org")?.to_owned(),
    })
}

fn context_value<'a>(request: &'a CheckRequest, key: &str) -> Option<&'a str> {
    request
        .attributes
        .as_ref()?
        .context_extensions
        .get(key)
        .map(String::as_str)
}

fn header<'a>(request: &'a CheckRequest, name: &str) -> Option<&'a str> {
    let http = request
        .attributes
        .as_ref()?
        .request
        .as_ref()?
        .http
        .as_ref()?;
    http.headers.get(name).map(String::as_str)
}

/// A random 128-bit id written as 32 lowercase hexadecimal digits.
fn new_request_id() -> Result<String, Error> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn allowed(headers: &[(&str, &str)]) -> CheckResponse {
    let mut ok = OkHttpResponse::default();
    ok.headers = header_options(headers);
    let mut status = rpc::Status::default();
    status.code = tonic::Code::Ok.into();
    let mut response = CheckResponse::default();
    response.status = Some(status);
    response.http_response = Some(HttpResponse::OkResponse(ok));
    response
}

fn denied(http_status: u16, body: &str, headers: &[(&str, &str)]) -> CheckResponse {
    let mut code = HttpStatus::default();
    code.code = i32::from(http_status);
    let mut denied = DeniedHttpResponse::default();
    denied.status = Some(code);
    denied.body = body.to_owned();
    let mut all_headers = vec![("content-type", "application/json")];
    all_headers.extend_from_slice(headers);
    denied.headers = header_options(&all_headers);
    let mut status = rpc::Status::default();
    status.code = tonic::Code::PermissionDenied.into();
    let mut response = CheckResponse::default();
    response.status = Some(status);
    response.http_response = Some(HttpResponse::DeniedResponse(denied));
    response
}

/// Headers that replace any header of the same name, so a caller cannot slip in its own request
/// id next to the one handed out.
fn header_options(headers: &[(&str, &str)]) -> Vec<HeaderValueOption> {
    headers
        .iter()
        .map(|(key, value)| {
            let mut header = HeaderValue::default();
            header.key = (*key).to_owned();
            header.value = (*value).to_owned();
            let mut option = HeaderValueOption::default();
            option.header = Some(header);
            option.append_action = HeaderAppendAction::OverwriteIfExistsOrAdd.into();
            option
        })
        .collect()
}
