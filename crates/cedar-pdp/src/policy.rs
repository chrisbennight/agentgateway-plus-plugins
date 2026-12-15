//! Loads the Cedar schema and policies, validates them, and answers access questions.
//!
//! Loading is all or nothing: any read, parse, or validation problem is reported with the file,
//! the line and column, and the policy id where known, and the service does not start.
//!
//! # Whether a tool could be permitted
//!
//! A caller is shown an MCP tool only if some arguments could be permitted. That question is
//! decided with a second policy set derived from the loaded one, in which nothing depends on the
//! arguments (the context):
//!
//! - a policy with no condition that reads the context is kept as it is;
//! - a `permit` loses the parts of its conditions that read the context (the terms of a `when`'s
//!   top-level `&&`, and of an `unless`'s top-level `||`), so it applies whenever it could
//!   apply for some arguments; should what is left fail to evaluate, because a term that guarded
//!   it was left out, the permit is skipped;
//! - a `forbid` loses the terms of its conditions that read the context (the terms of a
//!   `when`'s top-level `||`, and of an `unless`'s top-level `&&`), so it applies only when it
//!   applies for every argument; a forbid with a condition that is left empty is left out,
//!   because some arguments may avoid it.
//!
//! So the answer is yes whenever some arguments could be permitted (it may also be yes when the
//! conditions on the arguments can never all hold). It only decides what a caller is shown;
//! every call is decided with the loaded policies and its own arguments.

use std::collections::HashSet;
use std::fmt;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use cedar_policy::{
    Authorizer, Decision as CedarDecision, Effect, EntityTypeName, Policy, PolicyId, PolicySet,
    Schema, ValidationMode, Validator,
};
use miette::Diagnostic;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::authzen::{Decision, Evaluation};
use crate::mapping::{self, ACTIONS};

/// The file extension of policy files read from a policy directory.
pub const POLICY_EXTENSION: &str = "cedar";

/// The most policy ids one decision lists; the first ones in sorted order are kept, and the
/// decision says `policies_truncated` when more decided.
pub const MAX_LISTED_POLICIES: usize = 32;

