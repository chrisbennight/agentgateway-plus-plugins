//! Whether a caller may use a model: the policy stage.
//!
//! The settings choose one of two policies; without a choice it is the first:
//!
//! - [`CedarAuthzen`] asks the Cedar policy service (`crates/cedar-pdp`) over the AuthZEN
//!   Authorization API on every gateway check and every server attempt. Anything other than a
//!   clear answer within the time limit refuses the request (see [`CedarAuthzen`]).
//! - [`AllowSignedIn`] lets every signed-in caller use every model that has a server group. It
//!   allows far more than a real policy would, so it must be chosen by name.
//!
//! # What is sent
//!
//! Each question is one AuthZEN evaluation request, built from the caller and the target:
//!
//! - **Subject**: type `user`. A caller with an access token is `issuer#subject`, the same user
//!   the audit log and the budgets name. agentgateway passes on an API key's metadata but nothing
//!   that identifies the key itself, and every key names its team, so a caller with an API key is
//!   `apikey:<team>`: all keys of one team are one subject, and policies should allow keys by
//!   team (`principal in Team::"..."`). Token users never have that form, because an issuer is a
//!   URL. The properties are `team` and `organization` when the caller has them, and `roles`
//!   (possibly empty).
//! - **Action**, from the request path (see [`action_for_path`]): `/v1/chat/completions` is
//!   `chat`, `/v1/responses` (the Responses API) is `responses`, `/v1/embeddings` is
//!   `embeddings`, audio uses `speech` or `transcribe`, `/v1/messages` is `messages`, a KServe inference
//!   call (`/v2/models/{name}/infer`, optionally with `/versions/{version}` before `infer`) is
//!   `infer`, and KServe's model metadata and readiness paths (`/v2/models/{name}` and
//!   `/v2/models/{name}/ready`, with the same optional version) are `list`, because they only
//!   show that the model exists, as the model list does. The gateway check's routing already
//!   refuses any other path with 404 (see [`crate::check::routing`]); should one still get here,
//!   it is refused with 403 without asking, so a new kind of call cannot slip past the policies
//!   under another action's name.
//! - **Resource**: type `model`, the model's name as its id, and the properties `group` (its
//!   server group) and, at a server check only, `server` (the label of the server about to be
//!   tried).
//!
//! Requests that name no model (the model lists and KServe's server-level paths) reach no model
//! server, so they are allowed without asking. The model list then asks about every model in one
//! AuthZEN batch request (see [`ConfiguredPolicy::list`]).
//!
//! # MCP tools
//!
//! A tool call is asked about with the same subject, except that a named API key is
//! `key:<team>#<name>`, so a policy can permit one key as well as its team; the tool as the action (its name as the
//! server knows it), the resource `{"type": "mcp_server", "id": <server>}`, and the call's
//! arguments as the context's `input` (see [`tool_call_request`]). A tool list asks, in batches,
//! whether each tool could be permitted: the same questions without a context (see
//! [`tool_listing_request`]). The Cedar policy service's README describes how it decides both.
//! From the answer to a call, two optional context members go to the audit log: `message`, which
//! explains a refusal, and `skipped_policies`, the ids of policies left out of the decision because
//! an argument has another type than they expect. Two more say what a refused caller may be told:
//! `tool_visible`, that the caller is shown the tool, and `argument`, which one to correct.
//! Only the Cedar policy decides MCP requests: with the allow-signed-in policy every MCP question
//! is an error, which refuses the request.

use std::time::Duration;

use axum::body::Bytes;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::Error;
use crate::check::identity::{API_KEY_SUBJECT_PREFIX, Caller, CallerKind};
use crate::check::input::Point;
use crate::check::pipeline::{
    PolicyDecision, PolicyStage, Refusal, Target, Verdict, WrongArgument,
};
use crate::config::{CedarSettings, Policy};

/// The AuthZEN endpoint for one access question, under the policy service's URL.
pub const EVALUATION_PATH: &str = "/access/v1/evaluation";

/// The AuthZEN endpoint for several access questions in one request.
pub const EVALUATIONS_PATH: &str = "/access/v1/evaluations";

/// The policy action asked about each model when listing models: may the caller see it?
pub const LIST_ACTION: &str = "list";

/// The action recorded for the model list paths at the gateway check.
pub const LIST_MODELS_ACTION: &str = "list_models";

/// The action recorded for KServe's server-level health and metadata paths.
pub const SERVER_STATUS_ACTION: &str = "server_status";

/// The AuthZEN resource type of an MCP server.
pub const MCP_SERVER_RESOURCE: &str = "mcp_server";

/// The most questions the policy service answers in one batch. A longer tool list is asked about
/// in several.
pub const MAX_BATCH: usize = 1000;

/// The largest answer read from the policy service. Its answers are a few hundred bytes.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// The most bytes read per model from a batch answer. The policy service's largest decision is
/// about 9 KiB (it lists at most 32 policy ids of at most 256 bytes each, with the version and
/// reason), and an ordinary one about 150 bytes.
pub const MAX_DECISION_BYTES: usize = 16 * 1024;

/// The largest batch answer read for `count` models: [`MAX_DECISION_BYTES`] per model and 1 KiB
/// for the rest. For the 1,000 models the settings allow, that is about 16 MiB.
pub fn max_listing_bytes(count: usize) -> usize {
    count * MAX_DECISION_BYTES + 1024
}

/// The longest policy version or reason accepted from the policy service, in bytes. Both are
/// short fixed texts; the limit keeps audit records small.
const MAX_POLICY_TEXT_BYTES: usize = 256;

/// The longest explanation or list of skipped policies kept from the policy service, in bytes.
const MAX_POLICY_MESSAGE_BYTES: usize = 1024;

/// Every signed-in caller may use every model that has a server group.
#[derive(Clone, Copy, Debug, Default)]
pub struct AllowSignedIn;

impl PolicyStage for AllowSignedIn {
    async fn authorize(
        &self,
        _caller: &Caller,
        _target: &Target<'_>,
    ) -> Result<PolicyDecision, Error> {
        Ok(Verdict::Allow.into())
    }
}

/// Which models of a list the caller may see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listing {
    /// One answer per model, in the order asked.
    pub allowed: Vec<bool>,
    /// The policy service's reason for each answer, in the same order; empty when no policy
    /// service decided or it gave none.
    pub reasons: Vec<Option<String>>,
    /// The version of the policies that decided, when a policy service decided.
    pub policy_version: Option<String>,
}

/// The policy the settings chose.
#[derive(Clone, Debug)]
pub enum ConfiguredPolicy {
    AllowSignedIn(AllowSignedIn),
    Cedar(Box<CedarAuthzen>),
}

impl ConfiguredPolicy {
    pub fn new(settings: &Policy) -> Result<Self, Error> {
        Ok(match settings {
            Policy::AllowSignedIn {} => Self::AllowSignedIn(AllowSignedIn),
            Policy::Cedar(settings) => Self::Cedar(Box::new(CedarAuthzen::new(settings)?)),
        })
    }

