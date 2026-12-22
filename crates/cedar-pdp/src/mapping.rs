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
//! A question about an MCP tool names the MCP server as the resource and the tool as the action.
//! In Cedar the tool is an entity that belongs to its server, so a policy that permits or forbids
//! a server covers its tools, and nobody has to declare a tool before a policy can permit it.
//!
//! | AuthZEN                                          | Cedar                                    |
//! |--------------------------------------------------|------------------------------------------|
//! | resource `{"type": "mcp_server", "id": ...}`     | `McpServer::"<server>"`                  |
//! | action `name` (the tool, as the server names it) | resource `McpTool::"<server>/<tool>"`, in its server |
//! | context `{"input": {...}}` (the arguments)       | context `{input: ...}`: the declared arguments only |
//!
//! The action is `Action::"call_tool"`, unless the schema declares an action of the tool's own,
//! `Action::"<server>/<tool>"`, so that a policy can read the call's arguments. Such an action
//! also counts as `call_tool`. Only the arguments it declares are looked at (see
//! [`crate::arguments`]); one of another type refuses the call.
//!
//! [`ToolSchema`] adds this vocabulary to a schema that does not declare it, so a schema needs no
//! change to use it.
//!
//! Policies can also be written about the server alone (`resource == McpServer::"docs"`), so each
//! question has two forms: one whose resource is the tool, and one whose resource is its server.
//! [`crate::policy`] says which policies are asked which.
//!
//! A question whose context has no `input` (no context, or an empty one) asks whether the tool
//! *could* be permitted for some arguments, which decides whether a caller is shown the tool. It
//! never decides a call.
//!
//! Anything that does not fit this mapping is an error, and the caller turns every error into a
//! denial.

use std::collections::{HashMap, HashSet};

use cedar_policy::{
    Context, Entities, Entity, EntityId, EntityTypeName, EntityUid, Request, RestrictedExpression,
    Schema,
};
use serde_json::{Map, Value, json};

use crate::arguments::{self, Declarations, DeclaredArguments};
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
/// The member of the context of [`ToolQuestionKind::CouldPermit`] with the arguments every call of
/// the tool has. No policy names it.
pub const REQUIRED_INPUT: &str = "required input";
/// The action names the companion service sends. Every one must be declared in the schema.
pub const ACTIONS: [&str; 11] = [
    "chat",
    "responses",
    "speech",
    "realtime",
    "transcribe",
    "generate_image",
    "edit_image",
    "embeddings",
    "messages",
    "infer",
    "list",
];

/// Cedar entity type names used by the mapping.
pub const USER: &str = "User";
pub const TEAM: &str = "Team";
pub const ORGANIZATION: &str = "Organization";
pub const MODEL: &str = "Model";
pub const MCP_SERVER: &str = "McpServer";
pub const MCP_TOOL: &str = "McpTool";
pub const ACTION: &str = "Action";
/// The action of calling any MCP tool.
pub const CALL_TOOL: &str = "call_tool";

/// A Cedar request together with the entities it needs.
#[derive(Debug)]
pub struct CedarQuery {
    /// The request; for a tool, the one whose resource is the tool's server.
    pub request: Request,
    pub entities: Entities,
    /// Set for a question about an MCP tool.
    pub tool: Option<ToolQuestion>,
}

/// What is asked about an MCP tool.
#[derive(Debug)]
pub struct ToolQuestion {
    /// The request whose resource is the tool.
    pub request: Request,
    pub kind: ToolQuestionKind,
    /// The call has arguments the schema does not declare, which no policy saw.
    pub unexamined_arguments: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolQuestionKind {
    /// About a tool without an action of its own. No policy can see an argument, so whether it
    /// could be permitted and whether a call is permitted are the same question.
    General,
    /// A call of a tool with its own action.
    Call,
    /// Whether some call of a tool with its own action could be permitted.
    CouldPermit,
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
    /// Whether the message is about one of the call's declared arguments, which the caller can
    /// correct.
    pub invalid_argument: bool,
    /// The call has arguments the schema does not declare.
    pub unexamined_arguments: bool,
}

impl From<&str> for MappingError {
    fn from(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            schema_detail: None,
            invalid_argument: false,
            unexamined_arguments: false,
        }
    }
}

