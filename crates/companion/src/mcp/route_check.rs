//! The check of an MCP route: who is calling. agentgateway asks it (`extAuthz`) before anything
//! else happens to a request, and only the caller it names can reach the hook.
//!
//! agentgateway has verified an access token, if there is one. An API key is looked up here, with
//! [`SignInRule::resolve`]. An allowing answer names the caller in the metadata entry
//! [`IDENTITY_ENTRY`], which the hook's processors pass on, and always removes both credential
//! headers, so that no key reaches an MCP server.
//!
//! A refusal tells the caller why. With a public MCP URL in the settings, a 401 also says where
//! that address describes its sign-in, as clients expect (RFC 9728). If the check fails, the
//! request is refused with 503.
//!
//! A refusal is recorded in the audit log if a verified token or a known key was sent. Others are
//! only counted, because anyone who can reach the address could fill the log with them. What an
//! allowed caller then does is recorded by the hook.

use std::sync::Arc;
use std::time::{Instant, SystemTime};

use deadpool_postgres::Pool;
use envoy_types::ext_authz::v3::pb::CheckResponse;
use envoy_types::pb::envoy::service::auth::v3::AttributeContext;
use serde_json::{Map, json};

use super::{IDENTITY_ENTRY, MCP_POINT, recorded_method};
use crate::Error;
use crate::check::identity::{Api, Caller, KEY_HEADER, SignInRule};
use crate::check::input::{json_to_struct, verified_token};
use crate::check::pipeline::{AuditRecord, AuditStage, Identified, Refusal, new_request_id};
use crate::check::service::{allowed, denied};
use crate::config::Config;
use crate::metrics::{CheckOutcome, Metrics, Point, Stage};

/// The JSON-RPC error codes that agentgateway gives the hook's answers: one for a refusal, and one
/// for a check that failed, after which a retry may work.
const REFUSED_CODE: i32 = -32001;
const FAILED_CODE: i32 = -32603;

/// The header in which the gateway puts the method of the request, for the audit log.
const METHOD_HEADER: &str = "x-agw-plus-mcp-method";

/// A refusal, and the id of its audit record if it has one.
type Refused = (Refusal, Option<String>);

/// The check (see the module documentation).
pub struct RouteCheck<A> {
    sign_in: SignInRule,
    pool: Pool,
    audit: A,
    metrics: Arc<Metrics>,
    /// The `WWW-Authenticate` header of a 401, if callers can sign in.
    challenge: Option<String>,
}

impl<A: AuditStage> RouteCheck<A> {
    pub fn new(config: &Config, pool: Pool, audit: A, metrics: Arc<Metrics>) -> Self {
        Self {
            sign_in: SignInRule::from_config(config),
            pool,
            audit,
            metrics,
            challenge: config.sign_in.mcp_resource.as_deref().map(challenge),
        }
    }

    pub(crate) async fn check(&self, attributes: &AttributeContext) -> CheckResponse {
        let started = Instant::now();
        let (refused, outcome) = match self.identify(attributes).await {
            // The hook counts what becomes of the request.
            Ok(Ok(caller)) => return named(&caller),
            Ok(Err(refused)) => (refused, CheckOutcome::Refused),
            Err((stage, error)) => {
                self.metrics.count_stage_error(stage);
                tracing::warn!(
                    stage = stage.name(),
                    error = %crate::db::describe_any(&error),
                    "an MCP check step failed; refusing"
                );
                let refusal = Refusal::failed("the MCP route check failed");
                ((refusal, None), CheckOutcome::Failed)
            }
        };
        self.metrics
            .count_check(Point::Mcp, outcome, started.elapsed().as_secs_f64());
        denied(&self.for_client(refused))
    }

