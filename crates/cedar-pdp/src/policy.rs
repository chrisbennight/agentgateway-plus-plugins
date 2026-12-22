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
//! own action is not `Action::"call_tool"`, and a tool is not its server. Such a comparison is made
//! as if the call were what the policy names, however it is written: for a tool's own action,
//! `action == Action::"call_tool"` holds, and, in a policy that also names `McpTool`,
//! `resource == McpServer::"x"` holds for that server's tools and `resource is McpServer` for any.
//!
//! So a policy that permits or forbids a server or a tool covers it whether or not the schema
//! declares an action for the tool, and goes on covering it when one is added.
//!
//! A tool without an action of its own is asked about without arguments, and one with an action has
//! only the arguments it declares. A policy that reads something the question does not have (an
//! argument, or an attribute of the resource) counts only as far as it applies whatever that is: in
//! its conditions, each part that reads it is replaced so that the policy applies at most as often.
//!
//! # Whether a tool could be permitted
//!
//! A caller is shown a tool that has its own action only if some arguments could be permitted.
//! That question is decided with a second policy set derived from the loaded one, in which nothing
//! depends on the arguments (the context):
//!
//! - a policy with no condition that reads the context is kept as it is;
//! - in a `permit`, each part of a condition that reads the context is replaced so that the policy
//!   applies whenever it could apply for some arguments;
//! - in a `forbid`, each such part is replaced so that the policy applies only when it applies for
//!   every argument, because otherwise some arguments may avoid it;
//! - a policy that was changed and then fails to evaluate (a part that was replaced decided
//!   first) is skipped, which can only show a tool.
//!
//! So the answer is yes whenever some arguments could be permitted (it may also be yes when the
//! conditions on the arguments can never all hold). It only decides what a caller is shown;
//! every call is decided with the loaded policies and its own arguments.

use std::borrow::Cow;
use std::collections::HashSet;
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

use crate::authzen::{Decision, Evaluation};
use crate::mapping::{self, ACTIONS, ToolQuestion, ToolQuestionKind, ToolSchema};

/// The file extension of policy files read from a policy directory.
pub const POLICY_EXTENSION: &str = "cedar";

/// The most policy ids one decision lists; the first ones in sorted order are kept, and the
/// decision says `policies_truncated` when more decided.
pub const MAX_LISTED_POLICIES: usize = 32;

