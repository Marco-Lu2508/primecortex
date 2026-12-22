//! Tool parameters for Google's function declarations.
//!
//! Google only knows part of JSON Schema and refuses the whole request
//! over one unknown field (`additionalProperties`, `$ref`, `oneOf`,
//! ...). Every Gemini wire goes through this module, so built-in and MCP
//! tools can use ordinary JSON Schema. What has no counterpart is moved
//! into the description, or left out: the tools check their input anyway.

use primecortex_types::ToolDefinition;
use serde_json::{Map, Value, json};

/// Nested references grow quickly; deeper levels become plain objects.
const MAX_DEPTH: usize = 16;

/// The `functionDeclarations` entries for `tools`.
pub(crate) fn function_declarations(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            let mut decl = json!({ "name": t.name, "description": t.description });
            let params = Cleaner::new(&t.parameters).clean(&t.parameters, 0);
            // No parameters: the field is left out, as Google asks.
            let has_any = params
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|p| !p.is_empty());
            if has_any {
                decl["parameters"] = params;
            }
            decl
        })
        .collect()
}

struct Cleaner<'a> {
    root: &'a Value,
    /// References being resolved, to stop at recursive ones.
    open: Vec<String>,
}

impl<'a> Cleaner<'a> {
    fn new(root: &'a Value) -> Self {
        Self {
            root,
            open: Vec::new(),
        }
    }

    fn clean(&mut self, node: &Value, depth: usize) -> Value {
        let Some(src) = node.as_object() else {
            return json!({ "type": "STRING" });
        };
        if depth > MAX_DEPTH {
            return json!({ "type": "OBJECT" });
        }
        if let Some(reference) = src.get("$ref").and_then(Value::as_str) {
            return self.clean_reference(src, reference, depth);
        }
        let merged = src
            .get("allOf")
            .and_then(Value::as_array)
            .map(|parts| self.merge_all(src, parts));
        let src = merged.as_ref().unwrap_or(src);

        let (types, mut nullable) = types_of(src);
        let variants = src
            .get("anyOf")
            .or_else(|| src.get("oneOf"))
            .and_then(Value::as_array)
            .filter(|_| !src.contains_key("properties"));
        if let Some(variants) = variants {
            return self.clean_variants(src, variants, nullable, depth);
        }
        if types.len() > 1 {
            let variants: Vec<Value> = types.iter().map(|t| only_type(src, t)).collect();
            return self.clean_variants(src, &variants, nullable, depth);
        }

        let kind = types
            .into_iter()
            .next()
            .unwrap_or_else(|| guess_type(src).to_owned());
        let mut out = Map::new();
        let mut notes: Vec<String> = Vec::new();
        out.insert("type".into(), json!(kind.to_ascii_uppercase()));
        match kind.as_str() {
            "object" => self.clean_object(src, &mut out, depth),
            "array" => {
                let item = src
                    .get("items")
                    .filter(|i| i.is_object())
                    .or_else(|| src.get("prefixItems").and_then(|p| p.get(0)));
                let item =
                    item.map_or_else(|| json!({ "type": "STRING" }), |i| self.clean(i, depth + 1));
                out.insert("items".into(), item);
                copy_counts(src, &mut out, &["minItems", "maxItems"]);
            }
            "string" => {
                copy_counts(src, &mut out, &["minLength", "maxLength"]);
                if src.get("format").and_then(Value::as_str) == Some("date-time") {
                    out.insert("format".into(), json!("date-time"));
                } else if let Some(f) = src.get("format").and_then(Value::as_str) {
                    notes.push(format!("Format: {f}."));
                }
                // Google's expressions have no look-around.
                if let Some(p) = src.get("pattern").and_then(Value::as_str) {
                    if p.contains("(?=") || p.contains("(?!") || p.contains("(?<") {
                        notes.push(format!("Pattern: {p}"));
                    } else {
                        out.insert("pattern".into(), json!(p));
                    }
                }
            }
            "integer" | "number" => copy_range(src, &mut out, kind == "integer"),
            _ => {}
        }
        let allowed: Vec<Value> =
            match (src.get("enum").and_then(Value::as_array), src.get("const")) {
                (Some(list), _) => list.clone(),
                (None, Some(one)) => vec![one.clone()],
                _ => Vec::new(),
            };
        nullable |= allowed.iter().any(Value::is_null);
        let allowed: Vec<&Value> = allowed.iter().filter(|v| !v.is_null()).collect();
        // Only non-empty strings may be listed.
        if kind == "string"
            && !allowed.is_empty()
            && allowed
                .iter()
                .all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
        {
            out.insert("enum".into(), json!(allowed));
        } else if !allowed.is_empty() {
            let list: Vec<String> = allowed.iter().map(ToString::to_string).collect();
            notes.push(format!("Allowed: {}.", list.join(", ")));
        }
        if let Some(default) = src.get("default").filter(|d| !d.is_null()) {
            notes.push(format!("Default: {default}."));
        }
        if nullable {
            out.insert("nullable".into(), json!(true));
        }
        describe(&mut out, src, &notes);
        Value::Object(out)
    }

