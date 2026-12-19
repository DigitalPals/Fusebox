//! OpenAI Responses API (also what the ChatGPT Codex backend speaks).

use std::collections::{HashMap, HashSet};

use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use super::{Frame, StrOnly, StreamParser, StreamRenderer, args_string};
use crate::ir::*;

/// Foreign reasoning signatures are tunnelled through `encrypted_content`
/// so they survive a round trip through Responses clients such as Codex.
const CLAUDE_SIG: &str = "cpx-claude:";
const GEMINI_SIG: &str = "cpx-gemini:";
const DEVIN_SIG: &str = "cpx-devin:";

fn sig_from_encrypted(id: Option<String>, enc: &str) -> Sig {
    if let Some(s) = enc.strip_prefix(CLAUDE_SIG) {
        Sig::Claude(s.to_string())
    } else if let Some(s) = enc.strip_prefix(GEMINI_SIG) {
        Sig::Gemini(s.to_string())
    } else if let Some(s) = enc.strip_prefix(DEVIN_SIG) {
        Sig::Devin(s.to_string())
    } else {
        Sig::Codex { id, encrypted: enc.to_string() }
    }
}

fn sig_to_encrypted(sig: &Sig) -> String {
    match sig {
        Sig::Claude(s) => format!("{CLAUDE_SIG}{s}"),
        Sig::Gemini(s) => format!("{GEMINI_SIG}{s}"),
        Sig::Devin(s) => format!("{DEVIN_SIG}{s}"),
        Sig::Codex { encrypted, .. } => encrypted.clone(),
    }
}

// ------------------------------------------------------------------ request in

#[derive(Default)]
struct ToolRegistry {
    used_names: HashSet<String>,
    top_level: HashSet<String>,
    declared_top: HashSet<String>,
    ns_forward: HashMap<(String, String), String>,
    /// Unambiguous bare name -> flattened name for namespaced tools (None if defined in 2+ namespaces).
    bare_ns: HashMap<String, Option<String>>,
}