    /// Which of `models` (each a model and its server group) `caller` may see in the model list:
    /// the `list` action on each. The allow-signed-in policy shows every model; the Cedar policy
    /// asks about all of them in one batch request.
    pub async fn list(
        &self,
        caller: &Caller,
        models: &[(String, String)],
    ) -> Result<Listing, Error> {
        match self {
            Self::AllowSignedIn(_) => Ok(Listing {
                allowed: vec![true; models.len()],
                reasons: vec![None; models.len()],
                policy_version: None,
            }),
            Self::Cedar(policy) => policy.list(caller, models).await,
        }
    }
}

impl ConfiguredPolicy {
    /// May `caller` call `tool` of `server` with `arguments`? Only the Cedar policy answers.
    pub async fn call_tool(
        &self,
        caller: &Caller,
        server: &str,
        tool: &str,
        arguments: &Map<String, Value>,
    ) -> Result<PolicyDecision, Error> {
        match self {
            Self::AllowSignedIn(_) => Err(ONLY_CEDAR.into()),
            Self::Cedar(policy) => policy.call_tool(caller, server, tool, arguments).await,
        }
    }

    /// Which of `tools` (each a server and a tool) `caller` could be permitted to call: the answers
    /// of each batch, in the order asked. Only the Cedar policy answers.
    pub async fn list_tools(
        &self,
        caller: &Caller,
        tools: &[(String, String)],
    ) -> Result<Vec<Listing>, Error> {
        match self {
            Self::AllowSignedIn(_) => Err(ONLY_CEDAR.into()),
            Self::Cedar(policy) => policy.list_tools(caller, tools).await,
        }
    }
}

/// Why the allow-signed-in policy answers no MCP question.
const ONLY_CEDAR: &str = "MCP requests are decided only by the Cedar policy";

impl PolicyStage for ConfiguredPolicy {
    async fn authorize(
        &self,
        caller: &Caller,
        target: &Target<'_>,
    ) -> Result<PolicyDecision, Error> {
        match self {
            Self::AllowSignedIn(policy) => policy.authorize(caller, target).await,
            Self::Cedar(policy) => policy.authorize(caller, target).await,
        }
    }
}

/// Asks the Cedar policy service over AuthZEN (see the module documentation for what is sent).
///
/// Only an answer with status 200 whose body is a JSON object with a `decision` of `true` or
/// `false` and a `context.policy_version` text counts. `true` allows; `false` refuses with 403.
/// No answer within the time limit, a refused connection, any other status, a body that is not
/// such an object, or a body larger than 64 KiB is an error, which the pipeline turns into a 503
/// refusal: a request is never allowed because the policy service could not be asked.
///
/// The name in the settings may stand for several copies of the service. A connection goes to one
/// that accepts it, and a question whose connection breaks before the answer is asked once more on
/// a new connection, all within the time limit. So one copy can stop without a refusal.
///
/// The service is reached over plain HTTP, with no proxy and without following redirects, so it
/// must be on a private network, as the policy service itself requires.
#[derive(Clone, Debug)]
pub struct CedarAuthzen {
    client: reqwest::Client,
    /// Keeps no connection open. Asks again after a broken connection, because the other open
    /// connections of `client` may lead to the same stopped copy.
    fresh: reqwest::Client,
    endpoint: reqwest::Url,
    batch_endpoint: reqwest::Url,
    timeout: Duration,
    tool_call_timeout: Duration,
    tool_list_timeout: Duration,
}

impl CedarAuthzen {
    pub fn new(settings: &CedarSettings) -> Result<Self, Error> {
        let endpoint = settings.url()?.join(EVALUATION_PATH)?;
        let batch_endpoint = settings.url()?.join(EVALUATIONS_PATH)?;
        let timeout = Duration::from_millis(settings.timeout_ms);
        let builder = || {
            reqwest::Client::builder()
                // The policy service is on the private network; a proxy named in the environment
                // must not see or answer access questions.
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(timeout)
        };
        Ok(Self {
            client: builder().build()?,
            fresh: builder().pool_max_idle_per_host(0).build()?,
            endpoint,
            batch_endpoint,
            timeout,
            tool_call_timeout: Duration::from_millis(settings.tool_call_timeout_ms),
            tool_list_timeout: Duration::from_millis(settings.tool_list_timeout_ms),
        })
    }

    /// Asks whether `caller` may see each of `models`, in one batch request within the time
    /// limit. Anything but a clear answer for every model is an error, as for one question.
    pub async fn list(
        &self,
        caller: &Caller,
        models: &[(String, String)],
    ) -> Result<Listing, Error> {
        if models.is_empty() {
            return Ok(Listing {
                allowed: Vec::new(),
                reasons: Vec::new(),
                policy_version: None,
            });
        }
        let request = list_request(caller, models)?;
        let body = match tokio::time::timeout(
            self.timeout,
            self.post(
                self.batch_endpoint.clone(),
                &request,
                max_listing_bytes(models.len()),
            ),
        )
        .await
        {
            Ok(body) => body?,
            Err(_) => {
                return Err(format!(
                    "the policy service did not answer within {} ms",
                    self.timeout.as_millis()
                )
                .into());
            }
        };
        read_listing(&body, models.len())
    }

    /// May `caller` call `tool` of `server` with `arguments`? One evaluation request within the
    /// time limit; anything but a clear answer is an error.
    pub async fn call_tool(
        &self,
        caller: &Caller,
        server: &str,
        tool: &str,
        arguments: &Map<String, Value>,
    ) -> Result<PolicyDecision, Error> {
        let request = tool_call_request(caller, server, tool, arguments)?;
        within(
            self.tool_call_timeout,
            "policy.tool_call_timeout_ms",
            self.ask(&request),
        )
        .await
    }

    /// Which of `tools` (each a server and a tool) `caller` could be permitted to call, asked in
    /// batches of [`MAX_BATCH`] that share one time limit. Anything but a clear answer for every
    /// tool is an error. Each batch has a policy version of its own, because the policies can
    /// change between two of them.
    pub async fn list_tools(
        &self,
        caller: &Caller,
        tools: &[(String, String)],
    ) -> Result<Vec<Listing>, Error> {
        within(
            self.tool_list_timeout,
            "policy.tool_list_timeout_ms",
            async {
                let mut listings = Vec::new();
                for batch in tools.chunks(MAX_BATCH) {
                    let request = tool_listing_request(caller, batch)?;
                    let limit = max_listing_bytes(batch.len());
                    let endpoint = self.batch_endpoint.clone();
                    let body = self.post(endpoint, &request, limit).await?;
                    listings.push(read_listing(&body, batch.len())?);
                }
                Ok(listings)
            },
        )
        .await
    }

    /// Sends one evaluation request and reads the decision.
    async fn ask(&self, request: &Value) -> Result<PolicyDecision, Error> {
        read_decision(
            &self
                .post(self.endpoint.clone(), request, MAX_ANSWER_BYTES)
                .await?,
        )
    }

