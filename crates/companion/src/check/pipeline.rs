//! The request pipeline both checks run, and the interfaces of its stages.
//!
//! Every check goes through the same steps, in this order:
//!
//! 1. **Request id.** The gateway check hands out a new random id; the server check requires a
//!    well-formed request id, which only the gateway check can set.
//! 2. **Identity** ([`IdentityStage`]): who is calling. A request without a verified access token
//!    or a known API key is refused with 401; at the gateway check, a blocked user, key or team with
//!    403. The gateway check looks the caller up; a server check takes the caller it named.
//! 3. **Model routing**: the gateway check maps the requested model to its server group, or
//!    allows a request without a model only on the paths that serve model lists and KServe's
//!    server-level answers. The server check requires a model that belongs to a group.
//! 4. **Policy** ([`PolicyStage`]): may this caller use this model (on this server)?
//! 5. **Budget** ([`BudgetStage`]): can the model's use be charged (it has a price), and has
//!    every budget that applies money left?
//! 6. **Audit** ([`AuditStage`]): the decision is written durably before it is returned.
//!
//! An allowing gateway answer names the caller for the later checks and removes the headers that
//! can hold a credential, so no API key goes further.
//!
//! The first stage that refuses decides; later stages do not run, except the audit record, which
//! is written for every decision but one: a credential header that signs nobody in, sent without a
//! verified token, is refused and only counted, because anyone who can reach the gateway could
//! fill the log with such requests. That includes a key that could not be looked up, as on MCP
//! routes. If any stage fails (returns an error) the request is refused with 503, and if the audit
//! record cannot be written the request is refused with 503 even when the decision was to allow:
//! the service never allows a request without a durable record.

use std::future::Future;
use std::time::SystemTime;

use serde_json::{Value, json};

use crate::check::identity::Caller;
use crate::check::input::{CREDENTIAL_HEADERS, CheckInput, Point};
use crate::check::routing::{ModelRouting, Route};
use crate::metrics::{CheckOutcome, Stage};
use crate::{Error, MODEL_GROUP_HEADER, REQUEST_ID_HEADER, ROUTED_MODEL_HEADER, is_request_id};

/// A refusal: the HTTP status, body, and headers the caller receives, and the reason recorded in
/// the audit log.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub body: Value,
    pub headers: Vec<(String, String)>,
    /// Why, in a few words, for the audit log. Never contains a request value.
    pub reason: String,
}

impl Refusal {
    /// A refusal whose body is `{"error": {"type": kind, "message": message}}`.
    pub fn new(status: u16, kind: &str, message: &str, reason: &str) -> Self {
        Self {
            status,
            body: json!({"error": {"type": kind, "message": message}}),
            headers: Vec::new(),
            reason: reason.to_owned(),
        }
    }

    /// No verified access token or API key, or one that cannot be used.
    pub fn sign_in(reason: &str) -> Self {
        Self::credential("Sign in with an access token or an API key.", reason)
    }

    /// A credential that cannot be used; `message` tells the caller why.
    pub fn credential(message: &str, reason: &str) -> Self {
        let mut refusal = Self::new(401, "unauthenticated", message, reason);
        refusal
            .headers
            .push(("www-authenticate".to_owned(), "Bearer".to_owned()));
        refusal
    }

    /// Something failed, so nothing could be decided.
    pub fn failed(reason: &str) -> Self {
        let mut refusal = Self::new(
            503,
            "check_unavailable",
            "The request cannot be checked right now, so it is refused. Try again shortly.",
            reason,
        );
        refusal
            .headers
            .push(("retry-after".to_owned(), "1".to_owned()));
        refusal
    }
}

/// What a stage that may refuse decided.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Allow,
    Refuse(Refusal),
}

/// What the identity stage found.
#[derive(Clone, Debug, PartialEq)]
pub enum Identified {
    Caller(Caller),
    /// No caller could be identified.
    Refused(Refusal),
    /// A caller who may not make requests, such as a blocked user; the audit record names them.
    Blocked {
        caller: Caller,
        refusal: Refusal,
    },
}

/// A failure of the identity stage after the sign-in named the caller. It is recorded like any
/// other, under that caller, unlike a sign-in that failed.
#[derive(Debug)]
pub struct AfterSignIn {
    pub caller: Caller,
    pub error: Error,
}

impl std::fmt::Display for AfterSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for AfterSignIn {}

/// What a request is for: which check, the model, and its server group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target<'a> {
    pub image: Option<&'a super::input::ImageOptions>,
    pub point: &'a Point,
    pub path: &'a str,
    /// The requested model; `None` only on the gateway check of a path that needs no model.
    pub model: Option<&'a str>,
    pub group: Option<&'a str>,
}

/// Decides who is calling.
pub trait IdentityStage: Send + Sync + 'static {
    fn identify(
        &self,
        check: &CheckInput,
    ) -> impl Future<Output = Result<Identified, Error>> + Send;
}