impl ToolRegistry {
    fn reserve_top_level(&mut self, tools: &[Value]) {
        for t in tools {
            match t["type"].as_str() {
                Some("function" | "custom") => {
                    if let Some(name) = t["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        self.used_names.insert(name.to_string());
                        self.top_level.insert(name.to_string());
                    }
                }
                Some("namespace") if t["name"].as_str().map(str::trim).unwrap_or_default().is_empty() => {
                    for sub in t["tools"].as_array().into_iter().flatten() {
                        let sub_type = sub["type"].as_str().unwrap_or("function").trim();
                        if matches!(sub_type, "function" | "custom")
                            && let Some(orig) = sub["name"].as_str().map(str::trim).filter(|s| !s.is_empty())
                        {
                            self.used_names.insert(orig.to_string());
                            self.top_level.insert(orig.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn pick_unique_name(&mut self, base: &str) -> String {
        if self.used_names.insert(base.to_string()) {
            return base.to_string();
        }
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{base}_{suffix}");
            if self.used_names.insert(candidate.clone()) {
                return candidate;
            }
            suffix += 1;
        }
    }

    fn record_bare_ns(&mut self, orig: &str, flattened: &str) {
        self.bare_ns
            .entry(orig.to_string())
            .and_modify(|slot| {
                if slot.as_deref() != Some(flattened) {
                    *slot = None;
                }
            })
            .or_insert_with(|| Some(flattened.to_string()));
    }

    fn push_function(req: &mut Request, name: String, t: &Value, fallback_desc: Option<&str>) {
        let desc = t["description"].as_str().unwrap_or_default();
        let description = if desc.is_empty() { fallback_desc.unwrap_or_default() } else { desc }.to_string();
        req.tools.push(Tool { name, description, parameters: super::chat::params_or_empty(&t["parameters"]) });
    }

    fn push_custom(req: &mut Request, name: String, t: &Value, fallback_desc: Option<&str>) {
        req.custom_tools.push(name.clone());
        let desc = t["description"].as_str().unwrap_or_default();
        let mut description = if desc.is_empty() { fallback_desc.unwrap_or_default() } else { desc }.to_string();
        if let Some(def) = t["format"]["definition"].as_str() {
            description.push_str("\n\nThe `input` argument must follow this grammar:\n");
            description.push_str(def);
        }
        req.tools.push(Tool {
            name,
            description,
            parameters: json!({
                "type": "object",
                "properties": { "input": { "type": "string", "description": "Raw tool input" } },
                "required": ["input"]
            }),
        });
    }

    fn register_tools(&mut self, tools: &[Value], req: &mut Request) {
        for t in tools {
            match t["type"].as_str() {
                Some("function") => {
                    let name = t["name"].as_str().unwrap_or_default().to_string();
                    if !name.is_empty() && !self.declared_top.insert(name.clone()) {
                        continue;
                    }
                    if !name.is_empty() {
                        self.used_names.insert(name.clone());
                        self.top_level.insert(name.clone());
                    }
                    Self::push_function(req, name, t, None);
                }
                Some("custom") => {
                    let name = t["name"].as_str().unwrap_or_default().to_string();
                    if !name.is_empty() && !self.declared_top.insert(name.clone()) {
                        continue;
                    }
                    if !name.is_empty() {
                        self.used_names.insert(name.clone());
                        self.top_level.insert(name.clone());
                    }
                    Self::push_custom(req, name, t, None);
                }
                Some("namespace") => {
                    let ns = t["name"].as_str().map(str::trim).unwrap_or_default();
                    let ns_desc = t["description"].as_str().filter(|s| !s.is_empty());
                    for sub in t["tools"].as_array().into_iter().flatten() {
                        let sub_type = sub["type"].as_str().unwrap_or("function").trim();
                        if !matches!(sub_type, "function" | "custom") {
                            continue;
                        }
                        let orig = sub["name"].as_str().map(str::trim).unwrap_or_default();
                        if orig.is_empty() {
                            continue;
                        }
                        if ns.is_empty() {
                            if !self.declared_top.insert(orig.to_string()) {
                                continue;
                            }
                            self.used_names.insert(orig.to_string());
                            self.top_level.insert(orig.to_string());
                            if sub_type == "custom" {
                                Self::push_custom(req, orig.to_string(), sub, ns_desc);
                            } else {
                                Self::push_function(req, orig.to_string(), sub, ns_desc);
                            }
                            continue;
                        }
                        let key = (ns.to_string(), orig.to_string());
                        if self.ns_forward.contains_key(&key) {
                            continue;
                        }
                        let candidate = if orig == ns || orig.starts_with(&format!("{ns}__")) {
                            orig.to_string()
                        } else {
                            format!("{ns}__{orig}")
                        };
                        let flattened = self.pick_unique_name(&candidate);
                        self.ns_forward.insert(key, flattened.clone());
                        self.record_bare_ns(orig, &flattened);
                        req.tool_namespaces.insert(flattened.clone(), (ns.to_string(), orig.to_string()));
                        if sub_type == "custom" {
                            Self::push_custom(req, flattened, sub, ns_desc);
                        } else {
                            Self::push_function(req, flattened, sub, ns_desc);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn resolve_namespaced(&self, ns: &str, name: &str) -> Option<String> {
        let ns = ns.trim();
        let name = name.trim();
        if ns.is_empty() || name.is_empty() {
            return None;
        }
        self.ns_forward.get(&(ns.to_string(), name.to_string())).cloned()
    }

    fn resolve_call(&self, ns: Option<&str>, name: &str) -> String {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return name.to_string();
        }
        if let Some(ns) = ns.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(mapped) = self.ns_forward.get(&(ns.to_string(), trimmed.to_string())) {
                return mapped.clone();
            }
            if trimmed != ns && !trimmed.starts_with(&format!("{ns}__")) {
                let fallback = format!("{ns}__{trimmed}");
                if !self.top_level.contains(&fallback) {
                    return fallback;
                }
            }
            return trimmed.to_string();
        }
        if !self.top_level.contains(trimmed)
            && let Some(Some(mapped)) = self.bare_ns.get(trimmed)
        {
            return mapped.clone();
        }
        name.to_string()
    }
}

pub fn parse_request(v: &Value) -> Result<Request, String> {
    let mut req = Request {
        max_tokens: v["max_output_tokens"].as_u64(),
        temperature: v["temperature"].as_f64(),
        top_p: v["top_p"].as_f64(),
        parallel_tool_calls: v["parallel_tool_calls"].as_bool(),
        verbosity: v["text"]["verbosity"].as_str().map(String::from),
        service_tier: v["service_tier"].as_str().map(String::from),
        ..Default::default()
    };
    if let Some(i) = v["instructions"].as_str().filter(|s| !s.is_empty()) {
        req.system.push(i.to_string());
    }
    // Persistent mode sends a Codex-only sentinel. Other providers use their default.
    if let Some(e) = v["reasoning"]["effort"].as_str().filter(|e| *e != "disabled") {
        req.reasoning = Some(Reasoning { effort: Some(e.to_string()), disabled: e == "none", ..Default::default() });
    }
    req.response_format = match v["text"]["format"]["type"].as_str() {
        Some("json_object") => Some(ResponseFormat::JsonObject),
        Some("json_schema") => {
            let f = &v["text"]["format"];
            Some(ResponseFormat::JsonSchema {
                name: f["name"].as_str().unwrap_or("response").to_string(),
                schema: f["schema"].clone(),
                strict: f["strict"].as_bool().unwrap_or(false),
            })
        }
        _ => None,
    };

    let mut registry = ToolRegistry::default();
    if let Some(tools) = v["tools"].as_array() {
        registry.reserve_top_level(tools);
    }
    if let Some(items) = v["input"].as_array() {
        for it in items {
            if it["type"].as_str() == Some("additional_tools")
                && let Some(extra) = it["tools"].as_array()
            {
                registry.reserve_top_level(extra);
            }
        }
    }
    if let Some(tools) = v["tools"].as_array() {
        registry.register_tools(tools, &mut req);
    }
    if let Some(items) = v["input"].as_array() {
        for it in items {
            if it["type"].as_str() == Some("additional_tools")
                && let Some(extra) = it["tools"].as_array()
            {
                registry.register_tools(extra, &mut req);
            }
        }
    }

    req.tool_choice = match &v["tool_choice"] {
        Value::String(s) if s == "none" => ToolChoice::None,
        Value::String(s) if s == "required" => ToolChoice::Required,
        Value::Object(o) if o.get("type").and_then(Value::as_str) == Some("allowed_tools") => {
            let mode = o.get("mode").and_then(Value::as_str).unwrap_or("auto");
            if mode == "none" {
                ToolChoice::None
            } else {
                let tools: Vec<String> = o
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|item| {
                        matches!(item.get("type").and_then(Value::as_str), None | Some("function" | "custom"))
                    })
                    .filter_map(|item| {
                        let name = item["name"].as_str().map(str::trim).filter(|n| !n.is_empty())?;
                        match item.get("namespace") {
                            None | Some(Value::Null) => {
                                (!req.tool_namespaces.contains_key(name)).then(|| name.to_string())
                            }
                            Some(Value::String(ns)) => registry.resolve_namespaced(ns, name),
                            _ => None,
                        }
                    })
                    .collect();
                if tools.is_empty() {
                    ToolChoice::None
                } else {
                    ToolChoice::Allowed { required: mode == "required", tools }
                }
            }
        }
        Value::Object(o) => match o.get("namespace") {
            None | Some(Value::Null) => {
                match o.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()) {
                    Some(n) if req.tool_namespaces.contains_key(n) => ToolChoice::None,
                    Some(n) => ToolChoice::Tool(n.to_string()),
                    None => ToolChoice::Auto,
                }
            }
            Some(Value::String(ns)) => o
                .get("name")
                .and_then(Value::as_str)
                .and_then(|n| registry.resolve_namespaced(ns, n))
                .map(ToolChoice::Tool)
                .unwrap_or(ToolChoice::None),
            _ => ToolChoice::None,
        },
        _ => ToolChoice::Auto,
    };

    match &v["input"] {
        Value::String(s) => req.messages.push(Message { role: Role::User, parts: vec![Part::Text(s.clone())] }),
        Value::Array(items) => parse_items(items, &mut req, &registry)?,
        _ => {}
    }
    Ok(req)
}

fn parse_items(items: &[Value], req: &mut Request, registry: &ToolRegistry) -> Result<(), String> {
    for it in items {
        let kind = it["type"].as_str().unwrap_or(if it.get("role").is_some() { "message" } else { "" });
        match kind {
            "message" => {
                let role = it["role"].as_str().unwrap_or("user");
                if role == "system" || role == "developer" {
                    if req.messages.is_empty() {
                        let role = if role == "developer" { Role::Developer } else { Role::System };
                        super::parse_openai_system(&it["content"], role, req);
                    } else {
                        req.messages.push(Message {
                            role: if role == "developer" { Role::Developer } else { Role::System },
                            parts: content_parts(&it["content"])?,
                        });
                    }
                    continue;
                }
                let mut parts = content_parts(&it["content"])?;
                let role = if role == "assistant" { Role::Assistant } else { Role::User };
                if role == Role::Assistant && it["phase"].as_str() == Some("commentary") {
                    for part in &mut parts {
                        if let Part::Text(t) = part {
                            *part = Part::Commentary(std::mem::take(t));
                        }
                    }
                }
                req.messages.push(Message { role, parts });
            }
            "function_call" => {
                let raw_name = it["name"].as_str().unwrap_or_default();
                let name = registry.resolve_call(it["namespace"].as_str(), raw_name);
                req.messages.push(Message {
                    role: Role::Assistant,
                    parts: vec![Part::ToolCall {
                        id: it["call_id"].as_str().unwrap_or_default().to_string(),
                        name,
                        args: args_string(&it["arguments"]),
                        sig: None,
                    }],
                });
            }
            "custom_tool_call" => {
                let raw_name = it["name"].as_str().unwrap_or_default();
                let name = registry.resolve_call(it["namespace"].as_str(), raw_name);
                req.messages.push(Message {
                    role: Role::Assistant,
                    parts: vec![Part::ToolCall {
                        id: it["call_id"].as_str().unwrap_or_default().to_string(),
                        name,
                        args: json!({ "input": it["input"].as_str().unwrap_or_default() }).to_string(),
                        sig: None,
                    }],
                });
            }
            "function_call_output" | "custom_tool_call_output" => {
                let content = match &it["output"] {
                    Value::String(s) => vec![Part::Text(s.clone())],
                    Value::Array(_) => content_parts(&it["output"])?,
                    Value::Object(_) => {
                        let parsed = content_parts(&Value::Array(vec![it["output"].clone()]))?;
                        if !parsed.is_empty() {
                            parsed
                        } else if matches!(it["output"]["type"].as_str(), Some("input_file" | "input_image")) {
                            // Never dump raw unredacted JSON (which may carry signed URLs or base64)
                            // for malformed single-object media outputs.
                            vec![Part::Text(format!("[{}]", it["output"]["type"].as_str().unwrap_or("media")))]
                        } else {
                            vec![Part::Text(it["output"].to_string())]
                        }
                    }
                    other => vec![Part::Text(other.to_string())],
                };
                req.messages.push(Message {
                    role: Role::User,
                    parts: vec![Part::ToolResult {
                        id: it["call_id"].as_str().unwrap_or_default().to_string(),
                        name: None,
                        content,
                        is_error: false,
                    }],
                });
            }
            "reasoning" => {
                let text: Vec<&str> =
                    it["summary"].as_array().into_iter().flatten().filter_map(|s| s["text"].as_str()).collect();
                let sig = it["encrypted_content"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|e| sig_from_encrypted(it["id"].as_str().map(String::from), e));
                req.messages.push(Message {
                    role: Role::Assistant,
                    parts: vec![Part::Reasoning { text: text.join("\n\n"), sig }],
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn content_parts(v: &Value) -> Result<Vec<Part>, String> {
    match v {
        Value::String(s) => Ok(vec![Part::Text(s.clone())]),
        Value::Array(items) => {
            let mut out = Vec::new();
            for c in items {
                let part = match c["type"].as_str() {
                    Some("input_text") | Some("output_text") | Some("text") => {
                        c["text"].as_str().map(|t| Part::Text(t.to_string()))
                    }
                    Some("refusal") => c["refusal"].as_str().map(|t| Part::Text(t.to_string())),
                    Some("input_image") => c["image_url"].as_str().map(|u| Part::Image(Image::from_url(u))),
                    Some("input_audio") => Some(Part::Audio(Audio::from_openai_part(c).ok_or_else(|| {
                        "invalid `input_audio` content part: missing audio data or `audio_url`".to_string()
                    })?)),
                    Some(kind @ ("video_url" | "input_video")) => {
                        return Err(format!(
                            "unsupported content part type `{kind}`: target does not support video inputs"
                        ));
                    }
                    Some("input_file") => {
                        let filename = c["filename"].as_str().filter(|s| !s.is_empty()).map(String::from);
                        if let Some(data) = c["file_data"].as_str().filter(|s| !s.trim().is_empty()) {
                            Document::from_file_data(data, filename).map(Part::Document)
                        } else {
                            c["file_url"]
                                .as_str()
                                .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                                .map(|url| {
                                    Part::Document(Document::Url {
                                        url: url.to_string(),
                                        mime: None,
                                        title: filename,
                                        context: None,
                                    })
                                })
                        }
                    }
                    _ => None,
                };
                if let Some(p) = part {
                    out.push(p);
                    if c["prompt_cache_breakpoint"]["mode"] == "explicit" {
                        out.push(Part::CacheBreakpoint(c["prompt_cache_breakpoint"].clone()));
                    }
                }
            }
            Ok(out)
        }
        _ => Ok(vec![]),
    }
}

fn input_audio_part(audio: &Audio) -> Value {
    match audio {
        Audio::Base64 { format, data } => super::object([
            ("type", "input_audio".into()),
            ("input_audio", super::object([("data", data.as_str().into()), ("format", format.as_str().into())])),
        ]),
        Audio::Url(url) => super::object([("type", "input_audio".into()), ("audio_url", url.as_str().into())]),
    }
}

// ----------------------------------------------------------------- request out

#[derive(Default)]
pub struct BuildOpts {
    /// ChatGPT Codex backend rejects sampling / length parameters.
    pub chatgpt_backend: bool,
    /// Backend understands freeform `custom` tools (else they become functions taking `input`).
    pub custom_tools: bool,
    /// Ask for medium reasoning when the client didn't say (Codex models always reason).
    pub default_reasoning: bool,
    /// Backend accepts Responses `input_file` parts (OpenAI/Codex); others (xAI, Meta) get safe text placeholders.
    pub supports_input_file: bool,
    /// Emit `phase` (`"commentary"` / `"final_answer"`) on replayed assistant messages.
    pub emit_assistant_phase: bool,
}

/// Whether inferred assistant message phases (`"commentary"` / `"final_answer"`)
/// should be emitted when replaying history to a Responses target.
pub fn should_emit_assistant_phase(codex_provider: bool, model: &str) -> bool {
    let base = model.trim().rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
    if base.starts_with("gpt-")
        || base.starts_with("codex")
        || base.starts_with("o1")
        || base.starts_with("o3")
        || base.starts_with("o4")
    {
        return true;
    }
    if base.starts_with("grok-")
        || base.starts_with("muse-")
        || base.starts_with("kimi-")
        || base.starts_with("claude-")
        || base.starts_with("gemini-")
        || base.starts_with("swe-")
    {
        return false;
    }
    codex_provider
}

fn native_input_file_part(doc: &Document, allow_input_file: bool) -> Option<Value> {
    if !allow_input_file {
        return None;
    }
    match doc {
        Document::Base64 { mime, .. } if mime.eq_ignore_ascii_case("application/pdf") => {
            let file_data = doc.data_url()?;
            Some(super::object([
                ("type", "input_file".into()),
                ("filename", doc.default_filename().into()),
                ("file_data", file_data.into()),
            ]))
        }
        Document::Url { url, mime, .. }
            if (url.starts_with("http://") || url.starts_with("https://"))
                && mime.as_deref().is_none_or(|m| m.eq_ignore_ascii_case("application/pdf")) =>
        {
            Some(super::object([("type", "input_file".into()), ("file_url", url.as_str().into())]))
        }
        _ => None,
    }
}

fn input_file_part(doc: &Document, allow_input_file: bool) -> Value {
    if let Some(native) = native_input_file_part(doc, allow_input_file) {
        return native;
    }
    if let Some(text) = doc.decode_plain_text() {
        json!({ "type": "input_text", "text": text })
    } else {
        json!({ "type": "input_text", "text": format!("[document: {}]", doc.safe_label()) })
    }
}

pub fn build_request(req: &Request, model: &str, opts: &BuildOpts) -> Value {
    let mut input = Vec::new();
    for index in 0..req.system.len() {
        let role = if req.system_roles.get(&index) == Some(&Role::System) { "system" } else { "developer" };
        input.push(super::object([
            ("type", "message".into()),
            ("role", role.into()),
            ("content", super::openai_system_blocks(req, index, "input_text")),
        ]));
    }
    let custom: HashSet<&str> =
        if opts.custom_tools { req.custom_tools.iter().map(String::as_str).collect() } else { HashSet::new() };
    let mut custom_calls: HashSet<String> = HashSet::new();
    let mut pending_assistant_msg: Option<usize> = None;
    let finalize_assistant_phase = |input: &mut [Value], pending: &mut Option<usize>, phase: &str| {
        if let Some(idx) = pending.take()
            && let Some(obj) = input.get_mut(idx).and_then(Value::as_object_mut)
        {
            obj.insert("phase".into(), phase.into());
        }
    };
    for m in &req.messages {
        if opts.emit_assistant_phase && m.role != Role::Assistant {
            finalize_assistant_phase(&mut input, &mut pending_assistant_msg, "final_answer");
        }
        let mut content = Vec::new();
        let mut content_commentary = false;
        let flush = |content: &mut Vec<Value>,
                     content_commentary: &mut bool,
                     input: &mut Vec<Value>,
                     pending: &mut Option<usize>| {
            if !content.is_empty() {
                let role = match m.role {
                    Role::System => "system",
                    Role::Developer => "developer",
                    Role::Assistant => "assistant",
                    Role::User => "user",
                };
                let is_commentary = std::mem::take(content_commentary);
                let mut item = super::object([
                    ("type", "message".into()),
                    ("role", role.into()),
                    ("content", Value::Array(std::mem::take(content))),
                ]);
                if m.role == Role::Assistant && opts.emit_assistant_phase {
                    finalize_assistant_phase(input, pending, "commentary");
                    if is_commentary {
                        item["phase"] = "commentary".into();
                        input.push(item);
                    } else {
                        input.push(item);
                        *pending = Some(input.len() - 1);
                    }
                } else {
                    input.push(item);
                }
            } else {
                *content_commentary = false;
            }
        };
        for p in &m.parts {
            match p {
                Part::Text(t) => {
                    if content_commentary && !content.is_empty() {
                        flush(&mut content, &mut content_commentary, &mut input, &mut pending_assistant_msg);
                    }
                    let ty = if m.role == Role::Assistant { "output_text" } else { "input_text" };
                    content.push(json!({ "type": ty, "text": t }));
                }
                Part::Commentary(t) => {
                    if !content_commentary && !content.is_empty() {
                        flush(&mut content, &mut content_commentary, &mut input, &mut pending_assistant_msg);
                    }
                    content_commentary = m.role == Role::Assistant;
                    let ty = if m.role == Role::Assistant { "output_text" } else { "input_text" };
                    content.push(json!({ "type": ty, "text": t }));
                }
                Part::Image(i) if m.role == Role::User => {
                    content.push(super::object([("type", "input_image".into()), ("image_url", i.to_url().into())]));
                }
                Part::Audio(a) if m.role == Role::User => {
                    content.push(input_audio_part(a));
                }
                Part::Document(d) if m.role == Role::User => {
                    content.push(input_file_part(d, opts.supports_input_file));
                }
                Part::CacheBreakpoint(metadata) => super::mark_openai_breakpoint(&mut content, metadata),
                Part::Reasoning { text, sig: Some(sig @ Sig::Codex { .. }) } => {
                    flush(&mut content, &mut content_commentary, &mut input, &mut pending_assistant_msg);
                    if opts.emit_assistant_phase {
                        finalize_assistant_phase(&mut input, &mut pending_assistant_msg, "commentary");
                    }
                    let summary: Vec<Value> =
                        if text.is_empty() { vec![] } else { vec![json!({ "type": "summary_text", "text": text })] };
                    input.push(super::object([
                        ("type", "reasoning".into()),
                        ("summary", Value::Array(summary)),
                        ("encrypted_content", sig_to_encrypted(sig).into()),
                    ]));
                }
                Part::ToolCall { id, name, args, .. } => {
                    flush(&mut content, &mut content_commentary, &mut input, &mut pending_assistant_msg);
                    if opts.emit_assistant_phase {
                        finalize_assistant_phase(&mut input, &mut pending_assistant_msg, "commentary");
                    }
                    if custom.contains(name.as_str()) {
                        custom_calls.insert(id.clone());
                        let raw = parse_args(args);
                        let text = raw["input"].as_str().unwrap_or(args);
                        input.push(super::object([
                            ("type", "custom_tool_call".into()),
                            ("call_id", id.as_str().into()),
                            ("name", name.as_str().into()),
                            ("input", text.into()),
                        ]));
                    } else {
                        input.push(json!({
                            "type": "function_call", "call_id": id, "name": name,
                            "arguments": if args.is_empty() { "{}" } else { args }
                        }));
                    }
                }
                Part::ToolResult { id, content: c, .. } => {
                    flush(&mut content, &mut content_commentary, &mut input, &mut pending_assistant_msg);
                    if opts.emit_assistant_phase {
                        finalize_assistant_phase(&mut input, &mut pending_assistant_msg, "final_answer");
                    }
                    let ty = if custom_calls.contains(id) { "custom_tool_call_output" } else { "function_call_output" };
                    let mut media: Vec<Value> = Vec::new();
                    let mut extra_text: Vec<String> = Vec::new();
                    for p in c {
                        match p {
                            Part::Image(i) => {
                                media.push(super::object([
                                    ("type", "input_image".into()),
                                    ("image_url", i.to_url().into()),
                                ]));
                            }
                            Part::Audio(a) => {
                                media.push(input_audio_part(a));
                            }
                            Part::Document(d) => {
                                if let Some(native) = native_input_file_part(d, opts.supports_input_file) {
                                    media.push(native);
                                } else {
                                    extra_text.push(
                                        d.decode_plain_text()
                                            .unwrap_or_else(|| format!("[document: {}]", d.safe_label())),
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                    let output = if super::has_openai_breakpoints(c) {
                        let mut content = Vec::new();
                        for part in c {
                            match part {
                                Part::Text(text) => content.push(json!({"type": "input_text", "text": text})),
                                Part::Image(image) => content.push(super::object([
                                    ("type", "input_image".into()),
                                    ("image_url", image.to_url().into()),
                                ])),
                                Part::Audio(audio) => content.push(input_audio_part(audio)),
                                Part::Document(doc) => content.push(input_file_part(doc, opts.supports_input_file)),
                                Part::CacheBreakpoint(metadata) => {
                                    super::mark_openai_breakpoint(&mut content, metadata)
                                }
                                _ => {}
                            }
                        }
                        Value::Array(content)
                    } else if media.is_empty() {
                        let mut text = parts_text(c);
                        for piece in extra_text {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(&piece);
                        }
                        Value::String(text)
                    } else {
                        let mut text = parts_text(c);
                        for piece in extra_text {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(&piece);
                        }
                        let mut arr = vec![super::object([("type", "input_text".into()), ("text", text.into())])];
                        arr.extend(media);
                        Value::Array(arr)
                    };
                    input.push(super::object([
                        ("type", ty.into()),
                        ("call_id", id.as_str().into()),
                        ("output", output),
                    ]));
                }
                _ => {}
            }
        }
        flush(&mut content, &mut content_commentary, &mut input, &mut pending_assistant_msg);
    }
    if opts.emit_assistant_phase {
        finalize_assistant_phase(&mut input, &mut pending_assistant_msg, "final_answer");
    }

    let mut o = Map::with_capacity(15);
    o.insert("model".into(), model.into());
    o.insert("instructions".into(), "".into());
    o.insert("input".into(), Value::Array(input));
    o.insert("stream".into(), true.into());
    o.insert("store".into(), false.into());
    o.insert("parallel_tool_calls".into(), req.parallel_tool_calls.unwrap_or(true).into());
    o.insert("include".into(), json!(["reasoning.encrypted_content"]));
    let effort = req
        .reasoning
        .as_ref()
        .and_then(|r| r.effort_level())
        .or_else(|| opts.default_reasoning.then(|| "medium".to_string()));
    if let Some(effort) = effort {
        let effort = normalize_reasoning_effort(&effort, model);
        o.insert("reasoning".into(), json!({ "effort": effort, "summary": "auto" }));
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                if custom.contains(t.name.as_str()) {
                    json!({ "type": "custom", "name": t.name, "description": t.description })
                } else {
                    json!({ "type": "function", "name": t.name, "description": t.description, "parameters": t.parameters, "strict": false })
                }
            })
            .collect();
        o.insert("tools".into(), tools.into());
        o.insert(
            "tool_choice".into(),
            match &req.tool_choice {
                ToolChoice::Auto => json!("auto"),
                ToolChoice::None => json!("none"),
                ToolChoice::Required => json!("required"),
                ToolChoice::Tool(n) => {
                    if custom.contains(n.as_str()) {
                        json!({ "type": "custom", "name": n })
                    } else {
                        json!({ "type": "function", "name": n })
                    }
                }
                ToolChoice::Allowed { required, tools } => {
                    let declared: HashSet<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
                    let allowed: Vec<Value> = tools
                        .iter()
                        .filter(|n| declared.contains(n.as_str()))
                        .map(|n| {
                            if custom.contains(n.as_str()) {
                                json!({ "type": "custom", "name": n })
                            } else {
                                json!({ "type": "function", "name": n })
                            }
                        })
                        .collect();
                    if allowed.is_empty() {
                        json!("none")
                    } else {
                        json!({
                            "type": "allowed_tools",
                            "mode": if *required { "required" } else { "auto" },
                            "tools": allowed,
                        })
                    }
                }
            },
        );
    }
    match &req.response_format {
        Some(ResponseFormat::JsonObject) => {
            o.insert("text".into(), json!({ "format": { "type": "json_object" } }));
        }
        Some(ResponseFormat::JsonSchema { name, schema, strict }) => {
            o.insert(
                "text".into(),
                json!({ "format": { "type": "json_schema", "name": name, "schema": schema, "strict": strict } }),
            );
        }
        None => {}
    }
    if !opts.chatgpt_backend {
        if let Some(m) = req.max_tokens {
            o.insert("max_output_tokens".into(), m.into());
        }
        if let Some(t) = req.temperature {
            o.insert("temperature".into(), t.into());
        }
        if let Some(t) = req.top_p {
            o.insert("top_p".into(), t.into());
        }
    }
    let mut out = Value::Object(o);
    if let Some(verbosity) = &req.verbosity {
        out["text"]["verbosity"] = verbosity.clone().into();
    }
    if let Some(tier) = &req.service_tier {
        out["service_tier"] = tier.clone().into();
    }
    out
}

/// Keep supported max reasoning intact and map disabled reasoning to the
/// model's shortest supported pass. Shared with native Meta Responses requests.
pub fn normalize_reasoning_effort<'a>(effort: &'a str, model: &str) -> &'a str {
    let supports_max = model.starts_with("gpt-5.6")
        || model.starts_with("gpt-6")
        || model.starts_with("muse-wonder-")
        || model.starts_with("muse-ember-")
        || model == "muse-spark-1.3";
    // These take low to max only; OpenAI rejects `none` for them.
    let low_floor = matches!(model, "gpt-6-astra" | "gpt-6.1-sol" | "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6.3-astra");
    match effort {
        "none" if model.starts_with("muse-") => "minimal",
        "none" | "minimal" if low_floor => "low",
        "max" if !supports_max => "xhigh",
        _ => effort,
    }
}

// --------------------------------------------------------------- stream parser

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PassthroughTextDelta<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    pub(super) delta: StrOnly<'a>,
    pub(super) output_index: Option<u64>,
    #[serde(rename = "content_index")]
    pub(super) content_index: Option<u64>,
    #[serde(rename = "sequence_number")]
    _sequence_number: Option<u64>,
    #[serde(rename = "item_id", borrow)]
    pub(super) item_id: Option<StrOnly<'a>>,
    #[serde(rename = "obfuscation", borrow)]
    _obfuscation: Option<StrOnly<'a>>,
    #[serde(rename = "logprobs", borrow)]
    _logprobs: Option<DiscardSequence<Logprob<'a>>>,
}

// Validate the ignored log probabilities as JSON with the same numeric and
// string checks as the DOM. Unknown shapes stay on the normal parser path.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Logprob<'a> {
    #[serde(rename = "token", borrow)]
    _token: StrOnly<'a>,
    #[serde(rename = "logprob")]
    _logprob: f64,
    #[serde(rename = "bytes")]
    _bytes: Option<DiscardSequence<u64>>,
    #[serde(rename = "top_logprobs", borrow)]
    _top_logprobs: Option<DiscardSequence<AlternativeLogprob<'a>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AlternativeLogprob<'a> {
    #[serde(rename = "token", borrow)]
    _token: StrOnly<'a>,
    #[serde(rename = "logprob")]
    _logprob: f64,
    #[serde(rename = "bytes")]
    _bytes: Option<DiscardSequence<u64>>,
}

struct DiscardSequence<T>(std::marker::PhantomData<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for DiscardSequence<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(Self(std::marker::PhantomData))
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for DiscardSequence<T> {
    type Value = Self;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<T>()?.is_some() {}
        Ok(self)
    }
}

pub(super) fn passthrough_text_delta(data: &str) -> Option<PassthroughTextDelta<'_>> {
    let delta: PassthroughTextDelta<'_> = super::text_delta_object(data)?;
    (delta.kind == "response.output_text.delta").then_some(delta)
}

pub(crate) const EMPTY_INCOMPLETE_ERROR: &str = "upstream returned an empty incomplete response";

#[derive(Clone, PartialEq, Eq)]
enum MsgKey {
    Id(String),
    Index(usize),
    Unkeyed,
}

impl MsgKey {
    fn from(output_index: Option<usize>, item_id: Option<&str>) -> Self {
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            Self::Id(id.to_string())
        } else if let Some(idx) = output_index {
            Self::Index(idx)
        } else {
            Self::Unkeyed
        }
    }
}

#[derive(Default)]
pub struct Parser {
    started: bool,
    had_args: HashSet<usize>,
    custom: HashSet<usize>,
    reasoning_parts: HashMap<usize, u64>,
    /// Message item IDs announced with `phase: "commentary"`.
    commentary_by_id: HashSet<String>,
    /// Output indices announced with `phase: "commentary"`.
    commentary_by_idx: HashSet<usize>,
    /// Key of the most recently emitted non-empty message item (commentary or visible).
    last_msg_key: Option<MsgKey>,
    /// Emitted content part indices for messages carrying an `item_id` (zero-alloc lookup on deltas).
    seen_parts_by_id: HashMap<String, HashSet<usize>>,
    /// Emitted `(output_index, content_index)` for deltas/items that had NO `item_id`.
    seen_parts_by_idx: HashSet<(usize, usize)>,
    /// Emitted `(output_index, content_index)` for ANY delta/item with `output_index`
    /// (including id-bearing deltas, so an id-less terminal snapshot at the same index never duplicates).
    seen_parts_by_idx_any: HashSet<(usize, usize)>,
    /// Emitted `content_index` values from deltas lacking both `output_index` and `item_id`.
    unkeyed_parts: HashSet<usize>,
    /// Output index of the first `message` item seen via `output_item.done`, so unkeyed deltas
    /// cover the first message even when reasoning precedes it at index 0.
    first_message_done: Option<usize>,
    produced_output: bool,
    reject_empty_incomplete: bool,
}

impl Parser {
    fn record_commentary(&mut self, output_index: Option<usize>, item: &Value) {
        if item["phase"].as_str() == Some("commentary") {
            if let Some(idx) = output_index {
                self.commentary_by_idx.insert(idx);
            }
            if let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) {
                self.commentary_by_id.insert(id.to_string());
            }
        }
    }

    fn is_commentary(&self, output_index: Option<usize>, item_id: Option<&str>) -> bool {
        if let Some(id) = item_id.filter(|s| !s.is_empty())
            && self.commentary_by_id.contains(id)
        {
            return true;
        }
        output_index.is_some_and(|idx| self.commentary_by_idx.contains(&idx))
    }

    fn note_message_key(&mut self, output_index: Option<usize>, item_id: Option<&str>) -> bool {
        let item_id = item_id.filter(|s| !s.is_empty());
        let same = match (&self.last_msg_key, item_id, output_index) {
            (Some(MsgKey::Id(prev)), Some(id), _) => prev == id,
            (Some(MsgKey::Index(prev)), None, Some(idx)) => *prev == idx,
            (Some(MsgKey::Unkeyed), None, None) => true,
            _ => false,
        };
        if same {
            return false;
        }
        let switched = self.last_msg_key.is_some();
        self.last_msg_key = Some(MsgKey::from(output_index, item_id));
        switched
    }

    fn record_part(&mut self, output_index: Option<usize>, item_id: Option<&str>, content_index: usize) {
        if let Some(idx) = output_index {
            self.seen_parts_by_idx_any.insert((idx, content_index));
        }
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            if let Some(parts) = self.seen_parts_by_id.get_mut(id) {
                parts.insert(content_index);
            } else {
                let mut set = HashSet::new();
                set.insert(content_index);
                self.seen_parts_by_id.insert(id.to_string(), set);
            }
        } else if let Some(idx) = output_index {
            self.seen_parts_by_idx.insert((idx, content_index));
        } else {
            self.unkeyed_parts.insert(content_index);
        }
    }

    fn part_seen(&self, output_index: usize, item_id: Option<&str>, content_index: usize, first_message: bool) -> bool {
        if first_message && self.unkeyed_parts.contains(&content_index) {
            return true;
        }
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            if self.seen_parts_by_id.get(id).is_some_and(|parts| parts.contains(&content_index)) {
                return true;
            }
            return self.seen_parts_by_idx.contains(&(output_index, content_index));
        }
        self.seen_parts_by_idx_any.contains(&(output_index, content_index))
    }

    fn emit_message_parts(&mut self, output_index: usize, item: &Value, first_message: bool, out: &mut Vec<Event>) {
        self.record_commentary(Some(output_index), item);
        let item_id = item["id"].as_str().filter(|s| !s.is_empty());
        let commentary =
            item["phase"].as_str() == Some("commentary") || self.is_commentary(Some(output_index), item_id);
        for (cidx, c) in item["content"].as_array().into_iter().flatten().enumerate() {
            let is_refusal = c["type"].as_str() == Some("refusal");
            let text = if is_refusal { c["refusal"].as_str() } else { c["text"].as_str() };
            if let Some(t) = text.filter(|t| !t.is_empty())
                && !self.part_seen(output_index, item_id, cidx, first_message)
            {
                self.record_part(Some(output_index), item_id, cidx);
                self.produced_output = true;
                if self.note_message_key(Some(output_index), item_id) {
                    out.push(Event::MessageBreak);
                }
                if commentary && !is_refusal {
                    out.push(Event::Commentary(t.to_string()));
                } else {
                    out.push(Event::Text(t.to_string()));
                }
            }
        }
    }

    pub(crate) fn append_passthrough_text_delta(&mut self, data: &str, aggregate: &mut Aggregate) -> bool {
        let Some(delta) = passthrough_text_delta(data) else { return false };
        let raw_idx = delta.output_index.map(|n| n as usize);
        let item_id = delta.item_id.as_ref().map(|s| s.as_cow());
        self.record_part(raw_idx, item_id.as_deref(), delta.content_index.unwrap_or_default() as usize);
        if !delta.delta.is_empty() {
            self.produced_output = true;
            let switched = self.note_message_key(raw_idx, item_id.as_deref());
            let commentary = self.is_commentary(raw_idx, item_id.as_deref());
            if commentary {
                if switched || !matches!(aggregate.parts.last(), Some(Part::Commentary(_))) {
                    if switched {
                        aggregate.mark_message_break(aggregate.parts.len());
                    }
                    aggregate.parts.push(Part::Commentary(String::new()));
                }
                if let Some(Part::Commentary(text)) = aggregate.parts.last_mut() {
                    delta.delta.append_to(text);
                }
            } else {
                if switched || !matches!(aggregate.parts.last(), Some(Part::Text(_))) {
                    if switched {
                        aggregate.mark_message_break(aggregate.parts.len());
                    }
                    aggregate.parts.push(Part::Text(String::new()));
                }
                if let Some(Part::Text(text)) = aggregate.parts.last_mut() {
                    delta.delta.append_to(text);
                }
            }
        }
        true
    }
}

/// An announcement with empty text is still pre-output. Treat unfamiliar
/// part types as content, since they may carry data in other fields.
pub(crate) fn empty_parts(list: &Value) -> bool {
    list.is_null() || list.as_array().is_some_and(|a| a.iter().all(empty_part))
}

pub(crate) fn empty_part(part: &Value) -> bool {
    match part["type"].as_str() {
        Some("output_text" | "summary_text" | "text" | "reasoning_text") => empty_text(&part["text"]),
        Some("refusal") => empty_text(&part["refusal"]),
        _ => false,
    }
}

pub(crate) fn empty_text(value: &Value) -> bool {
    value.is_null() || value == ""
}

/// True only when an incomplete response explicitly produced zero output tokens,
/// zero output items, and zero streamed content, excluding normal client-triggered
/// stops (`content_filter`, `interrupted`, `cancelled`).
pub(crate) fn is_empty_incomplete(r: &Value, produced_output: bool) -> bool {
    if produced_output {
        return false;
    }
    if r["output"].as_array().is_some_and(|items| !items.is_empty()) {
        return false;
    }
    if matches!(r["incomplete_details"]["reason"].as_str(), Some("content_filter" | "interrupted" | "cancelled")) {
        return false;
    }
    if r["usage"]["output_tokens"].as_u64() != Some(0) {
        return false;
    }
    if r["usage"]["output_tokens_details"]["reasoning_tokens"].as_u64().is_some_and(|n| n > 0) {
        return false;
    }
    true
}

pub fn usage_of(u: &Value) -> Option<Usage> {
    super::openai_usage(u, crate::ir::Format::Responses)
}

fn status_of_code(code: &str) -> u16 {
    match code.trim().to_ascii_lowercase().as_str() {
        "rate_limit_exceeded"
        | "rate_limit_error"
        | "free-usage-exhausted"
        | "usage_limit_reached"
        | "credit_balance_exhausted"
        | "subscription_sharing_usage_limit_exceeded"
        | "insufficient_quota"
        | "quota_exhausted"
        | "turn_rate_limit_exceeded" => 429,
        "invalid_prompt"
        | "invalid_request_error"
        | "invalid_request"
        | "context_length_exceeded"
        | "subscription_sharing_unsupported_capability"
        | "cyber_policy"
        | "cyber_policy_violation"
        | "bio_policy"
        | "misalignment_policy_violation"
        | "content_policy_violation"
        | "image_content_policy_violation"
        | "previous_response_not_found"
        | "invalid_value"
        | "unsupported_value"
        | "message_too_big"
        | "string_above_max_length" => 400,
        "server_is_overloaded" | "overloaded_error" | "slow_down" => 503,
        _ => 500,
    }
}

fn finish_of(resp: &Value) -> Finish {
    match resp["incomplete_details"]["reason"].as_str() {
        Some("max_output_tokens") => Finish::Length,
        Some("content_filter") => Finish::Filter,
        _ => Finish::Stop,
    }
}

fn parse_http_status(v: &Value) -> Option<u16> {
    v.as_u64()
        .and_then(|s| u16::try_from(s).ok())
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u16>().ok()))
        .filter(|s| (400..=599).contains(s))
}

pub(crate) fn parse_error_event(envelope: &Value, default_message: &str) -> Event {
    let raw_err = &envelope["error"];
    if let Some(msg) = raw_err.as_str() {
        let message = if msg.trim().is_empty() { default_message.to_string() } else { msg.to_string() };
        let status = parse_http_status(&envelope["status"]).unwrap_or(500);
        return Event::Error { status, message };
    }
    let e = if raw_err.is_object() { raw_err } else { envelope };
    let code = e["code"].as_str().unwrap_or_default().trim();
    let err_type = e["type"].as_str().unwrap_or_default().trim();
    let status = parse_http_status(&envelope["status"])
        .or_else(|| parse_http_status(&e["status"]))
        .or_else(|| parse_http_status(&e["code"]))
        .unwrap_or_else(|| if !code.is_empty() { status_of_code(code) } else { status_of_code(err_type) });
    let message = e["message"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!code.is_empty()).then_some(code))
        .unwrap_or(default_message)
        .to_string();
    Event::Error { status, message }
}

fn failure_of(response: &Value) -> Event {
    parse_error_event(response, "response failed")
}

impl StreamParser for Parser {
    fn note_fast_text_delta(
        &mut self,
        output_index: Option<usize>,
        content_index: usize,
        item_id: Option<&str>,
        non_empty: bool,
    ) {
        self.record_part(output_index, item_id, content_index);
        if non_empty {
            self.produced_output = true;
            self.note_message_key(output_index, item_id);
        }
    }

    fn set_reject_empty_incomplete(&mut self, reject: bool) {
        self.reject_empty_incomplete = reject;
    }

    fn feed_event(&mut self, name: Option<&str>, _data: &str, v: Option<&Value>, out: &mut Vec<Event>) {
        let Some(v) = v else { return };
        let kind = v["type"].as_str().or(name).unwrap_or_default();
        let idx = v["output_index"].as_u64().unwrap_or(0) as usize;
        match kind {
            "response.created" | "response.in_progress" if !self.started => {
                self.started = true;
                let r = &v["response"];
                out.push(Event::Start {
                    id: r["id"].as_str().map(String::from),
                    model: r["model"].as_str().map(String::from),
                });
            }
            "response.output_item.added" => {
                let item = &v["item"];
                if !empty_parts(&item["content"])
                    || !empty_parts(&item["summary"])
                    || !empty_text(&item["encrypted_content"])
                    || !empty_text(&item["arguments"])
                    || !empty_text(&item["input"])
                {
                    self.produced_output = true;
                }
                match item["type"].as_str() {
                    Some("reasoning") => out.push(Event::ReasoningStart),
                    Some("message") => self.record_commentary(v["output_index"].as_u64().map(|n| n as usize), item),
                    Some("function_call") | Some("custom_tool_call") => {
                        if item["type"] == "custom_tool_call" {
                            self.custom.insert(idx);
                        }
                        out.push(Event::ToolStart {
                            key: idx,
                            id: item["call_id"].as_str().unwrap_or_default().to_string(),
                            name: item["name"].as_str().unwrap_or_default().to_string(),
                        });
                        if let Some(a) = item["arguments"].as_str().filter(|a| !a.is_empty()) {
                            self.had_args.insert(idx);
                            out.push(Event::ToolArgs { key: idx, delta: a.to_string() });
                        }
                    }
                    _ => {}
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let raw_idx = v["output_index"].as_u64().map(|n| n as usize);
                let cidx = v["content_index"].as_u64().unwrap_or(0) as usize;
                let item_id = v["item_id"].as_str();
                self.record_part(raw_idx, item_id, cidx);
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.produced_output = true;
                    if self.note_message_key(raw_idx, item_id) {
                        out.push(Event::MessageBreak);
                    }
                    if kind == "response.output_text.delta" && self.is_commentary(raw_idx, item_id) {
                        out.push(Event::Commentary(d.to_string()));
                    } else {
                        out.push(Event::Text(d.to_string()));
                    }
                }
            }
            "response.custom_tool_call_input.delta" => {
                if v["delta"].as_str().is_some_and(|d| !d.is_empty()) {
                    self.produced_output = true;
                }
            }
            "response.reasoning_summary_part.added" => {
                let n = self.reasoning_parts.entry(idx).or_insert(0);
                if *n > 0 {
                    out.push(Event::Reasoning("\n\n".into()));
                }
                *n += 1;
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.produced_output = true;
                    out.push(Event::Reasoning(d.to_string()));
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.produced_output = true;
                    self.had_args.insert(idx);
                    out.push(Event::ToolArgs { key: idx, delta: d.to_string() });
                }
            }
            "response.output_item.done" => {
                self.produced_output = true;
                let item = &v["item"];
                match item["type"].as_str() {
                    Some("reasoning") => {
                        if let Some(enc) = item["encrypted_content"].as_str().filter(|s| !s.is_empty()) {
                            out.push(Event::ReasoningSig(sig_from_encrypted(
                                item["id"].as_str().map(String::from),
                                enc,
                            )));
                        }
                    }
                    Some("function_call") if !self.had_args.contains(&idx) => {
                        out.push(Event::ToolArgs { key: idx, delta: args_string(&item["arguments"]) });
                    }
                    Some("custom_tool_call") => {
                        let input = item["input"].as_str().unwrap_or_default();
                        out.push(Event::ToolArgs { key: idx, delta: json!({ "input": input }).to_string() });
                    }
                    Some("message") => {
                        let first_message = *self.first_message_done.get_or_insert(idx) == idx;
                        self.emit_message_parts(idx, item, first_message, out);
                    }
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                let r = &v["response"];
                if r["status"] != "failed" {
                    // Recover unstreamed message text/refusal parts supplied on the terminal
                    // snapshot while tracking every emitted `(item, content_index)` so repeated
                    // terminal events or shifted indices never double-emit or falsely suppress.
                    let mut saw_message = false;
                    for (i, item) in r["output"].as_array().into_iter().flatten().enumerate() {
                        if item["type"].as_str() == Some("message") {
                            let first_message = !saw_message;
                            saw_message = true;
                            self.emit_message_parts(i, item, first_message, out);
                        }
                    }
                }
                if let Some(u) = usage_of(&r["usage"]) {
                    out.push(Event::Usage(u));
                }
                if r["status"] == "failed" {
                    out.push(failure_of(r));
                } else if (kind == "response.incomplete" || r["status"] == "incomplete")
                    && self.reject_empty_incomplete
                    && is_empty_incomplete(r, self.produced_output)
                {
                    out.push(Event::Error { status: 502, message: EMPTY_INCOMPLETE_ERROR.into() });
                } else {
                    out.push(Event::Finish(finish_of(r)));
                }
            }
            "response.failed" => {
                let r = &v["response"];
                if let Some(usage) = usage_of(&r["usage"]) {
                    out.push(Event::Usage(usage));
                }
                out.push(failure_of(r));
            }
            "error" => {
                out.push(parse_error_event(v, "upstream error"));
            }
            _ => {}
        }
    }
}

pub fn full_to_events(v: &Value) -> Vec<Event> {
    full_to_events_checked(v, false)
}

pub(crate) fn full_to_events_checked(v: &Value, reject_empty_incomplete: bool) -> Vec<Event> {
    let r = if v["response"].is_object() { &v["response"] } else { v };
    let mut out =
        vec![Event::Start { id: r["id"].as_str().map(String::from), model: r["model"].as_str().map(String::from) }];
    let mut emitted_message = false;
    for (i, item) in r["output"].as_array().into_iter().flatten().enumerate() {
        match item["type"].as_str() {
            Some("reasoning") => {
                let text: Vec<&str> =
                    item["summary"].as_array().into_iter().flatten().filter_map(|s| s["text"].as_str()).collect();
                if !text.is_empty() {
                    out.push(Event::Reasoning(text.join("\n\n")));
                }
                if let Some(enc) = item["encrypted_content"].as_str().filter(|s| !s.is_empty()) {
                    out.push(Event::ReasoningSig(sig_from_encrypted(item["id"].as_str().map(String::from), enc)));
                }
            }
            Some("message") => {
                let commentary = item["phase"].as_str() == Some("commentary");
                let mut parts_emitted = false;
                for c in item["content"].as_array().into_iter().flatten() {
                    let ev = if c["type"].as_str() == Some("refusal") {
                        c["refusal"].as_str().filter(|t| !t.is_empty()).map(|t| Event::Text(t.to_string()))
                    } else {
                        c["text"].as_str().filter(|t| !t.is_empty()).map(|t| {
                            if commentary { Event::Commentary(t.to_string()) } else { Event::Text(t.to_string()) }
                        })
                    };
                    if let Some(ev) = ev {
                        if emitted_message && !parts_emitted {
                            out.push(Event::MessageBreak);
                        }
                        parts_emitted = true;
                        out.push(ev);
                    }
                }
                emitted_message |= parts_emitted;
            }
            Some("function_call") => {
                out.push(Event::ToolStart {
                    key: i,
                    id: item["call_id"].as_str().unwrap_or_default().to_string(),
                    name: item["name"].as_str().unwrap_or_default().to_string(),
                });
                out.push(Event::ToolArgs { key: i, delta: args_string(&item["arguments"]) });
            }
            Some("custom_tool_call") => {
                out.push(Event::ToolStart {
                    key: i,
                    id: item["call_id"].as_str().unwrap_or_default().to_string(),
                    name: item["name"].as_str().unwrap_or_default().to_string(),
                });
                out.push(Event::ToolArgs { key: i, delta: json!({ "input": item["input"] }).to_string() });
            }
            _ => {}
        }
    }
    if let Some(u) = usage_of(&r["usage"]) {
        out.push(Event::Usage(u));
    }
    if reject_empty_incomplete && r["status"] == "incomplete" && is_empty_incomplete(r, false) {
        out.push(Event::Error { status: 502, message: EMPTY_INCOMPLETE_ERROR.into() });
    } else {
        out.push(Event::Finish(finish_of(r)));
    }
    out
}

// ------------------------------------------------------------- stream renderer

enum Item {
    None,
    Reasoning {
        id: String,
        text: String,
        sig: Option<Sig>,
    },
    Message {
        id: String,
        text: String,
        phase: Option<&'static str>,
    },
    Tool {
        key: usize,
        id: String,
        call_id: String,
        name: String,
        namespace: Option<String>,
        args: String,
        custom: bool,
    },
}

#[derive(Serialize)]
struct TextDeltaFrame<'a> {
    item_id: &'a str,
    output_index: usize,
    content_index: usize,
    delta: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    sequence_number: u64,
}

pub struct Renderer {
    id: String,
    model: String,
    created: i64,
    seq: u64,
    started: bool,
    item: Item,
    output: Vec<Value>,
    usage: Usage,
    finish: Option<Finish>,
    custom: HashSet<String>,
    tool_namespaces: HashMap<String, (String, String)>,
    echo: Value,
    done: bool,
}

impl Renderer {
    pub fn new(model: &str, req: &Request) -> Self {
        Self {
            id: new_id("resp_"),
            model: model.to_string(),
            created: now_secs(),
            seq: 0,
            started: false,
            item: Item::None,
            output: Vec::new(),
            usage: Usage::default(),
            finish: None,
            custom: req.custom_tools.iter().cloned().collect(),
            tool_namespaces: req.tool_namespaces.clone(),
            echo: request_echo(req),
            done: false,
        }
    }

    fn emit(&mut self, kind: &'static str, mut data: Value, out: &mut Vec<Frame>) {
        data["type"] = kind.into();
        data["sequence_number"] = self.seq.into();
        self.seq += 1;
        out.push(Frame::named(kind, data.to_string()));
    }

    fn response(&self, status: &str, output: Vec<Value>) -> Value {
        let mut r = super::object([
            ("id", self.id.as_str().into()),
            ("object", "response".into()),
            ("created_at", self.created.into()),
            ("status", status.into()),
            ("model", self.model.as_str().into()),
            ("output", Value::Array(output)),
            ("error", Value::Null),
            ("incomplete_details", Value::Null),
        ]);
        merge(&mut r, &self.echo);
        r
    }

    fn terminal_response(&self, usage: &Usage, finish: Option<Finish>, output: Vec<Value>) -> (&'static str, Value) {
        let incomplete = match finish {
            Some(Finish::Length) => Some("max_output_tokens"),
            Some(Finish::Filter) => Some("content_filter"),
            _ => None,
        };
        let (status, kind) = if incomplete.is_some() {
            ("incomplete", "response.incomplete")
        } else {
            ("completed", "response.completed")
        };
        let mut r = self.response(status, output);
        r["usage"] = usage_json(usage);
        if let Some(reason) = incomplete {
            r["incomplete_details"] = json!({ "reason": reason });
        }
        (kind, r)
    }

    fn ensure_started(&mut self, out: &mut Vec<Frame>) {
        if self.started {
            return;
        }
        self.started = true;
        let r = self.response("in_progress", self.output.clone());
        self.emit("response.created", super::object([("response", r)]), out);
        let r = self.response("in_progress", self.output.clone());
        self.emit("response.in_progress", super::object([("response", r)]), out);
    }

    fn index(&self) -> usize {
        self.output.len()
    }

    fn close(&mut self, mut out: Option<&mut Vec<Frame>>) {
        let idx = self.index();
        let item = match std::mem::replace(&mut self.item, Item::None) {
            Item::None => return,
            Item::Reasoning { id, text, sig } => {
                let mut summary = vec![];
                if !text.is_empty() {
                    let part = super::object([("type", "summary_text".into()), ("text", text.into())]);
                    if let Some(out) = out.as_deref_mut() {
                        self.emit(
                            "response.reasoning_summary_text.done",
                            json!({ "item_id": id, "output_index": idx, "summary_index": 0, "text": part["text"] }),
                            out,
                        );
                        self.emit(
                            "response.reasoning_summary_part.done",
                            json!({ "item_id": id, "output_index": idx, "summary_index": 0, "part": part }),
                            out,
                        );
                    }
                    summary.push(part);
                }
                let mut item = super::object([
                    ("id", id.into()),
                    ("type", "reasoning".into()),
                    ("summary", Value::Array(summary)),
                ]);
                if let Some(s) = &sig {
                    item["encrypted_content"] = sig_to_encrypted(s).into();
                }
                item
            }
            Item::Message { id, text, phase } => {
                let part = super::object([
                    ("type", "output_text".into()),
                    ("text", text.into()),
                    ("annotations", Value::Array(Vec::new())),
                ]);
                if let Some(out) = out.as_deref_mut() {
                    self.emit(
                        "response.output_text.done",
                        json!({ "item_id": id, "output_index": idx, "content_index": 0, "text": part["text"] }),
                        out,
                    );
                    self.emit(
                        "response.content_part.done",
                        json!({ "item_id": id, "output_index": idx, "content_index": 0, "part": part }),
                        out,
                    );
                }
                let mut item = super::object([
                    ("id", id.into()),
                    ("type", "message".into()),
                    ("status", "completed".into()),
                    ("role", "assistant".into()),
                    ("content", Value::Array(vec![part])),
                ]);
                if let Some(phase) = phase {
                    item["phase"] = phase.into();
                }
                item
            }
            Item::Tool { id, call_id, name, namespace, args, custom, .. } => {
                let args = if args.is_empty() { "{}".to_string() } else { args };
                let (kind, field, content) = if custom {
                    let input = parse_args(&args)["input"].as_str().map(String::from).unwrap_or(args);
                    if let Some(out) = out.as_deref_mut() {
                        self.emit(
                            "response.custom_tool_call_input.delta",
                            json!({ "item_id": id, "output_index": idx, "delta": input }),
                            out,
                        );
                        self.emit(
                            "response.custom_tool_call_input.done",
                            json!({ "item_id": id, "output_index": idx, "input": input }),
                            out,
                        );
                    }
                    ("custom_tool_call", "input", input)
                } else {
                    if let Some(out) = out.as_deref_mut() {
                        self.emit(
                            "response.function_call_arguments.done",
                            json!({ "item_id": id, "output_index": idx, "arguments": args }),
                            out,
                        );
                    }
                    ("function_call", "arguments", args)
                };
                let mut item = super::object([
                    ("id", id.into()),
                    ("type", kind.into()),
                    ("status", "completed".into()),
                    ("call_id", call_id.into()),
                    ("name", name.into()),
                    (field, content.into()),
                ]);
                if let Some(ns) = namespace {
                    item["namespace"] = ns.into();
                }
                item
            }
        };
        if let Some(out) = out {
            self.emit("response.output_item.done", json!({ "output_index": idx, "item": item }), out);
        }
        self.output.push(item);
    }

    fn ensure_reasoning(&mut self, mut out: Option<&mut Vec<Frame>>) {
        if !matches!(self.item, Item::Reasoning { sig: None, .. }) {
            self.close(out.as_deref_mut());
            let id = new_id("rs_");
            if let Some(out) = out {
                self.emit(
                    "response.output_item.added",
                    json!({ "output_index": self.index(), "item": { "id": id, "type": "reasoning", "summary": [] } }),
                    out,
                );
            }
            self.item = Item::Reasoning { id, text: String::new(), sig: None };
        }
    }

    fn ensure_message(&mut self, phase: Option<&'static str>, mut out: Option<&mut Vec<Frame>>) {
        if !matches!(self.item, Item::Message { phase: current, .. } if current == phase) {
            self.close(out.as_deref_mut());
            let id = new_id("msg_");
            if let Some(out) = out {
                let idx = self.index();
                let mut item = json!({
                    "id": id, "type": "message", "status": "in_progress", "role": "assistant", "content": []
                });
                if let Some(phase) = phase {
                    item["phase"] = phase.into();
                }
                self.emit("response.output_item.added", json!({ "output_index": idx, "item": item }), out);
                self.emit(
                    "response.content_part.added",
                    json!({ "item_id": id, "output_index": idx, "content_index": 0, "part": { "type": "output_text", "text": "", "annotations": [] } }),
                    out,
                );
            }
            self.item = Item::Message { id, text: String::new(), phase };
        }
    }

    fn open_tool(&mut self, key: usize, call_id: &str, name: &str, mut out: Option<&mut Vec<Frame>>) {
        self.close(out.as_deref_mut());
        let custom = self.custom.contains(name);
        let (wire_name, namespace) = match self.tool_namespaces.get(name) {
            Some((ns, orig)) => (orig.clone(), Some(ns.clone())),
            None => (name.to_owned(), None),
        };
        let id = new_id(if custom { "ctc_" } else { "fc_" });
        if let Some(out) = out {
            let mut item = if custom {
                json!({ "id": id, "type": "custom_tool_call", "status": "in_progress", "call_id": call_id, "name": wire_name, "input": "" })
            } else {
                json!({ "id": id, "type": "function_call", "status": "in_progress", "call_id": call_id, "name": wire_name, "arguments": "" })
            };
            if let Some(ns) = &namespace {
                item["namespace"] = ns.as_str().into();
            }
            self.emit("response.output_item.added", json!({ "output_index": self.index(), "item": item }), out);
        }
        self.item = Item::Tool {
            key,
            id,
            call_id: call_id.to_owned(),
            name: wire_name,
            namespace,
            args: String::new(),
            custom,
        };
    }

    fn add_image(&mut self, mime: &str, data: &str, mut out: Option<&mut Vec<Frame>>) {
        self.close(out.as_deref_mut());
        let format = mime.rsplit('/').next().unwrap_or("png");
        let item = json!({
            "id": new_id("ig_"), "type": "image_generation_call", "status": "completed",
            "result": data, "output_format": format,
        });
        if let Some(out) = out {
            let idx = self.index();
            self.emit("response.output_item.added", json!({ "output_index": idx, "item": item }), out);
            self.emit("response.output_item.done", json!({ "output_index": idx, "item": item }), out);
        }
        self.output.push(item);
    }
}

fn merge(dst: &mut Value, src: &Value) {
    if let (Some(d), Some(s)) = (dst.as_object_mut(), src.as_object()) {
        for (k, v) in s {
            d.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
}

fn echo_tool_choice_entry(req: &Request, n: &str) -> Value {
    let ty = if req.custom_tools.iter().any(|c| c == n) { "custom" } else { "function" };
    if let Some((ns, orig)) = req.tool_namespaces.get(n) {
        json!({ "type": ty, "namespace": ns, "name": orig })
    } else {
        json!({ "type": ty, "name": n })
    }
}

/// Request parameters echoed back on the response object.
fn request_echo(req: &Request) -> Value {
    json!({
        "parallel_tool_calls": req.parallel_tool_calls.unwrap_or(true),
        "tool_choice": match &req.tool_choice {
            ToolChoice::Auto => json!("auto"),
            ToolChoice::None => json!("none"),
            ToolChoice::Required => json!("required"),
            ToolChoice::Tool(n) => echo_tool_choice_entry(req, n),
            ToolChoice::Allowed { required, tools } => json!({
                "type": "allowed_tools",
                "mode": if *required { "required" } else { "auto" },
                "tools": tools.iter().map(|n| echo_tool_choice_entry(req, n)).collect::<Vec<_>>(),
            }),
        },
        "tools": [],
        "store": false,
        "reasoning": { "effort": req.reasoning.as_ref().and_then(|r| r.effort_level()), "summary": "auto" },
    })
}

pub(crate) fn error_code(status: u16) -> &'static str {
    match status {
        429 => "rate_limit_exceeded",
        400 | 404 | 413 => "invalid_request_error",
        401 | 403 => "invalid_api_key",
        503 | 529 => "server_is_overloaded",
        _ => "server_error",
    }
}

pub(crate) fn error_code_for(status: u16, message: &str) -> &'static str {
    if status == 403
        && (crate::proxy::cloudflare_signature_block(status, message)
            || crate::devin::is_request_permission_denied(message))
    {
        return "unauthorized_client";
    }
    error_code(status)
}

fn usage_json(u: &Usage) -> Value {
    let mut usage = json!({
        "input_tokens": u.prompt_total(),
        "input_tokens_details": { "cached_tokens": u.cache_read },
        "output_tokens": u.output,
        "output_tokens_details": { "reasoning_tokens": u.reasoning },
        "total_tokens": u.prompt_total() + u.output,
    });
    super::write_openai_cache_details(&mut usage["input_tokens_details"], u);
    usage
}

impl StreamRenderer for Renderer {
    fn push(&mut self, ev: &Event, out: &mut Vec<Frame>) {
        match ev {
            Event::Usage(u) => return self.usage.merge(u),
            Event::Finish(f) => return self.finish = Some(*f),
            Event::Start { .. } | Event::ReasoningStart => return,
            Event::MessageBreak if !self.started => return,
            _ => {}
        }
        self.ensure_started(out);
        match ev {
            Event::Reasoning(t) => {
                self.ensure_reasoning(Some(out));
                let idx = self.index();
                if let Item::Reasoning { id, text, .. } = &mut self.item {
                    let id = id.clone();
                    let first = text.is_empty();
                    text.push_str(t);
                    if first {
                        self.emit(
                            "response.reasoning_summary_part.added",
                            json!({ "item_id": id, "output_index": idx, "summary_index": 0, "part": { "type": "summary_text", "text": "" } }),
                            out,
                        );
                    }
                    self.emit(
                        "response.reasoning_summary_text.delta",
                        json!({ "item_id": id, "output_index": idx, "summary_index": 0, "delta": t }),
                        out,
                    );
                }
            }
            Event::ReasoningSig(s) => {
                self.ensure_reasoning(Some(out));
                if let Item::Reasoning { sig, .. } = &mut self.item {
                    *sig = Some(s.clone());
                }
            }
            Event::Text(t) => {
                self.ensure_message(None, Some(out));
                let idx = self.index();
                if let Item::Message { id, text, .. } = &mut self.item {
                    text.push_str(t);
                    let frame = TextDeltaFrame {
                        item_id: id,
                        output_index: idx,
                        content_index: 0,
                        delta: t,
                        kind: "response.output_text.delta",
                        sequence_number: self.seq,
                    };
                    self.seq += 1;
                    out.push(Frame::named(frame.kind, serde_json::to_string(&frame).expect("serializable text delta")));
                }
            }
            Event::Commentary(t) => {
                self.ensure_message(Some("commentary"), Some(out));
                let idx = self.index();
                if let Item::Message { id, text, .. } = &mut self.item {
                    text.push_str(t);
                    let frame = TextDeltaFrame {
                        item_id: id,
                        output_index: idx,
                        content_index: 0,
                        delta: t,
                        kind: "response.output_text.delta",
                        sequence_number: self.seq,
                    };
                    self.seq += 1;
                    out.push(Frame::named(frame.kind, serde_json::to_string(&frame).expect("serializable text delta")));
                }
            }
            Event::MessageBreak => {
                if matches!(self.item, Item::Message { .. }) {
                    self.close(Some(out));
                }
            }
            Event::ToolStart { key, id: call_id, name } => {
                self.open_tool(*key, call_id, name, Some(out));
            }
            Event::ToolArgs { key, delta } => {
                let idx = self.index();
                if let Item::Tool { key: k, id, args, custom, .. } = &mut self.item
                    && k == key
                {
                    args.push_str(delta);
                    if !*custom {
                        let id = id.clone();
                        self.emit(
                            "response.function_call_arguments.delta",
                            json!({ "item_id": id, "output_index": idx, "delta": delta }),
                            out,
                        );
                    }
                }
            }
            Event::Image { mime, data } => self.add_image(mime, data, Some(out)),
            Event::Error { status, message } => {
                // A failed partial item must not acquire a *.done event or a
                // completed tool call that a client might execute.
                self.item = Item::None;
                self.done = true;
                let mut r = self.response("failed", self.output.clone());
                r["usage"] = usage_json(&self.usage);
                r["error"] = json!({ "code": error_code_for(*status, message), "message": message });
                self.emit("response.failed", super::object([("response", r)]), out);
            }
            _ => {}
        }
    }

    fn finish(&mut self, out: &mut Vec<Frame>) {
        if self.done {
            return;
        }
        self.done = true;
        self.ensure_started(out);
        self.close(Some(out));
        let (kind, r) = self.terminal_response(&self.usage, self.finish, self.output.clone());
        self.emit(kind, super::object([("response", r)]), out);
    }
}

pub fn render_full(agg: &Aggregate, model: &str, req: &Request) -> Value {
    let mut r = Renderer::new(model, req);
    for p in &agg.parts {
        match p {
            Part::Text(t) => {
                if matches!(r.item, Item::Message { .. }) {
                    r.close(None);
                }
                r.ensure_message(None, None);
                if let Item::Message { text, .. } = &mut r.item {
                    text.push_str(t);
                }
            }
            Part::Commentary(t) => {
                if matches!(r.item, Item::Message { .. }) {
                    r.close(None);
                }
                r.ensure_message(Some("commentary"), None);
                if let Item::Message { text, .. } = &mut r.item {
                    text.push_str(t);
                }
            }
            Part::Image(Image::Base64 { mime, data }) => r.add_image(mime, data, None),
            Part::Reasoning { text, sig } => {
                if !text.is_empty() {
                    r.ensure_reasoning(None);
                    if let Item::Reasoning { text: summary, .. } = &mut r.item {
                        summary.push_str(text);
                    }
                }
                if let Some(s) = sig {
                    r.ensure_reasoning(None);
                    if let Item::Reasoning { sig, .. } = &mut r.item {
                        *sig = Some(s.clone());
                    }
                }
            }
            Part::ToolCall { id, name, args, .. } => {
                r.open_tool(usize::MAX, id, name, None);
                if let Item::Tool { args: arguments, .. } = &mut r.item {
                    arguments.push_str(args);
                }
            }
            _ => {}
        }
    }
    r.close(None);
    let output = std::mem::take(&mut r.output);
    r.terminal_response(&agg.usage, agg.finish, output).1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_sentinel_is_local_to_codex() {
        let input = json!({"input":"question", "reasoning":{"effort":"disabled"}});
        let req = parse_request(&input).unwrap();
        assert!(req.reasoning.is_none());
        for body in [
            crate::formats::chat::build_request(&req, "other"),
            crate::formats::claude::build_request(&req, "claude-sonnet-4-6"),
            crate::formats::gemini::build_request(&req, "gemini-3-pro"),
        ] {
            assert!(!body.to_string().contains("disabled"), "{body}");
        }
    }

    fn incomplete_event(reason: Option<&str>, usage: Value, output: Value) -> Value {
        let mut resp = json!({
            "id": "resp_inc",
            "status": "incomplete",
            "output": output,
            "usage": usage,
        });
        if let Some(reason) = reason {
            resp["incomplete_details"] = json!({ "reason": reason });
        }
        json!({ "type": "response.incomplete", "response": resp })
    }

    #[test]
    fn empty_incomplete_becomes_502_only_when_enabled_and_explicitly_empty() {
        let empty = incomplete_event(None, json!({"input_tokens": 10, "output_tokens": 0}), json!([]));

        // Disabled by default (non-Codex Responses providers such as xAI/Meta/API-key OpenAI).
        let mut p_default = Parser::default();
        let mut out = Vec::new();
        p_default.feed_event(None, "", Some(&empty), &mut out);
        assert!(matches!(out.last(), Some(Event::Finish(Finish::Stop))));
        assert!(matches!(full_to_events(&empty["response"]).last(), Some(Event::Finish(Finish::Stop))));

        // Enabled (ChatGPT Codex OAuth).
        let mut p = Parser::default();
        p.set_reject_empty_incomplete(true);
        let mut out = Vec::new();
        p.feed_event(None, "", Some(&empty), &mut out);
        assert!(matches!(out.first(), Some(Event::Usage(_))));
        assert!(matches!(
            out.last(),
            Some(Event::Error { status: 502, message }) if message == EMPTY_INCOMPLETE_ERROR
        ));

        let full = full_to_events_checked(&empty["response"], true);
        assert!(matches!(
            full.last(),
            Some(Event::Error { status: 502, message }) if message == EMPTY_INCOMPLETE_ERROR
        ));

        // Guarded cases stay normal Finish events even when enabled.
        for (label, ev, expected) in [
            (
                "content_filter",
                incomplete_event(Some("content_filter"), json!({"output_tokens": 0}), json!([])),
                Finish::Filter,
            ),
            (
                "interrupted",
                incomplete_event(Some("interrupted"), json!({"output_tokens": 0}), json!([])),
                Finish::Stop,
            ),
            ("cancelled", incomplete_event(Some("cancelled"), json!({"output_tokens": 0}), json!([])), Finish::Stop),
            ("missing_usage", incomplete_event(None, Value::Null, json!([])), Finish::Stop),
            ("nonzero_tokens", incomplete_event(None, json!({"output_tokens": 5}), json!([])), Finish::Stop),
            (
                "nonzero_reasoning",
                incomplete_event(
                    None,
                    json!({"output_tokens": 0, "output_tokens_details": {"reasoning_tokens": 3}}),
                    json!([]),
                ),
                Finish::Stop,
            ),
            (
                "nonempty_output",
                incomplete_event(None, json!({"output_tokens": 0}), json!([{"type": "message", "content": []}])),
                Finish::Stop,
            ),
        ] {
            let mut p = Parser::default();
            p.set_reject_empty_incomplete(true);
            let mut out = Vec::new();
            p.feed_event(None, "", Some(&ev), &mut out);
            assert!(matches!(out.last(), Some(Event::Finish(f)) if *f == expected), "{label}: {out:?}");
        }

        // Prior output (stream delta, fast passthrough delta, output_item.done) or explicit opt-out stays Finish.
        let mut p_delta = Parser::default();
        p_delta.set_reject_empty_incomplete(true);
        let mut out = Vec::new();
        p_delta.feed_event(
            None,
            "",
            Some(&json!({"type":"response.output_text.delta","output_index":0,"delta":"hi"})),
            &mut out,
        );
        p_delta.feed_event(None, "", Some(&empty), &mut out);
        assert!(matches!(out.last(), Some(Event::Finish(Finish::Stop))));

        let mut p_fast = Parser::default();
        p_fast.set_reject_empty_incomplete(true);
        let mut out = Vec::new();
        p_fast.note_fast_text_delta(Some(0), 0, Some("msg_1"), true);
        p_fast.feed_event(None, "", Some(&empty), &mut out);
        assert!(matches!(out.last(), Some(Event::Finish(Finish::Stop))));

        let mut p_done = Parser::default();
        p_done.set_reject_empty_incomplete(true);
        let mut out = Vec::new();
        p_done.feed_event(
            None,
            "",
            Some(&json!({"type":"response.output_item.done","output_index":0,"item":{"type":"web_search_call"}})),
            &mut out,
        );
        p_done.feed_event(None, "", Some(&empty), &mut out);
        assert!(matches!(out.last(), Some(Event::Finish(Finish::Stop))));

        let mut p_allowed = Parser::default();
        p_allowed.set_reject_empty_incomplete(true);
        p_allowed.set_reject_empty_incomplete(false);
        let mut out = Vec::new();
        p_allowed.feed_event(None, "", Some(&empty), &mut out);
        assert!(matches!(out.last(), Some(Event::Finish(Finish::Stop))));
    }

    #[test]
    fn policy_and_request_fault_codes_classify_as_400_across_failed_and_error_events() {
        for code in [
            "cyber_policy",
            "cyber_policy_violation",
            "bio_policy",
            "misalignment_policy_violation",
            "content_policy_violation",
            "image_content_policy_violation",
            "previous_response_not_found",
            "invalid_value",
            "unsupported_value",
            "message_too_big",
            "string_above_max_length",
        ] {
            let mut p = Parser::default();
            let mut out = Vec::new();
            let ev = json!({
                "type": "response.failed",
                "response": {"status": "failed", "error": {"code": code, "message": "   "}}
            });
            p.feed_event(None, "", Some(&ev), &mut out);
            assert!(
                matches!(out.last(), Some(Event::Error { status: 400, message }) if message == code),
                "{code}: {out:?}"
            );
        }

        // Typeless invalid_request, nested status, and bare string errors.
        let mut p = Parser::default();
        let mut out = Vec::new();
        p.feed_event(
            None,
            "",
            Some(&json!({"type": "response.failed", "response": {"error": {"type": "invalid_request", "message": "bad"}}})),
            &mut out,
        );
        assert!(matches!(out.last(), Some(Event::Error { status: 400, message }) if message == "bad"));

        out.clear();
        p.feed_event(
            None,
            "",
            Some(&json!({"type": "response.failed", "response": {"error": {"status": 429, "message": "limit"}}})),
            &mut out,
        );
        assert!(matches!(out.last(), Some(Event::Error { status: 429, message }) if message == "limit"));

        out.clear();
        p.feed_event(None, "", Some(&json!({"type": "error", "error": "plain failure"})), &mut out);
        assert!(matches!(out.last(), Some(Event::Error { status: 500, message }) if message == "plain failure"));

        // Explicit unknown/auth_unavailable code keeps its own 500 classification even when
        // paired with type=invalid_request_error (matches diagnostic & failover behavior).
        out.clear();
        p.feed_event(
            None,
            "",
            Some(&json!({"type": "response.failed", "response": {"error": {"code": "auth_unavailable", "type": "invalid_request_error", "message": "expired"}}})),
            &mut out,
        );
        assert!(matches!(out.last(), Some(Event::Error { status: 500, message }) if message == "expired"));

        // Cloudflare 1010 and Devin policy refusals emit unauthorized_client on Responses streams.
        assert_eq!(error_code_for(403, "error code: 1010"), "unauthorized_client");
        assert_eq!(error_code_for(403, "permission_denied: blocked by our content policy"), "unauthorized_client");
        assert_eq!(error_code_for(403, "forbidden"), "invalid_api_key");
    }

    #[test]
    fn refusal_deltas_and_completed_only_messages_emit_once_without_duplication() {
        // 1. response.refusal.delta emits text and does not duplicate on output_item.done / response.completed.
        let mut p = Parser::default();
        let mut out = Vec::new();
        p.feed_event(
            None,
            "",
            Some(&json!({"type": "response.refusal.delta", "output_index": 0, "item_id": "msg_r", "delta": "Cannot help"})),
            &mut out,
        );
        p.feed_event(
            None,
            "",
            Some(&json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"id": "msg_r", "type": "message", "content": [{"type": "refusal", "refusal": "Cannot help"}]}
            })),
            &mut out,
        );
        p.feed_event(
            None,
            "",
            Some(&json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [{"id": "msg_r", "type": "message", "content": [{"type": "refusal", "refusal": "Cannot help"}]}]
                }
            })),
            &mut out,
        );
        let texts: Vec<&str> =
            out.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect();
        assert_eq!(texts, vec!["Cannot help"]);

