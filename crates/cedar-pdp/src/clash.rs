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

/// Looks for a tool for which `policy`, as it is asked about calls, cannot be decided because of an
/// argument the tool declares.
pub fn find(schema: &ToolSchema, policy: &Policy) -> Option<Clash> {
    let fails = |tools: &Declarations| {
        schema
            .asked_about(tools)
            .is_ok_and(|schema| !fits(schema, policy))
    };
    let only = |tool: &str, fields: Fields| Declarations::from([(tool.to_owned(), fields)]);

    let (tool, fields) = one_that_fails(schema.arguments.declarations(), &fails)?;
    // The argument without which the policy can be decided.
    let mut fewer = fields.clone();
    let argument = fields.keys().find(|argument| {
        fewer.remove(*argument);
        !fails(&only(&tool, fewer.clone()))
    })?;
    let field = &fields[argument];

    // The policy reads the argument for another tool if it cannot be decided for that tool with the
    // same declaration as this one has, but can be with its own.
    let mut others = schema.arguments.declarations();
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
    Some(Clash {
        argument: argument.clone(),
        kind: field.kind.to_string(),
        tool,
        other,
    })
}

/// What to write instead of `policy`, which fails as written, if it is a rule on a server with
/// `resource in` and the reason is that a tool it covers does not declare an argument it reads.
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
    if !fits(schema.asked.clone(), calls) {
        return None;
    }
    // So does one that reads an argument no tool of the server declares, here checked against a
    // tool that declares them all.
    let mut tools = schema.arguments.declarations();
    tools.retain(|tool, _| {
        tool.split_once(TOOL_SEPARATOR)
            .is_some_and(|(of, _)| of == name)
    });
    let tool = tools.keys().next()?.clone();
    let all: Fields = tools.into_values().flatten().collect();
    let everything = schema
        .asked_about(&Declarations::from([(tool, all)]))
        .ok()?;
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
