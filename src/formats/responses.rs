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

    for t in v["tools"].as_array().into_iter().flatten() {
        match t["type"].as_str() {
            Some("function") => req.tools.push(Tool {
                name: t["name"].as_str().unwrap_or_default().to_string(),
                description: t["description"].as_str().unwrap_or_default().to_string(),
                parameters: super::chat::params_or_empty(&t["parameters"]),
            }),
            Some("custom") => {
                let name = t["name"].as_str().unwrap_or_default().to_string();
                req.custom_tools.push(name.clone());
                let mut description = t["description"].as_str().unwrap_or_default().to_string();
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
            _ => {}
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
                        item.get("namespace").is_none_or(Value::is_null)
                            && matches!(item.get("type").and_then(Value::as_str), None | Some("function" | "custom"))
                    })
                    .filter_map(|item| item["name"].as_str().filter(|n| !n.is_empty()).map(String::from))
                    .collect();
                if tools.is_empty() {
                    ToolChoice::None
                } else {
                    ToolChoice::Allowed { required: mode == "required", tools }
                }
            }
        }
        Value::Object(o) => {
            o.get("name").and_then(Value::as_str).map(|n| ToolChoice::Tool(n.to_string())).unwrap_or_default()
        }
        _ => ToolChoice::Auto,
    };

    match &v["input"] {
        Value::String(s) => req.messages.push(Message { role: Role::User, parts: vec![Part::Text(s.clone())] }),
        Value::Array(items) => parse_items(items, &mut req),
        _ => {}
    }
    Ok(req)
}

