//! The model list: `GET /v1/models` and `GET /models`, showing only the models the caller may use.
//!
//! agentgateway sends these paths to this service through exact-path routes, after the gateway
//! check has allowed the request. By then the gateway has removed the caller's token, so the
//! service finds the caller by the request id the gateway check handed out
//! ([`crate::REQUEST_ID_HEADER`]): that check's audit record names the caller, their team,
//! organization, and roles. The id is 128 random bits, so it cannot be guessed. Before deciding
//! anything, the list claims the id in `model_list_claims`, in the same statement that reads the
//! caller, and only within [`CLAIM_WINDOW`] of the gateway check: so an id serves at most one
//! listing attempt, whatever its outcome, and an id read from a log is of no use.
//!
//! The service then asks the policy service about every model in one AuthZEN batch request, with
//! the `list` action, and answers with the models it allows, in OpenAI's list format. Before the
//! answer is sent, the audit log (point `list`) gets one record per model asked about: `allowed`
//! says whether the model was shown, and `policy_reason` the policy service's reason. A refused
//! list gets one record saying why. A list's records are written in one statement, so either
//! all of them are recorded and the list is answered, or none is and it is refused with 503.
//!
//! Hiding a model from the list does not stop anyone from calling it: every call is still checked
//! on its own.
//!
//! KServe's server-level paths (`/v2`, `/v2/health/live`, `/v2/health/ready`) reach this service
//! the same way, and are admitted the same way: by claiming the request id their gateway check
//! handed out, within [`CLAIM_WINDOW`] (see [`ModelList::admit_server_path`]). They name no model,
//! so there is nothing to ask the policy service about; the gateway check has already required
//! sign-in and refused blocked callers, and recorded the request.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use deadpool_postgres::Pool;
use serde_json::{Value, json};

use crate::Error;
use crate::audit::AuditLog;
use crate::check::identity::{Caller, CallerKind};
use crate::check::pipeline::{AuditRecord, Refusal};
use crate::check::policy::{
    ConfiguredPolicy, LIST_ACTION, LIST_MODELS_ACTION, Listing, SERVER_STATUS_ACTION,
};
use crate::groups::{Groups, ModelGroups};
use crate::is_request_id;
use crate::prices::PriceCatalog;

/// The audit record point of a model list decision.
pub const LIST_POINT: &str = "list";

/// How long after its gateway check a model list request id may be used. agentgateway sends the
/// request on as soon as the check allows it, so this only needs to cover the trip from the
/// gateway to this service and a difference between the clocks of this service's instances.
pub const CLAIM_WINDOW: Duration = Duration::from_secs(10);

/// What the model list needs: the database to find callers in, the model groups, the policy, and
/// the audit log.
pub struct ModelList {
    pool: Pool,
    /// Every model and its group, as held now (see [`crate::groups`]).
    groups: Arc<ModelGroups>,
    /// The price catalog, as held now (see [`crate::prices`]).
    prices: Arc<PriceCatalog>,
    policy: ConfiguredPolicy,
    audit: AuditLog,
}

/// The answer to a model list request.
#[derive(Clone, Debug, PartialEq)]
pub enum ListAnswer {
    /// The list's JSON body.
    Listed(Value),
    Refused(Refusal),
}

/// What claiming a request id found.
enum Claim {
    /// No allowed model list request at the gateway has this id.
    Nothing,
    /// The gateway check was longer ago than [`CLAIM_WINDOW`].
    Expired,
    /// The id was already claimed by another listing attempt.
    AlreadyUsed,
    /// The id is now claimed for this attempt, by this caller.
    Claimed(Caller),
}

/// What was decided, before the records are written.
enum Decision {
    /// The policy's answer, and the groups it was asked about.
    Listed(Listing, Arc<Groups>),
    Refused(Refusal),
}

impl ModelList {
    /// The list shows the models of `groups`, with their prices in `prices`, as they are when it
    /// is asked for.
    pub fn new(
        pool: Pool,
        groups: Arc<ModelGroups>,
        prices: Arc<PriceCatalog>,
        policy: ConfiguredPolicy,
        audit: AuditLog,
    ) -> Self {
        Self {
            pool,
            groups,
            prices,
            policy,
            audit,
        }
    }

    /// The dashboard has already verified the person. Apply the same policy and
    /// prices as the gateway list without claiming a gateway request.
    pub(crate) async fn for_person(&self, caller: &Caller) -> Result<Value, Error> {
        let groups = self.groups.current();
        let listing = self.policy.list(caller, groups.models()).await?;
        Ok(self.priced(&groups, &listing.allowed, SystemTime::now()))
    }

