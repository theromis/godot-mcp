//! Minimal JSON-Schema checks for tool arguments, nested objects and arrays included: unknown
//! keys (`additionalProperties: false`), required keys, primitive types, enums and the numeric
//! `minimum` / `maximum` of a parameter.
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

    check_object("", arguments, schema)
}

/// Checks the keys of one object and their values. `at` is its place in the arguments, such as
/// `steps[0]`; empty for the arguments themselves.
fn check_object(at: &str, object: &Map<String, Value>, schema: &Value) -> Result<(), String> {
    if let Some(problem) = unknown_keys(at, object, schema) {
        return Err(problem);
    }

    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for name in required.iter().filter_map(Value::as_str) {
            if object.get(name).is_none_or(Value::is_null) {
                return Err(if at.is_empty() {
                    format!("Missing required parameter: {name}")
                } else {
                    format!("Missing required key '{name}' in {at}")
                });
            }
        }
    }

    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    for (name, value) in object {
        if value.is_null() {
            continue;
        }
        let Some(property) = properties.get(name) else {
            continue;
        };
        if at.is_empty() {
            check_value(name, value, property)?;
        } else {
            check_value(&format!("{at}.{name}"), value, property)?;
        }
    }
    Ok(())
}

/// A key the schema does not declare would otherwise be dropped without a word, and the tool
/// would report success for a call that did not do what was asked. A null value is absent.
fn unknown_keys(at: &str, object: &Map<String, Value>, schema: &Value) -> Option<String> {
    if schema.get("additionalProperties") != Some(&Value::Bool(false)) {
        return None;
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    let declared = |name: &str| properties.is_some_and(|properties| properties.contains_key(name));
    let unknown: Vec<&str> = object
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
            .map(|name| format!("'{}'", shortened(name)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let accepted: Vec<&str> = properties
        .map(|properties| properties.keys().map(String::as_str).collect())
        .unwrap_or_default();
    let plural = if unknown.len() == 1 { "" } else { "s" };
    let unknown = quoted(unknown);
    Some(if !at.is_empty() {
        format!(
            "Unknown key{plural} {unknown} in {at}; accepted keys: {}",
            quoted(accepted)
        )
    } else if accepted.is_empty() {
        format!("Unknown parameter{plural} {unknown}: this tool takes no parameters")
    } else {
        format!(
            "Unknown parameter{plural} {unknown}; accepted parameters: {}",
            quoted(accepted)
        )
    })
}

/// A name as an error shows it: a key can be as long as the message it came in.
fn shortened(name: &str) -> String {
    const SHOWN: usize = 80;
    match name.char_indices().nth(SHOWN) {
        Some((end, _)) => format!("{}...", &name[..end]),
        None => name.to_string(),
    }
}

fn check_value(name: &str, value: &Value, property: &Value) -> Result<(), String> {
    if let Some(expected) = property.get("type").and_then(Value::as_str)
        && !matches_type(value, expected)
    {
        return Err(format!(
            "Parameter '{name}' must be {} {expected}, got {}",
            article(expected),
            type_name(value)
        ));
    }

    if let Some(object) = value.as_object() {
        check_object(name, object, property)?;
    }
    if let (Some(items), Some(schema)) = (value.as_array(), property.get("items")) {
        for (index, item) in items.iter().enumerate() {
            check_value(&format!("{name}[{index}]"), item, schema)?;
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

    fn nested() -> Value {
        json!({
            "type": "object",
            "properties": {
                "spot": {
                    "type": "object",
                    "properties": {"x": {"type": "integer"}, "side": {"type": "string", "enum": ["l", "r"]}},
                    "required": ["x"],
                    "additionalProperties": false
                },
                "steps": {"type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "frames": {"type": "integer", "minimum": 1},
                        "names": {"type": "array", "items": {"type": "string"}}
                    },
                    "additionalProperties": false
                }},
                "free": {"type": "object"}
            },
            "additionalProperties": false
        })
    }

    #[test]
    fn an_unknown_key_inside_an_object_or_a_list_is_refused_with_its_place() {
        let refused = |args: Value| validate_arguments(&nested(), &args).expect_err("unknown key");
        let spot = refused(json!({"spot": {"x": 1, "sde": "l"}}));
        assert!(
            spot.contains("Unknown key 'sde' in spot")
                && spot.contains("accepted keys: 'side', 'x'"),
            "{spot}"
        );
        let step = refused(json!({"steps": [{"frames": 1}, {"frames": 2, "frame": 3, "nam": []}]}));
        assert!(
            step.contains("Unknown keys 'frame', 'nam' in steps[1]"),
            "{step}"
        );
        // A null value is absent, and a map without declared keys takes any.
        for fine in [
            json!({"spot": {"x": 1, "sde": null}}),
            json!({"free": {"anything": {"goes": 1}}}),
        ] {
            assert_eq!(validate_arguments(&nested(), &fine), Ok(()), "{fine}");
        }
    }

    #[test]
    fn a_nested_value_is_checked_like_a_parameter() {
        let refused = |args: Value| validate_arguments(&nested(), &args).expect_err("refused");
        for (args, wanted) in [
            (json!({"spot": {}}), "Missing required key 'x' in spot"),
            (json!({"spot": {"x": "1"}}), "'spot.x' must be an integer"),
            (
                json!({"spot": {"x": 1, "side": "up"}}),
                "'spot.side' must be one of",
            ),
            (
                json!({"steps": [{"frames": 0}]}),
                "'steps[0].frames' must be at least 1",
            ),
            (
                json!({"steps": [{"names": ["a", 5]}]}),
                "'steps[0].names[1]' must be a string",
            ),
            (
                json!({"steps": [null]}),
                "'steps[0]' must be an object, got null",
            ),
        ] {
            let message = refused(args);
            assert!(message.contains(wanted), "{message}");
        }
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
