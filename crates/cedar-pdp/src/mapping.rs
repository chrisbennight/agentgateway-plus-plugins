//! Turns an AuthZEN request into a Cedar request and the entities it refers to.
//!
//! The mapping is fixed so that the companion service and policy authors share one vocabulary:
//!
//! | AuthZEN                                   | Cedar                                         |
//! |-------------------------------------------|-----------------------------------------------|
//! | subject `{"type": "user", "id": ...}`     | principal `User::"<id>"`                      |
//! | subject property `team` (string)          | `User.team`, and the user is `in Team::"<team>"` |
//! | subject property `organization` (string)  | `User.organization`, and the user and team are `in Organization::"<org>"` |
//! | subject property `roles` (string array)   | `User.roles` (a set; empty when absent)       |
//! | action `name`                             | `Action::"<name>"`, one of [`ACTIONS`]        |
//! | resource `{"type": "model", "id": ...}`   | resource `Model::"<id>"`                      |
//! | resource property `group` (string)        | `Model.group` (required)                      |
//! | resource property `server` (string)       | `Model.server` (absent on the route check)    |
//!
//! An empty string counts as absent. Other properties and the AuthZEN `context` are ignored; the
//! Cedar context of a model question is always empty.
//!
//! # MCP tool calls
//!
//! A question about an MCP tool names the MCP server as the resource and the tool as the action,
//! as Cedar's own MCP schema generator (`cedar-policy/cedar-for-agents`) does: each tool is a
//! Cedar action whose context holds the call's arguments as `input`, typed by the schema.
//!
//! | AuthZEN                                       | Cedar                                     |
//! |-----------------------------------------------|-------------------------------------------|
//! | resource `{"type": "mcp_server", "id": ...}`  | resource `McpServer::"<server>"`          |
//! | action `name` (the tool, as the server names it) | `Action::"<server>/<tool>"`            |
//! | context `{"input": {...}}` (the arguments)    | context `{input: ...}`, read with the schema's types for that action |
//!
//! The action must be declared in the schema for principal `User` and resource `McpServer`, so
//! a tool nobody declared is always refused. The arguments must match the types the schema
//! declares for the action's `input`; arguments that do not (an argument the schema does not
//! list, a value of another type, or a number with a fraction, which Cedar cannot hold) refuse the
//! call.
//!
//! A question whose context has no `input` (no context, or an empty one) asks whether the tool
//! *could* be permitted for some arguments, which decides whether a caller is shown the tool. It
//! is decided with the policies changed so that no condition can depend on the arguments (see
//! [`crate::policy`]), and never decides a call.
//!
//! Anything that does not fit this mapping is an error, and the caller turns every error into a
//! denial.

use std::collections::{HashMap, HashSet};

use cedar_policy::{
    Context, Entities, Entity, EntityId, EntityTypeName, EntityUid, Request, RestrictedExpression,
    Schema,
};
use serde_json::{Map, Value};

use crate::authzen::{Action, Evaluation, Resource, Subject};

/// The AuthZEN subject type the service accepts.
pub const SUBJECT_TYPE: &str = "user";
/// The AuthZEN resource type of a model question.
pub const RESOURCE_TYPE: &str = "model";
/// The AuthZEN resource type of an MCP tool question.
pub const MCP_SERVER_RESOURCE_TYPE: &str = "mcp_server";
/// What separates the server from the tool in a tool's action id, `<server>/<tool>`. A server name
/// never contains it.
pub const TOOL_SEPARATOR: char = '/';
/// The AuthZEN context member holding a tool call's arguments.
pub const INPUT: &str = "input";
/// The action names the companion service sends. Every one must be declared in the schema.
pub const ACTIONS: [&str; 5] = ["chat", "embeddings", "messages", "infer", "list"];

/// Cedar entity type names used by the mapping.
pub const USER: &str = "User";
pub const TEAM: &str = "Team";
pub const ORGANIZATION: &str = "Organization";
pub const MODEL: &str = "Model";
pub const MCP_SERVER: &str = "McpServer";

