//! Request and response shapes of the OpenID AuthZEN Authorization API 1.0.
//!
//! Only the evaluation endpoints are implemented. Unknown fields are ignored, as the specification
//! requires. A body that lacks a field the specification marks as required is rejected as a bad
//! request rather than turned into a decision.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The most evaluations accepted in one batch request. Larger batches are rejected as bad requests
/// so that a single call cannot hold a worker for an unbounded time.
pub const MAX_EVALUATIONS: usize = 1000;

/// The user or machine asking for access.
#[derive(Debug, Clone, Deserialize)]
pub struct Subject {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub properties: Option<Map<String, Value>>,
}

/// The thing being accessed.
#[derive(Debug, Clone, Deserialize)]
pub struct Resource {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub properties: Option<Map<String, Value>>,
}

/// The kind of access being asked for.
#[derive(Debug, Clone, Deserialize)]
pub struct Action {
    pub name: String,
    #[serde(default)]
    pub properties: Option<Map<String, Value>>,
}

/// A single access question: may this subject perform this action on this resource?
#[derive(Debug, Clone, Deserialize)]
pub struct EvaluationRequest {
    pub subject: Subject,
    pub action: Action,
    pub resource: Resource,
    #[serde(default)]
    pub context: Option<Map<String, Value>>,
}

/// One entry of the `evaluations` array. Any field left out is taken from the top level.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EvaluationItem {
    #[serde(default)]
    pub subject: Option<Subject>,
    #[serde(default)]
    pub action: Option<Action>,
    #[serde(default)]
    pub resource: Option<Resource>,
    #[serde(default)]
    pub context: Option<Map<String, Value>>,
}

/// How a batch is evaluated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationsSemantic {
    /// Evaluate every entry and return every decision.
    #[default]
    ExecuteAll,
    /// Stop after the first denial; the denial is the last entry returned.
    DenyOnFirstDeny,
    /// Stop after the first permit; the permit is the last entry returned.
    PermitOnFirstPermit,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EvaluationsOptions {
    #[serde(default)]
    pub evaluations_semantic: Option<EvaluationsSemantic>,
}

/// The body of the batch endpoint. The top-level fields are defaults for every entry.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EvaluationsRequest {
    #[serde(default)]
    pub subject: Option<Subject>,
    #[serde(default)]
    pub action: Option<Action>,
    #[serde(default)]
    pub resource: Option<Resource>,
    #[serde(default)]
    pub context: Option<Map<String, Value>>,
    #[serde(default)]
    pub evaluations: Option<Vec<EvaluationItem>>,
    #[serde(default)]
    pub options: Option<EvaluationsOptions>,
}

/// One access question, borrowing its parts from the parsed body. Batch entries share the
/// top-level defaults through these references instead of copying them, so a large default
/// context costs nothing per entry.
#[derive(Debug, Clone, Copy)]
pub struct Evaluation<'a> {
    pub subject: &'a Subject,
    pub action: &'a Action,
    pub resource: &'a Resource,
    pub context: Option<&'a Map<String, Value>>,
}

impl EvaluationRequest {
    /// Borrows this request as an [`Evaluation`].
    pub fn view(&self) -> Evaluation<'_> {
        Evaluation {
            subject: &self.subject,
            action: &self.action,
            resource: &self.resource,
            context: self.context.as_ref(),
        }
    }
}

/// What the batch endpoint was asked to do once defaults are applied.
#[derive(Debug, Clone)]
pub enum ExpandedRequest<'a> {
    /// No `evaluations` array, or an empty one: behave exactly like the single endpoint.
    Single(Evaluation<'a>),
    /// One question per entry, in the order given.
    Batch {
        entries: Vec<Evaluation<'a>>,
        semantic: EvaluationsSemantic,
    },
}

