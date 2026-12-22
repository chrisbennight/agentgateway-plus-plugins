//! Finds the argument that keeps a policy from being decided for an MCP tool.
//!
//! Two tools may declare an argument of the same name with different types. A policy that reads it
//! for both cannot be right for both, but Cedar's report names neither the tools nor
//! the argument, and there is none when the policy names the server and the tools are declared for
//! `McpTool`. So they are found here, by checking the policy again with fewer declarations. That
//! happens only for a policy that already failed.
//!
//! The other reason is a rule on a server with `resource in`, which Cedar checks against each tool
//! of the server, so it fails if one of them does not declare an argument. [`advice`] then says how
//! to write it.

use std::collections::BTreeMap;
use std::fmt;

use cedar_policy::{Policy, PolicySet, Schema, ValidationMode, Validator};
use serde_json::{Value, json};

use crate::arguments::{Declarations, Fields};
use crate::mapping::{MCP_SERVER, TOOL_SEPARATOR, ToolSchema};

/// An argument that a policy cannot read for a tool.
#[derive(Debug)]
pub struct Clash {
    argument: String,
    tool: String,
    /// The type the tool declares for it.
    kind: String,
    /// Another tool for which the policy can read it, and the type that one declares.
    other: Option<(String, String)>,
}

impl fmt::Display for Clash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            argument,
            tool,
            kind,
            other,
        } = self;
        match other {
            Some((other, other_kind)) => write!(
                f,
                "it reads the argument \"{argument}\", which \"{other}\" declares as {other_kind} \
                 and \"{tool}\" as {kind}, so it cannot be decided for both; limit it to the tools \
                 it is meant for, such as `action == Action::\"{other}\"`, or declare the argument \
                 with one type"
            ),
            None => write!(
                f,
                "it cannot read the argument \"{argument}\" of \"{tool}\", which declares it as \
                 {kind}; correct the policy or the declaration"
            ),
        }
    }
}

/// Why a policy cannot be decided for some MCP tool.
#[derive(Debug)]
pub enum Undecided {
    /// It reads an argument that the tool declares with a type it cannot use.
    Clash(Clash),
    /// Any other mistake.
    Other,
}

/// Looks for a tool for which `policy`, as it is asked about calls, cannot be decided.
pub fn find(schema: &ToolSchema, policy: &Policy) -> Option<Undecided> {
    let declared = schema.arguments.declarations();
    // Cedar's check knows a tool's action but not the tool or its server, so a rule on others is one
    // that never applies only after its comparisons are decided. They are the same for all tools of
    // a server that the policy does not name.
    let mut named = Vec::new();
    tools_named(&policy.to_json().ok()?, &schema.tool_type, &mut named);
    let alike = |tool: &str| {
        if named.iter().any(|named| named == tool) {
            tool.to_owned()
        } else {
            server_of(tool).to_owned()
        }
    };
    let decided: BTreeMap<String, Option<Policy>> = declared
        .keys()
        .map(|tool| alike(tool))
        .map(|tools| {
            let asked = Asked {
                tools: &tools,
                tool_type: &schema.tool_type,
            };
            let policy = asked.about(policy);
            (tools, policy)
        })
        .collect();
    let fails = |tools: &Declarations| {
        decided.iter().any(|(of, policy)| {
            let mut tools = tools.clone();
            tools.retain(|tool, _| alike(tool) == *of);
            let Some(policy) = policy.as_ref().filter(|_| !tools.is_empty()) else {
                return false;
            };
            schema
                .asked_about(&tools)
                .is_ok_and(|schema| !fits(schema, policy))
        })
    };
    let Some((tool, fields)) = one_that_fails(declared.clone(), &fails) else {
        // A tool nobody declared, of any server.
        let undeclared = only(&schema.call_tool, Fields::new());
        let schema = schema.asked_about(&undeclared).ok()?;
        return (!fits(schema, policy)).then_some(Undecided::Other);
    };
    // The argument without which the policy can be decided.
    let mut fewer = fields.clone();
    let argument = fields.keys().find(|argument| {
        fewer.remove(*argument);
        !fails(&only(&tool, fewer.clone()))
    });
    let Some(argument) = argument else {
        return Some(Undecided::Other);
    };
    let field = &fields[argument];

    // The policy reads the argument for another tool if it cannot be decided for that tool with the
    // same declaration as this one has, but can be with its own.
    let mut others = declared.clone();
    others.retain(|_, fields| fields.get(argument).is_some_and(|other| other != field));
    let mut same = others.clone();
    for fields in same.values_mut() {
        fields.insert(argument.clone(), field.clone());
    }
    let other = loop {
        let Some((other, _)) = one_that_fails(same.clone(), &fails) else {
            break None;
        };
        same.remove(&other);
        let declared = &others[&other];
        if !fails(&only(&other, declared.clone())) {
            break Some((other, declared[argument].kind.to_string()));
        }
    };
    Some(Undecided::Clash(Clash {
        argument: argument.clone(),
        kind: field.kind.to_string(),
        tool,
        other,
    }))
}

