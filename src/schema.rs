//! JSON Schema down-levelling for Google's private Cloud Code backend
//! (Antigravity), which accepts only a small OpenAPI-like subset.
//!
//! Everything the backend rejects is either rewritten (`$ref` inlined, unions
//! collapsed to their strongest branch, `const` to `enum`) or folded into the
//! description as a hint so the model still sees the constraint.

use serde_json::{Map, Value, json};

const PLACEHOLDER_REASON: &str = "Brief explanation of why you are calling this tool";

/// Moved into the description, then removed.
const CONSTRAINTS: &[&str] = &[
    "minLength",
    "maxLength",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "pattern",
    "minItems",
    "maxItems",
    "uniqueItems",
    "contains",
    "format",
    "default",
    "examples",
    "minimum",
    "maximum",
    "multipleOf",
];

/// Removed outright.
const UNSUPPORTED: &[&str] = &[
    "$schema",
    "$defs",
    "definitions",
    "$id",
    "id",
    "$anchor",
    "$vocabulary",
    "$dynamicRef",
    "$dynamicAnchor",
    "$comment",
    "propertyNames",
    "patternProperties",
    "if",
    "then",
    "else",
    "enumDescriptions",
    "enumTitles",
    "prefill",
    "deprecated",
    "encrypted",
    "additionalItems",
    "unevaluatedProperties",
    "unevaluatedItems",
    "contentSchema",
    "readOnly",
    "writeOnly",
    "dependentRequired",
    "dependentSchemas",
    "minProperties",
    "maxProperties",
    "contentEncoding",
    "contentMediaType",
];

#[derive(Clone, Copy)]
struct Opts {
    /// Claude models on Antigravity run in VALIDATED mode, which needs non-empty objects.
    placeholder: bool,
    /// Tool enums become description hints (the backend only takes string enums).
    drop_enums: bool,
    /// Response schemas keep `additionalProperties: false`.
    keep_closed: bool,
    remove_title: bool,
}

/// Cleans a function-declaration parameter schema.
pub fn clean_tool(schema: &Value, validated: bool) -> Value {
    clean_root(schema, Opts { placeholder: validated, drop_enums: true, keep_closed: false, remove_title: !validated })
}

/// Cleans a structured-output (response) schema.
pub fn clean_response(schema: &Value) -> Value {
    clean_root(schema, Opts { placeholder: false, drop_enums: false, keep_closed: true, remove_title: false })
}

/// Only resolves local `$ref`s (and drops the definitions); everything else is kept.
pub fn inline_only(schema: &Value) -> Value {
    let mut out = inline_refs(schema, schema, &mut Vec::new());
    if let Some(o) = out.as_object_mut() {
        o.remove("$defs");
        o.remove("definitions");
    }
    out
}

/// Safely inlines local `#/...` `$ref`s without altering schemas that carry nested `$id`,
/// `$anchor`, `$dynamicRef` or external references. Returns `None` when no `$ref` is present
/// or the schema cannot be safely rewritten. Removes root `$defs`/`definitions` only when
/// every `$ref` outside them was resolved.
pub fn inline_local_refs_safe(schema: &Value) -> Option<Value> {
    if !contains_ref_outside_defs(schema) || has_schema_resources(schema, true) {
        return None;
    }
    let mut out = inline_refs_preserving_cycles(schema, schema, &mut Vec::new(), true);
    if !contains_ref_outside_defs(&out)
        && let Some(o) = out.as_object_mut()
    {
        o.remove("$defs");
        o.remove("definitions");
    }
    if out == *schema { None } else { Some(out) }
}

fn contains_ref(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.contains_key("$ref") || m.values().any(contains_ref),
        Value::Array(a) => a.iter().any(contains_ref),
        _ => false,
    }
}

fn contains_ref_outside_defs(v: &Value) -> bool {
    match v {
        Value::Object(m) => {
            m.contains_key("$ref")
                || m.iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "$defs" | "definitions"))
                    .any(|(_, val)| contains_ref(val))
        }
        other => contains_ref(other),
    }
}

