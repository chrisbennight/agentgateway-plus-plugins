//! Loads the Cedar schema and policies, validates them, and answers access questions.
//!
//! Loading is all or nothing: any read, parse, or validation problem is reported with the file,
//! the line and column, and the policy id where known, and the service does not start.
//!
//! # Policies about MCP tools
//!
//! A tool call is about a tool and about the server it belongs to. A policy that names the entity
//! type `McpTool` is asked about the tool; any other policy is asked about the server, as a policy
//! that names only servers expects. The answers are combined as if they came from one policy set:
//! any forbid refuses, and otherwise any permit permits.
//!
//! A policy may name what a call belongs to where a comparison looks at the call itself: a tool's
//! own action is not `Action::"call_tool"`, and a tool is not its server. So comparisons with
//! `Action::"call_tool"` and, in a policy that also names `McpTool`, with a server are changed when
//! the policies load: `==` becomes `in`, `!=` becomes not `in`, `[..].contains(resource)` becomes
//! `resource in [..]`, and `resource is McpServer` becomes `is McpTool`. A policy
//! that compares them in another way, such as `Action::"call_tool" in action`, is named in a warning.
//!
//! So a policy that permits or forbids a server or a tool covers it whether or not the schema
//! declares an action for the tool, and goes on covering it when one is added.
//!
//! # Arguments a tool does not declare
//!
//! An argument that a tool does not declare counts as absent, for lists and calls alike, whether or
//! not the tool itself is declared. `context.input has path` is then false, and each part of a
//! condition that reads `path` without testing for it is guarded by such a test when the policies
//! load, so that the part never makes the policy apply where the argument is absent: in effect
//! `context.input has path && part`, and the opposite under `!` and `unless`. The rest of the
//! condition still counts. An attribute of the resource, which no server or tool has, is treated in
//! the same way. For each tool that has all a policy reads without a test, the policy is asked as
//! written: the added tests only change what it does for the other tools.
//!
//! The parts are found through `&&`, `||`, `!`, `if`, and a comparison with `true` or `false`. An
//! `if` whose test cannot be decided without the argument makes the policy apply only if both
//! branches do. Any other expression is one part, and so is an `if` with others nested deeply in its
//! test; a warning names a policy with one of these that may hide a part about something else.
//!
//! # Whether a tool could be permitted
//!
//! A caller is shown a tool with declared arguments only if some of them could be permitted. That
//! question is asked with every argument the tool declares, which of them are required, and no
//! values. It is decided with a second policy set, in which each part that names one of those
//! arguments is replaced:
//!
//! - in a `permit`, so that the policy applies whenever it could apply for some arguments;
//! - in a `forbid`, so that the policy applies only when it applies for every argument, because
//!   otherwise some arguments may avoid it.
//!
//! An attribute of an entity other than the caller, such as `User::"x".roles`, is unknown to the
//! service unless `x` is the caller, and a call that reads it is refused. So a changed `permit` does
//! not apply where it is read. A changed `forbid` that reads it is skipped, which can only show a
//! tool.
//!
//! So the answer is yes whenever some arguments could be permitted (it may also be yes when the
//! conditions on the arguments can never all hold). It only decides what a caller is shown; every
//! call is decided with its own arguments. Every other tool is listed exactly when a call of it is
//! permitted.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use cedar_policy::{
    Authorizer, Decision as CedarDecision, Effect, EntityTypeName, Policy, PolicyId, PolicySet,
    Request, Schema, ValidationMode, ValidationResult, Validator,
    schema_str_to_json_with_resolved_types,
};
use miette::Diagnostic;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::arguments::OF_AN_ENTITY;
use crate::authzen::{Decision, Evaluation};
use crate::clash::{self, Undecided};
use crate::mapping::{self, ACTIONS, ToolQuestionKind, ToolSchema};

/// The file extension of policy files read from a policy directory.
pub const POLICY_EXTENSION: &str = "cedar";

/// The most policy ids one decision lists; the first ones in sorted order are kept, and the
/// decision says `policies_truncated` when more decided.
pub const MAX_LISTED_POLICIES: usize = 32;

/// The longest policy id, in bytes. With [`MAX_LISTED_POLICIES`] this keeps every decision a few
/// kilobytes, well inside the size callers accept.
pub const MAX_POLICY_ID_BYTES: usize = 256;

/// The stack a thread needs to load policies or decide with them. Cedar works on a condition by
/// recursion: with too little stack for a deeply nested one, loading would stop the process and
/// every decision would fail. Only the part that is used takes memory.
pub const STACK_BYTES: usize = 64 * 1024 * 1024;

/// The decision context member that says a call had arguments no policy could see, because the
/// schema does not declare them. It never names them.
pub const UNEXAMINED_ARGUMENTS: &str = "unexamined_arguments";

/// Whether a directory entry is a policy file: its name ends in `.cedar`. The check works on the
/// raw bytes of the name, so a file named exactly `.cedar`, or one whose name is not valid UTF-8,
/// is still loaded (and then fails loudly if it cannot be read) rather than silently skipped.
fn is_policy_file_name(path: &Path) -> bool {
    let suffix = format!(".{POLICY_EXTENSION}");
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().ends_with(suffix.as_bytes()))
}

/// The contents of one input file.
#[derive(Debug, Clone)]
pub struct SourceFile {
    /// Where the file was read from, as shown in error messages.
    pub path: String,
    /// The file name. Policy files are sorted by it, it is part of the policy version, and it
    /// names policies that have no `@id` annotation.
    pub name: String,
    pub text: String,
}

impl SourceFile {
    fn read(path: &Path) -> Result<Self, LoadError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| LoadError(format!("{}: cannot read: {error}", path.display())))?;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        Ok(Self {
            path: path.display().to_string(),
            name,
            text,
        })
    }
}

/// Why the schema or policies could not be loaded. The message names every problem found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadError(pub String);

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LoadError {}

/// Reads the schema file and the policy file or directory. A directory contributes every entry
/// directly inside it whose name ends in `.cedar`. Each one must be readable: a broken link, a
/// subdirectory, or an unreadable file stops loading rather than being skipped, so the service
/// never starts with only part of the policy set.
pub fn read_sources(
    schema_path: &Path,
    policies_path: &Path,
) -> Result<(SourceFile, Vec<SourceFile>), LoadError> {
    let schema = SourceFile::read(schema_path)?;
    let policy_paths: Vec<PathBuf> = if policies_path.is_dir() {
        let entries = std::fs::read_dir(policies_path).map_err(|error| {
            LoadError(format!(
                "{}: cannot list directory: {error}",
                policies_path.display()
            ))
        })?;
        let mut paths = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|error| {
                    LoadError(format!(
                        "{}: cannot list directory: {error}",
                        policies_path.display()
                    ))
                })?
                .path();
            if is_policy_file_name(&path) {
                paths.push(path);
            }
        }
        paths
    } else {
        vec![policies_path.to_path_buf()]
    };
    let policies = policy_paths
        .iter()
        .map(|path| SourceFile::read(path))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((schema, policies))
}

/// A validated schema and policy set, ready to answer requests.
pub struct PolicyStore {
    schema: ToolSchema,
    /// The policies as loaded, which decide model questions.
    policies: PolicySet,
    /// The policies asked about a tool's server (see the module documentation).
    about_servers: ToolPolicies,
    /// The policies asked about the tool itself.
    about_tools: ToolPolicies,
    version: String,
    authorizer: Authorizer,
    warnings: Vec<String>,
}

impl fmt::Debug for PolicyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PolicyStore")
            .field("version", &self.version)
            .field("policies", &self.policies.policies().count())
            .finish_non_exhaustive()
    }
}

impl PolicyStore {
    /// Reads and validates the schema and policies from disk.
    pub fn load(schema_path: &Path, policies_path: &Path) -> Result<Self, LoadError> {
        let (schema, policies) = read_sources(schema_path, policies_path)?;
        Self::from_sources(schema, policies)
    }

    /// Parses and validates already-read sources.
    pub fn from_sources(
        schema_file: SourceFile,
        policy_files: Vec<SourceFile>,
    ) -> Result<Self, LoadError> {
        let loading = std::thread::Builder::new()
            .name("load policies".to_owned())
            .stack_size(STACK_BYTES)
            .spawn(move || Self::load_sources(schema_file, policy_files))
            .map_err(|error| LoadError(format!("cannot start a thread to load: {error}")))?;
        loading
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    fn load_sources(
        schema_file: SourceFile,
        mut policy_files: Vec<SourceFile>,
    ) -> Result<Self, LoadError> {
        policy_files.sort_by(|a, b| a.name.cmp(&b.name));
        if policy_files.is_empty() {
            return Err(LoadError(
                "no policy files found; a policy directory must contain at least one *.cedar file"
                    .to_owned(),
            ));
        }
        let version = policy_version(&schema_file, &policy_files);
        let mut warnings = Vec::new();

        let (schema, schema_warnings) = Schema::from_cedarschema_str(&schema_file.text)
            .map_err(|error| LoadError(describe(&schema_file, None, &error)))?;
        warnings.extend(schema_warnings.map(|warning| describe(&schema_file, None, &warning)));
        check_schema_vocabulary(&schema, &schema_file)?;
        let (schema_json, _) = schema_str_to_json_with_resolved_types(&schema_file.text)
            .map_err(|error| LoadError(describe(&schema_file, None, &error)))?;
        let as_written = schema;
        let schema = ToolSchema::new(schema_json)
            .map_err(|message| LoadError(format!("{}: {message}", schema_file.path)))?;
        mapping::check_schema_accepts_mapped_entities(&schema).map_err(|message| {
            LoadError(format!(
                "{}: the schema does not accept the entities this service builds from requests: {message}",
                schema_file.path
            ))
        })?;
        // A schema for models alone may declare `McpServer` for a use of its own.
        if let Err(message) = mapping::check_schema_accepts_tools(&schema) {
            let place = &schema_file.path;
            if schema.declares_tools {
                return Err(LoadError(format!(
                    "{place}: the schema does not accept the entities this service builds from \
                     requests: {message}"
                )));
            }
            warnings.push(format!(
                "{place}: the schema does not accept the entities this service builds for MCP \
                 tools, so no tool can be used: {message}"
            ));
        }

        // Each file is parsed on its own so that errors point at the right file. Policies are then
        // renamed to their `@id` annotation, or to "<file name>#<position>", so ids are unique
        // across files and stable when other files change.
        let mut problems = Vec::new();
        let mut policies = PolicySet::new();
        // Which file each policy came from, to name it in validation errors.
        let mut origin: Vec<(PolicyId, usize)> = Vec::new();
        for (file_index, file) in policy_files.iter().enumerate() {
            let parsed: PolicySet = match file.text.parse() {
                Ok(parsed) => parsed,
                Err(error) => {
                    problems.push(describe(file, None, &error));
                    continue;
                }
            };
            if let Some(template) = parsed.templates().next() {
                problems.push(format!(
                    "{}: policy templates are not supported (found template {})",
                    file.path,
                    template.id()
                ));
                continue;
            }
            for (position, policy) in parsed.policies().enumerate() {
                let id = policy
                    .annotation("id")
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{}#{}", file.name, position + 1));
                if id.len() > MAX_POLICY_ID_BYTES {
                    problems.push(format!(
                        "{}: policy {}: the id is longer than {MAX_POLICY_ID_BYTES} bytes",
                        file.path,
                        position + 1
                    ));
                    continue;
                }
                let id = PolicyId::new(id);
                if let Err(error) = policies.add(policy.new_id(id.clone())) {
                    problems.push(format!("{}: policy {id}: {error}", file.path));
                    continue;
                }
                origin.push((id, file_index));
            }
        }
        if !problems.is_empty() {
            return Err(LoadError(problems.join("\n")));
        }

        let file_of = |id: &PolicyId| {
            origin
                .iter()
                .find(|(known, _)| known == id)
                .map(|(_, index)| &policy_files[*index])
        };
        // A policy valid against the schema as written stays valid when the vocabulary for MCP
        // tools is added to it.
        let result = validate(&schema.schema, &policies);
        let fails_as_written = failing(&validate(&as_written, &policies));
        for error in result.validation_errors() {
            let id = error.policy_id();
            if !fails_as_written.contains(id) {
                continue;
            }
            match file_of(id) {
                Some(file) => problems.push(describe(file, Some(id), error)),
                None => problems.push(format!("policy {id}: {error}")),
            }
        }
        let place = |id: &PolicyId| file_of(id).map_or("", |file| file.path.as_str());
        let explained = |about: &[&ToolPolicies]| -> (Vec<String>, Vec<String>) {
            let (mut clashes, mut others) = (Vec::new(), Vec::new());
            for (id, (why, error)) in undecided(&schema, about) {
                let place = place(&id);
                match why {
                    Undecided::Clash(clash) => {
                        clashes.push(format!("{place}: policy {id}: {clash}"));
                    }
                    // Cedar accepts such a policy as written if no declared action is about it. The
                    // schema may be older than the vocabulary for tools, so it still loads.
                    Undecided::Other => others.push(format!(
                        "{place}: policy {id}: it does not fit the MCP tools it is about, so calls \
                         of them may be refused: {error}"
                    )),
                }
            }
            (clashes, others)
        };
        if !problems.is_empty() {
            // Cedar's own report of two types for one argument does not say which tools have them.
            if let Ok((about_servers, about_tools)) = tool_policies(&schema, &policies) {
                problems.extend(explained(&[&about_servers, &about_tools]).0);
                // In the order of the ids, each once.
                for id in fails_as_written.iter().collect::<BTreeSet<_>>() {
                    let calls = [&about_servers.calls, &about_tools.calls];
                    let calls = calls.into_iter().find_map(|calls| calls.policy(id));
                    if let (Some(policy), Some(calls)) = (policies.policy(id), calls)
                        && let Some(advice) = clash::advice(&schema, &as_written, policy, calls)
                    {
                        problems.push(format!("{}: policy {id}: {advice}", place(id)));
                    }
                }
            }
            return Err(LoadError(problems.join("\n")));
        }
        // Warnings come from the schema in which the policy can be asked about every tool, so a
        // policy about a whole server is not reported as one that can never apply.
        let general = validate(&schema.general, &policies);
        let fails_in_general = failing(&general);
        let general = general
            .validation_warnings()
            .filter(|warning| !fails_in_general.contains(warning.policy_id()));
        let other = result
            .validation_warnings()
            .filter(|warning| fails_in_general.contains(warning.policy_id()));
        for warning in general.chain(other) {
            let id = warning.policy_id();
            match file_of(id) {
                Some(file) => warnings.push(describe(file, Some(id), warning)),
                None => warnings.push(format!("policy {id}: {warning}")),
            }
        }

        if schema.call_tool != mapping::CALL_TOOL {
            warnings.push(format!(
                "{}: the action \"{}\" is not about MCP tools, so a policy that names it covers \
                 only its members; the action of calling any MCP tool is \"{}\"",
                schema_file.path,
                mapping::CALL_TOOL,
                schema.call_tool
            ));
        }
        if schema.tool_type != mapping::MCP_TOOL {
            warnings.push(format!(
                "{}: the entity type {} is not for MCP tools, so a policy that names it does not \
                 cover them; the type of MCP tools is {}",
                schema_file.path,
                mapping::MCP_TOOL,
                schema.tool_type
            ));
        }
        let (about_servers, about_tools) = tool_policies(&schema, &policies)?;
        let (clashes, others) = explained(&[&about_servers, &about_tools]);
        if !clashes.is_empty() {
            return Err(LoadError(clashes.join("\n")));
        }
        warnings.extend(others);
        for about in [&about_servers, &about_tools] {
            for policy in about.calls.policies() {
                let id = policy.id();
                let place = place(id);
                let mut warn = |text: &str| warnings.push(format!("{place}: policy {id}: {text}"));
                if about.names_only.contains(id) {
                    warn(&format!(
                        "it compares `action` with Action::\"{}\", or `resource` with a server, in a \
                         way that does not cover a tool with an action of its own, or a server's \
                         tools; write `in`, `==`, or `[...].contains(action)`",
                        schema.call_tool
                    ));
                }
                if about.taken_whole.contains(id) {
                    warn(
                        "an `if`, `&&` or `||` inside a comparison that reads an argument, or an \
                         `if` with others nested in its test, counts as a whole; for MCP tools that \
                         do not declare the argument it never makes the policy apply, even if a part \
                         of it would",
                    );
                } else if policy.effect() == Effect::Forbid
                    && (about.reads_absent.contains(id)
                        || about.loosened.contains(id) && fails_in_general.contains(id))
                {
                    warn(
                        "this forbid reads an argument that some MCP tools do not declare; for \
                         those tools the argument counts as absent",
                    );
                }
            }
        }

        Ok(Self {
            schema,
            policies,
            about_servers,
            about_tools,
            version,
            authorizer: Authorizer::new(),
            warnings,
        })
    }

    /// The version of the loaded schema and policies, returned with every decision.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Ids of the loaded policies.
    pub fn policy_ids(&self) -> impl Iterator<Item = &str> {
        self.policies.policies().map(|policy| policy.id().as_ref())
    }

    /// Validator and schema warnings found while loading. They do not stop startup.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Answers one access question. Anything other than a clean Cedar permit is a denial: a
    /// request that cannot be mapped, a policy that fails to evaluate, or no permitting policy.
    /// Every decision carries the policy version and a reason code.
    pub fn decide(&self, request: Evaluation<'_>) -> Decision {
        let query = match mapping::to_cedar(request, &self.schema) {
            Ok(query) => query,
            // Only the fixed message is returned; Cedar's detail can quote request values.
            Err(error) => {
                let reason = if error.invalid_argument {
                    "invalid_argument"
                } else {
                    "unmappable_request"
                };
                let decision = self.decision(false, reason, Vec::new(), Some(error.message));
                return noting_unexamined(decision, error.unexamined_arguments);
            }
        };
        // When asking whether a tool could be permitted, a policy that was changed can fail where
        // the policy as written would not (a part that was replaced decided first). It is then
        // skipped, as Cedar does, and does not deny the question.
        let could_permit = query
            .tool
            .as_ref()
            .is_some_and(|tool| tool.kind == ToolQuestionKind::CouldPermit);
        let skipped = |id: &PolicyId| {
            could_permit
                && (self.about_servers.loosened.contains(id)
                    || self.about_tools.loosened.contains(id))
        };

        let asked: Vec<(&Request, &PolicySet)> = match &query.tool {
            None => vec![(&query.request, &self.policies)],
            Some(tool) => [
                (&query.request, &self.about_servers),
                (&tool.request, &self.about_tools),
            ]
            .map(|(request, about)| {
                let policies = if could_permit {
                    &about.could_permit
                } else {
                    &about.calls
                };
                (request, policies)
            })
            .into(),
        };

        // Every policy is in one of the sets, so together the answers are those of one set.
        let (mut failed, mut forbids, mut permits) = (Vec::new(), Vec::new(), Vec::new());
        for (request, policies) in asked {
            let response = self
                .authorizer
                .is_authorized(request, policies, &query.entities);
            let diagnostics = response.diagnostics();
            failed.extend(
                diagnostics
                    .errors()
                    .map(|error| match error {
                        cedar_policy::AuthorizationError::PolicyEvaluationError(error) => {
                            error.policy_id()
                        }
                    })
                    .filter(|id| !skipped(id))
                    .map(ToString::to_string),
            );
            match response.decision() {
                CedarDecision::Allow => &mut permits,
                CedarDecision::Deny => &mut forbids,
            }
            .extend(diagnostics.reason().map(ToString::to_string));
        }

        // Cedar skips a policy that fails to evaluate and decides with the rest. That could
        // turn a failing forbid into an allow, so any evaluation error denies the request.
        let decision = if !failed.is_empty() {
            let message = "a policy failed to evaluate".to_owned();
            self.decision(false, "evaluation_error", failed, Some(message))
        } else if !forbids.is_empty() {
            self.decision(false, "forbidden", forbids, None)
        } else if !permits.is_empty() {
            self.decision(true, "permitted", permits, None)
        } else {
            self.decision(false, "no_permitting_policy", Vec::new(), None)
        };
        noting_unexamined(
            decision,
            query.tool.is_some_and(|tool| tool.unexamined_arguments),
        )
    }

    fn decision(
        &self,
        allowed: bool,
        reason: &str,
        mut policies: Vec<String>,
        message: Option<String>,
    ) -> Decision {
        policies.sort();
        policies.dedup();
        // A decision stays small however many policies matched: callers read answers with a
        // size limit, and a permit must not turn into a refusal because many policies agreed.
        let truncated = policies.len() > MAX_LISTED_POLICIES;
        policies.truncate(MAX_LISTED_POLICIES);
        let mut context = Map::new();
        context.insert(
            "policy_version".to_owned(),
            Value::String(self.version.clone()),
        );
        context.insert("reason".to_owned(), Value::String(reason.to_owned()));
        if !policies.is_empty() {
            context.insert(
                "policies".to_owned(),
                Value::Array(policies.into_iter().map(Value::String).collect()),
            );
        }
        if truncated {
            context.insert("policies_truncated".to_owned(), Value::Bool(true));
        }
        if let Some(message) = message {
            context.insert("message".to_owned(), Value::String(message));
        }
        Decision {
            decision: allowed,
            context,
        }
    }
}

/// The decision, saying so if the call had arguments the schema does not declare.
fn noting_unexamined(mut decision: Decision, unexamined: bool) -> Decision {
    if unexamined {
        decision
            .context
            .insert(UNEXAMINED_ARGUMENTS.to_owned(), Value::Bool(true));
    }
    decision
}

/// A SHA-256 digest over the schema and the policy files, sorted by name. Each part is written
/// with its length so that moving text between files changes the version.
pub fn policy_version(schema: &SourceFile, policies: &[SourceFile]) -> String {
    let mut sorted: Vec<&SourceFile> = policies.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut hasher = Sha256::new();
    let mut part = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    };
    part(b"schema");
    part(schema.text.as_bytes());
    for file in sorted {
        part(b"policy");
        part(file.name.as_bytes());
        part(file.text.as_bytes());
    }
    let digest = hasher.finalize();
    let mut version = String::with_capacity(7 + digest.len() * 2);
    version.push_str("sha256:");
    for byte in digest.iter() {
        // Writing to a String cannot fail.
        let _ = write!(version, "{byte:02x}");
    }
    version
}

fn validate(schema: &Schema, policies: &PolicySet) -> ValidationResult {
    Validator::new(schema.clone()).validate(policies, ValidationMode::Strict)
}