fn only(tool: &str, fields: Fields) -> Declarations {
    Declarations::from([(tool.to_owned(), fields)])
}

fn server_of(tool: &str) -> &str {
    tool.split_once(TOOL_SEPARATOR)
        .map_or("", |(server, _)| server)
}

/// Adds the names of the tools that a policy names as entities.
fn tools_named(expression: &Value, tool_type: &str, named: &mut Vec<String>) {
    if expression["type"] == tool_type
        && let Some(tool) = expression["id"].as_str()
    {
        named.push(tool.to_owned());
    }
    match expression {
        Value::Array(items) => items
            .iter()
            .for_each(|item| tools_named(item, tool_type, named)),
        Value::Object(fields) => fields
            .values()
            .for_each(|field| tools_named(field, tool_type, named)),
        _ => {}
    }
}

/// Declared tools for which a policy's comparisons all come out the same.
struct Asked<'a> {
    /// A tool that the policy names, or a server for its other tools.
    tools: &'a str,
    /// The entity type of tools.
    tool_type: &'a str,
}

impl Asked<'_> {
    /// The policy with each comparison of `resource` with servers and tools decided, or nothing if it
    /// never applies.
    fn about(&self, policy: &Policy) -> Option<Policy> {
        let mut json = policy.to_json().ok()?;
        let scope = &json["resource"];
        let named = match scope["op"].as_str() {
            Some("is") => &scope["in"]["entity"],
            _ => &scope["entity"],
        };
        if self.covers(named) == Some(false) {
            return None;
        }
        self.decide(&mut json["conditions"]);
        Policy::from_json(Some(policy.id().clone()), json).ok()
    }

    /// Whether these tools, or their server, are this entity or in it; nothing if it is
    /// neither a server nor a tool.
    fn covers(&self, entity: &Value) -> Option<bool> {
        let id = entity["id"].as_str()?;
        if entity["type"] == MCP_SERVER {
            let server = self.tools.split_once(TOOL_SEPARATOR);
            Some(id == server.map_or(self.tools, |(server, _)| server))
        } else {
            (entity["type"] == self.tool_type).then_some(id == self.tools)
        }
    }

    /// Replaces comparisons of `resource` with servers and tools by their result.
    fn decide(&self, expression: &mut Value) {
        if let Some(decided) = self.decided(expression) {
            *expression = json!({"Value": decided});
            return;
        }
        match expression {
            Value::Array(items) => items.iter_mut().for_each(|item| self.decide(item)),
            Value::Object(fields) => fields.values_mut().for_each(|field| self.decide(field)),
            _ => {}
        }
    }

    fn decided(&self, expression: &Value) -> Option<bool> {
        let resource = json!({"Var": "resource"});
        let (operator, sides) = ["==", "!=", "in", "contains", "is"]
            .into_iter()
            .find_map(|operator| Some((operator, expression.get(operator)?)))?;
        let named = if operator == "is" {
            sides.get("in").filter(|_| sides["left"] == resource)?
        } else if sides["left"] == resource {
            &sides["right"]
        } else if sides["right"] == resource && operator != "in" {
            &sides["left"]
        } else {
            return None;
        };
        let covered: Vec<Option<bool>> = match named["Set"].as_array() {
            Some(members) => members
                .iter()
                .map(|member| self.covers(&member["Value"]["__entity"]))
                .collect(),
            None => vec![self.covers(&named["Value"]["__entity"])],
        };
        if covered.iter().all(|covered| *covered == Some(false)) {
            Some(operator == "!=")
        } else if covered.contains(&Some(true)) && operator != "is" {
            Some(operator != "!=")
        } else {
            None
        }
    }
}

