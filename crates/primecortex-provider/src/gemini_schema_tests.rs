use super::*;

/// Fields of `Schema` in Google's v1beta API description. Anything else
/// makes the Gemini API refuse the request.
const KNOWN: &[&str] = &[
    "type",
    "format",
    "title",
    "description",
    "nullable",
    "enum",
    "items",
    "maxItems",
    "minItems",
    "properties",
    "required",
    "minProperties",
    "maxProperties",
    "minLength",
    "maxLength",
    "pattern",
    "example",
    "anyOf",
    "propertyOrdering",
    "default",
    "minimum",
    "maximum",
];

fn check(schema: &Value, at: &str) {
    let o = schema
        .as_object()
        .unwrap_or_else(|| panic!("{at}: no object"));
    for key in o.keys() {
        assert!(KNOWN.contains(&key.as_str()), "{at}: unknown field {key}");
    }
    if let Some(any) = o.get("anyOf").and_then(Value::as_array) {
        assert_eq!(o.len(), 1, "{at}: anyOf must stand alone");
        for v in any {
            check(v, &format!("{at}.anyOf"));
        }
        return;
    }
    let kind = o["type"].as_str().unwrap_or_else(|| panic!("{at}: type"));
    assert!(
        ["OBJECT", "ARRAY", "STRING", "INTEGER", "NUMBER", "BOOLEAN"].contains(&kind),
        "{at}: {kind}"
    );
    assert_eq!(kind == "ARRAY", o.contains_key("items"), "{at}: items");
    if let Some(items) = o.get("items") {
        check(items, &format!("{at}[]"));
    }
    for (name, p) in o
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        check(p, &format!("{at}.{name}"));
    }
}

fn params(schema: Value) -> Value {
    let tool = ToolDefinition {
        name: "t".into(),
        description: "d".into(),
        parameters: schema,
        mutates: false,
        requires_approval: false,
    };
    let decl = function_declarations(&[tool]).remove(0);
    if let Some(p) = decl.get("parameters") {
        check(p, "$");
    }
    decl.get("parameters").cloned().unwrap_or(Value::Null)
}

fn prop(schema: Value) -> Value {
    params(json!({ "type": "object", "properties": { "p": schema } }))["properties"]["p"].clone()
}

#[test]
fn unknown_fields_are_removed_on_every_level() {
    let p = params(json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "additionalProperties": false,
        "required": ["edits", "missing"],
        "properties": { "edits": { "type": "array", "uniqueItems": true, "items": {
            "type": "object", "additionalProperties": false,
            "properties": { "path": { "type": "string", "examples": ["a"] } }
        } } }
    }));
    assert_eq!(
        p,
        json!({
            "type": "OBJECT",
            "required": ["edits"],
            "properties": { "edits": { "type": "ARRAY", "items": {
                "type": "OBJECT", "properties": { "path": { "type": "STRING" } }
            } } }
        })
    );
}

#[test]
fn a_property_may_be_called_like_a_keyword() {
    let p = params(json!({ "type": "object", "properties": {
        "additionalProperties": { "type": "boolean" }, "$ref": { "type": "string" }
    } }));
    assert_eq!(p["properties"].as_object().map(Map::len), Some(2));
}

#[test]
fn tools_without_parameters_have_no_schema() {
    assert!(params(json!({ "type": "object", "properties": {} })).is_null());
    assert!(params(json!({})).is_null());
    assert!(params(Value::Null).is_null());
}

#[test]
fn several_types_and_null() {
    assert_eq!(
        prop(json!({ "type": ["string", "null"], "description": "x" })),
        json!({ "type": "STRING", "nullable": true, "description": "x" })
    );
    assert_eq!(
        prop(json!({ "type": ["string", "integer"], "description": "x", "maxLength": 5 })),
        json!({ "anyOf": [
            { "type": "STRING", "description": "x", "maxLength": 5 }, { "type": "INTEGER" }
        ] })
    );
    assert_eq!(
        prop(json!({ "anyOf": [{ "type": "integer" }, { "type": "null" }], "default": null })),
        json!({ "type": "INTEGER", "nullable": true })
    );
    assert_eq!(
        prop(json!({ "oneOf": [{ "type": "integer" }, { "type": "array", "items": {} }] })),
        json!({ "anyOf": [
            { "type": "INTEGER" }, { "type": "ARRAY", "items": { "type": "STRING" } }
        ] })
    );
}

#[test]
fn fixed_values() {
    assert_eq!(
        prop(json!({ "const": "a" })),
        json!({ "type": "STRING", "enum": ["a"] })
    );
    assert_eq!(
        prop(json!({ "type": "integer", "enum": [1, 2], "default": 1 })),
        json!({ "type": "INTEGER", "description": "Allowed: 1, 2. Default: 1." })
    );
    // An empty string cannot be listed.
    assert_eq!(
        prop(json!({ "enum": ["", "b"] })),
        json!({ "type": "STRING", "description": "Allowed: \"\", \"b\"." })
    );
    assert_eq!(
        prop(json!({ "type": ["string", "null"], "enum": ["a", null] })),
        json!({ "type": "STRING", "nullable": true, "enum": ["a"] })
    );
}

#[test]
fn limits_formats_and_patterns() {
    assert_eq!(
        prop(json!({ "type": "integer", "exclusiveMinimum": 0, "maximum": 9 })),
        json!({ "type": "INTEGER", "minimum": 1, "maximum": 9 })
    );
    assert_eq!(
        prop(json!({ "type": "string", "format": "uri", "pattern": "^(?!x)" })),
        json!({ "type": "STRING", "description": "Format: uri. Pattern: ^(?!x)" })
    );
}

#[test]
fn references_are_inlined_and_recursion_ends() {
    let p = params(json!({
        "type": "object",
        "properties": { "n": { "$ref": "#/$defs/Node", "description": "tree" }, "x": { "$ref": "other.json" } },
        "$defs": { "Node": { "type": "object", "properties": {
            "name": { "type": "string" },
            "children": { "type": "array", "items": { "$ref": "#/$defs/Node" } }
        } } }
    }));
    assert_eq!(p["properties"]["n"]["description"], "tree");
    assert_eq!(
        p["properties"]["n"]["properties"]["children"]["items"],
        json!({ "type": "OBJECT" })
    );
    assert_eq!(p["properties"]["x"], json!({ "type": "OBJECT" }));
}

#[test]
fn all_of_is_joined() {
    let p = params(json!({
        "allOf": [
            { "$ref": "#/$defs/A" },
            { "properties": { "b": { "type": "string" } }, "required": ["b"] }
        ],
        "$defs": { "A": { "type": "object", "properties": { "a": { "type": "string" } }, "required": ["a"] } }
    }));
    assert_eq!(p["properties"].as_object().map(Map::len), Some(2));
    assert_eq!(p["required"].as_array().map(Vec::len), Some(2));
    // A definition that contains itself ends as well.
    params(
        json!({ "allOf": [{ "$ref": "#/$defs/A" }], "$defs": { "A": { "allOf": [{ "$ref": "#/$defs/A" }] } } }),
    );
}
