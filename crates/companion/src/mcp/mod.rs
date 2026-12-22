//! The MCP hook: agentgateway's MCP policy service (`ExtMcp`, called by an `mcpGuardrails`
//! processor of kind `remote`), through which Cedar decides every MCP request.
//!
//! For every request the processor sends (`CheckRequest`):
//!
//! 1. **Who is calling.** agentgateway has verified the caller's token or API key. The processor
//!    sends the token's claims and type header ([`CLAIMS_ENTRY`] and [`TOKEN_TYPE_ENTRY`]), or the
//!    key's metadata ([`KEY_ENTRY`]), which counts only when the settings turn keys on for MCP. The sign-in rule applies as for a model request (see
//!    [`SignInRule::identify_mcp`]), and a blocked user or team is refused.
//! 2. **No sessions.** The route answers requests carrying a session id before they get here.
//!    The hook also refuses them.
//! 3. **What it may do.** Cedar decides each `tools/call` with the caller, the server, the
//!    tool, and the arguments. A policy that permits the server or the tool is enough: neither the
//!    tool nor its arguments need a declaration. `initialize`, `server/discover` and `tools/list` reach no tool and
//!    are allowed (the tool list is filtered when it comes back). Every other request, such as reading a resource or getting a
//!    prompt, is refused: no policy can permit it yet.
//!
//! 4. **What review says.** The hook records the tool definitions in every list for review. An
//!    admin can reject a tool, and a server can be set to require approval of new tools and of
//!    changed behaviour (see [`reviews`]). By default a tool the policy permits is usable whether
//!    or not anyone has reviewed it.
//!
//! A tool list shows the tools Cedar could permit and review does not withhold. A refusal says why
//! and what to do next (see [`refusal`]). When the policy refuses a call, its answer also says
//! whether the caller is shown the tool. If not, the caller is told the same as for a tool that
//! does not exist.
//!
//! Every decision is written to the audit log before it is answered: one record (point `mcp`)
//! per request, naming the server and tool of a tool call, and one record (point `mcp_list`) per
//! tool of a tool list, saying whether it was shown. Tool arguments and results are never logged
//! or recorded. If identifying the caller, the policy service, or the audit
//! log fails, the request is refused as `temporarily_unavailable`. If the hook itself cannot be
//! reached or is too slow, agentgateway's default failure mode (`failClosed`) refuses instead.

pub mod definitions;
pub mod refusal;
pub mod reviews;
pub mod wire;

use std::future::Future;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use deadpool_postgres::Pool;
use envoy_types::pb::google::protobuf::Struct;
use envoy_types::pb::google::protobuf::value::Kind;
use serde_json::{Map, Value};
use tonic::Status;

use crate::Error;
use crate::check::identity::{Caller, SignInRule};
use crate::check::input::{Token, struct_to_json};
use crate::check::pipeline::{
    AuditRecord, AuditStage, Identified, PolicyDecision, Verdict, WrongArgument,
};
use crate::check::policy::{ConfiguredPolicy, Listing};
use crate::metrics::{CheckOutcome, McpListOutcome, Metrics, Point, Stage};
use refusal::Cause;
use reviews::Reviewed;
use wire::{ExtMcp, McpRequest, McpRequestResult, McpResponse, McpResponseResult, Outcome, Pass};

/// The processor's `metadata` entry carrying the verified token's claims (`jwt`).
pub const CLAIMS_ENTRY: &str = "claims";
/// The processor's `metadata` entry carrying the verified token's type header. Left out when the
/// token has none.
pub const TOKEN_TYPE_ENTRY: &str = "tokenType";
/// The processor's `metadata` entry that is `true` when the gateway puts the server's name before
/// every tool name (`prefixMode: always`). A list cannot show this itself: a later page names only
/// the servers that have more tools, so it can name one server although the route has several.
pub const PREFIXED_ENTRY: &str = "namesPrefixed";
/// The processor's `metadata` entry carrying the verified API key's metadata (`apiKey`), on a
/// route that accepts keys.
pub const KEY_ENTRY: &str = "apiKey";
/// The header carrying the MCP session id.
pub const SESSION_HEADER: &str = "mcp-session-id";

/// Comes before the policies named in a call's recorded reason because they had no say in it.
pub const SKIPPED: &str =
    "policies skipped because an argument has another type than they expect: ";

/// The audit record point of a request the hook decided.
pub const MCP_POINT: &str = "mcp";
/// The audit record point of whether one tool was shown in a tool list.
pub const MCP_LIST_POINT: &str = "mcp_list";

/// The MCP methods the hook knows, as recorded in the audit log's `action`.
const METHODS: [&str; 22] = [
    "initialize",
    "ping",
    "logging/setLevel",
    "tools/list",
    "tools/call",
    "prompts/list",
    "prompts/get",
    "resources/list",
    "resources/templates/list",
    "resources/read",
    "resources/subscribe",
    "resources/unsubscribe",
    "completion/complete",
    "tasks/get",
    "tasks/update",
    "tasks/cancel",
    "tasks/list",
    "tasks/result",
    "skills/list",
    "skills/get",
    "subscriptions/listen",
    "server/discover",
];

/// The methods allowed without a decision: they reach no tool.
const WITHOUT_TOOL: [&str; 3] = ["initialize", "server/discover", "tools/list"];

/// The methods agentgateway checks only after the server has answered: it never runs the
/// request phase for them. The hook refuses their answers, since no policy can permit them.
pub const ANSWER_ONLY: [&str; 3] = [
    "resources/subscribe",
    "resources/unsubscribe",
    "completion/complete",
];

/// Whether a caller may make requests at all (a blocked user or team may not).
pub trait Standing: reviews::Reviews + 'static {
    /// The refusal for `caller` if their user or team is blocked; creates their records when
    /// first seen.
    fn blocked(
        &self,
        caller: &Caller,
    ) -> impl Future<Output = Result<Option<String>, Error>> + Send;
}

/// [`Standing`] from the service's database.
pub struct Records {
    pub pool: Pool,
    /// The review modes of the settings file.
    pub reviews: crate::config::ToolReviewSettings,
    pub metrics: Arc<Metrics>,
}

impl Standing for Records {
    async fn blocked(&self, caller: &Caller) -> Result<Option<String>, Error> {
        let standing = crate::callers::record_caller(&self.pool, caller).await?;
        Ok(standing.refusal().map(|refusal| refusal.reason))
    }
}

/// Writes the hook's audit records durably.
pub trait McpAudit: Send + Sync + 'static {
    /// Writes one record; returns once it is durable.
    fn record(&self, record: AuditRecord) -> impl Future<Output = Result<(), Error>> + Send;

    /// Writes `records` so that either all are durable or none is.
    fn record_together(
        &self,
        records: &[AuditRecord],
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

impl McpAudit for crate::audit::AuditLog {
    async fn record(&self, record: AuditRecord) -> Result<(), Error> {
        AuditStage::record(self, record).await
    }

    async fn record_together(&self, records: &[AuditRecord]) -> Result<(), Error> {
        crate::audit::AuditLog::record_together(self, records).await
    }
}

/// Decides tool calls and tool lists.
pub trait ToolPolicy: Send + Sync + 'static {
    fn call_tool(
        &self,
        caller: &Caller,
        server: &str,
        tool: &str,
        arguments: &Map<String, Value>,
    ) -> impl Future<Output = Result<PolicyDecision, Error>> + Send;

    fn list_tools(
        &self,
        caller: &Caller,
        tools: &[(String, String)],
    ) -> impl Future<Output = Result<Vec<Listing>, Error>> + Send;
}

