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

/// What the batch endpoint was asked to do once defaults are applied.
#[derive(Debug, Clone)]
pub enum ExpandedRequest {
    /// No `evaluations` array, or an empty one: behave exactly like the single endpoint.
    Single(Box<EvaluationRequest>),
    /// One request per entry, in the order given.
    Batch {
        requests: Vec<EvaluationRequest>,
        semantic: EvaluationsSemantic,
    },
}

impl EvaluationsRequest {
    /// Applies the top-level defaults to every entry. Returns a message suitable for a 400
    /// response when an entry is missing a required field and no default supplies it.
    pub fn expand(self) -> Result<ExpandedRequest, String> {
        let semantic = self
            .options
            .and_then(|options| options.evaluations_semantic)
            .unwrap_or_default();
        let items = self.evaluations.unwrap_or_default();
        if items.is_empty() {
            let subject = self.subject.ok_or("missing required field: subject")?;
            let action = self.action.ok_or("missing required field: action")?;
            let resource = self.resource.ok_or("missing required field: resource")?;
            return Ok(ExpandedRequest::Single(Box::new(EvaluationRequest {
                subject,
                action,
                resource,
                context: self.context,
            })));
        }
        if items.len() > MAX_EVALUATIONS {
            return Err(format!(
                "too many evaluations: {} (the limit is {MAX_EVALUATIONS})",
                items.len()
            ));
        }
        let requests = items
            .into_iter()
            .enumerate()
            .map(|(index, item)| {
                let missing = |field: &str| {
                    format!(
                        "evaluations[{index}] has no {field} and the request has no top-level {field}"
                    )
                };
                Ok(EvaluationRequest {
                    subject: item
                        .subject
                        .or_else(|| self.subject.clone())
                        .ok_or_else(|| missing("subject"))?,
                    action: item
                        .action
                        .or_else(|| self.action.clone())
                        .ok_or_else(|| missing("action"))?,
                    resource: item
                        .resource
                        .or_else(|| self.resource.clone())
                        .ok_or_else(|| missing("resource"))?,
                    context: item.context.or_else(|| self.context.clone()),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(ExpandedRequest::Batch { requests, semantic })
    }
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
        let ExpandedRequest::Batch { requests, semantic } = request.expand().unwrap() else {
            panic!("expected a batch");
        };
        assert_eq!(semantic, EvaluationsSemantic::ExecuteAll);
        let summary: Vec<_> = requests
            .iter()
            .map(|r| {
                (
                    r.subject.id.as_str(),
                    r.action.name.as_str(),
                    r.resource.id.as_str(),
                    r.context.clone().map(Value::Object),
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
