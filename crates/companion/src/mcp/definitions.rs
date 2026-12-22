//! How a changed tool definition differs from an earlier one, as far as review is concerned.
//!
//! - **Not at all:** whitespace in descriptive text, key order, icons, the order of `required`,
//!   and the tool's `name`, which gains the server's name as a prefix when a second server is
//!   added. None of these can affect the model or the call.
//! - **In wording:** titles, descriptions, examples and comments, at any depth of the schemas,
//!   and fields that state nothing about behaviour, such as `_meta`. A call to the tool still
//!   means what was approved, so the approved wording can stand in for the new one.
//! - **In behaviour:** everything else: what the schemas accept and return, the behaviour hints in
//!   `annotations`, and `execution`.

use serde_json::{Map, Value};

/// A definition prepared for comparison with others, so that comparing many with one prepares that
/// one only once.
pub struct Comparable {
    with_wording: Value,
    behaviour: Value,
}

impl Comparable {
    pub fn new(definition: &Value) -> Self {
        Self {
            with_wording: comparable(definition, Wording::Compared),
            behaviour: comparable(definition, Wording::Ignored),
        }
    }

    /// Whether review needs no new decision to treat one as the other.
    pub fn same_for_review(&self, other: &Self) -> bool {
        self.with_wording == other.with_wording
    }

    /// Whether the two differ in wording at most.
    pub fn same_behaviour(&self, other: &Self) -> bool {
        self.behaviour == other.behaviour
    }
}

#[derive(Clone, Copy)]
enum Wording {
    /// Kept, with every run of whitespace counted as one space.
    Compared,
    Ignored,
}

impl Wording {
    fn keep(self, value: &Value) -> Option<Value> {
        match self {
            Self::Ignored => None,
            Self::Compared => Some(match value {
                Value::String(text) => {
                    Value::String(text.split_whitespace().collect::<Vec<_>>().join(" "))
                }
                other => other.clone(),
            }),
        }
    }
}

/// The parts of a tool definition that count in a comparison.
fn comparable(definition: &Value, wording: Wording) -> Value {
    let Value::Object(fields) = definition else {
        return definition.clone();
    };
    collect(fields, |key, value| match key {
        "name" | "icons" => None,
        "inputSchema" | "outputSchema" => Some(schema(value, wording)),
        "annotations" => match value {
            // Annotations that say nothing that counts are as good as none.
            Value::Object(hints) => Some(collect(hints, |key, value| match key {
                "title" => wording.keep(value),
                _ => Some(value.clone()),
            }))
            .filter(|hints| hints != &Value::Object(Map::new())),
            other => Some(other.clone()),
        },
        "execution" => Some(value.clone()),
        _ => wording.keep(value),
    })
}

fn collect(fields: &Map<String, Value>, keep: impl Fn(&str, &Value) -> Option<Value>) -> Value {
    Value::Object(
        fields
            .iter()
            .filter_map(|(key, value)| Some((key.clone(), keep(key, value)?)))
            .collect(),
    )
}

/// The parts of a JSON Schema that count. A property may itself be called `description`, so the
/// keywords that hold wording are recognised only where a schema has its keywords.
fn schema(value: &Value, wording: Wording) -> Value {
    match value {
        Value::Object(fields) => collect(fields, |key, value| match (key, value) {
            ("title" | "description" | "$comment", Value::String(_)) => wording.keep(value),
            ("examples" | "example", _) => wording.keep(value),
            ("required" | "type", Value::Array(names)) => Some(unordered(names)),
            (
                "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas",
                Value::Object(named),
            ) => Some(collect(named, |_, value| Some(schema(value, wording)))),
            // What each property needs beside it: the names of others, or in `dependencies` a
            // schema instead.
            ("dependentRequired" | "dependencies", Value::Object(named)) => {
                Some(collect(named, |_, value| {
                    Some(match value {
                        Value::Array(names) => unordered(names),
                        other => schema(other, wording),
                    })
                }))
            }
            ("enum" | "const" | "default", _) => Some(value.clone()),
            _ => Some(schema(value, wording)),
        }),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| schema(item, wording)).collect())
        }
        other => other.clone(),
    }
}

