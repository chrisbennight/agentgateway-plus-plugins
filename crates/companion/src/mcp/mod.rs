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
//!    tool, and the arguments. `initialize`, `server/discover` and `tools/list` reach no tool and
//!    are allowed (the tool list is filtered when it comes back). Every other request, such as reading a resource or getting a
//!    prompt, is refused: no policy can permit it yet.
//!
//! Tool calls require current approval and a Cedar decision for the caller, server, tool, and arguments. The hook records tool definitions before asking Cedar to filter a list, and returns only approved definitions that Cedar could permit.
//! Every refusal
//! of a call, whether the tool is hidden, unknown, or refused for its arguments, has the same
//! text ([`REFUSED`]), so a caller cannot tell them apart.
//!
//! Every decision is written to the audit log before it is answered: one record (point `mcp`)
//! per request, naming the server and tool of a tool call, and one record (point `mcp_list`) per
//! tool of a tool list, saying whether it was shown. Tool arguments and results are never logged
//! or recorded. If identifying the caller, the policy service, or the audit
//! log fails, the hook answers with a gRPC error, which agentgateway's default failure mode
//! (`failClosed`) turns into a refusal.

pub mod reviews;
pub mod wire;

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use deadpool_postgres::Pool;
use envoy_types::pb::google::protobuf::Struct;
use envoy_types::pb::google::protobuf::value::Kind;
use futures_util::future::try_join_all;
use serde_json::{Map, Value};
use tonic::Status;

use crate::Error;
use crate::check::identity::{Caller, SignInRule};
use crate::check::input::{Token, struct_to_json};
use crate::check::pipeline::{AuditRecord, AuditStage, Identified, PolicyDecision, Verdict};
use crate::check::policy::{ConfiguredPolicy, Listing};
use crate::metrics::{CheckOutcome, McpListOutcome, Metrics, Point, Stage};
use wire::{ExtMcp, McpRequest, McpRequestResult, McpResponse, McpResponseResult, Outcome, Pass};

/// The processor's `metadata` entry carrying the verified token's claims (`jwt`).
pub const CLAIMS_ENTRY: &str = "claims";
/// The processor's `metadata` entry carrying the verified token's type header. Left out when the
/// token has none.
pub const TOKEN_TYPE_ENTRY: &str = "tokenType";
/// The processor's `metadata` entry carrying the verified API key's metadata (`apiKey`), on a
/// route that accepts keys.
pub const KEY_ENTRY: &str = "apiKey";
/// The header carrying the MCP session id.
pub const SESSION_HEADER: &str = "mcp-session-id";

/// What a caller is told when a request is refused for any reason but sign-in or blocking: the
/// same text whether the tool is hidden, unknown, or refused for its arguments.
pub const REFUSED: &str = "This request is not allowed.";

/// What a caller without a usable token is told.
const SIGN_IN: &str = "Sign in with an access token.";

/// The entry of a tool list's `_meta` that names the servers whose tools are missing from it.
/// It holds only servers with an approved tool that the caller could be permitted to call.
pub const MISSING_SERVERS: &str = "io.github.chrisbennight.agentgateway-plus/missingServers";

/// The longest that finding out the names for [`MISSING_SERVERS`] may take. The example gives a
/// tool list 300 ms for all its checks. Past that the caller loses every tool, so the names have
/// to give up well before.
const NAMING_LIMIT: Duration = Duration::from_millis(100);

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
    ) -> impl Future<Output = Result<Listing, Error>> + Send;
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
    ) -> Result<Listing, Error> {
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
}