/// The longest policy id, in bytes. With [`MAX_LISTED_POLICIES`] this keeps every decision a few
/// kilobytes, well inside the size callers accept.
pub const MAX_POLICY_ID_BYTES: usize = 256;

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
    schema: Schema,
    policies: PolicySet,
    /// The policies that decide whether a tool could be permitted (see the module documentation).
    could_permit: PolicySet,
    /// The permits among them that lost conditions.
    loosened: HashSet<PolicyId>,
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
        let result = Validator::new(schema.clone()).validate(&policies, ValidationMode::Strict);
        for error in result.validation_errors() {
            let id = error.policy_id();
            match file_of(id) {
                Some(file) => problems.push(describe(file, Some(id), error)),
                None => problems.push(format!("policy {id}: {error}")),
            }
        }
        for warning in result.validation_warnings() {
            let id = warning.policy_id();
            match file_of(id) {
                Some(file) => warnings.push(describe(file, Some(id), warning)),
                None => warnings.push(format!("policy {id}: {warning}")),
            }
        }
        if !problems.is_empty() {
            return Err(LoadError(problems.join("\n")));
        }
        let CouldPermit {
            policies: could_permit,
            loosened,
        } = could_permit_policies(&policies)?;

        Ok(Self {
            schema,
            policies,
            could_permit,
            loosened,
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
                return self.decision(false, "unmappable_request", Vec::new(), Some(error.message));
            }
        };
        let policies = if query.could_permit {
            &self.could_permit
        } else {
            &self.policies
        };
        let response = self
            .authorizer
            .is_authorized(&query.request, policies, &query.entities);
        let diagnostics = response.diagnostics();

        // Cedar skips a policy that fails to evaluate and decides with the rest. That could
        // turn a failing forbid into an allow, so any evaluation error denies the request. When
        // asking whether a tool could be permitted, a permit that lost conditions can fail where
        // the policy as written would not (the part guarding the rest was left out); skipping
        // it, as Cedar does, only leaves the question to the other permits.
        let mut failed: Vec<String> = diagnostics
            .errors()
            .map(|error| match error {
                cedar_policy::AuthorizationError::PolicyEvaluationError(error) => {
                    error.policy_id().clone()
                }
            })
            .filter(|id| !(query.could_permit && self.loosened.contains(id)))
            .map(|id| id.to_string())
            .collect();
        if !failed.is_empty() {
            failed.sort();
            failed.dedup();
            return self.decision(
                false,
                "evaluation_error",
                failed,
                Some("a policy failed to evaluate".to_owned()),
            );
        }

        let mut determining: Vec<String> = diagnostics.reason().map(ToString::to_string).collect();
        determining.sort();
        match response.decision() {
            CedarDecision::Allow => self.decision(true, "permitted", determining, None),
            CedarDecision::Deny if determining.is_empty() => {
                self.decision(false, "no_permitting_policy", determining, None)
            }
            CedarDecision::Deny => self.decision(false, "forbidden", determining, None),
        }
    }

    fn decision(
        &self,
        allowed: bool,
        reason: &str,
        mut policies: Vec<String>,
        message: Option<String>,
    ) -> Decision {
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

/// The policies that decide whether a tool could be permitted for some arguments (see the module
/// documentation).
fn could_permit_policies(policies: &PolicySet) -> Result<CouldPermit, LoadError> {
    let mut derived = PolicySet::new();
    let mut changed = HashSet::new();
    for policy in policies.policies() {
        let id = policy.id();
        let internal = |what: &dyn fmt::Display| {
            LoadError(format!(
                "policy {id}: cannot derive the policy that decides which tools are shown: {what}"
            ))
        };
        let mut json = policy.to_json().map_err(|error| internal(&error))?;
        let Some(Value::Array(conditions)) = json.get_mut("conditions") else {
            return Err(internal(&"its JSON form has no conditions list"));
        };
        // Decided on what the policy says, never on how its JSON form is grouped: a policy that
        // does not read the context is kept exactly as written.
        if !conditions.iter().any(reads_context) {
            derived
                .add(policy.clone())
                .map_err(|error| internal(&error))?;
            continue;
        }
        let effect = policy.effect();
        let before = conditions.len();
        conditions.retain_mut(|condition| without_context(condition, effect));
        // A forbid that lost a whole condition could be avoided by some arguments.
        if effect == Effect::Forbid && conditions.len() != before {
            continue;
        }
        let changed_policy =
            Policy::from_json(Some(id.clone()), json).map_err(|error| internal(&error))?;
        derived
            .add(changed_policy)
            .map_err(|error| internal(&error))?;
        if effect == Effect::Permit {
            changed.insert(id.clone());
        }
    }
    Ok(CouldPermit {
        policies: derived,
        loosened: changed,
    })
}

/// The policies that decide whether a tool could be permitted, and which of them are permits
/// that lost conditions.
struct CouldPermit {
    policies: PolicySet,
    loosened: HashSet<PolicyId>,
}

/// Changes one `when` or `unless` condition, in Cedar's JSON policy format, so it reads nothing
/// of the context: a permit's condition so the permit applies at least as often, a forbid's so
/// the forbid applies at most as often. A permit's `when` and a forbid's `unless` keep the terms
/// of their top-level `&&` that do not read the context; a permit's `unless` and a forbid's
/// `when` keep those of their top-level `||`. Returns false when nothing is left: a permit then
/// loses the condition, and a forbid is left out.
fn without_context(condition: &mut Value, effect: Effect) -> bool {
    let operator = match (effect, condition.get("kind").and_then(Value::as_str)) {
        (Effect::Permit, Some("when")) | (Effect::Forbid, Some("unless")) => "&&",
        (Effect::Permit, Some("unless")) | (Effect::Forbid, Some("when")) => "||",
        _ => return !reads_context(condition),
    };
    let Some(body) = condition.get_mut("body") else {
        return !reads_context(condition);
    };
    let mut parts = Vec::new();
    split(body.take(), operator, &mut parts);
    parts.retain(|part| !reads_context(part));
    let mut parts = parts.into_iter();
    let Some(first) = parts.next() else {
        return false;
    };
    *body = parts.fold(first, |left, right| {
        let mut joined = Map::new();
        let mut operands = Map::new();
        operands.insert("left".to_owned(), left);
        operands.insert("right".to_owned(), right);
        joined.insert(operator.to_owned(), Value::Object(operands));
        Value::Object(joined)
    });
    true
}

/// The operands of `expression` joined by `operator` at its top level, in order.
fn split(expression: Value, operator: &str, parts: &mut Vec<Value>) {
    match expression {
        Value::Object(mut fields) if fields.len() == 1 && fields.contains_key(operator) => {
            let operands = fields.remove(operator).unwrap_or_default();
            let left = operands.get("left").cloned().unwrap_or_default();
            let right = operands.get("right").cloned().unwrap_or_default();
            split(left, operator, parts);
            split(right, operator, parts);
        }
        other => parts.push(other),
    }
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
    // Every action on McpServer is a tool, named `<server>/<tool>`; any other name could never
    // be asked about, so it is a mistake in the schema.
    let misnamed: Vec<String> = mapping::tool_actions(schema)
        .map(|action| action.id().unescaped().to_owned())
        .filter(|name| {
            !name
                .split_once(mapping::TOOL_SEPARATOR)
                .is_some_and(|(server, tool)| !server.is_empty() && !tool.is_empty())
        })
        .collect();
    if !misnamed.is_empty() {
        return Err(LoadError(format!(
            "{}: actions on McpServer must be named \"<server>/<tool>\": {}",
            file.path,
            misnamed
                .iter()
                .map(|name| format!("{name:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        )));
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
            json!("action is not supported; expected chat, embeddings, messages, infer, or list")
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
    fn overlong_tool_names_are_denied() {
        let store = tool_store(r#"permit (principal, action, resource == McpServer::"files");"#);
        let request: crate::authzen::EvaluationRequest = serde_json::from_value(json!({
            "subject": {"type": "user", "id": "issuer|someone"},
            "action": {"name": "r".repeat(129)},
            "resource": {"type": "mcp_server", "id": "files"},
        }))
        .expect("request");
        assert_eq!(reason(&store.decide(request.view())), "unmappable_request");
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
        // An undeclared tool, or a declared one asked about on another server.
        deny(json!({"subject": subject, "action": {"name": "delete"}, "resource": files}));
        deny(json!({"subject": subject, "action": {"name": "read"},
                    "resource": {"type": "mcp_server", "id": "other"}}));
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
        // Arguments that do not match the declared types.
        for input in [
            json!({}),
            json!({"path": 1}),
            json!({"path": "/a", "size": 1.5}),
            json!({"path": "/a", "mode": "x"}),
        ] {
            deny(
                json!({"subject": subject, "action": {"name": "read"}, "resource": files,
                        "context": {"input": input}}),
            );
        }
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
        let derived = could_permit_policies(&policies).expect("derived");
        assert_eq!(derived.policies.policies().count(), 2);
        assert!(derived.loosened.is_empty());
        for policy in policies.policies() {
            assert_eq!(
                derived
                    .policies
                    .policy(policy.id())
                    .map(ToString::to_string),
                Some(policy.to_string())
            );
        }
    }
}