/// What to write instead of `policy`, which fails as written, if it is a rule on a server with
/// `resource in` and the reason is that a tool it covers does not declare an argument it reads, or a
/// rule on a tool that only has to name its action.
/// `calls` is the same policy as it is asked about calls, and `as_written` the schema without the
/// vocabulary for tools.
pub fn advice(
    schema: &ToolSchema,
    as_written: &Schema,
    policy: &Policy,
    calls: &Policy,
) -> Option<String> {
    let mut json = policy.to_json().ok()?;
    let scope = &json["resource"];
    if scope["op"] == "=="
        && scope["entity"]["type"] == *schema.tool_type
        && json["action"]["op"] == "All"
    {
        // Without an action, Cedar checks the rule against every tool.
        let action = json!({"type": "Action", "id": scope["entity"]["id"]});
        let instead = format!("write `action == Action::{}` instead", action["id"]);
        json["action"] = json!({"op": "==", "entity": action});
        json["resource"] = json!({"op": "All"});
        let named = Policy::from_json(None, json).ok()?;
        return fits(as_written.clone(), &named).then_some(format!(
            "{instead} of naming the tool as the resource, because the rule reads an argument that \
             only the action declares"
        ));
    }
    let server = match scope["op"].as_str() {
        Some("in") => &scope["entity"],
        Some("is") => &scope["in"]["entity"],
        _ => return None,
    };
    if server["type"] != MCP_SERVER {
        return None;
    }
    let name = server["id"].as_str()?.to_owned();
    let server = server.clone();
    // A policy with another mistake fails even where the call has each argument it reads.
    if find(schema, calls).is_some() {
        return None;
    }
    // So does one that reads an argument no tool of the server declares, here checked against a
    // tool that declares them all.
    let mut tools = schema.arguments.declarations();
    tools.retain(|tool, _| server_of(tool) == name);
    let tool = tools.keys().next()?.clone();
    let all: Fields = tools.into_values().flatten().collect();
    let everything = schema.asked_about(&only(&tool, all)).ok()?;
    if !fits(everything, policy) {
        return None;
    }
    json["resource"] = json!({"op": "==", "entity": server});
    let named = Policy::from_json(None, json).is_ok_and(|named| fits(as_written.clone(), &named));
    let instead = if named {
        format!(
            "write `resource == {MCP_SERVER}::{}` instead, or ",
            Value::from(name)
        )
    } else {
        String::new()
    };
    Some(format!(
        "not every tool this covers declares the argument it reads; {instead}limit the rule to the \
         tools that declare it, by naming their actions"
    ))
}

/// Whether Cedar accepts the policy with this schema.
fn fits(schema: Schema, policy: &Policy) -> bool {
    let mut alone = PolicySet::new();
    alone.add(policy.clone()).is_ok()
        && Validator::new(schema)
            .validate(&alone, ValidationMode::Strict)
            .validation_passed()
}

/// One tool for which the check fails, found by halving, so that a schema with many tools needs
/// few checks.
fn one_that_fails(
    mut tools: Declarations,
    fails: &dyn Fn(&Declarations) -> bool,
) -> Option<(String, Fields)> {
    if !fails(&tools) {
        return None;
    }
    while tools.len() > 1 {
        let middle = tools.keys().nth(tools.len() / 2)?.clone();
        let second_half = tools.split_off(&middle);
        if !fails(&tools) {
            tools = second_half;
        }
    }
    tools.pop_first()
}
