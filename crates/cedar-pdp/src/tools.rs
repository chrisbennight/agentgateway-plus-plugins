//! MCP tools and their arguments as the policies see them.
//!
//! Neither a tool nor its arguments need a declaration. The schema is used to check the policies
//! when they are loaded, so the tools they name are added to it in memory. A call's arguments are
//! read as they were sent, whatever the schema says: nothing in them is taken for a Cedar entity or
//! function. Only an argument declared with one of Cedar's extension types (`ipaddr`, `decimal`,
//! `datetime`, `duration`), which JSON does not have, is read as that type where its value allows.
//!
//! Cedar is given only the arguments that some policy reads. The others cannot change a decision,
//! and Cedar needs over a hundred times the size of an argument that holds many small values.

use std::collections::{BTreeSet, HashMap, HashSet};

use cedar_policy::{
    Context, EvalResult, EvaluationError, Policy, PolicySet, RestrictedExpression, Schema,
    ValidationError,
};
use miette::Diagnostic;
use serde_json::{Map, Number, Value, json};

use crate::mapping::{INPUT, MCP_SERVER, TOOL_SEPARATOR, USER};

/// The action added to the schema for the tools nobody declared or named, so that a policy about a
/// whole server is checked for them too. Cedar's messages about such a policy show this name.
const ANY_TOOL: &str = "<server>/<tool>";

/// The schema with every tool the policies can be asked about.
#[derive(Debug)]
pub struct ToolSchema {
    pub schema: Schema,
    /// The tools with arguments declared as one of Cedar's extension types.
    extensions: HashMap<String, Declared>,
    read: ReadArguments,
}

/// The arguments that policies read, by the first part of their names.
#[derive(Debug, Default)]
struct ReadArguments {
    /// Whether a policy uses the arguments as a whole, so that all count as read.
    all: bool,
    names: HashSet<String>,
}

/// Where a declared type holds extension types.
#[derive(Debug)]
enum Declared {
    Extension(fn(&str) -> RestrictedExpression),
    Record(HashMap<String, Declared>),
    Set(Box<Declared>),
}

impl ToolSchema {
    /// `schema`, in Cedar's JSON format with its type names resolved, and an action for every tool
    /// `policies` name. Also returns the names that were added.
    pub fn new(
        mut schema: Value,
        policies: &PolicySet,
    ) -> Result<(Self, BTreeSet<String>), String> {
        let mut named = BTreeSet::new();
        let mut read = ReadArguments::default();
        for policy in policies.policies() {
            let policy = policy.to_json().map_err(|error| error.to_string())?;
            tools_named(&policy, &mut named);
            read.add(&policy["conditions"]);
        }
        let mut extensions = HashMap::new();
        if let Some(actions) = schema[""]["actions"].as_object_mut() {
            named.retain(|name| !actions.contains_key(name));
            let tools = actions.iter_mut().filter(|(name, _)| is_tool_name(name));
            for applies_to in tools.filter_map(|(_, tool)| tool.get_mut("appliesTo")) {
                may_have_arguments(applies_to);
            }
        }
        if let Some(actions) = schema[""]["actions"].as_object() {
            for (name, action) in actions {
                let context = &action["appliesTo"]["context"];
                if let Some(Declared::Record(mut context)) = Declared::read(context, &schema)
                    && let Some(input) = context.remove(INPUT)
                {
                    extensions.insert(name.clone(), input);
                }
            }
        }
        if schema[""]["entityTypes"][MCP_SERVER].is_null() {
            schema[""]["entityTypes"][MCP_SERVER] = json!({});
        }
        for name in named.iter().map(String::as_str).chain([ANY_TOOL]) {
            schema[""]["actions"][name] = json!({"appliesTo": {
                "principalTypes": [USER],
                "resourceTypes": [MCP_SERVER],
                "context": no_arguments(),
            }});
        }
        let schema = Schema::from_json_value(schema).map_err(|error| error.to_string())?;
        let tools = Self {
            schema,
            extensions,
            read,
        };
        Ok((tools, named))
    }

    /// The context of a call of the tool whose action is `action`, with those of the arguments
    /// `input` that a policy reads.
    pub fn context(&self, action: &str, input: &Map<String, Value>) -> Result<Context, String> {
        let input = input
            .iter()
            .filter(|(name, _)| self.read.all || self.read.names.contains(*name));
        let input = record(input, self.extensions.get(action))?;
        Context::from_pairs([(INPUT.to_owned(), input)]).map_err(|error| error.to_string())
    }
}