/// What the policy stage decided, and, when a policy service decided, which policies it used.
#[derive(Clone, Debug, PartialEq)]
pub struct PolicyDecision {
    pub verdict: Verdict,
    /// The version of the policies that decided, as the policy service reported it.
    pub policy_version: Option<String>,
    /// The policy service's reason, such as `permitted` or `no_permitting_policy`.
    pub policy_reason: Option<String>,
    /// The policy service's explanation of a refusal, such as why a policy cannot be decided.
    pub policy_message: Option<String>,
    /// The policies about a whole MCP server that the policy service left out of a tool call's
    /// decision, because an argument has another type than they expect.
    pub skipped_policies: Option<String>,
    /// The policy service refused a tool call but shows the caller the tool.
    pub tool_visible: bool,
    /// The argument that a tool call was refused for, which the caller can correct.
    pub wrong_argument: Option<WrongArgument>,
}

/// An argument of a tool call that a policy could not use, in the policy's words. The value the
/// caller sent is never part of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrongArgument {
    /// Such as `filter.kind`, for the field `kind` of the argument `filter`.
    pub name: String,
    /// What it must be, such as `a string`; `None` if the call does not have it.
    pub expected: Option<String>,
}

impl From<Verdict> for PolicyDecision {
    /// A decision no policy service took part in.
    fn from(verdict: Verdict) -> Self {
        Self {
            verdict,
            policy_version: None,
            policy_reason: None,
            policy_message: None,
            skipped_policies: None,
            tool_visible: false,
            wrong_argument: None,
        }
    }
}

/// Decides whether the caller may use the target.
pub trait PolicyStage: Send + Sync + 'static {
    fn authorize(
        &self,
        caller: &Caller,
        target: &Target<'_>,
    ) -> impl Future<Output = Result<PolicyDecision, Error>> + Send;
}

/// What the budget stage decided, and which budgets it read.
#[derive(Clone, Debug, PartialEq)]
pub struct BudgetDecision {
    pub verdict: Verdict,
    /// The ids of every budget that applied, when budgets were read. They are recorded with the
    /// decision, and a request's cost is charged to those of its last allowed server check.
    pub budget_ids: Option<Vec<i64>>,
}

/// Decides whether every budget that applies to the caller has money left at `now`.
pub trait BudgetStage: Send + Sync + 'static {
    fn check(
        &self,
        caller: &Caller,
        target: &Target<'_>,
        now: SystemTime,
    ) -> impl Future<Output = Result<BudgetDecision, Error>> + Send;
}

/// Writes a decision durably. Must return only once the record is durable; an error means the
/// record may not have been written, and the decision is not returned.
pub trait AuditStage: Send + Sync + 'static {
    fn record(&self, record: AuditRecord) -> impl Future<Output = Result<(), Error>> + Send;
}

/// One decision, as written to the audit log. Postgres gives each record its decision id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditRecord {
    pub recorded_at: SystemTime,
    pub request_id: Option<String>,
    /// `gateway`, `server`, or `list` (the model list's decision); for MCP, `mcp` (a request the
    /// MCP hook decided) or `mcp_list` (which tools a tool list showed).
    pub point: &'static str,
    /// The model server about to be tried, or the MCP server a request goes to.
    pub server_label: Option<String>,
    /// The MCP tool called, as its server names it.
    pub tool: Option<String>,
    pub input_characters: Option<i64>,
    pub image_count: Option<i64>,
    pub image_size: Option<String>,
    pub image_quality: Option<String>,
    /// The service tier the request asked for, at the gateway check.
    pub service_tier: Option<String>,
    /// What the request asked to do (see [`crate::check::policy::recorded_action`]).
    pub action: Option<&'static str>,
    /// `token` or `api_key`.
    pub caller_kind: Option<&'static str>,
    pub user: Option<String>,
    pub team: Option<String>,
    pub org: Option<String>,
    /// The caller's roles, once a caller is identified.
    pub roles: Option<Vec<String>>,
    pub model: Option<String>,
    pub model_group: Option<String>,
    pub allowed: bool,
    /// The HTTP status answered: 200 for an allow.
    pub status: i16,
    pub reason: String,
    /// The version of the policies that decided, when the policy service was asked.
    pub policy_version: Option<String>,
    /// The policy service's reason for its decision, when it was asked.
    pub policy_reason: Option<String>,
    /// The budgets the budget stage read, when it ran: the budgets a charge for the request
    /// goes to.
    pub budget_ids: Option<Vec<i64>>,
    /// What became of the tools of an MCP tool list, for each server it came from.
    pub tool_counts: Option<Vec<ToolCounts>>,
}

/// How many tools one MCP server offered in a tool list, and what became of them.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct ToolCounts {
    /// `None` counts the tools whose name names no server of the list. Nobody can call those.
    pub server: Option<String>,
    /// All of them, with those that nobody can call because their name is empty, too long or holds
    /// a zero character. No other number counts those.
    pub offered: u64,
    pub shown: u64,
    pub hidden_by_policy: u64,
    /// Permitted by policy, but waiting for approval.
    pub awaiting_review: u64,
    /// Permitted by policy, but rejected in review.
    pub rejected: u64,
}