impl ToolPolicy for ConfiguredPolicy {
    async fn call_tool(
        &self,
        caller: &Caller,
        server: &str,
        tool: &str,
        arguments: &Map<String, Value>,
    ) -> Result<PolicyDecision, Error> {
        ConfiguredPolicy::call_tool(self, caller, server, tool, arguments).await
    }

    async fn list_tools(
        &self,
        caller: &Caller,
        tools: &[(String, String)],
    ) -> Result<Vec<Listing>, Error> {
        ConfiguredPolicy::list_tools(self, caller, tools).await
    }
}

/// The hook (see the module documentation).
pub struct McpHook<S, P, A> {
    pub sign_in: SignInRule,
    pub standing: S,
    pub policy: P,
    pub audit: A,
    pub metrics: Arc<Metrics>,
    /// The most tools one answer to a tool list may hold.
    pub max_tools_per_list: usize,
}

/// What the hook decided about one request.
enum Decided {
    Pass,
    Refuse(Cause),
}

/// A step that failed, so nothing was decided.
struct Failure {
    stage: Stage,
    error: Error,
}

fn failed(stage: Stage) -> impl FnOnce(Error) -> Failure {
    move |error| Failure { stage, error }
}

impl<S: Standing, P: ToolPolicy, A: McpAudit> McpHook<S, P, A> {
    /// Identifies the caller from the processor's metadata.
    fn identify(&self, metadata: Option<&Struct>) -> Identified {
        let field = |name: &str| metadata.and_then(|metadata| metadata.fields.get(name));
        let token = match field(CLAIMS_ENTRY).and_then(|value| value.kind.as_ref()) {
            Some(Kind::StructValue(claims)) => Some(Token {
                claims: struct_to_json(claims),
                token_type: match field(TOKEN_TYPE_ENTRY).and_then(|value| value.kind.as_ref()) {
                    Some(Kind::StringValue(typ)) => Some(typ.clone()),
                    _ => None,
                },
            }),
            _ => None,
        };
        let api_key = match field(KEY_ENTRY).and_then(|value| value.kind.as_ref()) {
            Some(Kind::StructValue(key)) => Some(struct_to_json(key)),
            _ => None,
        };
        self.sign_in.identify_mcp(token.as_ref(), api_key.as_ref())
    }

    /// Decides one request, filling in `record`.
    async fn decide(
        &self,
        request: &McpRequest,
        record: &mut AuditRecord,
    ) -> Result<Decided, Failure> {
        // What a single-server request goes to is recorded whatever is decided, so a refusal
        // still says which server and tool were asked for.
        if let [server] = request.service_names.as_slice() {
            record.server_label = Some(server.clone());
        }
        let mut params = Value::Null;
        if request.method == "tools/call" {
            params = serde_json::from_slice(request.mcp_request.as_deref().unwrap_or_default())
                .unwrap_or_default();
            record.tool = tool_name(&params);
        }
        let caller = match self.identify(request.metadata_context.as_ref()) {
            Identified::Caller(caller) => caller,
            Identified::Refused(refusal) | Identified::Blocked { refusal, .. } => {
                record.reason = refusal.reason;
                return Ok(Decided::Refuse(Cause::CredentialNotValid));
            }
        };
        record.name_caller(&caller);
        if let Some(reason) = self
            .standing
            .blocked(&caller)
            .await
            .map_err(failed(Stage::Identity))?
        {
            record.reason = reason;
            return Ok(Decided::Refuse(Cause::CallerBlocked));
        }
        if request
            .headers
            .iter()
            .any(|header| header.key.eq_ignore_ascii_case(SESSION_HEADER))
        {
            "MCP sessions are not supported".clone_into(&mut record.reason);
            return Ok(Decided::Refuse(Cause::InvalidRequest(
                "This gateway has no MCP sessions. Leave out the Mcp-Session-Id header and send \
                 the request again.",
            )));
        }

        if WITHOUT_TOOL.contains(&request.method.as_str()) {
            "allowed: reaches no tool".clone_into(&mut record.reason);
            return Ok(Decided::Pass);
        }
        if request.method != "tools/call" {
            "no policy can permit this kind of MCP request".clone_into(&mut record.reason);
            return Ok(Decided::Refuse(Cause::NotSupported));
        }
        let [server] = request.service_names.as_slice() else {
            "a tool call names no single server".clone_into(&mut record.reason);
            return Ok(Decided::Refuse(Cause::InvalidRequest(
                "The call names no single server. List the tools again and use a name from that \
                 list.",
            )));
        };
        let Some((tool, arguments)) = tool_call(params) else {
            "the tool call names no tool or its arguments are not an object"
                .clone_into(&mut record.reason);
            return Ok(Decided::Refuse(Cause::InvalidRequest(
                "The call must name one tool, and its arguments must be a JSON object. Correct it \
                 and send it again.",
            )));
        };
        let decision = self
            .policy
            .call_tool(&caller, server, &tool, &arguments)
            .await
            .map_err(failed(Stage::Policy))?;
        record.policy_version = decision.policy_version;
        record.policy_reason = decision.policy_reason;
        // Which policies had no say in the decision, whatever it is.
        let skipped = decision
            .skipped_policies
            .map(|policies| format!("; {SKIPPED}{policies}"))
            .unwrap_or_default();
        if let Verdict::Refuse(_) = decision.verdict {
            let why = decision
                .policy_message
                .map(|message| format!(": {message}"))
                .unwrap_or_default();
            // What decides the caller's answer, so that the record tells which one it was.
            let told = match &decision.wrong_argument {
                _ if !decision.tool_visible => "; the caller is not shown the tool".to_owned(),
                Some(WrongArgument { name, expected }) => {
                    let expected = expected.as_deref();
                    let wrong = expected.map(|expected| format!("must be {expected}"));
                    format!(
                        "; argument {name:?} {}",
                        wrong.as_deref().unwrap_or("is missing")
                    )
                }
                None => String::new(),
            };
            record.reason = format!("the policy does not allow the call{why}{told}{skipped}");
            return Ok(Decided::Refuse(match decision.wrong_argument {
                _ if !decision.tool_visible => Cause::UnknownTool,
                Some(argument) => Cause::InvalidArgument(argument),
                None => Cause::NotPermitted,
            }));
        }
        // Review comes after the policy, as in a tool list, and never permits anything.
        let withheld = self
            .standing
            .withheld(server, &tool)
            .await
            .map_err(failed(Stage::Policy))?;
        if let Some(withheld) = withheld {
            record.reason = format!("the tool is {}", withheld.reason());
            return Ok(Decided::Refuse(withheld.into()));
        }
        record.reason = format!("allowed{skipped}");
        Ok(Decided::Pass)
    }

    /// Records which servers a tool list has tools of. agentgateway leaves out a server that
    /// fails without telling the caller, so this is where an operator can see it.
    fn note_servers(
        &self,
        servers: &[String],
        names: &[Option<(String, String)>],
        now: SystemTime,
    ) {
        for server in servers {
            let listed = names.iter().flatten().any(|(name, _)| name == server);
            let outcome = if listed {
                McpListOutcome::Listed
            } else {
                McpListOutcome::Missing
            };
            if !self.metrics.count_mcp_list(server, outcome, now) {
                continue;
            }
            if listed {
                tracing::info!(server, "this MCP server's tools are in the tool list again");
            } else {
                tracing::warn!(
                    server,
                    "a tool list has no tools of this MCP server; agentgateway's log gives the \
                     reason if the server failed"
                );
            }
        }
    }

