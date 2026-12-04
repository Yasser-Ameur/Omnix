//! Structured-output schemas travel through two normalisers because the two
//! vendors accept different subsets of JSON Schema: Claude refuses numeric
//! and length bounds in `output_config.format`, OpenAI's strict mode
//! requires `additionalProperties: false` and every property required.
//! Neither vendor's strict mode resolves a `$ref`, so a schema built with
//! one (the only way JSON Schema expresses recursion) is refused outright
//! rather than guessed at.

use anyhow::{Result, bail};
use serde_json::Value;

/// Bounds Claude's `output_config.format` rejects.
const CLAUDE_STRIPPED_KEYS: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
];

/// Refuse a schema that uses `$ref`: the one way JSON Schema expresses
/// recursion, and neither provider's strict mode resolves it.
pub fn refuse_recursion(schema: &Value) -> Result<()> {
    fn walk(v: &Value) -> bool {
        match v {
            Value::Object(map) => map.contains_key("$ref") || map.values().any(walk),
            Value::Array(items) => items.iter().any(walk),
            _ => false,
        }
    }
    if walk(schema) {
        bail!("schema uses $ref, which reads as recursive; inline it instead");
    }
    Ok(())
}

/// Strip numeric and length bounds Claude's structured output refuses.
pub fn for_anthropic(schema: &Value) -> Result<Value> {
    refuse_recursion(schema)?;
    fn strip(v: &mut Value) {
        match v {
            Value::Object(map) => {
                for key in CLAUDE_STRIPPED_KEYS {
                    map.remove(*key);
                }
                for child in map.values_mut() {
                    strip(child);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut out = schema.clone();
    strip(&mut out);
    Ok(out)
}

/// `additionalProperties: false` and every property required, at every
/// object level, the shape OpenAI's strict structured output demands.
pub fn for_openai(schema: &Value) -> Result<Value> {
    refuse_recursion(schema)?;
    fn tighten(v: &mut Value) {
        if let Value::Object(map) = v {
            if let Some(Value::Object(props)) = map.get("properties").cloned() {
                let keys: Vec<String> = props.keys().cloned().collect();
                map.insert(
                    "required".into(),
                    Value::Array(keys.into_iter().map(Value::String).collect()),
                );
                map.insert("additionalProperties".into(), Value::Bool(false));
            }
            for child in map.values_mut() {
                tighten(child);
            }
        } else if let Value::Array(items) = v {
            items.iter_mut().for_each(tighten);
        }
    }
    let mut out = schema.clone();
    tighten(&mut out);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn anthropic_form_strips_bounds_but_keeps_types_and_descriptions() {
        let schema = json!({
            "type": "object",
            "properties": {
                "age": {"type": "integer", "minimum": 0, "maximum": 120},
                "name": {"type": "string", "minLength": 1, "description": "who"}
            }
        });
        let out = for_anthropic(&schema).unwrap();
        assert_eq!(out["properties"]["age"]["type"], "integer");
        assert!(out["properties"]["age"].get("minimum").is_none());
        assert!(out["properties"]["age"].get("maximum").is_none());
        assert!(out["properties"]["name"].get("minLength").is_none());
        assert_eq!(out["properties"]["name"]["description"], "who");
    }

    #[test]
    fn openai_form_requires_every_property_at_every_level() {
        let schema = json!({
            "type": "object",
            "properties": {
                "verdict": {"type": "string"},
                "detail": {
                    "type": "object",
                    "properties": {"note": {"type": "string"}}
                }
            }
        });
        let out = for_openai(&schema).unwrap();
        assert_eq!(out["additionalProperties"], false);
        let required: Vec<&str> = out["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(required.contains(&"verdict") && required.contains(&"detail"));
        let inner = &out["properties"]["detail"];
        assert_eq!(inner["additionalProperties"], false);
        assert_eq!(inner["required"][0], "note");
    }

    #[test]
    fn a_ref_is_refused_on_both_forms() {
        let schema = json!({"type": "object", "properties": {"child": {"$ref": "#/$defs/node"}}});
        assert!(for_anthropic(&schema).is_err());
        assert!(for_openai(&schema).is_err());
        assert!(refuse_recursion(&json!({"type": "string"})).is_ok());
    }
}