/// The longest policy id, in bytes. With [`MAX_LISTED_POLICIES`] this keeps every decision a few
/// kilobytes, well inside the size callers accept.
pub const MAX_POLICY_ID_BYTES: usize = 256;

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
        if !problems.is_empty() {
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
                "{}: the action \"{}\" does not apply to McpTool, so a policy that names it covers \
                 only its members; the action of calling any MCP tool is \"{}\"",
                schema_file.path,
                mapping::CALL_TOOL,
                schema.call_tool
            ));
        }
        let (about_servers, about_tools) = tool_policies(&schema, &policies)?;
        for policy in policies.policies() {
            let id = policy.id();
            if policy.effect() == Effect::Forbid
                && (about_servers.partial.contains(id) || about_tools.partial.contains(id))
            {
                let place = file_of(id).map_or("", |file| file.path.as_str());
                warnings.push(format!(
                    "{place}: policy {id}: this forbid reads an argument or attribute that some \
                     MCP tools do not declare; for those tools it applies only as far as it does \
                     not depend on it"
                ));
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
        let asked = match &query.tool {
            None => Ok(vec![(&query.request, Cow::Borrowed(&self.policies))]),
            Some(tool) => self.about_servers.asked(tool).and_then(|about_servers| {
                Ok(vec![
                    (&query.request, about_servers),
                    (&tool.request, self.about_tools.asked(tool)?),
                ])
            }),
        };
        let asked: Vec<(&Request, Cow<'_, PolicySet>)> = match asked {
            Ok(asked) => asked,
            Err(id) => {
                let message = "a policy failed to evaluate".to_owned();
                return self.decision(false, "evaluation_error", vec![id], Some(message));
            }
        };
        // When asking whether a tool could be permitted, a policy that was changed can fail where
        // the policy as written would not (a part that was replaced decided first); skipping it,
        // as Cedar does, can only show a tool, never hide one a caller could call.
        let could_permit = query
            .tool
            .as_ref()
            .is_some_and(|tool| tool.kind == ToolQuestionKind::CouldPermit);
        let skipped = |id: &PolicyId| {
            could_permit
                && (self.about_servers.loosened.contains(id)
                    || self.about_tools.loosened.contains(id))
        };

        // Every policy is in one of the sets, so together the answers are those of one set.
        let (mut failed, mut forbids, mut permits) = (Vec::new(), Vec::new(), Vec::new());
        for (request, policies) in asked {
            let response = self
                .authorizer
                .is_authorized(request, &policies, &query.entities);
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

/// The policies asked about MCP tools, for each kind of question.
#[derive(Default)]
struct ToolPolicies {
    /// Decide a call of a tool with its own action.
    calls: PolicySet,
    /// These decide both too, in Cedar's JSON format. They read something that not every tool with an action
    /// has, so each counts only as far as it does not depend on what the tool or call lacks.
    uneven: Vec<(PolicyId, Value)>,
    /// Decide whether some call of a tool with its own action could be permitted.
    could_permit: PolicySet,
    /// The policies among them whose conditions were changed.
    loosened: HashSet<PolicyId>,
    /// Decide about a tool without an action of its own.
    general: PolicySet,
    /// The policies that count there only as far as they do not depend on what the question lacks.
    partial: HashSet<PolicyId>,
}

impl ToolPolicies {
    /// The policies that decide a question, or the id of one that cannot be used.
    fn asked(&self, question: &ToolQuestion) -> Result<Cow<'_, PolicySet>, String> {
        let policies = match question.kind {
            ToolQuestionKind::General => return Ok(Cow::Borrowed(&self.general)),
            ToolQuestionKind::Call => &self.calls,
            ToolQuestionKind::CouldPermit => &self.could_permit,
        };
        if self.uneven.is_empty() {
            return Ok(Cow::Borrowed(policies));
        }
        let mut policies = policies.clone();
        let lacks = |expression: &Value| {
            reads_absent(expression, &question.context) || reads_resource_attribute(expression)
        };
        for (id, json) in &self.uneven {
            let mut json = json.clone();
            limit_policy(&mut json, Bound::AtMost, &lacks);
            if question.kind == ToolQuestionKind::CouldPermit {
                let bound = Bound::for_some_arguments(&json);
                limit_policy(&mut json, bound, &reads_context);
            }
            Policy::from_json(Some(id.clone()), json)
                .ok()
                .and_then(|policy| policies.add(policy).ok())
                .ok_or_else(|| id.to_string())?;
        }
        Ok(Cow::Owned(policies))
    }
}

/// The policies asked about a tool's server and those asked about the tool itself (see the module
/// documentation).
fn tool_policies(
    schema: &ToolSchema,
    policies: &PolicySet,
) -> Result<(ToolPolicies, ToolPolicies), LoadError> {
    let (mut about_servers, mut about_tools) = (PolicySet::new(), PolicySet::new());
    for policy in policies.policies() {
        let mut json = policy_json(policy)?;
        let names_tools = names_tools(&json);
        let policy = if widen(&mut json, &schema.call_tool, names_tools) {
            Policy::from_json(Some(policy.id().clone()), json)
                .map_err(|error| cannot_derive(policy.id(), &error))?
        } else {
            policy.clone()
        };
        let set = if names_tools {
            &mut about_tools
        } else {
            &mut about_servers
        };
        let id = policy.id().clone();
        set.add(policy)
            .map_err(|error| cannot_derive(&id, &error))?;
    }
    let build = |calls: PolicySet| {
        let unfit = failing(&validate(&schema.general, &calls));
        let (general, partial) = derive(&calls, |policy| {
            Ok(unfit
                .contains(policy.id())
                .then_some((Bound::AtMost, reads_what_a_tool_lacks as fn(&Value) -> bool)))
        })?;
        let not_for_every_tool = failing(&validate(&schema.schema, &calls));
        let (mut even, mut uneven) = (PolicySet::new(), Vec::new());
        for policy in calls.policies() {
            let id = policy.id();
            if not_for_every_tool.contains(id) {
                uneven.push((id.clone(), policy_json(policy)?));
            } else {
                even.add(policy.clone())
                    .map_err(|error| cannot_derive(id, &error))?;
            }
        }
        let (could_permit, mut loosened) = derive(&even, |policy| {
            let json = policy_json(policy)?;
            Ok(json["conditions"]
                .as_array()
                .is_some_and(|conditions| conditions.iter().any(reads_context))
                .then_some((
                    Bound::for_some_arguments(&json),
                    reads_context as fn(&Value) -> bool,
                )))
        })?;
        loosened.extend(uneven.iter().map(|(id, _)| id.clone()));
        Ok(ToolPolicies {
            calls: even,
            uneven,
            could_permit,
            loosened,
            general,
            partial,
        })
    };
    Ok((build(about_servers)?, build(about_tools)?))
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

/// How a policy changes: how often it then applies, whatever the parts for which the function is
/// true turn out to be.
type Change = (Bound, fn(&Value) -> bool);

/// The policies with the conditions of some changed, and which ones were. `change` says how to
/// change a policy, or nothing to keep it exactly as written.
fn derive(
    policies: &PolicySet,
    change: impl Fn(&Policy) -> Result<Option<Change>, LoadError>,
) -> Result<(PolicySet, HashSet<PolicyId>), LoadError> {
    let mut derived = PolicySet::new();
    let mut changed = HashSet::new();
    for policy in policies.policies() {
        let id = policy.id();
        let kept = match change(policy)? {
            None => policy.clone(),
            Some((bound, unknown)) => {
                changed.insert(id.clone());
                let mut json = policy_json(policy)?;
                limit_policy(&mut json, bound, &unknown);
                Policy::from_json(Some(id.clone()), json)
                    .map_err(|error| cannot_derive(id, &error))?
            }
        };
        derived
            .add(kept)
            .map_err(|error| cannot_derive(id, &error))?;
    }
    Ok((derived, changed))
}

/// Whether a policy, in Cedar's JSON policy format, names the entity type of tools.
fn names_tools(policy: &Value) -> bool {
    match policy {
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            (matches!(key.as_str(), "type" | "entity_type")
                && value.as_str() == Some(mapping::MCP_TOOL))
                || names_tools(value)
        }),
        Value::Array(items) => items.iter().any(names_tools),
        _ => false,
    }
}

/// Makes a policy's comparisons with `Action::"call_tool"` (by the name the schema gives it) and,
/// with `servers`, with a server cover what belongs to them (see the module documentation).
/// Returns whether anything changed.
fn widen(policy: &mut Value, call_tool: &str, servers: bool) -> bool {
    let covers_more = |variable: &str, entity: &Value| match variable {
        "action" => *entity == json!({"type": mapping::ACTION, "id": call_tool}),
        "resource" => servers && entity["type"] == mapping::MCP_SERVER,
        _ => false,
    };
    let mut changed = false;
    if servers && policy["resource"]["entity_type"] == mapping::MCP_SERVER {
        policy["resource"]["entity_type"] = json!(mapping::MCP_TOOL);
        changed = true;
    }
    for variable in ["action", "resource"] {
        let scope = &mut policy[variable];
        if scope["op"] == "==" && covers_more(variable, &scope["entity"]) {
            scope["op"] = json!("in");
            changed = true;
        }
    }
    for condition in policy["conditions"].as_array_mut().into_iter().flatten() {
        let body = &mut condition["body"];
        changed |= widen_expression(body, &covers_more);
        if servers {
            changed |= servers_are_tools(body);
        }
    }
    changed
}

/// Changes every `resource is McpServer` in an expression to `resource is McpTool`.
fn servers_are_tools(expression: &mut Value) -> bool {
    let mut changed = false;
    match expression {
        Value::Array(items) => {
            for item in items {
                changed |= servers_are_tools(item);
            }
        }
        Value::Object(fields) => {
            if let Some(is) = fields.get_mut("is")
                && is["left"]["Var"] == "resource"
                && is["entity_type"] == mapping::MCP_SERVER
            {
                is["entity_type"] = json!(mapping::MCP_TOOL);
                changed = true;
            }
            for value in fields.values_mut() {
                changed |= servers_are_tools(value);
            }
        }
        _ => {}
    }
    changed
}

/// Changes every comparison that involves `action` or `resource` and an entity that covers more, so
/// that it is made with that entity in place of the variable when the variable is in the entity.
/// This holds for any way of comparing them, such as `==`, `!=`, or `contains`.
fn widen_expression(expression: &mut Value, covers_more: &dyn Fn(&str, &Value) -> bool) -> bool {
    let mut changed = false;
    if let Value::Object(fields) = &mut *expression {
        for operator in ["&&", "||", "!", "if-then-else"] {
            if let Some(operands) = fields.get_mut(operator).and_then(Value::as_object_mut) {
                for operand in operands.values_mut() {
                    changed |= widen_expression(operand, covers_more);
                }
                return changed;
            }
        }
        // `action in Action::"call_tool"` covers what belongs to the entity already.
        if fields.get("in").is_some_and(|operands| {
            operands["left"]["Var"].is_string() && operands["right"]["Value"].is_object()
        }) {
            return false;
        }
    }
    for variable in ["action", "resource"] {
        if !mentions(expression, &json!({"Var": variable})) {
            continue;
        }
        let mut entities = Vec::new();
        entities_in(expression, &mut entities);
        entities.retain(|entity| covers_more(variable, entity));
        if entities.is_empty() {
            continue;
        }
        let entities: Vec<Value> = entities
            .into_iter()
            .map(|entity| json!({"Value": {"__entity": entity}}))
            .collect();
        let variable = json!({"Var": variable});
        *expression = json!({"if-then-else": {
            "if": {"in": {"left": variable, "right": {"Set": entities}}},
            "then": in_place_of(&variable, &entities, expression),
            "else": expression,
        }});
        changed = true;
    }
    changed
}

/// The expression with the one of `entities` that the variable is in in its place. The list is
/// halved at each step, so that a long one does not make a deeply nested expression.
fn in_place_of(variable: &Value, entities: &[Value], expression: &Value) -> Value {
    if let [entity] = entities {
        let mut named = expression.clone();
        replace(&mut named, variable, entity);
        return named;
    }
    let (first, second) = entities.split_at(entities.len() / 2);
    json!({"if-then-else": {
        "if": {"in": {"left": variable, "right": {"Set": first}}},
        "then": in_place_of(variable, first, expression),
        "else": in_place_of(variable, second, expression),
    }})
}

fn children(expression: &Value) -> Box<dyn Iterator<Item = &Value> + '_> {
    match expression {
        Value::Array(items) => Box::new(items.iter()),
        Value::Object(fields) => Box::new(fields.values()),
        _ => Box::new(std::iter::empty()),
    }
}

