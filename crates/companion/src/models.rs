//! The model list: `GET /v1/models` and `GET /models`, showing only the models the caller may use.
//!
//! agentgateway sends these paths to this service through exact-path routes, after the gateway
//! check has allowed the request. By then the gateway has removed the caller's token, so the
//! service finds the caller by the request id the gateway check handed out
//! ([`crate::REQUEST_ID_HEADER`]): that check's audit record names the caller, their team,
//! organization, and roles. The id is 128 random bits, so it cannot be guessed, and it serves one
//! list only (a unique index on the model list's allowed records enforces this), so an id read
//! from a log cannot be used to read the caller's list again.
//!
//! The service then asks the policy service about every model in one AuthZEN batch request, with
//! the `list` action, and answers with the models it allows, in OpenAI's list format. Like every
//! check, the decision is written to the audit log (point `list`) before the answer is sent, and
//! a list whose record cannot be written is refused with 503.
//!
//! Hiding a model from the list does not stop anyone from calling it: every call is still checked
//! on its own.

use std::time::SystemTime;

use deadpool_postgres::Pool;
use serde_json::{Value, json};

use crate::Error;
use crate::audit::AuditLog;
use crate::check::identity::{Caller, CallerKind};
use crate::check::pipeline::{AuditRecord, AuditStage, Refusal};
use crate::check::policy::{ConfiguredPolicy, LIST_ACTION, LIST_MODELS_ACTION};
use crate::is_request_id;

/// The audit record point of a model list decision.
pub const LIST_POINT: &str = "list";

/// What the model list needs: the database to find callers in, every model with its group, the
/// policy, and the audit log.
pub struct ModelList {
    pool: Pool,
    /// Every model and its group, sorted by model name.
    models: Vec<(String, String)>,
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

/// What the gateway check's record says about a model list request.
enum Found {
    /// No allowed model list request at the gateway has this id.
    Nothing,
    /// This id has already been used for a model list.
    AlreadyListed,
    Caller(Caller),
}

impl ModelList {
    /// `models` maps each model to its group, as [`crate::config::Config::model_routes`] does.
    pub fn new(
        pool: Pool,
        models: impl IntoIterator<Item = (String, String)>,
        policy: ConfiguredPolicy,
        audit: AuditLog,
    ) -> Self {
        let mut models: Vec<(String, String)> = models.into_iter().collect();
        models.sort();
        Self {
            pool,
            models,
            policy,
            audit,
        }
    }

    /// The list for the request whose gateway check handed out `request_id`, at `now`: the
    /// answer's JSON body, or a refusal. The decision is written to the audit log first.
    pub async fn list(&self, request_id: Option<&str>, now: SystemTime) -> ListAnswer {
        let mut record = AuditRecord::new(now, LIST_POINT, "");
        record.action = Some(LIST_ACTION);
        let answer = match self.decide(request_id, &mut record).await {
            Ok(answer) => answer,
            Err((stage, error)) => {
                tracing::warn!(
                    stage,
                    error = %crate::db::describe_any(&error),
                    request_id = record.request_id.as_deref().unwrap_or("none"),
                    "a model list step failed; refusing"
                );
                ListAnswer::Refused(Refusal::failed(&format!("the {stage} stage failed")))
            }
        };
        match &answer {
            ListAnswer::Listed(_) => {
                record.allowed = true;
                record.status = 200;
                record.reason = "allowed".to_owned();
            }
            ListAnswer::Refused(refusal) => {
                record.status = i16::try_from(refusal.status).unwrap_or(i16::MAX);
                record.reason.clone_from(&refusal.reason);
            }
        }
        let request_id = record.request_id.clone();
        if let Err(error) = self.audit.record(record).await {
            tracing::warn!(
                error = %crate::db::describe_any(&error),
                request_id = request_id.as_deref().unwrap_or("none"),
                "could not write the model list's audit record; refusing"
            );
            return ListAnswer::Refused(Refusal::failed("the audit record was not written"));
        }
        answer
    }

    /// Everything but the audit record. Fills in `record` as it learns more; an error names the
    /// step that failed.
    async fn decide(
        &self,
        request_id: Option<&str>,
        record: &mut AuditRecord,
    ) -> Result<ListAnswer, (&'static str, Error)> {
        let not_checked = |reason: &str| {
            Refusal::new(
                403,
                "forbidden",
                "The request was not checked at the gateway.",
                reason,
            )
        };
        let Some(request_id) = request_id.filter(|id| is_request_id(id)) else {
            return Ok(ListAnswer::Refused(not_checked(
                "the model list request carries no request id the gateway check handed out",
            )));
        };
        record.request_id = Some(request_id.to_owned());
        let caller = match self
            .find(request_id)
            .await
            .map_err(|error| ("identity", error))?
        {
            Found::Nothing => {
                return Ok(ListAnswer::Refused(not_checked(
                    "no model list request allowed at the gateway has this request id",
                )));
            }
            Found::AlreadyListed => {
                return Ok(ListAnswer::Refused(not_checked(
                    "a model list was already served for this request id",
                )));
            }
            Found::Caller(caller) => caller,
        };
        record.name_caller(&caller);
        let listing = self
            .policy
            .list(&caller, &self.models)
            .await
            .map_err(|error| ("policy", error))?;
        record.policy_version = listing.policy_version;
        Ok(ListAnswer::Listed(list_body(
            self.models
                .iter()
                .zip(&listing.allowed)
                .filter(|(_, allowed)| **allowed)
                .map(|(model, _)| model),
        )))
    }

    /// The caller of the allowed model list request at the gateway with `request_id`.
    async fn find(&self, request_id: &str) -> Result<Found, Error> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT gateway.caller_kind, gateway.user_id, gateway.team_id, gateway.org_id,
                        gateway.roles::text,
                        EXISTS (SELECT 1 FROM audit_log list
                                WHERE list.request_id = gateway.request_id
                                  AND list.point = 'list' AND list.allowed)
                 FROM audit_log gateway
                 WHERE gateway.request_id = $1 AND gateway.point = 'gateway'
                   AND gateway.allowed AND gateway.action = $2",
                &[&request_id, &LIST_MODELS_ACTION],
            )
            .await?;
        let Some(row) = row else {
            return Ok(Found::Nothing);
        };
        if row.get::<_, bool>(5) {
            return Ok(Found::AlreadyListed);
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
        Ok(Found::Caller(Caller {
            kind,
            user: row.get(1),
            team: row.get(2),
            org: row.get(3),
            roles,
        }))
    }
}

/// The model list in OpenAI's format, for the `(model, group)` pairs given.
pub fn list_body<'a>(models: impl Iterator<Item = &'a (String, String)>) -> Value {
    let data: Vec<Value> = models
        .map(|(model, group)| {
            json!({"id": model, "object": "model", "created": 0, "owned_by": group})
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
        assert_eq!(
            list_body(models.iter()),
            json!({"object": "list", "data": [
                {"id": "fraud-detector", "object": "model", "created": 0, "owned_by": "kserve-fraud"},
                {"id": "general-chat", "object": "model", "created": 0, "owned_by": "general"},
            ]})
        );
        assert_eq!(list_body([].iter()), json!({"object": "list", "data": []}));
    }
}