    /// Filters a tool list, writing one record per tool. Returns the result to send instead.
    async fn filter_tools(
        &self,
        response: &McpResponse,
        now: SystemTime,
    ) -> Result<Value, Failure> {
        let mut result: Value = serde_json::from_slice(&response.mcp_response)
            .map_err(|_| failed(Stage::Request)("the tool list is not JSON".into()))?;
        let mut record = AuditRecord::new(now, MCP_LIST_POINT, "");
        record.action = Some("tools/list");
        record.request_id =
            Some(crate::check::pipeline::new_request_id().map_err(failed(Stage::Request))?);
        let caller = match self.identify(response.metadata_context.as_ref()) {
            Identified::Caller(caller) => caller,
            Identified::Refused(refusal) | Identified::Blocked { refusal, .. } => {
                // The request was checked before the list was fetched, so this is a fault in
                // the gateway's configuration rather than a caller to refuse politely.
                return Err(failed(Stage::Identity)(refusal.reason.into()));
            }
        };
        record.name_caller(&caller);
        let Some(Value::Array(tools)) = result.get_mut("tools") else {
            return Err(failed(Stage::Request)("the tool list has no tools".into()));
        };
        let raw_names: Vec<Option<String>> = tools
            .iter()
            .map(|tool| {
                // The limit applies to the tool's own name once the prefix is split off.
                tool.get("name")
                    .and_then(Value::as_str)
                    .filter(|name| {
                        !name.is_empty() && name.len() <= 2 * MAX_NAME_BYTES && !name.contains('\0')
                    })
                    .map(str::to_owned)
            })
            .collect();
        let prefixed = names_prefixed(response.metadata_context.as_ref());
        let names: Vec<Option<(String, String)>> = raw_names
            .iter()
            .map(|name| {
                name.as_deref()
                    .and_then(|name| server_and_tool(name, &response.service_names, prefixed))
            })
            .collect();
        self.note_servers(&response.service_names, &names, now);
        let definitions: Vec<_> = names
            .iter()
            .zip(tools.iter_mut())
            .filter_map(|(name, value)| {
                name.as_ref()
                    .map(|(server, tool)| reviews::Definition::new(server, tool, value))
            })
            .collect();
        // Definitions are recorded even when the list is then refused, for whatever reason.
        let reviewed = self
            .standing
            .review(&definitions)
            .await
            .map_err(failed(Stage::Policy))?;
        if reviewed.len() != definitions.len() {
            return Err(failed(Stage::Policy)(
                "the review answered for another number of tools".into(),
            ));
        }
        if tools.len() > self.max_tools_per_list {
            return Err(failed(Stage::Request)(
                format!(
                    "the tool list holds {} tools, more than mcp.max_tools_per_list allows ({})",
                    tools.len(),
                    self.max_tools_per_list
                )
                .into(),
            ));
        }
        let asked: Vec<(String, String)> = names.iter().flatten().cloned().collect();
        let listings = self
            .policy
            .list_tools(&caller, &asked)
            .await
            .map_err(failed(Stage::Policy))?;
        let answers: Vec<_> = listings
            .iter()
            .flat_map(|batch| {
                let answers = batch.allowed.iter().zip(&batch.reasons);
                answers.map(|(shown, reason)| (*shown, reason, &batch.policy_version))
            })
            .collect();
        if answers.len() != asked.len() {
            return Err(failed(Stage::Policy)(
                "the policy answered for another number of tools".into(),
            ));
        }
        let mut answers = answers.into_iter().zip(reviewed);
        let mut records = Vec::with_capacity(names.len());
        let mut keep = Vec::with_capacity(names.len());
        for ((name, raw), definition) in names.iter().zip(&raw_names).zip(tools.iter_mut()) {
            // A name that names no server the list came from cannot be called.
            let answer = name.as_ref().and_then(|_| answers.next());
            let (permitted, reason, policy_version, reviewed) = match answer {
                Some(((permitted, reason, version), reviewed)) => {
                    (permitted, reason.clone(), version.clone(), Some(reviewed))
                }
                None => (false, None, None, None),
            };
            let withheld = match reviewed {
                Some(Reviewed::Withheld(withheld)) => Some(withheld.reason()),
                Some(Reviewed::AsApproved(mut approved)) => {
                    // The approved definition may be from before the server's name became a
                    // prefix.
                    approved["name"] = definition["name"].take();
                    *definition = approved;
                    None
                }
                Some(Reviewed::AsListed) | None => None,
            };
            let shown = permitted && withheld.is_none();
            keep.push(shown);
            let (server_label, tool, reason_text) = match name {
                Some((server, tool)) => (
                    Some(server.clone()),
                    Some(tool.clone()),
                    match withheld {
                        // The policy comes first: it says why most callers cannot see a tool.
                        Some(withheld) if permitted => {
                            format!("hidden from the tool list: {withheld}")
                        }
                        _ if shown => "shown in the tool list".to_owned(),
                        _ => "hidden from the tool list".to_owned(),
                    },
                ),
                // Decided here, without the policy: the name as listed, if it can be stored.
                None => (
                    None,
                    raw.clone(),
                    "hidden from the tool list: it names no server of the list".to_owned(),
                ),
            };
            records.push(AuditRecord {
                server_label,
                tool,
                allowed: shown,
                status: 200,
                reason: reason_text,
                policy_version,
                policy_reason: reason,
                ..record.clone()
            });
        }
        let mut kept = keep.into_iter();
        tools.retain(|_| kept.next().unwrap_or(false));
        // Every record is written, in one statement, before the list is answered.
        self.audit
            .record_together(&records)
            .await
            .map_err(failed(Stage::Audit))?;
        Ok(result)
    }
}

impl<S: Standing, P: ToolPolicy, A: McpAudit> McpHook<S, P, A> {
    /// Refuses the answer to a request the hook could not check before it was sent (see
    /// [`ANSWER_ONLY`]), recording the refusal.
    async fn refuse_answer(&self, response: &McpResponse) -> McpResponseResult {
        let started = Instant::now();
        let mut record = AuditRecord::new(SystemTime::now(), MCP_POINT, "");
        record.action = recorded_method(&response.method);
        if let [server] = response.service_names.as_slice() {
            record.server_label = Some(server.clone());
        }
        if let Identified::Caller(caller) = self.identify(response.metadata_context.as_ref()) {
            record.name_caller(&caller);
        }
        record.status = 403;
        "no policy can permit this kind of MCP request".clone_into(&mut record.reason);
        let mut request_id = None;
        let written = match crate::check::pipeline::new_request_id() {
            Ok(id) => {
                request_id = Some(id.clone());
                record.request_id = Some(id);
                self.audit.record(record).await
            }
            Err(error) => Err(error),
        };
        let (cause, outcome) = match written {
            Ok(()) => (Cause::NotSupported, CheckOutcome::Refused),
            Err(error) => {
                self.metrics.count_stage_error(Stage::Audit);
                tracing::warn!(
                    error = %crate::db::describe_any(&error),
                    "could not write the audit record of an MCP check; refusing"
                );
                // Without a record there is nothing to look up.
                request_id = None;
                (Cause::TemporarilyUnavailable, CheckOutcome::Failed)
            }
        };
        self.metrics
            .count_check(Point::Mcp, outcome, started.elapsed().as_secs_f64());
        McpResponseResult {
            result: Some(cause.refusal(&response.method, request_id.as_deref())),
        }
    }
}

