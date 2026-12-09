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
//! running out of time. When a check fails after queuing an allow record, a refusal record for
//! the same request follows it, so the audit log ends with what the caller received.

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

use crate::audit::{AuditLog, AuditRecord, Cancelled, Stage, Ticket};
use crate::money::format_dollars;
use crate::period::rfc3339;
use crate::stats::Stats;
use crate::store::{self, BudgetState, Identity};
use crate::{Error, REQUEST_ID_HEADER, is_request_id};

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
        let subject = match Subject::read(&request) {
            Ok(subject) => subject,
            Err(error) => {
                // Without a valid stage or request id there is nothing an audit record could be
                // filed under.
                self.stats.count_check_failure();
                tracing::warn!(%error, "check refused before deciding");
                return Ok(Response::new(unavailable()));
            }
        };
        let ticket = Ticket::default();
        let decided = tokio::time::timeout(self.deadline, self.decide(&subject, &ticket)).await;
        let failure = match decided {
            Ok(Ok(answer)) => return Ok(Response::new(answer)),
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!("ran out of time after {:?}", self.deadline),
        };
        self.stats.count_check_failure();
        tracing::warn!(error = %failure, "check failed; refusing");
        self.record_refusal_after_failure(subject, &ticket, failure);
        Ok(Response::new(unavailable()))
    }
}

/// What a check is about, read from the request before anything slow happens.
struct Subject {
    stage: Stage,
    request_id: String,
    /// `None` when the check carries no usable identity; the request is then refused.
    identity: Option<Identity>,
}

impl Subject {
    fn read(request: &CheckRequest) -> Result<Self, Error> {
        let stage = match context_value(request, "stage") {
            Some("route") => Stage::Route,
            Some("backend") => Stage::Backend,
            other => return Err(format!("the policy sent no known stage: {other:?}").into()),
        };
        let request_id = match stage {
            Stage::Route => new_request_id()?,
            Stage::Backend => header(request, REQUEST_ID_HEADER)
                .filter(|id| is_request_id(id))
                .ok_or("the backend check carries no valid request id")?
                .to_owned(),
        };
        Ok(Self {
            stage,
            request_id,
            identity: identity(request),
        })
    }

    fn record(&self, recorded_at: SystemTime, allowed: bool, reason: String) -> AuditRecord {
        AuditRecord {
            recorded_at,
            request_id: self.request_id.clone(),
            stage: self.stage,
            user: self.identity.as_ref().map(|identity| identity.user.clone()),
            team: self.identity.as_ref().map(|identity| identity.team.clone()),
            org: self.identity.as_ref().map(|identity| identity.org.clone()),
            allowed,
            reason,
            budgets_read_from: None,
            budgets_read_until: None,
        }
    }
}

impl Checks {
    /// Makes the audit log end with the refusal the caller received after a failed check.
    ///
    /// If the check's record was queued but not yet taken by a writer, the writer now writes it as
    /// a refusal. If a writer had already taken it, it may be committed as an allow, so a refusal
    /// record for the same request id and stage follows it, retried until it is written (the
    /// service stops being ready if it cannot be). If nothing was queued, a refusal record is
    /// written once in the background; no allow exists that it would need to correct.
    fn record_refusal_after_failure(&self, subject: Subject, ticket: &Ticket, failure: String) {
        let record = subject.record(
            SystemTime::now(),
            false,
            format!("refused because the check failed: {failure}"),
        );
        match ticket.cancel() {
            Cancelled::WillBeWrittenAsRefusal => {}
            Cancelled::AlreadyTaken => self.audit.record_until_written(record),
            Cancelled::NothingQueued => {
                let audit = self.audit.clone();
                tokio::spawn(async move {
                    if let Err(error) = audit.record(record).await {
                        tracing::warn!(%error, "could not record a refusal after a failed check");
                    }
                });
            }
        }
    }

    async fn decide(&self, subject: &Subject, ticket: &Ticket) -> Result<CheckResponse, Error> {
        let recorded_at = SystemTime::now();
        let started = Instant::now();
        let stage = subject.stage;
        let request_id = &subject.request_id;
        let Some(identity) = &subject.identity else {
            let record =
                subject.record(recorded_at, false, "no usable identity in the check".into());
            self.audit.record_with(record, ticket).await?;
            self.stats.count_refusal(stage);
            return Ok(denied(
                403,
                &error_body("forbidden", "The request carries no usable identity."),
                &[],
            ));
        };
        let mut record = subject.record(recorded_at, false, String::new());

        let read =
            store::budgets_for(&self.pool, identity, store::epoch_seconds(recorded_at)).await?;
        let budgets = read.budgets;
        record.budgets_read_from = read.read_from;
        record.budgets_read_until = read.read_until;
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
                    Stage::Route => allowed(&[(REQUEST_ID_HEADER, request_id)]),
                    Stage::Backend => allowed(&[]),
                }
            }
            Some(budget) => {
                record.reason = format!("budget {} used up", budget.id);
                refusal(budget, recorded_at)
            }
        };
        let allowed = record.allowed;
        self.audit.record_with(record, ticket).await?;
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