/// Skip the whole tool schema rather than duplicating identifiers or changing reference scope.
/// A root `$id` alone does not introduce a nested resource.
fn has_schema_resources(v: &Value, is_root: bool) -> bool {
    match v {
        Value::Object(m) => {
            for (k, val) in m {
                let hit = match k.as_str() {
                    "$id" => !is_root && val.is_string(),
                    "$anchor" | "$dynamicAnchor" | "$recursiveAnchor" | "$dynamicRef" | "$recursiveRef" => true,
                    "$ref" => !val.as_str().is_some_and(|s| s.starts_with("#/")),
                    _ => false,
                };
                if hit || has_schema_resources(val, false) {
                    return true;
                }
            }
            false
        }
        Value::Array(a) => a.iter().any(|x| has_schema_resources(x, false)),
        _ => false,
    }
}

fn resolve_pointer<'a>(schema: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix("#/")?;
    let mut cur = schema;
    for raw_segment in pointer.split('/') {
        let segment = raw_segment.replace("~1", "/").replace("~0", "~");
        cur = match cur {
            Value::Object(m) => m.get(&segment)?,
            Value::Array(a) => a.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn definition<'a>(schema: &'a Value, reference: &str) -> Option<&'a Value> {
    let (section, name) = reference.strip_prefix("#/")?.split_once('/')?;
    if matches!(section, "$defs" | "definitions") {
        schema.get(section)?.as_object()?.get(name).or_else(|| resolve_pointer(schema, reference))
    } else {
        resolve_pointer(schema, reference)
    }
}

fn inline_refs_preserving_cycles<'a>(
    v: &'a Value,
    schema: &'a Value,
    stack: &mut Vec<&'a str>,
    is_root: bool,
) -> Value {
    match v {
        Value::Object(m) => {
            if let Some(r) = m.get("$ref").and_then(Value::as_str)
                && !stack.contains(&r)
                && let Some(target) = resolve_pointer(schema, r)
            {
                stack.push(r);
                let mut resolved = inline_refs_preserving_cycles(target, schema, stack, false);
                stack.pop();
                if let Value::Object(rm) = &mut resolved {
                    for (k, sv) in m {
                        if k != "$ref" {
                            let next = if is_root && matches!(k.as_str(), "$defs" | "definitions") {
                                sv.clone()
                            } else {
                                inline_refs_preserving_cycles(sv, schema, stack, false)
                            };
                            rm.insert(k.clone(), next);
                        }
                    }
                }
                return resolved;
            }
            Value::Object(
                m.iter()
                    .map(|(k, val)| {
                        let next = if is_root && matches!(k.as_str(), "$defs" | "definitions") {
                            val.clone()
                        } else {
                            inline_refs_preserving_cycles(val, schema, stack, false)
                        };
                        (k.clone(), next)
                    })
                    .collect(),
            )
        }
        Value::Array(a) => {
            Value::Array(a.iter().map(|x| inline_refs_preserving_cycles(x, schema, stack, false)).collect())
        }
        other => other.clone(),
    }
}

fn clean_root(schema: &Value, opts: Opts) -> Value {
    let mut out = clean(inline_refs(schema, schema, &mut Vec::new()), opts);
    if !out.is_object() {
        out = json!({ "type": "object", "properties": {} });
    }
    if out.get("type").is_none() {
        out["type"] = "object".into();
    }
    if opts.placeholder {
        add_placeholders(&mut out, true);
    }
    out
}

fn inline_refs<'a>(v: &'a Value, schema: &'a Value, stack: &mut Vec<&'a str>) -> Value {
    match v {
        Value::Object(m) => {
            if let Some(r) = m.get("$ref").and_then(Value::as_str) {
                if stack.contains(&r) {
                    let name = r.rsplit('/').next().unwrap_or(r);
                    return json!({ "type": "object", "description": format!("(recursive reference to {name})") });
                }
                if let Some(target) = definition(schema, r) {
                    stack.push(r);
                    let mut resolved = inline_refs(target, schema, stack);
                    stack.pop();
                    // Sibling keywords (usually a description) win over the target's.
                    if let Value::Object(rm) = &mut resolved {
                        for (k, sv) in m {
                            if k != "$ref" {
                                rm.insert(k.clone(), inline_refs(sv, schema, stack));
                            }
                        }
                    }
                    return resolved;
                }
            }
            Value::Object(m.iter().map(|(k, v)| (k.clone(), inline_refs(v, schema, stack))).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| inline_refs(x, schema, stack)).collect()),
        other => other.clone(),
    }
}