impl ReadArguments {
    /// Adds what `expression`, in Cedar's JSON format, reads.
    fn add(&mut self, expression: &Value) {
        let is_context = |value: &Value| value["Var"] == "context";
        for access in [".", "has"] {
            let (left, attribute) = (&expression[access]["left"], &expression[access]["attr"]);
            // `has` can test for a path, such as `context has input.path`.
            let mut path = match attribute {
                Value::Array(path) => path.iter().collect(),
                name => vec![name],
            };
            let of_input = if is_context(left) && access == "has" {
                path.remove(0) == INPUT
            } else {
                left["."]["attr"] == INPUT && is_context(&left["."]["left"])
            };
            if of_input {
                self.names.extend(
                    path.first()
                        .and_then(|name| name.as_str())
                        .map(str::to_owned),
                );
                return;
            }
        }
        match expression {
            Value::Object(_) if is_context(expression) => self.all = true,
            Value::Object(fields) => fields.values().for_each(|part| self.add(part)),
            Value::Array(items) => items.iter().for_each(|part| self.add(part)),
            _ => {}
        }
    }
}

impl Declared {
    /// What of `declared`, a type in `schema`, holds extension types; `None` if nothing does.
    fn read(declared: &Value, schema: &Value) -> Option<Self> {
        let name = declared["type"].as_str()?;
        let name = match name {
            "Record" => {
                let fields: HashMap<_, _> = declared["attributes"]
                    .as_object()?
                    .iter()
                    .filter_map(|(name, field)| Some((name.clone(), Self::read(field, schema)?)))
                    .collect();
                return (!fields.is_empty()).then_some(Self::Record(fields));
            }
            "Set" => {
                return Some(Self::Set(Box::new(Self::read(
                    &declared["element"],
                    schema,
                )?)));
            }
            "Extension" | "EntityOrCommon" => declared["name"].as_str()?,
            name => name,
        };
        let (namespace, base) = name.rsplit_once("::").unwrap_or(("", name));
        let common = &schema[namespace]["commonTypes"][base];
        if !common.is_null() {
            return Self::read(common, schema);
        }
        Some(Self::Extension(match base {
            "ipaddr" => |text| RestrictedExpression::new_ip(text),
            "decimal" => |text| RestrictedExpression::new_decimal(text),
            "datetime" => |text| RestrictedExpression::new_datetime(text),
            "duration" => |text| RestrictedExpression::new_duration(text),
            _ => return None,
        }))
    }
}

/// The type of a tool call's context when nothing is known of the arguments.
fn no_arguments() -> Value {
    json!({"type": "Record", "attributes": {INPUT: {"type": "Record", "attributes": {}}}})
}

/// Adds the arguments to what a declared tool applies to if its declaration leaves them out. The
/// policies about all tools of a server are checked for this one too, and may read arguments.
fn may_have_arguments(applies_to: &mut Value) {
    let Some(applies_to) = applies_to.as_object_mut() else {
        return;
    };
    let context = applies_to.entry("context").or_insert_with(no_arguments);
    if let Some(attributes) = context.get_mut("attributes").and_then(Value::as_object_mut) {
        attributes
            .entry(INPUT)
            .or_insert_with(|| no_arguments()["attributes"][INPUT].take());
    }
}

/// Whether `policy`, in Cedar's JSON format, names an MCP server or a tool, or says that it is
/// about MCP servers.
pub fn is_about_tools(policy: &Value) -> bool {
    match policy {
        Value::Object(fields) => {
            let text = |name: &str| fields.get(name).and_then(Value::as_str);
            text("type") == Some(MCP_SERVER)
                || text("entity_type") == Some(MCP_SERVER)
                || (text("type") == Some("Action") && text("id").is_some_and(is_tool_name))
                || fields.values().any(is_about_tools)
        }
        Value::Array(items) => items.iter().any(is_about_tools),
        _ => false,
    }
}

/// Adds the tools that `policy`, in Cedar's JSON format, names by their action.
fn tools_named(policy: &Value, tools: &mut BTreeSet<String>) {
    match policy {
        Value::Object(fields) => {
            if fields.get("type").and_then(Value::as_str) == Some("Action")
                && let Some(name) = fields.get("id").and_then(Value::as_str)
                && is_tool_name(name)
            {
                tools.insert(name.to_owned());
            }
            fields.values().for_each(|part| tools_named(part, tools));
        }
        Value::Array(items) => items.iter().for_each(|part| tools_named(part, tools)),
        _ => {}
    }
}

/// Whether an action's name is `<server>/<tool>`.
pub fn is_tool_name(name: &str) -> bool {
    name.split_once(TOOL_SEPARATOR)
        .is_some_and(|(server, tool)| !server.is_empty() && !tool.is_empty())
}