/// A Cedar request together with the entities it needs.
#[derive(Debug)]
pub struct CedarQuery {
    pub request: Request,
    pub entities: Entities,
    /// A tool question without arguments: may some arguments be permitted? It is decided with
    /// the policies that leave out every condition on the arguments.
    pub could_permit: bool,
}

/// Why a request could not be mapped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingError {
    /// A fixed explanation built only from constants, never from request values, so every
    /// decision stays small whatever the request contains.
    pub message: String,
    /// Cedar's explanation of a schema mismatch. It can quote request values, so it is only shown
    /// by the startup check, which builds its own sample requests.
    pub schema_detail: Option<String>,
}

impl From<&str> for MappingError {
    fn from(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            schema_detail: None,
        }
    }
}

impl From<String> for MappingError {
    fn from(message: String) -> Self {
        Self {
            message,
            schema_detail: None,
        }
    }
}

fn schema_mismatch(message: &str, error: &dyn std::error::Error) -> MappingError {
    MappingError {
        message: message.to_owned(),
        schema_detail: Some(with_causes(error)),
    }
}

/// Maps an AuthZEN request to Cedar and checks the result against the schema.
pub fn to_cedar(request: Evaluation<'_>, schema: &Schema) -> Result<CedarQuery, MappingError> {
    to_cedar_asked(request, schema, Asked::Alone)
}

/// How a question was asked: alone, or as one entry of a batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    Alone,
    /// One entry of a batch. A tool call (a tool question with arguments) must be asked alone:
    /// entries can share one context, and reading the same large arguments for each of up to
    /// 1,000 entries would cost far more than the request's size suggests.
    InBatch,
}

/// Maps a question asked as `asked` (see [`to_cedar`]).
pub fn to_cedar_asked(
    request: Evaluation<'_>,
    schema: &Schema,
    asked: Asked,
) -> Result<CedarQuery, MappingError> {
    let subject = request.subject;
    if subject.kind != SUBJECT_TYPE {
        return Err("subject type must be \"user\"".into());
    }
    if subject.id.is_empty() {
        return Err("subject id is empty".into());
    }
    let subject_props = subject.properties.as_ref();
    let team = optional_string(subject_props, "subject", "team")?;
    let organization = optional_string(subject_props, "subject", "organization")?;
    let roles = string_list(subject_props, "subject", "roles")?;

    let (user_uid, mut entities) = user_entities(subject, team, organization, &roles)?;
    if request.resource.kind == MCP_SERVER_RESOURCE_TYPE {
        return tool_query(request, schema, user_uid, entities, asked);
    }

    let action_name = request.action.name.as_str();
    if !ACTIONS.contains(&action_name) {
        return Err(
            "action is not supported; expected chat, embeddings, messages, infer, or list".into(),
        );
    }

    let resource = request.resource;
    if resource.kind != RESOURCE_TYPE {
        return Err("resource type must be \"model\" or \"mcp_server\"".into());
    }
    if resource.id.is_empty() {
        return Err("resource id is empty".into());
    }
    let resource_props = resource.properties.as_ref();
    let group = optional_string(resource_props, "resource", "group")?
        .ok_or("resource property \"group\" is required")?;
    let server = optional_string(resource_props, "resource", "server")?;
    let model_uid = uid(MODEL, &resource.id);

    let mut model_attrs = HashMap::from([(
        "group".to_owned(),
        RestrictedExpression::new_string(group.to_owned()),
    )]);
    if let Some(server) = server {
        model_attrs.insert(
            "server".to_owned(),
            RestrictedExpression::new_string(server.to_owned()),
        );
    }
    entities.push(
        Entity::new(model_uid.clone(), model_attrs, HashSet::new())
            .map_err(|error| schema_mismatch("cannot build the model entity", &error))?,
    );

    // Passing the schema checks every attribute type and adds the action entities, so policies
    // can rely on the schema's action groups.
    let entities = Entities::from_entities(entities, Some(schema))
        .map_err(|error| schema_mismatch("entities do not match the schema", &error))?;
    let request = Request::new(
        user_uid,
        uid("Action", action_name),
        model_uid,
        Context::empty(),
        Some(schema),
    )
    .map_err(|error| schema_mismatch("request does not match the schema", &error))?;
    Ok(CedarQuery {
        request,
        entities,
        could_permit: false,
    })
}