fn hint(m: &mut Map<String, Value>, text: String) {
    let desc = m.get("description").and_then(Value::as_str).unwrap_or_default();
    let merged = if desc.is_empty() { text } else { format!("{desc} ({text})") };
    m.insert("description".into(), merged.into());
}

fn scalar(v: Value) -> String {
    match v {
        Value::String(s) => s,
        other => other.to_string(),
    }
}

fn type_of(v: &Value) -> Option<&str> {
    v.get("type").and_then(Value::as_str)
}

/// Strongest branch of a union: object > array > other > null.
fn best_branch(items: &[Value]) -> (usize, Vec<String>) {
    let mut best = (0usize, -1i32);
    let mut types = Vec::new();
    for (i, it) in items.iter().enumerate() {
        let t = type_of(it).unwrap_or_default();
        let (score, name) = if t == "object" || it.get("properties").is_some() {
            (3, "object")
        } else if t == "array" || it.get("items").is_some() {
            (2, "array")
        } else if !t.is_empty() && t != "null" {
            (1, t)
        } else if t == "null" {
            (0, "null")
        } else {
            (0, "")
        };
        if !name.is_empty() && !types.iter().any(|x| x == name) {
            types.push(name.to_string());
        }
        if score > best.1 {
            best = (i, score);
        }
    }
    (best.0, types)
}

fn clean(v: Value, opts: Opts) -> Value {
    let mut out = clean_branch(v, opts);
    // Placeholder items come last, so a branch without items never hides another's.
    if let Value::Object(m) = &mut out
        && m.get("type").and_then(Value::as_str) == Some("array")
    {
        m.entry("items").or_insert_with(|| json!({ "type": "string" }));
    }
    out
}

