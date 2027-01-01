//! Minimal JSON Schema validator covering the subset used by
//! `schema/recipe.schema.json`: `$ref` (local), `type`, `const`, `enum`,
//! `required`, `properties`, `additionalProperties`, `items`, `oneOf`,
//! `minimum`, `maximum`. No external dependency is needed.

use serde_json::Value;

/// Validates `instance` against `schema`; returns human-readable errors
/// prefixed with the JSON path of the offending value.
pub fn validate(schema: &Value, instance: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    validate_with_root(schema, schema, instance, "$", &mut errors);
    errors
}

fn validate_with_root(
    root: &Value,
    schema: &Value,
    instance: &Value,
    path: &str,
    errors: &mut Vec<String>,
) {
    let Some(object) = schema.as_object() else {
        return;
    };

    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        if let Some(pointer) = reference.strip_prefix('#') {
            if let Some(target) = root.pointer(pointer) {
                validate_with_root(root, target, instance, path, errors);
                return;
            }
        }
        errors.push(format!("{path}: unresolved schema reference '{reference}'"));
        return;
    }

    if let Some(types) = object.get("type") {
        let allowed: Vec<&str> = match types {
            Value::String(single) => vec![single.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !allowed.is_empty() && !allowed.iter().any(|kind| type_matches(kind, instance)) {
            errors.push(format!(
                "{path}: expected {}, got {}",
                allowed.join(" or "),
                value_type(instance)
            ));
            return;
        }
    }

    if let Some(expected) = object.get("const") {
        if instance != expected {
            errors.push(format!(
                "{path}: expected constant {}, got {}",
                expected, instance
            ));
        }
    }

    if let Some(options) = object.get("enum").and_then(Value::as_array) {
        if !options.iter().any(|option| option == instance) {
            let rendered: Vec<String> = options.iter().map(Value::to_string).collect();
            errors.push(format!(
                "{path}: value {} is not one of [{}]",
                instance,
                rendered.join(", ")
            ));
        }
    }

    if let Some(minimum) = object.get("minimum").and_then(Value::as_f64) {
        if let Some(value) = instance.as_f64() {
            if value < minimum {
                errors.push(format!("{path}: {value} is less than minimum {minimum}"));
            }
        }
    }

    if let Some(maximum) = object.get("maximum").and_then(Value::as_f64) {
        if let Some(value) = instance.as_f64() {
            if value > maximum {
                errors.push(format!("{path}: {value} is greater than maximum {maximum}"));
            }
        }
    }

    if let Some(branches) = object.get("oneOf").and_then(Value::as_array) {
        let mut matches = 0;
        let mut best_errors: Option<Vec<String>> = None;
        for branch in branches {
            let mut branch_errors = Vec::new();
            validate_with_root(root, branch, instance, path, &mut branch_errors);
            if branch_errors.is_empty() {
                matches += 1;
            } else if best_errors
                .as_ref()
                .map_or(true, |current| branch_errors.len() < current.len())
            {
                best_errors = Some(branch_errors);
            }
        }
        if matches != 1 {
            if matches == 0 {
                let hint = best_errors
                    .and_then(|list| list.into_iter().next())
                    .unwrap_or_else(|| "no variant matched".to_string());
                errors.push(format!(
                    "{path}: does not match any allowed variant ({hint})"
                ));
            } else {
                errors.push(format!(
                    "{path}: matches {matches} schema variants; exactly one is required"
                ));
            }
        }
    }

    if let Some(map) = instance.as_object() {
        if let Some(required) = object.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(key) {
                    errors.push(format!("{path}: missing required field '{key}'"));
                }
            }
        }
        let properties = object.get("properties").and_then(Value::as_object);
        for (key, value) in map {
            let child_path = format!("{path}.{key}");
            if let Some(property_schema) = properties.and_then(|props| props.get(key)) {
                validate_with_root(root, property_schema, value, &child_path, errors);
            } else {
                match object.get("additionalProperties") {
                    Some(Value::Bool(false)) => {
                        errors.push(format!("{path}: unknown field '{key}'"));
                    }
                    Some(extra @ Value::Object(_)) => {
                        validate_with_root(root, extra, value, &child_path, errors);
                    }
                    _ => {}
                }
            }
        }
    }

    if let (Some(items), Some(array)) = (object.get("items"), instance.as_array()) {
        for (index, item) in array.iter().enumerate() {
            validate_with_root(root, items, item, &format!("{path}[{index}]"), errors);
        }
    }
}

fn type_matches(kind: &str, instance: &Value) -> bool {
    match kind {
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "boolean" => instance.is_boolean(),
        "null" => instance.is_null(),
        "integer" => instance.as_f64().is_some_and(|value| value.fract() == 0.0),
        "number" => instance.is_number(),
        _ => true,
    }
}

fn value_type(instance: &Value) -> &'static str {
    match instance {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number)
            if number.is_f64() && number.as_f64().is_some_and(|v| v.fract() != 0.0) =>
        {
            "number"
        }
        Value::Number(_) => "integer",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::validate;
    use serde_json::json;

    #[test]
    fn accepts_matching_object() {
        let schema = json!({
            "type": "object",
            "required": ["id"],
            "additionalProperties": false,
            "properties": { "id": { "type": "string" } }
        });
        assert!(validate(&schema, &json!({ "id": "demo" })).is_empty());
    }

    #[test]
    fn reports_missing_required_and_unknown_fields() {
        let schema = json!({
            "type": "object",
            "required": ["id"],
            "additionalProperties": false,
            "properties": { "id": { "type": "string" } }
        });
        let errors = validate(&schema, &json!({ "name": "x" }));
        assert!(errors
            .iter()
            .any(|err| err.contains("missing required field 'id'")));
        assert!(errors
            .iter()
            .any(|err| err.contains("unknown field 'name'")));
    }

    #[test]
    fn resolves_local_refs_and_one_of() {
        let schema = json!({
            "$defs": {
                "tagged": {
                    "oneOf": [
                        { "type": "object", "required": ["type", "url"],
                          "properties": { "type": { "const": "http" }, "url": { "type": "string" } },
                          "additionalProperties": false },
                        { "type": "object", "required": ["type"],
                          "properties": { "type": { "const": "process" } },
                          "additionalProperties": false }
                    ]
                }
            },
            "type": "object",
            "properties": { "health": { "$ref": "#/$defs/tagged" } }
        });
        assert!(validate(
            &schema,
            &json!({ "health": { "type": "http", "url": "http://x" } })
        )
        .is_empty());
        assert!(validate(&schema, &json!({ "health": { "type": "process" } })).is_empty());
        let errors = validate(&schema, &json!({ "health": { "type": "port" } }));
        assert!(!errors.is_empty());
    }

    #[test]
    fn checks_enum_and_integer_types() {
        let schema = json!({ "type": "integer", "enum": [1, 2] });
        assert!(validate(&schema, &json!(2)).is_empty());
        assert!(!validate(&schema, &json!(3)).is_empty());
        assert!(!validate(&schema, &json!("2")).is_empty());
    }
}