/// The user, and their team and organization when given, as entities.
fn user_entities(
    subject: &Subject,
    team: Option<&str>,
    organization: Option<&str>,
    roles: &[&str],
) -> Result<(EntityUid, Vec<Entity>), MappingError> {
    let organization_uid = organization.map(|org| uid(ORGANIZATION, org));
    let team_uid = team.map(|team| uid(TEAM, team));
    let user_uid = uid(USER, &subject.id);

    let mut entities = Vec::with_capacity(4);
    let mut user_attrs = HashMap::from([(
        "roles".to_owned(),
        RestrictedExpression::new_set(
            roles
                .iter()
                .map(|role| RestrictedExpression::new_string((*role).to_owned())),
        ),
    )]);
    let mut user_parents = HashSet::new();
    if let Some(team) = team {
        user_attrs.insert(
            "team".to_owned(),
            RestrictedExpression::new_string(team.to_owned()),
        );
    }
    if let Some(org) = organization {
        user_attrs.insert(
            "organization".to_owned(),
            RestrictedExpression::new_string(org.to_owned()),
        );
    }
    if let Some(team_uid) = &team_uid {
        user_parents.insert(team_uid.clone());
        let team_parents = organization_uid.iter().cloned().collect();
        entities.push(Entity::new_no_attrs(team_uid.clone(), team_parents));
    }
    if let Some(org_uid) = &organization_uid {
        user_parents.insert(org_uid.clone());
        entities.push(Entity::new_no_attrs(org_uid.clone(), HashSet::new()));
    }
    entities.push(
        Entity::new(user_uid.clone(), user_attrs, user_parents)
            .map_err(|error| schema_mismatch("cannot build the user entity", &error))?,
    );
    Ok((user_uid, entities))
}

/// Maps a question about an MCP tool (see the module documentation).
fn tool_query(
    request: Evaluation<'_>,
    schema: &Schema,
    user_uid: EntityUid,
    mut entities: Vec<Entity>,
    asked: Asked,
) -> Result<CedarQuery, MappingError> {
    let server = request.resource.id.as_str();
    if server.is_empty() {
        return Err("resource id is empty".into());
    }
    if server.contains(TOOL_SEPARATOR) {
        return Err("an MCP server name must not contain \"/\"".into());
    }
    let tool = request.action.name.as_str();
    if tool.is_empty() {
        return Err("action name is empty".into());
    }
    let action_uid = uid("Action", &format!("{server}{TOOL_SEPARATOR}{tool}"));
    if !tool_actions(schema).any(|declared| *declared == action_uid) {
        return Err("the tool is not declared in the schema as an action on McpServer".into());
    }
    let input = match request.context {
        None => None,
        Some(context) if context.is_empty() => None,
        Some(context) => match (context.len(), context.get(INPUT)) {
            (1, Some(Value::Object(input))) => Some(input),
            _ => {
                return Err(
                    "the context of a tool question must be empty or hold only the \"input\" object"
                        .into(),
                );
            }
        },
    };
    if input.is_some() && asked == Asked::InBatch {
        return Err("a tool call with arguments must be asked alone, not in a batch".into());
    }

    let server_uid = uid(MCP_SERVER, server);
    entities.push(Entity::new_no_attrs(server_uid.clone(), HashSet::new()));
    let entities = Entities::from_entities(entities, Some(schema))
        .map_err(|error| schema_mismatch("entities do not match the schema", &error))?;
    let request = match input {
        Some(input) => {
            let mut context = Map::new();
            context.insert(INPUT.to_owned(), Value::Object(input.clone()));
            let context =
                Context::from_json_value(Value::Object(context), Some((schema, &action_uid)))
                    .map_err(|error| {
                        schema_mismatch(
                            "the arguments do not match the tool's input in the schema",
                            &error,
                        )
                    })?;
            Request::new(user_uid, action_uid, server_uid, context, Some(schema))
        }
        // The arguments are unknown, so there is no context to check against the schema; the
        // policies this question is decided with never read the context.
        None => Request::new(user_uid, action_uid, server_uid, Context::empty(), None),
    }
    .map_err(|error| schema_mismatch("request does not match the schema", &error))?;
    Ok(CedarQuery {
        request,
        entities,
        could_permit: input.is_none(),
    })
}