fn unordered(names: &[Value]) -> Value {
    let mut names = names.to_vec();
    names.sort_by_cached_key(Value::to_string);
    Value::Array(names)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn same_for_review(a: &Value, b: &Value) -> bool {
        Comparable::new(a).same_for_review(&Comparable::new(b))
    }

    fn same_behaviour(a: &Value, b: &Value) -> bool {
        Comparable::new(a).same_behaviour(&Comparable::new(b))
    }

    fn tool() -> Value {
        json!({
            "name": "docs_search",
            "title": "Search",
            "description": "Search the documents.\nReturns ten.",
            "icons": [{"src": "https://docs.example/a.png"}],
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": ["string", "null"], "description": "What to find", "pattern": "a b"},
                    "description": {"type": "string", "description": "A property of this name"},
                    "filter": {"type": "object", "properties": {
                        "kind": {"enum": ["guide", "note"], "title": "Kind", "examples": ["guide"]}
                    }},
                    "pages": {"type": "array", "items": {"anyOf": [
                        {"type": "integer", "description": "A page"}, {"$ref": "#/$defs/range"}
                    ]}}
                },
                "$defs": {"range": {"type": "string", "$comment": "Such as 1-3"}},
                "required": ["query", "filter"],
                "dependentRequired": {"title": ["query", "filter"]}
            },
            "outputSchema": {"type": "object", "properties": {
                "hits": {"type": "integer", "description": "How many"}
            }},
            "annotations": {"title": "Search", "readOnlyHint": true},
            "_meta": {"release": "1.0.0"}
        })
    }

    fn with(path: &str, value: Value) -> Value {
        let mut changed = tool();
        *changed.pointer_mut(path).expect(path) = value;
        changed
    }

    #[test]
    fn changes_that_cannot_affect_the_model_or_the_call_need_no_review() {
        let mut without_icons = tool();
        without_icons.as_object_mut().unwrap().remove("icons");
        for changed in [
            without_icons,
            with("/name", json!("search")),
            with("/icons/0/src", json!("https://docs.example/b.png")),
            with(
                "/description",
                json!(" Search the documents. Returns  ten.\n"),
            ),
            with(
                "/inputSchema/properties/query/description",
                json!("What to\n find"),
            ),
            with("/inputSchema/required", json!(["filter", "query"])),
            with(
                "/inputSchema/dependentRequired/title",
                json!(["filter", "query"]),
            ),
            with(
                "/inputSchema/properties/query/type",
                json!(["null", "string"]),
            ),
        ] {
            assert!(same_for_review(&tool(), &changed), "{changed}");
            assert!(same_behaviour(&tool(), &changed), "{changed}");
        }
    }

    #[test]
    fn edited_text_is_a_change_of_wording_at_any_depth() {
        let mut added = tool();
        added["inputSchema"]["properties"]["filter"]["description"] = json!("Narrow it down");
        added["inputSchema"]["title"] = json!("Search arguments");
        let mut removed = tool();
        removed["inputSchema"]["properties"]["query"]
            .as_object_mut()
            .unwrap()
            .remove("description");
        for changed in [
            added,
            removed,
            with("/title", json!("Find")),
            with("/description", json!("Search the documents")),
            with("/annotations/title", json!("Find")),
            with("/_meta/release", json!("1.0.1")),
            with(
                "/inputSchema/properties/query/description",
                json!("What to look for."),
            ),
            with(
                "/inputSchema/properties/description/description",
                json!("Edited"),
            ),
            with(
                "/inputSchema/properties/filter/properties/kind/title",
                json!("Type"),
            ),
            with(
                "/inputSchema/properties/filter/properties/kind/examples",
                json!(["note"]),
            ),
            with(
                "/inputSchema/properties/pages/items/anyOf/0/description",
                json!("One page"),
            ),
            with("/inputSchema/$defs/range/$comment", json!("Such as 1-9")),
            with(
                "/outputSchema/properties/hits/description",
                json!("Number of hits"),
            ),
        ] {
            assert!(!same_for_review(&tool(), &changed), "{changed}");
            assert!(same_behaviour(&tool(), &changed), "{changed}");
        }
    }

    #[test]
    fn a_title_in_annotations_that_say_nothing_else_is_wording() {
        let mut plain = tool();
        plain.as_object_mut().unwrap().remove("annotations");
        let mut titled = plain.clone();
        titled["annotations"] = json!({"title": "Search"});
        assert!(!same_for_review(&plain, &titled));
        assert!(same_behaviour(&plain, &titled));
        titled["annotations"]["readOnlyHint"] = json!(true);
        assert!(!same_behaviour(&plain, &titled));
        plain["annotations"] = json!({});
        assert!(same_for_review(&plain, &{
            let mut without = plain.clone();
            without.as_object_mut().unwrap().remove("annotations");
            without
        }));
    }

    #[test]
    fn a_change_to_what_is_accepted_returned_or_promised_is_a_change_of_behaviour() {
        let mut renamed = tool();
        let properties = renamed["inputSchema"]["properties"]
            .as_object_mut()
            .unwrap();
        let property = properties.remove("description").unwrap();
        properties.insert("summary".to_owned(), property);
        let mut defaulted = tool();
        defaulted["inputSchema"]["properties"]["query"]["default"] = json!("all");
        let mut executed = tool();
        executed["execution"] = json!({"taskSupport": "required"});
        for changed in [
            renamed,
            defaulted,
            executed,
            with("/inputSchema/properties/query/pattern", json!("a  b")),
            with("/inputSchema/properties/query/type", json!("string")),
            with("/inputSchema/required", json!(["query"])),
            with("/inputSchema/dependentRequired/title", json!(["query"])),
            with(
                "/inputSchema/dependentRequired",
                json!({"title": ["query", "filter"], "description": ["query"]}),
            ),
            with(
                "/inputSchema/properties/filter/properties/kind/enum",
                json!(["guide"]),
            ),
            with(
                "/inputSchema/properties/pages/items/anyOf/0/type",
                json!("number"),
            ),
            with("/inputSchema/$defs/range/type", json!("integer")),
            with("/outputSchema/properties/hits/type", json!("string")),
            with("/annotations/readOnlyHint", json!(false)),
        ] {
            assert!(!same_behaviour(&tool(), &changed), "{changed}");
            assert!(!same_for_review(&tool(), &changed), "{changed}");
        }
    }
}