fn mentions(expression: &Value, part: &Value) -> bool {
    expression == part || children(expression).any(|child| mentions(child, part))
}

/// The entities an expression names, each once.
fn entities_in(expression: &Value, entities: &mut Vec<Value>) {
    if let Some(entity) = expression.get("__entity") {
        if !entities.contains(entity) {
            entities.push(entity.clone());
        }
        return;
    }
    for child in children(expression) {
        entities_in(child, entities);
    }
}

fn replace(expression: &mut Value, part: &Value, with: &Value) {
    if expression == part {
        *expression = with.clone();
        return;
    }
    match expression {
        Value::Array(items) => items.iter_mut().for_each(|item| replace(item, part, with)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|value| replace(value, part, with)),
        _ => {}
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

/// Changes a policy's conditions so that the policy applies at least or at most as often as it
/// would, whatever the parts for which `unknown` is true turn out to be.
fn limit_policy(policy: &mut Value, bound: Bound, unknown: &dyn Fn(&Value) -> bool) {
    for condition in policy["conditions"].as_array_mut().into_iter().flatten() {
        let bound = if condition["kind"] == "unless" {
            bound.opposite()
        } else {
            bound
        };
        limit(&mut condition["body"], bound, unknown);
    }
}

/// Changes a true-or-false expression, in Cedar's JSON policy format, so that it no longer has the
/// parts for which `unknown` is true, and is true at least or at most as often whatever those parts
/// would have been. Everything else stays in place, so a check such as `principal has team` still
/// guards what follows it.
fn limit(expression: &mut Value, bound: Bound, unknown: &dyn Fn(&Value) -> bool) {
    if !unknown(expression) {
        return;
    }
    if let Value::Object(fields) = &mut *expression {
        for operator in ["&&", "||"] {
            if let Some(operands) = fields.get_mut(operator) {
                limit(&mut operands["left"], bound, unknown);
                limit(&mut operands["right"], bound, unknown);
                return;
            }
        }
        if let Some(not) = fields.get_mut("!") {
            limit(&mut not["arg"], bound.opposite(), unknown);
            return;
        }
        if let Some(choice) = fields.get_mut("if-then-else") {
            limit(&mut choice["then"], bound, unknown);
            limit(&mut choice["else"], bound, unknown);
            if unknown(&choice["if"]) {
                // Either branch may be the one taken, unless the test is certain even so. The
                // first is only looked at when the test could hold, because the test may guard it.
                let (mut could_hold, mut must_hold) = (choice["if"].clone(), choice["if"].clone());
                limit(&mut could_hold, Bound::AtLeast, unknown);
                limit(&mut must_hold, Bound::AtMost, unknown);
                let (first, second) = (choice["then"].take(), choice["else"].take());
                let (either, other) = match bound {
                    Bound::AtMost => ("&&", json!({"||": {"left": must_hold, "right": second}})),
                    Bound::AtLeast => (
                        "||",
                        json!({"&&": {"left": {"!": {"arg": must_hold}}, "right": second}}),
                    ),
                };
                let mut both = Map::new();
                both.insert(either.to_owned(), json!({"left": first, "right": other}));
                choice["if"] = could_hold;
                choice["then"] = Value::Object(both);
                choice["else"] = second;
            }
            return;
        }
    }
    *expression = json!({"Value": bound == Bound::AtLeast});
}

/// Whether a policy condition, in Cedar's JSON policy format, reads the `context` variable.
fn reads_context(expression: &Value) -> bool {
    match expression {
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            (key == "Var" && value.as_str() == Some("context")) || reads_context(value)
        }),
        Value::Array(items) => items.iter().any(reads_context),
        _ => false,
    }
}

