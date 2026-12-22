//! The arguments of an MCP tool call that the schema declares, as a policy sees them.
//!
//! A tool can have an action of its own whose context declares some of its arguments, so that a
//! policy can read them. Only those are looked at: every argument the schema does not declare is
//! left out, at any depth, and the call is decided without it. A declared argument must have its
//! declared type, because a rule that reads it could not be decided otherwise.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;

use cedar_policy::Context;
use serde_json::{Map, Number, Value, json};

use crate::mapping::INPUT;

/// The declared type of an argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    Text,
    Long,
    Bool,
    Set(Box<Type>),
    Record(Fields),
    /// One of Cedar's extension types, by the name of the function that makes a value of it.
    Extension(&'static str),
    /// An entity of the type with this name and, when the schema lists the ids it can have, those.
    Entity {
        name: String,
        ids: Option<Vec<String>>,
    },
}

/// One field of a declared record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub kind: Type,
    required: bool,
}

/// The arguments one tool declares, by name.
pub type Fields = BTreeMap<String, Field>;
/// The arguments of the tools that declare any, by the name of the tool's action.
pub type Declarations = BTreeMap<String, Fields>;

/// Whether `path`, the names of an argument and of fields within it, leads through an entity to an
/// attribute that the schema says is always there. `schema` is in Cedar's JSON format.
pub fn is_required_of_an_entity(schema: &Value, arguments: &Fields, path: &[&str]) -> bool {
    let mut fields = Cow::Borrowed(arguments);
    let mut within_an_entity = false;
    let Some((last, steps)) = path.split_last() else {
        return false;
    };
    for step in steps {
        let inner = match fields.get(*step).map(|field| &field.kind) {
            Some(Type::Record(inner)) => inner.clone(),
            Some(Type::Entity { name, .. }) => {
                within_an_entity = true;
                let (namespace, name) = name.rsplit_once("::").unwrap_or(("", name));
                match read_type(schema, &schema[namespace]["entityTypes"][name]["shape"]) {
                    Ok(Type::Record(attributes)) => attributes,
                    _ => return false,
                }
            }
            _ => return false,
        };
        fields = Cow::Owned(inner);
    }
    within_an_entity && fields.get(*last).is_some_and(|field| field.required)
}

/// Written as in a Cedar schema.
impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text => f.write_str("String"),
            Self::Long => f.write_str("Long"),
            Self::Bool => f.write_str("Bool"),
            Self::Set(element) => write!(f, "Set<{element}>"),
            Self::Record(fields) => {
                f.write_str("{ ")?;
                for (position, (name, field)) in fields.iter().enumerate() {
                    let comma = if position == 0 { "" } else { ", " };
                    let optional = if field.required { "" } else { "?" };
                    write!(f, "{comma}{name}{optional}: {}", field.kind)?;
                }
                f.write_str(" }")
            }
            Self::Extension(function) => f.write_str(extension_type(function)),
            Self::Entity { name, .. } => f.write_str(name),
        }
    }
}