impl EvaluationsRequest {
    /// Applies the top-level defaults to every entry without copying them. Returns a message
    /// suitable for a 400 response when an entry is missing a required field and no default
    /// supplies it; every entry is checked before any is evaluated, because such a request is
    /// malformed as a whole.
    pub fn expand(&self) -> Result<ExpandedRequest<'_>, String> {
        let semantic = self
            .options
            .as_ref()
            .and_then(|options| options.evaluations_semantic)
            .unwrap_or_default();
        let items = self.evaluations.as_deref().unwrap_or_default();
        if items.is_empty() {
            return Ok(ExpandedRequest::Single(Evaluation {
                subject: self
                    .subject
                    .as_ref()
                    .ok_or("missing required field: subject")?,
                action: self
                    .action
                    .as_ref()
                    .ok_or("missing required field: action")?,
                resource: self
                    .resource
                    .as_ref()
                    .ok_or("missing required field: resource")?,
                context: self.context.as_ref(),
            }));
        }
        if items.len() > MAX_EVALUATIONS {
            return Err(format!(
                "too many evaluations: {} (the limit is {MAX_EVALUATIONS})",
                items.len()
            ));
        }
        let entries = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let missing = |field: &str| {
                    format!(
                        "evaluations[{index}] has no {field} and the request has no top-level {field}"
                    )
                };
                Ok(Evaluation {
                    subject: item
                        .subject
                        .as_ref()
                        .or(self.subject.as_ref())
                        .ok_or_else(|| missing("subject"))?,
                    action: item
                        .action
                        .as_ref()
                        .or(self.action.as_ref())
                        .ok_or_else(|| missing("action"))?,
                    resource: item
                        .resource
                        .as_ref()
                        .or(self.resource.as_ref())
                        .ok_or_else(|| missing("resource"))?,
                    context: item.context.as_ref().or(self.context.as_ref()),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(ExpandedRequest::Batch { entries, semantic })
    }
}

/// Fields that the specification defines as JSON objects, checked by [`check_shape`].
const OBJECT_FIELDS: [&str; 4] = ["subject", "action", "resource", "context"];

/// Checks that the body and every field the specification defines as an object really are JSON
/// objects. Serde's derived parsers would also accept a JSON array in place of a struct, reading
/// fields by position, so this runs before them.
pub fn check_shape(body: &Value) -> Result<(), String> {
    let Value::Object(top) = body else {
        return Err("expected a JSON object".to_owned());
    };
    check_object_fields(top, "")?;
    if !matches!(
        top.get("options"),
        None | Some(Value::Null | Value::Object(_))
    ) {
        return Err("options must be a JSON object".to_owned());
    }
    if let Some(Value::Array(items)) = top.get("evaluations") {
        for (index, item) in items.iter().enumerate() {
            let Value::Object(item) = item else {
                return Err(format!("evaluations[{index}] must be a JSON object"));
            };
            check_object_fields(item, &format!("evaluations[{index}]."))?;
        }
    }
    Ok(())
}

fn check_object_fields(object: &Map<String, Value>, prefix: &str) -> Result<(), String> {
    for field in OBJECT_FIELDS {
        if !matches!(
            object.get(field),
            None | Some(Value::Null | Value::Object(_))
        ) {
            return Err(format!("{prefix}{field} must be a JSON object"));
        }
    }
    Ok(())
}

/// The answer to one access question.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Decision {
    pub decision: bool,
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub context: Map<String, Value>,
}

/// The answer to a batch, in the same order as the request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvaluationsResponse {
    pub evaluations: Vec<Decision>,
}

/// The PDP metadata document served at `/.well-known/authzen-configuration`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Metadata {
    pub policy_decision_point: String,
    pub access_evaluation_endpoint: String,
    pub access_evaluations_endpoint: String,
}