/// The tool name of a `tools/call`'s params, if it is non-empty text, whatever the arguments.
fn tool_name(params: &Value) -> Option<String> {
    let tool = params.get("name")?.as_str()?;
    storable_name(tool).then(|| tool.to_owned())
}

/// The longest tool or server name the hook handles, in bytes; longer ones are refused or hidden.
pub(crate) const MAX_NAME_BYTES: usize = 512;

/// A non-empty name short enough to record, without the NUL character Postgres text cannot hold.
fn storable_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME_BYTES && !name.contains('\0')
}

/// The tool name and arguments of a `tools/call`'s params: the name must be text and the
/// arguments, when present and not `null`, an object.
fn tool_call(mut params: Value) -> Option<(String, Map<String, Value>)> {
    let tool = tool_name(&params)?;
    // Clients leave out empty arguments or send `null` for them.
    let arguments = match params.get_mut("arguments").map(Value::take) {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(arguments)) => arguments,
        Some(_) => return None,
    };
    Some((tool, arguments))
}

/// Whether the gateway says that it puts the server's name before every tool name.
fn names_prefixed(metadata: Option<&Struct>) -> bool {
    metadata
        .and_then(|metadata| metadata.fields.get(PREFIXED_ENTRY))
        .is_some_and(|value| value.kind == Some(Kind::BoolValue(true)))
}

/// The server and tool a name in a tool list stands for. With several servers, agentgateway puts
/// the server's name and `_` before each name, and splits a called name at its first `_`. With
/// one, it does so only if `prefixed`. A name without that beginning is then taken as the
/// server's own, so that a gateway missing `prefixMode` costs nobody their tools. `None` if the
/// name names none of `servers`.
fn server_and_tool(name: &str, servers: &[String], prefixed: bool) -> Option<(String, String)> {
    match servers {
        [server] => {
            let split = || name.strip_prefix(server.as_str())?.strip_prefix('_');
            let tool = prefixed.then(split).flatten().unwrap_or(name);
            storable_name(tool).then(|| (server.clone(), tool.to_owned()))
        }
        _ => {
            let (server, tool) = name.split_once('_')?;
            (servers.iter().any(|known| known == server) && storable_name(tool))
                .then(|| (server.to_owned(), tool.to_owned()))
        }
    }
}

/// The method as recorded: one of [`METHODS`], or `None` for any other.
fn recorded_method(method: &str) -> Option<&'static str> {
    METHODS.iter().find(|known| **known == method).copied()
}

impl<S: Standing, P: ToolPolicy, A: McpAudit> ExtMcp for McpHook<S, P, A> {
    async fn check_request(&self, request: McpRequest) -> Result<McpRequestResult, Status> {
        let started = Instant::now();
        let mut record = AuditRecord::new(SystemTime::now(), MCP_POINT, "");
        record.action = recorded_method(&request.method);
        let decided = match crate::check::pipeline::new_request_id() {
            Ok(id) => {
                record.request_id = Some(id);
                self.decide(&request, &mut record).await
            }
            Err(error) => Err(failed(Stage::Request)(error)),
        };
        let mut request_id = record.request_id.clone();
        let (mut decided, mut outcome) = match decided {
            Ok(Decided::Pass) => (Decided::Pass, CheckOutcome::Allowed),
            Ok(refused) => (refused, CheckOutcome::Refused),
            Err(Failure { stage, error }) => {
                self.metrics.count_stage_error(stage);
                tracing::warn!(
                    stage = stage.name(),
                    error = %crate::db::describe_any(&error),
                    "an MCP check step failed; refusing"
                );
                record.reason = format!("the {} stage failed", stage.name());
                (
                    Decided::Refuse(Cause::TemporarilyUnavailable),
                    CheckOutcome::Failed,
                )
            }
        };
        (record.allowed, record.status) = match &decided {
            Decided::Pass => (true, 200),
            Decided::Refuse(cause) => (false, cause.status()),
        };
        if let Err(error) = self.audit.record(record).await {
            self.metrics.count_stage_error(Stage::Audit);
            tracing::warn!(
                error = %crate::db::describe_any(&error),
                "could not write the audit record of an MCP check; refusing"
            );
            decided = Decided::Refuse(Cause::TemporarilyUnavailable);
            outcome = CheckOutcome::Failed;
            // Without a record there is nothing to look up.
            request_id = None;
        }
        self.metrics
            .count_check(Point::Mcp, outcome, started.elapsed().as_secs_f64());
        Ok(McpRequestResult {
            result: Some(match decided {
                Decided::Pass => Outcome::Pass(Pass {}),
                Decided::Refuse(cause) => cause.refusal(&request.method, request_id.as_deref()),
            }),
            header_mutation: None,
            metadata: None,
        })
    }