impl From<String> for MappingError {
    fn from(message: String) -> Self {
        Self {
            message,
            schema_detail: None,
            invalid_argument: false,
            unexamined_arguments: false,
        }
    }
}

fn schema_mismatch(message: &str, error: &dyn std::error::Error) -> MappingError {
    MappingError {
        message: message.to_owned(),
        schema_detail: Some(with_causes(error)),
        invalid_argument: false,
        unexamined_arguments: false,
    }
}

/// Maps an AuthZEN request to Cedar and checks the result against the schema.
pub fn to_cedar(request: Evaluation<'_>, tools: &ToolSchema) -> Result<CedarQuery, MappingError> {
    let schema = &tools.schema;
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
        return tool_query(request, tools, user_uid, entities);
    }

    let action_name = request.action.name.as_str();
    if !ACTIONS.contains(&action_name) {
        return Err(
            "action is not supported; expected chat, responses, speech, realtime, transcribe, generate_image, edit_image, embeddings, messages, infer, or list".into(),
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
        uid(ACTION, action_name),
        model_uid,
        Context::empty(),
        Some(schema),
    )
    .map_err(|error| schema_mismatch("request does not match the schema", &error))?;
    Ok(CedarQuery {
        request,
        entities,
        tool: None,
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
    tools: &ToolSchema,
    user_uid: EntityUid,
    mut entities: Vec<Entity>,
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

    let name = format!("{server}{TOOL_SEPARATOR}{tool}");
    let server_uid = uid(MCP_SERVER, server);
    let tool_uid = uid(&tools.tool_type, &name);
    entities.push(Entity::new_no_attrs(server_uid.clone(), HashSet::new()));
    entities.push(Entity::new_no_attrs(
        tool_uid.clone(),
        HashSet::from([server_uid.clone()]),
    ));
    let entities = Entities::from_entities(entities, Some(&tools.schema))
        .map_err(|error| schema_mismatch("entities do not match the schema", &error))?;

    let own = tools.arguments.declares(&name);
    let action = uid(ACTION, if own { &name } else { &tools.call_tool });
    let unexamined_arguments = input.is_some_and(|input| tools.arguments.leaves_out(&name, input));
    let (kind, arguments) = match (input, tools.arguments.everything(&name)) {
        // The arguments are unknown: the policies this question is decided with read only which
        // ones there could be.
        (None, Some(every)) => (ToolQuestionKind::CouldPermit, every),
        (Some(input), Some(_)) => {
            let declared = tools.arguments.read(&name, input);
            let declared = declared.map_err(|message| MappingError {
                message,
                schema_detail: None,
                invalid_argument: true,
                unexamined_arguments,
            })?;
            (ToolQuestionKind::Call, json!(declared))
        }
        // An argument the tool does not declare counts as absent.
        (_, None) => (ToolQuestionKind::General, json!({})),
    };
    // Only the arguments of a call have the declared types. The other contexts are made here, and no
    // schema declares them.
    let schema = (kind == ToolQuestionKind::Call).then_some(&tools.schema);
    let mut context = json!({ INPUT: arguments });
    if kind == ToolQuestionKind::CouldPermit {
        context[REQUIRED_INPUT] = json!(tools.arguments.required(&name));
    }
    let context = Context::from_json_value(context, schema.map(|schema| (schema, &action)))
        .map_err(|error| {
            schema_mismatch(
                "the arguments do not match the tool's input in the schema",
                &error,
            )
        })?;
    let ask = |resource: EntityUid| {
        Request::new(
            user_uid.clone(),
            action.clone(),
            resource,
            context.clone(),
            schema,
        )
        .map_err(|error| schema_mismatch("request does not match the schema", &error))
    };
    Ok(CedarQuery {
        request: ask(server_uid)?,
        entities,
        tool: Some(ToolQuestion {
            request: ask(tool_uid)?,
            kind,
            unexamined_arguments,
        }),
    })
}

/// A schema with the vocabulary for MCP tools: the entity types `McpServer` and `McpTool` and the
/// action `call_tool`, added where the schema does not declare them, and every tool's own action
/// a member of `call_tool` that applies to the tool and to its server.
///
/// A schema may already use one of these names for something else: an action `call_tool` that is not
/// about MCP tools, such as a group of its own, or an entity type `McpTool` that no tool here could
/// be. Policies that name it must go on meaning what they did, so it is left alone and the action of
/// calling any tool, or the type of the tools, gets another name.
#[derive(Debug)]
pub struct ToolSchema {
    pub schema: Schema,
    /// The same schema with `call_tool` applying to a whole server too. A policy valid here can be
    /// asked about any tool; one that is not reads something only some questions have.
    pub general: Schema,
    /// The same as `schema`, with the context every question has: a tool that declares no arguments
    /// has an empty `input`, and `call_tool` applies to a whole server too. A policy fails here if it
    /// cannot be decided for some tool.
    pub asked: Schema,
    asked_json: Value,
    pub arguments: DeclaredArguments,
    /// The name of the action of calling any tool: [`CALL_TOOL`], unless the schema uses that name
    /// for something else.
    pub call_tool: String,
    /// The entity type of MCP tools: [`MCP_TOOL`], unless the schema uses that name for something
    /// else.
    pub tool_type: String,
    /// Whether the schema as written has actions of calling a tool: `call_tool`, or a tool's own.
    pub declares_tools: bool,
    /// A server the schema accepts, for the startup check.
    example_server: String,
}

impl ToolSchema {
    /// Completes `schema`, in Cedar's JSON format with every type name resolved.
    pub fn new(mut schema: Value) -> Result<Self, String> {
        let mut tool_type = MCP_TOOL.to_owned();
        while has_another_use(&schema[""], &tool_type) {
            tool_type.insert_str(0, "Any");
        }
        let namespace = &mut schema[""];
        let entity_types = object(&mut namespace["entityTypes"])?;
        let server = entity_types.entry(MCP_SERVER).or_insert_with(|| json!({}));
        // A schema may list the servers there are.
        let listed_servers = server["enum"].as_array().cloned();
        let example_server = server["enum"][0].as_str().unwrap_or("example-server");
        let example_server = example_server.to_owned();
        let tool = entity_types
            .entry(tool_type.clone())
            .or_insert_with(|| json!({}));
        add(&mut tool["memberOfTypes"], json!(MCP_SERVER))?;

        let actions = object(&mut namespace["actions"])?;
        let about_tools = |action: &Value| {
            applies(action, "resourceTypes", MCP_SERVER)
                || applies(action, "resourceTypes", &tool_type)
        };
        let mut call_tool = CALL_TOOL.to_owned();
        while actions
            .get(&call_tool)
            .is_some_and(|action| !about_tools(action))
        {
            call_tool.insert_str(0, "any_");
        }
        let mut tools = Vec::new();
        for (name, action) in actions.iter_mut() {
            if *name == call_tool
                || !applies(action, "principalTypes", USER)
                || !about_tools(action)
            {
                continue;
            }
            for kind in [MCP_SERVER, &tool_type] {
                add(&mut action["appliesTo"]["resourceTypes"], json!(kind))?;
            }
            add(
                &mut action["memberOf"],
                json!({"type": ACTION, "id": call_tool}),
            )?;
            tools.push(name.clone());
        }
        let declares_tools = !tools.is_empty()
            || actions
                .get(&call_tool)
                .is_some_and(|action| applies(action, "principalTypes", USER));
        let general_action = actions
            .entry(call_tool.clone())
            .or_insert_with(|| json!({}));
        for (list, kind) in [("principalTypes", USER), ("resourceTypes", &tool_type)] {
            add(&mut general_action["appliesTo"][list], json!(kind))?;
        }

        // Every tool's own action is named `<server>/<tool>`; any other name could never be asked
        // about, so it is a mistake in the schema.
        let misnamed: Vec<String> = tools
            .iter()
            .filter(|name| !names_a_tool(name))
            .map(|name| format!("{name:?}"))
            .collect();
        if !misnamed.is_empty() {
            return Err(format!(
                "actions on {MCP_SERVER} or {tool_type} must be named \"<server>/<tool>\": {}",
                misnamed.join(", ")
            ));
        }
        // Nor could one whose server is not among those the schema lists. Without a list, any
        // server name may be right.
        if let Some(servers) = listed_servers {
            let misplaced: Vec<String> = tools
                .iter()
                .filter(|name| {
                    !name
                        .split_once(TOOL_SEPARATOR)
                        .is_some_and(|(server, _)| servers.iter().any(|listed| listed == server))
                })
                .map(|name| format!("{name:?}"))
                .collect();
            if !misplaced.is_empty() {
                return Err(format!(
                    "the schema's list of McpServer names does not have the server of these \
                     actions: {}",
                    misplaced.join(", ")
                ));
            }
        }

        // A rule on them would never apply, and nothing would say so.
        if let Some(input) = arguments::declared_input(&schema, &call_tool)?
            && !matches!(&input, arguments::Type::Record(fields) if fields.is_empty())
        {
            return Err(format!(
                "the action {call_tool:?} cannot declare arguments; declare them on the action of \
                 each tool that has them, \"<server>/<tool>\""
            ));
        }

        let arguments = DeclaredArguments::from_schema(&schema, tools.iter().map(String::as_str))?;
        let mut general = schema.clone();
        add(
            &mut general[""]["actions"][&call_tool]["appliesTo"]["resourceTypes"],
            json!(MCP_SERVER),
        )?;
        let mut asked_json = general.clone();
        for name in tools.iter().chain([&call_tool]) {
            if arguments.everything(name).is_none() {
                asked_json[""]["actions"][name]["appliesTo"]["context"] =
                    context_type(&arguments::Fields::new());
            }
        }
        Ok(Self {
            schema: parse(schema)?,
            general: parse(general)?,
            asked: parse(asked_json.clone())?,
            asked_json,
            arguments,
            call_tool,
            tool_type,
            declares_tools,
            example_server,
        })
    }

    /// The test to make in place of a `has` test on the arguments, in Cedar's JSON policy format,
    /// before reading what it is for. An attribute that an entity always has needs none: it is
    /// missing only when this service does not know the entity, and then the read has to fail, so
    /// that the call is refused. Where only some tools declare such an entity, the test counts as
    /// passed for those.
    pub fn test_before_reading(&self, test: &Value) -> Option<Value> {
        let mut path = Vec::new();
        let mut step = &test["has"];
        while let Some(name) = step["attr"].as_str() {
            path.push(name);
            step = &step["left"]["."];
        }
        path.reverse();
        // A path from anything but the context does not begin with this.
        let Some((&INPUT, path)) = path.split_first() else {
            return Some(test.clone());
        };
        let (mut always, mut others) = (Vec::new(), false);
        for (tool, fields) in self.arguments.declared() {
            if arguments::is_required_of_an_entity(&self.asked_json, fields, path) {
                always.push(tool);
            } else {
                others |= path.first().is_some_and(|name| fields.contains_key(*name));
            }
        }
        match self.calls_of(&always) {
            None => Some(test.clone()),
            Some(_) if !others => None,
            Some(of_these) => Some(json!({"||": {"left": test, "right": of_these}})),
        }
    }

    /// A condition, in Cedar's JSON policy format, that holds for calls with these actions and no
    /// others; none if there are no actions.
    pub fn calls_of(&self, actions: &[&String]) -> Option<Value> {
        let variable = json!({"Var": "action"});
        let entity = |name: &&String| json!({"Value": {"__entity": {"type": ACTION, "id": name}}});
        let groups = self.groups();
        // `in` covers the members of what it names too, so an action that has some is compared alone.
        let (groups, own): (Vec<&String>, Vec<&String>) = actions
            .iter()
            .partition(|name| groups.contains(name.as_str()));
        let own: Vec<Value> = own.iter().map(entity).collect();
        let own =
            (!own.is_empty()).then(|| json!({"in": {"left": variable, "right": {"Set": own}}}));
        groups
            .iter()
            .map(|name| json!({"==": {"left": variable, "right": entity(name)}}))
            .chain(own)
            .reduce(|left, right| json!({"||": {"left": left, "right": right}}))
    }

    /// [`Self::asked`] if these tools, with these arguments, were the only ones to ask about.
    pub fn asked_about(&self, tools: &Declarations) -> Result<Schema, String> {
        let mut schema = self.asked_json.clone();
        for (name, action) in object(&mut schema[""]["actions"])? {
            if let Some(fields) = tools.get(name) {
                action["appliesTo"]["context"] = context_type(fields);
            } else {
                object(action)?.remove("appliesTo");
            }
        }
        parse(schema)
    }

    /// [`Self::asked`] without the calls of tools that the schema does not declare.
    pub fn asked_about_declared(&self) -> Result<Schema, String> {
        let mut schema = self.asked_json.clone();
        object(&mut schema[""]["actions"][&self.call_tool])?.remove("appliesTo");
        parse(schema)
    }

    /// The actions that others are members of.
    pub fn groups(&self) -> HashSet<&str> {
        let actions = self.asked_json[""]["actions"].as_object().into_iter();
        actions
            .flat_map(Map::values)
            .filter_map(|action| action["memberOf"].as_array())
            .flatten()
            .filter_map(|group| group["id"].as_str())
            .collect()
    }

    /// For the action of each declared tool, and for [`Self::call_tool`], what [`Self::asked`] would
    /// be if it were the only one to ask about. Each schema leaves out the other tools' actions, so
    /// that many tools do not make each check slow, except those that `named` contains.
    pub fn asked_one_by_one<'a>(
        &'a self,
        named: &HashSet<String>,
    ) -> Result<impl Iterator<Item = Result<(&'a String, Schema), String>>, String> {
        let mut others = self.asked_json.clone();
        let actions = object(&mut others[""]["actions"])?;
        let groups = self.groups();
        actions.retain(|name, _| {
            !self.arguments.declares(name) || named.contains(name) || groups.contains(name.as_str())
        });
        for action in actions.values_mut() {
            object(action)?.remove("appliesTo");
        }
        let names = self.arguments.names().chain([&self.call_tool]);
        Ok(names.map(move |name| {
            let mut schema = others.clone();
            schema[""]["actions"][name] = self.asked_json[""]["actions"][name].clone();
            Ok((name, parse(schema)?))
        }))
    }
}

fn applies(action: &Value, list: &str, kind: &str) -> bool {
    action["appliesTo"][list]
        .as_array()
        .is_some_and(|kinds| kinds.iter().any(|known| known == kind))
}

/// Whether this is the name of a tool's own action, `<server>/<tool>`.
fn names_a_tool(action: &str) -> bool {
    action
        .split_once(TOOL_SEPARATOR)
        .is_some_and(|(server, tool)| !server.is_empty() && !tool.is_empty())
}

/// Whether the schema has an entity type of this name that is not for MCP tools: one that lists its
/// entities, or that is not in a server, has no action of calling a tool, and needs what a tool does
/// not have or has actions of another kind.
fn has_another_use(namespace: &Value, name: &str) -> bool {
    let kind = &namespace["entityTypes"][name];
    if kind.is_null() {
        return false;
    }
    let attributes = kind["shape"]["attributes"].as_object();
    let needs_attributes = attributes.is_some_and(|attributes| {
        attributes
            .values()
            .any(|attribute| attribute["required"] != false)
    });
    let in_a_server = kind["memberOfTypes"]
        .as_array()
        .is_some_and(|kinds| kinds.iter().any(|kind| kind == MCP_SERVER));
    let actions = namespace["actions"].as_object().into_iter().flatten();
    let (calls, others): (Vec<&String>, Vec<&String>) = actions
        .filter(|(_, declaration)| applies(declaration, "resourceTypes", name))
        .map(|(action, _)| action)
        .partition(|action| *action == CALL_TOOL || names_a_tool(action));
    let for_tools = in_a_server || !calls.is_empty();
    kind.get("enum").is_some() || !for_tools && (needs_attributes || !others.is_empty())
}

fn parse(schema: Value) -> Result<Schema, String> {
    Schema::from_json_value(schema).map_err(|error| {
        format!(
            "cannot add the vocabulary for MCP tools: {}",
            with_causes(&error)
        )
    })
}

/// The type of the context of a question about a tool with these arguments.
fn context_type(arguments: &arguments::Fields) -> Value {
    json!({"type": "Record", "attributes": {INPUT: arguments::record_type(arguments)}})
}

/// The members of a JSON object, which is made if it is absent.
fn object(value: &mut Value) -> Result<&mut Map<String, Value>, String> {
    if value.is_null() {
        *value = json!({});
    }
    value
        .as_object_mut()
        .ok_or_else(|| "the schema's JSON form is not as expected".to_owned())
}

/// Adds `item` to a JSON list, which is made if it is absent, unless it is there already.
fn add(list: &mut Value, item: Value) -> Result<(), String> {
    if list.is_null() {
        *list = json!([]);
    }
    let list = list
        .as_array_mut()
        .ok_or_else(|| "the schema's JSON form is not as expected".to_owned())?;
    if !list.contains(&item) {
        list.push(item);
    }
    Ok(())
}

/// Checks at startup that the schema accepts every shape of request the mapping can produce.
/// Policy validation alone does not catch a schema that, for example, requires a `Model`
/// attribute the mapping never sets; such a schema would deny every request. Each action is tried
/// with the fewest values the mapping allows (no team, organization, roles, or server) and with
/// all of them.
pub fn check_schema_accepts_mapped_entities(tools: &ToolSchema) -> Result<(), String> {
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
            to_cedar(request, tools).map_err(|error| {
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

/// Checks that the schema accepts the server and tool entities the mapping builds for any tool (with
/// no attributes).
pub fn check_schema_accepts_tools(tools: &ToolSchema) -> Result<(), String> {
    let subject = Subject {
        kind: SUBJECT_TYPE.to_owned(),
        id: "example-user".to_owned(),
        properties: None,
    };
    let action = Action {
        name: "example-tool".to_owned(),
        properties: None,
    };
    let resource = Resource {
        kind: MCP_SERVER_RESOURCE_TYPE.to_owned(),
        id: tools.example_server.clone(),
        properties: None,
    };
    let request = Evaluation {
        subject: &subject,
        action: &action,
        resource: &resource,
        context: None,
    };
    to_cedar(request, tools).map_err(|error| {
        let detail = error.schema_detail.unwrap_or_default();
        format!("a call of an MCP tool: {}: {detail}", error.message)
    })?;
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

    fn tool_schema(text: &str) -> ToolSchema {
        let (json, _) =
            cedar_policy::schema_str_to_json_with_resolved_types(text).expect("schema parses");
        ToolSchema::new(json).expect("schema completes")
    }

    fn schema() -> ToolSchema {
        tool_schema(include_str!("../tests/fixtures/schema.cedarschema"))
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
            let schema = tool_schema(&text);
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
        let narrow = tool_schema(
            "entity Organization; entity Team in [Organization];
             entity User in [Team, Organization] { team?: String, organization?: String, roles: Set<String> };
             entity Model { group: String, server?: String };
             entity Other;
             action chat appliesTo { principal: User, resource: Other };",
        );
        let mut value = full_request();
        value["action"]["name"] = json!("chat");
        let error = to_cedar(request(value).view(), &narrow).expect_err("does not match");
        assert!(
            error.message == "request does not match the schema",
            "{error:?}"
        );
    }
}