/// The longest identity value accepted, in bytes. Real issuers, subjects, and team names are far
/// shorter; the limit keeps audit records small.
const MAX_IDENTITY_BYTES: usize = 512;

/// The caller's identity from the check's metadata, if it is complete and storable. A value that
/// is empty, too long, or contains a NUL character (which Postgres text cannot hold) makes the
/// identity unusable, so only this check is refused rather than the audit batch it would join.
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
        Kind::StringValue(value)
            if !value.is_empty() && value.len() <= MAX_IDENTITY_BYTES && !value.contains('\0') =>
        {
            Some(value.as_str())
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use envoy_types::pb::envoy::config::core::v3::Metadata;
    use envoy_types::pb::envoy::service::auth::v3::AttributeContext;
    use envoy_types::pb::envoy::service::auth::v3::attribute_context::{HttpRequest, Request};
    use envoy_types::pb::google::protobuf::{Struct, Value};

    fn check(stage: &str, fields: &[(&str, &str)], headers: &[(&str, &str)]) -> CheckRequest {
        let mut identity = Struct::default();
        for (name, value) in fields {
            let mut text = Value::default();
            text.kind = Some(Kind::StringValue((*value).to_owned()));
            identity.fields.insert((*name).to_owned(), text);
        }
        let mut metadata = Metadata::default();
        metadata
            .filter_metadata
            .insert(METADATA_NAMESPACE.to_owned(), identity);
        let mut http = HttpRequest::default();
        for (name, value) in headers {
            http.headers.insert((*name).to_owned(), (*value).to_owned());
        }
        let mut request = Request::default();
        request.http = Some(http);
        let mut attributes = AttributeContext::default();
        attributes.metadata_context = Some(metadata);
        attributes.request = Some(request);
        attributes
            .context_extensions
            .insert("stage".to_owned(), stage.to_owned());
        let mut check = CheckRequest::default();
        check.attributes = Some(attributes);
        check
    }

    const CALLER: [(&str, &str); 4] = [
        ("iss", "https://issuer"),
        ("sub", "alice"),
        ("team", "blue"),
        ("org", "acme"),
    ];

    #[test]
    fn reads_the_identity_and_hands_out_a_request_id_on_the_route() {
        let subject = Subject::read(&check("route", &CALLER, &[])).expect("readable");
        assert_eq!(subject.stage, Stage::Route);
        assert!(is_request_id(&subject.request_id));
        assert_eq!(
            subject.identity,
            Some(Identity {
                user: "https://issuer#alice".to_owned(),
                team: "blue".to_owned(),
                org: "acme".to_owned(),
            })
        );
    }

    #[test]
    fn an_identity_postgres_cannot_store_is_unusable() {
        let mut caller = CALLER;
        caller[1] = ("sub", "ali\0ce");
        let subject = Subject::read(&check("route", &caller, &[])).expect("readable");
        assert_eq!(subject.identity, None);
        let long = "x".repeat(MAX_IDENTITY_BYTES + 1);
        caller[1] = ("sub", &long);
        let subject = Subject::read(&check("route", &caller, &[])).expect("readable");
        assert_eq!(subject.identity, None);
    }

    #[test]
    fn the_backend_check_needs_a_request_id_the_route_check_could_have_handed_out() {
        let id = "0123456789abcdef0123456789abcdef";
        let subject = Subject::read(&check("backend", &CALLER, &[(REQUEST_ID_HEADER, id)]))
            .expect("readable");
        assert_eq!(subject.request_id, id);
        for bad in [
            "",
            "chosen-by-the-caller",
            "0123456789abcdef0123456789abcde\0",
        ] {
            assert!(
                Subject::read(&check("backend", &CALLER, &[(REQUEST_ID_HEADER, bad)])).is_err(),
                "{bad:?}"
            );
        }
        assert!(Subject::read(&check("elsewhere", &CALLER, &[])).is_err());
    }

    #[test]
    fn a_refusal_after_a_failure_is_filed_under_the_same_request_and_stage() {
        let subject = Subject::read(&check("route", &CALLER, &[])).expect("readable");
        let record = subject.record(SystemTime::UNIX_EPOCH, false, "timed out".to_owned());
        assert_eq!(record.request_id, subject.request_id);
        assert_eq!(record.stage, Stage::Route);
        assert!(!record.allowed);
        assert_eq!(record.user.as_deref(), Some("https://issuer#alice"));
    }
}
