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
    try_inline_only(schema).unwrap_or_else(|| json!({"type":"object","additionalProperties":true}))
}

pub(crate) fn try_inline_only(schema: &Value) -> Option<Value> {
    if !contains_ref_outside_defs(schema) {
        let mut out = schema.clone();
        if let Some(fields) = out.as_object_mut() {
            fields.remove("$defs");
            fields.remove("definitions");
        }
        return Some(out);
    }
    let mut out = Inliner::new(schema, false).expand(schema, 0, true)?;
    // A root reference can itself resolve to a schema with definitions.
    if let Some(fields) = out.as_object_mut() {
        fields.remove("$defs");
        fields.remove("definitions");
    }
    Some(out)
}

/// Safely inlines local `#/...` `$ref`s without altering schemas that carry nested `$id`,
/// `$anchor`, `$dynamicRef` or external references. Returns `None` when no `$ref` is present
/// or the schema cannot be safely rewritten. Removes root `$defs`/`definitions` only when
/// every `$ref` outside them was resolved.
pub fn inline_local_refs_safe(schema: &Value) -> Option<Value> {
    if !contains_ref_outside_defs(schema) || has_schema_resources(schema, true) {
        return None;
    }
    let mut out = Inliner::new(schema, true).expand(schema, 0, true)?;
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

/// Charge every visit, including repeated references and overwritten siblings. A
/// small acyclic graph can otherwise produce an exponentially large output.
struct Inliner<'a> {
    schema: &'a Value,
    preserve_cycles: bool,
    stack: Vec<&'a str>,
    nodes_left: usize,
    bytes_left: usize,
}

impl<'a> Inliner<'a> {
    fn new(schema: &'a Value, preserve_cycles: bool) -> Self {
        Self { schema, preserve_cycles, stack: Vec::new(), nodes_left: 16_384, bytes_left: 1 << 20 }
    }

    fn charge(&mut self, bytes: usize) -> Option<()> {
        self.bytes_left = self.bytes_left.checked_sub(bytes)?;
        Some(())
    }

    fn expand(&mut self, v: &'a Value, depth: usize, resolve: bool) -> Option<Value> {
        // Guard against stack overflow on deep expanded nesting (matching serde_json's
        // 128-level parser limit); active `$ref` chain depth is bounded separately at 32.
        if depth > 128 {
            return None;
        }
        self.nodes_left = self.nodes_left.checked_sub(1)?;
        // Estimate JSON punctuation, scalars and UTF-8 bytes before allocating.
        self.charge(8 + v.as_str().map_or(0, str::len))?;
        match v {
            Value::Object(m) => {
                let mut out = Map::new();
                let mut inlined = false;
                if resolve && let Some(r) = m.get("$ref").and_then(Value::as_str) {
                    self.charge(r.len())?;
                    if self.stack.contains(&r) {
                        if !self.preserve_cycles {
                            let name = r.rsplit('/').next().unwrap_or(r);
                            self.charge(64)?;
                            self.nodes_left = self.nodes_left.checked_sub(2)?;
                            return Some(
                                json!({"type":"object","description":format!("(recursive reference to {name})")}),
                            );
                        }
                    } else if let Some(target) =
                        if self.preserve_cycles { resolve_pointer(self.schema, r) } else { definition(self.schema, r) }
                    {
                        if self.stack.len() >= 32 {
                            return None;
                        }
                        self.stack.push(r);
                        let resolved = self.expand(target, depth + 1, true)?;
                        self.stack.pop();
                        let Value::Object(fields) = resolved else { return Some(resolved) };
                        out = fields;
                        inlined = true;
                    }
                }
                for (key, val) in m {
                    if inlined && key == "$ref" {
                        continue;
                    }
                    let defs = depth == 0 && matches!(key.as_str(), "$defs" | "definitions");
                    if defs && !self.preserve_cycles {
                        continue;
                    }
                    self.charge(key.len() + 4)?;
                    // Meta may still need the original definitions for cycles.
                    let next = self.expand(val, depth + 1, resolve && !defs)?;
                    out.insert(key.clone(), next);
                }
                Some(Value::Object(out))
            }
            Value::Array(items) => {
                let mut out = Vec::new();
                for item in items {
                    out.push(self.expand(item, depth + 1, resolve)?);
                }
                Some(Value::Array(out))
            }
            other => Some(other.clone()),
        }
    }
}