    /// The caller, or the refusal once it is recorded.
    async fn identify(
        &self,
        attributes: &AttributeContext,
    ) -> Result<Result<Caller, Refused>, (Stage, Error)> {
        let token = verified_token(attributes);
        let none = Default::default();
        let headers = attributes
            .request
            .as_ref()
            .and_then(|request| request.http.as_ref())
            .map_or(&none, |http| &http.headers);
        let identified = self
            .sign_in
            .resolve(&self.pool, Api::Mcp, token.as_ref(), headers)
            .await
            .map_err(|error| (Stage::Identity, error))?;
        let (caller, refusal) = match identified {
            Identified::Caller(caller) => return Ok(Ok(caller)),
            Identified::Blocked { caller, refusal } => (Some(caller), refusal),
            Identified::Refused(refusal) => (None, refusal),
        };
        if token.is_none() && caller.is_none() {
            return Ok(Err((refusal, None)));
        }
        let request_id = new_request_id().map_err(|error| (Stage::Request, error))?;
        let mut record = AuditRecord::new(SystemTime::now(), MCP_POINT, "");
        record.request_id = Some(request_id.clone());
        record.action = headers
            .get(METHOD_HEADER)
            .and_then(|method| recorded_method(method));
        if let Some(caller) = &caller {
            record.name_caller(caller);
        }
        record.status = i16::try_from(refusal.status).unwrap_or(403);
        record.reason.clone_from(&refusal.reason);
        self.audit
            .record(record)
            .await
            .map_err(|error| (Stage::Audit, error))?;
        Ok(Err((refusal, Some(request_id))))
    }

    /// The refusal as an MCP client expects it: a JSON-RPC error with the same codes as the
    /// hook's (see [`super::refusal`]), and where to sign in.
    fn for_client(&self, (mut refusal, request_id): Refused) -> Refusal {
        let (code, number) = match refusal.status {
            401 => ("credential_not_valid", REFUSED_CODE),
            403 if refusal.body["error"]["type"] == "blocked" => ("caller_blocked", REFUSED_CODE),
            403 => ("no_tool_access", REFUSED_CODE),
            _ => ("temporarily_unavailable", FAILED_CODE),
        };
        let message = refusal.body["error"]["message"].as_str();
        let mut text = format!("{code}: {}", message.unwrap_or_default());
        if let Some(id) = &request_id {
            text.push_str(&format!(" Request ID: {id}"));
        }
        refusal.body = json!({"jsonrpc": "2.0", "id": null, "error": {
            "code": number, "message": text,
            "data": {"code": code, "requestId": request_id},
        }});
        if let Some(challenge) = &self.challenge {
            for (_, value) in refusal
                .headers
                .iter_mut()
                .filter(|(name, _)| name == "www-authenticate")
            {
                value.clone_from(challenge);
            }
        }
        refusal
    }
}

/// An allowing answer that names the caller and removes the credentials.
fn named(caller: &Caller) -> CheckResponse {
    let mut answer = allowed(&[], &[KEY_HEADER.to_owned(), "authorization".to_owned()]);
    let entries = Map::from_iter([(IDENTITY_ENTRY.to_owned(), json!(caller))]);
    answer.dynamic_metadata = Some(json_to_struct(&entries));
    answer
}

/// The `WWW-Authenticate` value that names the sign-in description of `resource`: its URL with the
/// well-known path put before its own path.
fn challenge(resource: &str) -> String {
    let host = resource.find("://").map_or(0, |scheme| scheme + 3);
    let path = resource[host..]
        .find('/')
        .map_or(resource.len(), |path| host + path);
    let (origin, path) = resource.split_at(path);
    let path = path.trim_end_matches('/');
    format!(r#"Bearer resource_metadata="{origin}/.well-known/oauth-protected-resource{path}""#)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::identity::CallerKind;

    #[test]
    fn the_challenge_names_the_sign_in_description_of_the_address() {
        for (resource, expected) in [
            (
                "https://mcp.example/mcp",
                "https://mcp.example/.well-known/oauth-protected-resource/mcp",
            ),
            (
                "http://127.0.0.1:3000/a/mcp/",
                "http://127.0.0.1:3000/.well-known/oauth-protected-resource/a/mcp",
            ),
            (
                "https://mcp.example",
                "https://mcp.example/.well-known/oauth-protected-resource",
            ),
        ] {
            assert_eq!(
                challenge(resource),
                format!(r#"Bearer resource_metadata="{expected}""#)
            );
        }
    }

    #[test]
    fn the_hook_reads_back_the_caller_that_the_answer_names() {
        for team in [Some("blue".to_owned()), None] {
            let caller = Caller {
                kind: CallerKind::ApiKey,
                user: Some("key:ci".to_owned()),
                team,
                org: None,
                roles: vec!["analyst".to_owned()],
            };
            let answer = named(&caller);
            assert_eq!(
                super::super::caller(answer.dynamic_metadata.as_ref()),
                Some(caller)
            );
        }
    }
}