/// The policies that did not pass.
fn failing(result: &ValidationResult) -> HashSet<PolicyId> {
    result
        .validation_errors()
        .map(|error| error.policy_id().clone())
        .collect()
}

/// The policies that cannot be decided for some MCP tool, in the order of their ids. They read an
/// argument only where the call has it, so one that a tool lacks is no reason. Each comes with
/// Cedar's error.
fn undecided(
    schema: &ToolSchema,
    about: &[&ToolPolicies],
) -> BTreeMap<PolicyId, (Undecided, String)> {
    let mut found = BTreeMap::new();
    for about in about {
        for error in validate(&schema.asked, &about.calls).validation_errors() {
            let id = error.policy_id();
            if found.contains_key(id) {
                continue;
            }
            let why = about
                .calls
                .policy(id)
                .and_then(|policy| clash::find(schema, policy));
            if let Some(why) = why {
                found.insert(id.clone(), (why, error.to_string()));
            }
        }
    }
    found
}

/// The policies asked about MCP tools, for each kind of question.
#[derive(Default)]
struct ToolPolicies {
    /// Decide a call, and a tool whose action declares no arguments.
    calls: PolicySet,
    /// Decide whether some call of a tool with declared arguments could be permitted.
    could_permit: PolicySet,
    /// The policies among them whose conditions were changed for that question.
    loosened: HashSet<PolicyId>,
    /// The policies that read something without a test although some tool lacks it.
    reads_absent: HashSet<PolicyId>,
    /// The policies that compare `action` or `resource` in a way that does not cover members.
    names_only: HashSet<PolicyId>,
    /// The policies with an expression that counts as a whole only where the call has an argument,
    /// although a part of it may not need the argument.
    taken_whole: HashSet<PolicyId>,
}

/// The policies asked about a tool's server and those asked about the tool itself (see the module
/// documentation).
fn tool_policies(
    schema: &ToolSchema,
    policies: &PolicySet,
) -> Result<(ToolPolicies, ToolPolicies), LoadError> {
    let mut covering = PolicySet::new();
    let mut covered_policies = Vec::new();
    for policy in policies.policies() {
        let id = policy.id();
        let mut json = policy_json(policy)?;
        let names_tools = names_tools(&json, &schema.tool_type);
        let covered = cover_members(&mut json, schema, names_tools);
        Policy::from_json(Some(id.clone()), json.clone())
            .map_err(|error| cannot_derive(id, &error))
            .and_then(|policy| {
                let added = covering.add(policy);
                added.map_err(|error| cannot_derive(id, &error))
            })?;
        covered_policies.push((policy, json, names_tools, covered));
    }
    let as_written = used_as_written(schema, &covering)
        .map_err(|error| LoadError(format!("the schema for MCP tools does not load: {error}")))?;
    let (mut about_servers, mut about_tools) = (ToolPolicies::default(), ToolPolicies::default());
    for (policy, mut json, names_tools, covered) in covered_policies {
        let id = policy.id();
        let add = |set: &mut PolicySet, changed: bool, json: &Value| {
            let policy = if changed {
                Policy::from_json(Some(id.clone()), json.clone())
                    .map_err(|error| cannot_derive(id, &error))?
            } else {
                policy.clone()
            };
            set.add(policy).map_err(|error| cannot_derive(id, &error))
        };
        let about = if names_tools {
            &mut about_tools
        } else {
            &mut about_servers
        };
        if covered.names_only {
            about.names_only.insert(id.clone());
        }
        let mut taken_whole = false;
        let mut changed = covered.changed;
        if let Some(as_written) = as_written.get(id) {
            let written = json["conditions"].clone();
            if limit_policy(&mut json, Bound::AtMost, &mut |part, bound, known| {
                let to_make = |test: &Value| schema.test_before_reading(test);
                where_present(part, bound, known, &to_make, &mut taken_whole)
            }) {
                changed = true;
                about.reads_absent.insert(id.clone());
                if let Some(calls) = as_written {
                    keep_for(calls, &written, &mut json);
                }
            }
        }
        if taken_whole {
            about.taken_whole.insert(id.clone());
        }
        add(&mut about.calls, changed, &json)?;
        let bound = Bound::for_some_arguments(&json);
        let mut loosened = json.clone();
        if limit_policy(&mut loosened, bound, &mut whatever_the_values) {
            // A forbid that fails to evaluate is skipped, which can only show a tool.
            if json["effect"] == "permit" {
                loosened = where_known(json, &mut whatever_the_values);
            }
            json = loosened;
            about.loosened.insert(id.clone());
            changed = true;
        }
        add(&mut about.could_permit, changed, &json)?;
    }
    Ok((about_servers, about_tools))
}

/// For each policy that misses a test for something that some tool may lack, a condition that holds
/// for calls of the tools for which it misses none, if there are any. Cedar's validator decides,
/// so a policy that loads for the tools the schema declares is used as written for all of them.
fn used_as_written(
    schema: &ToolSchema,
    policies: &PolicySet,
) -> Result<HashMap<PolicyId, Option<Value>>, String> {
    let misses = failing(&validate(&schema.asked, policies));
    if misses.is_empty() {
        return Ok(HashMap::new());
    }
    let misses_for_declared = failing(&validate(&schema.asked_about_declared()?, policies));
    let (some, none): (Vec<PolicyId>, Vec<PolicyId>) = misses
        .into_iter()
        .partition(|id| misses_for_declared.contains(id));
    let undeclared = json!({"==": {"left": {"Var": "action"}, "right": {"Value": {"__entity": {
        "type": mapping::ACTION, "id": schema.call_tool,
    }}}}});
    let declared = json!({"!": {"arg": undeclared}});
    let mut found: HashMap<PolicyId, Option<Value>> = none
        .into_iter()
        .map(|id| (id, Some(declared.clone())))
        .collect();
    if some.is_empty() {
        return Ok(found);
    }
    let mut some_policies = PolicySet::new();
    let mut named = HashSet::new();
    for policy in some.iter().filter_map(|id| policies.policy(id)) {
        let json = policy.to_json().map_err(|error| error.to_string())?;
        actions_named(&json, &mut named);
        some_policies
            .add(policy.clone())
            .map_err(|error| error.to_string())?;
    }
    let mut tools: HashMap<PolicyId, Vec<&String>> =
        some.into_iter().map(|id| (id, Vec::new())).collect();
    for tool in schema.asked_one_by_one(&named)? {
        let (name, only) = tool?;
        let misses = failing(&validate(&only, &some_policies));
        for (id, tools) in &mut tools {
            if !misses.contains(id) {
                tools.push(name);
            }
        }
    }
    let tools = tools.into_iter();
    found.extend(tools.map(|(id, tools)| (id, schema.calls_of(&tools))));
    Ok(found)
}

/// Adds the names of the actions that a policy, in Cedar's JSON policy format, names.
fn actions_named(policy: &Value, named: &mut HashSet<String>) {
    if policy["type"] == mapping::ACTION
        && let Some(name) = policy["id"].as_str()
    {
        named.insert(name.to_owned());
    }
    children(policy).for_each(|part| actions_named(part, named));
}

/// Gives a changed policy its conditions as they were `written` for these calls.
fn keep_for(calls: &Value, written: &Value, policy: &mut Value) {
    let conditions = policy["conditions"].as_array_mut().into_iter().flatten();
    for (condition, written) in conditions.zip(written.as_array().into_iter().flatten()) {
        if condition["body"] != written["body"] {
            let changed = condition["body"].take();
            condition["body"] = json!({"if-then-else": {
                "if": calls, "then": written["body"], "else": changed,
            }});
        }
    }
}

fn cannot_derive(id: &PolicyId, what: &dyn fmt::Display) -> LoadError {
    LoadError(format!(
        "policy {id}: cannot derive the policies that decide about MCP tools: {what}"
    ))
}

fn policy_json(policy: &Policy) -> Result<Value, LoadError> {
    let json = policy
        .to_json()
        .map_err(|error| cannot_derive(policy.id(), &error))?;
    if json["conditions"].is_array() {
        Ok(json)
    } else {
        let what = "its JSON form has no conditions list";
        Err(cannot_derive(policy.id(), &what))
    }
}

/// Whether a policy, in Cedar's JSON policy format, names the entity type of tools.
fn names_tools(policy: &Value, tool_type: &str) -> bool {
    match policy {
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            (matches!(key.as_str(), "type" | "entity_type") && value.as_str() == Some(tool_type))
                || names_tools(value, tool_type)
        }),
        Value::Array(items) => items.iter().any(|item| names_tools(item, tool_type)),
        _ => false,
    }
}

/// What [`cover_members`] did with a policy.
#[derive(Default)]
struct Covered {
    changed: bool,
    /// Some comparison still covers only what it names.
    names_only: bool,
}

/// Makes a policy's comparisons with `Action::"call_tool"` (by the name the schema gives it) and,
/// with `servers`, with a server cover what belongs to them (see the module documentation).
fn cover_members(policy: &mut Value, schema: &ToolSchema, servers: bool) -> Covered {
    let covers = |variable: &str, entity: &Value| match variable {
        "action" => *entity == json!({"type": mapping::ACTION, "id": schema.call_tool}),
        "resource" => servers && entity["type"] == mapping::MCP_SERVER,
        _ => false,
    };
    let mut covered = Covered::default();
    if servers && policy["resource"]["entity_type"] == mapping::MCP_SERVER {
        policy["resource"]["entity_type"] = json!(schema.tool_type);
        covered.changed = true;
    }
    for variable in ["action", "resource"] {
        let scope = &mut policy[variable];
        if scope["op"] == "==" && covers(variable, &scope["entity"]) {
            scope["op"] = json!("in");
            covered.changed = true;
        }
    }
    let tool_type = servers.then_some(schema.tool_type.as_str());
    cover_in(&mut policy["conditions"], tool_type, &covers, &mut covered);
    covered
}

/// Changes each comparison of `action` or `resource` with an entity that covers more: `==` becomes
/// `in`, `!=` becomes not `in`, `[..].contains(resource)` becomes `resource in [..]` for the
/// entities in the list that cover more, and `resource is McpServer` becomes `resource is McpTool`.
fn cover_in(
    expression: &mut Value,
    tool_type: Option<&str>,
    covers: &dyn Fn(&str, &Value) -> bool,
    covered: &mut Covered,
) {
    match expression {
        Value::Array(items) => {
            for item in items {
                cover_in(item, tool_type, covers, covered);
            }
        }
        Value::Object(fields) => {
            for value in fields.values_mut() {
                cover_in(value, tool_type, covers, covered);
            }
        }
        _ => return,
    }
    if let Some(simpler) = without_variables_in_lists(expression) {
        *expression = simpler;
        covered.changed = true;
        cover_in(expression, tool_type, covers, covered);
        return;
    }
    if let Some(tool_type) = tool_type
        && let Some(is) = expression.get_mut("is")
        && is["left"]["Var"] == "resource"
        && is["entity_type"] == mapping::MCP_SERVER
    {
        is["entity_type"] = json!(tool_type);
        covered.changed = true;
        return;
    }
    let covers = |variable: &Value, entity: &Value| {
        let variable = variable["Var"].as_str();
        variable.is_some_and(|variable| covers(variable, &entity["Value"]["__entity"]))
    };
    let replacement = if let Some(sides) = expression.get("==") {
        within(sides, &covers)
    } else if let Some(sides) = expression.get("!=") {
        within(sides, &covers).map(|within| json!({"!": {"arg": within}}))
    } else if let Some(sides) = expression.get("contains") {
        let variable = &sides["right"];
        let list = sides["left"]["Set"].as_array();
        let (cover_more, others): (Vec<&Value>, Vec<&Value>) = list
            .into_iter()
            .flatten()
            .partition(|entity| covers(variable, entity));
        let within = json!({"in": {"left": variable, "right": {"Set": cover_more}}});
        match (cover_more.is_empty(), others.is_empty()) {
            (true, _) => None,
            (false, true) => Some(within),
            (false, false) => {
                let listed = json!({"contains": {"left": {"Set": others}, "right": variable}});
                Some(json!({"||": {"left": listed, "right": within}}))
            }
        }
    } else {
        None
    };
    if let Some(replacement) = replacement {
        *expression = replacement;
        covered.changed = true;
        return;
    }
    // `action in Action::"call_tool"` covers the members by itself; the reverse does not.
    for (operator, either_way) in [
        ("==", true),
        ("!=", true),
        ("contains", true),
        ("containsAll", true),
        ("containsAny", true),
        ("in", false),
    ] {
        let Some(sides) = expression.get(operator) else {
            continue;
        };
        covered.names_only |= names_member(&sides["right"], &sides["left"], &covers)
            || either_way && names_member(&sides["left"], &sides["right"], &covers);
    }
}

/// A comparison of two lists, or of a list with an entity, in which `action` or `resource` is a
/// member of a list, in terms of comparisons of that variable: `[action].contains(x)` is
/// `action == x`, and `[action].containsAny([x, y])` is `[x, y].contains(action)`. The members it
/// stands beside are compared as before. That uses `x` twice, so nothing is done if `x` is
/// more than a name: within one another, such comparisons would double the policy each time.
fn without_variables_in_lists(expression: &Value) -> Option<Value> {
    let is_variable =
        |member: &Value| matches!(member["Var"].as_str(), Some("action" | "resource"));
    let is_name = |value: &Value| value.get("Var").or(value.get("Value")).is_some();
    let are_names = |list: &Value| {
        let members = list["Set"].as_array();
        members.is_some_and(|members| members.iter().all(is_name))
    };
    let either = |left: Value, right: Value| json!({"||": {"left": left, "right": right}});
    // The first variable in a list, and the list without it.
    let taken = |list: &Value| {
        let members = list["Set"].as_array()?;
        let variable = members.iter().find(|member| is_variable(member))?;
        let others: Vec<&Value> = members
            .iter()
            .filter(|member| *member != variable)
            .collect();
        Some((
            variable.clone(),
            (!others.is_empty()).then(|| json!({"Set": others})),
        ))
    };
    if let Some(sides) = expression.get("contains") {
        let (list, item) = (&sides["left"], &sides["right"]);
        let (variable, others) = taken(list)?;
        let same = json!({"==": {"left": variable, "right": item}});
        return match others {
            Some(others) if is_name(item) => Some(either(
                same,
                json!({"contains": {"left": others, "right": item}}),
            )),
            Some(_) => None,
            None => Some(same),
        };
    }
    if let Some(sides) = expression.get("containsAny") {
        let (left, right) = (&sides["left"], &sides["right"]);
        let ((variable, others), other_list) = match (taken(left), taken(right)) {
            (Some(found), _) if right["Set"].is_array() => (found, right),
            (_, Some(found)) if left["Set"].is_array() => (found, left),
            _ => return None,
        };
        let contained = json!({"contains": {"left": other_list, "right": variable}});
        return match others {
            Some(others) if are_names(other_list) => Some(either(
                contained,
                json!({"containsAny": {"left": others, "right": other_list}}),
            )),
            Some(_) => None,
            None => Some(contained),
        };
    }
    let sides = expression.get("containsAll")?;
    let [item] = sides["right"]["Set"].as_array()?.as_slice() else {
        return None;
    };
    let variables = sides["left"]["Set"].as_array()?.iter().any(is_variable) || is_variable(item);
    variables.then(|| json!({"contains": {"left": sides["left"], "right": item}}))
}

/// `==` with an entity that covers more, as `in`.
fn within(sides: &Value, covers: &dyn Fn(&Value, &Value) -> bool) -> Option<Value> {
    [("left", "right"), ("right", "left")]
        .into_iter()
        .find(|(variable, entity)| covers(&sides[variable], &sides[entity]))
        .map(|(variable, entity)| json!({"in": {"left": sides[variable], "right": sides[entity]}}))
}

/// Whether `one` can be a variable for which an entity that `other` can be covers more.
fn names_member(one: &Value, other: &Value, covers: &dyn Fn(&Value, &Value) -> bool) -> bool {
    let (mut variables, mut entities) = (Vec::new(), Vec::new());
    values_of(one, &mut variables);
    values_of(other, &mut entities);
    variables
        .iter()
        .any(|variable| entities.iter().any(|entity| covers(variable, entity)))
}

/// The expressions one side of a comparison is made of: itself, the members of a set, and the
/// branches of an `if`.
fn values_of<'a>(side: &'a Value, values: &mut Vec<&'a Value>) {
    if let Some(members) = side["Set"].as_array() {
        members.iter().for_each(|member| values_of(member, values));
    } else if let Some(choice) = side.get("if-then-else") {
        values_of(&choice["then"], values);
        values_of(&choice["else"], values);
    } else {
        values.push(side);
    }
}

/// How the result of a changed condition compares with the condition as written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bound {
    /// True whenever the original could be true.
    AtLeast,
    /// True only when the original must be true.
    AtMost,
}

impl Bound {
    /// For a policy, in Cedar's JSON format, that is to say whether some arguments could be
    /// permitted.
    fn for_some_arguments(policy: &Value) -> Self {
        if policy["effect"] == "permit" {
            Self::AtLeast
        } else {
            Self::AtMost
        }
    }

    fn opposite(self) -> Self {
        match self {
            Self::AtLeast => Self::AtMost,
            Self::AtMost => Self::AtLeast,
        }
    }
}

/// What a part of a condition whose own `&&`, `||`, `!` or `if` are not followed becomes, so that it is true
/// at least or at most as often; nothing when it can stay. The last argument has the `has` tests
/// known to hold wherever the part is evaluated.
type Limit<'a> = dyn FnMut(&Value, Bound, &[Value]) -> Option<Value> + 'a;

/// Changes a policy's conditions so that the policy applies at least or at most as often. Returns
/// whether anything changed.
fn limit_policy(policy: &mut Value, bound: Bound, part: &mut Limit) -> bool {
    let mut changed = false;
    for condition in policy["conditions"].as_array_mut().into_iter().flatten() {
        let bound = if condition["kind"] == "unless" {
            bound.opposite()
        } else {
            bound
        };
        changed |= limit(&mut condition["body"], bound, part, &mut Vec::new());
    }
    changed
}

/// Changes a true-or-false expression, in Cedar's JSON policy format, so that it is true at least
/// or at most as often. The result grows in step with the expression.
fn limit(expression: &mut Value, bound: Bound, part: &mut Limit, known: &mut Vec<Value>) -> bool {
    for operator in ["&&", "||"] {
        if let Some(sides) = expression.get_mut(operator) {
            let left = limit(&mut sides["left"], bound, part, known);
            let before = known.len();
            if operator == "&&" {
                tests_seen(&sides["left"], known);
            }
            let right = limit(&mut sides["right"], bound, part, known);
            known.truncate(before);
            return left | right;
        }
    }
    if let Some(not) = expression.get_mut("!") {
        return limit(&mut not["arg"], bound.opposite(), part, known);
    }
    // `x == true` is `x`.
    for (operator, same) in [("==", true), ("!=", false)] {
        let Some(sides) = expression.get(operator) else {
            continue;
        };
        for (one, other) in [("left", "right"), ("right", "left")] {
            if let Some(literal) = sides[one]["Value"].as_bool() {
                let mut simple = sides[other].clone();
                if literal != same {
                    simple = json!({"!": {"arg": simple}});
                }
                let changed = limit(&mut simple, bound, part, known);
                if changed {
                    *expression = simple;
                }
                return changed;
            }
        }
    }
    if let Some(changed) = limit_choice(expression, bound, part, known) {
        return changed;
    }
    let limited = part(expression, bound, known);
    let changed = limited.is_some();
    if let Some(limited) = limited {
        *expression = limited;
    }
    changed
}

/// The most `if`s followed one within the test of the other. The test of an `if` is used twice, so
/// each further one would double the policy; one in a branch is used once and needs no limit.
const MAX_IFS_IN_TESTS: usize = 2;

/// Changes an `if` as [`limit`] does. Where its test may go either way, the result is true at most
/// where both branches are, or at least where one of them is; where the test is certain, it is the
/// branch that applies. Returns nothing, and changes nothing, for any other expression and for an
/// `if` that is to count as one part.
fn limit_choice(
    expression: &mut Value,
    bound: Bound,
    part: &mut Limit,
    known: &mut Vec<Value>,
) -> Option<bool> {
    let choice = expression.get_mut("if-then-else")?;
    let mut possible = choice["if"].clone();
    let open = limit(&mut possible, Bound::AtLeast, part, known);
    if open && ifs_in_tests(&choice["if"]) >= MAX_IFS_IN_TESTS {
        return None;
    }
    let mut certain = choice["if"].clone();
    if open {
        limit(&mut certain, Bound::AtMost, part, known);
    }
    let before = known.len();
    // Of the changed test: a `has` test in it that needed one of its own does not hold wherever the
    // branch is evaluated.
    tests_seen(&possible, known);
    let then = limit(&mut choice["then"], bound, part, known);
    known.truncate(before);
    let otherwise = limit(&mut choice["else"], bound, part, known);
    if !open {
        return Some(then | otherwise);
    }
    let (then, otherwise) = (choice["then"].take(), choice["else"].take());
    *expression = match bound {
        // An `if`, so that Cedar's validator sees that the test guards the branch.
        Bound::AtMost => json!({"&&": {
            "left": {"if-then-else": {"if": possible, "then": then, "else": {"Value": true}}},
            "right": {"||": {"left": certain, "right": otherwise}},
        }}),
        Bound::AtLeast => json!({"||": {
            "left": {"&&": {"left": possible, "right": then}},
            "right": {"&&": {"left": {"!": {"arg": certain}}, "right": otherwise}},
        }}),
    };
    Some(true)
}

/// How many `if`s an expression has, each within the test of the one before.
fn ifs_in_tests(expression: &Value) -> usize {
    let nested = |choice: &Value| {
        let branches = ifs_in_tests(&choice["then"]).max(ifs_in_tests(&choice["else"]));
        branches.max(1 + ifs_in_tests(&choice["if"]))
    };
    expression.get("if-then-else").map_or_else(
        || children(expression).map(ifs_in_tests).max().unwrap_or(0),
        nested,
    )
}

/// Adds the `has` tests that Cedar's validator sees to hold where `expression` is true. It does not
/// see all of them (compare [`tests_held`]), but between parts a test too many changes nothing.
fn tests_seen(expression: &Value, known: &mut Vec<Value>) {
    if let Some(sides) = expression.get("&&") {
        tests_seen(&sides["left"], known);
        tests_seen(&sides["right"], known);
    } else if expression.get("has").is_some() {
        known.push(expression.clone());
    }
}