impl Metadata {
    /// Builds the metadata from the PDP identifier, the base URL callers use to reach this
    /// service. The specification requires an `https` URL with no query or fragment; plain `http`
    /// is accepted for private networks, and the caller is expected to warn about it.
    pub fn new(pdp_url: &str) -> Result<Self, String> {
        // User information such as "user:password@" would be published in the metadata and
        // could end up in logs, so it is refused. The message does not repeat the URL for the
        // same reason. An "@" anywhere else would be in a path, query, or fragment, which are
        // refused anyway.
        if pdp_url.contains('@') {
            return Err(
                "PDP URL must not contain user information (a user name or password before @)"
                    .to_owned(),
            );
        }
        let base = pdp_url.trim_end_matches('/');
        let rest = base
            .strip_prefix("https://")
            .or_else(|| base.strip_prefix("http://"))
            .ok_or_else(|| format!("PDP URL {pdp_url:?} must start with https:// or http://"))?;
        if rest.is_empty() || rest.starts_with('/') {
            return Err(format!("PDP URL {pdp_url:?} has no host"));
        }
        // The endpoints and the metadata document are served at the root, so a path in the
        // identifier would advertise URLs this service does not answer.
        if rest.contains('/') {
            return Err(format!(
                "PDP URL {pdp_url:?} must not have a path; use the scheme, host, and port only"
            ));
        }
        if rest.contains(['?', '#']) {
            return Err(format!(
                "PDP URL {pdp_url:?} must not have a query or fragment"
            ));
        }
        if rest.contains(char::is_whitespace) {
            return Err(format!("PDP URL {pdp_url:?} must not contain spaces"));
        }
        Ok(Self {
            policy_decision_point: base.to_owned(),
            access_evaluation_endpoint: format!("{base}/access/v1/evaluation"),
            access_evaluations_endpoint: format!("{base}/access/v1/evaluations"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> EvaluationsRequest {
        serde_json::from_value(value).expect("valid batch request")
    }

    #[test]
    fn defaults_fill_missing_fields_and_entries_override_them() {
        let request = parse(json!({
            "subject": {"type": "user", "id": "alice"},
            "action": {"name": "chat"},
            "context": {"a": 1},
            "evaluations": [
                {"resource": {"type": "model", "id": "m1"}},
                {"action": {"name": "infer"}, "resource": {"type": "model", "id": "m2"},
                 "context": {"b": 2}},
                {"subject": {"type": "user", "id": "bob"}, "resource": {"type": "model", "id": "m3"}}
            ]
        }));
        let ExpandedRequest::Batch { entries, semantic } = request.expand().unwrap() else {
            panic!("expected a batch");
        };
        assert_eq!(semantic, EvaluationsSemantic::ExecuteAll);
        let summary: Vec<_> = entries
            .iter()
            .map(|r| {
                (
                    r.subject.id.as_str(),
                    r.action.name.as_str(),
                    r.resource.id.as_str(),
                    r.context.cloned().map(Value::Object),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("alice", "chat", "m1", Some(json!({"a": 1}))),
                ("alice", "infer", "m2", Some(json!({"b": 2}))),
                ("bob", "chat", "m3", Some(json!({"a": 1}))),
            ]
        );
    }

    #[test]
    fn missing_field_without_default_is_a_bad_request() {
        let request = parse(json!({
            "action": {"name": "chat"},
            "evaluations": [
                {"subject": {"type": "user", "id": "alice"}, "resource": {"type": "model", "id": "m1"}},
                {"resource": {"type": "model", "id": "m2"}}
            ]
        }));
        let error = request.expand().unwrap_err();
        assert_eq!(
            error,
            "evaluations[1] has no subject and the request has no top-level subject"
        );
    }

    #[test]
    fn empty_or_absent_evaluations_behave_like_a_single_request() {
        for evaluations in [json!([]), Value::Null] {
            let request = parse(json!({
                "subject": {"type": "user", "id": "alice"},
                "action": {"name": "chat"},
                "resource": {"type": "model", "id": "m1"},
                "evaluations": evaluations,
            }));
            assert!(matches!(
                request.expand().unwrap(),
                ExpandedRequest::Single(_)
            ));
        }
        let missing = parse(json!({"subject": {"type": "user", "id": "alice"}}));
        assert_eq!(
            missing.expand().unwrap_err(),
            "missing required field: action"
        );
    }

    #[test]
    fn too_many_evaluations_is_a_bad_request() {
        let item = json!({"resource": {"type": "model", "id": "m"}});
        let request = parse(json!({
            "subject": {"type": "user", "id": "alice"},
            "action": {"name": "chat"},
            "evaluations": vec![item; MAX_EVALUATIONS + 1],
        }));
        assert!(
            request
                .expand()
                .unwrap_err()
                .starts_with("too many evaluations")
        );
    }

    #[test]
    fn semantics_parse_and_unknown_values_are_rejected() {
        let request = parse(json!({
            "subject": {"type": "user", "id": "alice"},
            "action": {"name": "chat"},
            "options": {"evaluations_semantic": "deny_on_first_deny", "other": true},
            "evaluations": [{"resource": {"type": "model", "id": "m"}}],
        }));
        let ExpandedRequest::Batch { semantic, .. } = request.expand().unwrap() else {
            panic!("expected a batch");
        };
        assert_eq!(semantic, EvaluationsSemantic::DenyOnFirstDeny);
        let unknown: Result<EvaluationsRequest, _> =
            serde_json::from_value(json!({"options": {"evaluations_semantic": "maybe"}}));
        assert!(unknown.is_err());
    }

    #[test]
    fn batch_entries_borrow_defaults_instead_of_copying_them() {
        // A large default context shared by many entries must not be copied per entry: every
        // entry points at the single parsed copy.
        let big_context: Map<String, Value> = (0..1000)
            .map(|i| (format!("key{i}"), json!("x".repeat(100))))
            .collect();
        let request = parse(json!({
            "subject": {"type": "user", "id": "alice", "properties": {"roles": ["a", "b"]}},
            "action": {"name": "chat"},
            "context": big_context,
            "evaluations": vec![json!({"resource": {"type": "model", "id": "m"}}); MAX_EVALUATIONS],
        }));
        let ExpandedRequest::Batch { entries, .. } = request.expand().unwrap() else {
            panic!("expected a batch");
        };
        assert_eq!(entries.len(), MAX_EVALUATIONS);
        let top_context = request.context.as_ref().expect("context");
        let top_subject = request.subject.as_ref().expect("subject");
        let items = request.evaluations.as_ref().expect("evaluations");
        for (entry, item) in entries.iter().zip(items) {
            assert!(std::ptr::eq(entry.context.expect("context"), top_context));
            assert!(std::ptr::eq(entry.subject, top_subject));
            assert!(std::ptr::eq(
                entry.resource,
                item.resource.as_ref().expect("resource")
            ));
        }
    }

    #[test]
    fn shape_check_requires_objects_where_the_specification_says_object() {
        let ok = json!({
            "subject": {"type": "user", "id": "alice"}, "action": {"name": "chat"},
            "resource": {"type": "model", "id": "m"}, "context": {}, "options": {},
            "evaluations": [{"context": null}, {"resource": {"type": "model", "id": "n"}}]
        });
        assert_eq!(check_shape(&ok), Ok(()));
        assert_eq!(
            check_shape(&json!([])),
            Err("expected a JSON object".to_owned())
        );
        for field in ["subject", "action", "resource", "context", "options"] {
            let mut top = ok.clone();
            top[field] = json!(["user", "alice"]);
            assert_eq!(
                check_shape(&top),
                Err(format!("{field} must be a JSON object")),
                "top-level {field}"
            );
        }
        for field in ["subject", "action", "resource", "context"] {
            let mut nested = ok.clone();
            nested["evaluations"][1][field] = json!(["model", "n"]);
            assert_eq!(
                check_shape(&nested),
                Err(format!("evaluations[1].{field} must be a JSON object")),
                "nested {field}"
            );
        }
        let mut item_array = ok.clone();
        item_array["evaluations"][0] = json!([{"type": "model", "id": "m"}]);
        assert_eq!(
            check_shape(&item_array),
            Err("evaluations[0] must be a JSON object".to_owned())
        );
    }

    #[test]
    fn metadata_refuses_user_information_without_repeating_it() {
        for url in [
            "https://user:secret@pdp.example.com",
            "https://user@pdp.example.com",
            "http://user:secret@pdp.example.com:8180/",
        ] {
            let error = Metadata::new(url).expect_err(url);
            assert!(error.contains("user information"), "{error}");
            assert!(
                !error.contains("secret") && !error.contains("user@"),
                "{error}"
            );
        }
    }

    #[test]
    fn metadata_lists_both_endpoints_under_the_identifier() {
        let metadata = Metadata::new("https://pdp.example.com/").unwrap();
        assert_eq!(
            serde_json::to_value(&metadata).unwrap(),
            json!({
                "policy_decision_point": "https://pdp.example.com",
                "access_evaluation_endpoint": "https://pdp.example.com/access/v1/evaluation",
                "access_evaluations_endpoint": "https://pdp.example.com/access/v1/evaluations",
            })
        );
    }

    #[test]
    fn metadata_rejects_bad_identifiers() {
        for bad in [
            "pdp.example.com",
            "ftp://pdp.example.com",
            "https://",
            "https://pdp.example.com/?x=1",
            "https://pdp.example.com/#top",
            "https://pdp.example.com/pdp",
        ] {
            assert!(Metadata::new(bad).is_err(), "{bad} should be rejected");
        }
    }
}