        // 2. Terminal response.completed recovers unstreamed message text & refusal.
        let mut p2 = Parser::default();
        let mut out2 = Vec::new();
        p2.feed_event(
            None,
            "",
            Some(&json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [{
                        "id": "msg_1",
                        "type": "message",
                        "content": [
                            {"type": "output_text", "text": "Final answer"},
                            {"type": "refusal", "refusal": "Policy note"}
                        ]
                    }]
                }
            })),
            &mut out2,
        );
        let texts2: Vec<&str> =
            out2.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect();
        assert_eq!(texts2, vec!["Final answer", "Policy note"]);

        // 3. Shifted output_index with matching item_id never duplicates streamed text.
        let mut p3 = Parser::default();
        let mut out3 = Vec::new();
        p3.feed_event(
            None,
            "",
            Some(&json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_shift", "delta": "Hello"})),
            &mut out3,
        );
        p3.feed_event(
            None,
            "",
            Some(&json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [{"id": "msg_shift", "type": "message", "content": [{"type": "output_text", "text": "Hello"}]}]
                }
            })),
            &mut out3,
        );
        let texts3: Vec<&str> =
            out3.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect();
        assert_eq!(texts3, vec!["Hello"]);

        // 4. Non-streaming full_to_events emits refusal content too.
        let full = full_to_events(&json!({
            "id": "resp_1",
            "status": "completed",
            "output": [{"type": "message", "content": [{"type": "refusal", "refusal": "Refused"}]}]
        }));
        let full_texts: Vec<&str> =
            full.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect();
        assert_eq!(full_texts, vec!["Refused"]);

        // 5. Empty output_item.done does not suppress later terminal text; repeated completed + done emits once.
        let mut p5 = Parser::default();
        let mut out5 = Vec::new();
        p5.feed_event(
            None,
            "",
            Some(&json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "m5", "type": "message", "content": []}})),
            &mut out5,
        );
        let term5 = json!({
            "type": "response.completed",
            "response": {"status": "completed", "output": [{"id": "m5", "type": "message", "content": [{"type": "output_text", "text": "Recovered"}]}]}
        });
        p5.feed_event(None, "", Some(&term5), &mut out5);
        let done5 = json!({"type": "response.done", "response": term5["response"]});
        p5.feed_event(None, "", Some(&done5), &mut out5);
        let texts5: Vec<&str> =
            out5.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect();
        assert_eq!(texts5, vec!["Recovered"]);

        // 6. Partial content_index streaming + shifted index with second unstreamed message.
        let mut p6 = Parser::default();
        let mut out6 = Vec::new();
        p6.feed_event(
            None,
            "",
            Some(&json!({"type": "response.output_text.delta", "output_index": 1, "content_index": 0, "item_id": "msg_a", "delta": "A0"})),
            &mut out6,
        );
        p6.feed_event(
            None,
            "",
            Some(&json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [
                        {"id": "msg_a", "type": "message", "content": [{"type": "output_text", "text": "A0"}, {"type": "output_text", "text": "A1"}]},
                        {"id": "msg_b", "type": "message", "content": [{"type": "output_text", "text": "B0"}]}
                    ]
                }
            })),
            &mut out6,
        );
        let texts6: Vec<&str> =
            out6.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect();
        assert_eq!(texts6, vec!["A0", "A1", "B0"]);

        // 7. Fast-path passthrough text delta deduplicates by item_id even on shifted output_index.
        let mut p7 = Parser::default();
        assert!(crate::formats::observe_fast_passthrough_text_delta(
            crate::ir::Format::Responses,
            Some("response.output_text.delta"),
            r#"{"type":"response.output_text.delta","item_id":"msg_fast","output_index":1,"content_index":0,"delta":"Fast"}"#,
            &mut p7,
        ));
        let mut out7 = Vec::new();
        p7.feed_event(
            None,
            "",
            Some(&json!({
                "type": "response.completed",
                "response": {"status": "completed", "output": [{"id": "msg_fast", "type": "message", "content": [{"type": "output_text", "text": "Fast"}]}]}
            })),
            &mut out7,
        );
        assert!(
            out7.iter().all(|e| !matches!(e, Event::Text(_))),
            "fast-path item_id must suppress duplicate: {out7:?}"
        );

        // 8. Keyed delta (`item_id: "m1"`, `output_index: 0`) followed by id-less response.completed (codex_sse_ok shape)
        // must emit text once, not twice.
        let mut p8 = Parser::default();
        let mut out8 = Vec::new();
        p8.feed_event(
            None,
            "",
            Some(&json!({"type": "response.output_text.delta", "item_id": "m1", "output_index": 0, "content_index": 0, "delta": "ok"})),
            &mut out8,
        );
        p8.feed_event(
            None,
            "",
            Some(&json!({
                "type": "response.completed",
                "response": {"status": "completed", "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}]}
            })),
            &mut out8,
        );
        let texts8: Vec<&str> =
            out8.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect();
        assert_eq!(texts8, vec!["ok"]);

        // 9. One unkeyed delta (no output_index, no item_id) covers message 0 without dropping message 1.
        let mut p9 = Parser::default();
        let mut out9 = Vec::new();
        p9.feed_event(None, "", Some(&json!({"type": "response.output_text.delta", "delta": "first"})), &mut out9);
        p9.feed_event(
            None,
            "",
            Some(&json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [
                        {"id": "m0", "type": "message", "content": [{"type": "output_text", "text": "first"}]},
                        {"id": "m1", "type": "message", "content": [{"type": "output_text", "text": "second"}]}
                    ]
                }
            })),
            &mut out9,
        );
        let texts9: Vec<&str> =
            out9.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect();
        assert_eq!(texts9, vec!["first", "second"]);

        // 10. Unkeyed delta followed by `[reasoning, m0, m1]` covers `m0` (first message) without dropping `m1`.
        let mut p10 = Parser::default();
        let mut out10 = Vec::new();
        p10.feed_event(None, "", Some(&json!({"type": "response.output_text.delta", "delta": "m0-text"})), &mut out10);
        p10.feed_event(
            None,
            "",
            Some(&json!({"type": "response.output_item.done", "output_index": 1, "item": {"id": "m0", "type": "message", "content": [{"type": "output_text", "text": "m0-text"}]}})),
            &mut out10,
        );
        p10.feed_event(
            None,
            "",
            Some(&json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [
                        {"id": "rs_0", "type": "reasoning", "summary": []},
                        {"id": "m0", "type": "message", "content": [{"type": "output_text", "text": "m0-text"}]},
                        {"id": "m1", "type": "message", "content": [{"type": "output_text", "text": "m1-text"}]}
                    ]
                }
            })),
            &mut out10,
        );
        let texts10: Vec<&str> =
            out10.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect();
        assert_eq!(texts10, vec!["m0-text", "m1-text"]);
    }
}