/// Adds the `has` tests that hold wherever `expression` turned out to be `value`.
fn tests_held(expression: &Value, value: bool, known: &mut Vec<Value>) {
    if let Some(not) = expression.get("!") {
        tests_held(&not["arg"], !value, known);
    } else if let Some(sides) = expression.get(if value { "&&" } else { "||" }) {
        tests_held(&sides["left"], value, known);
        tests_held(&sides["right"], value, known);
    } else if value && expression.get("has").is_some() {
        known.push(expression.clone());
    }
}

/// The most tests within one part that are decided before it. Each one doubles the part.
const MAX_TESTS_DECIDED: usize = 2;

/// A part that reads an argument, or an attribute of the resource, counts only where the call has
/// it. `to_make` gives the test to make for each, if any. Sets `taken_whole` if some of the part may
/// not need the argument.
///
/// In `(if input has a then input.a.b else 0) < 5` the read of `a.b` needs `a`, but the part does
/// not: it tests for `a` itself. Such a test is decided first, and the part is then taken as it is
/// with `a` and as it is without. A test guards a read of something else in the same way, but
/// comes second: taking the part as a whole there only leaves out what it is without `a`.
fn where_present(
    part: &Value,
    bound: Bound,
    known: &[Value],
    to_make: &dyn Fn(&Value) -> Option<Value>,
    taken_whole: &mut bool,
) -> Option<Value> {
    let counted = where_decided(part, bound, known, &[], 0, to_make)?;
    *taken_whole |= any_part(part, &|part| {
        ["&&", "||", "if-then-else"]
            .iter()
            .any(|operator| part.get(operator).is_some())
    });
    Some(counted)
}

/// [`where_present`] where the tests `absent` were decided not to hold. Returns nothing if the part
/// can stay as it is.
fn where_decided(
    part: &Value,
    bound: Bound,
    known: &[Value],
    absent: &[Value],
    decisions: usize,
    to_make: &dyn Fn(&Value) -> Option<Value>,
) -> Option<Value> {
    let mut needed = Needed {
        outside: known,
        absent,
        to_make,
        tests: Vec::new(),
        made_of_a_read: None,
        made_before_a_read: None,
    };
    needed.find(part, &mut known.to_vec());
    if needed.tests.iter().any(|test| absent.contains(test)) {
        return Some(json!({"Value": bound == Bound::AtLeast}));
    }
    if let Some((before, test)) = needed.made_of_a_read.or(needed.made_before_a_read)
        && decisions < MAX_TESTS_DECIDED
    {
        let known = [known, &before[..]].concat();
        let side = |known: &[Value], absent: &[Value]| {
            where_decided(part, bound, known, absent, decisions + 1, to_make)
                .unwrap_or_else(|| part.clone())
        };
        let with = side(&[&known[..], std::slice::from_ref(&test)].concat(), absent);
        let without = side(&known, &[absent, std::slice::from_ref(&test)].concat());
        let decided = json!({"if-then-else": {"if": test, "then": with, "else": without}});
        return Some(guarded(before, &decided, bound, to_make));
    }
    // So that Cedar's validator, too, sees that what such a test guards is never read.
    let mut part = part.clone();
    for test in absent {
        replace(&mut part, test, &json!({"Value": false}));
    }
    let stays = needed.tests.is_empty() && absent.is_empty();
    (!stays).then(|| guarded(needed.tests, &part, bound, to_make))
}

/// A part that counts only where all of these tests hold.
fn guarded(
    tests: Vec<Value>,
    part: &Value,
    bound: Bound,
    to_make: &dyn Fn(&Value) -> Option<Value>,
) -> Value {
    let Some(present) = all(tests.iter().filter_map(to_make).collect()) else {
        return part.clone();
    };
    // The tests are repeated so that Cedar's validator, too, sees that they guard the part.
    let counts = json!({"&&": {"left": present, "right": part}});
    match bound {
        Bound::AtMost => counts,
        Bound::AtLeast => json!({"||": {"left": {"!": {"arg": present}}, "right": counts}}),
    }
}

/// The `has` tests to make before an expression because it reads something from the arguments or the
/// resource without testing for it.
struct Needed<'a> {
    /// Tests that hold already where these are made.
    outside: &'a [Value],
    /// Tests that do not hold, so what the expression reads after one of them is never read.
    absent: &'a [Value],
    to_make: &'a dyn Fn(&Value) -> Option<Value>,
    /// Outermost first.
    tests: Vec<Value>,
    /// The first test that the expression makes itself before it reads something further in without
    /// a test, and the tests to make before that one.
    made_of_a_read: Option<(Vec<Value>, Value)>,
    /// The same before it reads something else without a test.
    made_before_a_read: Option<(Vec<Value>, Value)>,
}

impl Needed<'_> {
    /// Adds those of `expression`. `known` hold where it is evaluated.
    fn find(&mut self, expression: &Value, known: &mut Vec<Value>) {
        if self.absent.iter().any(|test| known.contains(test)) {
            return;
        }
        for (operator, when_left) in [("&&", true), ("||", false)] {
            if let Some(sides) = expression.get(operator) {
                self.find(&sides["left"], known);
                let before = known.len();
                tests_held(&sides["left"], when_left, known);
                self.find(&sides["right"], known);
                known.truncate(before);
                return;
            }
        }
        if let Some(choice) = expression.get("if-then-else") {
            self.find(&choice["if"], known);
            for (branch, when_test) in [("then", true), ("else", false)] {
                let before = known.len();
                tests_held(&choice["if"], when_test, known);
                self.find(&choice[branch], known);
                known.truncate(before);
            }
            return;
        }
        let counts = |test: &Value| !self.outside.contains(test) && (self.to_make)(test).is_some();
        let mut path = path_tests(expression, ".");
        path.retain(counts);
        if let Some(last) = path.iter().rposition(|test| !known.contains(test)) {
            // This is read only where the tests made on the way here hold. A test for a field reads
            // the record it is in, so it needs the tests before it too.
            if let Some(made) = path[..last].iter().position(|test| known.contains(test)) {
                let made = || (path[..made].to_vec(), path[made].clone());
                self.made_of_a_read.get_or_insert_with(made);
            } else if let Some(made) = known.iter().find(|test| counts(test)) {
                let mut before = path_tests(made, "has");
                before.retain(|test| test != made && counts(test));
                self.made_before_a_read
                    .get_or_insert_with(|| (before, made.clone()));
            }
            // Not those after it: they hold here because the expression makes them itself.
            path.truncate(last + 1);
            for test in path {
                if !self.tests.contains(&test) {
                    self.tests.push(test);
                }
            }
        }
        for child in children(expression) {
            self.find(child, known);
        }
    }
}

/// The `has` tests for every step of a path from the context or the resource, such as
/// `context.input.a.b`, whose last step is a read (`.`) or a test (`has`); none for anything else.
/// The context always has `input`.
fn path_tests(expression: &Value, last: &str) -> Vec<Value> {
    let mut tests = Vec::new();
    let mut step = expression.get(last);
    while let Some(access) = step {
        let root = access["left"]["Var"].as_str();
        if root != Some("context") || access["attr"] != mapping::INPUT {
            tests.push(json!({"has": access}));
        }
        if matches!(root, Some("context" | "resource")) {
            tests.reverse();
            return tests;
        }
        step = access["left"].get(".");
    }
    Vec::new()
}

/// A part that depends on the arguments is certain only for a tool for which none of those it names
/// can differ between calls. The question's context has every argument the tool declares.
fn whatever_the_values(part: &Value, bound: Bound, _known: &[Value]) -> Option<Value> {
    if bound == Bound::AtMost
        && let Some(always) = test_of_every_call(part)
    {
        return Some(always);
    }
    let (mut named, mut all_of_them) = (Vec::new(), false);
    arguments_named(part, &mut named, &mut all_of_them);
    let any = named
        .into_iter()
        .reduce(|left, right| json!({"||": {"left": left, "right": right}}));
    match (any, bound) {
        _ if all_of_them => Some(json!({"Value": bound == Bound::AtLeast})),
        (None, _) => None,
        (Some(any), Bound::AtLeast) => Some(json!({"||": {"left": any, "right": part}})),
        (Some(any), Bound::AtMost) => {
            Some(json!({"&&": {"left": {"!": {"arg": any}}, "right": part}}))
        }
    }
}

/// Changes a `permit` as [`limit_policy`] does, and so that it does not apply where a call would fail
/// to evaluate it, because it reads an attribute of an entity the service does not know, such as
/// `User::"x".roles` for another caller. Only a part that is evaluated counts, as in a call.
fn where_known(mut permit: Value, part: &mut Limit) -> Value {
    let guard = |part: Value, reads: Vec<Value>, bound: Bound| match (all(reads), bound) {
        (None, _) => part,
        (Some(known), Bound::AtLeast) => json!({"&&": {"left": known, "right": part}}),
        (Some(known), Bound::AtMost) => {
            json!({"||": {"left": {"!": {"arg": known}}, "right": part}})
        }
    };
    let reads_of = |part: &Value| {
        let mut reads = Vec::new();
        entities_read(part, &mut reads);
        reads
    };
    // What a condition reads in any case comes first, whatever the rest of it is.
    let conditions = permit["conditions"].as_array().into_iter().flatten();
    let always: Vec<Vec<Value>> = conditions
        .map(|condition| reads_of(&condition["body"]))
        .collect();
    limit_policy(
        &mut permit,
        Bound::AtLeast,
        &mut |expression, bound, known| {
            let reads = reads_of(expression);
            let limited = part(expression, bound, known);
            if reads.is_empty() {
                return limited;
            }
            let limited = limited.unwrap_or_else(|| expression.clone());
            Some(guard(limited, reads, bound))
        },
    );
    let conditions = permit["conditions"].as_array_mut().into_iter().flatten();
    for (condition, reads) in conditions.zip(always) {
        let bound = if condition["kind"] == "unless" {
            Bound::AtMost
        } else {
            Bound::AtLeast
        };
        condition["body"] = guard(condition["body"].take(), reads, bound);
    }
    permit
}

/// Adds a `has` test for each attribute of an entity other than the caller that `expression` reads
/// whenever it is evaluated. The test does not hold for an entity the service does not know.
fn entities_read(expression: &Value, tests: &mut Vec<Value>) {
    for operator in ["&&", "||"] {
        if let Some(sides) = expression.get(operator) {
            return entities_read(&sides["left"], tests);
        }
    }
    if let Some(choice) = expression.get("if-then-else") {
        entities_read(&choice["if"], tests);
        // And what both branches read.
        let (mut then, mut otherwise) = (Vec::new(), Vec::new());
        entities_read(&choice["then"], &mut then);
        entities_read(&choice["else"], &mut otherwise);
        then.retain(|test| otherwise.contains(test) && !tests.contains(test));
        tests.append(&mut then);
        return;
    }
    if let Some(access) = expression.get(".") {
        entities_read(&access["left"], tests);
        let (mut path, mut step) = (vec![json!({"has": access})], &access["left"]);
        while let Some(access) = step.get(".") {
            path.push(json!({"has": access}));
            step = &access["left"];
        }
        // Which entity the arguments select is known only in a call.
        if any_part(step, &|part| part["Var"] == "context") {
            return;
        }
        // The service knows the caller.
        if step["Var"] == "principal" {
            path.pop();
        }
        if step.get("Var").is_none() || step["Var"] == "principal" {
            for test in path.into_iter().rev() {
                if !tests.contains(&test) {
                    tests.push(test);
                }
            }
        }
        return;
    }
    for child in children(expression) {
        entities_read(child, tests);
    }
}

/// For each argument an expression reads or tests for, a test that this can differ between calls of
/// the tool: that the tool declares it, at any depth, and for a `has` test does not require it. Sets
/// `all_of_them` if the expression looks at the arguments as a whole.
fn arguments_named(expression: &Value, named: &mut Vec<Value>, all_of_them: &mut bool) {
    for last in [".", "has"] {
        let Some(access) = expression.get(last) else {
            continue;
        };
        let context = json!({"Var": "context"});
        if access["left"] == context && last == "has" {
            return;
        }
        let tests = path_tests(expression, last);
        if any_part(access, &|part| *part == context) && !tests.is_empty() {
            let mut steps = tests.into_iter().rev();
            let Some(last_step) = steps.next() else {
                return;
            };
            let (mut within, mut test) = (last_step["has"]["left"].clone(), last_step);
            for step in steps {
                // What an entity has depends on the call, so the steps after one count as there.
                let of_an_entity = json!({"has": {"left": within, "attr": OF_AN_ENTITY}});
                within = step["has"]["left"].clone();
                let rest = json!({"||": {"left": of_an_entity, "right": test}});
                test = json!({"&&": {"left": step, "right": rest}});
            }
            // The arguments as a whole can be an entity too.
            let of_an_entity = json!({"has": {"left": within, "attr": OF_AN_ENTITY}});
            test = json!({"||": {"left": of_an_entity, "right": test}});
            if let Some(always) = test_of_every_call(expression) {
                test = json!({"&&": {"left": test, "right": {"!": {"arg": always}}}});
            }
            if !named.contains(&test) {
                named.push(test);
            }
            return;
        }
    }
    *all_of_them |= expression["Var"] == "context";
    for child in children(expression) {
        arguments_named(child, named, all_of_them);
    }
}

/// The expressions joined with `&&`, if there are any.
fn all(expressions: Vec<Value>) -> Option<Value> {
    expressions
        .into_iter()
        .reduce(|left, right| json!({"&&": {"left": left, "right": right}}))
}

/// For a `has` test on the arguments, the test that holds if it does for every call of the tool: the
/// same one on the required arguments.
fn test_of_every_call(test: &Value) -> Option<Value> {
    test.get("has")?;
    let context = json!({"Var": "context"});
    let input = json!({"left": context, "attr": mapping::INPUT});
    let mut always = all(path_tests(test, "has"))?;
    if !any_part(&always, &|part| *part == input) {
        return None;
    }
    let required = json!({"left": context, "attr": mapping::REQUIRED_INPUT});
    replace(&mut always, &input, &required);
    Some(always)
}

fn replace(expression: &mut Value, old: &Value, new: &Value) {
    if expression == old {
        *expression = new.clone();
        return;
    }
    match expression {
        Value::Array(items) => items.iter_mut().for_each(|item| replace(item, old, new)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|field| replace(field, old, new)),
        _ => {}
    }
}

fn any_part(expression: &Value, is: &dyn Fn(&Value) -> bool) -> bool {
    is(expression) || children(expression).any(|child| any_part(child, is))
}

fn children(expression: &Value) -> Box<dyn Iterator<Item = &Value> + '_> {
    match expression {
        Value::Array(items) => Box::new(items.iter()),
        Value::Object(fields) => Box::new(fields.values()),
        _ => Box::new(std::iter::empty()),
    }
}

/// Refuses a schema that does not declare the entity types and actions the mapping produces, so
/// a typo in the schema stops startup instead of denying every request.
fn check_schema_vocabulary(schema: &Schema, file: &SourceFile) -> Result<(), LoadError> {
    let declared: Vec<String> = schema.entity_types().map(ToString::to_string).collect();
    let mut missing: Vec<String> = [
        mapping::USER,
        mapping::TEAM,
        mapping::ORGANIZATION,
        mapping::MODEL,
    ]
    .into_iter()
    .filter(|name| !declared.iter().any(|declared| declared == name))
    .map(|name| format!("entity type {name}"))
    .collect();
    if missing.is_empty() {
        let user: EntityTypeName = mapping::USER.parse().map_err(|error| {
            LoadError(format!("internal error: invalid type name User: {error}"))
        })?;
        let model: EntityTypeName = mapping::MODEL.parse().map_err(|error| {
            LoadError(format!("internal error: invalid type name Model: {error}"))
        })?;
        let applicable: Vec<String> = schema
            .actions_for_principal_and_resource(&user, &model)
            .map(|action| action.id().unescaped().to_owned())
            .collect();
        missing.extend(
            ACTIONS
                .iter()
                .filter(|action| !applicable.iter().any(|known| known == *action))
                .map(|action| {
                    format!("action {action:?} applying to principal User and resource Model")
                }),
        );
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(LoadError(format!(
            "{}: the schema does not declare: {}",
            file.path,
            missing.join(", ")
        )))
    }
}

/// Formats a Cedar diagnostic as "path:line:column: policy id: message (help)", followed by any
/// related diagnostics on their own lines.
fn describe(file: &SourceFile, policy: Option<&PolicyId>, diagnostic: &dyn Diagnostic) -> String {
    let mut lines = vec![describe_one(file, policy, diagnostic)];
    if let Some(related) = diagnostic.related() {
        lines.extend(related.map(|related| describe_one(file, policy, related)));
    }
    lines.join("\n")
}

fn describe_one(
    file: &SourceFile,
    policy: Option<&PolicyId>,
    diagnostic: &dyn Diagnostic,
) -> String {
    let mut text = file.path.clone();
    if let Some(offset) = diagnostic
        .labels()
        .and_then(|mut labels| labels.next())
        .map(|label| label.offset())
    {
        let (line, column) = line_and_column(&file.text, offset);
        let _ = write!(text, ":{line}:{column}");
    }
    if let Some(policy) = policy {
        let _ = write!(text, ": policy {policy}");
    }
    let _ = write!(text, ": {diagnostic}");
    if let Some(help) = diagnostic.help() {
        let _ = write!(text, " ({help})");
    }
    text
}