/// `clean` without placeholder items: `allOf` and `anyOf` branches are merged first.
fn clean_branch(v: Value, opts: Opts) -> Value {
    let Value::Object(mut m) = v else {
        // `true` / `{}`-like schemas: accept anything.
        return if v == Value::Bool(false) { json!({ "type": "string" }) } else { json!({}) };
    };

    // allOf: merge every branch into this node.
    if let Some(Value::Array(all)) = m.remove("allOf") {
        for branch in all {
            let Value::Object(b) = clean_branch(branch, opts) else { continue };
            for (k, bv) in b {
                match (k.as_str(), m.get_mut(&k)) {
                    ("properties", Some(Value::Object(p))) => {
                        if let Value::Object(bp) = bv {
                            for (pk, pv) in bp {
                                p.entry(pk).or_insert(pv);
                            }
                        }
                    }
                    ("required", Some(Value::Array(r))) => {
                        if let Value::Array(required) = bv {
                            for x in required {
                                if !r.contains(&x) {
                                    r.push(x);
                                }
                            }
                        }
                    }
                    (_, None) => {
                        m.insert(k, bv);
                    }
                    _ => {}
                }
            }
        }
    }

    // anyOf / oneOf: keep the strongest branch.
    for key in ["anyOf", "oneOf"] {
        let Some(Value::Array(items)) = m.remove(key) else { continue };
        if items.is_empty() {
            continue;
        }
        let has_null = items.iter().any(|i| type_of(i) == Some("null"));
        if let Some(Value::Object(props)) = m.get_mut("properties") {
            for mut it in items {
                if let Some(Value::Object(bp)) = it.get_mut("properties").map(Value::take) {
                    for (pk, pv) in bp {
                        props.entry(pk).or_insert(pv);
                    }
                }
            }
        } else {
            let (idx, types) = best_branch(&items);
            let branch = items.into_iter().nth(idx).expect("a branch from a nonempty union");
            if let Value::Object(b) = clean_branch(branch, opts) {
                for (k, bv) in b {
                    if k == "description" && m.contains_key("description") {
                        continue;
                    }
                    m.insert(k, bv);
                }
            }
            if types.len() > 1 {
                hint(&mut m, format!("Accepts: {}", types.join(" | ")));
            }
        }
        if has_null && m.get("type").and_then(Value::as_str) != Some("null") {
            m.insert("nullable".into(), true.into());
        }
    }

    // ["string", "null"] -> "string" + nullable.
    if let Some(Value::Array(ts)) = m.get_mut("type").filter(|ty| ty.is_array()).map(Value::take) {
        let non_null: Vec<&str> = ts.iter().filter_map(Value::as_str).filter(|t| *t != "null").collect();
        if ts.iter().any(|t| t == "null") {
            m.insert("nullable".into(), true.into());
        }
        if non_null.len() > 1 {
            hint(&mut m, format!("Accepts: {}", non_null.join(" | ")));
        }
        m.insert("type".into(), non_null.first().copied().unwrap_or("string").into());
    }

    if let Some(c) = m.remove("const") {
        m.entry("enum").or_insert_with(|| Value::Array(vec![c]));
    }
    if let Some(Value::Array(vals)) = m.remove("enum") {
        let vals: Vec<String> = vals.into_iter().map(scalar).collect();
        let boolean = m.get("type").and_then(Value::as_str) == Some("boolean");
        if opts.drop_enums || boolean {
            hint(&mut m, format!("Allowed: {}", vals.join(", ")));
            m.entry("type").or_insert_with(|| "string".into());
        } else {
            m.insert("enum".into(), vals.into_iter().map(Value::String).collect::<Vec<_>>().into());
            m.insert("type".into(), "string".into());
        }
    }

    for k in CONSTRAINTS {
        if let Some(c) = m.remove(*k) {
            hint(&mut m, format!("{k}: {}", scalar(c)));
        }
    }
    if let Some(n) = m.remove("not") {
        hint(&mut m, format!("must not match: {n}"));
    }
    if let Some(ap) = m.remove("additionalProperties")
        && opts.keep_closed
        && ap == Value::Bool(false)
    {
        m.insert("additionalProperties".into(), false.into());
    }
    if let Some(r) = m.remove("$ref") {
        hint(&mut m, format!("see {}", scalar(r)));
        m.entry("type").or_insert_with(|| "object".into());
    }
    for k in UNSUPPORTED {
        m.remove(*k);
    }
    if opts.remove_title {
        m.remove("title");
    }
    m.retain(|k, _| !k.starts_with("x-"));

    if let Some(Value::Object(props)) = m.remove("properties") {
        let cleaned: Map<String, Value> = props.into_iter().map(|(k, pv)| (k, clean(pv, opts))).collect();
        m.insert("properties".into(), Value::Object(cleaned));
        m.entry("type").or_insert_with(|| "object".into());
    }
    match m.remove("items") {
        Some(Value::Array(list)) => {
            let first = list.into_iter().next().unwrap_or_else(|| json!({ "type": "string" }));
            m.insert("items".into(), clean(first, opts));
        }
        Some(Value::Bool(_)) => {
            m.insert("items".into(), json!({ "type": "string" }));
        }
        Some(items) => {
            m.insert("items".into(), clean(items, opts));
        }
        None => {}
    }
    match m.get("type").and_then(Value::as_str) {
        Some("array") => {}
        None if m.contains_key("items") => {
            m.insert("type".into(), "array".into());
        }
        Some(_) => {
            m.remove("items");
        }
        None => {}
    }

    // `required` may only name existing properties.
    if let Some(Value::Array(mut req)) = m.remove("required") {
        let props = m.get("properties").and_then(Value::as_object);
        req.retain(|r| r.as_str().is_some_and(|name| props.is_some_and(|p| p.contains_key(name))));
        if !req.is_empty() {
            m.insert("required".into(), req.into());
        }
    }
    Value::Object(m)
}