/// The actions the schema declares for principal `User` and resource `McpServer`: one per tool.
pub fn tool_actions(schema: &Schema) -> impl Iterator<Item = &EntityUid> {
    // The type names are fixed identifiers defined in this module, so parsing cannot fail.
    let user: EntityTypeName = USER.parse().expect("valid Cedar type name");
    let server: EntityTypeName = MCP_SERVER.parse().expect("valid Cedar type name");
    let declared = schema.entity_types().any(|name| *name == server);
    let actions: Vec<&EntityUid> = if declared {
        schema
            .actions_for_principal_and_resource(&user, &server)
            .collect()
    } else {
        Vec::new()
    };
    actions.into_iter()
}

/// Checks at startup that the schema accepts every shape of request the mapping can produce.
/// Policy validation alone does not catch a schema that, for example, requires a `Model`
/// attribute the mapping never sets; such a schema would deny every request. Each action is tried
/// with the fewest values the mapping allows (no team, organization, roles, or server) and with
/// all of them.
pub fn check_schema_accepts_mapped_entities(schema: &Schema) -> Result<(), String> {
    let text_map = |pairs: &[(&str, Value)]| -> Map<String, Value> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    };
    let cases = [
        (
            "a user with no team, organization, or roles, and a model with no server",
            text_map(&[]),
            text_map(&[("group", Value::from("example-group"))]),
        ),
        (
            "a user with a team, organization, and roles, and a model with a server",
            text_map(&[
                ("team", Value::from("example-team")),
                ("organization", Value::from("example-organization")),
                ("roles", Value::from(vec!["example-role"])),
            ]),
            text_map(&[
                ("group", Value::from("example-group")),
                ("server", Value::from("example-server")),
            ]),
        ),
    ];
    // Every declared tool, asked whether it could be permitted, so the schema must accept the
    // McpServer entity the mapping builds (with no attributes).
    let subject = Subject {
        kind: SUBJECT_TYPE.to_owned(),
        id: "example-user".to_owned(),
        properties: None,
    };
    for tool in tool_actions(schema) {
        let name = tool.id().unescaped();
        let Some((server, tool)) = name.split_once(TOOL_SEPARATOR) else {
            continue;
        };
        let action = Action {
            name: tool.to_owned(),
            properties: None,
        };
        let resource = Resource {
            kind: MCP_SERVER_RESOURCE_TYPE.to_owned(),
            id: server.to_owned(),
            properties: None,
        };
        let request = Evaluation {
            subject: &subject,
            action: &action,
            resource: &resource,
            context: None,
        };
        to_cedar(request, schema).map_err(|error| {
            let detail = error.schema_detail.unwrap_or_default();
            format!("tool action {name:?}: {}: {detail}", error.message)
        })?;
    }
    for (description, subject_properties, resource_properties) in cases {
        let subject = Subject {
            kind: SUBJECT_TYPE.to_owned(),
            id: "example-user".to_owned(),
            properties: Some(subject_properties),
        };
        let resource = Resource {
            kind: RESOURCE_TYPE.to_owned(),
            id: "example-model".to_owned(),
            properties: Some(resource_properties),
        };
        for name in ACTIONS {
            let action = Action {
                name: name.to_owned(),
                properties: None,
            };
            let request = Evaluation {
                subject: &subject,
                action: &action,
                resource: &resource,
                context: None,
            };
            to_cedar(request, schema).map_err(|error| {
                let detail = error.schema_detail.unwrap_or_default();
                format!(
                    "action {name:?} with {description}: {}: {detail}",
                    error.message
                )
            })?;
        }
    }
    Ok(())
}

/// Joins an error with its underlying causes, which carry the detail such as the attribute name.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(inner) = cause {
        let inner_text = inner.to_string();
        if !text.ends_with(&inner_text) {
            text.push_str(": ");
            text.push_str(&inner_text);
        }
        cause = inner.source();
    }
    text
}