    fn priced(&self, groups: &Groups, allowed: &[bool], now: SystemTime) -> Value {
        let (catalog, at) = (self.prices.current(), crate::prices::micros(now));
        list_body(
            groups
                .models()
                .iter()
                .zip(allowed)
                .filter(|(_, shown)| **shown)
                .map(|(model, _)| model),
            |model| catalog.model_prices(model, at),
        )
    }

    /// The list for the request whose gateway check handed out `request_id`, at `now`: the
    /// answer's JSON body, or a refusal. The decisions are written to the audit log first.
    /// `read` says whether the request reads the list (`GET` or `HEAD`); any other request is
    /// refused with 405, after its id is claimed, so the id cannot be used afterwards.
    pub async fn list(&self, request_id: Option<&str>, read: bool, now: SystemTime) -> ListAnswer {
        let mut record = AuditRecord::new(now, LIST_POINT, "");
        record.action = Some(LIST_ACTION);
        let decision = match self.decide(request_id, read, now, &mut record).await {
            Ok(decision) => decision,
            Err((stage, error)) => {
                tracing::warn!(
                    stage,
                    error = %crate::db::describe_any(&error),
                    request_id = record.request_id.as_deref().unwrap_or("none"),
                    "a model list step failed; refusing"
                );
                Decision::Refused(Refusal::failed(&format!("the {stage} stage failed")))
            }
        };
        let request_id = record.request_id.clone();
        let (answer, records) = match decision {
            Decision::Listed(listing, groups) => {
                let records = groups
                    .models()
                    .iter()
                    .zip(listing.allowed.iter().zip(listing.reasons))
                    .map(|((model, group), (shown, reason))| AuditRecord {
                        model: Some(model.clone()),
                        model_group: Some(group.clone()),
                        allowed: *shown,
                        // The status answered: the list itself was served.
                        status: 200,
                        reason: if *shown {
                            "shown in the model list"
                        } else {
                            "hidden from the model list"
                        }
                        .to_owned(),
                        policy_version: listing.policy_version.clone(),
                        policy_reason: reason,
                        ..record.clone()
                    })
                    .collect();
                let body = self.priced(&groups, &listing.allowed, now);
                (ListAnswer::Listed(body), records)
            }
            Decision::Refused(refusal) => {
                record.status = i16::try_from(refusal.status).unwrap_or(i16::MAX);
                record.reason.clone_from(&refusal.reason);
                (ListAnswer::Refused(refusal), vec![record])
            }
        };
        if let Err(error) = self.audit.record_together(&records).await {
            tracing::warn!(
                error = %crate::db::describe_any(&error),
                request_id = request_id.as_deref().unwrap_or("none"),
                "could not write the model list's audit records; refusing"
            );
            return ListAnswer::Refused(Refusal::failed("the audit record was not written"));
        }
        answer
    }

    /// Everything but the audit records. Fills in `record`, the template of every record, as it
    /// learns more; an error names the step that failed.
    async fn decide(
        &self,
        request_id: Option<&str>,
        read: bool,
        now: SystemTime,
        record: &mut AuditRecord,
    ) -> Result<Decision, (&'static str, Error)> {
        let not_checked = |reason: &str| {
            Decision::Refused(Refusal::new(
                403,
                "forbidden",
                "The request was not checked at the gateway.",
                reason,
            ))
        };
        let Some(request_id) = request_id.filter(|id| is_request_id(id)) else {
            return Ok(not_checked(
                "the model list request carries no request id the gateway check handed out",
            ));
        };
        record.request_id = Some(request_id.to_owned());
        let caller = match self
            .claim(request_id, LIST_MODELS_ACTION, now)
            .await
            .map_err(|error| ("identity", error))?
        {
            Claim::Nothing => {
                return Ok(not_checked(
                    "no model list request allowed at the gateway has this request id",
                ));
            }
            Claim::Expired => {
                return Ok(not_checked(
                    "the gateway check of this request id is too long ago",
                ));
            }
            Claim::AlreadyUsed => {
                return Ok(not_checked(
                    "this request id was already used for a model list",
                ));
            }
            Claim::Claimed(caller) => caller,
        };
        record.name_caller(&caller);
        if !read {
            let mut refusal = Refusal::new(
                405,
                "method_not_allowed",
                "The model list is read with GET.",
                "the model list request does not read the list",
            );
            refusal
                .headers
                .push(("allow".to_owned(), "GET, HEAD".to_owned()));
            return Ok(Decision::Refused(refusal));
        }
        let groups = self.groups.current();
        let listing = self
            .policy
            .list(&caller, groups.models())
            .await
            .map_err(|error| ("policy", error))?;
        Ok(Decision::Listed(listing, groups))
    }