    /// Posts `request` to `endpoint` and returns the body of a 200 answer of at most `limit`
    /// bytes. If the connection fails, it does so once more on a new one: a question changes
    /// nothing, so it is safe to repeat, and another copy of the service may answer.
    async fn post(
        &self,
        endpoint: reqwest::Url,
        request: &Value,
        limit: usize,
    ) -> Result<Vec<u8>, Error> {
        // Shared by both attempts rather than copied: a tool call can hold several megabytes.
        let request = Bytes::from(serde_json::to_vec(request)?);
        match Self::post_once(&self.client, endpoint.clone(), request.clone(), limit).await {
            Err(error) if error.is::<reqwest::Error>() => {
                tracing::warn!(
                    error = %crate::db::describe_any(&error),
                    "the connection to the policy service failed; asking once more"
                );
                Self::post_once(&self.fresh, endpoint, request, limit).await
            }
            answered => answered,
        }
    }

    async fn post_once(
        client: &reqwest::Client,
        endpoint: reqwest::Url,
        request: Bytes,
        limit: usize,
    ) -> Result<Vec<u8>, Error> {
        let mut response = client
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(request)
            .send()
            .await?;
        let status = response.status();
        if status != reqwest::StatusCode::OK {
            return Err(format!(
                "the policy service answered with status {}",
                status.as_u16()
            )
            .into());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > limit {
                return Err(format!(
                    "the policy service's answer is over the limit of {limit} bytes: at least {} \
                     bytes",
                    body.len() + chunk.len()
                )
                .into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

/// The answer of `asked`, or an error naming `setting` once `limit` has passed.
async fn within<T>(
    limit: Duration,
    setting: &str,
    asked: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::time::timeout(limit, asked).await.map_err(|_| {
        format!(
            "the policy service did not answer within {} ms ({setting})",
            limit.as_millis()
        )
    })?
}

impl PolicyStage for CedarAuthzen {
    async fn authorize(
        &self,
        caller: &Caller,
        target: &Target<'_>,
    ) -> Result<PolicyDecision, Error> {
        let (Some(model), Some(group)) = (target.model, target.group) else {
            // Only the paths that need no model get here without one; they reach no model.
            return Ok(Verdict::Allow.into());
        };
        let Some(action) = action_for_path(target.path) else {
            return Ok(Verdict::Refuse(Refusal::new(
                403,
                "forbidden",
                "This kind of request is not allowed.",
                "the path is no action the policies decide",
            ))
            .into());
        };
        let request = evaluation_request(caller, action, model, group, target.point)?;
        match tokio::time::timeout(self.timeout, self.ask(&request)).await {
            Ok(decision) => decision,
            Err(_) => Err(format!(
                "the policy service did not answer within {} ms",
                self.timeout.as_millis()
            )
            .into()),
        }
    }
}

/// The policy action for a request path, or `None` for a path no action covers (see the module
/// documentation).
pub fn action_for_path(path: &str) -> Option<&'static str> {
    match path {
        "/v1/chat/completions" => Some("chat"),
        "/v1/responses" => Some("responses"),
        "/v1/realtime" => Some("realtime"),
        "/v1/audio/speech" => Some("speech"),
        "/v1/images/generations" => Some("generate_image"),
        "/v1/images/edits" => Some("edit_image"),
        "/v1/audio/transcriptions" => Some("transcribe"),
        "/v1/embeddings" => Some("embeddings"),
        "/v1/messages" => Some("messages"),
        _ => kserve_action(path),
    }
}

/// The action an audit record names for a request to `path`: the policy action of a path naming a
/// model, [`LIST_MODELS_ACTION`] for the model list paths, [`SERVER_STATUS_ACTION`] for KServe's
/// server-level paths, and `None` for any other path.
pub fn recorded_action(path: &str) -> Option<&'static str> {
    match path {
        "/v1/models" | "/models" => Some(LIST_MODELS_ACTION),
        "/v2" | "/v2/health/live" | "/v2/health/ready" => Some(SERVER_STATUS_ACTION),
        _ => action_for_path(path),
    }
}

/// The action for a KServe path naming a model.
fn kserve_action(path: &str) -> Option<&'static str> {
    let rest = path.strip_prefix("/v2/models/")?;
    let parts: Vec<&str> = rest.split('/').collect();
    let after_model = match parts.as_slice() {
        [model, rest @ ..] if !model.is_empty() => rest,
        _ => return None,
    };
    let after_version = match after_model {
        ["versions", version, rest @ ..] if !version.is_empty() => rest,
        other => other,
    };
    match after_version {
        [] | ["ready"] => Some("list"),
        ["infer"] => Some("infer"),
        _ => None,
    }
}

/// The AuthZEN evaluation request for `caller` doing `action` on `model` in `group`, at `point`.
pub fn evaluation_request(
    caller: &Caller,
    action: &str,
    model: &str,
    group: &str,
    point: &Point,
) -> Result<Value, Error> {
    let mut resource = Map::new();
    resource.insert("group".to_owned(), json!(group));
    if let Point::Server { label } = point {
        resource.insert("server".to_owned(), json!(label));
    }
    Ok(json!({
        "subject": subject(caller)?,
        "action": {"name": action},
        "resource": {"type": "model", "id": model, "properties": resource},
    }))
}

/// The AuthZEN batch request asking whether `caller` may list each of `models` (each a model and
/// its group): the subject and action once, and one entry per model, every one evaluated.
pub fn list_request(caller: &Caller, models: &[(String, String)]) -> Result<Value, Error> {
    let evaluations: Vec<Value> = models
        .iter()
        .map(|(model, group)| {
            json!({"resource": {"type": "model", "id": model, "properties": {"group": group}}})
        })
        .collect();
    Ok(json!({
        "subject": subject(caller)?,
        "action": {"name": LIST_ACTION},
        "evaluations": evaluations,
        "options": {"evaluations_semantic": "execute_all"},
    }))
}

/// The AuthZEN evaluation request for `caller` calling `tool` of `server` with `arguments`.
pub fn tool_call_request(
    caller: &Caller,
    server: &str,
    tool: &str,
    arguments: &Map<String, Value>,
) -> Result<Value, Error> {
    Ok(json!({
        "subject": subject(caller)?,
        "action": {"name": tool},
        "resource": {"type": MCP_SERVER_RESOURCE, "id": server},
        "context": {"input": arguments},
    }))
}

/// The AuthZEN batch request asking whether `caller` could be permitted to call each of `tools`
/// (each a server and a tool): no context, so the policy service answers whether some arguments
/// could be permitted.
pub fn tool_listing_request(caller: &Caller, tools: &[(String, String)]) -> Result<Value, Error> {
    let evaluations: Vec<Value> = tools
        .iter()
        .map(|(server, tool)| {
            json!({
                "action": {"name": tool},
                "resource": {"type": MCP_SERVER_RESOURCE, "id": server},
            })
        })
        .collect();
    Ok(json!({
        "subject": subject(caller)?,
        "evaluations": evaluations,
        "options": {"evaluations_semantic": "execute_all"},
    }))
}

/// The AuthZEN subject for `caller` (see the module documentation).
fn subject(caller: &Caller) -> Result<Value, Error> {
    let id = match (caller.kind, &caller.user, &caller.team) {
        // A token user, or a named key on an MCP request.
        (_, Some(user), _) => user.clone(),
        (CallerKind::ApiKey, None, Some(team)) => format!("{API_KEY_SUBJECT_PREFIX}{team}"),
        // The identity stage never lets such a caller through; refuse rather than guess.
        _ => return Err("the caller has no user or team to ask the policy service about".into()),
    };
    let mut subject = Map::new();
    if let Some(team) = &caller.team {
        subject.insert("team".to_owned(), json!(team));
    }
    if let Some(org) = &caller.org {
        subject.insert("organization".to_owned(), json!(org));
    }
    subject.insert("roles".to_owned(), json!(caller.roles));
    Ok(json!({"type": "user", "id": id, "properties": subject}))
}

/// Reads an evaluation answer's body (see [`CedarAuthzen`] for what counts).
pub fn read_decision(body: &[u8]) -> Result<PolicyDecision, Error> {
    // Read into typed fields rather than a JSON value: a value keeps only the last of two
    // members with the same name, so `{"decision": false, "decision": true}` could read as an
    // allow. Derived fields refuse a repeated name as an error, which refuses the request.
    // Derived fields would also read a JSON array by position, so first require the answer and
    // its context to be JSON objects.
    let shape: Value = serde_json::from_slice(body)
        .map_err(|_| "the policy service's answer is not a clear decision")?;
    if !matches!(&shape, Value::Object(top) if matches!(top.get("context"), Some(Value::Object(_))))
    {
        return Err("the policy service's answer is not a clear decision".into());
    }
    let answer: EvaluationAnswer = serde_json::from_slice(body)
        .map_err(|_| "the policy service's answer is not a clear decision")?;
    decision_from(answer)
}

/// Reads a batch answer's body for `count` questions: every entry must be a clear decision, as
/// [`read_decision`] requires of one, there must be exactly `count` of them, and all must name
/// the same policy version.
pub fn read_listing(body: &[u8], count: usize) -> Result<Listing, Error> {
    const UNCLEAR: &str = "the policy service's batch answer is not a clear decision";
    // As in `read_decision`: check the shape as JSON first, so no array is read by position,
    // then read typed fields, which refuse a repeated name.
    let shape: Value = serde_json::from_slice(body).map_err(|_| UNCLEAR)?;
    let entries_are_objects = match &shape {
        Value::Object(top) => match top.get("evaluations") {
            Some(Value::Array(entries)) => entries.iter().all(|entry| {
                matches!(entry, Value::Object(entry)
                    if matches!(entry.get("context"), Some(Value::Object(_))))
            }),
            _ => false,
        },
        _ => false,
    };
    if !entries_are_objects {
        return Err(UNCLEAR.into());
    }
    let answer: EvaluationsAnswer = serde_json::from_slice(body).map_err(|_| UNCLEAR)?;
    if answer.evaluations.len() != count {
        return Err("the policy service's batch answer has the wrong number of decisions".into());
    }
    let mut allowed = Vec::with_capacity(count);
    let mut reasons = Vec::with_capacity(count);
    let mut version: Option<String> = None;
    for entry in answer.evaluations {
        let decision = decision_from(entry)?;
        match (&version, &decision.policy_version) {
            (None, _) => version.clone_from(&decision.policy_version),
            (Some(first), Some(this)) if first == this => {}
            _ => return Err("the policy service's batch answer names two policy versions".into()),
        }
        allowed.push(decision.verdict == Verdict::Allow);
        reasons.push(decision.policy_reason);
    }
    Ok(Listing {
        allowed,
        reasons,
        policy_version: version,
    })
}

/// A typed answer as a decision, if its policy version and reason are usable.
fn decision_from(answer: EvaluationAnswer) -> Result<PolicyDecision, Error> {
    if !storable(&answer.context.policy_version) {
        return Err("the policy service's answer has no usable policy version".into());
    }
    if answer
        .context
        .reason
        .as_deref()
        .is_some_and(|reason| !storable(reason))
    {
        return Err("the policy service's reason is not usable text".into());
    }
    let verdict = if answer.decision {
        Verdict::Allow
    } else {
        Verdict::Refuse(Refusal::new(
            403,
            "forbidden",
            "You may not use this model.",
            "the policy does not allow the request",
        ))
    };
    Ok(PolicyDecision {
        verdict,
        policy_version: Some(answer.context.policy_version),
        policy_reason: answer.context.reason,
        policy_message: answer.context.message.as_str().and_then(kept),
        skipped_policies: answer
            .context
            .skipped_policies
            .as_array()
            .map(|ids| ids.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .and_then(|ids| kept(&ids.join(", "))),
        tool_visible: answer.context.tool_visible == true,
        wrong_argument: wrong_argument(&answer.context.argument),
    })
}

/// The argument a refusal names, or `None` if `argument` does not have the form this service knows.
fn wrong_argument(argument: &Value) -> Option<WrongArgument> {
    let text = |member: &str| argument[member].as_str().and_then(kept);
    let expected = text("expected");
    (expected.is_some() || argument["missing"] == true).then_some(WrongArgument {
        name: text("name")?,
        expected,
    })
}

/// The parts of an AuthZEN batch answer this service reads.
#[derive(Deserialize)]
struct EvaluationsAnswer {
    evaluations: Vec<EvaluationAnswer>,
}

/// The parts of an AuthZEN evaluation answer this service reads. Other members are ignored.
#[derive(Deserialize)]
struct EvaluationAnswer {
    decision: bool,
    context: AnswerContext,
}

#[derive(Deserialize)]
struct AnswerContext {
    policy_version: String,
    reason: Option<String>,
    // AuthZEN leaves the context to each policy service, so another one may use these names for
    // something else. That must not make its decision unreadable.
    #[serde(default)]
    message: Value,
    #[serde(default)]
    skipped_policies: Value,
    #[serde(default)]
    tool_visible: Value,
    #[serde(default)]
    argument: Value,
}

/// As much of `text` as the audit log takes: at most [`MAX_POLICY_MESSAGE_BYTES`], and nothing of a
/// text that is empty or that Postgres cannot store.
fn kept(text: &str) -> Option<String> {
    let mut end = text.len().min(MAX_POLICY_MESSAGE_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (!text.is_empty() && !text.contains('\0')).then(|| text[..end].to_owned())
}

/// Short non-empty text Postgres can store.
fn storable(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_POLICY_TEXT_BYTES && !text.contains('\0')
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;

    use super::*;

    fn alice() -> Caller {
        Caller {
            kind: CallerKind::Token,
            user: Some("https://issuer#alice".to_owned()),
            team: Some("ml-platform".to_owned()),
            org: Some("acme".to_owned()),
            roles: vec!["researcher".to_owned()],
        }
    }

    fn api_key() -> Caller {
        Caller {
            kind: CallerKind::ApiKey,
            user: None,
            team: Some("batch".to_owned()),
            org: None,
            roles: Vec::new(),
        }
    }

    fn server() -> Point {
        Point::Server {
            label: "kserve-fraud-primary".to_owned(),
        }
    }

    #[test]
    fn paths_map_to_the_policy_services_actions() {
        for (path, action) in [
            ("/v1/chat/completions", Some("chat")),
            ("/v1/embeddings", Some("embeddings")),
            ("/v1/messages", Some("messages")),
            ("/v1/responses", Some("responses")),
            ("/v2/models/fraud-detector/infer", Some("infer")),
            ("/v2/models/fraud-detector/versions/2/infer", Some("infer")),
            ("/v2/models/fraud-detector", Some("list")),
            ("/v2/models/fraud-detector/ready", Some("list")),
            ("/v2/models/fraud-detector/versions/2", Some("list")),
            ("/v2/models/fraud-detector/versions/2/ready", Some("list")),
            ("/v1/completions", None),
            ("/v1/responses/compact", None),
            ("/v1/chat/completions/extra", None),
            ("/v2/models/fraud-detector/generate", None),
            ("/v2/models/fraud-detector/", None),
            ("/v2/models/fraud-detector/versions//infer", None),
            ("/v2/models//infer", None),
            ("/v2/repository/index", None),
        ] {
            assert_eq!(action_for_path(path), action, "{path}");
        }
    }

    #[test]
    fn every_path_a_request_may_use_has_a_recorded_action() {
        for path in crate::check::routing::PATHS_WITHOUT_A_MODEL {
            assert!(recorded_action(path).is_some(), "{path}");
        }
        assert_eq!(recorded_action("/v1/models"), Some(LIST_MODELS_ACTION));
        assert_eq!(
            recorded_action("/v2/health/ready"),
            Some(SERVER_STATUS_ACTION)
        );
        assert_eq!(recorded_action("/v1/chat/completions"), Some("chat"));
        assert_eq!(recorded_action("/v1/foo"), None);
    }

    fn models() -> Vec<(String, String)> {
        vec![
            ("fraud-detector".to_owned(), "kserve-fraud".to_owned()),
            ("general-chat".to_owned(), "general".to_owned()),
        ]
    }

    #[test]
    fn a_listing_asks_about_every_model_in_one_batch() {
        assert_eq!(
            list_request(&alice(), &models()).expect("request"),
            json!({
                "subject": {"type": "user", "id": "https://issuer#alice", "properties": {
                    "team": "ml-platform", "organization": "acme", "roles": ["researcher"],
                }},
                "action": {"name": "list"},
                "evaluations": [
                    {"resource": {"type": "model", "id": "fraud-detector",
                                  "properties": {"group": "kserve-fraud"}}},
                    {"resource": {"type": "model", "id": "general-chat",
                                  "properties": {"group": "general"}}},
                ],
                "options": {"evaluations_semantic": "execute_all"},
            })
        );
    }

    #[test]
    fn batch_answers_are_read_strictly() {
        let entry = |decision: bool, version: &str| {
            format!(r#"{{"decision": {decision}, "context": {{"policy_version": "{version}"}}}}"#)
        };
        let body = format!(
            r#"{{"evaluations": [{}, {}]}}"#,
            entry(false, "v1"),
            entry(true, "v1")
        );
        assert_eq!(
            read_listing(body.as_bytes(), 2).expect("clear"),
            Listing {
                allowed: vec![false, true],
                reasons: vec![None, None],
                policy_version: Some("v1".to_owned()),
            }
        );
        for (unclear, count) in [
            (body.clone(), 3),
            (body.clone(), 1),
            (
                format!(
                    r#"{{"evaluations": [{}, {}]}}"#,
                    entry(true, "v1"),
                    entry(true, "v2")
                ),
                2,
            ),
            (
                format!(r#"{{"evaluations": [{}, [true]]}}"#, entry(true, "v1")),
                2,
            ),
            (format!(r#"[{}]"#, entry(true, "v1")), 1),
            (
                r#"{"evaluations": [{"decision": true, "context": {}}]}"#.to_owned(),
                1,
            ),
            (
                format!(
                    r#"{{"evaluations": [{}], "evaluations": [{}]}}"#,
                    entry(false, "v1"),
                    entry(true, "v1")
                ),
                1,
            ),
            (r#"{"evaluations": {}}"#.to_owned(), 0),
        ] {
            assert!(
                read_listing(unclear.as_bytes(), count).is_err(),
                "{unclear}"
            );
        }
    }

    #[tokio::test]
    async fn a_listing_is_one_request_to_the_batch_endpoint() {
        let service = batch_service(
            r#"{"evaluations": [
                {"decision": false, "context": {"policy_version": "sha256:v1",
                                                "reason": "no_permitting_policy"}},
                {"decision": true, "context": {"policy_version": "sha256:v1",
                                               "reason": "permitted"}}
            ]}"#
            .to_owned(),
        )
        .await;
        let listing = ConfiguredPolicy::Cedar(Box::new(stage(service.address)))
            .list(&alice(), &models())
            .await
            .expect("answered");
        assert_eq!(listing.allowed, [false, true]);
        assert_eq!(
            listing.reasons,
            [
                Some("no_permitting_policy".to_owned()),
                Some("permitted".to_owned())
            ]
        );
        assert_eq!(listing.policy_version.as_deref(), Some("sha256:v1"));
        assert_eq!(service.bodies.lock().unwrap().len(), 1);
        let everything = ConfiguredPolicy::AllowSignedIn(AllowSignedIn)
            .list(&alice(), &models())
            .await
            .expect("decided");
        assert_eq!(everything.allowed, [true, true]);
        assert_eq!(everything.reasons, [None, None]);
        assert_eq!(everything.policy_version, None);
    }

    /// A fake policy service whose batch endpoint always gives `answer`.
    async fn batch_service(answer: String) -> FakeService {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                EVALUATIONS_PATH,
                post(
                    |State((answer, bodies)): State<(String, Arc<Mutex<Vec<Value>>>)>,
                     body: Bytes| async move {
                        bodies
                            .lock()
                            .unwrap()
                            .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                        answer
                    },
                ),
            )
            .with_state((answer, bodies.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        FakeService {
            address,
            bodies,
            _task: task,
        }
    }

    /// The batch answer for `count` models, each decision with `policies` listed policy ids of
    /// the longest length the policy service allows, and `padding` extra bytes in the answer.
    fn batch_answer(count: usize, policies: usize, padding: usize) -> String {
        let ids: Vec<String> = (0..policies)
            .map(|index| format!("deny-{index:03}-{}", "x".repeat(247)))
            .collect();
        let decision = json!({"decision": false, "context": {
            "policy_version": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "reason": "no_permitting_policy",
            "policies": ids,
            "policies_truncated": policies > 0,
        }});
        serde_json::to_string(&json!({
            "evaluations": vec![decision; count],
            "padding": "x".repeat(padding),
        }))
        .expect("serializes")
    }

    /// A listing of the most models the settings allow is read whole, whether its decisions are
    /// ordinary or the largest the policy service sends; an answer above the bound is an error.
    #[tokio::test]
    async fn a_listing_of_every_allowed_model_is_read_within_its_bound() {
        let count = crate::config::MAX_MODELS;
        let models: Vec<(String, String)> = (0..count)
            .map(|index| (format!("model-{index:04}"), "group".to_owned()))
            .collect();
        // Loopback transfers of several MiB need more than a check's time limit.
        let patient = |address| {
            CedarAuthzen::new(&CedarSettings {
                url: format!("http://{address}"),
                timeout_ms: 30_000,
                tool_call_timeout_ms: 30_000,
                tool_list_timeout_ms: 30_000,
            })
            .expect("stage")
        };
        for policies in [0, 32] {
            let answer = batch_answer(count, policies, 0);
            assert!(
                answer.len() <= max_listing_bytes(count),
                "{} bytes",
                answer.len()
            );
            if policies == 0 {
                assert!(
                    answer.len() > MAX_ANSWER_BYTES,
                    "larger than one answer's limit"
                );
            }
            let service = batch_service(answer).await;
            let listing = patient(service.address)
                .list(&alice(), &models)
                .await
                .expect("read whole");
            assert_eq!(listing.allowed, vec![false; count]);
        }
        let two = &models[..2];
        let answer = batch_answer(2, 0, max_listing_bytes(2));
        let service = batch_service(answer).await;
        assert!(patient(service.address).list(&alice(), two).await.is_err());
    }

    #[test]
    fn a_token_caller_is_their_user_and_the_server_is_sent_only_at_the_server_check() {
        let request = evaluation_request(
            &alice(),
            "infer",
            "fraud-detector",
            "kserve-fraud",
            &server(),
        )
        .expect("request");
        assert_eq!(
            request,
            json!({
                "subject": {"type": "user", "id": "https://issuer#alice", "properties": {
                    "team": "ml-platform", "organization": "acme", "roles": ["researcher"],
                }},
                "action": {"name": "infer"},
                "resource": {"type": "model", "id": "fraud-detector", "properties": {
                    "group": "kserve-fraud", "server": "kserve-fraud-primary",
                }},
            })
        );
        let request =
            evaluation_request(&alice(), "chat", "general-chat", "general", &Point::Gateway)
                .expect("request");
        assert_eq!(
            request["resource"]["properties"],
            json!({"group": "general"})
        );
    }

    #[test]
    fn an_api_key_caller_is_its_team() {
        let request = evaluation_request(
            &api_key(),
            "chat",
            "general-chat",
            "general",
            &Point::Gateway,
        )
        .expect("request");
        assert_eq!(
            request["subject"],
            json!({"type": "user", "id": "apikey:batch", "properties": {
                "team": "batch", "roles": [],
            }})
        );
        let nobody = Caller {
            team: None,
            ..api_key()
        };
        assert!(
            evaluation_request(&nobody, "chat", "m", "g", &Point::Gateway).is_err(),
            "a caller with nothing to name is an error, never a guess"
        );
    }

    #[test]
    fn tool_questions_name_the_server_and_tool_and_send_the_arguments_only_for_a_call() {
        let arguments = json!({"path": "/tmp/a"})
            .as_object()
            .cloned()
            .expect("object");
        assert_eq!(
            tool_call_request(&alice(), "files", "read", &arguments).expect("request"),
            json!({
                "subject": {"type": "user", "id": "https://issuer#alice", "properties": {
                    "team": "ml-platform", "organization": "acme", "roles": ["researcher"],
                }},
                "action": {"name": "read"},
                "resource": {"type": "mcp_server", "id": "files"},
                "context": {"input": {"path": "/tmp/a"}},
            })
        );
        let tools = vec![
            ("files".to_owned(), "read".to_owned()),
            ("docs".to_owned(), "search".to_owned()),
        ];
        let listing = tool_listing_request(&alice(), &tools).expect("request");
        assert_eq!(
            listing["evaluations"],
            json!([
                {"action": {"name": "read"}, "resource": {"type": "mcp_server", "id": "files"}},
                {"action": {"name": "search"}, "resource": {"type": "mcp_server", "id": "docs"}},
            ])
        );
        assert!(
            listing.get("context").is_none(),
            "a listing sends no arguments"
        );
    }

    #[tokio::test]
    async fn only_the_cedar_policy_decides_mcp_requests() {
        let policy = ConfiguredPolicy::AllowSignedIn(AllowSignedIn);
        assert!(
            policy
                .call_tool(&alice(), "files", "read", &Map::new())
                .await
                .is_err()
        );
        assert!(
            policy
                .list_tools(&alice(), &[("files".to_owned(), "read".to_owned())])
                .await
                .is_err()
        );
    }

    #[test]
    fn what_a_policy_service_says_about_a_call_is_optional() {
        let read = |extra: &str| {
            let body =
                format!(r#"{{"decision": false, "context": {{"policy_version": "v1"{extra}}}}}"#);
            let decision = read_decision(body.as_bytes()).expect("a clear decision");
            (decision.policy_message, decision.skipped_policies)
        };
        let text = |text: &str| Some(text.to_owned());
        assert_eq!(read(""), (None, None));
        assert_eq!(
            read(r#", "message": "policy a cannot be decided", "skipped_policies": ["b", "c"]"#),
            (text("policy a cannot be decided"), text("b, c"))
        );
        // Whole characters only.
        let long = "\u{e9}".repeat(MAX_POLICY_MESSAGE_BYTES);
        assert_eq!(
            read(&format!(r#", "message": "x{long}""#)).0,
            Some(format!("x{}", &long[..MAX_POLICY_MESSAGE_BYTES - 2]))
        );
        // Another policy service may use the names for something else.
        assert_eq!(
            read(r#", "message": {"en": "No."}, "skipped_policies": true"#),
            (None, None)
        );
    }

    #[test]
    fn what_a_refused_caller_may_be_told_is_read_only_in_the_form_this_service_knows() {
        let read = |members: &str| {
            let body = format!(
                r#"{{"decision": false, "context": {{"policy_version": "v", {members}}}}}"#
            );
            let decision = read_decision(body.as_bytes()).expect("clear");
            (decision.tool_visible, decision.wrong_argument)
        };
        let argument = |expected: Option<&str>| {
            Some(WrongArgument {
                name: "filter.kind".to_owned(),
                expected: expected.map(str::to_owned),
            })
        };
        assert_eq!(
            read(
                r#""tool_visible": true, "argument": {"name": "filter.kind", "expected": "a string"}"#
            ),
            (true, argument(Some("a string")))
        );
        assert_eq!(
            read(r#""argument": {"name": "filter.kind", "missing": true}"#),
            (false, argument(None))
        );
        // Another policy service may use the names for something else.
        for other in [
            r#""tool_visible": "yes", "argument": "id""#,
            r#""tool_visible": null, "argument": null"#,
            r#""argument": {"name": "id"}"#,
            r#""argument": {"name": "", "expected": "a string"}"#,
        ] {
            assert_eq!(read(other), (false, None), "{other}");
        }
    }

    #[test]
    fn answers_are_read_strictly() {
        let allowed = read_decision(
            br#"{"decision": true, "context": {"policy_version": "sha256:ab", "reason": "permitted"}}"#,
        )
        .expect("clear");
        assert_eq!(allowed.verdict, Verdict::Allow);
        assert_eq!(allowed.policy_version.as_deref(), Some("sha256:ab"));
        assert_eq!(allowed.policy_reason.as_deref(), Some("permitted"));
        let denied = read_decision(
            br#"{"decision": false, "context": {"policy_version": "sha256:ab", "reason": "no_permitting_policy"}}"#,
        )
        .expect("clear");
        match denied.verdict {
            Verdict::Refuse(refusal) => assert_eq!(refusal.status, 403),
            Verdict::Allow => panic!("a false decision allowed"),
        }
        let long = format!(
            r#"{{"decision": true, "context": {{"policy_version": "{}"}}}}"#,
            "x".repeat(300)
        );
        for unclear in [
            "not json",
            "[]",
            // Positional arrays in place of the answer or its context.
            r#"[true, {"policy_version": "v"}]"#,
            r#"{"decision": true, "context": ["v", "r"]}"#,
            r#"{"context": {"policy_version": "v"}}"#,
            r#"{"decision": "true", "context": {"policy_version": "v"}}"#,
            r#"{"decision": 1, "context": {"policy_version": "v"}}"#,
            r#"{"decision": true}"#,
            r#"{"decision": true, "context": {}}"#,
            r#"{"decision": true, "context": {"policy_version": ""}}"#,
            r#"{"decision": true, "context": {"policy_version": 7}}"#,
            r#"{"decision": true, "context": {"policy_version": "v", "reason": 7}}"#,
            long.as_str(),
            // A repeated member is never resolved by taking one of them.
            r#"{"decision": false, "decision": true, "context": {"policy_version": "v"}}"#,
            r#"{"decision": true, "context": {"policy_version": "v", "policy_version": "w"}}"#,
            r#"{"decision": true, "context": {"policy_version": "v"}, "context": {"policy_version": "v"}}"#,
            r#"{"decision": true, "context": {"policy_version": "v", "reason": "a", "reason": "b"}}"#,
        ] {
            assert!(read_decision(unclear.as_bytes()).is_err(), "{unclear}");
        }
    }

    #[test]
    fn a_large_but_valid_answer_from_many_matching_policies_is_read() {
        // What the policy service sends when many policies permit: 32 listed ids (its limit),
        // each as long as it allows (256 bytes), and a note that the list was cut.
        let ids: Vec<String> = (0..32)
            .map(|index| format!("permit-{index:03}-{}", "x".repeat(245)))
            .collect();
        let body = serde_json::to_vec(&json!({
            "decision": true,
            "context": {
                "policy_version": "sha256:ab",
                "reason": "permitted",
                "policies": ids,
                "policies_truncated": true,
            },
        }))
        .expect("serializes");
        assert!(body.len() < MAX_ANSWER_BYTES, "{}", body.len());
        let decision = read_decision(&body).expect("clear");
        assert_eq!(decision.verdict, Verdict::Allow);
    }

    /// How the fake policy service answers.
    #[derive(Clone)]
    enum Answer {
        Status(StatusCode, &'static str),
        /// A redirect to a path on the same service that answers with an allow.
        Redirect(StatusCode),
        Slow(Duration),
    }

    /// A fake policy service that answers every evaluation as told and records the bodies.
    struct FakeService {
        address: std::net::SocketAddr,
        bodies: Arc<Mutex<Vec<Value>>>,
        _task: tokio::task::JoinHandle<()>,
    }

    async fn fake_service(answer: Answer) -> FakeService {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                EVALUATION_PATH,
                post(
                    |State((answer, bodies)): State<(Answer, Arc<Mutex<Vec<Value>>>)>,
                     body: Bytes| async move {
                        bodies
                            .lock()
                            .unwrap()
                            .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                        match answer {
                            Answer::Status(status, body) => (status, body).into_response(),
                            Answer::Redirect(status) => {
                                (status, [("location", "/allow")], "").into_response()
                            }
                            Answer::Slow(delay) => {
                                tokio::time::sleep(delay).await;
                                (StatusCode::OK, ALLOW).into_response()
                            }
                        }
                    },
                ),
            )
            .route(
                "/allow",
                axum::routing::any(|| async { (StatusCode::OK, ALLOW) }),
            )
            .with_state((answer, bodies.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        FakeService {
            address,
            bodies,
            _task: task,
        }
    }

    const ALLOW: &str =
        r#"{"decision": true, "context": {"policy_version": "sha256:v1", "reason": "permitted"}}"#;

    fn stage(address: std::net::SocketAddr) -> CedarAuthzen {
        CedarAuthzen::new(&CedarSettings {
            url: format!("http://{address}"),
            timeout_ms: 150,
            tool_call_timeout_ms: 1_500,
            tool_list_timeout_ms: 5_000,
        })
        .expect("stage")
    }

    async fn ask(stage: &CedarAuthzen, path: &str) -> Result<PolicyDecision, Error> {
        stage
            .authorize(
                &alice(),
                &Target {
                    image: None,
                    point: &server(),
                    path,
                    model: Some("fraud-detector"),
                    group: Some("kserve-fraud"),
                },
            )
            .await
    }

    #[tokio::test]
    async fn an_allow_from_the_service_allows_and_names_the_policy_version() {
        let service = fake_service(Answer::Status(StatusCode::OK, ALLOW)).await;
        let decision = ask(&stage(service.address), "/v2/models/fraud-detector/infer")
            .await
            .expect("answered");
        assert_eq!(decision.verdict, Verdict::Allow);
        assert_eq!(decision.policy_version.as_deref(), Some("sha256:v1"));
        let bodies = service.bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["action"]["name"], "infer");
        assert_eq!(
            bodies[0]["resource"]["properties"]["server"],
            "kserve-fraud-primary"
        );
    }

    #[tokio::test]
    async fn a_deny_from_the_service_refuses_with_403() {
        let service = fake_service(Answer::Status(
            StatusCode::OK,
            r#"{"decision": false, "context": {"policy_version": "sha256:v1", "reason": "no_permitting_policy"}}"#,
        ))
        .await;
        let decision = ask(&stage(service.address), "/v2/models/fraud-detector/infer")
            .await
            .expect("answered");
        match decision.verdict {
            Verdict::Refuse(refusal) => assert_eq!(refusal.status, 403),
            Verdict::Allow => panic!("allowed"),
        }
        assert_eq!(
            decision.policy_reason.as_deref(),
            Some("no_permitting_policy")
        );
    }

    #[tokio::test]
    async fn every_unclear_answer_or_failure_is_an_error() {
        for answer in [
            Answer::Status(StatusCode::INTERNAL_SERVER_ERROR, ALLOW),
            Answer::Status(StatusCode::BAD_REQUEST, ALLOW),
            // Redirects are not followed, even to an allow.
            Answer::Redirect(StatusCode::FOUND),
            Answer::Redirect(StatusCode::TEMPORARY_REDIRECT),
            Answer::Status(StatusCode::OK, "{not json"),
            Answer::Status(StatusCode::OK, r#"{"context": {"policy_version": "v"}}"#),
            Answer::Status(StatusCode::OK, r#"{"decision": true}"#),
            Answer::Slow(Duration::from_millis(400)),
        ] {
            let service = fake_service(answer).await;
            let started = std::time::Instant::now();
            let result = ask(&stage(service.address), "/v1/chat/completions").await;
            assert!(result.is_err(), "{result:?}");
            assert!(
                started.elapsed() < Duration::from_millis(350),
                "an answer is waited for at most the time limit"
            );
        }
    }

    /// Reads one question to its end. `None` if the connection closes instead.
    async fn read_question(connection: &mut tokio::net::TcpStream) -> Option<()> {
        use tokio::io::AsyncReadExt;
        let mut question = Vec::new();
        loop {
            if connection.read_buf(&mut question).await.ok()? == 0 {
                return None;
            }
            let text = String::from_utf8_lossy(&question);
            if let Some((_, body)) = text.split_once("\r\n\r\n")
                && serde_json::from_str::<Value>(body).is_ok()
            {
                return Some(());
            }
        }
    }

    /// A stopped copy may leave several open connections behind. The second attempt uses none of
    /// them.
    #[tokio::test]
    async fn the_second_attempt_does_not_use_another_open_connection() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let stage = stage(listener.local_addr().expect("address"));
        // The first two connections open together, answer one question each, and break at the next.
        let both_open = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let server = tokio::spawn(async move {
            let mut accepted = 0;
            loop {
                let (mut connection, _) = listener.accept().await.expect("a connection");
                accepted += 1;
                let number = accepted;
                let both_open = both_open.clone();
                tokio::spawn(async move {
                    read_question(&mut connection).await.expect("a question");
                    if number <= 2 {
                        both_open.wait().await;
                    }
                    let answer = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{ALLOW}",
                        ALLOW.len()
                    );
                    connection
                        .write_all(answer.as_bytes())
                        .await
                        .expect("an answer");
                    read_question(&mut connection).await;
                });
            }
        });
        let path = "/v1/chat/completions";
        let (first, second) = tokio::join!(ask(&stage, path), ask(&stage, path));
        assert!(first.is_ok() && second.is_ok(), "{first:?} {second:?}");
        let third = ask(&stage, path).await;
        assert!(third.is_ok(), "{third:?}");
        server.abort();
    }

    /// As when one of two copies stops with a question on its way, before or during its answer.
    #[tokio::test]
    async fn a_question_whose_connection_breaks_is_asked_once_more() {
        use tokio::io::AsyncWriteExt;
        let answer = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{ALLOW}",
            ALLOW.len()
        );
        // Nothing of the answer arrives, or its headers and the start of its body.
        for received in [0, answer.len() - 20] {
            for answers_then in [true, false] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind");
                let address = listener.local_addr().expect("address");
                let second = if answers_then { answer.len() } else { received };
                let serve = async {
                    for sent in [received, second] {
                        let (mut connection, _) = listener.accept().await.expect("a connection");
                        read_question(&mut connection).await.expect("a question");
                        let sent = &answer.as_bytes()[..sent];
                        connection.write_all(sent).await.expect("an answer");
                    }
                };
                let stage = stage(address);
                let both = async { tokio::join!(ask(&stage, "/v1/chat/completions"), serve) };
                let (decision, ()) = tokio::time::timeout(Duration::from_secs(10), both)
                    .await
                    .expect("the question is asked twice");
                assert_eq!(decision.is_ok(), answers_then, "{received} {decision:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_service_that_is_down_is_an_error() {
        // A port that was just in use and is now closed refuses connections.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        drop(listener);
        let result = ask(&stage(address), "/v1/chat/completions").await;
        assert!(result.is_err(), "{result:?}");
    }

    #[tokio::test]
    async fn requests_without_a_model_or_without_an_action_do_not_ask() {
        let service = fake_service(Answer::Status(StatusCode::OK, ALLOW)).await;
        let stage = stage(service.address);
        let decision = stage
            .authorize(
                &alice(),
                &Target {
                    image: None,
                    point: &Point::Gateway,
                    path: "/v1/models",
                    model: None,
                    group: None,
                },
            )
            .await
            .expect("decided");
        assert_eq!(decision.verdict, Verdict::Allow);
        let decision = ask(&stage, "/v1/completions").await.expect("decided");
        match decision.verdict {
            Verdict::Refuse(refusal) => assert_eq!(refusal.status, 403),
            Verdict::Allow => panic!("a path no action covers was allowed"),
        }
        assert!(service.bodies.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_long_tool_list_is_asked_about_in_batches_that_each_name_their_policies() {
        // Every batch is answered by another version of the policies.
        let versions = Arc::new(Mutex::new(0));
        let app = Router::new().route(
            EVALUATIONS_PATH,
            post(move |body: Bytes| async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                let count = body["evaluations"].as_array().unwrap().len();
                let mut version = versions.lock().unwrap();
                *version += 1;
                let entry = json!({"decision": true,
                    "context": {"policy_version": format!("v{version}")}});
                axum::Json(json!({"evaluations": vec![entry; count]}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stage = stage(listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let tools: Vec<(String, String)> = (0..2 * MAX_BATCH + 1)
            .map(|n| ("docs".to_owned(), format!("tool{n}")))
            .collect();
        let listings = stage.list_tools(&alice(), &tools).await.expect("answered");
        let batches: Vec<(usize, Option<&str>)> = listings
            .iter()
            .map(|batch| (batch.allowed.len(), batch.policy_version.as_deref()))
            .collect();
        assert_eq!(
            batches,
            [
                (MAX_BATCH, Some("v1")),
                (MAX_BATCH, Some("v2")),
                (1, Some("v3"))
            ]
        );
    }

    #[tokio::test]
    async fn a_question_about_tools_over_its_time_limit_names_the_setting() {
        // It takes the connection and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut stage = stage(listener.local_addr().unwrap());
        stage.tool_call_timeout = Duration::from_millis(50);
        stage.tool_list_timeout = Duration::from_millis(50);
        let tools = [("docs".to_owned(), "read".to_owned())];
        let list = stage.list_tools(&alice(), &tools).await.expect_err("late");
        let call = stage.call_tool(&alice(), "docs", "read", &Map::new()).await;
        for (error, setting) in [
            (list, "tool_list_timeout_ms"),
            (call.expect_err("late"), "tool_call_timeout_ms"),
        ] {
            assert_eq!(
                error.to_string(),
                format!("the policy service did not answer within 50 ms (policy.{setting})")
            );
        }
    }
}