/// Whether the validator only says that a call may lack an argument the policy reads. Such a policy
/// is fine: it does not apply to that call.
pub fn may_lack_argument(error: &ValidationError) -> bool {
    // Cedar writes a name that is no plain word, such as `dry-run`, in brackets.
    matches!(
        error,
        ValidationError::UnsafeAttributeAccess(_)
            | ValidationError::UnsafeOptionalAttributeAccess(_)
    ) && [".", "["].iter().any(|next| {
        error
            .to_string()
            .contains(&format!("attribute `{INPUT}{next}"))
    })
}

/// Whether `expression`, in Cedar's JSON format, reads one argument or else another (`||`) without
/// testing for the first with `has`. A call without the first never gets to the second.
pub fn may_miss_an_alternative(expression: &Value) -> bool {
    let sides = &expression["||"];
    let names = |side: &str| {
        let mut read = ReadArguments::default();
        read.add(&sides[side]);
        read.names
    };
    let first = names("left");
    if !first.is_empty()
        && !names("right").is_subset(&first)
        && !sides["left"].to_string().contains(r#"{"has":"#)
    {
        return true;
    }
    match expression {
        Value::Object(fields) => fields.values().any(may_miss_an_alternative),
        Value::Array(items) => items.iter().any(may_miss_an_alternative),
        _ => false,
    }
}

/// An argument of a call that a policy could not use, in the policy's words. The value that was
/// sent is never part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrongArgument {
    /// Such as `filter.kind`, for the field `kind` of the argument `filter`.
    pub name: String,
    /// What it must be, such as `a string`; `None` if the call does not have it.
    pub expected: Option<&'static str>,
}

impl WrongArgument {
    /// As a decision's context has it.
    pub fn to_json(&self) -> Value {
        match self.expected {
            Some(expected) => json!({"name": self.name, "expected": expected}),
            None => json!({"name": self.name, "missing": true}),
        }
    }
}

/// The argument in `context` that made a policy fail with `error`, a wrong type or a missing
/// attribute. `None` if the part of the policy that Cedar points at reads more than one argument, or
/// if what it wants cannot be said simply: then nobody should be told to correct anything.
pub fn wrong_argument(error: &EvaluationError, context: Option<&Context>) -> Option<WrongArgument> {
    let expected = match error {
        EvaluationError::RecordAttrDoesNotExist(_) => None,
        // Cedar gives the types only as text.
        _ => Some(
            match error
                .to_string()
                .strip_prefix("type error: expected ")?
                .split_once(", got ")?
                .0
            {
                "string" => "a string",
                "long" => "a number",
                "bool" => "true or false",
                "set" => "a list",
                "record" => "an object",
                types if types.starts_with("one of [record, ") => "an object",
                _ => return None,
            },
        ),
    };
    let label = error.labels()?.next()?;
    let part = error.source_code()?.read_span(label.inner(), 0, 0).ok()?;
    let part = std::str::from_utf8(part.data()).ok()?;
    // Read as Cedar reads it, in a policy of its own: it is a piece of a policy already loaded.
    let policy = format!("permit (principal, action, resource) when {{ {part} }};");
    let policy = Policy::parse(None, policy).ok()?.to_json().ok()?;
    let mut paths = BTreeSet::new();
    argument_paths(&policy["conditions"], &mut paths);
    let mut path = paths.pop_first()?;
    if !paths.is_empty() {
        return None;
    }
    if expected == Some("an object") {
        // For a field of something that is no object, Cedar points at the field.
        path.truncate(objects_until(context, &path)?);
    }
    // A name with a dot of its own would read as a field of another argument.
    let clear = !path.is_empty() && path.iter().all(|name| !name.contains('.'));
    clear.then(|| WrongArgument {
        name: path.join("."),
        expected,
    })
}

/// How many names of `path` lead to the first argument that is no object, itself included.
fn objects_until(context: Option<&Context>, path: &[String]) -> Option<usize> {
    let mut value = context?.get(INPUT)?;
    for (above, name) in path.iter().enumerate() {
        let EvalResult::Record(fields) = value else {
            return Some(above);
        };
        value = fields.get(name)?.clone();
    }
    (!matches!(value, EvalResult::Record(_))).then_some(path.len())
}

