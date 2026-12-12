//! Structured agent output: ask for a fenced JSON block, pull it out of the final
//! message, and check it against a small subset of JSON Schema
//! (type, required, properties, items, enum, minItems, maxItems).

use serde_json::Value;

pub fn instruction(schema: &Value) -> String {
    format!(
        "\n\n---\nEnd your final message with exactly one fenced ```json code block containing a JSON value \
that matches this JSON Schema. Put any prose before the block; nothing after it.\n```json\n{}\n```",
        serde_json::to_string_pretty(schema).unwrap_or_default()
    )
}

pub fn repair_message(errors: &[String]) -> String {
    format!(
        "Your final JSON did not match the required schema:\n- {}\n\nReply again with only the corrected ```json block.",
        errors.join("\n- ")
    )
}

/// The last fenced block that parses as JSON, else the whole text if it is JSON.
pub fn extract_json(text: &str) -> Option<Value> {
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(after.len());
        let body = &after[body_start..];
        let Some(end) = body.find("```") else { break };
        blocks.push(&body[..end]);
        rest = &body[end + 3..];
    }
    for b in blocks.iter().rev() {
        if let Ok(v) = serde_json::from_str::<Value>(b.trim()) {
            return Some(v);
        }
    }
    serde_json::from_str::<Value>(text.trim()).ok()
}

fn type_ok(v: &Value, t: &str) -> bool {
    match t {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "number" => v.is_number(),
        "integer" => v.as_i64().is_some() || v.as_u64().is_some(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        _ => true,
    }
}

pub fn validate(v: &Value, schema: &Value) -> Vec<String> {
    let mut errs = Vec::new();
    check(v, schema, "$", &mut errs);
    errs
}

fn check(v: &Value, s: &Value, path: &str, errs: &mut Vec<String>) {
    if errs.len() >= 20 {
        return;
    }
    match s.get("type") {
        Some(Value::String(t)) if !type_ok(v, t) => {
            errs.push(format!("{path}: expected {t}"));
            return;
        }
        Some(Value::Array(ts)) if !ts.iter().filter_map(Value::as_str).any(|t| type_ok(v, t)) => {
            errs.push(format!("{path}: wrong type"));
            return;
        }
        _ => {}
    }
    if let Some(Value::Array(options)) = s.get("enum") {
        if !options.contains(v) {
            errs.push(format!(
                "{path}: must be one of {}",
                Value::Array(options.clone())
            ));
        }
    }
    if let Value::Object(obj) = v {
        if let Some(Value::Array(req)) = s.get("required") {
            for k in req.iter().filter_map(Value::as_str) {
                if !obj.contains_key(k) {
                    errs.push(format!("{path}: missing required \"{k}\""));
                }
            }
        }
        if let Some(Value::Object(props)) = s.get("properties") {
            for (k, ps) in props {
                if let Some(child) = obj.get(k) {
                    check(child, ps, &format!("{path}.{k}"), errs);
                }
            }
        }
    }
    if let Value::Array(items) = v {
        if let Some(min) = s.get("minItems").and_then(Value::as_u64) {
            if (items.len() as u64) < min {
                errs.push(format!("{path}: needs at least {min} items"));
            }
        }
        if let Some(max) = s.get("maxItems").and_then(Value::as_u64) {
            if items.len() as u64 > max {
                errs.push(format!("{path}: at most {max} items"));
            }
        }
        if let Some(is) = s.get("items") {
            for (i, item) in items.iter().enumerate() {
                check(item, is, &format!("{path}[{i}]"), errs);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_last_json_block() {
        let t = "notes\n```json\n{\"a\": 1}\n```\nmore\n```json\n{\"a\": 2}\n```\n";
        assert_eq!(extract_json(t), Some(json!({"a": 2})));
        assert_eq!(extract_json("```\n[1,2]\n```"), Some(json!([1, 2])));
        assert_eq!(extract_json(" {\"x\":true} "), Some(json!({"x": true})));
        assert_eq!(extract_json("```json\nnot json\n```"), None);
    }

    #[test]
    fn validates_subset() {
        let s = json!({
            "type": "object", "required": ["findings"],
            "properties": {"findings": {"type": "array", "maxItems": 2, "items": {
                "type": "object", "required": ["file"], "properties": {
                    "file": {"type": "string"}, "sev": {"enum": ["low", "high"]}}}}}
        });
        assert!(validate(&json!({"findings": [{"file": "a"}]}), &s).is_empty());
        let e = validate(
            &json!({"findings": [{"sev": "mid"}, {"file": 1}, {"file": "x"}]}),
            &s,
        );
        assert!(e.iter().any(|m| m.contains("at most 2")));
        assert!(e.iter().any(|m| m.contains("missing required \"file\"")));
        assert!(e.iter().any(|m| m.contains("one of")));
        assert!(e
            .iter()
            .any(|m| m.contains("$.findings[1].file: expected string")));
        assert_eq!(validate(&json!([]), &s), vec!["$: expected object"]);
    }
}