    /// Admits a request to one of KServe's server-level paths if its gateway check allowed it:
    /// claims the request id that check handed out, as the model list does, so an id serves one
    /// request only, within [`CLAIM_WINDOW`], and a request that did not pass the gateway check is
    /// refused with 403. A claim that could not be made is refused with 503. Returns the refusal,
    /// or `None` when the request is admitted.
    pub async fn admit_server_path(
        &self,
        request_id: Option<&str>,
        now: SystemTime,
    ) -> Option<Refusal> {
        let refused = |reason: &str| {
            Refusal::new(
                403,
                "forbidden",
                "The request was not checked at the gateway.",
                reason,
            )
        };
        let Some(request_id) = request_id.filter(|id| is_request_id(id)) else {
            return Some(refused(
                "the request carries no request id the gateway check handed out",
            ));
        };
        match self.claim(request_id, SERVER_STATUS_ACTION, now).await {
            Ok(Claim::Claimed(_)) => None,
            Ok(Claim::Nothing) => Some(refused(
                "no server-level request allowed at the gateway has this request id",
            )),
            Ok(Claim::Expired) => Some(refused(
                "the gateway check of this request id is too long ago",
            )),
            Ok(Claim::AlreadyUsed) => Some(refused("this request id was already used")),
            Err(error) => {
                tracing::warn!(
                    error = %crate::db::describe_any(&error),
                    request_id,
                    "could not claim a server-level request's id; refusing"
                );
                Some(Refusal::failed("the identity stage failed"))
            }
        }
    }

    /// Finds the allowed request at the gateway with `request_id` and the recorded `action`, and,
    /// if its check was within [`CLAIM_WINDOW`] before `now`, claims the id, in one statement.
    /// Of two attempts at once, the second waits for the first's claim to commit and then finds
    /// it. The claims of every path this service serves share one table: a request id belongs to
    /// one request, whatever its path.
    async fn claim(&self, request_id: &str, action: &str, now: SystemTime) -> Result<Claim, Error> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "WITH gateway AS (
                     SELECT request_id, caller_kind, user_id, team_id, org_id, roles,
                            recorded_at > $3::timestamptz - make_interval(secs => $4) AS fresh
                     FROM audit_log
                     WHERE request_id = $1 AND point = 'gateway' AND allowed AND action = $2
                 ), claimed AS (
                     INSERT INTO model_list_claims (request_id)
                     SELECT request_id FROM gateway WHERE fresh
                     ON CONFLICT (request_id) DO NOTHING
                     RETURNING request_id
                 )
                 SELECT caller_kind, user_id, team_id, org_id, roles::text, fresh,
                        EXISTS (SELECT 1 FROM claimed)
                 FROM gateway",
                &[&request_id, &action, &now, &CLAIM_WINDOW.as_secs_f64()],
            )
            .await?;
        let Some(row) = row else {
            return Ok(Claim::Nothing);
        };
        if !row.get::<_, bool>(5) {
            return Ok(Claim::Expired);
        }
        if !row.get::<_, bool>(6) {
            return Ok(Claim::AlreadyUsed);
        }
        let kind = match row.get::<_, Option<&str>>(0) {
            Some("token") => CallerKind::Token,
            Some("api_key") => CallerKind::ApiKey,
            _ => return Err("the gateway check's record names no kind of caller".into()),
        };
        let roles: Vec<String> = match row.get::<_, Option<&str>>(4) {
            Some(roles) => serde_json::from_str(roles)?,
            None => return Err("the gateway check's record names no roles".into()),
        };
        Ok(Claim::Claimed(Caller {
            kind,
            user: row.get(1),
            team: row.get(2),
            org: row.get(3),
            roles,
        }))
    }
}

/// The model list in OpenAI's format, for the `(model, group)` pairs given, each with the prices
/// `prices` gives it: those of its provider routes now.
pub fn list_body<'a>(
    models: impl Iterator<Item = &'a (String, String)>,
    prices: impl Fn(&str) -> Value,
) -> Value {
    let data: Vec<Value> = models
        .map(|(model, group)| {
            json!({
                "id": model, "object": "model", "created": 0, "owned_by": group,
                "prices": prices(model),
            })
        })
        .collect();
    json!({"object": "list", "data": data})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_in_openais_format() {
        let models = [
            ("fraud-detector".to_owned(), "kserve-fraud".to_owned()),
            ("general-chat".to_owned(), "general".to_owned()),
        ];
        let prices = |model: &str| {
            if model == "general-chat" {
                json!([{"server_label": "general-primary"}])
            } else {
                json!([])
            }
        };
        assert_eq!(
            list_body(models.iter(), prices),
            json!({"object": "list", "data": [
                {"id": "fraud-detector", "object": "model", "created": 0, "owned_by": "kserve-fraud",
                 "prices": []},
                {"id": "general-chat", "object": "model", "created": 0, "owned_by": "general",
                 "prices": [{"server_label": "general-primary"}]},
            ]})
        );
        assert_eq!(
            list_body([].iter(), prices),
            json!({"object": "list", "data": []})
        );
    }
}
