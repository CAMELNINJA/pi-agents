//! `{{ path.to.value }}` templates over a JSON context. Only dotted paths (with numeric
//! indexes for arrays); no filters or expressions. Missing values render as "".

use serde_json::Value;

/// Cap on a single substituted value, so one huge report cannot blow up a prompt.
pub const MAX_SUBST: usize = 30 * 1024;

/// Expressions inside `{{ }}` in order of appearance (trimmed).
pub fn exprs(tpl: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = tpl;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        out.push(after[..end].trim());
        rest = &after[end + 2..];
    }
    out
}

pub fn lookup<'a>(ctx: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = ctx;
    for part in path.split('.').filter(|p| !p.is_empty()) {
        cur = match cur {
            Value::Object(m) => m.get(part)?,
            Value::Array(a) => a.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// Text form of a value: strings as-is, null as "", everything else as JSON.
pub fn to_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… [truncated]", &s[..end])
}

pub fn render(tpl: &str, ctx: &Value) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        out.push_str(&rest[..start]);
        let v = lookup(ctx, after[..end].trim())
            .map(to_text)
            .unwrap_or_default();
        out.push_str(&truncate(&v, MAX_SUBST));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// A template that is exactly one `{{ path }}` yields the value itself (so arrays stay
/// arrays); anything else renders to a string.
pub fn eval(tpl: &str, ctx: &Value) -> Value {
    let t = tpl.trim();
    if let Some(inner) = t.strip_prefix("{{").and_then(|r| r.strip_suffix("}}")) {
        if !inner.contains("{{") && !inner.contains("}}") {
            return lookup(ctx, inner.trim()).cloned().unwrap_or(Value::Null);
        }
    }
    Value::String(render(tpl, ctx))
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => {
            let s = s.trim();
            !(s.is_empty() || s == "false" || s == "0" || s == "null" || s == "[]" || s == "{}")
        }
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_paths() {
        let ctx =
            json!({"inputs": {"t": "src"}, "steps": {"a": {"json": {"xs": [1, {"k": "v"}]}}}});
        assert_eq!(render("in {{ inputs.t }}!", &ctx), "in src!");
        assert_eq!(render("{{steps.a.json.xs.1.k}}", &ctx), "v");
        assert_eq!(render("{{ missing.x }}|", &ctx), "|");
        assert!(render("{{ steps.a.json.xs }}", &ctx).contains("\"k\": \"v\""));
        assert_eq!(render("no close {{ x", &ctx), "no close {{ x");
        assert_eq!(exprs("{{a}} and {{ b.c }}"), vec!["a", "b.c"]);
    }

    #[test]
    fn eval_keeps_values_and_truthiness() {
        let ctx = json!({"xs": [], "ys": [1], "s": "false"});
        assert_eq!(eval("{{ ys }}", &ctx), json!([1]));
        assert!(!truthy(&eval("{{ xs }}", &ctx)));
        assert!(truthy(&eval("{{ ys }}", &ctx)));
        assert!(!truthy(&eval("{{ s }}", &ctx)));
        assert!(!truthy(&eval("{{ nope }}", &ctx)));
        assert!(truthy(&eval("x{{ xs }}", &ctx)));
    }

    #[test]
    fn truncates_on_char_boundary() {
        let s = "ж".repeat(10);
        let t = truncate(&s, 5);
        assert!(t.starts_with("жж") && t.contains("truncated"));
    }
}