/// VALIDATED mode rejects empty objects and objects without required fields.
fn add_placeholders(v: &mut Value, root: bool) {
    let Value::Object(m) = v else { return };
    if let Some(Value::Object(props)) = m.get_mut("properties") {
        for pv in props.values_mut() {
            add_placeholders(pv, false);
        }
    }
    if let Some(items) = m.get_mut("items") {
        add_placeholders(items, false);
    }
    if m.get("type").and_then(Value::as_str) != Some("object") {
        return;
    }
    let empty = m.get("properties").and_then(Value::as_object).is_none_or(|p| p.is_empty());
    if empty {
        m.insert("properties".into(), json!({ "reason": { "type": "string", "description": PLACEHOLDER_REASON } }));
        m.insert("required".into(), json!(["reason"]));
        return;
    }
    if !root && m.get("required").and_then(Value::as_array).is_none_or(|r| r.is_empty()) {
        if let Some(Value::Object(props)) = m.get_mut("properties") {
            props.entry("_").or_insert_with(|| json!({ "type": "boolean" }));
        }
        m.insert("required".into(), json!(["_"]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_unions_and_constraints_are_flattened() {
        let schema = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "additionalProperties": false,
            "$defs": { "Mode": { "type": "string", "enum": ["fast", "slow"] } },
            "properties": {
                "mode": { "$ref": "#/$defs/Mode", "description": "speed" },
                "path": { "type": ["string", "null"], "minLength": 1 },
                "count": { "anyOf": [{ "type": "integer" }, { "type": "null" }] },
                "tags": { "type": "array" },
                "x-internal": { "type": "string" }
            },
            "required": ["mode", "missing"]
        });
        let out = clean_tool(&schema, false);
        assert!(out.get("$schema").is_none() && out.get("$defs").is_none());
        assert!(out.get("additionalProperties").is_none());
        let p = &out["properties"];
        assert_eq!(p["mode"]["type"], "string");
        assert!(p["mode"]["description"].as_str().unwrap().contains("Allowed: fast, slow"));
        assert_eq!(p["path"]["type"], "string");
        assert_eq!(p["path"]["nullable"], true);
        assert!(p["path"]["description"].as_str().unwrap().contains("minLength: 1"));
        assert_eq!(p["count"]["type"], "integer");
        assert_eq!(p["count"]["nullable"], true);
        assert_eq!(p["tags"]["items"]["type"], "string");
        assert_eq!(out["required"], json!(["mode"]));
    }

    #[test]
    fn validated_mode_adds_placeholders() {
        let out = clean_tool(&json!({ "type": "object", "properties": {} }), true);
        assert_eq!(out["required"], json!(["reason"]));
        let nested = clean_tool(
            &json!({ "type": "object", "properties": { "o": { "type": "object", "properties": { "a": { "type": "string" } } } }, "required": ["o"] }),
            true,
        );
        assert_eq!(nested["properties"]["o"]["required"], json!(["_"]));
    }

    #[test]
    fn branch_placeholders_never_hide_real_array_items() {
        let schema = json!({
            "type": "object",
            "$defs": { "Ids": { "type": "array" } },
            "properties": {
                "ids": { "allOf": [{ "type": "array" }, { "items": { "type": "integer" } }] },
                "refs": { "allOf": [{ "$ref": "#/$defs/Ids" }, { "items": { "type": "number" } }] },
                "tags": { "items": { "type": "integer" }, "anyOf": [{ "type": "array" }, { "type": "null" }] },
                "bare": { "allOf": [{ "type": "array" }] }
            }
        });
        for out in [clean_tool(&schema, false), clean_tool(&schema, true), clean_response(&schema)] {
            let p = &out["properties"];
            assert_eq!(p["ids"]["type"], "array");
            assert_eq!(p["ids"]["items"]["type"], "integer", "{out}");
            assert_eq!(p["refs"]["items"]["type"], "number", "{out}");
            assert_eq!(p["tags"]["items"]["type"], "integer", "{out}");
            assert_eq!(p["tags"]["nullable"], true);
            // An array that still has no items gets the placeholder after merging.
            assert_eq!(p["bare"]["type"], "array");
            assert_eq!(p["bare"]["items"]["type"], "string");
        }
    }

    #[test]
    fn recursive_refs_terminate() {
        let schema = json!({
            "type": "object",
            "definitions": { "Node": { "type": "object", "properties": { "next": { "$ref": "#/definitions/Node" } } } },
            "properties": { "root": { "$ref": "#/definitions/Node" } }
        });
        let out = clean_response(&schema);
        assert_eq!(out["properties"]["root"]["properties"]["next"]["type"], "object");
    }
}