    fn clean_object(
        &mut self,
        src: &Map<String, Value>,
        out: &mut Map<String, Value>,
        depth: usize,
    ) {
        let mut props = Map::new();
        for (name, schema) in src
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            props.insert(name.clone(), self.clean(schema, depth + 1));
        }
        // Names that are not declared are refused.
        let required: Vec<&Value> = src
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|r| r.as_str().is_some_and(|r| props.contains_key(r)))
            .collect();
        if !required.is_empty() {
            out.insert("required".into(), json!(required));
        }
        if !props.is_empty() {
            out.insert("properties".into(), Value::Object(props));
        }
        copy_counts(src, out, &["minProperties", "maxProperties"]);
    }

    /// `anyOf` must stand alone, so everything else moves into the variants.
    fn clean_variants(
        &mut self,
        src: &Map<String, Value>,
        variants: &[Value],
        mut nullable: bool,
        depth: usize,
    ) -> Value {
        let mut list: Vec<Value> = Vec::new();
        for v in variants {
            if v.get("type").and_then(Value::as_str) == Some("null") {
                nullable = true;
                continue;
            }
            let mut v = v.clone();
            // `{"type": "string", "anyOf": [{"pattern": ..}, ..]}`
            if let (Some(v), Some(t)) = (v.as_object_mut(), src.get("type"))
                && !["type", "$ref", "anyOf", "oneOf", "allOf"]
                    .iter()
                    .any(|k| v.contains_key(*k))
            {
                v.insert("type".into(), t.clone());
            }
            let cleaned = self.clean(&v, depth + 1);
            // Variants of variants are flattened.
            let inner = cleaned.get("anyOf").and_then(Value::as_array).cloned();
            for one in inner.unwrap_or_else(|| vec![cleaned]) {
                if !list.contains(&one) {
                    list.push(one);
                }
            }
        }
        if list.is_empty() {
            list.push(json!({ "type": "STRING" }));
        }
        if nullable {
            for v in &mut list {
                v["nullable"] = json!(true);
            }
        }
        let notes: Vec<String> = src
            .get("default")
            .filter(|d| !d.is_null())
            .map(|d| format!("Default: {d}."))
            .into_iter()
            .collect();
        if let Some(first) = list.first_mut().and_then(Value::as_object_mut) {
            let own = first.remove("description");
            describe(first, src, &notes);
            if let Some(own) = own.as_ref().and_then(Value::as_str) {
                let text = match first.get("description").and_then(Value::as_str) {
                    Some(outer) => format!("{outer} {own}"),
                    None => own.to_owned(),
                };
                first.insert("description".into(), json!(text));
            }
        }
        if list.len() == 1 {
            return list.remove(0);
        }
        json!({ "anyOf": list })
    }

    fn clean_reference(
        &mut self,
        src: &Map<String, Value>,
        reference: &str,
        depth: usize,
    ) -> Value {
        let target = self.resolve(reference);
        let (Some(target), false) = (target, self.open.iter().any(|r| r == reference)) else {
            let mut out = Map::from_iter([("type".to_owned(), json!("OBJECT"))]);
            describe(&mut out, src, &[]);
            return Value::Object(out);
        };
        let mut target = target.clone();
        if let Some(t) = target.as_object_mut() {
            for (k, v) in src.iter().filter(|(k, _)| *k != "$ref") {
                t.insert(k.clone(), v.clone());
            }
        }
        self.open.push(reference.to_owned());
        let out = self.clean(&target, depth + 1);
        self.open.pop();
        out
    }

    fn resolve(&self, reference: &str) -> Option<&'a Value> {
        self.root.pointer(reference.strip_prefix('#')?)
    }

    /// Join `allOf`: properties and required names add up, for anything
    /// else the first value counts.
    fn merge_all(&self, src: &Map<String, Value>, parts: &[Value]) -> Map<String, Value> {
        let mut out = src.clone();
        out.remove("allOf");
        let mut todo: Vec<(&Value, usize)> = parts.iter().rev().map(|p| (p, 0)).collect();
        while let Some((part, level)) = todo.pop() {
            let Some(part) = part.as_object().filter(|_| level <= MAX_DEPTH) else {
                continue;
            };
            if let Some(target) = part
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| self.resolve(r))
            {
                todo.push((target, level + 1));
            }
            for p in part
                .get("allOf")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                todo.push((p, level + 1));
            }
            for (k, v) in part {
                match (k.as_str(), out.get_mut(k), v) {
                    ("$ref" | "allOf", _, _) => {}
                    ("properties", Some(Value::Object(have)), Value::Object(more)) => {
                        for (name, schema) in more {
                            have.entry(name.clone()).or_insert_with(|| schema.clone());
                        }
                    }
                    ("required", Some(Value::Array(have)), Value::Array(more)) => {
                        for name in more {
                            if !have.contains(name) {
                                have.push(name.clone());
                            }
                        }
                    }
                    (_, Some(_), _) => {}
                    (_, None, _) => {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        out
    }
}

/// Types without `null`, and whether `null` was one of them.
fn types_of(src: &Map<String, Value>) -> (Vec<String>, bool) {
    let all: Vec<String> = match src.get("type") {
        Some(Value::String(s)) => vec![s.to_ascii_lowercase()],
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_ascii_lowercase)
            .collect(),
        _ => Vec::new(),
    };
    let nullable = all.iter().any(|t| t == "null")
        || src.get("nullable").and_then(Value::as_bool) == Some(true);
    (all.into_iter().filter(|t| t != "null").collect(), nullable)
}