/// What the hook decided about one request.
enum Decided {
    Pass,
    /// Refused: what the caller is told, and the HTTP-like status recorded.
    Refuse {
        told: &'static str,
        status: i16,
    },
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
        let call = (request.method == "tools/call")
            .then(|| tool_call(request.mcp_request.as_deref()))
            .flatten();
        if request.method == "tools/call" {
            record.tool = tool_name(request.mcp_request.as_deref());
        }
        let caller = match self.identify(request.metadata_context.as_ref()) {
            Identified::Caller(caller) => caller,
            Identified::Refused(refusal) | Identified::Blocked { refusal, .. } => {
                record.reason = refusal.reason;
                return Ok(Decided::Refuse {
                    told: SIGN_IN,
                    status: 401,
                });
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
            return Ok(Decided::Refuse {
                told: REFUSED,
                status: 403,
            });
        }
        if request
            .headers
            .iter()
            .any(|header| header.key.eq_ignore_ascii_case(SESSION_HEADER))
        {
            "MCP sessions are not supported".clone_into(&mut record.reason);
            return Ok(Decided::Refuse {
                told: REFUSED,
                status: 403,
            });
        }

        if WITHOUT_TOOL.contains(&request.method.as_str()) {
            "allowed: reaches no tool".clone_into(&mut record.reason);
            return Ok(Decided::Pass);
        }
        if request.method != "tools/call" {
            "no policy can permit this kind of MCP request".clone_into(&mut record.reason);
            return Ok(Decided::Refuse {
                told: REFUSED,
                status: 403,
            });
        }
        let [server] = request.service_names.as_slice() else {
            "a tool call names no single server".clone_into(&mut record.reason);
            return Ok(Decided::Refuse {
                told: REFUSED,
                status: 403,
            });
        };
        let Some((tool, arguments)) = call else {
            "the tool call names no tool or its arguments are not an object"
                .clone_into(&mut record.reason);
            return Ok(Decided::Refuse {
                told: REFUSED,
                status: 403,
            });
        };
        let decision = self
            .policy
            .call_tool(&caller, server, &tool, &arguments)
            .await
            .map_err(failed(Stage::Policy))?;
        record.policy_version = decision.policy_version;
        record.policy_reason = decision.policy_reason;
        let approved = self
            .standing
            .approved(server, &tool)
            .await
            .map_err(failed(Stage::Policy))?;
        if !approved {
            "the current tool definition is not approved".clone_into(&mut record.reason);
            return Ok(Decided::Refuse {
                told: REFUSED,
                status: 403,
            });
        }
        match decision.verdict {
            Verdict::Allow => {
                "allowed".clone_into(&mut record.reason);
                Ok(Decided::Pass)
            }
            Verdict::Refuse(_) => {
                "the policy does not allow the call".clone_into(&mut record.reason);
                Ok(Decided::Refuse {
                    told: REFUSED,
                    status: 403,
                })
            }
        }
    }