impl AuditRecord {
    /// A refusal with status 0 and no caller yet, at `point`, for the stages to fill in.
    pub fn new(recorded_at: SystemTime, point: &'static str, path: &str) -> Self {
        Self {
            recorded_at,
            request_id: None,
            point,
            server_label: None,
            tool: None,
            input_characters: None,
            image_count: None,
            image_size: None,
            image_quality: None,
            service_tier: None,
            action: crate::check::policy::recorded_action(path),
            caller_kind: None,
            user: None,
            team: None,
            org: None,
            roles: None,
            model: None,
            model_group: None,
            allowed: false,
            status: 0,
            reason: String::new(),
            policy_version: None,
            policy_reason: None,
            budget_ids: None,
            tool_counts: None,
        }
    }

    /// Names `caller` as the one who made the request.
    pub fn name_caller(&mut self, caller: &Caller) {
        self.caller_kind = Some(caller.kind.name());
        self.user.clone_from(&caller.user);
        self.team.clone_from(&caller.team);
        self.org.clone_from(&caller.org);
        self.roles = Some(caller.roles.clone());
    }
}

/// The answer to a check.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    /// Allow, setting these headers (replacing any value the caller sent) and removing those.
    /// The gateway check names the caller for the later checks of the request.
    Allow {
        set: Vec<(String, String)>,
        remove: Vec<String>,
        identity: Option<Caller>,
    },
    Refuse(Refusal),
}

/// A finished check: the answer, and how to count it.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub answer: Answer,
    pub outcome: CheckOutcome,
    /// The stage that failed, if one did.
    pub failed_stage: Option<Stage>,
}

/// The pipeline, with one implementation of each stage.
pub struct Pipeline<I, P, B, A> {
    pub identity: I,
    pub routing: ModelRouting,
    pub policy: P,
    pub budget: B,
    pub audit: A,
}

/// A failure in one stage.
struct StageFailure {
    stage: Stage,
    error: Error,
}

fn failure(stage: Stage) -> impl FnOnce(Error) -> StageFailure {
    move |error| StageFailure { stage, error }
}

