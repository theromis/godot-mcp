//! Minimal JSON-Schema checks for tool arguments: unknown keys (`additionalProperties: false`),
//! required keys, primitive types, enums and the numeric `minimum` / `maximum` of a parameter.
//!
//! Catching wrong types here gives the caller an immediate, specific error instead of a
//! script error inside the editor that would only surface as a timeout.

use serde_json::{Map, Number, Value};

/// The largest whole number that JSON keeps (2^53 - 1). The editor and the running game read
/// every JSON number as a 64-bit float, where a larger one may become another number.
pub const MAX_EXACT_INTEGER: i64 = 9_007_199_254_740_991;

/// The first integer in `value` beyond [`MAX_EXACT_INTEGER`] in either direction, with its place
/// (`properties.ids[1]`; `at` is the place of `value` itself).
pub fn inexact_integer(value: &Value, at: &str) -> Option<(String, Number)> {
    match value {
        Value::Number(number) => {
            let exact = match number.as_i64() {
                Some(whole) => (-MAX_EXACT_INTEGER..=MAX_EXACT_INTEGER).contains(&whole),
                None => !number.is_u64(),
            };
            (!exact).then(|| (at.to_string(), number.clone()))
        }
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(index, item)| inexact_integer(item, &format!("{at}[{index}]"))),
        Value::Object(map) => map.iter().find_map(|(key, item)| {
            let place = if at.is_empty() {
                key.clone()
            } else {
                format!("{at}.{key}")
            };
            inexact_integer(item, &place)
        }),
        _ => None,
    }
}

/// The integer a float holds exactly, such as 3 for `3.0`.
fn whole_float(value: &Value) -> Option<i64> {
    let number = value.as_f64()?;
    (value.is_f64() && number.fract() == 0.0 && number.abs() <= MAX_EXACT_INTEGER as f64)
        .then_some(number as i64)
}

/// Turns each whole number that is written as a float (`3.0`) into an integer where `schema` asks
/// for one, nested objects and arrays included: some clients write every number as a float, and
/// a reader of integers would take such a number for a missing one.
pub fn whole_floats_to_integers(schema: &Value, value: &mut Value) {
    if schema.get("type").and_then(Value::as_str) == Some("integer") {
        if let Some(whole) = whole_float(value) {
            *value = Value::from(whole);
        }
        return;
    }
    match value {
        Value::Object(map) => {
            for (name, item) in map {
                if let Some(property) = schema.get("properties").and_then(|all| all.get(name)) {
                    whole_floats_to_integers(property, item);
                }
            }
        }
        Value::Array(items) => {
            if let Some(schema) = schema.get("items") {
                for item in items {
                    whole_floats_to_integers(schema, item);
                }
            }
        }
        _ => {}
    }
}

/// Checks `arguments` against `schema`. An integer must be one: see [`whole_floats_to_integers`],
/// which comes first.
pub fn validate_arguments(schema: &Value, arguments: &Value) -> Result<(), String> {
    let empty = Map::new();
    let arguments = match arguments {
        Value::Object(map) => map,
        Value::Null => &empty,
        other => {
            return Err(format!(
                "arguments must be an object, got {}",
                type_name(other)
            ));
        }
    };

    if let Some(problem) = unknown_parameters(schema, arguments) {
        return Err(problem);
    }

    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for name in required.iter().filter_map(Value::as_str) {
            if arguments.get(name).is_none_or(Value::is_null) {
                return Err(format!("Missing required parameter: {name}"));
            }
        }
    }

    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    for (name, value) in arguments {
        if value.is_null() {
            continue;
        }
        let Some(property) = properties.get(name) else {
            continue;
        };
        check_value(name, value, property)?;
    }
    Ok(())
}