/// Whether a policy condition reads something a question about a tool without its own action
/// lacks: the call's arguments, or an attribute of the resource, which no server or tool has.
fn reads_what_a_tool_lacks(expression: &Value) -> bool {
    reads_context(expression) || reads_resource_attribute(expression)
}

/// Whether an expression reads a part of the context that `context`, a call's context in JSON, does
/// not have. Testing for one with `has` does not count.
fn reads_absent(expression: &Value, context: &Value) -> bool {
    match read_from(expression, context) {
        Some(found) => found.is_none(),
        None => children(expression).any(|child| reads_absent(child, context)),
    }
}

/// What `expression` reads from the context, if it is `context` or an attribute of it at any depth:
/// the value, or nothing when the context does not have it.
fn read_from<'a>(expression: &Value, context: &'a Value) -> Option<Option<&'a Value>> {
    if expression["Var"] == "context" {
        return Some(Some(context));
    }
    let access = expression.get(".")?;
    let from = read_from(&access["left"], context)?;
    let name = access["attr"].as_str()?;
    Some(from.and_then(|value| value.get(name)))
}

fn reads_resource_attribute(expression: &Value) -> bool {
    match expression {
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            (key == "." && value["left"]["Var"] == "resource") || reads_resource_attribute(value)
        }),
        Value::Array(items) => items.iter().any(reads_resource_attribute),
        _ => false,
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
            r#"permit (principal, action, resource);
               forbid (principal, action, resource)
               when { [action].contains(Action::"call_tool") };"#,
            r#"permit (principal, action, resource);
               forbid (principal, action, resource)
               when { [Action::"call_tool", Action::"list"].containsAny([action]) };"#,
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
            r#"when { if context.input.path like "*s*" then true
                      else principal.roles.contains("suspended") }"#,
            r#"unless { if principal has team && context.input.path like "*s*"
                        then principal.team == "sales"
                        else !principal.roles.contains("suspended") }"#,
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