impl<I, P, B, A> Pipeline<I, P, B, A>
where
    I: IdentityStage,
    P: PolicyStage,
    B: BudgetStage,
    A: AuditStage,
{
    /// Runs one check made at `now`.
    pub async fn check(&self, input: &CheckInput, now: SystemTime) -> Outcome {
        self.check_request(input, now, Ok(None)).await
    }

    pub(super) async fn check_request(
        &self,
        input: &CheckInput,
        now: SystemTime,
        request: Result<Option<super::service::Upload>, ()>,
    ) -> Outcome {
        let mut record = AuditRecord::new(
            now,
            match input.point {
                Point::Gateway => "gateway",
                Point::Server { .. } => "server",
            },
            &input.path,
        );
        record.input_characters = input.input_characters;
        record.service_tier.clone_from(&input.service_tier);
        record.server_label = match &input.point {
            Point::Gateway => None,
            Point::Server { label } => Some(label.clone()),
        };
        let mut counted_only = false;
        let decided = self.decide(input, now, &mut record, request, &mut counted_only);
        let (answer, failed_stage) = match decided.await {
            Ok(answer) => (answer, None),
            Err(StageFailure { stage, error }) => {
                // The wrapper only says when it failed; the log describes what failed.
                let error = match error.downcast::<AfterSignIn>() {
                    Ok(after) => after.error,
                    Err(error) => error,
                };
                tracing::warn!(
                    stage = stage.name(),
                    error = %crate::db::describe_any(&error),
                    request_id = record.request_id.as_deref().unwrap_or("none"),
                    "a check stage failed; refusing"
                );
                let reason = format!("the {} stage failed", stage.name());
                (Answer::Refuse(Refusal::failed(&reason)), Some(stage))
            }
        };
        match &answer {
            Answer::Allow { .. } => {
                record.allowed = true;
                record.status = 200;
                record.reason = "allowed".to_owned();
            }
            Answer::Refuse(refusal) => {
                record.allowed = false;
                record.status = i16::try_from(refusal.status).unwrap_or(i16::MAX);
                record.reason.clone_from(&refusal.reason);
            }
        }
        let request_id = record.request_id.clone();
        let written = if counted_only {
            Ok(())
        } else {
            self.audit.record(record).await
        };
        match written {
            Ok(()) => Outcome {
                outcome: match (&answer, failed_stage) {
                    (_, Some(_)) => CheckOutcome::Failed,
                    (Answer::Allow { .. }, None) => CheckOutcome::Allowed,
                    (Answer::Refuse(_), None) => CheckOutcome::Refused,
                },
                answer,
                failed_stage,
            },
            Err(error) => {
                tracing::warn!(
                    error = %crate::db::describe_any(&error),
                    request_id = request_id.as_deref().unwrap_or("none"),
                    "could not write the audit record; refusing"
                );
                Outcome {
                    answer: Answer::Refuse(Refusal::failed("the audit record was not written")),
                    outcome: CheckOutcome::Failed,
                    // The first failure is the one counted.
                    failed_stage: failed_stage.or(Some(Stage::Audit)),
                }
            }
        }
    }

    /// Every stage but the audit record. Fills in `record` as it learns more, and sets
    /// `counted_only` for a refusal that is not recorded.
    async fn decide(
        &self,
        input: &CheckInput,
        now: SystemTime,
        record: &mut AuditRecord,
        request: Result<Option<super::service::Upload>, ()>,
        counted_only: &mut bool,
    ) -> Result<Answer, StageFailure> {
        match &input.point {
            Point::Gateway => {
                record.request_id = Some(new_request_id().map_err(failure(Stage::Request))?);
            }
            Point::Server { .. } => match input.request_id.as_deref() {
                Some(id) if is_request_id(id) => record.request_id = Some(id.to_owned()),
                // Only the gateway check sets this header, so without it the request did not
                // pass the gateway check this service gave.
                _ => {
                    return Ok(Answer::Refuse(Refusal::new(
                        403,
                        "forbidden",
                        "The request was not checked at the gateway.",
                        "the server check carries no request id the gateway check handed out",
                    )));
                }
            },
        }

        // Without a verified token, a credential names nobody until it has been looked up, so a
        // refusal before then, for an unknown key or a lookup that failed, is only counted. A
        // failure after the lookup named the caller is recorded.
        let unnamed = input.token.is_none() && input.credentials.sent();
        let identified = self.identity.identify(input).await;
        *counted_only = unnamed
            && match &identified {
                Ok(Identified::Refused(_)) => true,
                Err(error) => !error.is::<AfterSignIn>(),
                Ok(_) => false,
            };
        if let Err(error) = &identified
            && let Some(after) = error.downcast_ref::<AfterSignIn>()
        {
            record.name_caller(&after.caller);
        }
        let (caller, blocked) = match identified.map_err(failure(Stage::Identity))? {
            Identified::Caller(caller) => (caller, None),
            Identified::Refused(refusal) => return Ok(Answer::Refuse(refusal)),
            Identified::Blocked { caller, refusal } => (caller, Some(refusal)),
        };
        record.name_caller(&caller);

        // Do not scan an upload for a caller who has not passed identity checks.
        let mut upload;
        let input = if input.needs_upload() {
            if let Some(refusal) = blocked {
                return Ok(Answer::Refuse(refusal));
            }
            upload = input.clone();
            let fields = match request {
                Err(()) => {
                    return Ok(Answer::Refuse(Refusal::new(
                        503,
                        "upload_capacity",
                        "Upload capacity reached. Try later.",
                        "upload capacity reached",
                    )));
                }
                Ok(Some(raw)) if !input.body_too_large => {
                    super::service::upload_fields(raw, input.path == "/v1/images/edits").await
                }
                _ => None,
            };
            if fields.is_none() && input.path == "/v1/images/edits" && !input.body_too_large {
                return Ok(Answer::Refuse(Refusal::new(
                    400,
                    "invalid_image_form",
                    "Provide a valid multipart image edit with each option set at most once.",
                    "invalid or ambiguous image edit form",
                )));
            }
            upload.model = fields
                .as_ref()
                .and_then(|f| f.get("model")?.as_str().map(str::to_owned));
            if input.path == "/v1/images/edits" {
                upload.image = fields.as_ref().and_then(super::input::ImageOptions::read);
            }
            &upload
        } else {
            input
        };

        // Routed before a blocked caller is refused, so that refusal also records the model and
        // group asked for.
        let route = match &input.point {
            Point::Gateway => self.routing.route_gateway_check(input),
            Point::Server { .. } => self.routing.route_server_check(input),
        };
        match &route {
            Route::Group { model, group } => {
                record.model = Some(model.clone());
                record.model_group = Some(group.clone());
            }
            Route::RefuseModel { model, group, .. } => {
                record.model = Some(model.clone());
                record.model_group.clone_from(group);
            }
            Route::WithoutModel | Route::Refuse(_) => {}
        }
        if let Some(refusal) = blocked {
            return Ok(Answer::Refuse(refusal));
        }
        let (model, group) = match route {
            Route::Group { model, group } => (Some(model), Some(group)),
            Route::WithoutModel => (None, None),
            Route::Refuse(refusal) | Route::RefuseModel { refusal, .. } => {
                return Ok(Answer::Refuse(refusal));
            }
        };
        let target = Target {
            image: input.image.as_ref(),
            point: &input.point,
            path: &input.path,
            model: model.as_deref(),
            group: group.as_deref(),
        };

        let decision = self
            .policy
            .authorize(&caller, &target)
            .await
            .map_err(failure(Stage::Policy))?;
        record.policy_version = decision.policy_version;
        record.policy_reason = decision.policy_reason;
        if let Verdict::Refuse(refusal) = decision.verdict {
            return Ok(Answer::Refuse(refusal));
        }
        let budgets = self
            .budget
            .check(&caller, &target, now)
            .await
            .map_err(failure(Stage::Budget))?;
        record.image_size = input.image.as_ref().map(|options| options.size.clone());
        record.image_quality = input.image.as_ref().map(|options| options.quality.clone());
        record.image_count = input.image.as_ref().map(|options| options.count);
        record.budget_ids = budgets.budget_ids;
        if let Verdict::Refuse(refusal) = budgets.verdict {
            return Ok(Answer::Refuse(refusal));
        }

        Ok(match (&input.point, group) {
            (Point::Gateway, Some(group)) => Answer::Allow {
                set: vec![
                    (MODEL_GROUP_HEADER.to_owned(), group),
                    (
                        ROUTED_MODEL_HEADER.to_owned(),
                        model.clone().unwrap_or_default(),
                    ),
                    (
                        REQUEST_ID_HEADER.to_owned(),
                        record.request_id.clone().unwrap_or_default(),
                    ),
                ],
                remove: credential_headers().collect(),
                identity: Some(caller),
            },
            // A path that needs no model: no group header may reach route matching, whatever
            // the caller sent, so only the exact-path routes can match. The request id goes
            // with it: the model list finds the caller by this check's audit record.
            (Point::Gateway, None) => Answer::Allow {
                set: vec![(
                    REQUEST_ID_HEADER.to_owned(),
                    record.request_id.clone().unwrap_or_default(),
                )],
                remove: [MODEL_GROUP_HEADER, ROUTED_MODEL_HEADER]
                    .map(str::to_owned)
                    .into_iter()
                    .chain(credential_headers())
                    .collect(),
                identity: Some(caller),
            },
            // The gateway check removed the credential. A server check removes nothing: the
            // headers may by now hold what the gateway sends to the server itself.
            (Point::Server { .. }, _) => Answer::Allow {
                set: Vec::new(),
                remove: Vec::new(),
                identity: None,
            },
        })
    }
}