    /// Records which servers a tool list has tools of. agentgateway leaves out a server that
    /// fails without telling the caller, so this is where an operator can see it. Returns the
    /// servers without tools.
    fn note_servers(
        &self,
        servers: &[String],
        names: &[Option<(String, String)>],
        now: SystemTime,
    ) -> Vec<String> {
        let mut missing = Vec::new();
        for server in servers {
            let listed = names.iter().flatten().any(|(name, _)| name == server);
            let outcome = if listed {
                McpListOutcome::Listed
            } else {
                missing.push(server.clone());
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
        missing
    }

    /// The servers of `missing` that the caller may be told about: those with an approved tool
    /// that the policy could permit. This is a help to the caller and not a check, so when it
    /// cannot be found out within [`NAMING_LIMIT`], the list is answered without the names.
    async fn may_be_named(&self, caller: &Caller, missing: &[String]) -> Vec<String> {
        if missing.is_empty() {
            return Vec::new();
        }
        let named = async {
            let known = self.standing.known(missing).await?;
            let batches = known
                .chunks(crate::check::policy::MAX_TOOLS)
                .map(|batch| self.policy.list_tools(caller, batch));
            let answers = try_join_all(batches).await?;
            let allowed = answers.iter().flat_map(|answer| &answer.allowed);
            let mut named: Vec<String> = known
                .iter()
                .zip(allowed)
                .filter(|(_, allowed)| **allowed)
                .map(|((server, _), _)| server.clone())
                .collect();
            named.dedup();
            Ok::<_, Error>(named)
        };
        let named = tokio::time::timeout(NAMING_LIMIT, named)
            .await
            .unwrap_or_else(|_| Err(format!("no answer within {NAMING_LIMIT:?}").into()));
        named.unwrap_or_else(|error| {
            tracing::warn!(
                error = %crate::db::describe_any(&error),
                "could not find out which missing MCP servers the caller may be told about"
            );
            Vec::new()
        })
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
        let names: Vec<Option<(String, String)>> = raw_names
            .iter()
            .map(|name| {
                name.as_deref()
                    .and_then(|name| server_and_tool(name, &response.service_names))
            })
            .collect();
        let missing = self.note_servers(&response.service_names, &names, now);
        let definitions: Vec<_> = names
            .iter()
            .zip(tools.iter_mut())
            .filter_map(|(name, value)| {
                name.as_ref()
                    .map(|(server, tool)| reviews::Definition::new(server, tool, value))
            })
            .collect();
        // Observe changes before enforcing the policy batch limit. Oversized lists still receive a single refusal record instead of an audit record for each tool.
        self.standing
            .observe(&definitions)
            .await
            .map_err(failed(Stage::Policy))?;
        if tools.len() > crate::check::policy::MAX_TOOLS {
            return Err(failed(Stage::Request)(
                "the tool list holds more tools than the hook decides at once".into(),
            ));
        }
        let asked: Vec<(String, String)> = names.iter().flatten().cloned().collect();
        // Both at once, so that naming missing servers can hold up the list by no more than
        // `NAMING_LIMIT`.
        let (listing, told) = tokio::join!(
            self.policy.list_tools(&caller, &asked),
            self.may_be_named(&caller, &missing)
        );
        let listing = listing.map_err(failed(Stage::Policy))?;
        if listing.allowed.len() != asked.len() {
            return Err(failed(Stage::Policy)(
                "the policy answered for another number of tools".into(),
            ));
        }
        let approved = self
            .standing
            .visible(&definitions)
            .await
            .map_err(failed(Stage::Policy))?;
        let mut answers = listing
            .allowed
            .iter()
            .zip(listing.reasons.iter())
            .zip(approved);
        let mut records = Vec::with_capacity(names.len());
        let mut keep = Vec::with_capacity(names.len());
        for (name, raw) in names.iter().zip(raw_names.iter()) {
            let (shown, reason) = match name {
                Some(_) => match answers.next() {
                    Some(((shown, reason), approved)) => (*shown && approved, reason.clone()),
                    None => (false, None),
                },
                // A name that names no server the list came from cannot be called.
                None => (false, None),
            };
            keep.push(shown);
            let (server_label, tool, policy_version, reason_text) = match name {
                Some((server, tool)) => (
                    Some(server.clone()),
                    Some(tool.clone()),
                    listing.policy_version.clone(),
                    if shown {
                        "shown in the tool list"
                    } else {
                        "hidden from the tool list"
                    },
                ),
                // Decided here, without the policy: the name as listed, if it can be stored.
                None => (
                    None,
                    raw.clone(),
                    None,
                    "hidden from the tool list: it names no server of the list",
                ),
            };
            records.push(AuditRecord {
                server_label,
                tool,
                allowed: shown,
                status: 200,
                reason: reason_text.to_owned(),
                policy_version,
                policy_reason: reason,
                ..record.clone()
            });
        }
        let mut kept = keep.into_iter();
        tools.retain(|_| kept.next().unwrap_or(false));
        if !told.is_empty()
            && let Some(fields) = result.as_object_mut()
            && let Some(meta) = fields
                .entry("_meta")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
        {
            meta.insert(MISSING_SERVERS.to_owned(), told.into());
        }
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
    async fn refuse_answer(&self, response: &McpResponse) -> Result<McpResponseResult, Status> {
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
        let id = crate::check::pipeline::new_request_id();
        let written = match id {
            Ok(id) => {
                record.request_id = Some(id);
                self.audit.record(record).await
            }
            Err(error) => Err(error),
        };
        let outcome = match written {
            Ok(()) => CheckOutcome::Refused,
            Err(error) => {
                self.metrics.count_stage_error(Stage::Audit);
                tracing::warn!(
                    error = %crate::db::describe_any(&error),
                    "could not write the audit record of an MCP check; refusing"
                );
                CheckOutcome::Failed
            }
        };
        self.metrics
            .count_check(Point::Mcp, outcome, started.elapsed().as_secs_f64());
        if outcome == CheckOutcome::Failed {
            return Err(Status::unavailable("the decision could not be recorded"));
        }
        Ok(McpResponseResult {
            result: Some(wire::refusal(REFUSED)),
        })
    }
}

/// The tool name of a `tools/call`'s params, if it is non-empty text, whatever the arguments.
fn tool_name(params: Option<&[u8]>) -> Option<String> {
    let params: Value = serde_json::from_slice(params?).ok()?;
    let tool = params.get("name")?.as_str()?;
    storable_name(tool).then(|| tool.to_owned())
}

/// The longest tool or server name the hook handles, in bytes; longer ones are refused or hidden.
const MAX_NAME_BYTES: usize = 512;

/// A non-empty name short enough to record, without the NUL character Postgres text cannot hold.
fn storable_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME_BYTES && !name.contains('\0')
}

/// The tool name and arguments of a `tools/call`'s params: the name must be text and the
/// arguments, when present, an object.
fn tool_call(params: Option<&[u8]>) -> Option<(String, Map<String, Value>)> {
    let params: Value = serde_json::from_slice(params?).ok()?;
    let tool = params.get("name")?.as_str()?.to_owned();
    if !storable_name(&tool) {
        return None;
    }
    // Absent arguments are none; any other value but an object, `null` included, is malformed.
    let arguments = match params.get("arguments") {
        None => Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(_) => return None,
    };
    Some((tool, arguments))
}

/// The server and tool a name in a tool list stands for. With one server, names are as the
/// server gives them. With several, agentgateway puts the server's name and `_` before each
/// name, and splits a called name at its first `_`. `None` if the name names none of `servers`.
fn server_and_tool(name: &str, servers: &[String]) -> Option<(String, String)> {
    match servers {
        [server] => storable_name(name).then(|| (server.clone(), name.to_owned())),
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
        let (answer, outcome) = match decided {
            Ok(Decided::Pass) => {
                record.allowed = true;
                record.status = 200;
                (Ok(Outcome::Pass(Pass {})), CheckOutcome::Allowed)
            }
            Ok(Decided::Refuse { told, status }) => {
                record.status = status;
                (Ok(wire::refusal(told)), CheckOutcome::Refused)
            }
            Err(Failure { stage, error }) => {
                self.metrics.count_stage_error(stage);
                tracing::warn!(
                    stage = stage.name(),
                    error = %crate::db::describe_any(&error),
                    "an MCP check step failed; refusing"
                );
                record.status = 503;
                record.reason = format!("the {} stage failed", stage.name());
                (Err(()), CheckOutcome::Failed)
            }
        };
        let outcome = match self.audit.record(record).await {
            Ok(()) => outcome,
            Err(error) => {
                self.metrics.count_stage_error(Stage::Audit);
                tracing::warn!(
                    error = %crate::db::describe_any(&error),
                    "could not write the audit record of an MCP check; refusing"
                );
                self.metrics.count_check(
                    Point::Mcp,
                    CheckOutcome::Failed,
                    started.elapsed().as_secs_f64(),
                );
                return Err(Status::unavailable("the decision could not be recorded"));
            }
        };
        self.metrics
            .count_check(Point::Mcp, outcome, started.elapsed().as_secs_f64());
        match answer {
            Ok(result) => Ok(McpRequestResult {
                result: Some(result),
                header_mutation: None,
                metadata: None,
            }),
            Err(()) => Err(Status::unavailable("the request could not be decided")),
        }
    }

    async fn check_response(&self, response: McpResponse) -> Result<McpResponseResult, Status> {
        if ANSWER_ONLY.contains(&response.method.as_str()) {
            return self.refuse_answer(&response).await;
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
                record.request_id = crate::check::pipeline::new_request_id().ok();
                if let Identified::Caller(caller) =
                    self.identify(response.metadata_context.as_ref())
                {
                    record.name_caller(&caller);
                }
                record.status = 503;
                record.reason = format!("the {} stage failed", stage.name());
                if stage != Stage::Audit
                    && let Err(error) = self.audit.record(record).await
                {
                    self.metrics.count_stage_error(Stage::Audit);
                    tracing::warn!(
                        error = %crate::db::describe_any(&error),
                        "could not record the refused MCP tool list"
                    );
                }
                Err(Status::unavailable("the tool list could not be filtered"))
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

    use super::*;
    use crate::check::pipeline::Refusal;
    use crate::check::policy::MAX_TOOLS;
    use crate::config::SignIn;

    const ALICE: &str = "https://issuer.example#alice";

    /// A tool call the policy was asked about: server, tool, and arguments.
    type Asked = (String, String, Map<String, Value>);

    /// How the fakes behave, and what they saw.
    #[derive(Default)]
    struct World {
        blocked: bool,
        policy_fails: bool,
        audit_fails: bool,
        /// Tool calls the policy permits, as `server/tool`, whatever the arguments.
        permitted: HashSet<String>,
        /// Tools the policy says could be permitted, as `server/tool`.
        could_permit: HashSet<String>,
        records: Mutex<Vec<AuditRecord>>,
        observed: Mutex<usize>,
        /// The approved tools, or none if they cannot be read.
        known: Option<Vec<(String, String)>>,
        /// Reading the approved tools never finishes.
        known_hangs: bool,
        asked: Mutex<Vec<Asked>>,
    }

    struct Fake(Arc<World>);

    impl Standing for Fake {
        async fn blocked(&self, _caller: &Caller) -> Result<Option<String>, Error> {
            Ok(self.0.blocked.then(|| "the user is blocked".to_owned()))
        }
    }

    impl reviews::Reviews for Fake {
        async fn observe(&self, tools: &[reviews::Definition<'_>]) -> Result<(), Error> {
            *self.0.observed.lock().unwrap() += tools.len();
            Ok(())
        }

        async fn visible(&self, tools: &[reviews::Definition<'_>]) -> Result<Vec<bool>, Error> {
            Ok(vec![true; tools.len()])
        }

        async fn approved(&self, _: &str, _: &str) -> Result<bool, Error> {
            Ok(true)
        }

        async fn known(&self, servers: &[String]) -> Result<Vec<(String, String)>, Error> {
            if self.0.known_hangs {
                std::future::pending::<()>().await;
            }
            let known = self.0.known.clone().ok_or("the database is down")?;
            Ok(known
                .into_iter()
                .filter(|(server, _)| servers.contains(server))
                .collect())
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
        ) -> Result<Listing, Error> {
            if self.0.policy_fails {
                return Err("the policy service is down".into());
            }
            assert!(tools.len() <= MAX_TOOLS, "more than one batch");
            let allowed: Vec<bool> = tools
                .iter()
                .map(|(server, tool)| self.0.could_permit.contains(&format!("{server}/{tool}")))
                .collect();
            Ok(Listing {
                reasons: vec![None; allowed.len()],
                allowed,
                policy_version: Some("sha256:v1".to_owned()),
            })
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
        // A call without arguments is asked about with empty ones.
        hook.check_request(request(
            "tools/call",
            &["files"],
            json!({"name": "read"}),
            None,
        ))
        .await
        .expect("answered");
        assert!(world.asked.lock().unwrap()[1].2.is_empty());
    }

    #[tokio::test]
    async fn refused_hidden_and_unknown_tools_get_the_same_answer() {
        let world = world(|world| {
            world.could_permit.insert("files/write".to_owned());
        });
        let hook = hook(&world);
        let refused = hook
            .check_request(call("write", json!({"path": "/etc"})))
            .await
            .expect("answered");
        let hidden = hook
            .check_request(call("delete", json!({})))
            .await
            .expect("answered");
        let malformed = hook
            .check_request(call("write", json!("not an object")))
            .await
            .expect("answered");
        let null_arguments = hook
            .check_request(call("write", Value::Null))
            .await
            .expect("answered");
        assert_eq!(null_arguments.result, Some(wire::refusal(REFUSED)));
        let nul_name = hook
            .check_request(call("wri\u{0}te", json!({})))
            .await
            .expect("answered");
        assert_eq!(nul_name.result, Some(wire::refusal(REFUSED)));
        assert_eq!(refused.result, Some(wire::refusal(REFUSED)));
        assert_eq!(hidden, refused);
        assert_eq!(malformed, refused);
        let records = world.records.lock().unwrap().clone();
        assert!(
            records
                .iter()
                .all(|record| !record.allowed && record.status == 403)
        );
        assert_eq!(
            records[2].tool.as_deref(),
            Some("write"),
            "a call with malformed arguments still names its tool"
        );
        assert_eq!(records[0].reason, "the policy does not allow the call");
    }

    #[tokio::test]
    async fn a_call_with_malformed_arguments_is_refused_without_asking() {
        let world = world(|world| {
            world.permitted.insert("files/read".to_owned());
        });
        let hook = hook(&world);
        for arguments in [Value::Null, json!("text"), json!([1])] {
            let answer = hook
                .check_request(call("read", arguments.clone()))
                .await
                .expect("answered");
            assert_eq!(answer.result, Some(wire::refusal(REFUSED)), "{arguments}");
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
            assert_eq!(
                answer.expect("answered").result,
                Some(wire::refusal(SIGN_IN))
            );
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
        let anonymous_hook = hook(&world);
        let mut anonymous = call("read", json!({}));
        anonymous.metadata_context = None;
        let answer = anonymous_hook
            .check_request(anonymous)
            .await
            .expect("answered");
        assert_eq!(answer.result, Some(wire::refusal(SIGN_IN)));
        let mut untyped = call("read", json!({}));
        if let Some(metadata) = untyped.metadata_context.as_mut() {
            metadata.fields.remove(TOKEN_TYPE_ENTRY);
        }
        let answer = anonymous_hook
            .check_request(untyped)
            .await
            .expect("answered");
        assert_eq!(answer.result, Some(wire::refusal(SIGN_IN)));
        let records = world.records.lock().unwrap().clone();
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|record| record.status == 401 && record.user.is_none())
        );
        assert!(world.asked.lock().unwrap().is_empty());

        let world = self::world(|world| world.blocked = true);
        let answer = hook(&world)
            .check_request(call("read", json!({})))
            .await
            .expect("answered");
        assert_eq!(answer.result, Some(wire::refusal(REFUSED)));
        let record = world.records.lock().unwrap()[0].clone();
        assert_eq!(record.reason, "the user is blocked");
        assert_eq!(record.user.as_deref(), Some(ALICE));
    }

    #[tokio::test]
    async fn session_ids_are_always_refused() {
        let world = world(|_| {});
        let hook = hook(&world);
        let theirs = hook
            .check_request(request(
                "tools/list",
                &["files"],
                json!({}),
                Some("session-1"),
            ))
            .await
            .expect("answered");
        assert_eq!(theirs.result, Some(wire::refusal(REFUSED)));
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
            let answer = hook
                .check_request(request(method, &["files"], json!({}), None))
                .await
                .expect("answered");
            assert_eq!(answer.result, Some(wire::refusal(REFUSED)), "{method}");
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
    async fn a_failure_answers_with_an_error_so_the_gateway_refuses() {
        let world = world(|world| world.policy_fails = true);
        let error = hook(&world)
            .check_request(call("read", json!({})))
            .await
            .expect_err("failed");
        assert_eq!(error.code(), tonic::Code::Unavailable);
        let record = world.records.lock().unwrap()[0].clone();
        assert_eq!(record.status, 503);
        assert!(!record.allowed);

        let world = self::world(|world| {
            world.audit_fails = true;
            world.permitted.insert("files/read".to_owned());
        });
        let error = hook(&world)
            .check_request(call("read", json!({})))
            .await
            .expect_err("failed");
        assert_eq!(error.code(), tonic::Code::Unavailable);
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

        // With one server the names are the server's own.
        let answer = hook
            .check_response(list(&["files"], &["read", "files_read"]))
            .await
            .expect("answered");
        assert_eq!(
            shown(&answer)["tools"],
            json!([{"name": "read", "inputSchema": {"type": "object"}}])
        );
    }

    #[tokio::test]
    async fn a_tool_list_names_the_missing_servers_the_caller_may_use() {
        let world = world(|world| {
            for tool in ["files/read", "down/read", "down/write"] {
                world.could_permit.insert(tool.to_owned());
            }
            let known = ["down", "secret"]
                .map(|server| ["read", "write"].map(|tool| (server.to_owned(), tool.to_owned())));
            world.known = Some(known.concat());
        });
        let hook = hook(&world);
        // The caller may use `down` and not `secret`, so only the first is named.
        for (servers, tool, missing) in [
            (&["files", "down", "secret"][..], "files_read", Some("down")),
            (&["files", "secret"], "files_read", None),
            (&["files"], "read", None),
        ] {
            let answer = hook
                .check_response(list(servers, &[tool]))
                .await
                .expect("answered");
            let result = shown(&answer);
            let expected = missing.map_or(Value::Null, |server| json!([server]));
            assert_eq!(result["_meta"][MISSING_SERVERS], expected, "{servers:?}");
            assert_eq!(result["tools"][0]["name"], tool);
        }
        // The missing servers' tools were not listed, so they are not recorded as listed.
        let records = world.records.lock().unwrap();
        assert!(
            records
                .iter()
                .all(|r| r.server_label.as_deref() == Some("files"))
        );
    }

    /// Naming a missing server takes no room from the listed tools and has no limit of its own.
    #[tokio::test]
    async fn a_missing_server_is_named_beside_a_list_of_any_size() {
        let world = world(|world| {
            world.could_permit.insert("down/last".to_owned());
            let hidden = (0..2 * MAX_TOOLS).map(|index| format!("hidden{index}"));
            let tools = hidden.chain(["last".to_owned()]);
            world.known = Some(tools.map(|tool| ("down".to_owned(), tool)).collect());
        });
        let names: Vec<String> = (0..MAX_TOOLS).map(|n| format!("files_{n}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let answer = hook(&world)
            .check_response(list(&["files", "down"], &names))
            .await
            .expect("answered");
        assert_eq!(shown(&answer)["_meta"][MISSING_SERVERS], json!(["down"]));
    }

    /// Only the names are lost when they cannot be found out.
    #[tokio::test]
    async fn a_list_is_answered_without_the_names_of_missing_servers_if_need_be() {
        let world = world(|world| {
            world.could_permit.insert("files/read".to_owned());
            world.known = None;
        });
        let answer = hook(&world)
            .check_response(list(&["files", "down"], &["files_read"]))
            .await
            .expect("answered");
        assert_eq!(shown(&answer)["tools"][0]["name"], "files_read");
        assert_eq!(shown(&answer)["_meta"], Value::Null);
    }

    /// A slow lookup costs the caller the names, and not the list.
    #[tokio::test]
    async fn a_list_does_not_wait_for_a_lookup_of_missing_servers_that_hangs() {
        let world = world(|world| {
            world.could_permit.insert("files/read".to_owned());
            world.known_hangs = true;
        });
        let hook = hook(&world);
        let answer = hook.check_response(list(&["files", "down"], &["files_read"]));
        // Well within the time that the example gives this check.
        let answer = tokio::time::timeout(Duration::from_secs(1), answer)
            .await
            .expect("the list does not wait for the names")
            .expect("answered");
        assert_eq!(shown(&answer)["tools"][0]["name"], "files_read");
        assert_eq!(shown(&answer)["_meta"], Value::Null);
    }

    #[tokio::test]
    async fn a_tool_list_that_cannot_be_filtered_is_refused() {
        let world = world(|world| world.policy_fails = true);
        let error = hook(&world)
            .check_response(list(&["files"], &["read"]))
            .await
            .expect_err("failed");
        assert_eq!(error.code(), tonic::Code::Unavailable);
        let refused = world.records.lock().unwrap().clone();
        assert_eq!(refused.len(), 1, "the refused list is recorded");
        assert_eq!(refused[0].point, MCP_LIST_POINT);
        assert_eq!(refused[0].status, 503);
        assert_eq!(refused[0].user.as_deref(), Some(ALICE));
        let world = self::world(|world| world.audit_fails = true);
        assert!(
            hook(&world)
                .check_response(list(&["files"], &["read"]))
                .await
                .is_err()
        );
        let names: Vec<String> = (0..crate::check::policy::MAX_TOOLS)
            .map(|index| format!("unknown_{index}"))
            .collect();
        let mut names: Vec<&str> = names.iter().map(String::as_str).collect();
        names.push("files_read");
        let healthy = self::world(|_| {});
        assert!(
            hook(&healthy)
                .check_response(list(&["files", "docs"], &names))
                .await
                .is_err(),
            "The hook refuses an oversized list before writing decisions for individual tools."
        );
        assert_eq!(*healthy.observed.lock().unwrap(), 1);
        assert_eq!(healthy.records.lock().unwrap().len(), 1);
        let mut anonymous = list(&["files"], &["read"]);
        anonymous.metadata_context = None;
        assert!(hook(&healthy).check_response(anonymous).await.is_err());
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
            let refused = hook(&world).check_response(answer).await.expect("answered");
            assert_eq!(refused.result, Some(wire::refusal(REFUSED)), "{method}");
        }
        let failing = self::world(|world| world.audit_fails = true);
        let mut answer = list(&["files"], &[]);
        answer.method = ANSWER_ONLY[0].to_owned();
        assert!(
            hook(&failing).check_response(answer).await.is_err(),
            "an unrecorded refusal answers with an error"
        );
        let records = world.records.lock().unwrap().clone();
        assert_eq!(records.len(), 3);
        assert!(records.iter().all(|record| !record.allowed
            && record.point == MCP_POINT
            && record.user.as_deref() == Some(ALICE)));
    }
}