/// Adds the names of the arguments that `expression`, in Cedar's JSON format, reads, with the
/// records they are in. A use of the arguments as a whole counts as no name.
fn argument_paths(expression: &Value, paths: &mut BTreeSet<Vec<String>>) {
    if let Some(path) = argument_path(expression) {
        paths.insert(path.into_iter().map(str::to_owned).collect());
        return;
    }
    match expression {
        Value::Object(_) if expression["Var"] == "context" => {
            paths.insert(Vec::new());
        }
        Value::Object(fields) => fields.values().for_each(|part| argument_paths(part, paths)),
        Value::Array(items) => items.iter().for_each(|part| argument_paths(part, paths)),
        _ => {}
    }
}

/// The names in `context.input.a.b`, if `expression` has that form.
fn argument_path(expression: &Value) -> Option<Vec<&str>> {
    let (left, name) = (&expression["."]["left"], expression["."]["attr"].as_str()?);
    if name == INPUT && left["Var"] == "context" {
        return Some(Vec::new());
    }
    let mut path = argument_path(left)?;
    path.push(name);
    Some(path)
}

fn record<'a>(
    fields: impl IntoIterator<Item = (&'a String, &'a Value)>,
    declared: Option<&Declared>,
) -> Result<RestrictedExpression, String> {
    let declared = |name: &str| match declared {
        Some(Declared::Record(fields)) => fields.get(name),
        _ => None,
    };
    let fields = fields
        .into_iter()
        .filter_map(|(name, value)| {
            let value = expression(value, declared(name))?;
            Some(value.map(|value| (name.clone(), value)))
        })
        .collect::<Result<Vec<_>, _>>()?;
    RestrictedExpression::new_record(fields).map_err(|error| error.to_string())
}

/// `value` for Cedar, or `None` for null, which counts as an argument that was not given.
fn expression(
    value: &Value,
    declared: Option<&Declared>,
) -> Option<Result<RestrictedExpression, String>> {
    if let Some(Declared::Extension(build)) = declared
        && let Some(value) = extension(value, *build)
    {
        return Some(Ok(value));
    }
    Some(match value {
        Value::Null => return None,
        Value::Bool(value) => Ok(RestrictedExpression::new_bool(*value)),
        Value::String(value) => Ok(RestrictedExpression::new_string(value.clone())),
        Value::Number(number) => Ok(RestrictedExpression::new_long(whole(number))),
        Value::Array(items) => {
            let declared = match declared {
                Some(Declared::Set(element)) => Some(&**element),
                _ => None,
            };
            items
                .iter()
                .filter_map(|item| expression(item, declared))
                .collect::<Result<Vec<_>, _>>()
                .map(RestrictedExpression::new_set)
        }
        Value::Object(fields) => record(fields, declared),
    })
}

/// `value` as an extension type, unless it is no value of that type.
fn extension(
    value: &Value,
    build: fn(&str) -> RestrictedExpression,
) -> Option<RestrictedExpression> {
    let value = match value {
        Value::String(text) => build(text),
        // Cedar wants a decimal point: 5 is "5.0".
        Value::Number(number) => build(&format!("{:?}", number.as_f64()?)),
        _ => return None,
    };
    Context::from_pairs([(INPUT.to_owned(), value.clone())])
        .is_ok()
        .then_some(value)
}

/// `number` as a whole number, the only kind Cedar compares by size. A fraction counts as the next
/// whole number up, so `> 100` and `<= 100` stay exact, and a number too large as the largest.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the cast stops at the ends of the range"
)]
fn whole(number: &Number) -> i64 {
    number
        .as_i64()
        .unwrap_or_else(|| number.as_f64().unwrap_or(f64::MAX).ceil() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_arguments_that_policies_read_are_given_to_cedar() {
        let read = |condition: &str| {
            let policies: PolicySet =
                format!("permit (principal, action, resource) when {{ {condition} }};")
                    .parse()
                    .expect("a policy");
            let mut read = ReadArguments::default();
            for policy in policies.policies() {
                read.add(&policy.to_json().expect("JSON")["conditions"]);
            }
            let mut names: Vec<String> = read.names.into_iter().collect();
            names.sort();
            (read.all, names.join(" "))
        };
        for (condition, names) in [
            (r#"context.input.path like "/a*""#, "path"),
            (
                r#"context.input["a b"].c.contains(context.input.d)"#,
                "a b d",
            ),
            ("context has input && context.input has a.b", "a"),
            ("context has input.a && context.input.b == 1", "a b"),
            (
                "if context.input.a then !context.input.b else context.input.c in [resource]",
                "a b c",
            ),
            ("principal has input && principal.input.path == 1", ""),
        ] {
            assert_eq!(read(condition), (false, names.to_owned()), "{condition}");
        }
        for condition in [
            "context.input == {a: 1}",
            "[context].contains({input: {a: 1}})",
        ] {
            assert!(read(condition).0, "{condition}");
        }
    }
}