fn credential_headers() -> impl Iterator<Item = String> {
    CREDENTIAL_HEADERS.into_iter().map(str::to_owned)
}

/// A random 128-bit id written as 32 lowercase hexadecimal digits, from the operating system's
/// secure random number generator, so callers cannot guess or choose ids.
pub fn new_request_id() -> Result<String, Error> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::check::identity::CallerKind;

    /// Which stages ran, in order, and the audit records written.
    #[derive(Clone, Default)]
    struct Log {
        stages: Arc<Mutex<Vec<&'static str>>>,
        records: Arc<Mutex<Vec<AuditRecord>>>,
    }

    impl Log {
        fn ran(&self, stage: &'static str) {
            self.stages.lock().unwrap().push(stage);
        }
        fn stages(&self) -> Vec<&'static str> {
            self.stages.lock().unwrap().clone()
        }
        fn records(&self) -> Vec<AuditRecord> {
            self.records.lock().unwrap().clone()
        }
    }

    /// How a fake stage behaves.
    #[derive(Clone, Default)]
    enum Behaviour {
        #[default]
        Allow,
        Refuse,
        Fail,
        /// For the identity stage: a caller who is identified but blocked.
        Block,
    }

    #[derive(Clone)]
    struct Fake {
        name: &'static str,
        behaviour: Behaviour,
        log: Log,
    }

    impl Fake {
        fn verdict(&self) -> Result<Verdict, Error> {
            self.log.ran(self.name);
            match self.behaviour {
                Behaviour::Allow => Ok(Verdict::Allow),
                Behaviour::Refuse => Ok(Verdict::Refuse(Refusal::new(
                    403,
                    "forbidden",
                    "No.",
                    self.name,
                ))),
                Behaviour::Fail => Err(format!("{} broke", self.name).into()),
                Behaviour::Block => unreachable!("only the identity stage blocks"),
            }
        }
    }

    fn alice() -> Caller {
        Caller {
            kind: CallerKind::Token,
            user: Some("https://issuer#alice".to_owned()),
            team: Some("blue".to_owned()),
            org: None,
            roles: Vec::new(),
        }
    }

    impl IdentityStage for Fake {
        async fn identify(&self, _check: &CheckInput) -> Result<Identified, Error> {
            let alice = alice();
            if let Behaviour::Block = self.behaviour {
                self.log.ran(self.name);
                return Ok(Identified::Blocked {
                    caller: alice,
                    refusal: Refusal::new(403, "blocked", "Blocked.", "the user is blocked"),
                });
            }
            Ok(match self.verdict()? {
                Verdict::Allow => Identified::Caller(alice),
                Verdict::Refuse(refusal) => Identified::Refused(refusal),
            })
        }
    }

    impl PolicyStage for Fake {
        async fn authorize(
            &self,
            _caller: &Caller,
            _target: &Target<'_>,
        ) -> Result<PolicyDecision, Error> {
            Ok(PolicyDecision {
                policy_version: Some("sha256:test".to_owned()),
                policy_reason: Some(self.name.to_owned()),
                ..self.verdict()?.into()
            })
        }
    }

    impl BudgetStage for Fake {
        async fn check(
            &self,
            _caller: &Caller,
            _target: &Target<'_>,
            _now: SystemTime,
        ) -> Result<BudgetDecision, Error> {
            Ok(BudgetDecision {
                verdict: self.verdict()?,
                budget_ids: Some(vec![3, 5]),
            })
        }
    }

    impl AuditStage for Fake {
        async fn record(&self, record: AuditRecord) -> Result<(), Error> {
            self.log.records.lock().unwrap().push(record);
            self.verdict().map(|_| ())
        }
    }

    /// A pipeline of fakes; `behaviours` overrides the named stages.
    fn pipeline(log: &Log, behaviours: &[(&str, Behaviour)]) -> Pipeline<Fake, Fake, Fake, Fake> {
        let fake = |name: &'static str| Fake {
            name,
            behaviour: behaviours
                .iter()
                .find(|(stage, _)| *stage == name)
                .map(|(_, behaviour)| behaviour.clone())
                .unwrap_or_default(),
            log: log.clone(),
        };
        Pipeline {
            identity: fake("identity"),
            routing: ModelRouting::new(HashMap::from([(
                "model-a".to_owned(),
                "group-a".to_owned(),
            )])),
            policy: fake("policy"),
            budget: fake("budget"),
            audit: fake("audit"),
        }
    }

    fn gateway_check(path: &str, model: Option<&str>) -> CheckInput {
        CheckInput {
            point: Point::Gateway,
            path: path.to_owned(),
            request_id: Some("chosen-by-the-caller".to_owned()),
            model: model.map(str::to_owned),
            body_too_large: false,
            image: None,
            input_characters: None,
            service_tier: None,
            routed_model: None,
            routed_group: None,
            token: None,
            credentials: Default::default(),
            identity: None,
            upgrade: false,
        }
    }

    fn server_check(request_id: Option<&str>) -> CheckInput {
        CheckInput {
            point: Point::Server {
                label: "a-primary".to_owned(),
            },
            request_id: request_id.map(str::to_owned),
            routed_model: Some("model-a".to_owned()),
            routed_group: None,
            ..gateway_check("/v1/chat/completions", Some("model-a"))
        }
    }

    const ID: &str = "0123456789abcdef0123456789abcdef";

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_765_000_000)
    }

    fn refusal(outcome: &Outcome) -> &Refusal {
        match &outcome.answer {
            Answer::Refuse(refusal) => refusal,
            Answer::Allow { .. } => panic!("allowed"),
        }
    }

    #[tokio::test]
    async fn an_allowed_gateway_check_names_the_group_and_hands_out_a_new_id() {
        let log = Log::default();
        let outcome = pipeline(&log, &[])
            .check(
                &gateway_check("/v1/chat/completions", Some("model-a")),
                now(),
            )
            .await;
        assert_eq!(outcome.outcome, CheckOutcome::Allowed);
        let Answer::Allow {
            set,
            remove,
            identity,
        } = &outcome.answer
        else {
            panic!("refused");
        };
        assert_eq!(remove, &["x-api-key", "authorization"]);
        assert_eq!(identity.as_ref(), Some(&alice()));
        assert_eq!(
            set[0],
            (MODEL_GROUP_HEADER.to_owned(), "group-a".to_owned())
        );
        assert_eq!(
            set[1],
            (ROUTED_MODEL_HEADER.to_owned(), "model-a".to_owned())
        );
        assert_eq!(set[2].0, REQUEST_ID_HEADER);
        assert!(is_request_id(&set[2].1), "{set:?}");
        assert_eq!(log.stages(), ["identity", "policy", "budget", "audit"]);
        let record = &log.records()[0];
        assert_eq!(record.request_id.as_deref(), Some(set[2].1.as_str()));
        assert_eq!(record.point, "gateway");
        assert_eq!(record.caller_kind, Some("token"));
        assert_eq!(record.user.as_deref(), Some("https://issuer#alice"));
        assert_eq!(record.model.as_deref(), Some("model-a"));
        assert_eq!(record.model_group.as_deref(), Some("group-a"));
        assert!(record.allowed);
        assert_eq!(record.status, 200);
        assert_eq!(record.recorded_at, now());
        assert_eq!(record.policy_version.as_deref(), Some("sha256:test"));
        assert_eq!(record.policy_reason.as_deref(), Some("policy"));
        assert_eq!(record.action, Some("chat"));
        assert_eq!(record.roles.as_deref(), Some(&[][..]));
        assert_eq!(record.budget_ids.as_deref(), Some(&[3, 5][..]));
    }

    #[tokio::test]
    async fn a_path_without_a_model_is_allowed_with_a_new_id_and_no_group_header() {
        let log = Log::default();
        let outcome = pipeline(&log, &[])
            .check(&gateway_check("/v1/models", None), now())
            .await;
        let Answer::Allow {
            set,
            remove,
            identity,
        } = &outcome.answer
        else {
            panic!("refused");
        };
        assert_eq!(
            remove,
            &[
                MODEL_GROUP_HEADER,
                ROUTED_MODEL_HEADER,
                "x-api-key",
                "authorization"
            ]
        );
        assert_eq!(identity.as_ref(), Some(&alice()));
        assert_eq!(set.len(), 1, "{set:?}");
        assert_eq!(set[0].0, REQUEST_ID_HEADER);
        let record = &log.records()[0];
        assert_eq!(record.request_id.as_deref(), Some(set[0].1.as_str()));
        assert_eq!(record.action, Some("list_models"));
        assert_eq!(record.model, None);
        let outcome = pipeline(&log, &[])
            .check(&gateway_check("/v1/chat/completions", None), now())
            .await;
        assert_eq!(refusal(&outcome).status, 400);
        assert_eq!(outcome.outcome, CheckOutcome::Refused);
        let outcome = pipeline(&log, &[])
            .check(&gateway_check("/v1/foo", None), now())
            .await;
        assert_eq!(refusal(&outcome).status, 404);
        assert_eq!(outcome.outcome, CheckOutcome::Refused);
    }

    #[tokio::test]
    async fn a_server_check_uses_the_gateway_checks_id_and_sets_no_header() {
        let log = Log::default();
        let outcome = pipeline(&log, &[])
            .check(&server_check(Some(ID)), now())
            .await;
        assert_eq!(
            outcome.answer,
            Answer::Allow {
                set: Vec::new(),
                remove: Vec::new(),
                identity: None,
            }
        );
        let record = &log.records()[0];
        assert_eq!(record.request_id.as_deref(), Some(ID));
        assert_eq!(record.point, "server");
        assert_eq!(record.server_label.as_deref(), Some("a-primary"));
    }

    #[tokio::test]
    async fn a_server_check_without_the_gateway_checks_id_is_refused_and_recorded() {
        for id in [None, Some("chosen-by-the-caller")] {
            let log = Log::default();
            let outcome = pipeline(&log, &[]).check(&server_check(id), now()).await;
            assert_eq!(refusal(&outcome).status, 403);
            assert_eq!(log.stages(), ["audit"], "no stage runs without the id");
            let record = &log.records()[0];
            assert_eq!(record.request_id, None);
            assert!(!record.allowed);
            assert_eq!(record.status, 403);
        }
    }

    #[tokio::test]
    async fn a_failing_stage_refuses_with_503_and_stops_the_later_stages() {
        for (stage, ran, metric) in [
            ("identity", vec!["identity", "audit"], Stage::Identity),
            ("policy", vec!["identity", "policy", "audit"], Stage::Policy),
            (
                "budget",
                vec!["identity", "policy", "budget", "audit"],
                Stage::Budget,
            ),
        ] {
            for check in [
                gateway_check("/v1/chat/completions", Some("model-a")),
                server_check(Some(ID)),
            ] {
                let log = Log::default();
                let outcome = pipeline(&log, &[(stage, Behaviour::Fail)])
                    .check(&check, now())
                    .await;
                assert_eq!(refusal(&outcome).status, 503, "{stage}");
                assert_eq!(outcome.outcome, CheckOutcome::Failed, "{stage}");
                assert_eq!(outcome.failed_stage, Some(metric), "{stage}");
                assert_eq!(log.stages(), ran, "{stage}");
                let record = &log.records()[0];
                assert!(!record.allowed, "{stage}");
                assert_eq!(record.status, 503, "{stage}");
                assert!(record.reason.contains(stage), "{stage}: {}", record.reason);
            }
        }
    }

    #[tokio::test]
    async fn an_allow_whose_audit_record_fails_is_refused() {
        for check in [
            gateway_check("/v1/chat/completions", Some("model-a")),
            server_check(Some(ID)),
        ] {
            let log = Log::default();
            let outcome = pipeline(&log, &[("audit", Behaviour::Fail)])
                .check(&check, now())
                .await;
            assert_eq!(refusal(&outcome).status, 503);
            assert_eq!(outcome.outcome, CheckOutcome::Failed);
            assert_eq!(outcome.failed_stage, Some(Stage::Audit));
            assert!(
                log.records()[0].allowed,
                "the record that failed was an allow"
            );
        }
    }

    #[tokio::test]
    async fn a_blocked_caller_is_refused_and_recorded_by_name() {
        let log = Log::default();
        let outcome = pipeline(&log, &[("identity", Behaviour::Block)])
            .check(
                &gateway_check("/v1/chat/completions", Some("model-a")),
                now(),
            )
            .await;
        assert_eq!(refusal(&outcome).status, 403);
        assert_eq!(outcome.outcome, CheckOutcome::Refused);
        assert_eq!(log.stages(), ["identity", "audit"]);
        let record = &log.records()[0];
        assert!(!record.allowed);
        assert_eq!(record.status, 403);
        assert_eq!(record.reason, "the user is blocked");
        assert_eq!(record.caller_kind, Some("token"));
        assert_eq!(record.user.as_deref(), Some("https://issuer#alice"));
        assert_eq!(record.team.as_deref(), Some("blue"));
        assert_eq!(record.model.as_deref(), Some("model-a"));
        assert_eq!(record.model_group.as_deref(), Some("group-a"));
    }

    #[tokio::test]
    async fn a_credential_header_that_signs_nobody_in_is_refused_and_not_recorded() {
        let sent = CREDENTIAL_HEADERS.map(|name| (name.to_owned(), "no-such-key".to_owned()));
        let token = crate::check::input::Token {
            claims: Default::default(),
            token_type: None,
        };
        for (credential, token, recorded) in [
            (true, None, false),
            // A verified token names someone, and a request with nothing is as before.
            (true, Some(token), true),
            (false, None, true),
        ] {
            let log = Log::default();
            let mut check = gateway_check("/v1/chat/completions", Some("model-a"));
            check.token = token;
            if credential {
                check.credentials =
                    crate::check::input::Credentials::read(&HashMap::from(sent.clone()));
            }
            let outcome = pipeline(&log, &[("identity", Behaviour::Refuse)])
                .check(&check, now())
                .await;
            assert_eq!(refusal(&outcome).reason, "identity");
            assert_eq!(outcome.outcome, CheckOutcome::Refused, "still counted");
            assert_eq!(log.records().len(), usize::from(recorded));
        }
    }

    #[tokio::test]
    async fn a_key_that_could_not_be_looked_up_is_counted_and_not_recorded() {
        let sent = CREDENTIAL_HEADERS.map(|name| (name.to_owned(), "no-such-key".to_owned()));
        let log = Log::default();
        let mut check = gateway_check("/v1/chat/completions", Some("model-a"));
        check.credentials = crate::check::input::Credentials::read(&HashMap::from(sent));
        let outcome = pipeline(&log, &[("identity", Behaviour::Fail)])
            .check(&check, now())
            .await;
        assert_eq!(refusal(&outcome).status, 503);
        assert_eq!(outcome.outcome, CheckOutcome::Failed, "still counted");
        assert_eq!(outcome.failed_stage, Some(Stage::Identity));
        assert_eq!(log.records().len(), 0);
    }

    #[tokio::test]
    async fn a_key_that_was_looked_up_is_recorded_when_its_records_fail() {
        let sent = CREDENTIAL_HEADERS.map(|name| (name.to_owned(), "a-key".to_owned()));
        let log = Log::default();
        let mut check = gateway_check("/v1/chat/completions", Some("model-a"));
        check.credentials = crate::check::input::Credentials::read(&HashMap::from(sent));
        // The sign-in names the caller, and no database answers for the caller's records.
        let database: tokio_postgres::Config =
            "postgres://nobody@127.0.0.1:1/none".parse().expect("url");
        let fakes = pipeline(&log, &[]);
        let pipeline = Pipeline {
            identity: crate::callers::CallerRecords {
                sign_in: fakes.identity,
                pool: crate::db::pool(database, 1).expect("pool"),
            },
            routing: fakes.routing,
            policy: fakes.policy,
            budget: fakes.budget,
            audit: fakes.audit,
        };
        let outcome = pipeline.check(&check, now()).await;
        assert_eq!(refusal(&outcome).status, 503);
        assert_eq!(outcome.failed_stage, Some(Stage::Identity));
        let records = log.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].user, alice().user);
        assert_eq!(records[0].team, alice().team);
    }

    #[tokio::test]
    async fn the_first_refusing_stage_decides() {
        for (stage, ran) in [
            ("identity", vec!["identity", "audit"]),
            ("policy", vec!["identity", "policy", "audit"]),
            ("budget", vec!["identity", "policy", "budget", "audit"]),
        ] {
            let log = Log::default();
            let outcome = pipeline(&log, &[(stage, Behaviour::Refuse)])
                .check(&server_check(Some(ID)), now())
                .await;
            assert_eq!(refusal(&outcome).reason, stage);
            assert_eq!(outcome.outcome, CheckOutcome::Refused);
            assert_eq!(log.stages(), ran);
            let record = &log.records()[0];
            assert_eq!(record.reason, stage);
            // Only a check that reached the policy stage records the policies' version.
            assert_eq!(
                record.policy_version.is_some(),
                stage != "identity",
                "{stage}"
            );
        }
    }
}