    async fn check_response(&self, response: McpResponse) -> Result<McpResponseResult, Status> {
        if ANSWER_ONLY.contains(&response.method.as_str()) {
            return Ok(self.refuse_answer(&response).await);
        }
        if response.method != "tools/list" {
            // Only tool lists are filtered; anything else was decided when it was asked for.
            return Ok(McpResponseResult {
                result: Some(Outcome::Pass(Pass {})),
            });
        }
        let started = Instant::now();
        match self.filter_tools(&response, SystemTime::now()).await {
            Ok(result) => {
                self.metrics.count_check(
                    Point::Mcp,
                    CheckOutcome::Allowed,
                    started.elapsed().as_secs_f64(),
                );
                Ok(McpResponseResult {
                    result: Some(Outcome::Mutated(serde_json::to_vec(&result).map_err(
                        |_| Status::internal("the tool list could not be written"),
                    )?)),
                })
            }
            Err(Failure { stage, error }) => {
                self.metrics.count_stage_error(stage);
                self.metrics.count_check(
                    Point::Mcp,
                    CheckOutcome::Failed,
                    started.elapsed().as_secs_f64(),
                );
                tracing::warn!(
                    stage = stage.name(),
                    error = %crate::db::describe_any(&error),
                    "an MCP tool list could not be filtered; refusing it"
                );
                // The refusal is recorded too, unless the audit log is what failed.
                let mut record = AuditRecord::new(SystemTime::now(), MCP_LIST_POINT, "");
                record.action = Some("tools/list");
                let mut request_id = crate::check::pipeline::new_request_id().ok();
                record.request_id.clone_from(&request_id);
                if let Identified::Caller(caller) =
                    self.identify(response.metadata_context.as_ref())
                {
                    record.name_caller(&caller);
                }
                let cause = Cause::TemporarilyUnavailable;
                record.status = cause.status();
                record.reason = format!("the {} stage failed", stage.name());
                if stage == Stage::Audit {
                    request_id = None;
                } else if let Err(error) = self.audit.record(record).await {
                    request_id = None;
                    self.metrics.count_stage_error(Stage::Audit);
                    tracing::warn!(
                        error = %crate::db::describe_any(&error),
                        "could not record the refused MCP tool list"
                    );
                }
                Ok(McpResponseResult {
                    result: Some(cause.refusal(&response.method, request_id.as_deref())),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Mutex;

    use envoy_types::pb::google::protobuf::{ListValue, Value as ProtoValue};
    use serde_json::json;

    use super::reviews::Withheld;
    use super::*;
    use crate::check::pipeline::Refusal;
    use crate::config::SignIn;

    const ALICE: &str = "https://issuer.example#alice";

    /// A tool call the policy was asked about: server, tool, and arguments.
    type Asked = (String, String, Map<String, Value>);

    /// How the fakes behave, and what they saw.
    #[derive(Default)]
    struct World {
        blocked: bool,
        policy_fails: bool,
        /// What the policy service adds to every answer about a call.
        policy_message: Option<String>,
        skipped_policies: Option<String>,
        /// The argument the policy service names in every answer about a call.
        wrong_argument: Option<WrongArgument>,
        audit_fails: bool,
        /// Tool calls the policy permits, as `server/tool`, whatever the arguments.
        permitted: HashSet<String>,
        /// Tools the policy shows the caller, as `server/tool`.
        could_permit: HashSet<String>,
        records: Mutex<Vec<AuditRecord>>,
        observed: Mutex<usize>,
        /// What review says of the listed tools, in order; the rest are shown as listed.
        reviewed: Vec<Reviewed>,
        asked: Mutex<Vec<Asked>>,
    }

    struct Fake(Arc<World>);

    impl Standing for Fake {
        async fn blocked(&self, _caller: &Caller) -> Result<Option<String>, Error> {
            Ok(self.0.blocked.then(|| "the user is blocked".to_owned()))
        }
    }

    impl reviews::Reviews for Fake {
        async fn review(&self, tools: &[reviews::Definition<'_>]) -> Result<Vec<Reviewed>, Error> {
            *self.0.observed.lock().unwrap() += tools.len();
            let mut reviewed = self.0.reviewed.clone();
            reviewed.resize(tools.len(), Reviewed::AsListed);
            Ok(reviewed)
        }

        async fn withheld(&self, _: &str, _: &str) -> Result<Option<Withheld>, Error> {
            Ok(match self.0.reviewed.first() {
                Some(Reviewed::Withheld(withheld)) => Some(*withheld),
                _ => None,
            })
        }
    }

    impl ToolPolicy for Fake {
        async fn call_tool(
            &self,
            _caller: &Caller,
            server: &str,
            tool: &str,
            arguments: &Map<String, Value>,
        ) -> Result<PolicyDecision, Error> {
            if self.0.policy_fails {
                return Err("the policy service is down".into());
            }
            self.0.asked.lock().unwrap().push((
                server.to_owned(),
                tool.to_owned(),
                arguments.clone(),
            ));
            let allowed = self.0.permitted.contains(&format!("{server}/{tool}"));
            Ok(PolicyDecision {
                policy_message: self.0.policy_message.clone(),
                skipped_policies: self.0.skipped_policies.clone(),
                tool_visible: self.0.could_permit.contains(&format!("{server}/{tool}")),
                wrong_argument: self.0.wrong_argument.clone(),
                verdict: if allowed {
                    Verdict::Allow
                } else {
                    Verdict::Refuse(Refusal::new(403, "forbidden", "No.", "policy"))
                },
                policy_version: Some("sha256:v1".to_owned()),
                policy_reason: Some(
                    if allowed {
                        "permitted"
                    } else {
                        "no_permitting_policy"
                    }
                    .to_owned(),
                ),
            })
        }

        async fn list_tools(
            &self,
            _caller: &Caller,
            tools: &[(String, String)],
        ) -> Result<Vec<Listing>, Error> {
            if self.0.policy_fails {
                return Err("the policy service is down".into());
            }
            // In batches of two, between which the policies change.
            let could = |(server, tool): &(String, String)| {
                self.0.could_permit.contains(&format!("{server}/{tool}"))
            };
            let batches = tools.chunks(2).enumerate();
            Ok(batches
                .map(|(position, batch)| Listing {
                    allowed: batch.iter().map(could).collect(),
                    reasons: vec![None; batch.len()],
                    policy_version: Some(format!("sha256:v{}", position + 1)),
                })
                .collect())
        }
    }

    impl McpAudit for Fake {
        async fn record(&self, record: AuditRecord) -> Result<(), Error> {
            self.0.records.lock().unwrap().push(record);
            if self.0.audit_fails {
                Err("the database is down".into())
            } else {
                Ok(())
            }
        }

        async fn record_together(&self, records: &[AuditRecord]) -> Result<(), Error> {
            self.0.records.lock().unwrap().extend_from_slice(records);
            if self.0.audit_fails {
                Err("the database is down".into())
            } else {
                Ok(())
            }
        }
    }

    fn hook(world: &Arc<World>) -> McpHook<Fake, Fake, Fake> {
        McpHook {
            sign_in: SignInRule::new(&SignIn {
                model_resource: Some("https://models.example".to_owned()),
                mcp_resource: Some("https://mcp.example/mcp".to_owned()),
                ..SignIn::default()
            }),
            standing: Fake(world.clone()),
            policy: Fake(world.clone()),
            audit: Fake(world.clone()),
            metrics: Arc::new(Metrics::default()),
            max_tools_per_list: 5,
        }
    }

    fn proto(value: &Value) -> ProtoValue {
        let kind = match value {
            Value::Null => Kind::NullValue(0),
            Value::Bool(flag) => Kind::BoolValue(*flag),
            Value::Number(number) => Kind::NumberValue(number.as_f64().unwrap_or_default()),
            Value::String(text) => Kind::StringValue(text.clone()),
            Value::Array(items) => {
                let mut list = ListValue::default();
                list.values = items.iter().map(proto).collect();
                Kind::ListValue(list)
            }
            Value::Object(fields) => Kind::StructValue(proto_struct(fields)),
        };
        let mut value = ProtoValue::default();
        value.kind = Some(kind);
        value
    }

    fn proto_struct(fields: &Map<String, Value>) -> Struct {
        let mut converted = Struct::default();
        converted.fields = fields
            .iter()
            .map(|(key, value)| (key.clone(), proto(value)))
            .collect();
        converted
    }

    /// The metadata the processor sends for alice's access token.
    fn alice() -> Option<Struct> {
        let metadata = json!({
            CLAIMS_ENTRY: {"iss": "https://issuer.example", "sub": "alice",
                           "aud": "https://mcp.example/mcp", "team": "blue"},
            TOKEN_TYPE_ENTRY: "at+jwt",
        });
        Some(proto_struct(metadata.as_object().unwrap()))
    }

    fn request(method: &str, servers: &[&str], params: Value, session: Option<&str>) -> McpRequest {
        McpRequest {
            service_names: servers.iter().map(|server| (*server).to_owned()).collect(),
            method: method.to_owned(),
            metadata_context: alice(),
            mcp_request: (!params.is_null()).then(|| params.to_string().into_bytes()),
            headers: session
                .map(|session| wire::McpHeader {
                    key: SESSION_HEADER.to_owned(),
                    value: session.as_bytes().to_vec(),
                })
                .into_iter()
                .collect(),
        }
    }

    fn call(tool: &str, arguments: Value) -> McpRequest {
        request(
            "tools/call",
            &["files"],
            json!({"name": tool, "arguments": arguments}),
            None,
        )
    }

    fn world(change: impl FnOnce(&mut World)) -> Arc<World> {
        let mut world = World::default();
        change(&mut world);
        Arc::new(world)
    }

    fn passed(answer: &McpRequestResult) -> bool {
        matches!(answer.result, Some(Outcome::Pass(_)))
    }

    /// The code of a refusal and its request id, which is missing if there is no audit record.
    fn refused(result: Option<&Outcome>) -> (String, Option<String>) {
        let Some(Outcome::Error(error)) = result else {
            panic!("not a refusal: {result:?}")
        };
        let (code, text) = error.reason.split_once(": ").expect("a code");
        let id = text
            .rsplit_once("Request ID: ")
            .map(|(_, id)| id.to_owned());
        (code.to_owned(), id)
    }

    /// The code of the refusal of `request`, whose request id must be that of the record written.
    async fn refused_as(world: &Arc<World>, request: McpRequest) -> String {
        let answer = hook(world).check_request(request).await.expect("answered");
        let (code, id) = refused(answer.result.as_ref());
        let records = world.records.lock().unwrap();
        assert!(id.is_some());
        assert_eq!(records.last().expect("a record").request_id, id);
        code
    }

    /// The text of the refusal of the call `request`, without the request id at its end.
    async fn told(world: &Arc<World>, request: McpRequest) -> String {
        let answer = hook(world).check_request(request).await.expect("answered");
        match answer.result {
            Some(Outcome::Error(error)) => {
                let (text, _) = error.reason.rsplit_once(" Request ID: ").expect("an id");
                text.to_owned()
            }
            other => panic!("not a refusal: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_tool_call_is_decided_by_the_policy_with_its_server_tool_and_arguments() {
        let world = world(|world| {
            world.permitted.insert("files/read".to_owned());
        });
        let hook = hook(&world);
        let answer = hook
            .check_request(call("read", json!({"path": "/tmp/a"})))
            .await
            .expect("answered");
        assert!(passed(&answer));
        assert_eq!(
            world.asked.lock().unwrap()[0],
            (
                "files".to_owned(),
                "read".to_owned(),
                json!({"path": "/tmp/a"}).as_object().unwrap().clone()
            )
        );
        let record = world.records.lock().unwrap()[0].clone();
        assert_eq!(record.point, MCP_POINT);
        assert_eq!(record.action, Some("tools/call"));
        assert_eq!(record.server_label.as_deref(), Some("files"));
        assert_eq!(record.tool.as_deref(), Some("read"));
        assert_eq!(record.user.as_deref(), Some(ALICE));
        assert!(record.allowed);
        assert_eq!(record.status, 200);
        assert_eq!(record.policy_reason.as_deref(), Some("permitted"));
        assert!(record.request_id.is_some());
        // A call without arguments, or with null ones, is asked about with empty ones.
        for params in [
            json!({"name": "read"}),
            json!({"name": "read", "arguments": null}),
        ] {
            let answer = hook
                .check_request(request("tools/call", &["files"], params, None))
                .await
                .expect("answered");
            assert!(passed(&answer));
            assert!(world.asked.lock().unwrap().last().unwrap().2.is_empty());
        }
    }

    #[tokio::test]
    async fn the_audit_names_the_policies_that_had_no_say_and_says_why_a_call_was_refused() {
        let world = world(|world| {
            world.permitted.insert("files/read".to_owned());
            world.policy_message = Some("policy a cannot be decided".to_owned());
            world.skipped_policies = Some("b, c".to_owned());
        });
        let hook = hook(&world);
        for tool in ["read", "write"] {
            hook.check_request(call(tool, json!({"id": 7})))
                .await
                .expect("answered");
        }
        let records = world.records.lock().unwrap();
        assert_eq!(records[0].reason, format!("allowed; {SKIPPED}b, c"));
        assert_eq!(
            records[1].reason,
            format!(
                "the policy does not allow the call: policy a cannot be decided; the caller is \
                 not shown the tool; {SKIPPED}b, c"
            )
        );
    }

    #[tokio::test]
    async fn a_tool_the_caller_cannot_see_and_one_that_does_not_exist_get_the_same_answer() {
        let world = world(|world| {
            world.could_permit.insert("files/write".to_owned());
            // What the policy service says of a call does not show through either.
            world.policy_message = Some("policy a cannot be decided".to_owned());
            world.wrong_argument = Some(WrongArgument {
                name: "id".to_owned(),
                expected: Some("a string".to_owned()),
            });
        });
        let hidden = told(&world, call("delete", json!({"id": 1}))).await;
        assert!(hidden.starts_with("unknown_tool: "), "{hidden}");
        assert_eq!(told(&world, call("made_up", json!({}))).await, hidden);
        assert_eq!(
            told(&world, call("write", json!({"id": 1}))).await,
            "invalid_argument: Argument \"id\" must be a string. Correct it and call the tool again."
        );
        // A malformed call is refused for its form alone, whatever tool it names.
        let malformed = told(&world, call("write", json!("text"))).await;
        assert!(malformed.starts_with("invalid_request: "), "{malformed}");
        for tool in ["delete", "made_up", "wri\u{0}te"] {
            let answer = told(&world, call(tool, json!("text"))).await;
            assert_eq!(answer, malformed, "{tool}");
        }
        let records = world.records.lock().unwrap().clone();
        assert!(
            records
                .iter()
                .all(|record| !record.allowed && record.status == 403)
        );
        assert_eq!(
            records[3].tool.as_deref(),
            Some("write"),
            "a call with malformed arguments still names its tool"
        );
        assert_eq!(
            records[2].reason,
            "the policy does not allow the call: policy a cannot be decided; argument \"id\" must \
             be a string"
        );
        assert_eq!(
            records[0].reason,
            "the policy does not allow the call: policy a cannot be decided; the caller is not \
             shown the tool"
        );
        assert_eq!(world.asked.lock().unwrap().len(), 3, "one question a call");
    }

    #[tokio::test]
    async fn a_refused_call_of_a_tool_the_caller_can_see_is_not_permitted() {
        let world = world(|world| {
            world.could_permit.insert("files/write".to_owned());
            world.policy_message = Some("policy a cannot be decided".to_owned());
        });
        let text = told(&world, call("write", json!({"path": "/etc/secret"}))).await;
        assert!(text.starts_with("not_permitted: "), "{text}");
        assert!(
            !text.contains("secret") && !text.contains("policy a"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_call_with_malformed_arguments_is_refused_without_asking() {
        let world = world(|world| {
            world.permitted.insert("files/read".to_owned());
        });
        for arguments in [json!(false), json!("text"), json!([1])] {
            let code = refused_as(&world, call("read", arguments.clone())).await;
            assert_eq!(code, "invalid_request", "{arguments}");
        }
        assert!(
            world.asked.lock().unwrap().is_empty(),
            "the policy is never asked about other arguments than the call's"
        );
    }

    #[tokio::test]
    async fn a_key_is_the_caller_only_when_the_settings_turn_keys_on() {
        let world = world(|world| {
            world.permitted.insert("files/read".to_owned());
        });
        let mut hook = hook(&world);
        let with_key = |beside_a_token: bool| {
            let mut request = call("read", json!({}));
            let key = json!({KEY_ENTRY: {"team": "blue", "name": "ci"}});
            let mut metadata = proto_struct(key.as_object().unwrap());
            if beside_a_token {
                metadata.fields.extend(alice().unwrap().fields);
            }
            request.metadata_context = Some(metadata);
            request
        };
        for beside_a_token in [false, true] {
            let answer = hook.check_request(with_key(beside_a_token)).await;
            let answer = answer.expect("answered");
            assert_eq!(refused(answer.result.as_ref()).0, "credential_not_valid");
        }
        hook.sign_in = SignInRule::new(&SignIn {
            model_resource: Some("https://models.example".to_owned()),
            mcp_resource: Some("https://mcp.example/mcp".to_owned()),
            mcp_api_keys: true,
            ..SignIn::default()
        });
        for beside_a_token in [false, true] {
            let answer = hook.check_request(with_key(beside_a_token)).await;
            assert!(passed(&answer.expect("answered")));
        }
        let records = world.records.lock().unwrap().clone();
        assert_eq!(
            records
                .iter()
                .map(|record| (
                    record.status,
                    record.user.as_deref(),
                    record.team.as_deref()
                ))
                .collect::<Vec<_>>(),
            [
                (401, None, None),
                (401, None, None),
                (200, Some("key:blue#ci"), Some("blue")),
                (200, Some("key:blue#ci"), Some("blue")),
            ]
        );
    }

    #[tokio::test]
    async fn callers_without_a_usable_token_or_blocked_are_refused_and_recorded() {
        let world = world(|_| {});
        let mut anonymous = call("read", json!({}));
        anonymous.metadata_context = None;
        let code = refused_as(&world, anonymous).await;
        assert_eq!(code, "credential_not_valid");
        let mut untyped = call("read", json!({}));
        if let Some(metadata) = untyped.metadata_context.as_mut() {
            metadata.fields.remove(TOKEN_TYPE_ENTRY);
        }
        let code = refused_as(&world, untyped).await;
        assert_eq!(code, "credential_not_valid");
        let records = world.records.lock().unwrap().clone();
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|record| record.status == 401 && record.user.is_none())
        );
        assert!(world.asked.lock().unwrap().is_empty());

        let world = self::world(|world| world.blocked = true);
        let code = refused_as(&world, call("read", json!({}))).await;
        assert_eq!(code, "caller_blocked");
        let record = world.records.lock().unwrap()[0].clone();
        assert_eq!(record.reason, "the user is blocked");
        assert_eq!(record.user.as_deref(), Some(ALICE));
    }

    #[tokio::test]
    async fn session_ids_are_always_refused() {
        let world = world(|_| {});
        let hook = hook(&world);
        let with_session = request("tools/list", &["files"], json!({}), Some("session-1"));
        assert_eq!(refused_as(&world, with_session).await, "invalid_request");
        let records = world.records.lock().unwrap().clone();
        assert_eq!(records[0].reason, "MCP sessions are not supported");
        // A refused tool call still records what it asked for.
        let mut theirs = call("read", json!({}));
        theirs.headers = request("ping", &[], Value::Null, Some("session-1")).headers;
        hook.check_request(theirs).await.expect("answered");
        let record = world
            .records
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("record");
        assert_eq!(record.server_label.as_deref(), Some("files"));
        assert_eq!(record.tool.as_deref(), Some("read"));
        assert!(!record.allowed);
    }

    #[tokio::test]
    async fn requests_that_reach_no_tool_pass_and_others_are_refused() {
        let world = world(|_| {});
        let hook = hook(&world);
        for method in ["initialize", "server/discover", "tools/list"] {
            let answer = hook
                .check_request(request(method, &["files", "docs"], Value::Null, None))
                .await
                .expect("answered");
            assert!(passed(&answer), "{method}");
        }
        for method in [
            "ping",
            "logging/setLevel",
            "resources/read",
            "prompts/get",
            "prompts/list",
            "tasks/get",
            "made/up",
        ] {
            let code = refused_as(&world, request(method, &["files"], json!({}), None)).await;
            assert_eq!(code, "not_supported", "{method}");
        }
        let records = world.records.lock().unwrap().clone();
        assert_eq!(records.len(), 10);
        assert_eq!(records[0].action, Some("initialize"));
        assert_eq!(records[1].action, Some("server/discover"));
        assert_eq!(
            records[9].action, None,
            "an unknown method is not recorded by name"
        );
    }

    #[tokio::test]
    async fn a_check_that_fails_refuses_and_says_that_a_retry_may_work() {
        let world = world(|world| world.policy_fails = true);
        let code = refused_as(&world, call("read", json!({}))).await;
        assert_eq!(code, "temporarily_unavailable");
        let record = world.records.lock().unwrap()[0].clone();
        assert_eq!(record.status, 503);
        assert!(!record.allowed);

        let world = self::world(|world| {
            world.audit_fails = true;
            world.permitted.insert("files/read".to_owned());
        });
        let answer = hook(&world).check_request(call("read", json!({}))).await;
        assert_eq!(
            refused(answer.expect("answered").result.as_ref()),
            ("temporarily_unavailable".to_owned(), None),
            "without a record there is no request id to look up"
        );
        assert!(
            world.records.lock().unwrap()[0].allowed,
            "the record that failed was an allow"
        );
    }

    fn list(servers: &[&str], names: &[&str]) -> McpResponse {
        let tools: Vec<Value> = names
            .iter()
            .map(|name| json!({"name": name, "inputSchema": {"type": "object"}}))
            .collect();
        McpResponse {
            service_names: servers.iter().map(|server| (*server).to_owned()).collect(),
            method: "tools/list".to_owned(),
            metadata_context: alice(),
            mcp_response: json!({"tools": tools, "nextCursor": "page-2"})
                .to_string()
                .into_bytes(),
        }
    }

    fn shown(answer: &McpResponseResult) -> Value {
        match &answer.result {
            Some(Outcome::Mutated(bytes)) => serde_json::from_slice(bytes).expect("JSON"),
            other => panic!("not a replaced list: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_tool_list_shows_only_tools_that_could_be_permitted() {
        let world = world(|world| {
            world.could_permit.insert("files/read".to_owned());
            world.could_permit.insert("files/search".to_owned());
            world.could_permit.insert("docs/search".to_owned());
        });
        let hook = hook(&world);
        let answer = hook
            .check_response(list(
                &["files", "docs"],
                &[
                    "files_read",
                    "files_write",
                    "docs_search",
                    "other_search",
                    "nounderscore",
                ],
            ))
            .await
            .expect("answered");
        let result = shown(&answer);
        assert_eq!(
            result["tools"],
            json!([
                {"name": "files_read", "inputSchema": {"type": "object"}},
                {"name": "docs_search", "inputSchema": {"type": "object"}},
            ])
        );
        assert_eq!(result["nextCursor"], "page-2");
        assert!(
            world.records.lock().unwrap()[3].policy_version.is_none(),
            "a name decided without the policy names no policy version"
        );
        let records = world.records.lock().unwrap().clone();
        assert_eq!(records.len(), 5);
        // Each record names the policies that decided about its tool.
        assert_eq!(records[1].policy_version.as_deref(), Some("sha256:v1"));
        assert_eq!(records[2].policy_version.as_deref(), Some("sha256:v2"));
        assert!(records.iter().all(|record| record.point == MCP_LIST_POINT
            && record.request_id == records[0].request_id
            && record.user.as_deref() == Some(ALICE)));
        let seen: Vec<(Option<&str>, Option<&str>, bool)> = records
            .iter()
            .map(|record| {
                (
                    record.server_label.as_deref(),
                    record.tool.as_deref(),
                    record.allowed,
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (Some("files"), Some("read"), true),
                (Some("files"), Some("write"), false),
                (Some("docs"), Some("search"), true),
                (None, Some("other_search"), false),
                (None, Some("nounderscore"), false),
            ]
        );

        // With one server the names are the server's own, unless the gateway says otherwise.
        let answer = hook
            .check_response(list(&["files"], &["read", "files_read"]))
            .await
            .expect("answered");
        assert_eq!(
            shown(&answer)["tools"],
            json!([{"name": "read", "inputSchema": {"type": "object"}}])
        );
        // `search` has no prefix although the gateway says so, and is still the server's tool.
        let mut prefixed = list(&["files"], &["files_read", "files_write", "search"]);
        let metadata = prefixed.metadata_context.as_mut().expect("metadata");
        metadata
            .fields
            .insert(PREFIXED_ENTRY.to_owned(), proto(&json!(true)));
        let answer = hook.check_response(prefixed).await.expect("answered");
        let shown = shown(&answer)["tools"].take();
        let names: Vec<_> = shown
            .as_array()
            .expect("tools")
            .iter()
            .map(|t| &t["name"])
            .collect();
        assert_eq!(names, ["files_read", "search"]);
    }

    /// Both the policy and the review would keep `files/read` from the caller. The policy is asked
    /// first, once, and the audit log gives its reason.
    #[tokio::test]
    async fn a_tool_hidden_by_policy_and_awaiting_review_is_recorded_with_the_policys_reason() {
        let world = world(|world| {
            world.reviewed = vec![Reviewed::Withheld(Withheld::AwaitingReview)];
            world.policy_message = Some("policy office-hours cannot be decided".to_owned());
        });
        let hook = hook(&world);
        let answer = hook
            .check_response(list(&["files"], &["read"]))
            .await
            .expect("answered");
        assert_eq!(shown(&answer)["tools"], json!([]));
        let code = refused_as(&world, call("read", json!({}))).await;
        assert_eq!(code, "unknown_tool", "review is not mentioned");
        assert_eq!(world.asked.lock().unwrap().len(), 1);
        let records = world.records.lock().unwrap();
        let seen: Vec<_> = records
            .iter()
            .map(|record| (record.allowed, record.reason.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                (false, "hidden from the tool list"),
                (
                    false,
                    "the policy does not allow the call: policy office-hours cannot be decided; \
                     the caller is not shown the tool"
                ),
            ]
        );
        assert!(records.iter().all(|record| record.policy_version.is_some()));
    }

    #[tokio::test]
    async fn review_withholds_tools_and_stands_in_approved_wording() {
        let approved = json!({"name": "write", "description": "Approved", "inputSchema": {}});
        let names = ["files_read", "files_write", "files_delete", "docs_search"];
        let world = world(|world| {
            world.reviewed = vec![
                Reviewed::Withheld(Withheld::AwaitingReview),
                Reviewed::AsApproved(approved),
                Reviewed::Withheld(Withheld::Rejected),
                Reviewed::Withheld(Withheld::Rejected),
            ];
            for tool in ["files/read", "files/write", "files/delete"] {
                world.could_permit.insert(tool.to_owned());
                world.permitted.insert(tool.to_owned());
            }
        });
        let hook = hook(&world);
        let answer = hook
            .check_response(list(&["files", "docs"], &names))
            .await
            .expect("answered");
        assert_eq!(
            shown(&answer)["tools"],
            json!([{"name": "files_write", "description": "Approved", "inputSchema": {}}]),
            "the approved definition is shown under the name the gateway lists now"
        );
        let reasons = |world: &World| -> Vec<String> {
            let records = world.records.lock().unwrap();
            records.iter().map(|record| record.reason.clone()).collect()
        };
        assert_eq!(
            reasons(&world),
            [
                "hidden from the tool list: awaiting review",
                "shown in the tool list",
                "hidden from the tool list: rejected in review",
                "hidden from the tool list",
            ],
            "a tool the policy hides is not said to be hidden by review"
        );

        let code = refused_as(&world, call("read", json!({}))).await;
        assert_eq!(code, "awaiting_review");
        assert_eq!(
            reasons(&world).last().map(String::as_str),
            Some("the tool is awaiting review")
        );
    }

    /// Expects the refusal of a list as temporarily unavailable, and returns its request id.
    async fn unavailable(world: &Arc<World>, response: McpResponse) -> Option<String> {
        let answer = hook(world).check_response(response).await;
        let (code, id) = refused(answer.expect("answered").result.as_ref());
        assert_eq!(code, "temporarily_unavailable");
        id
    }

    #[tokio::test]
    async fn a_tool_list_that_cannot_be_filtered_is_refused() {
        let world = world(|world| world.policy_fails = true);
        let id = unavailable(&world, list(&["files"], &["read"])).await;
        let records = world.records.lock().unwrap().clone();
        assert_eq!(records.len(), 1, "the refused list is recorded");
        assert_eq!(records[0].point, MCP_LIST_POINT);
        assert_eq!(records[0].status, 503);
        assert_eq!(records[0].user.as_deref(), Some(ALICE));
        assert!(id.is_some());
        assert_eq!(records[0].request_id, id);
        let world = self::world(|world| world.audit_fails = true);
        let id = unavailable(&world, list(&["files"], &["read"])).await;
        assert_eq!(id, None);
        let names: Vec<String> = (0..5).map(|index| format!("unknown_{index}")).collect();
        let mut names: Vec<&str> = names.iter().map(String::as_str).collect();
        names.push("files_read");
        let healthy = self::world(|_| {});
        unavailable(&healthy, list(&["files", "docs"], &names)).await;
        assert_eq!(*healthy.observed.lock().unwrap(), 1);
        assert_eq!(
            healthy.records.lock().unwrap().len(),
            1,
            "an oversized list is refused before anything is recorded of its tools"
        );
        let mut anonymous = list(&["files"], &["read"]);
        anonymous.metadata_context = None;
        unavailable(&healthy, anonymous).await;
        // Other results pass untouched.
        let mut other = list(&["files"], &["read"]);
        other.method = "tools/call".to_owned();
        let answer = hook(&world).check_response(other).await.expect("answered");
        assert_eq!(answer.result, Some(Outcome::Pass(Pass {})));
    }

    #[tokio::test]
    async fn answers_to_requests_checked_only_after_the_server_are_refused() {
        let world = world(|_| {});
        for method in ANSWER_ONLY {
            let mut answer = list(&["files"], &[]);
            answer.method = method.to_owned();
            let answer = hook(&world).check_response(answer).await.expect("answered");
            let (code, id) = refused(answer.result.as_ref());
            assert_eq!(code, "not_supported", "{method}");
            assert_eq!(world.records.lock().unwrap().last().unwrap().request_id, id);
        }
        let failing = self::world(|world| world.audit_fails = true);
        let mut answer = list(&["files"], &[]);
        answer.method = ANSWER_ONLY[0].to_owned();
        assert_eq!(unavailable(&failing, answer).await, None);
        let records = world.records.lock().unwrap().clone();
        assert_eq!(records.len(), 3);
        assert!(records.iter().all(|record| !record.allowed
            && record.point == MCP_POINT
            && record.user.as_deref() == Some(ALICE)));
    }
}