fn uid(type_name: &str, id: &str) -> EntityUid {
    // The type names are fixed identifiers defined in this module, so parsing cannot fail.
    let type_name: EntityTypeName = type_name.parse().expect("valid Cedar type name");
    EntityUid::from_type_name_and_id(type_name, EntityId::new(id))
}

/// Reads an optional string property. A missing key, `null`, or an empty string count as absent;
/// any other non-string value is an error.
fn optional_string<'a>(
    properties: Option<&'a Map<String, Value>>,
    owner: &str,
    key: &str,
) -> Result<Option<&'a str>, String> {
    match properties.and_then(|props| props.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(format!("{owner} property {key:?} must be a string")),
    }
}

/// Reads an optional array of strings. A missing key or `null` is an empty list.
fn string_list<'a>(
    properties: Option<&'a Map<String, Value>>,
    owner: &str,
    key: &str,
) -> Result<Vec<&'a str>, String> {
    match properties.and_then(|props| props.get(key)) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .ok_or_else(|| format!("{owner} property {key:?} must contain only strings"))
            })
            .collect(),
        Some(_) => Err(format!(
            "{owner} property {key:?} must be an array of strings"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Schema {
        let text = include_str!("../tests/fixtures/schema.cedarschema");
        Schema::from_cedarschema_str(text)
            .expect("fixture schema")
            .0
    }

    fn request(value: Value) -> crate::authzen::EvaluationRequest {
        serde_json::from_value(value).expect("well-formed AuthZEN request")
    }

    fn full_request() -> Value {
        json!({
            "subject": {"type": "user", "id": "https://idp.example|alice", "properties": {
                "team": "ml-platform", "organization": "acme", "roles": ["researcher", "admin"],
                "ignored": {"nested": true}
            }},
            "action": {"name": "infer"},
            "resource": {"type": "model", "id": "llama-kserve", "properties": {
                "group": "kserve", "server": "kserve-a"
            }},
            "context": {"anything": "is ignored"}
        })
    }

    #[test]
    fn maps_subject_action_and_resource_with_attributes_and_hierarchy() {
        let query = to_cedar(request(full_request()).view(), &schema()).expect("mappable");
        let principal = query.request.principal().expect("known principal");
        assert_eq!(
            principal.to_string(),
            r#"User::"https://idp.example|alice""#
        );
        assert_eq!(
            query.request.action().expect("known action").to_string(),
            r#"Action::"infer""#
        );
        assert_eq!(
            query
                .request
                .resource()
                .expect("known resource")
                .to_string(),
            r#"Model::"llama-kserve""#
        );

        let user = query.entities.get(principal).expect("user entity");
        let user_json = user.to_json_value().expect("user as JSON");
        assert_eq!(user_json["attrs"]["team"], json!("ml-platform"));
        assert_eq!(user_json["attrs"]["organization"], json!("acme"));
        let mut roles: Vec<String> = serde_json::from_value(user_json["attrs"]["roles"].clone())
            .expect("roles is a list of strings");
        roles.sort();
        assert_eq!(roles, ["admin", "researcher"]);

        let team = uid(TEAM, "ml-platform");
        let org = uid(ORGANIZATION, "acme");
        let ancestors: Vec<_> = query
            .entities
            .ancestors(principal)
            .expect("user ancestors")
            .collect();
        assert!(ancestors.contains(&&team));
        assert!(ancestors.contains(&&org));
        let team_ancestors: Vec<_> = query.entities.ancestors(&team).expect("team").collect();
        assert_eq!(team_ancestors, vec![&org]);

        let model = query
            .entities
            .get(query.request.resource().expect("resource"))
            .expect("model entity")
            .to_json_value()
            .expect("model as JSON");
        assert_eq!(
            model["attrs"],
            json!({"group": "kserve", "server": "kserve-a"})
        );
    }

    #[test]
    fn optional_properties_may_be_absent_or_empty() {
        let query = to_cedar(
            request(json!({
                "subject": {"type": "user", "id": "bob"},
                "action": {"name": "chat"},
                "resource": {"type": "model", "id": "general-small",
                             "properties": {"group": "general", "server": ""}}
            }))
            .view(),
            &schema(),
        )
        .expect("mappable");
        let user = query
            .entities
            .get(query.request.principal().expect("principal"))
            .expect("user")
            .to_json_value()
            .expect("JSON");
        assert_eq!(user["attrs"], json!({"roles": []}));
        assert_eq!(user["parents"], json!([]));
        let model = query
            .entities
            .get(query.request.resource().expect("resource"))
            .expect("model")
            .to_json_value()
            .expect("JSON");
        assert_eq!(model["attrs"], json!({"group": "general"}));
    }

    #[test]
    fn unmappable_requests_are_errors() {
        // Each case: a name, a change that breaks the request, and the expected message.
        type Change = fn(&mut Value);
        let cases: Vec<(&str, Change, &str)> = vec![
            (
                "subject type",
                |v| v["subject"]["type"] = json!("service"),
                "subject type must be \"user\"",
            ),
            (
                "empty subject id",
                |v| v["subject"]["id"] = json!(""),
                "subject id is empty",
            ),
            (
                "team not a string",
                |v| v["subject"]["properties"]["team"] = json!(7),
                "subject property \"team\" must be a string",
            ),
            (
                "roles not a list",
                |v| v["subject"]["properties"]["roles"] = json!("admin"),
                "subject property \"roles\" must be an array of strings",
            ),
            (
                "role not a string",
                |v| v["subject"]["properties"]["roles"] = json!(["a", 1]),
                "subject property \"roles\" must contain only strings",
            ),
            (
                "unknown action",
                |v| v["action"]["name"] = json!("delete"),
                "action is not supported",
            ),
            (
                "resource type",
                |v| v["resource"]["type"] = json!("server"),
                "resource type must be \"model\"",
            ),
            (
                "empty resource id",
                |v| v["resource"]["id"] = json!(""),
                "resource id is empty",
            ),
            (
                "missing group",
                |v| v["resource"]["properties"] = json!({}),
                "resource property \"group\" is required",
            ),
            (
                "server not a string",
                |v| v["resource"]["properties"]["server"] = json!(true),
                "resource property \"server\" must be a string",
            ),
        ];
        let schema = schema();
        for (name, change, expected) in cases {
            let mut value = full_request();
            change(&mut value);
            let error = to_cedar(request(value).view(), &schema).expect_err(name);
            assert!(error.message.starts_with(expected), "{name}: got {error:?}");
        }
    }

    #[test]
    fn startup_check_accepts_the_example_schema() {
        assert_eq!(check_schema_accepts_mapped_entities(&schema()), Ok(()));
    }

    #[test]
    fn startup_check_refuses_attributes_the_mapping_cannot_supply() {
        let base = include_str!("../tests/fixtures/schema.cedarschema");
        let cases = [
            // A required attribute the mapping never sets.
            (
                base.replace("group: String,", "group: String,\n  tier: String,"),
                "with a user with no team",
            ),
            // A user attribute the mapping only sometimes sets, declared as required.
            (
                base.replace("team?: String,", "team: String,"),
                "with a user with no team",
            ),
            // No room for the server attribute the mapping sets on server checks.
            (
                base.replace("server?: String,", ""),
                "with a user with a team",
            ),
        ];
        for (text, expected) in cases {
            let schema = Schema::from_cedarschema_str(&text)
                .expect("schema parses")
                .0;
            let error = check_schema_accepts_mapped_entities(&schema).expect_err(&text);
            assert!(error.contains(expected), "{error}");
            assert!(
                error.contains("entities do not match the schema"),
                "{error}"
            );
        }
    }

    #[test]
    fn schema_mismatch_is_an_error() {
        // A schema whose action does not apply to models cannot accept the mapped request.
        let narrow = Schema::from_cedarschema_str(
            "entity Organization; entity Team in [Organization];
             entity User in [Team, Organization] { team?: String, organization?: String, roles: Set<String> };
             entity Model { group: String, server?: String };
             entity Other;
             action chat appliesTo { principal: User, resource: Other };",
        )
        .expect("schema")
        .0;
        let mut value = full_request();
        value["action"]["name"] = json!("chat");
        let error = to_cedar(request(value).view(), &narrow).expect_err("does not match");
        assert!(
            error.message == "request does not match the schema",
            "{error:?}"
        );
    }
}