fn clean_root(schema: &Value, opts: Opts) -> Value {
    let mut out = clean(inline_only(schema), opts);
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

fn strongest_type<'a>(types: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let mut best: Option<(&'a str, i32)> = None;
    for t in types {
        let score = match t {
            "object" => 3,
            "array" => 2,
            "null" => 0,
            _ => 1,
        };
        if best.is_none_or(|(_, s)| score > s) {
            best = Some((t, score));
        }
    }
    best.map(|(t, _)| t)
}

fn type_of(v: &Value) -> Option<&str> {
    match v.get("type") {
        Some(Value::String(s)) => Some(s.as_str()),
        Some(Value::Array(ts)) => strongest_type(ts.iter().filter_map(Value::as_str)),
        _ => None,
    }
}

fn branch_has_null(v: &Value) -> bool {
    match v.get("type") {
        Some(Value::String(s)) => s == "null",
        Some(Value::Array(ts)) => ts.iter().any(|t| t.as_str() == Some("null")),
        _ => false,
    }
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
        let has_null = items.iter().any(branch_has_null);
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

    // ["string", "null"] -> "string" + nullable; ["string", "object"] -> strongest ("object");
    // pure ["null"] stays "null".
    if let Some(Value::Array(ts)) = m.get_mut("type").filter(|ty| ty.is_array()).map(Value::take) {
        let has_null = ts.iter().any(|t| t == "null");
        let non_null: Vec<&str> = ts.iter().filter_map(Value::as_str).filter(|t| *t != "null").collect();
        if has_null && !non_null.is_empty() {
            m.insert("nullable".into(), true.into());
        }
        if non_null.len() > 1 {
            hint(&mut m, format!("Accepts: {}", non_null.join(" | ")));
        }
        let chosen = if let Some(best) = strongest_type(non_null.iter().copied()) {
            best
        } else if has_null {
            "null"
        } else {
            "string"
        };
        m.insert("type".into(), chosen.into());
    }

    if let Some(c) = m.remove("const") {
        m.entry("enum").or_insert_with(|| Value::Array(vec![c]));
    }
    if let Some(Value::Array(vals)) = m.remove("enum") {
        let mut saw_null = false;
        let mut seen = std::collections::HashSet::with_capacity(vals.len());
        let mut cleaned: Vec<String> = Vec::with_capacity(vals.len());
        for v in vals {
            if v.is_null() {
                saw_null = true;
                continue;
            }
            let s = scalar(v);
            if s.trim().is_empty() {
                continue;
            }
            if seen.insert(s.clone()) {
                cleaned.push(s);
            }
        }
        if saw_null && m.get("type").and_then(Value::as_str) != Some("null") {
            m.insert("nullable".into(), true.into());
        }
        if !cleaned.is_empty() {
            let boolean = m.get("type").and_then(Value::as_str) == Some("boolean");
            if opts.drop_enums || boolean {
                hint(&mut m, format!("Allowed: {}", cleaned.join(", ")));
                m.entry("type").or_insert_with(|| "string".into());
            } else {
                m.insert("enum".into(), cleaned.into_iter().map(Value::String).collect::<Vec<_>>().into());
                m.insert("type".into(), "string".into());
            }
        } else {
            m.entry("type").or_insert_with(|| "string".into());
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

    // `required` may only name existing properties, stably deduplicated.
    if let Some(Value::Array(req)) = m.remove("required") {
        let props = m.get("properties").and_then(Value::as_object);
        let mut seen = std::collections::HashSet::new();
        let deduped: Vec<Value> = req
            .into_iter()
            .filter_map(|r| {
                let name = r.as_str()?;
                (props.is_some_and(|p| p.contains_key(name)) && seen.insert(name.to_string())).then_some(r)
            })
            .collect();
        if !deduped.is_empty() {
            m.insert("required".into(), deduped.into());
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
pub(crate) fn diamond_schema(levels: usize) -> Value {
    let mut defs = json!({"0":{"type":"string"}});
    for i in 1..=levels {
        let child = json!({"$ref": format!("#/$defs/{}", i - 1)});
        defs[i.to_string()] = json!({"properties":{"left":child,"right":child}});
    }
    json!({"$defs":defs,"$ref":format!("#/$defs/{levels}")})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expansion_limits_cover_depth_nodes_and_bytes_even_without_cycles() {
        let mut chain_defs = json!({"0":{"type":"string"}});
        for i in 1..=32 {
            chain_defs[i.to_string()] = json!({"$ref": format!("#/$defs/{}", i - 1)});
        }
        let mut deep_nesting = json!({"$ref":"#/$defs/leaf"});
        for _ in 0..129 {
            deep_nesting = json!([deep_nesting]);
        }
        for schema in [
            diamond_schema(25),
            json!({"$defs":chain_defs,"$ref":"#/$defs/32"}),
            json!({"$defs":{"leaf":deep_nesting},"$ref":"#/$defs/leaf"}),
            json!({"$defs":{"leaf":vec![0; 16_384]},"$ref":"#/$defs/leaf"}),
            json!({"$defs":{"leaf":"x".repeat(1 << 20)},"$ref":"#/$defs/leaf"}),
        ] {
            assert!(inline_local_refs_safe(&schema).is_none());
            assert!(try_inline_only(&schema).is_none());
            assert_eq!(clean_tool(&schema, false)["type"], "object");
        }
        assert!(inline_local_refs_safe(&diamond_schema(3)).is_some());
        assert!(try_inline_only(&diamond_schema(3)).is_some());
    }

    #[test]
    fn deep_pydantic_schemas_survive_with_or_without_refs() {
        // 8 nested optional models = 40 JSON levels: must not lose parameters.
        let nest = |mut leaf: Value| {
            for level in 0..8 {
                leaf = json!({
                    "type": "object",
                    "properties": {
                        format!("lvl_{level}"): {
                            "anyOf": [leaf, {"type": "null"}]
                        }
                    }
                });
            }
            leaf
        };
        let plain = nest(json!({"type": "string"}));
        let inlined_plain = try_inline_only(&plain).expect("no-ref deep schema passes through");
        assert_eq!(inlined_plain, plain);
        let cleaned_plain = clean_tool(&plain, false);
        assert!(cleaned_plain["properties"].get("lvl_7").is_some(), "{cleaned_plain}");

        let mut with_ref = nest(json!({"$ref": "#/$defs/Leaf"}));
        with_ref["$defs"] = json!({"Leaf": {"type": "string", "enum": ["ok"]}});
        let inlined_ref = try_inline_only(&with_ref).expect("deep schema with 1 ref hop succeeds");
        assert!(inlined_ref.get("$defs").is_none());
        let cleaned_ref = clean_tool(&with_ref, false);
        assert!(cleaned_ref["properties"].get("lvl_7").is_some(), "{cleaned_ref}");
        assert!(inline_local_refs_safe(&with_ref).is_some());
    }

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

    #[test]
    fn schema_cleaner_strips_blank_and_null_enums_handles_array_type_unions_and_dedupes_required() {
        let schema = json!({
            "type": "object",
            "properties": {
                "mixed_enum": { "type": "string", "enum": ["alpha", "", "   ", null, "alpha", "beta"] },
                "only_blank_enum": { "type": "string", "enum": ["", "   ", null] },
                "pure_null": { "type": ["null"], "enum": [null] },
                "str_obj": { "type": ["string", "object"], "properties": { "a": { "type": "string" } } },
                "str_arr": { "type": ["string", "array"], "items": { "type": "integer" } },
                "union_array_type": {
                    "anyOf": [
                        { "type": "string" },
                        { "type": ["object", "null"], "properties": { "k": { "type": "integer" } } }
                    ]
                }
            },
            "required": ["mixed_enum", 123, "mixed_enum", "pure_null", "missing"]
        });
        let resp = clean_response(&schema);
        assert_eq!(resp["properties"]["mixed_enum"]["enum"], json!(["alpha", "beta"]));
        assert_eq!(resp["properties"]["mixed_enum"]["nullable"], true);
        assert!(resp["properties"]["only_blank_enum"].get("enum").is_none());
        assert_eq!(resp["properties"]["only_blank_enum"]["nullable"], true);
        assert_eq!(resp["properties"]["only_blank_enum"]["type"], "string");
        assert_eq!(resp["properties"]["pure_null"]["type"], "null");
        assert!(resp["properties"]["pure_null"].get("nullable").is_none());
        assert_eq!(resp["properties"]["str_obj"]["type"], "object");
        assert!(resp["properties"]["str_obj"]["properties"].get("a").is_some());
        assert_eq!(resp["properties"]["str_arr"]["type"], "array");
        assert_eq!(resp["properties"]["str_arr"]["items"]["type"], "integer");
        assert_eq!(resp["properties"]["union_array_type"]["type"], "object");
        assert_eq!(resp["properties"]["union_array_type"]["nullable"], true);
        assert!(resp["properties"]["union_array_type"]["properties"].get("k").is_some());
        assert_eq!(resp["required"], json!(["mixed_enum", "pure_null"]));
    }
}
