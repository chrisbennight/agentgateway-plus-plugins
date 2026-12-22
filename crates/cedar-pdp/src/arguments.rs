//! The arguments of an MCP tool call that the schema declares, as a policy sees them.
//!
//! A tool can have an action of its own whose context declares some of its arguments, so that a
//! policy can read them. Only those are looked at: every argument the schema does not declare is
//! left out, at any depth, and the call is decided without it. A declared argument must have its
//! declared type, because a rule that reads it could not be decided otherwise.

use std::collections::{BTreeMap, HashMap};

use cedar_policy::Context;
use serde_json::{Map, Number, Value, json};

use crate::mapping::INPUT;

/// The declared type of an argument.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Type {
    Text,
    Long,
    Bool,
    Set(Box<Type>),
    Record(BTreeMap<String, Field>),
    /// One of Cedar's extension types, by the name of the function that makes a value of it.
    Extension(&'static str),
    Entity,
}

/// One field of a declared record.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Field {
    kind: Type,
    required: bool,
}

/// The declared arguments of every tool that has an action of its own, by the action's name. A
/// tool whose action declares no arguments has none here.
#[derive(Debug, Clone, Default)]
pub struct DeclaredArguments(HashMap<String, Option<BTreeMap<String, Field>>>);

/// The declared arguments of one call.
#[derive(Debug, PartialEq, Eq)]
pub struct Declared {
    /// The context's `input`, or `None` when the tool's action declares no arguments.
    pub input: Option<Value>,
    /// Whether the call had arguments the schema does not declare, which were left out.
    pub left_out: bool,
}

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
                let context = &schema[""]["actions"][tool]["appliesTo"]["context"];
                let input = if context.is_null() {
                    None
                } else {
                    match read_type(schema, context)
                        .map_err(|error| format!("tool action {tool:?}: {error}"))?
                    {
                        Type::Record(mut context) => context.remove(INPUT),
                        _ => None,
                    }
                };
                let fields = match input.map(|input| input.kind) {
                    None => None,
                    Some(Type::Record(fields)) => Some(fields),
                    Some(_) => {
                        return Err(format!(
                            "tool action {tool:?}: the context's \"input\" must be a record"
                        ));
                    }
                };
                Ok((tool.to_owned(), fields))
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// Whether the tool action `name` is declared.
    pub fn declares(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// The declared arguments among `input`, or why one of them cannot be used. The explanation
    /// names the argument as the schema does and never repeats a value from the call.
    pub fn read(&self, name: &str, input: &Map<String, Value>) -> Result<Declared, String> {
        let Some(fields) = self.0.get(name).and_then(Option::as_ref) else {
            return Ok(Declared {
                input: None,
                left_out: !input.is_empty(),
            });
        };
        let mut left_out = false;
        let input = read_record(fields, input, "", &mut left_out)?;
        Ok(Declared {
            input: Some(input),
            left_out,
        })
    }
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
        "Entity" => Type::Entity,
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

fn read_record(
    fields: &BTreeMap<String, Field>,
    values: &Map<String, Value>,
    path: &str,
    left_out: &mut bool,
) -> Result<Value, String> {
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
                let value = read_value(&field.kind, value, &path, left_out)?;
                kept.insert(name.clone(), value);
            }
        }
    }
    *left_out |= values.keys().any(|name| !fields.contains_key(name));
    Ok(Value::Object(kept))
}

fn read_value(
    kind: &Type,
    value: &Value,
    path: &str,
    left_out: &mut bool,
) -> Result<Value, String> {
    let read = match (kind, value) {
        (Type::Text, Value::String(_)) | (Type::Bool, Value::Bool(_)) => Some(value.clone()),
        (Type::Long, Value::Number(number)) => whole_number(number).map(Value::from),
        (Type::Set(element), Value::Array(items)) => {
            let path = format!("{path}[]");
            return items
                .iter()
                .map(|item| read_value(element, item, &path, left_out))
                .collect::<Result<_, _>>()
                .map(Value::Array);
        }
        (Type::Record(fields), Value::Object(values)) => {
            return read_record(fields, values, path, left_out);
        }
        (Type::Extension(function), Value::String(text)) => extension(function, text),
        (Type::Extension("decimal"), Value::Number(number)) => {
            extension("decimal", &decimal_text(number))
        }
        (Type::Entity, Value::Object(entity)) => match (entity.get("type"), entity.get("id")) {
            (Some(Value::String(kind)), Some(Value::String(id))) => {
                Some(json!({"type": kind, "id": id}))
            }
            _ => None,
        },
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

fn expected(kind: &Type) -> &'static str {
    match kind {
        Type::Text => "a string",
        Type::Long => "a whole number",
        Type::Bool => "true or false",
        Type::Set(_) => "a list",
        Type::Record(_) => "an object",
        Type::Extension("ip") => "an IP address or range",
        Type::Extension("decimal") => "a number with at most 4 decimal places",
        Type::Extension("datetime") => "a date or time such as 2030-01-31T12:00:00Z",
        Type::Extension(_) => "a duration such as 1h30m",
        Type::Entity => "an object with a type and an id",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cedar_policy::schema_str_to_json_with_resolved_types;

    fn declared(input: &str) -> DeclaredArguments {
        let schema = format!(
            "entity User; entity McpServer;
             type Owner = {{ name: String, admin?: Bool }};
             namespace Shared {{ type Label = {{ key: String }}; }}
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
        declared(input)
            .read("s/t", &arguments)
            .map(|read| (read.input.expect("declared input"), read.left_out))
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
                "\"v\" must be an object with a type and an id",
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
        for value in [json!(12.5), json!("12.5")] {
            assert_eq!(
                read("v: decimal", json!({ "v": value })),
                Ok((
                    json!({"v": {"__extn": {"fn": "decimal", "arg": "12.5"}}}),
                    false
                ))
            );
        }
        assert!(read("v: decimal", json!({"v": 3})).is_ok());
        assert!(
            read(
                "a: ipaddr, b: datetime, c: duration",
                json!({"a": "10.0.0.0/8", "b": "2030-01-31", "c": "1h30m"})
            )
            .is_ok()
        );
    }
}