/// `src` as one of its several types, with only the fields that fit.
fn only_type(src: &Map<String, Value>, kind: &str) -> Value {
    let mut out = src.clone();
    for key in ["description", "default"] {
        out.remove(key);
    }
    if let Some(Value::Array(list)) = out.get_mut("enum") {
        list.retain(|v| match kind {
            "string" => v.is_string(),
            "integer" | "number" => v.is_number(),
            "boolean" => v.is_boolean(),
            _ => false,
        });
        if list.is_empty() {
            out.remove("enum");
        }
    }
    if kind != "object" {
        out.remove("properties");
    }
    out.insert("type".into(), json!(kind));
    Value::Object(out)
}

fn guess_type(src: &Map<String, Value>) -> &'static str {
    let sample = src
        .get("const")
        .or_else(|| src.get("enum").and_then(|e| e.get(0)));
    match sample {
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(n)) if n.is_f64() => "number",
        Some(Value::Number(_)) => "integer",
        Some(_) => "string",
        None if src.contains_key("properties") || src.contains_key("additionalProperties") => {
            "object"
        }
        None if src.contains_key("items") || src.contains_key("prefixItems") => "array",
        None if src.contains_key("minimum") || src.contains_key("maximum") => "number",
        None => "string",
    }
}

fn copy_counts(src: &Map<String, Value>, out: &mut Map<String, Value>, keys: &[&str]) {
    for key in keys {
        if let Some(n) = src.get(*key).and_then(Value::as_u64) {
            out.insert((*key).to_owned(), json!(n));
        }
    }
}

/// Exclusive limits become inclusive ones; exact for whole numbers.
fn copy_range(src: &Map<String, Value>, out: &mut Map<String, Value>, whole: bool) {
    for (key, exclusive, step) in [
        ("minimum", "exclusiveMinimum", 1),
        ("maximum", "exclusiveMaximum", -1),
    ] {
        let limit = src.get(key).filter(|v| v.is_number()).cloned().or_else(|| {
            let v = src.get(exclusive).filter(|v| v.is_number())?;
            match v.as_i64() {
                Some(n) if whole => n.checked_add(step).map(|n| json!(n)),
                _ => Some(v.clone()),
            }
        });
        if let Some(limit) = limit {
            out.insert(key.to_owned(), limit);
        }
    }
}

fn describe(out: &mut Map<String, Value>, src: &Map<String, Value>, notes: &[String]) {
    let text = src
        .get("description")
        .or_else(|| src.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let all: Vec<&str> = text
        .into_iter()
        .chain(notes.iter().map(String::as_str))
        .collect();
    if !all.is_empty() {
        out.insert("description".into(), json!(all.join(" ")));
    }
}

#[cfg(test)]
#[path = "gemini_schema_tests.rs"]
mod tests;