/// A key the schema does not declare would otherwise be dropped without a word, and the tool
/// would report success for a call that did not do what was asked. A null value is absent.
fn unknown_parameters(schema: &Value, arguments: &Map<String, Value>) -> Option<String> {
    if schema.get("additionalProperties") != Some(&Value::Bool(false)) {
        return None;
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    let declared = |name: &str| properties.is_some_and(|properties| properties.contains_key(name));
    let unknown: Vec<&str> = arguments
        .iter()
        .filter(|(name, value)| !value.is_null() && !declared(name))
        .map(|(name, _)| name.as_str())
        .collect();
    if unknown.is_empty() {
        return None;
    }
    let quoted = |names: Vec<&str>| {
        names
            .iter()
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let accepted: Vec<&str> = properties
        .map(|properties| properties.keys().map(String::as_str).collect())
        .unwrap_or_default();
    let noun = if unknown.len() == 1 {
        "Unknown parameter"
    } else {
        "Unknown parameters"
    };
    Some(if accepted.is_empty() {
        format!("{noun} {}: this tool takes no parameters", quoted(unknown))
    } else {
        format!(
            "{noun} {}; accepted parameters: {}",
            quoted(unknown),
            quoted(accepted)
        )
    })
}

fn check_value(name: &str, value: &Value, property: &Value) -> Result<(), String> {
    if let Some(expected) = property.get("type").and_then(Value::as_str) {
        if !matches_type(value, expected) {
            return Err(format!(
                "Parameter '{name}' must be {} {expected}, got {}",
                article(expected),
                type_name(value)
            ));
        }
        if expected == "array"
            && let (Some(items), Some(item_type)) = (
                value.as_array(),
                property
                    .get("items")
                    .and_then(|items| items.get("type"))
                    .and_then(Value::as_str),
            )
            && let Some(bad) = items.iter().find(|item| !matches_type(item, item_type))
        {
            return Err(format!(
                "Every item of '{name}' must be {} {item_type}, got {}",
                article(item_type),
                type_name(bad)
            ));
        }
    }

    if let Some(number) = value.as_f64() {
        if let Some(minimum) = property.get("minimum").and_then(Value::as_f64)
            && number < minimum
        {
            return Err(format!(
                "Parameter '{name}' must be at least {minimum}, got {number}"
            ));
        }
        if let Some(maximum) = property.get("maximum").and_then(Value::as_f64)
            && number > maximum
        {
            return Err(format!(
                "Parameter '{name}' must be at most {maximum}, got {number}"
            ));
        }
    }

    if let Some(allowed) = property.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        let options: Vec<String> = allowed.iter().map(Value::to_string).collect();
        return Err(format!(
            "Parameter '{name}' must be one of {}",
            options.join(", ")
        ));
    }
    Ok(())
}

fn matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        _ => true,
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn article(type_name: &str) -> &'static str {
    if type_name.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "count": {"type": "integer"},
                "flag": {"type": "boolean"},
                "map": {"type": "object"},
                "list": {"type": "array", "items": {"type": "string"}},
                "mode": {"type": "string", "enum": ["a", "b"]}
            },
            "required": ["path"]
        })
    }

    #[test]
    fn a_number_outside_its_documented_range_is_refused_with_the_range() {
        let schema = json!({
            "type": "object",
            "properties": {"line": {"type": "integer", "minimum": 1, "maximum": 10}}
        });
        assert!(validate_arguments(&schema, &json!({"line": 1})).is_ok());
        assert!(validate_arguments(&schema, &json!({"line": 10})).is_ok());
        let low = validate_arguments(&schema, &json!({"line": 0})).unwrap_err();
        assert!(
            low.contains("'line'") && low.contains("at least 1") && low.contains("got 0"),
            "{low}"
        );
        let high = validate_arguments(&schema, &json!({"line": 11})).unwrap_err();
        assert!(high.contains("at most 10"), "{high}");
        // A wrong type is still reported as a wrong type, not as a range.
        let wrong = validate_arguments(&schema, &json!({"line": "3"})).unwrap_err();
        assert!(wrong.contains("must be an integer"), "{wrong}");
    }

    #[test]
    fn accepts_valid_arguments() {
        let args =
            json!({"path": "x", "count": 3, "flag": true, "map": {}, "list": ["a"], "mode": "a"});
        assert_eq!(validate_arguments(&schema(), &args), Ok(()));
    }

    #[test]
    fn a_whole_number_written_as_a_float_becomes_an_integer_where_one_is_asked_for() {
        let schema = json!({
            "type": "object",
            "properties": {
                "count": {"type": "integer"},
                "scale": {"type": "number"},
                "any": {"type": ["integer", "string"]},
                "free": {"type": "object"},
                "size": {"type": "array", "items": {"type": "integer"}},
                "steps": {"type": "array", "items": {
                    "type": "object",
                    "properties": {"frames": {"type": "integer"}}
                }}
            }
        });
        let mut args = json!({
            "count": 3.0, "scale": 3.0, "any": 3.0, "free": {"count": 3.0},
            "size": [1.0, 2], "steps": [{"frames": -4.0}], "undeclared": 3.0
        });
        whole_floats_to_integers(&schema, &mut args);
        assert_eq!(
            args,
            json!({
                "count": 3, "scale": 3.0, "any": 3.0, "free": {"count": 3.0},
                "size": [1, 2], "steps": [{"frames": -4}], "undeclared": 3.0
            })
        );
    }

    #[test]
    fn a_float_that_is_not_an_exact_whole_number_is_no_integer() {
        for number in [
            2.5,
            1e300,
            9_007_199_254_740_992.0,
            -9_007_199_254_740_992.0,
        ] {
            let mut args = json!({"path": "x", "count": number});
            whole_floats_to_integers(&schema(), &mut args);
            assert_eq!(args["count"], json!(number));
            let refused = validate_arguments(&schema(), &args).expect_err("no integer");
            assert!(refused.contains("must be an integer"), "{refused}");
        }
    }

    #[test]
    fn missing_or_null_required_argument_is_named() {
        let err = validate_arguments(&schema(), &json!({})).expect_err("missing");
        assert!(err.contains("path"), "{err}");
        let err = validate_arguments(&schema(), &json!({"path": null})).expect_err("null");
        assert!(err.contains("path"), "{err}");
    }

    #[test]
    fn wrong_types_name_the_parameter_and_both_types() {
        let err = validate_arguments(&schema(), &json!({"path": 5})).expect_err("type");
        assert!(
            err.contains("'path'") && err.contains("string") && err.contains("number"),
            "{err}"
        );

        let err =
            validate_arguments(&schema(), &json!({"path": "x", "count": 1.5})).expect_err("int");
        assert!(err.contains("integer"), "{err}");

        let err =
            validate_arguments(&schema(), &json!({"path": "x", "list": [1]})).expect_err("items");
        assert!(err.contains("list"), "{err}");
    }

    #[test]
    fn enum_violations_list_the_options() {
        let err =
            validate_arguments(&schema(), &json!({"path": "x", "mode": "c"})).expect_err("enum");
        assert!(err.contains("\"a\"") && err.contains("\"b\""), "{err}");
    }

    #[test]
    fn non_object_arguments_are_rejected_and_null_means_empty() {
        assert!(validate_arguments(&schema(), &json!("text")).is_err());
        let optional = json!({"type": "object", "properties": {}});
        assert_eq!(validate_arguments(&optional, &Value::Null), Ok(()));
    }

    fn closed(mut schema: Value) -> Value {
        schema["additionalProperties"] = json!(false);
        schema
    }

    #[test]
    fn unknown_properties_are_ignored_when_the_schema_allows_them() {
        assert_eq!(
            validate_arguments(&schema(), &json!({"path": "x", "extra": 1})),
            Ok(())
        );
    }

    #[test]
    fn unknown_properties_are_refused_with_the_accepted_names() {
        let err = validate_arguments(&closed(schema()), &json!({"path": "x", "content": "y"}))
            .expect_err("unknown");
        assert!(err.contains("Unknown parameter 'content'"), "{err}");
        for name in ["path", "count", "flag", "map", "list", "mode"] {
            assert!(err.contains(&format!("'{name}'")), "{name} missing: {err}");
        }

        let err = validate_arguments(&closed(schema()), &json!({"pth": "x", "cont": 1}))
            .expect_err("two unknown");
        assert!(
            err.contains("Unknown parameters") && err.contains("'pth'") && err.contains("'cont'"),
            "{err}"
        );
        // The unknown key is named before the missing required one it probably misspells.
        assert!(!err.contains("Missing required"), "{err}");
    }

    #[test]
    fn a_null_unknown_property_counts_as_absent() {
        assert_eq!(
            validate_arguments(&closed(schema()), &json!({"path": "x", "extra": null})),
            Ok(())
        );
    }

    #[test]
    fn a_tool_without_parameters_says_so() {
        let schema = json!({"type": "object", "properties": {}, "additionalProperties": false});
        assert_eq!(validate_arguments(&schema, &json!({})), Ok(()));
        let err = validate_arguments(&schema, &json!({"verbose": true})).expect_err("unknown");
        assert!(
            err.contains("'verbose'") && err.contains("takes no parameters"),
            "{err}"
        );
    }
}