/// Converts a byte offset into a 1-based line and column.
fn line_and_column(text: &str, offset: usize) -> (usize, usize) {
    let before = text.get(..offset.min(text.len())).unwrap_or(text);
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map_or(0, |s| s.chars().count()) + 1;
    (line, column)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SCHEMA: &str = include_str!("../tests/fixtures/schema.cedarschema");
    const GENERAL: &str = include_str!("../tests/fixtures/policies/general.cedar");
    const EXPENSIVE: &str = include_str!("../tests/fixtures/policies/expensive.cedar");
    const KSERVE: &str = include_str!("../tests/fixtures/policies/kserve.cedar");

    fn file(name: &str, text: &str) -> SourceFile {
        SourceFile {
            path: format!("policies/{name}"),
            name: name.to_owned(),
            text: text.to_owned(),
        }
    }

    fn schema_file() -> SourceFile {
        SourceFile {
            path: "schema.cedarschema".to_owned(),
            name: "schema.cedarschema".to_owned(),
            text: SCHEMA.to_owned(),
        }
    }

    fn fixture_files() -> Vec<SourceFile> {
        vec![
            file("general.cedar", GENERAL),
            file("expensive.cedar", EXPENSIVE),
            file("kserve.cedar", KSERVE),
        ]
    }

    fn store() -> PolicyStore {
        PolicyStore::from_sources(schema_file(), fixture_files()).expect("fixtures load")
    }

    fn ask(
        store: &PolicyStore,
        team: &str,
        roles: &[&str],
        action: &str,
        model: &str,
        group: &str,
        server: Option<&str>,
    ) -> Decision {
        let mut resource = json!({"type": "model", "id": model, "properties": {"group": group}});
        if let Some(server) = server {
            resource["properties"]["server"] = json!(server);
        }
        let request: crate::authzen::EvaluationRequest = serde_json::from_value(json!({
            "subject": {"type": "user", "id": "issuer|someone",
                        "properties": {"team": team, "organization": "acme", "roles": roles}},
            "action": {"name": action},
            "resource": resource,
        }))
        .expect("request");
        store.decide(request.view())
    }

    fn reason(decision: &Decision) -> &str {
        decision.context["reason"].as_str().expect("reason")
    }

    #[test]
    fn example_policies_decide_as_documented() {
        let store = store();
        // Everyone may chat with general models.
        let d = ask(
            &store,
            "sales",
            &[],
            "chat",
            "general-small",
            "general",
            None,
        );
        assert!(d.decision);
        assert_eq!(reason(&d), "permitted");
        assert_eq!(d.context["policies"], json!(["general-models"]));
        // Only ml-platform may use the expensive model.
        assert!(
            !ask(
                &store,
                "sales",
                &[],
                "chat",
                "frontier-large",
                "premium",
                None
            )
            .decision
        );
        assert!(
            ask(
                &store,
                "ml-platform",
                &[],
                "chat",
                "frontier-large",
                "premium",
                None
            )
            .decision
        );
        // Only researchers may run inference on the KServe model.
        let d = ask(
            &store,
            "sales",
            &[],
            "infer",
            "llama-kserve",
            "kserve",
            None,
        );
        assert!(!d.decision);
        assert_eq!(reason(&d), "no_permitting_policy");
        assert!(
            ask(
                &store,
                "sales",
                &["researcher"],
                "infer",
                "llama-kserve",
                "kserve",
                Some("kserve-a")
            )
            .decision
        );
        // A forbid wins over a permit and is named in the decision.
        let d = ask(
            &store,
            "sales",
            &["researcher"],
            "infer",
            "llama-kserve",
            "kserve",
            Some("kserve-legacy"),
        );
        assert!(!d.decision);
        assert_eq!(reason(&d), "forbidden");
        assert_eq!(d.context["policies"], json!(["kserve-no-legacy-server"]));
    }

    #[test]
    fn every_decision_includes_the_policy_version() {
        let store = store();
        let allowed = ask(
            &store,
            "sales",
            &[],
            "chat",
            "general-small",
            "general",
            None,
        );
        let denied = ask(
            &store,
            "sales",
            &[],
            "chat",
            "frontier-large",
            "premium",
            None,
        );
        let unmappable = ask(
            &store,
            "sales",
            &[],
            "delete",
            "general-small",
            "general",
            None,
        );
        for decision in [allowed, denied, unmappable] {
            assert_eq!(decision.context["policy_version"], json!(store.version()));
        }
        assert!(store.version().starts_with("sha256:"));
        assert_eq!(store.version().len(), "sha256:".len() + 64);
    }

    #[test]
    fn unmappable_request_is_denied_with_a_reason() {
        let d = ask(
            &store(),
            "sales",
            &[],
            "delete",
            "general-small",
            "general",
            None,
        );
        assert!(!d.decision);
        assert_eq!(reason(&d), "unmappable_request");
        assert_eq!(
            d.context["message"],
            json!(
                "action is not supported; expected chat, responses, speech, realtime, transcribe, generate_image, edit_image, embeddings, messages, infer, or list"
            )
        );
    }

    #[test]
    fn a_decision_lists_at_most_32_policies_in_order_and_says_when_it_cut_the_list() {
        // 100 permits that all match, with long ids, as a large policy set could have.
        let many: String = (0..100)
            .map(|index| {
                format!(
                    "@id(\"permit-{index:03}-{}\")\npermit (principal, action, resource);\n",
                    "x".repeat(200)
                )
            })
            .collect();
        let mut files = fixture_files();
        files.push(file("many.cedar", &many));
        let many_store = PolicyStore::from_sources(schema_file(), files).expect("valid policies");
        let d = ask(
            &many_store,
            "sales",
            &[],
            "chat",
            "general-small",
            "general",
            None,
        );
        assert!(d.decision);
        let listed: Vec<&str> = d.context["policies"]
            .as_array()
            .expect("policies")
            .iter()
            .map(|id| id.as_str().expect("id"))
            .collect();
        assert_eq!(listed.len(), MAX_LISTED_POLICIES);
        let mut sorted = listed.clone();
        sorted.sort_unstable();
        assert_eq!(listed, sorted, "the first ids in order");
        assert_eq!(d.context["policies_truncated"], json!(true));
        // The companion service reads answers of up to 64 KiB.
        let size = serde_json::to_vec(&d).expect("serializes").len();
        assert!(size < 16 * 1024, "{size} bytes");

        // A short list is complete and says nothing about cutting.
        let d = ask(
            &store(),
            "sales",
            &[],
            "chat",
            "general-small",
            "general",
            None,
        );
        assert!(d.context.get("policies_truncated").is_none());
    }

    #[test]
    fn evaluation_error_denies_even_when_a_permit_matches() {
        // Integer overflow fails at evaluation time, which Cedar would otherwise skip, letting
        // the permit through.
        let overflow = r#"
            @id("broken-forbid")
            forbid (principal, action, resource) when { 9223372036854775807 + 1 > 0 };
        "#;
        let mut files = fixture_files();
        files.push(file("broken.cedar", overflow));
        let store = PolicyStore::from_sources(schema_file(), files).expect("valid policies");
        let d = ask(
            &store,
            "sales",
            &[],
            "chat",
            "general-small",
            "general",
            None,
        );
        assert!(!d.decision);
        assert_eq!(reason(&d), "evaluation_error");
        assert_eq!(d.context["policies"], json!(["broken-forbid"]));
    }

    /// The fixture schema with one MCP server, `files`, whose tools read and write files.
    fn tool_schema() -> SourceFile {
        let mut schema = schema_file();
        schema.text.push_str(
            "entity McpServer;\n\
             action \"files/read\", \"files/write\" appliesTo {\n\
               principal: User, resource: McpServer,\n\
               context: { input: { path: String, size?: Long } },\n\
             };\n",
        );
        schema
    }

    fn tool_store(policies: &str) -> PolicyStore {
        PolicyStore::from_sources(tool_schema(), vec![file("tools.cedar", policies)])
            .expect("tool policies load")
    }

    /// Asks about `tool` of the `files` server for a member of `team`: a call with `arguments`,
    /// or, with `None`, whether the tool could be permitted.
    fn ask_tool(store: &PolicyStore, team: &str, tool: &str, arguments: Option<Value>) -> Decision {
        let mut body = json!({
            "subject": {"type": "user", "id": "issuer|someone",
                        "properties": {"team": team, "roles": ["reader"]}},
            "action": {"name": tool},
            "resource": {"type": "mcp_server", "id": "files"},
        });
        if let Some(arguments) = arguments {
            body["context"] = json!({"input": arguments});
        }
        let request: crate::authzen::EvaluationRequest =
            serde_json::from_value(body).expect("request");
        store.decide(request.view())
    }

    #[test]
    fn a_tool_could_be_permitted_when_some_arguments_could_be() {
        let store = tool_store(
            r#"
            @id("read-tmp")
            permit (principal in Team::"eng", action == Action::"files/read", resource)
            when { context.input.path like "/tmp/*" }
            when { principal.roles.contains("reader") };
            @id("write-small")
            permit (principal in Team::"eng", action == Action::"files/write", resource)
            when { context has input && context.input has size && context.input.size < 10 }
            unless { principal.roles.contains("reader") };
            @id("no-secrets")
            forbid (principal, action, resource == McpServer::"files")
            when { context.input.path like "*secret*" };
            "#,
        );
        // Calls are decided on their arguments.
        assert!(ask_tool(&store, "eng", "read", Some(json!({"path": "/tmp/a"}))).decision);
        assert!(!ask_tool(&store, "eng", "read", Some(json!({"path": "/etc/a"}))).decision);
        assert!(!ask_tool(&store, "eng", "read", Some(json!({"path": "/tmp/secret"}))).decision);
        // Read could be permitted for some path; a forbid on the arguments does not hide it.
        let shown = ask_tool(&store, "eng", "read", None);
        assert!(shown.decision);
        assert_eq!(shown.context["policies"], json!(["read-tmp"]));
        // A condition that does not read the arguments still applies: readers never write.
        assert!(!ask_tool(&store, "eng", "write", None).decision);
        assert!(
            !ask_tool(
                &store,
                "eng",
                "write",
                Some(json!({"path": "/tmp/a", "size": 1}))
            )
            .decision
        );
        // Another team is shown nothing.
        assert!(!ask_tool(&store, "sales", "read", None).decision);
    }

    #[test]
    fn only_the_parts_of_a_condition_that_read_the_arguments_are_left_out() {
        let store = tool_store(
            r#"
            @id("readers-tmp")
            permit (principal, action == Action::"files/read", resource)
            when { principal.roles.contains("reader") && context.input.path like "/tmp/*" };
            @id("team-write")
            permit (principal, action == Action::"files/write", resource)
            when { principal has team && context.input.path like "/w/*" }
            when { principal.team == "eng" };
            @id("not-secret")
            permit (principal in Team::"eng", action == Action::"files/write", resource)
            unless { principal.roles.contains("reader") || context.input.path like "*secret*" };
            "#,
        );
        // The role check in the same condition as the path still applies.
        assert!(ask_tool(&store, "eng", "read", None).decision);
        let mut body = json!({
            "subject": {"type": "user", "id": "issuer|nobody", "properties": {"team": "eng"}},
            "action": {"name": "read"},
            "resource": {"type": "mcp_server", "id": "files"},
        });
        let decide = |body: &Value| {
            let request: crate::authzen::EvaluationRequest =
                serde_json::from_value(body.clone()).expect("request");
            store.decide(request.view())
        };
        assert!(
            !decide(&body).decision,
            "a caller without the role is not shown"
        );
        // A caller with no team: `team-write` keeps its guard `principal has team`, which only
        // reads the caller, so it does not apply.
        body["action"]["name"] = json!("write");
        body["subject"]["properties"] = json!({"roles": []});
        let decision = decide(&body);
        assert!(!decision.decision);
        assert_eq!(reason(&decision), "no_permitting_policy");
        // The `unless` keeps the role part: a reader in eng is not shown write by `not-secret`,
        // but `team-write` shows it to everyone in eng.
        assert!(ask_tool(&store, "eng", "write", None).decision);
        assert_eq!(
            ask_tool(&store, "eng", "write", None).context["policies"],
            json!(["team-write"])
        );
    }

    #[test]
    fn a_forbid_is_narrowed_to_what_does_not_depend_on_the_arguments() {
        let store = tool_store(
            r#"
            permit (principal, action, resource == McpServer::"files");
            @id("suspended")
            forbid (principal, action == Action::"files/write", resource)
            when { principal.roles.contains("suspended") || context.input.path like "*secret*" };
            @id("readers-unless-tmp")
            forbid (principal, action == Action::"files/read", resource)
            unless { principal.roles.contains("reader") && context.input.path like "/tmp/*" };
            "#,
        );
        let ask = |roles: Value, tool: &str| {
            let request: crate::authzen::EvaluationRequest = serde_json::from_value(json!({
                "subject": {"type": "user", "id": "issuer|someone", "properties": {"roles": roles}},
                "action": {"name": tool},
                "resource": {"type": "mcp_server", "id": "files"},
            }))
            .expect("request");
            store.decide(request.view()).decision
        };
        // The role alone forbids every write, so a suspended caller is not shown write.
        assert!(!ask(json!(["suspended"]), "write"));
        assert!(ask(json!([]), "write"));
        // A non-reader is forbidden every read; a reader may read /tmp.
        assert!(!ask(json!([]), "read"));
        assert!(ask(json!(["reader"]), "read"));
    }

    #[test]
    fn a_schema_whose_mcp_server_needs_attributes_stops_loading() {
        let mut schema = tool_schema();
        schema.text = schema
            .text
            .replace("entity McpServer;", "entity McpServer { tier: String };");
        let error =
            PolicyStore::from_sources(schema, fixture_files()).expect_err("needs attributes");
        assert!(error.0.contains("McpServer"), "{error}");
    }

    /// The same without an action for any single tool.
    #[test]
    fn a_schema_with_only_call_tool_is_about_tools_too() {
        for resource in ["McpServer", "McpTool"] {
            let mut schema = schema_file();
            schema.text += &format!(
                r#"entity McpServer {{ tier: String }};
                   entity McpTool in [McpServer];
                   action "call_tool" appliesTo {{ principal: User, resource: {resource} }};"#
            );
            let error =
                PolicyStore::from_sources(schema, fixture_files()).expect_err("needs attributes");
            assert!(error.0.contains("McpServer"), "{error}");
        }
    }

    /// The type is that of the tools, so a rule that names one must not quietly stop to apply.
    #[test]
    fn a_schema_whose_tools_need_attributes_stops_loading() {
        for declaration in [
            r#"entity McpTool { owner: String };
               action "call_tool" appliesTo { principal: User, resource: McpTool };"#,
            r#"entity McpTool { owner: String };
               action "files/read" appliesTo { principal: User, resource: McpTool };"#,
        ] {
            let mut schema = schema_file();
            schema.text += &format!("entity McpServer; {declaration}");
            let error =
                PolicyStore::from_sources(schema, fixture_files()).expect_err("needs attributes");
            assert!(
                error.0.contains("McpTool") && error.0.contains("owner"),
                "{error}"
            );
        }
        // Without any tool in the schema, models go on working.
        let store = store_with(
            "entity McpServer; entity McpTool in [McpServer] { owner: String };",
            r#"permit (principal, action, resource);
               forbid (principal, action, resource == McpTool::"files/delete");"#,
        );
        let tool = ask_server(&store, "eng", ("files", "delete"), Some(json!({})));
        assert_eq!(reason(&tool), "unmappable_request");
        let about_tools = |warning: &String| warning.contains("no tool can be used");
        assert!(store.warnings().iter().any(about_tools));
    }

    /// Without any tool in the schema, models go on working.
    #[test]
    fn a_schema_for_models_may_have_another_use_for_mcp_server() {
        let mut schema = schema_file();
        schema.text += "entity McpServer { tier: String };";
        let store = PolicyStore::from_sources(schema, fixture_files()).expect("loads");
        let model = ask(&store, "blue", &[], "chat", "llama", "general", None);
        assert!(model.decision, "{model:?}");
        let tool = ask_server(&store, "ml-platform", ("files", "read"), None);
        assert_eq!(reason(&tool), "unmappable_request");
        let about_tools = |warning: &String| warning.contains("no tool can be used");
        assert!(store.warnings().iter().any(about_tools));
    }

    #[test]
    fn a_schema_with_another_use_for_the_name_mcp_tool_keeps_it() {
        for (declaration, another_use) in [
            ("entity McpTool { owner: String };", true),
            (r#"entity McpTool enum ["hammer", "saw"];"#, true),
            (
                r#"entity McpTool;
                   action "borrow" appliesTo { principal: User, resource: McpTool };"#,
                true,
            ),
            ("entity McpTool;", false),
            ("entity McpTool { owner?: String };", false),
        ] {
            let name = if another_use { "AnyMcpTool" } else { "McpTool" };
            let store = store_with(
                &format!(
                    r#"entity McpServer; {declaration}
                       action "files/read" appliesTo {{ principal: User, resource: McpServer,
                         context: {{ input: {{ path: String }} }} }};"#
                ),
                &format!(
                    r#"permit (principal, action, resource in McpServer::"files");
                       forbid (principal, action, resource == McpTool::"hammer");
                       forbid (principal, action, resource == {name}::"files/delete");
                       forbid (principal, action == Action::"files/read", resource)
                       when {{ context.input.path like "*secret*" }};"#
                ),
            );
            let named = store
                .warnings()
                .iter()
                .any(|warning| warning.contains("the type of MCP tools is AnyMcpTool"));
            assert_eq!(named, another_use, "{declaration}");
            for (tool, path, expected) in [
                ("read", "/a", true),
                ("read", "/secret", false),
                ("new", "/secret", true),
                ("delete", "/a", false),
            ] {
                let arguments = Some(json!({"path": path}));
                let decision = ask_server(&store, "eng", ("files", tool), arguments);
                assert_eq!(decision.decision, expected, "{declaration} {tool} {path}");
            }
        }
    }

    #[test]
    fn a_forbid_that_ignores_the_arguments_hides_the_tool() {
        let store = tool_store(
            r#"
            permit (principal, action, resource == McpServer::"files");
            forbid (principal, action == Action::"files/write", resource)
            unless { principal in Team::"eng" };
            "#,
        );
        assert!(ask_tool(&store, "eng", "write", None).decision);
        assert!(!ask_tool(&store, "sales", "write", None).decision);
        assert!(ask_tool(&store, "sales", "read", None).decision);
    }

    #[test]
    fn tool_questions_that_do_not_fit_are_denied() {
        let store = tool_store(r#"permit (principal, action, resource == McpServer::"files");"#);
        assert!(ask_tool(&store, "eng", "read", Some(json!({"path": "/a"}))).decision);
        let deny = |body: Value| {
            let request: crate::authzen::EvaluationRequest =
                serde_json::from_value(body).expect("request");
            let decision = store.decide(request.view());
            assert!(!decision.decision, "{decision:?}");
            assert_eq!(reason(&decision), "unmappable_request");
        };
        let subject = json!({"type": "user", "id": "issuer|someone"});
        let files = json!({"type": "mcp_server", "id": "files"});
        // A server name with the separator, an empty server or tool.
        deny(json!({"subject": subject, "action": {"name": "read"},
                    "resource": {"type": "mcp_server", "id": "files/read"}}));
        deny(json!({"subject": subject, "action": {"name": "read"},
                    "resource": {"type": "mcp_server", "id": ""}}));
        deny(json!({"subject": subject, "action": {"name": ""}, "resource": files}));
        // A context with anything but the input, or an input that is not an object.
        for context in [
            json!({"input": {"path": "/a"}, "other": 1}),
            json!({"other": 1}),
            json!({"input": "path"}),
            json!({"input": null}),
        ] {
            deny(
                json!({"subject": subject, "action": {"name": "read"}, "resource": files,
                        "context": context}),
            );
        }
    }

    /// Two servers: `files`, some of whose tools have declared arguments, and `new`, of which the
    /// schema says nothing.
    const DECLARED: &str = "entity McpServer;
        action \"files\";
        action \"files/read\" in [Action::\"files\"] appliesTo {
          principal: User, resource: McpServer,
          context: { input: { path: String, size?: Long } },
        };
        action \"files/plain\" appliesTo { principal: User, resource: McpServer };";

    /// The vocabulary for tools, as the example schema declares it.
    const VOCABULARY: &str = "entity McpTool in [McpServer];
        action \"call_tool\" appliesTo { principal: User, resource: McpTool };";

    fn store_with(schema: &str, policies: &str) -> PolicyStore {
        let mut file_ = schema_file();
        file_.text.push_str(schema);
        PolicyStore::from_sources(file_, vec![file("tools.cedar", policies)])
            .unwrap_or_else(|error| panic!("{schema}\n{policies}\n{error}"))
    }

    /// Asks about a tool of any server, as [`ask_tool`] does.
    fn ask_server(
        store: &PolicyStore,
        team: &str,
        (server, tool): (&str, &str),
        arguments: Option<Value>,
    ) -> Decision {
        let mut body = json!({
            "subject": {"type": "user", "id": "issuer|someone",
                        "properties": {"team": team, "roles": []}},
            "action": {"name": tool},
            "resource": {"type": "mcp_server", "id": server},
        });
        if let Some(arguments) = arguments {
            body["context"] = json!({"input": arguments});
        }
        let request: crate::authzen::EvaluationRequest =
            serde_json::from_value(body).expect("request");
        store.decide(request.view())
    }

    /// Arguments of every kind a real tool takes.
    fn awkward_arguments() -> [Value; 6] {
        [
            json!({}),
            json!({"operation": "get", "arguments": {"owner": "o", "repo": "r"}}),
            json!({"rows": [{"a": 1}, {"a": {"b": [null, true, "x", 2.5]}}, 7]}),
            json!({"temperature": 0.7, "tiny": 1e-300, "huge": 1e300}),
            json!({"cursor": null}),
            json!({"__entity": {"type": "User", "id": "x"}, "__extn": {"fn": "ip", "arg": "?"}}),
        ]
    }

    #[test]
    fn a_policy_that_permits_a_server_is_enough_to_use_any_of_its_tools() {
        // Every way of naming the server, with a schema that has never heard of MCP, one written
        // before undeclared tools could be used, and one that declares the vocabulary.
        for schema in ["", DECLARED, &format!("{DECLARED}\n{VOCABULARY}")] {
            for scope in [
                r#"action, resource in McpServer::"new""#,
                r#"action, resource == McpServer::"new""#,
                r#"action, resource is McpServer in McpServer::"new""#,
                r#"action == Action::"call_tool", resource in McpServer::"new""#,
                r#"action == Action::"call_tool", resource == McpServer::"new""#,
                r#"action in Action::"call_tool", resource is McpTool in McpServer::"new""#,
            ] {
                let policy = format!(r#"permit (principal in Team::"eng", {scope});"#);
                let store = store_with(schema, &policy);
                assert_eq!(store.warnings(), &[] as &[String], "{policy}");
                assert!(
                    ask_server(&store, "eng", ("new", "run"), None).decision,
                    "{policy}"
                );
                for arguments in awkward_arguments() {
                    let decision =
                        ask_server(&store, "eng", ("new", "run"), Some(arguments.clone()));
                    assert!(decision.decision, "{policy} {arguments}: {decision:?}");
                    // That nothing looked at the arguments is said, without saying which.
                    let examined = arguments == json!({});
                    assert_eq!(
                        decision.context.get(UNEXAMINED_ARGUMENTS),
                        (!examined).then_some(&json!(true))
                    );
                    assert!(!json!(decision.context).to_string().contains("operation"));
                }
                // Nobody else, and no other server.
                for (team, server) in [("sales", "new"), ("eng", "other"), ("eng", "ne")] {
                    for arguments in [None, Some(json!({"a": 1}))] {
                        let decision = ask_server(&store, team, (server, "run"), arguments);
                        assert!(!decision.decision, "{policy}");
                        assert_eq!(reason(&decision), "no_permitting_policy");
                    }
                }
            }
        }
    }

    #[test]
    fn a_policy_can_permit_or_forbid_one_tool_that_nobody_declared() {
        let store = store_with(
            "",
            r#"
            permit (principal, action, resource == McpTool::"one/read");
            permit (principal, action, resource in McpServer::"most");
            @id("no-delete")
            forbid (principal, action, resource == McpTool::"most/delete");
            @id("only-search")
            forbid (principal, action, resource == McpServer::"docs")
            unless { resource == McpTool::"docs/search" };
            permit (principal, action, resource in McpServer::"docs");
            permit (principal, action, resource in McpServer::"wiki");
            @id("only-look")
            forbid (principal, action, resource is McpServer in McpServer::"wiki")
            unless { resource is McpServer && resource == McpTool::"wiki/look" };
            "#,
        );
        for (tool, expected) in [
            (("one", "read"), "permitted"),
            (("one", "write"), "no_permitting_policy"),
            (("most", "read"), "permitted"),
            (("most", "delete"), "forbidden"),
            (("docs", "search"), "permitted"),
            (("docs", "write"), "forbidden"),
            (("wiki", "look"), "permitted"),
            (("wiki", "write"), "forbidden"),
        ] {
            for arguments in [None, Some(json!({"any": {"thing": 1.5}}))] {
                let decision = ask_server(&store, "eng", tool, arguments);
                assert_eq!(reason(&decision), expected, "{tool:?}");
            }
        }
    }

    /// Whatever a policy says about a tool before the schema declares its arguments, it says
    /// afterwards.
    #[test]
    fn declaring_an_argument_changes_no_policy_about_the_tool() {
        let policies = [
            r#"permit (principal, action, resource in McpServer::"files");"#,
            r#"permit (principal, action, resource == McpServer::"files");"#,
            r#"permit (principal, action, resource == McpTool::"files/read");"#,
            r#"permit (principal, action == Action::"call_tool", resource);"#,
            r#"permit (principal, action == Action::"call_tool", resource in McpServer::"files");"#,
            r#"permit (principal, action == Action::"call_tool", resource == McpServer::"files");"#,
            r#"permit (principal, action, resource)
               when { Action::"call_tool" == action && resource == McpTool::"files/read" };"#,
            r#"permit (principal, action, resource)
               when { resource == McpServer::"files" || resource == McpTool::"docs/x" };"#,
            r#"permit (principal, action, resource) unless { action != Action::"call_tool" };"#,
            r#"permit (principal, action, resource)
               when { [Action::"list", Action::"call_tool"].contains(action) };"#,
            r#"permit (principal, action, resource)
               when { resource is McpServer
                      && [McpServer::"files", McpServer::"x"].contains(resource)
                      || resource == McpTool::"docs/x" };"#,
            // The same for a forbid.
            r#"permit (principal, action, resource);
               forbid (principal, action, resource)
               when { [Action::"call_tool"].contains(action) };"#,
            r#"permit (principal, action, resource)
               when { if action == Action::"call_tool" then true else false };"#,
            r#"permit (principal, action, resource)
               when { principal in
                      (if action == Action::"call_tool" then Team::"eng" else Team::"ops") };"#,
            r#"permit (principal, action, resource);
               forbid (principal, action == Action::"call_tool", resource == McpTool::"files/read");"#,
            r#"permit (principal, action, resource);
               forbid (principal, action, resource == McpServer::"files");"#,
            r#"permit (principal, action, resource);
               forbid (principal, action, resource == McpServer::"files")
               unless { resource == McpTool::"files/read" };"#,
        ];
        let tool = ("files", "read");
        let call = Some(json!({"path": "/a", "mode": {"deep": 0.5}}));
        for policy in policies {
            let before = store_with("", policy);
            let expected = ask_server(&before, "eng", tool, call.clone()).decision;
            assert_eq!(
                ask_server(&before, "eng", tool, None).decision,
                expected,
                "{policy}"
            );
            assert_eq!(
                expected,
                policy.matches("forbid").count() == 0 || policy.contains("unless { resource ==")
            );
            for schema in [
                DECLARED.to_owned(),
                format!("{DECLARED}\n{VOCABULARY}"),
                // Declared about the tool rather than its server.
                format!("{DECLARED}\n{VOCABULARY}")
                    .replace("resource: McpServer,", "resource: McpTool,"),
            ] {
                let after = store_with(&schema, policy);
                assert!(
                    !after
                        .warnings()
                        .iter()
                        .any(|text| text.contains(NOT_COVERED)),
                    "{policy}"
                );
                for arguments in [call.clone(), None] {
                    let decision = ask_server(&after, "eng", tool, arguments);
                    assert_eq!(decision.decision, expected, "{policy}\n{decision:?}");
                }
            }
        }
    }

    #[test]
    fn a_rule_on_a_declared_argument_ignores_the_others_and_cannot_be_got_around() {
        let store = store_with(
            DECLARED,
            r#"
            permit (principal, action, resource in McpServer::"files");
            @id("no-secrets")
            forbid (principal, action == Action::"files/read", resource)
            when { context.input.path like "*secret*" };
            @id("not-huge")
            forbid (principal, action == Action::"files/read", resource)
            when { context.input has size && context.input.size > 10 };
            "#,
        );
        let ask = |arguments| ask_server(&store, "eng", ("files", "read"), Some(arguments));
        let extra = json!({"nested": [{"a": null}, 1.5]});
        let allowed = ask(json!({"path": "/a", "options": extra}));
        assert!(allowed.decision);
        assert_eq!(allowed.context[UNEXAMINED_ARGUMENTS], json!(true));
        assert!(ask(json!({"path": "/a", "size": null})).decision);
        let forbidden = ask(json!({"path": "/secret", "options": extra}));
        assert_eq!(reason(&forbidden), "forbidden");
        assert_eq!(forbidden.context["policies"], json!(["no-secrets"]));
        assert_eq!(
            reason(&ask(json!({"path": "/a", "size": 11.0}))),
            "forbidden"
        );

        // A value the rule cannot read refuses the call, and the reason names the field.
        for (arguments, message) in [
            (
                json!({"path": ["/secret"]}),
                "argument \"path\" must be a string",
            ),
            (json!({"path": null}), "argument \"path\" must be a string"),
            (
                json!({}),
                "argument \"path\" is missing; it must be a string",
            ),
            (
                json!({"path": "/a", "size": "11"}),
                "argument \"size\" must be a whole number",
            ),
        ] {
            let decision = ask(arguments);
            assert!(!decision.decision);
            assert_eq!(reason(&decision), "invalid_argument");
            assert_eq!(decision.context["message"], json!(message));
            assert!(!decision.context.contains_key(UNEXAMINED_ARGUMENTS));
        }
        // That others were not examined is said then too.
        let both = ask(json!({"path": 7, "options": extra}));
        assert_eq!(reason(&both), "invalid_argument");
        assert_eq!(both.context[UNEXAMINED_ARGUMENTS], json!(true));
        // A tool whose own action declares no arguments takes any.
        for arguments in awkward_arguments() {
            assert!(ask_server(&store, "eng", ("files", "plain"), Some(arguments)).decision);
        }
    }

    #[test]
    fn a_rule_that_reads_arguments_counts_for_other_tools_only_where_it_does_not_need_them() {
        // Written when every tool of the server declared `path`.
        let schema = DECLARED
            .lines()
            .filter(|line| !line.contains("files/plain"))
            .collect::<String>();
        let store = store_with(
            &schema,
            r#"
            permit (principal in Team::"eng", action, resource == McpServer::"files");
            @id("tmp-or-admin")
            permit (principal, action, resource == McpServer::"files")
            when { context.input.path like "/tmp/*" || principal in Team::"admin" };
            @id("suspended")
            forbid (principal, action, resource == McpServer::"files")
            when { context.input.path like "*secret*" || principal in Team::"suspended" };
            "#,
        );
        assert!(
            store
                .warnings()
                .iter()
                .any(|warning| { warning.starts_with("policies/tools.cedar: policy suspended: ") }),
            "{:?}",
            store.warnings()
        );
        for (team, expected) in [
            ("eng", "permitted"),
            ("admin", "permitted"),
            ("sales", "no_permitting_policy"),
            ("suspended", "forbidden"),
        ] {
            for arguments in [None, Some(json!({"path": "/tmp/a"}))] {
                let decision = ask_server(&store, team, ("files", "new"), arguments);
                assert_eq!(reason(&decision), expected, "{team}");
            }
        }
        // For the tool that declares it, the whole rule counts.
        let read = |team, path| {
            let arguments = Some(json!({ "path": path }));
            ask_server(&store, team, ("files", "read"), arguments).decision
        };
        assert!(read("sales", "/tmp/a"));
        assert!(!read("sales", "/a"));
        assert!(!read("eng", "/secret"));
    }

    #[test]
    fn a_forbid_that_holds_whatever_the_arguments_are_covers_every_tool() {
        // Written when every tool of the server declared `path`.
        let schema = DECLARED
            .lines()
            .filter(|line| !line.contains("files/plain"))
            .collect::<String>();
        for forbid in [
            r#"when { principal in Team::"eng" &&
                      (principal.roles.contains("suspended") || context.input.path like "*s*") }"#,
            r#"unless { !(principal in Team::"eng") ||
                        (!principal.roles.contains("suspended") && !(context.input.path like "*s*")) }"#,
            r#"when { if principal in Team::"eng" then principal.roles.contains("suspended")
                      else context.input.path like "*s*" }"#,
        ] {
            let store = store_with(
                &schema,
                &format!(
                    r#"permit (principal, action, resource == McpServer::"files");
                       forbid (principal, action, resource == McpServer::"files") {forbid};"#
                ),
            );
            let ask = |tool: &str, roles: Value, arguments: Option<Value>| {
                let mut body = json!({
                    "subject": {"type": "user", "id": "issuer|someone",
                                "properties": {"team": "eng", "roles": roles}},
                    "action": {"name": tool},
                    "resource": {"type": "mcp_server", "id": "files"},
                });
                if let Some(arguments) = arguments {
                    body["context"] = json!({"input": arguments});
                }
                let request: crate::authzen::EvaluationRequest =
                    serde_json::from_value(body).expect("request");
                store.decide(request.view()).decision
            };
            for arguments in [None, Some(json!({"path": "/a"}))] {
                for tool in ["new", "read"] {
                    assert!(
                        !ask(tool, json!(["suspended"]), arguments.clone()),
                        "{tool} {forbid}"
                    );
                    assert!(ask(tool, json!([]), arguments.clone()), "{tool} {forbid}");
                }
            }
        }
    }

    #[test]
    fn a_rule_on_one_tools_argument_does_not_stop_a_tool_that_declares_others() {
        let schema = DECLARED
            .lines()
            .filter(|line| !line.contains("files/plain"))
            .chain([
                "entity McpTool in [McpServer];",
                r#"action "files/search" appliesTo {
                     principal: User, resource: McpTool,
                     context: { input: { query: String, path?: String } } };"#,
            ])
            .collect::<String>();
        let store = store_with(
            &schema,
            r#"
            permit (principal, action, resource == McpServer::"files");
            forbid (principal, action, resource == McpServer::"files")
            when { context.input.path like "*secret*" || principal in Team::"suspended" };
            forbid (principal, action == Action::"files/search", resource)
            when { context.input.query like "*secret*" };
            "#,
        );
        for (team, tool, arguments, expected) in [
            ("eng", "search", None, true),
            ("eng", "search", Some(json!({"query": "a", "n": 1})), true),
            ("eng", "search", Some(json!({"query": "secret"})), false),
            // One that has the argument is held to the rule.
            (
                "eng",
                "search",
                Some(json!({"query": "a", "path": "/secret"})),
                false,
            ),
            ("suspended", "search", Some(json!({"query": "a"})), false),
            ("suspended", "search", None, false),
            ("eng", "read", Some(json!({"path": "/a"})), true),
            ("eng", "read", Some(json!({"path": "/secret"})), false),
        ] {
            let decision = ask_server(&store, team, ("files", tool), arguments.clone());
            assert_eq!(
                decision.decision, expected,
                "{team} {tool} {arguments:?} {decision:?}"
            );
        }
    }

    #[test]
    fn a_tool_is_not_shown_for_a_rule_on_an_argument_it_does_not_have() {
        let schema = format!(
            "{DECLARED}\nentity McpTool in [McpServer];\n\
             action \"files/search\" appliesTo {{\n\
               principal: User, resource: McpTool,\n\
               context: {{ input: {{ query: String, options?: {{ path?: String }} }} }},\n\
             }};"
        );
        let store = store_with(
            &schema.replace(
                "action \"files/plain\" appliesTo { principal: User, resource: McpServer };",
                "",
            ),
            r#"permit (principal, action, resource == McpServer::"files")
               when { context.input.path like "/tmp/*" };"#,
        );
        assert!(ask_server(&store, "eng", ("files", "read"), None).decision);
        for arguments in [None, Some(json!({"query": "a", "path": "/tmp/a"}))] {
            assert!(!ask_server(&store, "eng", ("files", "search"), arguments).decision);
        }
    }

    /// Whether loading named the policy with this id in a warning with this text.
    fn warned(store: &PolicyStore, id: &str, text: &str) -> bool {
        store
            .warnings()
            .iter()
            .any(|warning| warning.contains(&format!("policy {id}: ")) && warning.contains(text))
    }

    const NOT_COVERED: &str = "does not cover a tool with an action of its own";
    const DOES_NOT_FIT: &str = "does not fit the MCP tools";
    const TAKEN_WHOLE: &str = "counts as a whole";
    const COUNTS_AS_ABSENT: &str = "the argument counts as absent";

    #[test]
    fn a_policy_in_a_form_that_is_not_followed_is_named_in_a_warning() {
        for condition in [
            r#"Action::"call_tool" in action"#,
            r#"(if principal in Team::"eng" then Action::"call_tool" else Action::"list") == action"#,
            r#"resource is McpServer && McpServer::"files" in resource
               && resource != McpTool::"files/x""#,
        ] {
            let store = store_with(
                DECLARED,
                &format!(
                    r#"permit (principal, action, resource);
                       @id("p") forbid (principal, action, resource) when {{ {condition} }};"#
                ),
            );
            assert!(warned(&store, "p", NOT_COVERED), "{condition}");
        }
        let schema = only_read_declared();
        for (condition, whole) in [
            (
                r#"when { if (if (if context.input.path like "*s*" then true else false)
                              then true else false)
                          then true else principal.roles.contains("suspended") }"#,
                true,
            ),
            (
                r#"when { (context.input.path like "*s*" || principal in Team::"eng")
                          == (principal in Team::"ops") }"#,
                true,
            ),
            // These are followed, so only the plain warning about a forbid is given.
            (
                r#"when { if context.input.path like "*s*" then true
                          else principal.roles.contains("suspended") }"#,
                false,
            ),
            (
                r#"unless { if principal has team && context.input.path like "*s*"
                            then principal.team == "sales"
                            else !principal.roles.contains("suspended") }"#,
                false,
            ),
            (
                r#"when { (context.input.path like "*s*" || principal in Team::"eng") == true }"#,
                false,
            ),
            (
                r#"when { if context.input has size then context.input.path like "*s*" else true }"#,
                false,
            ),
        ] {
            let store = store_with(
                &schema,
                &format!(
                    r#"permit (principal, action, resource == McpServer::"files");
                       @id("p") forbid (principal, action, resource == McpServer::"files")
                       {condition};"#
                ),
            );
            assert_eq!(warned(&store, "p", TAKEN_WHOLE), whole, "{condition}");
            assert_eq!(warned(&store, "p", COUNTS_AS_ABSENT), !whole, "{condition}");
        }
        // Asking for the arguments, which every call has, does not make reading one of them safe.
        let store = store_with(
            &schema,
            r#"permit (principal, action, resource == McpServer::"files");
               @id("p") forbid (principal, action, resource == McpServer::"files")
               when { context has input &&
                      (if principal in Team::"suspended" then "s" else context.input.path) == "s" };"#,
        );
        assert!(warned(&store, "p", TAKEN_WHOLE), "{:?}", store.warnings());
        // A rule on the one tool that declares the argument can be written in any form.
        let store = store_with(
            &schema,
            r#"@id("p") permit (principal, action == Action::"files/read", resource)
               when { if context.input.path like "/a/*" then true else principal in Team::"eng" };"#,
        );
        assert!(store.warnings().is_empty(), "{:?}", store.warnings());
    }

    /// [`DECLARED`] without the tool that declares no arguments, so that a rule on the whole server
    /// may read the argument every declared tool has.
    fn only_read_declared() -> String {
        DECLARED
            .lines()
            .filter(|line| !line.contains("files/plain"))
            .collect()
    }

    /// `files/search` is asked about before and after the schema declares it with arguments of its
    /// own, both when tools are listed and when it is called.
    #[test]
    fn an_argument_a_tool_does_not_declare_counts_as_absent() {
        let schema = only_read_declared();
        let schema = schema.replace("size?: Long", "size?: Long, approved?: Bool");
        let declared = format!(
            r#"{schema}
               entity McpTool in [McpServer];
               action "files/search" appliesTo {{
                 principal: User, resource: McpTool, context: {{ input: {{ query: String }} }} }};"#
        );
        let all = r#"permit (principal, action, resource == McpServer::"files");"#;
        let suspended = r#"principal in Team::"suspended""#;
        let secret = r#"context.input.path like "*secret*""#;
        let forbid = |rule: &str| {
            format!(r#"{all} forbid (principal, action, resource == McpServer::"files") {rule};"#)
        };
        let permit = |rule: &str| {
            format!(r#"permit (principal, action, resource == McpServer::"files") {rule};"#)
        };
        for (policies, eng, others) in [
            // The operator refuses whatever is not approved, and this never is.
            (
                forbid("unless { context.input has approved && context.input.approved }"),
                false,
                false,
            ),
            (forbid(&format!("when {{ {secret} }}")), true, true),
            (permit("when { context.input has size }"), false, false),
            (permit(&format!("when {{ {secret} }}")), false, false),
            // In a permit too, the argument that is absent never makes the policy apply.
            (permit(&format!("unless {{ {secret} }}")), false, false),
            (
                permit(&format!("unless {{ context.input has path && {secret} }}")),
                true,
                true,
            ),
            (
                forbid(&format!("when {{ {secret} || {suspended} }}")),
                true,
                false,
            ),
            (
                forbid(&format!("when {{ {suspended} || {secret} }}")),
                true,
                false,
            ),
            (
                forbid(&format!("when {{ ({secret} || {suspended}) == true }}")),
                true,
                false,
            ),
            (
                forbid(&format!("when {{ false != ({suspended} || {secret}) }}")),
                true,
                false,
            ),
            (
                forbid(&format!("unless {{ ({suspended} || {secret}) == false }}")),
                true,
                false,
            ),
            // An `if` whose test reads the argument counts for what both branches agree on.
            (
                forbid(&format!(
                    "when {{ if {secret} then true else {suspended} }}"
                )),
                true,
                false,
            ),
            (
                forbid(&format!(
                    "unless {{ if {secret} then false else !({suspended}) }}"
                )),
                true,
                false,
            ),
            (
                permit(&format!(
                    "when {{ if {secret} then !({suspended}) else true }}"
                )),
                true,
                false,
            ),
            (
                permit(&format!("when {{ if {secret} then false else true }}")),
                false,
                false,
            ),
            // The test is certain for a caller the part about the argument does not matter for.
            (
                permit(&format!(
                    "when {{ if {suspended} && {secret} then false else true }}"
                )),
                true,
                false,
            ),
            // A value for when the argument is left out is used.
            (
                forbid("when { (if context.input has size then context.input.size else 0) < 10 }"),
                false,
                false,
            ),
            // Testing for an argument does not make reading it elsewhere safe.
            (
                forbid(
                    "when { (if context.input has path then \"a\" else \"b\") == context.input.path }",
                ),
                true,
                true,
            ),
            (
                format!(
                    "{all} {}",
                    permit(
                        "when { (if context.input has path then \"a\" else \"b\") == context.input.path }"
                    )
                ),
                true,
                true,
            ),
        ] {
            for schema in [&schema, &declared] {
                let store = store_with(schema, &policies);
                // A rule that may refuse a whole tool for what it lacks is named.
                let named = store
                    .warnings()
                    .iter()
                    .any(|text| text.contains(COUNTS_AS_ABSENT) || text.contains(TAKEN_WHOLE));
                assert!(named || !policies.contains("forbid "), "{policies}");
                for (team, expected) in [("eng", eng), ("suspended", others)] {
                    for arguments in [
                        None,
                        Some(json!({"query": "a"})),
                        Some(json!({"query": "a", "path": "secret", "size": 50, "approved": true})),
                    ] {
                        let decision =
                            ask_server(&store, team, ("files", "search"), arguments.clone());
                        assert_eq!(
                            decision.decision, expected,
                            "{team} {arguments:?} {policies}\n{decision:?}"
                        );
                    }
                }
            }
        }
    }

    /// A tool may declare a record without the field a policy reads in it.
    #[test]
    fn a_field_a_tool_does_not_declare_in_a_record_counts_as_absent() {
        let store = |policies: &str| {
            store_with(
                r#"entity McpServer; entity McpTool in [McpServer];
                   action "files/read" appliesTo { principal: User, resource: McpServer,
                     context: { input: { filter: { kind: String } } } };
                   action "files/find" appliesTo { principal: User, resource: McpTool,
                     context: { input: { filter: { name: String } } } };"#,
                policies,
            )
        };
        let permit = r#"permit (principal, action, resource == McpServer::"files")"#;
        let forbid = r#"forbid (principal, action, resource == McpServer::"files")"#;
        for (policies, expected) in [
            (
                format!("{permit} when {{ context.input.filter has kind }};"),
                false,
            ),
            (
                format!("{permit} when {{ context.input.filter.kind == \"a\" }};"),
                false,
            ),
            (
                format!("{permit}; {forbid} when {{ context.input.filter.kind == \"a\" }};"),
                true,
            ),
            // The record is tested for, and the field is not.
            (
                format!(
                    "{permit}; {forbid} when {{ (if context.input has filter
                       then context.input.filter.kind else \"a\") == \"a\" }};"
                ),
                true,
            ),
            // The test for the field cannot be made without the record, so it guards nothing there.
            (
                format!(
                    "{permit}; {forbid} when {{ if context.input.filter has kind
                       then context.input.filter.kind == \"a\" else false }};"
                ),
                true,
            ),
            (
                format!(
                    "{permit} unless {{ if context.input.filter has kind
                       then context.input.filter.kind == \"a\" else false }};"
                ),
                true,
            ),
        ] {
            let store = store(&policies);
            for arguments in [None, Some(json!({"filter": {"name": "a"}}))] {
                let find = ask_server(&store, "eng", ("files", "find"), arguments);
                assert_eq!(find.decision, expected, "{policies}\n{find:?}");
            }
        }
    }

    /// A call that leaves out a required argument is refused, so a tool is not shown because of a
    /// rule that only permits such calls.
    #[test]
    fn a_tool_is_shown_only_if_a_call_with_its_required_arguments_could_be_permitted() {
        let permit = r#"permit (principal, action, resource == McpServer::"files")"#;
        let forbid = r#"forbid (principal, action, resource == McpServer::"files")"#;
        for (policies, required, optional) in [
            (
                format!("{permit}; {forbid} unless {{ context.input.filter has kind }};"),
                false,
                true,
            ),
            (
                format!("{permit} unless {{ context.input has filter }};"),
                false,
                true,
            ),
            (
                format!("{permit}; {forbid} when {{ context.input has filter }};"),
                false,
                true,
            ),
            (
                format!("{permit} when {{ context.input has filter }};"),
                true,
                true,
            ),
        ] {
            for (field, expected) in [("filter", required), ("filter?", optional)] {
                let store = store_with(
                    &format!(
                        r#"entity McpServer; entity McpTool in [McpServer];
                           action "files/find" appliesTo {{ principal: User, resource: McpTool,
                             context: {{ input: {{ {field}: {{ name: String }} }} }} }};"#
                    ),
                    &policies,
                );
                let shown = ask_server(&store, "eng", ("files", "find"), None).decision;
                assert_eq!(shown, expected, "{field} {policies}");
                let some_call = [json!({}), json!({"filter": {"name": "a"}})]
                    .into_iter()
                    .any(|call| ask_server(&store, "eng", ("files", "find"), Some(call)).decision);
                assert_eq!(shown, some_call, "{field} {policies}");
            }
        }
    }

    /// Which attributes an entity in the arguments has is known only for a call.
    #[test]
    fn a_tool_is_shown_for_a_rule_on_an_attribute_of_an_entity_argument() {
        let schema = r#"entity McpServer; action "files/share" appliesTo { principal: User, resource: McpServer,
            context: { input: { owner: User } } };"#;
        for (rule, with_team, without) in [
            (
                r#"permit (principal, action, resource == McpServer::"files")
                   when { context.input.owner has team };"#,
                true,
                false,
            ),
            (
                r#"permit (principal, action, resource == McpServer::"files");
                   forbid (principal, action, resource == McpServer::"files")
                   unless { context.input.owner has team };"#,
                true,
                false,
            ),
            (
                r#"permit (principal, action, resource == McpServer::"files");
                   forbid (principal, action, resource == McpServer::"files")
                   when { context.input.owner has team };"#,
                false,
                true,
            ),
        ] {
            let store = store_with(schema, rule);
            let shown = ask_server(&store, "eng", ("files", "share"), None);
            assert!(shown.decision, "{rule} {shown:?}");
            for (owner, expected) in [("issuer|someone", with_team), ("issuer|other", without)] {
                let arguments = Some(json!({"owner": {"type": "User", "id": owner}}));
                let call = ask_server(&store, "eng", ("files", "share"), arguments);
                assert_eq!(call.decision, expected, "{owner} {rule} {call:?}");
            }
        }
    }

    /// A choice between two rules by an argument that may be left out is one of the two.
    #[test]
    fn a_tool_is_not_shown_if_neither_branch_of_an_if_could_permit_it() {
        let store = store_with(
            r#"entity McpServer; action "files/list" appliesTo { principal: User, resource: McpServer,
                 context: { input: { size?: Long } } };"#,
            r#"permit (principal, action, resource == McpServer::"files")
               when { if context.input has size then principal in Team::"eng"
                      else principal in Team::"ops" };"#,
        );
        for (team, with_size, without) in [
            ("eng", true, false),
            ("ops", false, true),
            ("sales", false, false),
        ] {
            let ask = |arguments| ask_server(&store, team, ("files", "list"), arguments).decision;
            assert_eq!(ask(Some(json!({"size": 1}))), with_size, "{team}");
            assert_eq!(ask(Some(json!({}))), without, "{team}");
            assert_eq!(ask(None), with_size || without, "{team}");
        }
    }

    #[test]
    fn a_rule_with_a_default_for_an_omitted_argument_is_kept() {
        let store = store_with(
            &only_read_declared(),
            r#"permit (principal, action, resource in McpServer::"files");
               forbid (principal, action, resource in McpServer::"files")
               when { (if context.input has size then context.input.size else 0) < 10 };"#,
        );
        for (arguments, expected) in [
            (Some(json!({"path": "/a"})), false),
            (Some(json!({"path": "/a", "size": 9})), false),
            (Some(json!({"path": "/a", "size": 50})), true),
            // Some call is permitted, so the tool is shown.
            (None, true),
        ] {
            let decision = ask_server(&store, "eng", ("files", "read"), arguments);
            assert_eq!(decision.decision, expected, "{decision:?}");
        }
    }

    /// The record is required, and the default is for a field of it.
    #[test]
    fn a_rule_with_a_default_for_an_omitted_field_is_kept() {
        const LIMIT: &str =
            "(if context.input.options has limit then context.input.options.limit else 0) < 10";
        for (resource, rule, when_low) in [
            ("McpServer", "permit", true),
            ("McpTool", "permit", true),
            ("McpServer", "forbid", false),
            ("McpTool", "forbid", false),
        ] {
            let schema = format!(
                r#"{VOCABULARY} entity McpServer;
                   action "files/list" appliesTo {{ principal: User, resource: {resource},
                     context: {{ input: {{ options: {{ limit?: Long }} }} }} }};"#
            );
            let everyone = if rule == "forbid" {
                "permit (principal, action, resource);"
            } else {
                ""
            };
            let rule = format!(
                r#"{everyone}
                   {rule} (principal, action == Action::"files/list", resource) when {{ {LIMIT} }};"#
            );
            let store = store_with(&schema, &rule);
            for (options, low) in [
                (json!({}), true),
                (json!({"limit": 9}), true),
                (json!({"limit": 10}), false),
            ] {
                let arguments = Some(json!({"options": options}));
                let decision = ask_server(&store, "eng", ("files", "list"), arguments);
                assert_eq!(decision.decision, low == when_low, "{options} {rule}");
            }
            assert!(ask_server(&store, "eng", ("files", "list"), None).decision);
        }
    }

    /// One way through the condition reads what the service does not know, and the other one lets
    /// the caller use the tool.
    #[test]
    fn a_tool_is_shown_if_a_call_need_not_read_the_attributes_of_another_entity() {
        const UNKNOWN: &str = r#"User::"reviewer".roles.contains("lead")"#;
        for (kind, condition, usable) in [
            (
                "when",
                format!("if context.input has size then {UNKNOWN} else true"),
                true,
            ),
            (
                "when",
                format!("if !(context.input has size) then true else {UNKNOWN}"),
                true,
            ),
            (
                "when",
                r#"if context.input has size
                   then (if principal in Team::"eng" then User::"reviewer" else principal)
                     .roles.contains("lead")
                   else true"#
                    .to_owned(),
                true,
            ),
            (
                "when",
                format!("(context.input has size && {UNKNOWN}) || true"),
                true,
            ),
            (
                "when",
                format!("if context.input has size then {UNKNOWN} else false"),
                false,
            ),
            (
                "unless",
                format!("if context.input has size then {UNKNOWN} else false"),
                true,
            ),
            (
                "unless",
                format!("context.input has size && {UNKNOWN}"),
                true,
            ),
            (
                "unless",
                format!("context.input has size && !{UNKNOWN} || context.input has size"),
                true,
            ),
        ] {
            let store = store_with(
                &only_read_declared(),
                &format!(
                    r#"permit (principal, action == Action::"files/read", resource)
                       {kind} {{ {condition} }};"#
                ),
            );
            let ask = |arguments| ask_server(&store, "eng", ("files", "read"), arguments);
            let without = ask(Some(json!({"path": "/a"})));
            assert_eq!(without.decision, usable, "{condition} {without:?}");
            let with = ask(Some(json!({"path": "/a", "size": 1})));
            assert_eq!(reason(&with), "evaluation_error", "{condition}");
            assert_eq!(ask(None).decision, usable, "{kind} {condition}");
        }
        // Every call reads them first, and so fails.
        for (kind, condition) in [
            ("when", format!("{UNKNOWN} || context.input has size")),
            ("when", format!("{UNKNOWN} && context.input has size")),
            ("unless", format!("{UNKNOWN} && context.input has size")),
            (
                "unless",
                format!("if {UNKNOWN} then context.input has size else false"),
            ),
        ] {
            let store = store_with(
                &only_read_declared(),
                &format!(
                    r#"permit (principal, action == Action::"files/read", resource)
                       {kind} {{ {condition} }};"#
                ),
            );
            for arguments in [json!({"path": "/a"}), json!({"path": "/a", "size": 1})] {
                let call = ask_server(&store, "eng", ("files", "read"), Some(arguments));
                assert_eq!(reason(&call), "evaluation_error", "{condition}");
            }
            let shown = ask_server(&store, "eng", ("files", "read"), None);
            assert!(!shown.decision, "{kind} {condition}");
        }
    }

    /// The tests added for tools that lack an argument change nothing for a tool that has it, whether
    /// the others are declared or not.
    #[test]
    fn a_rule_on_a_server_means_what_it_says_for_a_tool_with_its_arguments() {
        let list = r#"action "files/list" appliesTo { principal: User, resource: McpServer,
            context: { input: { o: { a?: { v: Long }, b?: { v: Long }, c?: { v: Long } } } } };"#;
        let other = r#"action "files/other" appliesTo { principal: User, resource: McpTool,
            context: { input: { q: String } } };"#;
        let default = |name: &str| {
            format!("(if context.input.o has {name} then context.input.o.{name}.v else 0)")
        };
        let sum = ["a", "b", "c"].map(default).join(" + ");
        for others in ["", other] {
            let store = store_with(
                &format!("{VOCABULARY} entity McpServer; {list} {others}"),
                &format!(
                    r#"permit (principal, action, resource);
                       forbid (principal, action, resource == McpServer::"files")
                       when {{ {sum} < 10 }};"#
                ),
            );
            for (o, allowed) in [
                (json!({}), false),
                (json!({"a": {"v": 9}}), false),
                (json!({"c": {"v": 10}}), true),
                (json!({"a": {"v": 5}, "b": {"v": 4}, "c": {"v": 1}}), true),
            ] {
                let call = ask_server(&store, "eng", ("files", "list"), Some(json!({"o": o})));
                assert_eq!(call.decision, allowed, "{o} {call:?}");
            }
            assert!(ask_server(&store, "eng", ("files", "list"), None).decision);
            // The rule does not stop a tool without `o`.
            for tool in ["other", "new"] {
                let call = ask_server(&store, "eng", ("files", tool), Some(json!({"q": "a"})));
                assert!(call.decision, "{tool} {call:?}");
            }
        }
    }

    /// One declared tool can be the group of another one that lacks what the rule reads.
    #[test]
    fn a_rule_used_as_written_for_a_tool_is_not_used_so_for_its_members() {
        let store = store_with(
            &format!(
                r#"{VOCABULARY} entity McpServer;
                   action "files/read" appliesTo {{ principal: User, resource: McpTool,
                     context: {{ input: {{ path: String }} }} }};
                   action "files/preview" in [Action::"files/read"] appliesTo {{
                     principal: User, resource: McpTool, context: {{ input: {{ query: String }} }} }};"#
            ),
            r#"permit (principal, action, resource);
               forbid (principal, action, resource == McpServer::"files")
               when { context.input.path like "*secret*" };"#,
        );
        let ask = |tool, arguments| ask_server(&store, "eng", ("files", tool), Some(arguments));
        assert!(ask("preview", json!({"query": "a"})).decision);
        assert!(ask("read", json!({"path": "/a"})).decision);
        assert!(!ask("read", json!({"path": "/secret"})).decision);
    }

    /// The arguments as a whole can name an entity, such as the user a call is about.
    #[test]
    fn a_tool_may_declare_its_arguments_as_one_entity() {
        let store = store_with(
            r#"entity McpServer;
               action "people/show" appliesTo { principal: User, resource: McpServer,
                 context: { input: User } };"#,
            r#"permit (principal, action == Action::"people/show", resource)
               when { context.input == principal };
               permit (principal, action, resource == McpServer::"docs");"#,
        );
        let ask = |arguments| ask_server(&store, "eng", ("people", "show"), arguments);
        assert!(ask(Some(json!({"type": "User", "id": "issuer|someone"}))).decision);
        assert!(!ask(Some(json!({"type": "User", "id": "issuer|other"}))).decision);
        let wrong = ask(Some(json!({"type": "Team", "id": "issuer|someone"})));
        assert_eq!(reason(&wrong), "invalid_argument");
        assert!(ask(None).decision);
        assert!(ask_server(&store, "eng", ("docs", "any"), Some(json!({"a": 1}))).decision);
    }

    #[test]
    fn the_general_action_cannot_declare_arguments() {
        let load = |context: &str| {
            let mut schema = schema_file();
            schema.text += &format!(
                r#"entity McpServer; entity McpTool in [McpServer];
                   action "call_tool" appliesTo {{ principal: User, resource: McpTool{context} }};"#
            );
            PolicyStore::from_sources(schema, fixture_files())
        };
        let error = load(", context: { input: { archive?: Bool } }").expect_err("no tool has it");
        assert!(error.0.contains("\"<server>/<tool>\""), "{error}");
        for context in ["", ", context: { input: {} }"] {
            load(context).expect("loads");
        }
    }

    /// For a tool with neither argument the rule compares 2 with 3, whatever other tools declare.
    #[test]
    fn a_test_for_one_argument_can_guard_another_one() {
        const RULE: &str = r#"permit (principal, action, resource == McpServer::"files") unless {
            (if context.input has size then context.input.count else 2) > 3 };"#;
        let other = r#"action "files/other" appliesTo { principal: User, resource: McpTool,
            context: { input: { size: Long } } };"#;
        for schema in [
            VOCABULARY.to_owned() + "entity McpServer;",
            format!("{VOCABULARY} entity McpServer; {other}"),
        ] {
            let store = store_with(&schema, RULE);
            let call = ask_server(&store, "eng", ("files", "new"), Some(json!({"a": 1})));
            assert!(call.decision, "{schema} {call:?}");
        }
    }

    /// However deep the field is, a rule that tests for all it reads is asked as written.
    #[test]
    fn a_default_for_a_field_deep_in_the_arguments_is_kept() {
        let schema = r#"entity McpServer;
            action "files/list" appliesTo { principal: User, resource: McpServer,
              context: { input: { options?: { page?: { limit?: { value: Long } } } } } };"#;
        const LIMIT: &str = "(if context.input has options && context.input.options has page &&
            context.input.options.page has limit
            then context.input.options.page.limit.value else 0) < 10";
        for scope in [
            r#"action == Action::"files/list", resource"#,
            r#"action, resource == McpServer::"files""#,
        ] {
            let store = store_with(
                schema,
                &format!(
                    "permit (principal, action, resource);
                     forbid (principal, {scope}) when {{ {LIMIT} }};"
                ),
            );
            for (arguments, allowed) in [
                (json!({}), false),
                (json!({"options": {}}), false),
                (json!({"options": {"page": {}}}), false),
                (json!({"options": {"page": {"limit": {"value": 9}}}}), false),
                (json!({"options": {"page": {"limit": {"value": 10}}}}), true),
            ] {
                let call = ask_server(&store, "eng", ("files", "list"), Some(arguments.clone()));
                assert_eq!(call.decision, allowed, "{arguments} {scope}");
            }
            assert!(ask_server(&store, "eng", ("files", "list"), None).decision);
        }
    }

    /// The default is for the record, and what is read is a field of it.
    #[test]
    fn a_rule_with_a_default_for_an_omitted_record_is_kept() {
        const LIMIT: &str =
            "(if context.input has options then context.input.options.limit else 0) < 10";
        let schema = r#"entity McpServer;
            action "files/list" appliesTo { principal: User, resource: McpServer,
              context: { input: { options?: { limit: Long } } } };
            entity McpTool in [McpServer];
            action "files/find" appliesTo { principal: User, resource: McpTool,
              context: { input: { options?: { depth: Long } } } };"#;
        let permit = format!(
            r#"permit (principal, action, resource == McpServer::"files") when {{ {LIMIT} }};"#
        );
        let forbid = format!(
            r#"permit (principal, action, resource == McpServer::"files");
               forbid (principal, action, resource == McpServer::"files") when {{ {LIMIT} }};"#
        );
        for (rule, when_low) in [(permit, true), (forbid, false)] {
            let store = store_with(schema, &rule);
            for (tool, arguments, low) in [
                ("list", json!({}), Some(true)),
                ("list", json!({"options": {"limit": 9}}), Some(true)),
                ("list", json!({"options": {"limit": 10}}), Some(false)),
                ("find", json!({}), Some(true)),
                // The record is there, and what the rule compares is not: it does not apply.
                ("find", json!({"options": {"depth": 1}}), None),
                ("new", json!({}), Some(true)),
            ] {
                let expected = low.map_or(!when_low, |low| low == when_low);
                let decision = ask_server(&store, "eng", ("files", tool), Some(arguments.clone()));
                assert_eq!(
                    decision.decision, expected,
                    "{tool} {arguments} {rule} {decision:?}"
                );
            }
        }
    }

    /// The service knows the attributes of the caller only. A rule about those of another entity
    /// cannot be decided, and must not be skipped for that.
    #[test]
    fn a_rule_on_a_required_attribute_of_an_unknown_entity_refuses_the_call() {
        let store = store_with(
            r#"entity McpServer; action "files/share" appliesTo { principal: User, resource: McpServer,
                 context: { input: { owner: User } } };"#,
            r#"permit (principal, action, resource == McpServer::"files");
               forbid (principal, action, resource == McpServer::"files")
               when { context.input.owner.roles.contains("guest") };"#,
        );
        for (owner, expected) in [
            ("issuer|someone", "permitted"),
            ("issuer|other", "evaluation_error"),
        ] {
            let arguments = Some(json!({"owner": {"type": "User", "id": owner}}));
            let decision = ask_server(&store, "eng", ("files", "share"), arguments);
            assert_eq!(reason(&decision), expected, "{owner} {decision:?}");
        }
        assert!(ask_server(&store, "eng", ("files", "share"), None).decision);
        // The argument is absent for a tool that does not declare it.
        assert!(ask_server(&store, "eng", ("files", "new"), Some(json!({}))).decision);
    }

    /// A tool can be the group of another one that declares less of the same argument.
    #[test]
    fn a_required_attribute_of_a_group_is_not_asked_of_its_members() {
        let store = store_with(
            &format!(
                r#"{VOCABULARY} entity McpServer;
                   action "files/share" appliesTo {{ principal: User, resource: McpTool,
                     context: {{ input: {{ owner: User }} }} }};
                   action "files/give" in [Action::"files/share"] appliesTo {{
                     principal: User, resource: McpTool,
                     context: {{ input: {{ owner: {{ name: String }} }} }} }};"#
            ),
            r#"permit (principal, action, resource);
               forbid (principal, action, resource == McpServer::"files")
               when { context.input.owner.roles.contains("guest") };"#,
        );
        let ask = |tool, owner: Value| {
            let arguments = Some(json!({"owner": owner}));
            reason(&ask_server(&store, "eng", ("files", tool), arguments)).to_owned()
        };
        assert_eq!(ask("give", json!({"name": "a"})), "permitted");
        let user = |id| json!({"type": "User", "id": id});
        assert_eq!(ask("share", user("issuer|someone")), "permitted");
        assert_eq!(ask("share", user("issuer|other")), "evaluation_error");
    }

    /// Which entity it is, and so what it has, depends on the call.
    #[test]
    fn a_tool_is_shown_for_a_rule_on_an_entity_that_the_arguments_select() {
        for (input, condition, arguments) in [
            (
                "User",
                "context.input has team",
                json!({"type": "User", "id": "issuer|someone"}),
            ),
            (
                "{ owner?: User }",
                r#"(if context.input has owner then context.input.owner else principal)
                   has team"#,
                json!({}),
            ),
            (
                "{ owner?: User }",
                r#"!(if context.input has owner then context.input.owner else principal)
                   .roles.contains("guest")"#,
                json!({}),
            ),
        ] {
            let store = store_with(
                &format!(
                    r#"entity McpServer;
                       action "people/show" appliesTo {{ principal: User, resource: McpServer,
                         context: {{ input: {input} }} }};"#
                ),
                &format!(
                    r#"permit (principal, action == Action::"people/show", resource)
                       when {{ {condition} }};"#
                ),
            );
            let ask = |arguments| ask_server(&store, "eng", ("people", "show"), arguments).decision;
            assert!(ask(Some(arguments)), "{condition}");
            assert!(ask(None), "{condition}");
        }
    }

    /// Tools may declare one argument as different things. What one of them does not declare in it
    /// counts as absent for that tool, and a rule still cannot be got around for the other.
    #[test]
    fn an_attribute_that_only_some_tools_require_counts_as_absent_for_the_others() {
        let group = json!({"type": "Group", "id": "anyone"});
        for (owner, given) in [
            ("{ name?: String }", json!({"name": "anyone"})),
            ("Group", group),
        ] {
            for kind in ["McpServer", "McpTool"] {
                let store = store_with(
                    &format!(
                        r#"{VOCABULARY} entity McpServer; entity Group {{ roles?: Set<String> }};
                           action "files/share" appliesTo {{ principal: User, resource: McpTool,
                             context: {{ input: {{ owner: User }} }} }};
                           action "files/give" appliesTo {{ principal: User, resource: {kind},
                             context: {{ input: {{ owner: {owner} }} }} }};"#
                    ),
                    r#"permit (principal, action, resource);
                       forbid (principal, action == Action::"call_tool", resource)
                       when { context has input && context.input has owner &&
                              context.input.owner.roles.contains("guest") };"#,
                );
                let ask = |tool: &str, owner: &Value| {
                    let arguments = Some(json!({"owner": owner}));
                    let decision = ask_server(&store, "eng", ("files", tool), arguments);
                    reason(&decision).to_owned()
                };
                assert_eq!(ask("give", &given), "permitted", "{owner} {kind}");
                assert_eq!(ask("new", &given), "permitted", "{owner} {kind}");
                for (user, expected) in [
                    ("issuer|someone", "permitted"),
                    ("issuer|other", "evaluation_error"),
                ] {
                    let user = json!({"type": "User", "id": user});
                    assert_eq!(ask("share", &user), expected, "{owner} {kind}");
                }
                for tool in ["give", "share", "new"] {
                    let shown = ask_server(&store, "eng", ("files", tool), None);
                    assert!(shown.decision, "{owner} {kind} {tool} {shown:?}");
                }
            }
        }
    }

    #[test]
    fn a_condition_may_ask_for_a_tool_in_a_server() {
        for schema in [
            String::new(),
            DECLARED.to_owned(),
            format!("{DECLARED}\n{VOCABULARY}"),
        ] {
            for test in [
                r#"resource is McpTool in McpServer::"files""#,
                r#"resource is McpServer in McpServer::"files" && resource != McpTool::"docs/x""#,
            ] {
                let permit = store_with(
                    &schema,
                    &format!(r#"permit (principal, action, resource) when {{ {test} }};"#),
                );
                let forbid = store_with(
                    &schema,
                    &format!(
                        r#"permit (principal, action, resource);
                           forbid (principal, action, resource) when {{ {test} }};"#
                    ),
                );
                for (server, in_files) in [("files", true), ("docs", false)] {
                    for arguments in [None, Some(json!({"path": "/a"}))] {
                        for tool in ["read", "new"] {
                            let ask = |store: &PolicyStore| {
                                ask_server(store, "eng", (server, tool), arguments.clone()).decision
                            };
                            assert_eq!(ask(&permit), in_files, "{server}/{tool} {test}");
                            assert_eq!(ask(&forbid), !in_files, "{server}/{tool} {test}");
                        }
                    }
                }
            }
        }
    }

    fn try_store(schema: &str, policies: &str) -> Result<PolicyStore, LoadError> {
        let mut schema_file = schema_file();
        schema_file.text.push_str(schema);
        PolicyStore::from_sources(schema_file, vec![file("tools.cedar", policies)])
    }

    /// `files/read` with `path` as text, and `files/seek`, for the entity type `seek_is_for`, with
    /// `path` as a number.
    fn two_types_of_path(seek_is_for: &str) -> String {
        only_read_declared()
            + "entity McpTool in [McpServer];"
            + &format!(
                r#"action "files/seek" in [Action::"files"] appliesTo {{
                     principal: User, resource: {seek_is_for},
                     context: {{ input: {{ path: Long }} }} }};"#
            )
    }

    #[test]
    fn a_policy_that_reads_an_argument_two_tools_declare_with_different_types_is_refused() {
        let secret = r#"context.input.path like "*secret*""#;
        for rule in [
            format!(r#"forbid (principal, action, resource) when {{ {secret} }};"#),
            format!(
                r#"forbid (principal, action, resource == McpServer::"files") when {{ {secret} }};"#
            ),
            format!(
                r#"permit (principal, action, resource is McpTool in McpServer::"files")
                   when {{ {secret} }};"#
            ),
            format!(
                r#"forbid (principal, action in Action::"files", resource)
                   when {{ principal in Team::"ops" && !({secret} || context.input has size) }};"#
            ),
        ] {
            let policies = format!(
                r#"@id("all") permit (principal, action, resource == McpServer::"files");
                   @id("p") {rule}"#
            );
            // For a tool declared for the server Cedar refuses it too, as it always did.
            for seek_is_for in ["McpTool", "McpServer"] {
                let error = try_store(&two_types_of_path(seek_is_for), &policies)
                    .expect_err(&rule)
                    .0;
                for part in [
                    "policies/tools.cedar: policy p: it reads the argument \"path\"",
                    "\"files/read\" declares as String",
                    "\"files/seek\" as Long",
                    r#"limit it to the tools it is meant for, such as `action == Action::"files/read"`"#,
                ] {
                    assert!(error.contains(part), "{part}\n{error}");
                }
                assert!(!error.contains("policy all"), "{error}");
            }
        }
    }

    /// The tools of one server do not matter to a rule on another.
    #[test]
    fn a_rule_on_one_server_does_not_clash_with_the_tools_of_another() {
        let schema = two_types_of_path("McpTool").replace("files/seek", "disks/seek");
        let secret = r#"context.input.path like "*secret*""#;
        for (scope, condition) in [
            (r#"resource == McpServer::"files""#, secret.to_owned()),
            (
                "resource is McpServer",
                format!(r#"resource == McpServer::"files" && {secret}"#),
            ),
            (
                "resource is McpServer",
                format!(
                    r#"[McpServer::"files", McpServer::"docs"].contains(resource) && {secret}"#
                ),
            ),
            (
                "resource is McpServer",
                format!(r#"!(resource != McpServer::"files" || !({secret}))"#),
            ),
            (
                r#"resource == McpServer::"files""#,
                format!(r#"resource != McpTool::"files/x" && {secret}"#),
            ),
        ] {
            let rule = format!("forbid (principal, action, {scope}) when {{ {condition} }};");
            let store = store_with(
                &schema,
                &format!("permit (principal, action, resource is McpServer); {rule}"),
            );
            assert!(!warned(&store, "tools.cedar#2", DOES_NOT_FIT), "{rule}");
            for (tool, path, expected) in [
                (("files", "read"), json!("/secret"), false),
                (("files", "read"), json!("/a"), true),
                (("disks", "seek"), json!(3), true),
            ] {
                let decision = ask_server(&store, "eng", tool, Some(json!({"path": path})));
                assert_eq!(decision.decision, expected, "{tool:?} {rule} {decision:?}");
            }
        }
        // A rule on both servers clashes, and the message has a tool of each.
        let error = try_store(
            &schema,
            &format!("forbid (principal, action, resource is McpServer) when {{ {secret} }};"),
        )
        .expect_err("both")
        .0;
        for part in [
            "\"files/read\" declares as String",
            "\"disks/seek\" as Long",
        ] {
            assert!(error.contains(part), "{error}");
        }
    }

    /// What the message about two types says to do, and policies that never read the argument for
    /// both tools.
    #[test]
    fn a_policy_that_reads_the_argument_for_one_of_the_tools_loads() {
        let schema = two_types_of_path("McpTool");
        let secret = r#"context.input.path like "*secret*""#;
        for rule in [
            format!(
                r#"forbid (principal, action == Action::"files/read", resource)
                   when {{ {secret} }};"#
            ),
            format!(
                r#"forbid (principal, action, resource == McpServer::"files")
                   when {{ action == Action::"files/read" && {secret} }};"#
            ),
            format!(
                r#"forbid (principal, action, resource == McpServer::"files")
                   when {{ resource != McpTool::"files/seek" && {secret} }};"#
            ),
            format!(
                r#"forbid (principal, action, resource == McpServer::"files")
                   when {{ resource == McpTool::"files/read" && {secret} }};"#
            ),
        ] {
            let store = store_with(
                &schema,
                &format!(r#"permit (principal, action, resource == McpServer::"files"); {rule}"#),
            );
            let ask = |tool: &str, path: Value| {
                let arguments = Some(json!({"path": path}));
                ask_server(&store, "eng", ("files", tool), arguments).decision
            };
            assert!(!ask("read", json!("/secret")), "{rule}");
            assert!(ask("read", json!("/a")), "{rule}");
            assert!(ask("seek", json!(3)), "{rule}");
        }
        for rule in [
            r#"permit (principal, action, resource == McpServer::"files");"#,
            r#"permit (principal, action, resource in McpServer::"files")
               when { context.input has path };"#,
        ] {
            let store = store_with(&schema, rule);
            for (tool, path) in [("read", json!("/a")), ("seek", json!(3))] {
                let arguments = Some(json!({"path": path}));
                let decision = ask_server(&store, "eng", ("files", tool), arguments);
                assert!(decision.decision, "{tool} {rule} {decision:?}");
            }
        }
        // A tool that only lacks the argument is no reason to refuse the policy.
        store_with(
            &schema.replace("path: Long", "from: Long"),
            &format!(
                r#"forbid (principal, action, resource == McpServer::"files") when {{ {secret} }};"#
            ),
        );
    }

    /// Cedar checks `resource in` against each tool of the server.
    #[test]
    fn a_rule_with_in_that_reads_an_argument_some_tools_lack_says_how_to_write_it() {
        let schema = only_read_declared().replace("resource: McpServer", "resource: McpTool")
            + VOCABULARY
            + r#"action "files/search" appliesTo {
                 principal: User, resource: McpTool, context: { input: { query: String } } };"#;
        let rule = |scope: &str, argument: &str| {
            format!(
                r#"@id("p") forbid (principal, action, resource {scope})
                   when {{ context.input.{argument} like "*secret*" }};"#
            )
        };
        const ADVICE: &str = "not every tool this covers declares the argument";
        for scope in [
            r#"in McpServer::"files""#,
            r#"is McpTool in McpServer::"files""#,
        ] {
            let error = try_store(&schema, &rule(scope, "path")).expect_err(scope).0;
            for part in [
                "policies/tools.cedar: policy p: not every tool",
                r#"write `resource == McpServer::"files"` instead"#,
                "or limit the rule to the tools that declare it",
            ] {
                assert!(error.contains(part), "{part}\n{error}");
            }
            assert_eq!(error.matches(ADVICE).count(), 1, "{error}");
            // It is no help for a misspelled argument.
            let misspelled = try_store(&schema, &rule(scope, "pth")).expect_err(scope).0;
            assert!(!misspelled.contains(ADVICE), "{misspelled}");
        }
        // Following it works.
        store_with(&schema, &rule(r#"== McpServer::"files""#, "path"));
        let limited = rule(r#"in McpServer::"files""#, "path")
            .replace("action,", r#"action == Action::"files/read","#);
        store_with(&schema, &limited);
    }

    #[test]
    fn a_rule_on_an_argument_that_names_the_tool_as_the_resource_says_how_to_write_it() {
        let schema = two_types_of_path("McpTool");
        let rule = |scope: &str, condition: &str| {
            format!("forbid (principal, {scope}) when {{ {condition} }};")
        };
        let hint = r#"write `action == Action::"files/read"` instead"#;
        let by_resource = r#"action, resource == McpTool::"files/read""#;
        let secret = r#"context.input.path like "*secret*""#;
        let error = try_store(&schema, &rule(by_resource, secret)).expect_err("every tool");
        assert!(error.0.contains(hint), "{error}");
        store_with(
            &schema,
            &rule(r#"action == Action::"files/read", resource"#, secret),
        );
        // No advice that would not help: a wrong argument, a wrong type, and a tool nobody declared.
        for (scope, condition) in [
            (by_resource, r#"context.input.pth like "*secret*""#),
            (by_resource, "context.input.path > 3"),
            (r#"action, resource == McpTool::"files/new""#, secret),
        ] {
            let error = try_store(&schema, &rule(scope, condition)).expect_err(condition);
            assert!(!error.0.contains("write `action"), "{error}");
        }
    }

    #[test]
    fn a_policy_that_reads_an_argument_as_a_type_no_tool_declares_is_refused() {
        let error = try_store(
            &two_types_of_path("McpTool")
                .replace("files/read", "files/x")
                .replace("path: String, ", ""),
            r#"@id("p") forbid (principal, action, resource == McpServer::"files")
               when { context.input.path like "*secret*" };"#,
        )
        .expect_err("the only `path` is a number")
        .0;
        for part in [
            "policy p: it cannot read the argument \"path\" of \"files/seek\"",
            "declares it as Long",
        ] {
            assert!(error.contains(part), "{part}\n{error}");
        }
    }

    /// The two tools are found among many, without a check for each.
    #[test]
    fn a_clash_is_found_quickly_in_a_large_schema() {
        let mut schema = two_types_of_path("McpTool");
        for number in 0..1_000 {
            schema.push_str(&format!(
                r#"action "files/other-{number}" appliesTo {{
                     principal: User, resource: McpTool,
                     context: {{ input: {{ size: Long, filter?: {{ path?: String }} }} }} }};"#
            ));
        }
        let started = std::time::Instant::now();
        let error = try_store(
            &schema,
            r#"@id("p") forbid (principal, action, resource == McpServer::"files")
               when { context.input.path like "*secret*" };"#,
        )
        .expect_err("two types")
        .0;
        assert!(error.contains("\"files/seek\" as Long"), "{error}");
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    }

    /// Cedar accepts such a policy because no declared action is about it, so a deployment may
    /// already have one.
    #[test]
    fn a_mistake_in_a_policy_about_tools_nobody_declared_is_named_in_a_warning() {
        let store = store_with(
            "entity McpServer;",
            r#"@id("p") permit (principal, action, resource == McpServer::"files")
               when { principal.typo == "x" };"#,
        );
        assert!(
            warned(&store, "p", DOES_NOT_FIT) && warned(&store, "p", "`typo`"),
            "{:?}",
            store.warnings()
        );
    }

    /// A policy that Cedar accepts as written stays accepted, without a warning about a mistake.
    #[test]
    fn a_policy_that_never_reads_the_argument_for_a_tool_goes_on_loading() {
        let schema = two_types_of_path("McpServer") + r#"action "call_tool";"#;
        for policy in [
            // An action of the deployment's own that has the name `call_tool` and no tools.
            r#"forbid (principal, action == Action::"call_tool", resource)
               when { context.input.path like "*secret*" };"#,
            r#"permit (principal, action, resource)
               when { resource is McpServer
                      && [McpServer::"files", McpServer::"docs"].contains(resource) };"#,
            r#"forbid (principal, action, resource == McpServer::"files")
               when { action == Action::"files/read" && context.input.path like "*secret*" };"#,
            r#"permit (principal, action, resource) when { resource == McpServer::"files" };"#,
        ] {
            let store = store_with(&schema, policy);
            assert!(
                !warned(&store, "tools.cedar#1", DOES_NOT_FIT),
                "{policy} {:?}",
                store.warnings()
            );
        }
    }

    /// A condition with many steps, each a chain of `if` and `else`.
    fn long_conditions() -> [String; 3] {
        let chain = |test: &dyn Fn(usize) -> String| -> String {
            (0..60)
                .map(|step| {
                    let test = test(step);
                    format!(r#"if {test} then principal in Team::"t{step}" else "#)
                })
                .chain(["false".to_owned()])
                .collect()
        };
        let paths = chain(&|step| format!(r#"context.input.path like "/{step}/*""#));
        let sizes =
            chain(&|step| format!("context.input has size && context.input.size == {step}"));
        [format!("({paths}) == true"), paths, sizes]
    }

    fn a_thousand_servers() -> [String; 2] {
        let servers: Vec<String> = (0..1000).map(|n| format!("McpServer::\"s{n}\"")).collect();
        let servers = servers.join(", ");
        [
            format!(r#"resource in [{servers}] && resource != McpTool::"s1/x""#),
            format!(
                r#"resource is McpServer && [{servers}].contains(resource)
                   && resource != McpTool::"s1/x""#
            ),
        ]
    }

    /// Runs `test` with room for deeply nested expressions, which Cedar reads one within the other.
    /// In a build that is not optimized, that takes more than the thread of a test has.
    fn with_a_large_stack(test: fn()) {
        std::thread::Builder::new()
            .stack_size(STACK_BYTES)
            .spawn(test)
            .expect("starts")
            .join()
            .expect("passes");
    }

    /// What the service makes of a policy when it loads grows in step with the policy, by the same
    /// factor for a short and a long one.
    #[test]
    fn changed_policies_stay_in_proportion() {
        with_a_large_stack(|| {
            fn parts(expression: &Value) -> usize {
                1 + children(expression).map(parts).sum::<usize>()
            }
            let (schema, _) =
                schema_str_to_json_with_resolved_types(&format!("{SCHEMA}{DECLARED}"))
                    .expect("schema");
            let schema = ToolSchema::new(schema).expect("completes");
            // Each `if` in the test of the next.
            let nested = |argument: &str| {
                (0..60).fold(argument.to_owned(), |test, step| {
                    format!(r#"(if {test} then principal in Team::"t{step}" else true)"#)
                })
            };
            // Each comparison in the test of an `if` in the next.
            let lists = (0..60).fold("true".to_owned(), |test, _| {
                format!(
                    r#"[resource, McpServer::"docs"].contains(
                         if {test} then McpServer::"files" else McpServer::"docs")"#
                )
            });
            // One part with a default for each of several arguments.
            let defaults = |count: usize| {
                let defaults = (0..count).map(|step| {
                    format!("(if context.input has a{step} then context.input.a{step}.x else 0)")
                });
                format!("{} < 3", defaults.collect::<Vec<_>>().join(" + "))
            };
            let nested = [
                nested(r#"context.input.path like "/a/*""#),
                nested("context.input has path"),
                lists,
                defaults(3),
                defaults(10),
                defaults(40),
            ];
            let conditions = long_conditions().into_iter().chain(a_thousand_servers());
            for condition in conditions.chain(nested) {
                let text = format!("permit (principal, action, resource) when {{ {condition} }};");
                let policies: PolicySet = text.parse().expect("parses");
                let size = |policies: &PolicySet| -> usize {
                    let json = policies
                        .policies()
                        .map(|policy| policy_json(policy).expect("JSON"));
                    json.map(|json| parts(&json)).sum()
                };
                let (about_servers, about_tools) =
                    tool_policies(&schema, &policies).expect("derived");
                for about in [about_servers, about_tools] {
                    for changed in [about.calls, about.could_permit] {
                        assert!(
                            size(&changed) < 40 * size(&policies),
                            "{} from {}",
                            size(&changed),
                            size(&policies)
                        );
                    }
                }
            }
        });
    }

    /// The limit is far above what loading takes, on a busy machine too, and far below what copying
    /// a part of the policy for each step would: that doubles the work with each of 60 steps.
    #[test]
    fn long_policies_load_quickly() {
        with_a_large_stack(|| {
            let started = std::time::Instant::now();
            for condition in long_conditions() {
                let store = store_with(
                    &only_read_declared(),
                    &format!(
                        r#"permit (principal, action, resource == McpServer::"files")
                           when {{ {condition} }};"#
                    ),
                );
                let call = Some(json!({"path": "/59/a", "size": 59}));
                for (team, tool, arguments, expected) in [
                    ("t59", "read", call.clone(), true),
                    ("t58", "read", call.clone(), false),
                    ("t58", "read", None, true),
                    ("t59", "new", None, false),
                ] {
                    let decision = ask_server(&store, team, ("files", tool), arguments);
                    assert_eq!(decision.decision, expected, "{team} {tool}");
                }
            }
            for condition in a_thousand_servers() {
                let store = store_with(
                    "",
                    &format!("permit (principal, action, resource) when {{ {condition} }};"),
                );
                for (tool, expected) in [
                    (("s999", "x"), true),
                    (("s1", "x"), false),
                    (("t", "x"), false),
                ] {
                    assert_eq!(ask_server(&store, "eng", tool, None).decision, expected);
                }
            }
            let took = started.elapsed();
            assert!(took < std::time::Duration::from_secs(120), "{took:?}");
        });
    }

    /// A small generator of the same numbers every time.
    struct Numbers(u64);

    impl Numbers {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % limit as u64).expect("small")
        }
    }

    /// A call of `files/read`, which declares every argument the random policies read.
    #[derive(Clone, Copy)]
    struct Sample {
        eng: bool,
        path: &'static str,
        count: i64,
        size: Option<i64>,
        kind: &'static str,
        note: Option<&'static str>,
        low: Option<i64>,
    }

    impl Sample {
        fn all() -> Vec<Self> {
            let mut samples = Vec::new();
            for number in 0..96 {
                samples.push(Self {
                    eng: number % 2 == 0,
                    path: ["s", "t"][number / 2 % 2],
                    count: [1, 4][number / 4 % 2],
                    size: [None, Some(1), Some(9)][number / 8 % 3],
                    kind: ["a", "b"][number / 24 % 2],
                    note: [None, Some("a")][number / 48],
                    low: [None, Some(1), Some(9)][(number / 8 + number / 2) % 3],
                });
            }
            samples
        }

        fn arguments(self) -> Value {
            let mut arguments = json!({"path": self.path, "count": self.count,
                                       "filter": {"kind": self.kind}});
            if let Some(size) = self.size {
                arguments["size"] = json!(size);
            }
            if let Some(note) = self.note {
                arguments["filter"]["note"] = json!(note);
            }
            if let Some(low) = self.low {
                arguments["range"] = json!({"low": low});
            }
            arguments
        }
    }

    /// What a random condition is made of: Cedar text, what it means for a call of `files/read`,
    /// and what it means for a tool without the arguments, given whether the caller is in `eng`:
    /// nothing if that depends on an argument.
    type Leaf = (&'static str, fn(Sample) -> bool, fn(bool) -> Option<bool>);

    const ON_ARGUMENTS: [Leaf; 14] = [
        (r#"principal in Team::"eng""#, |call| call.eng, Some),
        (
            r#"context.input.path like "s*""#,
            |call| call.path == "s",
            |_| None,
        ),
        (
            "context.input has size",
            |call| call.size.is_some(),
            |_| Some(false),
        ),
        ("context.input has path", |_| true, |_| Some(false)),
        (
            "context.input has size && context.input.size > 5",
            |call| call.size.is_some_and(|size| size > 5),
            |_| Some(false),
        ),
        (
            "(if context.input has size then context.input.size else 0) < 3",
            |call| call.size.unwrap_or(0) < 3,
            |_| Some(true),
        ),
        (
            "(if context.input has range then context.input.range.low else 0) < 3",
            |call| call.low.unwrap_or(0) < 3,
            |_| Some(true),
        ),
        (
            r#"(if context.input.filter has note then context.input.filter.note else "z") == "z""#,
            |call| call.note.is_none(),
            |_| None,
        ),
        // Tests for an argument, and reads it outside that test.
        (
            "(if context.input has count then 3 else 0) < context.input.count",
            |call| call.count > 3,
            |_| None,
        ),
        (
            "(if context.input has size then context.input.count else 2) > 3",
            |call| call.size.is_some() && call.count > 3,
            |_| Some(false),
        ),
        (
            r#"context.input.filter.kind == "a""#,
            |call| call.kind == "a",
            |_| None,
        ),
        ("context.input.filter has kind", |_| true, |_| None),
        (
            "context.input.filter has note",
            |call| call.note.is_some(),
            |_| None,
        ),
        (
            r#"context.input has filter && context.input.filter has note
               && context.input.filter.note == context.input.filter.kind"#,
            |call| call.note == Some(call.kind),
            |_| Some(false),
        ),
    ];

    const ON_THE_TOOL: [Leaf; 17] = [
        (
            r#"[action].contains(Action::"call_tool")"#,
            |_| true,
            |_| Some(true),
        ),
        (
            r#"[Action::"list", Action::"call_tool"].containsAny([action])"#,
            |_| true,
            |_| Some(true),
        ),
        (
            r#"[action, Action::"files/read"].containsAny([Action::"list", Action::"files/read"])"#,
            |_| true,
            |_| Some(true),
        ),
        (
            r#"[action].containsAny([Action::"list", Action::"files/read"])"#,
            |_| true,
            |_| Some(false),
        ),
        (
            r#"[Action::"list", Action::"call_tool"].containsAll([action])"#,
            |_| true,
            |_| Some(true),
        ),
        (
            r#"[resource].containsAny([McpServer::"docs", McpServer::"files"])"#,
            |_| true,
            |_| Some(true),
        ),
        (r#"action == Action::"call_tool""#, |_| true, |_| Some(true)),
        (
            r#"Action::"call_tool" != action"#,
            |_| false,
            |_| Some(false),
        ),
        (
            r#"[Action::"list", Action::"call_tool"].contains(action)"#,
            |_| true,
            |_| Some(true),
        ),
        (
            r#"action == Action::"files/read""#,
            |_| true,
            |_| Some(false),
        ),
        (
            r#"resource == McpServer::"files""#,
            |_| true,
            |_| Some(true),
        ),
        (
            r#"resource != McpServer::"files""#,
            |_| false,
            |_| Some(false),
        ),
        (
            r#"resource in [McpServer::"docs", McpServer::"x"]"#,
            |_| false,
            |_| Some(false),
        ),
        (
            r#"[McpServer::"docs", McpServer::"files"].contains(resource)"#,
            |_| true,
            |_| Some(true),
        ),
        (
            r#"resource == McpTool::"files/read""#,
            |_| true,
            |_| Some(false),
        ),
        (
            r#"resource is McpTool in McpServer::"files""#,
            |_| true,
            |_| Some(true),
        ),
        (r#"resource is McpServer"#, |_| true, |_| Some(true)),
    ];

    enum Condition {
        Leaf(Leaf),
        And(Box<Self>, Box<Self>),
        Or(Box<Self>, Box<Self>),
        Not(Box<Self>),
        If(Box<Self>, Box<Self>, Box<Self>),
        Equals(Box<Self>, &'static str, bool),
        Same(Box<Self>, Box<Self>),
    }

    impl Condition {
        fn random(numbers: &mut Numbers, about_tool: bool, depth: usize) -> Self {
            let pick = if depth == 0 { 0 } else { numbers.below(10) };
            if pick < 4 {
                return Self::Leaf(if about_tool && numbers.below(2) == 0 {
                    ON_THE_TOOL[numbers.below(ON_THE_TOOL.len())]
                } else {
                    ON_ARGUMENTS[numbers.below(ON_ARGUMENTS.len())]
                });
            }
            let mut part = || Box::new(Self::random(numbers, about_tool, depth - 1));
            match pick {
                4 => Self::And(part(), part()),
                5 => Self::Or(part(), part()),
                6 => Self::Not(part()),
                7 => Self::If(part(), part(), part()),
                8 => Self::Same(part(), part()),
                _ => {
                    let part = part();
                    let operator = ["==", "!="][numbers.below(2)];
                    Self::Equals(part, operator, numbers.below(2) == 0)
                }
            }
        }

        fn text(&self) -> String {
            match self {
                Self::Leaf((text, ..)) => format!("({text})"),
                Self::And(a, b) => format!("({} && {})", a.text(), b.text()),
                Self::Or(a, b) => format!("({} || {})", a.text(), b.text()),
                Self::Not(a) => format!("(!{})", a.text()),
                Self::If(a, b, c) => {
                    format!("(if {} then {} else {})", a.text(), b.text(), c.text())
                }
                Self::Equals(a, operator, value) => format!("({} {operator} {value})", a.text()),
                Self::Same(a, b) => format!("({} == {})", a.text(), b.text()),
            }
        }

        fn holds(&self, call: Sample) -> bool {
            match self {
                Self::Leaf((_, holds, _)) => holds(call),
                Self::And(a, b) => a.holds(call) && b.holds(call),
                Self::Or(a, b) => a.holds(call) || b.holds(call),
                Self::Not(a) => !a.holds(call),
                Self::If(a, b, c) if a.holds(call) => b.holds(call),
                Self::If(_, _, c) => c.holds(call),
                Self::Equals(a, operator, value) => {
                    (a.holds(call) == *value) == (*operator == "==")
                }
                Self::Same(a, b) => a.holds(call) == b.holds(call),
            }
        }

        /// What this means for a tool without the arguments, if it is the same whatever they
        /// would be.
        fn without_arguments(&self, eng: bool) -> Option<bool> {
            match self {
                Self::Leaf((_, _, without)) => without(eng),
                Self::And(a, b) => match (a.without_arguments(eng), b.without_arguments(eng)) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (a, b) => Some(a? && b?),
                },
                Self::Or(a, b) => match (a.without_arguments(eng), b.without_arguments(eng)) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (a, b) => Some(a? || b?),
                },
                Self::Not(a) => Some(!a.without_arguments(eng)?),
                Self::If(a, b, c) => {
                    let (b, c) = (b.without_arguments(eng), c.without_arguments(eng));
                    match a.without_arguments(eng) {
                        Some(true) => b,
                        Some(false) => c,
                        None => b.filter(|_| b == c),
                    }
                }
                Self::Equals(a, operator, value) => {
                    Some((a.without_arguments(eng)? == *value) == (*operator == "=="))
                }
                Self::Same(a, b) => Some(a.without_arguments(eng)? == b.without_arguments(eng)?),
            }
        }

        /// Whether some of this is a form that counts as a whole.
        fn has_a_whole(&self) -> bool {
            match self {
                Self::Leaf(_) => false,
                Self::And(a, b) | Self::Or(a, b) => a.has_a_whole() || b.has_a_whole(),
                Self::Not(a) | Self::Equals(a, ..) => a.has_a_whole(),
                Self::If(a, b, c) => {
                    a.ifs_in_tests() >= MAX_IFS_IN_TESTS
                        || [a, b, c].iter().any(|part| part.has_a_whole())
                }
                Self::Same(..) => true,
            }
        }

        fn ifs_in_tests(&self) -> usize {
            match self {
                Self::Leaf((text, ..)) => usize::from(text.contains("(if ")),
                Self::And(a, b) | Self::Or(a, b) | Self::Same(a, b) => {
                    a.ifs_in_tests().max(b.ifs_in_tests())
                }
                Self::Not(a) | Self::Equals(a, ..) => a.ifs_in_tests(),
                Self::If(a, b, c) => {
                    let branches = b.ifs_in_tests().max(c.ifs_in_tests());
                    branches.max(1 + a.ifs_in_tests())
                }
            }
        }
    }

    /// Random policies about `files`, asked about `files/read`, which declares every argument they
    /// read, and two tools that declare none of them, `files/search` and `files/find`.
    #[test]
    fn random_policies_mean_what_they_say() {
        const SCHEMA: &str = r#"entity McpServer; entity McpTool in [McpServer];
            action "call_tool" appliesTo { principal: User, resource: McpTool };
            action "files/read" in [Action::"call_tool"] appliesTo {
              principal: User, resource: McpServer, context: { input: {
                path: String, count: Long, size?: Long, filter: { kind: String, note?: String },
                range?: { low: Long } } } };"#;
        let with_others = format!(
            r#"{SCHEMA}
               action "files/search" in [Action::"call_tool"] appliesTo {{
                 principal: User, resource: McpTool, context: {{ input: {{ query: String }} }} }};
               action "files/find" in [Action::"call_tool"] appliesTo {{
                 principal: User, resource: McpTool,
                 context: {{ input: {{ query: String, filter?: {{ name: String }} }} }} }};
               action "files/pick" in [Action::"call_tool"] appliesTo {{
                 principal: User, resource: McpTool,
                 context: {{ input: {{ query: String, filter: {{ name: String }} }} }} }};"#
        );
        let mut numbers = Numbers(0x5eed_5eed_5eed_5eed);
        let (mut loaded, mut permitted, mut refused, mut predicted) = (0, 0, 0, 0);
        for round in 0..100 {
            let about_tool = round % 2 == 0;
            let permits_all = numbers.below(2) == 0;
            let rules: Vec<(bool, bool, Condition)> = (0..=numbers.below(2))
                .map(|_| {
                    let (permit, when) = (numbers.below(2) == 0, numbers.below(2) == 0);
                    (permit, when, Condition::random(&mut numbers, about_tool, 2))
                })
                .collect();
            let mut text = String::new();
            if permits_all {
                text += r#"permit (principal, action, resource == McpServer::"files");"#;
            }
            for (permit, when, condition) in &rules {
                let _ = write!(
                    text,
                    "\n{} (principal, action, resource == McpServer::\"files\") {} {{ {} }};",
                    if *permit { "permit" } else { "forbid" },
                    if *when { "when" } else { "unless" },
                    condition.text(),
                );
            }
            // Cedar refuses some combinations, such as a comparison of two parts that are never
            // the same.
            let load = |schema: &str| {
                let mut schema_file = schema_file();
                schema_file.text.push_str(schema);
                let loaded = PolicyStore::from_sources(schema_file, vec![file("p.cedar", &text)]);
                // No tool declares an argument with another type here.
                if let Err(error) = &loaded {
                    assert!(!error.0.contains("the argument"), "{text}\n{error}");
                }
                loaded
            };
            let (Ok(before), Ok(after)) = (load(SCHEMA), load(&with_others)) else {
                continue;
            };
            loaded += 1;
            for store in [&before, &after] {
                let problem = |warning: &String| {
                    warning.contains(DOES_NOT_FIT) || warning.contains(NOT_COVERED)
                };
                assert!(!store.warnings().iter().any(problem), "{text}");
            }
            for team in ["eng", "ops"] {
                let ask = |store: &PolicyStore, tool: &str, arguments: Option<Value>| {
                    let decision = ask_server(store, team, ("files", tool), arguments);
                    assert_ne!(reason(&decision), "evaluation_error", "{tool}\n{text}");
                    decision.decision
                };
                let mut usable = false;
                for call in Sample::all() {
                    if call.eng != (team == "eng") {
                        continue;
                    }
                    let applies = |wanted: bool| {
                        rules.iter().any(|(permit, when, condition)| {
                            *permit == wanted && condition.holds(call) == *when
                        })
                    };
                    let expected = (permits_all || applies(true)) && !applies(false);
                    let decision = ask(&after, "read", Some(call.arguments()));
                    assert_eq!(decision, expected, "{team} {}\n{text}", call.arguments());
                    if !about_tool {
                        let cedar = as_written(&after, team, call.arguments());
                        assert_eq!(decision, cedar, "{team} {}\n{text}", call.arguments());
                    }
                    usable |= decision;
                }
                assert!(
                    !usable || ask(&after, "read", None),
                    "{team} hidden\n{text}"
                );

                let query = json!({"query": "a"});
                let call = ask(&after, "search", Some(query.clone()));
                let shown = ask(&after, "search", None);
                assert_eq!(call, shown, "{team} the list and the call\n{text}");
                // A rule applies if it would whatever the arguments that are absent might be.
                if !rules
                    .iter()
                    .any(|(_, _, condition)| condition.has_a_whole())
                {
                    let applies = |wanted: bool| {
                        rules.iter().any(|(permit, when, condition)| {
                            *permit == wanted
                                && condition.without_arguments(team == "eng") == Some(*when)
                        })
                    };
                    let expected = (permits_all || applies(true)) && !applies(false);
                    assert_eq!(call, expected, "{team} without the arguments\n{text}");
                    predicted += 1;
                }
                for arguments in [None, Some(query.clone())] {
                    let undeclared = ask(&before, "search", arguments);
                    assert_eq!(call, undeclared, "{team} declared or not\n{text}");
                }
                // `files/find` has the record but none of its fields that a policy reads. It may be
                // shown for nothing, when a policy depends on whether the record is there.
                let filtered = json!({"query": "a", "filter": {"name": "a"}});
                let some_call = [query, filtered]
                    .into_iter()
                    .any(|arguments| ask(&after, "find", Some(arguments)));
                let shown = ask(&after, "find", None);
                assert!(!some_call || shown, "{team} find hidden\n{text}");
                // Where the record is required, nothing is left open.
                let filtered = json!({"query": "a", "filter": {"name": "a"}});
                assert_eq!(
                    ask(&after, "pick", Some(filtered)),
                    ask(&after, "pick", None),
                    "{team} pick\n{text}"
                );
                if call { permitted += 1 } else { refused += 1 }
            }
        }
        assert!(
            loaded > 80 && permitted > 20 && refused > 20 && predicted > 80,
            "{loaded} {permitted} {refused} {predicted}"
        );
    }

    /// What Cedar itself decides about a call of `files/read` with the policies as written.
    fn as_written(store: &PolicyStore, team: &str, arguments: Value) -> bool {
        let request: crate::authzen::EvaluationRequest = serde_json::from_value(json!({
            "subject": {"type": "user", "id": "issuer|someone",
                        "properties": {"team": team, "roles": []}},
            "action": {"name": "read"},
            "resource": {"type": "mcp_server", "id": "files"},
            "context": {"input": arguments},
        }))
        .expect("request");
        let query = mapping::to_cedar(request.view(), &store.schema).expect("maps");
        let response =
            Authorizer::new().is_authorized(&query.request, &store.policies, &query.entities);
        assert_eq!(response.diagnostics().errors().count(), 0);
        response.decision() == CedarDecision::Allow
    }

    #[test]
    fn a_policy_may_compare_with_many_servers() {
        let servers: Vec<String> = (0..50).map(|n| format!("McpServer::\"s{n}\"")).collect();
        let store = store_with(
            "",
            &format!(
                r#"permit (principal, action, resource)
                   when {{ resource is McpServer && [{}].contains(resource)
                           || resource == McpTool::"docs/x" }};"#,
                servers.join(", ")
            ),
        );
        for (server, tool, expected) in [
            ("s0", "a", true),
            ("s49", "a", true),
            ("docs", "x", true),
            ("docs", "y", false),
        ] {
            assert_eq!(
                ask_server(&store, "eng", (server, tool), None).decision,
                expected,
                "{server}/{tool}"
            );
        }
    }

    #[test]
    fn a_schema_may_list_its_servers() {
        let schema = DECLARED.replace("entity McpServer;", r#"entity McpServer enum ["files"];"#);
        assert_ne!(schema, DECLARED);
        let store = store_with(
            &schema,
            r#"permit (principal, action, resource in McpServer::"files");"#,
        );
        assert!(ask_server(&store, "eng", ("files", "new"), Some(json!({"a": 1}))).decision);
        assert!(
            ask(&store, "eng", &[], "chat", "m", "general", None).context["reason"]
                != "unmappable_request"
        );
    }

    #[test]
    fn a_declared_tool_must_be_on_a_server_the_schema_lists() {
        let load = |schema: &str| {
            let mut schema_file = schema_file();
            schema_file.text.push_str(schema);
            PolicyStore::from_sources(
                schema_file,
                vec![file(
                    "tools.cedar",
                    r#"permit (principal, action, resource in McpServer::"files");"#,
                )],
            )
        };
        let list = |servers: &str| {
            DECLARED.replace(
                "entity McpServer;",
                &format!("entity McpServer enum [{servers}];"),
            )
        };
        let error = load(&list(r#""file""#)).expect_err("the server is misspelled");
        assert!(error.to_string().contains("\"files/read\""), "{error}");
        // The right list, or none, is accepted, and tools nobody declared are as usable as before.
        for schema in [list(r#""docs", "files""#), DECLARED.to_owned()] {
            let store = load(&schema).expect("loads");
            assert!(ask_server(&store, "eng", ("files", "new"), None).decision);
            assert!(ask_server(&store, "eng", ("files", "new"), Some(json!({"a": 1}))).decision);
        }
    }

    #[test]
    fn an_action_that_already_has_the_name_call_tool_keeps_its_meaning() {
        let mut schema = tool_schema();
        schema.text = schema.text.replace(
            "action \"files/read\", \"files/write\" appliesTo",
            "action \"call_tool\";\n\
             action \"files/write\" appliesTo { principal: User, resource: McpServer };\n\
             action \"files/read\" in [Action::\"call_tool\"] appliesTo",
        );
        let store = PolicyStore::from_sources(
            schema,
            vec![file(
                "tools.cedar",
                r#"permit (principal in Team::"eng", action in Action::"call_tool",
                           resource == McpServer::"files");
                   permit (principal in Team::"admin", action, resource in McpServer::"files");"#,
            )],
        )
        .expect("loads");
        assert!(
            store
                .warnings()
                .iter()
                .any(|warning| warning.contains("\"any_call_tool\"")),
            "{:?}",
            store.warnings()
        );
        for (tool, member) in [("read", true), ("write", false), ("new", false)] {
            for arguments in [None, Some(json!({"path": "/a"}))] {
                let ask = |team| ask_tool(&store, team, tool, arguments.clone()).decision;
                assert_eq!(ask("eng"), member, "{tool}");
                assert!(ask("admin"), "{tool}");
            }
        }
    }

    #[test]
    fn a_rule_about_models_does_not_stop_tools() {
        // A schema and policies written for models alone, and then one line for a server.
        let store = store_with(
            "",
            r#"
            permit (principal, action, resource) when { resource.group == "general" };
            forbid (principal, action, resource)
            when { resource.group == "restricted" || principal in Team::"suspended" };
            permit (principal, action, resource in McpServer::"docs");
            "#,
        );
        assert!(ask(&store, "eng", &[], "chat", "m", "general", None).decision);
        assert!(!ask(&store, "eng", &[], "chat", "m", "restricted", None).decision);
        assert!(ask_server(&store, "eng", ("docs", "search"), Some(json!({"q": 1}))).decision);
        let suspended = ask_server(&store, "suspended", ("docs", "search"), None);
        assert_eq!(reason(&suspended), "forbidden");
        assert!(!ask_server(&store, "eng", ("other", "search"), None).decision);
    }

    #[test]
    fn actions_on_mcp_servers_must_name_server_and_tool() {
        for name in ["search", "/search", "files/"] {
            let mut schema = schema_file();
            schema.text.push_str(&format!(
                "entity McpServer;\naction \"{name}\" appliesTo {{ principal: User, resource: McpServer }};\n"
            ));
            let error = PolicyStore::from_sources(schema, fixture_files()).expect_err(name);
            assert!(error.0.contains("<server>/<tool>"), "{error}");
        }
    }

    #[test]
    fn version_is_deterministic_and_tracks_every_input() {
        let base = policy_version(&schema_file(), &fixture_files());
        let mut reversed = fixture_files();
        reversed.reverse();
        assert_eq!(base, policy_version(&schema_file(), &reversed));

        let mut edited = fixture_files();
        edited[0].text.push(' ');
        assert_ne!(base, policy_version(&schema_file(), &edited));

        let mut renamed = fixture_files();
        renamed[0].name = "everyone.cedar".to_owned();
        assert_ne!(base, policy_version(&schema_file(), &renamed));

        let mut schema = schema_file();
        schema.text.push('\n');
        assert_ne!(base, policy_version(&schema, &fixture_files()));
    }

    #[test]
    fn policies_without_an_id_are_named_by_file_and_position() {
        let mut files = fixture_files();
        files.push(file(
            "plain.cedar",
            "permit (principal, action == Action::\"list\", resource);\n\
             forbid (principal, action == Action::\"infer\", resource);",
        ));
        let store = PolicyStore::from_sources(schema_file(), files).expect("valid");
        let mut ids: Vec<&str> = store.policy_ids().collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            [
                "expensive-model-ml-platform",
                "general-models",
                "kserve-no-legacy-server",
                "kserve-researchers",
                "plain.cedar#1",
                "plain.cedar#2",
            ]
        );
    }

    fn load_error(files: Vec<SourceFile>) -> String {
        PolicyStore::from_sources(schema_file(), files)
            .expect_err("loading must fail")
            .0
    }

    #[test]
    fn validation_error_names_file_line_and_policy() {
        let mut files = fixture_files();
        files.push(file(
            "bad.cedar",
            "@id(\"team-check\")\npermit (principal, action == Action::\"chat\", resource)\n  when { principal.team == \"x\" };",
        ));
        let error = load_error(files);
        assert!(
            error.starts_with("policies/bad.cedar:3:10: policy team-check: "),
            "{error}"
        );
        assert!(error.contains("optional attribute `team`"), "{error}");
    }

    #[test]
    fn unknown_action_in_a_policy_stops_loading() {
        let error = load_error(vec![file(
            "typo.cedar",
            "permit (principal, action == Action::\"chatt\", resource);",
        )]);
        assert!(error.starts_with("policies/typo.cedar:1:"), "{error}");
        assert!(error.contains("policy typo.cedar#1"), "{error}");
        assert!(error.contains("unrecognized action"), "{error}");
    }

    #[test]
    fn parse_error_names_the_file() {
        let error = load_error(vec![file(
            "broken.cedar",
            "permit (principal, action, resource",
        )]);
        assert!(error.starts_with("policies/broken.cedar:"), "{error}");
    }

    #[test]
    fn every_problem_is_reported() {
        let error = load_error(vec![
            file("a.cedar", "permit (principal, action, resource"),
            file("b.cedar", "forbid (principal, action, resource"),
        ]);
        assert!(error.contains("policies/a.cedar:"), "{error}");
        assert!(error.contains("policies/b.cedar:"), "{error}");
    }

    #[test]
    fn templates_duplicate_ids_and_empty_sets_are_refused() {
        let error = load_error(vec![file(
            "template.cedar",
            "permit (principal == ?principal, action, resource);",
        )]);
        assert!(
            error.contains("policy templates are not supported"),
            "{error}"
        );

        let error = load_error(vec![
            file(
                "one.cedar",
                "@id(\"same\") permit (principal, action, resource);",
            ),
            file(
                "two.cedar",
                "@id(\"same\") forbid (principal, action, resource);",
            ),
        ]);
        assert!(
            error.starts_with("policies/two.cedar: policy same:"),
            "{error}"
        );

        assert!(load_error(Vec::new()).starts_with("no policy files found"));

        let long = format!(
            "@id(\"{}\") permit (principal, action, resource);",
            "x".repeat(MAX_POLICY_ID_BYTES + 1)
        );
        let error = load_error(vec![file("long.cedar", &long)]);
        assert!(
            error.contains("policy 1: the id is longer than 256 bytes"),
            "{error}"
        );
    }

    #[test]
    fn schema_problems_stop_loading() {
        let mut broken = schema_file();
        broken.text = "entity User {".to_owned();
        let error = PolicyStore::from_sources(broken, fixture_files())
            .expect_err("invalid schema")
            .0;
        assert!(error.starts_with("schema.cedarschema:"), "{error}");

        let mut missing_action = schema_file();
        missing_action.text = SCHEMA.replace("infer, ", "");
        let error = PolicyStore::from_sources(missing_action, vec![file("g.cedar", GENERAL)])
            .expect_err("schema lacks an action")
            .0;
        assert_eq!(
            error,
            "schema.cedarschema: the schema does not declare: action \"infer\" applying to principal User and resource Model"
        );
    }

    #[test]
    fn reads_the_cedar_files_from_a_directory() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let (schema, policies) = read_sources(
            &fixtures.join("schema.cedarschema"),
            &fixtures.join("policies"),
        )
        .expect("fixtures readable");
        assert_eq!(schema.name, "schema.cedarschema");
        let mut names: Vec<&str> = policies.iter().map(|file| file.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["expensive.cedar", "general.cedar", "kserve.cedar"]);

        let missing = read_sources(
            &fixtures.join("nope.cedarschema"),
            &fixtures.join("policies"),
        )
        .expect_err("missing schema");
        assert!(
            missing.0.contains("nope.cedarschema: cannot read"),
            "{missing}"
        );
    }

    #[test]
    fn every_name_ending_in_cedar_is_a_policy_file() {
        for name in ["a.cedar", ".cedar", ".hidden.cedar"] {
            assert!(is_policy_file_name(Path::new(name)), "{name}");
        }
        for name in ["a.cedarschema", "cedar", "a.cedar.bak", "README.md"] {
            assert!(!is_policy_file_name(Path::new(name)), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_policy_file_name_that_is_not_utf8_is_still_a_policy_file() {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"forbid-\xff.cedar");
        assert!(name.to_str().is_none(), "the name must not be valid UTF-8");
        assert!(is_policy_file_name(Path::new(name)));
    }

    #[test]
    fn schema_the_mapping_cannot_satisfy_stops_loading() {
        let mut schema = schema_file();
        schema.text = SCHEMA.replace("group: String,", "group: String,\n  tier: String,");
        let error = PolicyStore::from_sources(schema, vec![file("g.cedar", GENERAL)])
            .expect_err("schema requires an attribute the mapping never sets")
            .0;
        assert!(
            error.starts_with(
                "schema.cedarschema: the schema does not accept the entities this service builds from requests: "
            ),
            "{error}"
        );
        assert!(error.contains("tier"), "{error}");
    }

    #[test]
    fn line_and_column_are_one_based() {
        assert_eq!(line_and_column("ab\ncd", 0), (1, 1));
        assert_eq!(line_and_column("ab\ncd", 4), (2, 2));
        assert_eq!(line_and_column("ab", 99), (1, 3));
    }
}

#[cfg(test)]
mod derived_tests {
    use super::*;

    /// A policy that reads no context is kept exactly as written, however its conditions are
    /// grouped, so a forbid on the caller alone always hides the tool.
    #[test]
    fn a_policy_without_context_is_kept_as_written() {
        let policies: PolicySet = r#"
            @id("deny-contractors")
            forbid (principal, action, resource)
            when { principal has team && (principal.team == "x" && principal.roles.contains("c")) };
            @id("broken")
            permit (principal, action, resource) when { 1 + 9223372036854775807 > 0 };
        "#
        .parse()
        .expect("policies");
        let schema = "entity User in [Team] { team?: String, roles: Set<String> };
            entity Team;";
        let (schema, _) = schema_str_to_json_with_resolved_types(schema).expect("schema");
        let schema = ToolSchema::new(schema).expect("completes");
        let (derived, _) = tool_policies(&schema, &policies).expect("derived");
        assert_eq!(derived.could_permit.policies().count(), 2);
        assert!(derived.loosened.is_empty());
        for policy in policies.policies() {
            assert_eq!(
                derived
                    .could_permit
                    .policy(policy.id())
                    .map(ToString::to_string),
                Some(policy.to_string())
            );
        }
    }
}