/// The name of the extension type whose values this function makes.
fn extension_type(function: &'static str) -> &'static str {
    match function {
        "ip" => "ipaddr",
        // The others have the name of their function.
        other => other,
    }
}

/// A record with these fields, in Cedar's JSON schema format.
pub fn record_type(fields: &Fields) -> Value {
    let attributes: Map<String, Value> = fields
        .iter()
        .map(|(name, field)| {
            let mut declared = type_json(&field.kind);
            declared["required"] = json!(field.required);
            (name.clone(), declared)
        })
        .collect();
    json!({"type": "Record", "attributes": attributes})
}

fn type_json(kind: &Type) -> Value {
    match kind {
        Type::Text => json!({"type": "String"}),
        Type::Long => json!({"type": "Long"}),
        Type::Bool => json!({"type": "Boolean"}),
        Type::Set(element) => json!({"type": "Set", "element": type_json(element)}),
        Type::Record(fields) => record_type(fields),
        Type::Extension(function) => {
            json!({"type": "Extension", "name": extension_type(function)})
        }
        Type::Entity { name, .. } => json!({"type": "Entity", "name": name}),
    }
}

/// The declared arguments of every tool that has an action of its own, by the action's name. A
/// tool whose action declares no arguments has none here. They are a record, or an entity that the
/// arguments as a whole name.
#[derive(Debug, Clone, Default)]
pub struct DeclaredArguments(HashMap<String, Option<Type>>);

impl DeclaredArguments {
    /// Reads the types from a schema in Cedar's JSON format, with every type name resolved.
    /// `tools` names the actions that are tools.
    pub fn from_schema<'a>(
        schema: &Value,
        tools: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, String> {
        tools
            .into_iter()
            .map(|tool| {
                let input = declared_input(schema, tool)?;
                Ok((tool.to_owned(), input))
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// Whether the tool action `name` is declared.
    pub fn declares(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// The declared arguments among `input`, as the context's `input`, or why one of them cannot
    /// be used. `None` when the tool's action declares no arguments. The explanation names the
    /// argument as the schema does and never repeats a value from the call.
    pub fn read(&self, name: &str, input: &Map<String, Value>) -> Result<Option<Value>, String> {
        self.input(name)
            .map(|declared| match declared {
                Type::Record(fields) => read_record(fields, input, ""),
                whole => read_value(whole, &Value::Object(input.clone()), INPUT),
            })
            .transpose()
    }

    /// Whether `input` has arguments the schema does not declare, at any depth, which
    /// [`Self::read`] leaves out.
    pub fn leaves_out(&self, name: &str, input: &Map<String, Value>) -> bool {
        match self.input(name) {
            Some(declared) => object_has_undeclared(declared, input),
            None => !input.is_empty(),
        }
    }

    /// Every argument the tool action `name` declares, for telling what a call can have. Only the
    /// names in it mean anything.
    pub fn everything(&self, name: &str) -> Option<Value> {
        self.input(name).map(|declared| names_in(declared, false))
    }

    /// The arguments among [`Self::everything`] that every call of the tool has.
    pub fn required(&self, name: &str) -> Option<Value> {
        self.input(name).map(|declared| names_in(declared, true))
    }

    /// The arguments of the tools that declare any by name.
    pub fn declarations(&self) -> Declarations {
        self.declared()
            .map(|(name, fields)| (name.clone(), fields.clone()))
            .collect()
    }

    /// The names of the tools that have an action of their own.
    pub fn names(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }

    /// The name and the arguments of each tool that declares any by name.
    pub fn declared(&self) -> impl Iterator<Item = (&String, &Fields)> {
        let tools = self.0.iter();
        tools.filter_map(|(name, declared)| match declared {
            Some(Type::Record(fields)) => Some((name, fields)),
            _ => None,
        })
    }

    fn input(&self, name: &str) -> Option<&Type> {
        self.0.get(name)?.as_ref()
    }
}

/// The type that the action `tool` declares for the arguments, if it declares any.
pub fn declared_input(schema: &Value, tool: &str) -> Result<Option<Type>, String> {
    let context = &schema[""]["actions"][tool]["appliesTo"]["context"];
    if context.is_null() {
        return Ok(None);
    }
    let context =
        read_type(schema, context).map_err(|error| format!("tool action {tool:?}: {error}"))?;
    Ok(match context {
        Type::Record(mut context) => context.remove(INPUT).map(|input| input.kind),
        _ => None,
    })
}

/// Reads a type in Cedar's JSON schema format. Cedar has already accepted the schema, so a common
/// type never refers to itself.
fn read_type(schema: &Value, declared: &Value) -> Result<Type, String> {
    let name = declared["type"].as_str().unwrap_or_default();
    Ok(match name.strip_prefix("__cedar::").unwrap_or(name) {
        "String" => Type::Text,
        "Long" => Type::Long,
        "Bool" | "Boolean" => Type::Bool,
        "Set" => Type::Set(Box::new(read_type(schema, &declared["element"])?)),
        "Record" => {
            let fields = declared["attributes"].as_object();
            Type::Record(
                fields
                    .into_iter()
                    .flatten()
                    .map(|(name, field)| {
                        let kind = read_type(schema, field)?;
                        let required = field["required"].as_bool().unwrap_or(true);
                        Ok((name.clone(), Field { kind, required }))
                    })
                    .collect::<Result<_, String>>()?,
            )
        }
        "Entity" => {
            let name = declared["name"].as_str().unwrap_or_default();
            let (namespace, short) = name.rsplit_once("::").unwrap_or(("", name));
            let ids = schema[namespace]["entityTypes"][short]["enum"].as_array();
            Type::Entity {
                name: name.to_owned(),
                ids: ids.map(|ids| {
                    ids.iter()
                        .filter_map(|id| id.as_str().map(str::to_owned))
                        .collect()
                }),
            }
        }
        "ipaddr" => Type::Extension("ip"),
        "decimal" => Type::Extension("decimal"),
        "datetime" => Type::Extension("datetime"),
        "duration" => Type::Extension("duration"),
        other => {
            let (namespace, name) = other.rsplit_once("::").unwrap_or(("", other));
            match &schema[namespace]["commonTypes"][name] {
                Value::Null => return Err(format!("unknown type {other:?}")),
                common => read_type(schema, common)?,
            }
        }
    })
}

fn read_record(fields: &Fields, values: &Map<String, Value>, path: &str) -> Result<Value, String> {
    let mut kept = Map::new();
    for (name, field) in fields {
        let path = if path.is_empty() {
            name.clone()
        } else {
            format!("{path}.{name}")
        };
        match values.get(name) {
            None | Some(Value::Null) if !field.required => {}
            None => {
                return Err(format!(
                    "argument {path:?} is missing; it must be {}",
                    expected(&field.kind)
                ));
            }
            Some(value) => {
                let value = read_value(&field.kind, value, &path)?;
                kept.insert(name.clone(), value);
            }
        }
    }
    Ok(Value::Object(kept))
}

/// The one name in place of the attributes of an entity argument, among [`names`]. The tool
/// declares the entity's type, but which attributes the entity has depends on the call.
pub const OF_AN_ENTITY: &str = "attributes of an entity";

/// The names of the fields, or of the required ones, at any depth.
fn names(fields: &Fields, only_required: bool) -> Value {
    fields
        .iter()
        .filter(|(_, field)| field.required || !only_required)
        .map(|(name, field)| (name.clone(), names_in(&field.kind, only_required)))
        .collect::<Map<_, _>>()
        .into()
}

fn names_in(kind: &Type, only_required: bool) -> Value {
    match kind {
        Type::Record(fields) => names(fields, only_required),
        Type::Entity { .. } => json!({OF_AN_ENTITY: true}),
        _ => Value::Bool(true),
    }
}

fn record_has_undeclared(fields: &Fields, values: &Map<String, Value>) -> bool {
    values.iter().any(|(name, value)| {
        fields
            .get(name)
            .is_none_or(|field| has_undeclared(&field.kind, value))
    })
}

fn has_undeclared(kind: &Type, value: &Value) -> bool {
    match (kind, value) {
        (Type::Set(element), Value::Array(items)) => {
            items.iter().any(|item| has_undeclared(element, item))
        }
        (kind, Value::Object(value)) => object_has_undeclared(kind, value),
        _ => false,
    }
}

fn object_has_undeclared(kind: &Type, value: &Map<String, Value>) -> bool {
    match kind {
        Type::Record(fields) => record_has_undeclared(fields, value),
        // Only the parts of Cedar's JSON format are read from these.
        Type::Extension(_) => {
            has_other_than(value, &["__extn"]) || escaped_has_other(value, "__extn", &["fn", "arg"])
        }
        Type::Entity { .. } => {
            if value.contains_key("__entity") {
                has_other_than(value, &["__entity"])
                    || escaped_has_other(value, "__entity", &["type", "id"])
            } else {
                has_other_than(value, &["type", "id"])
            }
        }
        _ => false,
    }
}

fn has_other_than(value: &Map<String, Value>, known: &[&str]) -> bool {
    value.keys().any(|name| !known.contains(&name.as_str()))
}

fn escaped_has_other(value: &Map<String, Value>, escape: &str, known: &[&str]) -> bool {
    value
        .get(escape)
        .and_then(Value::as_object)
        .is_some_and(|inner| has_other_than(inner, known))
}

fn read_value(kind: &Type, value: &Value, path: &str) -> Result<Value, String> {
    let read = match (kind, value) {
        (Type::Text, Value::String(_)) | (Type::Bool, Value::Bool(_)) => Some(value.clone()),
        (Type::Long, Value::Number(number)) => whole_number(number).map(Value::from),
        (Type::Set(element), Value::Array(items)) => {
            let path = format!("{path}[]");
            return items
                .iter()
                .map(|item| read_value(element, item, &path))
                .collect::<Result<_, _>>()
                .map(Value::Array);
        }
        (Type::Record(fields), Value::Object(values)) => {
            return read_record(fields, values, path);
        }
        (Type::Extension(function), Value::String(text)) => extension(function, text),
        (Type::Extension("decimal"), Value::Number(number)) => {
            extension("decimal", &decimal_text(number))
        }
        // Cedar's own JSON format for an extension value.
        (Type::Extension(function), Value::Object(value)) => {
            let value = value.get("__extn").unwrap_or(&Value::Null);
            match (value["fn"].as_str(), value["arg"].as_str()) {
                (Some(called), Some(text)) if called == *function => extension(function, text),
                _ => None,
            }
        }
        (Type::Entity { name, ids }, Value::Object(value)) => {
            let escaped = value.get("__entity").and_then(Value::as_object);
            let entity = escaped.unwrap_or(value);
            let field = |name| entity.get(name).and_then(Value::as_str);
            match (field("type"), field("id")) {
                (Some(kind), Some(id))
                    if kind == name
                        && ids
                            .as_ref()
                            .is_none_or(|ids| ids.iter().any(|known| known == id)) =>
                {
                    Some(json!({"type": kind, "id": id}))
                }
                _ => None,
            }
        }
        _ => None,
    };
    read.ok_or_else(|| format!("argument {path:?} must be {}", expected(kind)))
}

/// The number as Cedar's `Long`. JSON does not tell `5` from `5.0`, so both are whole.
fn whole_number(number: &Number) -> Option<i64> {
    number.as_i64().or_else(|| {
        // Printing a whole floating-point number gives its digits and ".0".
        number.to_string().strip_suffix(".0")?.parse().ok()
    })
}

/// The number as Cedar writes a decimal, which always has a fraction.
fn decimal_text(number: &Number) -> String {
    let text = number.to_string();
    if text.contains(['.', 'e', 'E']) {
        text
    } else {
        format!("{text}.0")
    }
}

/// A value of an extension type, in Cedar's JSON format, if Cedar accepts `text` as one.
fn extension(function: &str, text: &str) -> Option<Value> {
    let value = json!({"__extn": {"fn": function, "arg": text}});
    Context::from_json_value(json!({ "value": value }), None)
        .is_ok()
        .then_some(value)
}

fn expected(kind: &Type) -> String {
    let expected = match kind {
        Type::Text => "a string",
        Type::Long => "a whole number",
        Type::Bool => "true or false",
        Type::Set(_) => "a list",
        Type::Record(_) => "an object",
        Type::Extension("ip") => "an IP address or range",
        Type::Extension("decimal") => "a number with at most 4 decimal places",
        Type::Extension("datetime") => "a date or time such as 2030-01-31T12:00:00Z",
        Type::Extension(_) => "a duration such as 1h30m",
        Type::Entity { name, ids } => {
            let known = if ids.is_some() { " it can have" } else { "" };
            return format!("an object with the type {name:?} and an id{known}");
        }
    };
    expected.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cedar_policy::schema_str_to_json_with_resolved_types;

    fn declared(input: &str) -> DeclaredArguments {
        let schema = format!(
            "entity User; entity McpServer;
             type Owner = {{ name: String, admin?: Bool }};
             namespace Shared {{ type Label = {{ key: String }}; entity Colour enum [\"red\"]; }}
             action \"s/t\" appliesTo {{
               principal: User, resource: McpServer, context: {{ input: {{ {input} }} }}
             }};"
        );
        let (schema, _) = schema_str_to_json_with_resolved_types(&schema).expect("schema");
        DeclaredArguments::from_schema(&schema, ["s/t"]).expect("types")
    }

    fn read(input: &str, arguments: Value) -> Result<(Value, bool), String> {
        let Value::Object(arguments) = arguments else {
            panic!("arguments are an object")
        };
        let declared = declared(input);
        let left_out = declared.leaves_out("s/t", &arguments);
        declared
            .read("s/t", &arguments)
            .map(|read| (read.expect("declared input"), left_out))
    }

    #[test]
    fn undeclared_arguments_are_left_out_at_any_depth() {
        const INPUT: &str = "id: String, owner: Owner, labels?: Set<Shared::Label>";
        assert_eq!(
            read(
                INPUT,
                json!({
                    "id": "T-1",
                    "owner": {"name": "a", "extra": {"deep": [1, null, 2.5]}},
                    "labels": [{"key": "k", "value": 1.5}],
                    "anything": [1, "two", null]
                })
            ),
            Ok((
                json!({"id": "T-1", "owner": {"name": "a"}, "labels": [{"key": "k"}]}),
                true
            ))
        );
        // One at any level is noticed, and none is claimed when there is none.
        for (arguments, left_out) in [
            (json!({"id": "T", "owner": {"name": "a"}, "x": null}), true),
            (json!({"id": "T", "owner": {"name": "a", "x": 1}}), true),
            (
                json!({"id": "T", "owner": {"name": "a"}, "labels": [{"key": "k", "x": 1}]}),
                true,
            ),
            (json!({"id": "T", "owner": {"name": "a"}}), false),
        ] {
            assert_eq!(read(INPUT, arguments).expect("accepted").1, left_out);
        }
    }

    #[test]
    fn null_in_an_optional_field_is_absent_and_in_a_required_one_is_wrong() {
        assert_eq!(
            read(
                "id: String, reason?: String",
                json!({"id": "T", "reason": null})
            ),
            Ok((json!({"id": "T"}), false))
        );
        assert_eq!(
            read("id: String", json!({"id": null})),
            Err("argument \"id\" must be a string".to_owned())
        );
        assert_eq!(
            read("owner: Owner", json!({"owner": {}})),
            Err("argument \"owner.name\" is missing; it must be a string".to_owned())
        );
    }

    #[test]
    fn a_wrong_type_names_the_field_and_what_it_must_be_but_not_the_value() {
        for (input, arguments, expected) in [
            ("v: String", json!({"v": 7}), "\"v\" must be a string"),
            ("v?: String", json!({"v": 7}), "\"v\" must be a string"),
            ("v: Long", json!({"v": 1.5}), "\"v\" must be a whole number"),
            ("v: Long", json!({"v": "1"}), "\"v\" must be a whole number"),
            (
                "v: Long",
                json!({"v": u64::MAX}),
                "\"v\" must be a whole number",
            ),
            (
                "v: Bool",
                json!({"v": "yes"}),
                "\"v\" must be true or false",
            ),
            ("v: Set<Long>", json!({"v": 1}), "\"v\" must be a list"),
            (
                "v: Set<Long>",
                json!({"v": [1, null]}),
                "\"v[]\" must be a whole number",
            ),
            ("v: Owner", json!({"v": []}), "\"v\" must be an object"),
            (
                "v: Set<Owner>",
                json!({"v": [{"name": "a", "admin": 1}]}),
                "\"v[].admin\" must be true or false",
            ),
            (
                "v: decimal",
                json!({"v": 0.12345}),
                "\"v\" must be a number with at most 4 decimal places",
            ),
            (
                "v: ipaddr",
                json!({"v": "secret"}),
                "\"v\" must be an IP address or range",
            ),
            (
                "v: User",
                json!({"v": "alice"}),
                "\"v\" must be an object with the type \"User\" and an id",
            ),
            (
                "v: User",
                json!({"v": {"type": "McpServer", "id": "alice"}}),
                "\"v\" must be an object with the type \"User\" and an id",
            ),
            (
                "v: Shared::Colour",
                json!({"v": {"type": "Shared::Colour", "id": "blue"}}),
                "\"v\" must be an object with the type \"Shared::Colour\" and an id it can have",
            ),
            (
                "v: decimal",
                json!({"v": {"__extn": {"fn": "ip", "arg": "10.0.0.1"}}}),
                "\"v\" must be a number with at most 4 decimal places",
            ),
        ] {
            assert_eq!(
                read(input, arguments),
                Err(format!("argument {expected}")),
                "{input}"
            );
        }
    }

    #[test]
    fn numbers_and_extension_values_are_read_as_their_declared_type() {
        assert_eq!(
            read("v: Long", json!({"v": 5.0})),
            Ok((json!({"v": 5}), false))
        );
        let cedar_format = json!({"__extn": {"fn": "decimal", "arg": "12.5"}});
        for value in [json!(12.5), json!("12.5"), cedar_format] {
            assert_eq!(
                read("v: decimal", json!({ "v": value })),
                Ok((
                    json!({"v": {"__extn": {"fn": "decimal", "arg": "12.5"}}}),
                    false
                ))
            );
        }
        assert!(read("v: decimal", json!({"v": 3})).is_ok());
        let red = json!({"type": "Shared::Colour", "id": "red"});
        let more = json!({"v": {"type": "Shared::Colour", "id": "red", "shade": "dark"}});
        assert_eq!(
            read("v: Shared::Colour", more),
            Ok((json!({"v": red}), true))
        );
        for value in [red.clone(), json!({"__entity": red})] {
            assert_eq!(
                read("v: Shared::Colour", json!({ "v": value })),
                Ok((json!({"v": red}), false))
            );
        }
        assert!(
            read(
                "a: ipaddr, b: datetime, c: duration",
                json!({"a": "10.0.0.0/8", "b": "2030-01-31", "c": "1h30m"})
            )
            .is_ok()
        );
    }
}