pub fn parse_items(items: &[Value], req: &mut Request) {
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
                            parts: content_parts(&it["content"]),
                        });
                    }
                    continue;
                }
                let parts = content_parts(&it["content"]);
                let role = if role == "assistant" { Role::Assistant } else { Role::User };
                req.messages.push(Message { role, parts });
            }
            "function_call" => req.messages.push(Message {
                role: Role::Assistant,
                parts: vec![Part::ToolCall {
                    id: it["call_id"].as_str().unwrap_or_default().to_string(),
                    name: it["name"].as_str().unwrap_or_default().to_string(),
                    args: args_string(&it["arguments"]),
                    sig: None,
                }],
            }),
            "custom_tool_call" => req.messages.push(Message {
                role: Role::Assistant,
                parts: vec![Part::ToolCall {
                    id: it["call_id"].as_str().unwrap_or_default().to_string(),
                    name: it["name"].as_str().unwrap_or_default().to_string(),
                    args: json!({ "input": it["input"].as_str().unwrap_or_default() }).to_string(),
                    sig: None,
                }],
            }),
            "function_call_output" | "custom_tool_call_output" => {
                let content = match &it["output"] {
                    Value::String(s) => vec![Part::Text(s.clone())],
                    Value::Array(_) => content_parts(&it["output"]),
                    Value::Object(_) => {
                        let parsed = content_parts(&Value::Array(vec![it["output"].clone()]));
                        if parsed.is_empty() { vec![Part::Text(it["output"].to_string())] } else { parsed }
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
}

fn content_parts(v: &Value) -> Vec<Part> {
    match v {
        Value::String(s) => vec![Part::Text(s.clone())],
        Value::Array(items) => items
            .iter()
            .flat_map(|c| {
                let part = match c["type"].as_str() {
                    Some("input_text") | Some("output_text") | Some("text") => {
                        c["text"].as_str().map(|t| Part::Text(t.to_string()))
                    }
                    Some("refusal") => c["refusal"].as_str().map(|t| Part::Text(t.to_string())),
                    Some("input_image") => c["image_url"].as_str().map(|u| Part::Image(Image::from_url(u))),
                    Some("input_file") => {
                        let filename = c["filename"].as_str().filter(|s| !s.is_empty()).map(String::from);
                        if let Some(data) = c["file_data"].as_str() {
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
                let mut parts: Vec<Part> = part.into_iter().collect();
                if !parts.is_empty() && c["prompt_cache_breakpoint"]["mode"] == "explicit" {
                    parts.push(Part::CacheBreakpoint(c["prompt_cache_breakpoint"].clone()));
                }
                parts
            })
            .collect(),
        _ => vec![],
    }
}

// ----------------------------------------------------------------- request out

pub struct BuildOpts {
    /// ChatGPT Codex backend rejects sampling / length parameters.
    pub chatgpt_backend: bool,
    /// Backend understands freeform `custom` tools (else they become functions taking `input`).
    pub custom_tools: bool,
    /// Ask for medium reasoning when the client didn't say (Codex models always reason).
    pub default_reasoning: bool,
}

fn input_file_part(doc: &Document) -> Option<Value> {
    match doc {
        Document::Base64 { .. } => {
            let file_data = doc.data_url()?;
            Some(super::object([
                ("type", "input_file".into()),
                ("filename", doc.default_filename().into()),
                ("file_data", file_data.into()),
            ]))
        }
        Document::Url { url, .. } if url.starts_with("http://") || url.starts_with("https://") => {
            Some(super::object([("type", "input_file".into()), ("file_url", url.as_str().into())]))
        }
        Document::Url { .. } => None,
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
    for m in &req.messages {
        let mut content = Vec::new();
        let flush = |content: &mut Vec<Value>, input: &mut Vec<Value>| {
            if !content.is_empty() {
                let role = match m.role {
                    Role::System => "system",
                    Role::Developer => "developer",
                    Role::Assistant => "assistant",
                    Role::User => "user",
                };
                input.push(super::object([
                    ("type", "message".into()),
                    ("role", role.into()),
                    ("content", Value::Array(std::mem::take(content))),
                ]));
            }
        };
        for p in &m.parts {
            match p {
                Part::Text(t) => {
                    let ty = if m.role == Role::Assistant { "output_text" } else { "input_text" };
                    content.push(json!({ "type": ty, "text": t }));
                }
                Part::Image(i) if m.role == Role::User => {
                    content.push(super::object([("type", "input_image".into()), ("image_url", i.to_url().into())]));
                }
                Part::Document(d) if m.role == Role::User => {
                    if let Some(part) = input_file_part(d) {
                        content.push(part);
                    }
                }
                Part::CacheBreakpoint(metadata) => super::mark_openai_breakpoint(&mut content, metadata),
                Part::Reasoning { text, sig: Some(sig @ Sig::Codex { .. }) } => {
                    flush(&mut content, &mut input);
                    let summary: Vec<Value> =
                        if text.is_empty() { vec![] } else { vec![json!({ "type": "summary_text", "text": text })] };
                    input.push(super::object([
                        ("type", "reasoning".into()),
                        ("summary", Value::Array(summary)),
                        ("encrypted_content", sig_to_encrypted(sig).into()),
                    ]));
                }
                Part::ToolCall { id, name, args, .. } => {
                    flush(&mut content, &mut input);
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
                    flush(&mut content, &mut input);
                    let ty = if custom_calls.contains(id) { "custom_tool_call_output" } else { "function_call_output" };
                    let media: Vec<Value> = c
                        .iter()
                        .filter_map(|p| match p {
                            Part::Image(i) => {
                                Some(super::object([("type", "input_image".into()), ("image_url", i.to_url().into())]))
                            }
                            Part::Document(d) => input_file_part(d),
                            _ => None,
                        })
                        .collect();
                    let output = if super::has_openai_breakpoints(c) {
                        let mut content = Vec::new();
                        for part in c {
                            match part {
                                Part::Text(text) => content.push(json!({"type": "input_text", "text": text})),
                                Part::Image(image) => content.push(super::object([
                                    ("type", "input_image".into()),
                                    ("image_url", image.to_url().into()),
                                ])),
                                Part::Document(doc) => {
                                    if let Some(item) = input_file_part(doc) {
                                        content.push(item);
                                    }
                                }
                                Part::CacheBreakpoint(metadata) => {
                                    super::mark_openai_breakpoint(&mut content, metadata)
                                }
                                _ => {}
                            }
                        }
                        Value::Array(content)
                    } else if media.is_empty() {
                        Value::String(parts_text(c))
                    } else {
                        let mut arr =
                            vec![super::object([("type", "input_text".into()), ("text", parts_text(c).into())])];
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
        flush(&mut content, &mut input);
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
    _content_index: Option<u64>,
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

#[derive(Default)]
pub struct Parser {
    started: bool,
    had_args: HashSet<usize>,
    custom: HashSet<usize>,
    reasoning_parts: HashMap<usize, u64>,
    text_seen: HashSet<usize>,
    refusal_seen: HashSet<usize>,
    seen_text_ids: HashSet<String>,
    seen_refusal_ids: HashSet<String>,
    done_messages: HashSet<usize>,
    done_message_ids: HashSet<String>,
    produced_output: bool,
    reject_empty_incomplete: bool,
}

impl Parser {
    pub(crate) fn append_passthrough_text_delta(&mut self, data: &str, aggregate: &mut Aggregate) -> bool {
        let Some(delta) = passthrough_text_delta(data) else { return false };
        self.text_seen.insert(delta.output_index.unwrap_or_default() as usize);
        if let Some(id) = delta.item_id.as_ref().filter(|s| !s.is_empty()) {
            self.seen_text_ids.insert(id.as_cow().into_owned());
        }
        if !delta.delta.is_empty() {
            self.produced_output = true;
            if !matches!(aggregate.parts.last(), Some(Part::Text(_))) {
                aggregate.parts.push(Part::Text(String::new()));
            }
            if let Some(Part::Text(text)) = aggregate.parts.last_mut() {
                delta.delta.append_to(text);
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
    v.as_u64().and_then(|s| u16::try_from(s).ok()).filter(|s| (400..=599).contains(s))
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
    fn note_fast_text_delta(&mut self, output_index: usize, item_id: Option<&str>, non_empty: bool) {
        self.text_seen.insert(output_index);
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            self.seen_text_ids.insert(id.to_string());
        }
        if non_empty {
            self.produced_output = true;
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
            "response.output_text.delta" => {
                self.text_seen.insert(idx);
                if let Some(id) = v["item_id"].as_str().filter(|s| !s.is_empty()) {
                    self.seen_text_ids.insert(id.to_string());
                }
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.produced_output = true;
                    out.push(Event::Text(d.to_string()));
                }
            }
            "response.refusal.delta" => {
                self.refusal_seen.insert(idx);
                if let Some(id) = v["item_id"].as_str().filter(|s| !s.is_empty()) {
                    self.seen_refusal_ids.insert(id.to_string());
                }
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.produced_output = true;
                    out.push(Event::Text(d.to_string()));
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
                        let item_id = item["id"].as_str().filter(|s| !s.is_empty());
                        let had_text =
                            self.text_seen.contains(&idx) || item_id.is_some_and(|id| self.seen_text_ids.contains(id));
                        let had_refusal = self.refusal_seen.contains(&idx)
                            || item_id.is_some_and(|id| self.seen_refusal_ids.contains(id));
                        self.done_messages.insert(idx);
                        if let Some(id) = item_id {
                            self.done_message_ids.insert(id.to_string());
                        }
                        for c in item["content"].as_array().into_iter().flatten() {
                            if c["type"].as_str() == Some("refusal") {
                                if !had_refusal && let Some(t) = c["refusal"].as_str().filter(|t| !t.is_empty()) {
                                    out.push(Event::Text(t.to_string()));
                                }
                            } else if !had_text && let Some(t) = c["text"].as_str().filter(|t| !t.is_empty()) {
                                out.push(Event::Text(t.to_string()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                let r = &v["response"];
                if r["status"] != "failed" {
                    // Recover message text/refusal supplied only on the terminal snapshot when
                    // an upstream omitted item-level SSE deltas and output_item.done frames.
                    for (i, item) in r["output"].as_array().into_iter().flatten().enumerate() {
                        if item["type"].as_str() != Some("message") {
                            continue;
                        }
                        let item_id = item["id"].as_str().filter(|s| !s.is_empty());
                        if self.done_messages.contains(&i)
                            || item_id.is_some_and(|id| self.done_message_ids.contains(id))
                        {
                            continue;
                        }
                        let had_text =
                            self.text_seen.contains(&i) || item_id.is_some_and(|id| self.seen_text_ids.contains(id));
                        let had_refusal = self.refusal_seen.contains(&i)
                            || item_id.is_some_and(|id| self.seen_refusal_ids.contains(id));
                        for c in item["content"].as_array().into_iter().flatten() {
                            if c["type"].as_str() == Some("refusal") {
                                if !had_refusal && let Some(t) = c["refusal"].as_str().filter(|t| !t.is_empty()) {
                                    self.produced_output = true;
                                    out.push(Event::Text(t.to_string()));
                                }
                            } else if !had_text && let Some(t) = c["text"].as_str().filter(|t| !t.is_empty()) {
                                self.produced_output = true;
                                out.push(Event::Text(t.to_string()));
                            }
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
                for c in item["content"].as_array().into_iter().flatten() {
                    if c["type"].as_str() == Some("refusal") {
                        if let Some(t) = c["refusal"].as_str().filter(|t| !t.is_empty()) {
                            out.push(Event::Text(t.to_string()));
                        }
                    } else if let Some(t) = c["text"].as_str() {
                        out.push(Event::Text(t.to_string()));
                    }
                }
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
    Reasoning { id: String, text: String, sig: Option<Sig> },
    Message { id: String, text: String },
    Tool { key: usize, id: String, call_id: String, name: String, args: String, custom: bool },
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
            Item::Message { id, text } => {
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
                super::object([
                    ("id", id.into()),
                    ("type", "message".into()),
                    ("status", "completed".into()),
                    ("role", "assistant".into()),
                    ("content", Value::Array(vec![part])),
                ])
            }
            Item::Tool { id, call_id, name, args, custom, .. } => {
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
                super::object([
                    ("id", id.into()),
                    ("type", kind.into()),
                    ("status", "completed".into()),
                    ("call_id", call_id.into()),
                    ("name", name.into()),
                    (field, content.into()),
                ])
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

    fn ensure_message(&mut self, mut out: Option<&mut Vec<Frame>>) {
        if !matches!(self.item, Item::Message { .. }) {
            self.close(out.as_deref_mut());
            let id = new_id("msg_");
            if let Some(out) = out {
                let idx = self.index();
                self.emit(
                    "response.output_item.added",
                    json!({ "output_index": idx, "item": { "id": id, "type": "message", "status": "in_progress", "role": "assistant", "content": [] } }),
                    out,
                );
                self.emit(
                    "response.content_part.added",
                    json!({ "item_id": id, "output_index": idx, "content_index": 0, "part": { "type": "output_text", "text": "", "annotations": [] } }),
                    out,
                );
            }
            self.item = Item::Message { id, text: String::new() };
        }
    }

    fn open_tool(&mut self, key: usize, call_id: &str, name: &str, mut out: Option<&mut Vec<Frame>>) {
        self.close(out.as_deref_mut());
        let custom = self.custom.contains(name);
        let id = new_id(if custom { "ctc_" } else { "fc_" });
        if let Some(out) = out {
            let item = if custom {
                json!({ "id": id, "type": "custom_tool_call", "status": "in_progress", "call_id": call_id, "name": name, "input": "" })
            } else {
                json!({ "id": id, "type": "function_call", "status": "in_progress", "call_id": call_id, "name": name, "arguments": "" })
            };
            self.emit("response.output_item.added", json!({ "output_index": self.index(), "item": item }), out);
        }
        self.item =
            Item::Tool { key, id, call_id: call_id.to_owned(), name: name.to_owned(), args: String::new(), custom };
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

/// Request parameters echoed back on the response object.
fn request_echo(req: &Request) -> Value {
    json!({
        "parallel_tool_calls": req.parallel_tool_calls.unwrap_or(true),
        "tool_choice": match &req.tool_choice {
            ToolChoice::Auto => json!("auto"),
            ToolChoice::None => json!("none"),
            ToolChoice::Required => json!("required"),
            ToolChoice::Tool(n) => json!({ "type": "function", "name": n }),
            ToolChoice::Allowed { required, tools } => json!({
                "type": "allowed_tools",
                "mode": if *required { "required" } else { "auto" },
                "tools": tools.iter().map(|n| json!({ "type": "function", "name": n })).collect::<Vec<_>>(),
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
                self.ensure_message(Some(out));
                let idx = self.index();
                if let Item::Message { id, text } = &mut self.item {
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
                r.ensure_message(None);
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
        p_fast.note_fast_text_delta(0, Some("msg_1"), true);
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
    }
}
