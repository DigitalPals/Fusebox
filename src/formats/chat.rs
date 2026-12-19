//! OpenAI Chat Completions.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{Frame, StreamParser, StreamRenderer, args_string, text_of};
use crate::ir::*;

// ------------------------------------------------------------------ request in

pub fn parse_request(v: &Value) -> Result<Request, String> {
    let mut req = Request {
        include_usage: v["stream_options"]["include_usage"].as_bool().unwrap_or(false),
        max_tokens: v["max_completion_tokens"].as_u64().or_else(|| v["max_tokens"].as_u64()),
        temperature: v["temperature"].as_f64(),
        top_p: v["top_p"].as_f64(),
        parallel_tool_calls: v["parallel_tool_calls"].as_bool(),
        verbosity: v["verbosity"].as_str().map(String::from),
        service_tier: v["service_tier"].as_str().map(String::from),
        ..Default::default()
    };
    match &v["stop"] {
        Value::String(s) => req.stop.push(s.clone()),
        Value::Array(a) => req.stop.extend(a.iter().filter_map(|s| s.as_str().map(String::from))),
        _ => {}
    }
    if let Some(effort) = v["reasoning_effort"].as_str() {
        req.reasoning =
            Some(Reasoning { effort: Some(effort.to_string()), disabled: effort == "none", ..Default::default() });
    }
    req.response_format = match v["response_format"]["type"].as_str() {
        Some("json_object") => Some(ResponseFormat::JsonObject),
        Some("json_schema") => {
            let js = &v["response_format"]["json_schema"];
            Some(ResponseFormat::JsonSchema {
                name: js["name"].as_str().unwrap_or("response").to_string(),
                schema: js["schema"].clone(),
                strict: js["strict"].as_bool().unwrap_or(false),
            })
        }
        _ => None,
    };

    let messages = v["messages"].as_array().ok_or("`messages` must be an array")?;
    for m in messages {
        match m["role"].as_str().unwrap_or("user") {
            "system" | "developer" => {
                if req.messages.is_empty() {
                    let role = if m["role"] == "developer" { Role::Developer } else { Role::System };
                    super::parse_openai_system(&m["content"], role, &mut req);
                } else {
                    req.messages.push(Message {
                        role: if m["role"] == "developer" { Role::Developer } else { Role::System },
                        parts: content_parts(&m["content"])?,
                    });
                }
            }
            "assistant" => {
                let mut parts = Vec::new();
                for key in ["reasoning_content", "reasoning"] {
                    if let Some(r) = m[key].as_str().filter(|s| !s.is_empty()) {
                        parts.push(Part::Reasoning { text: r.to_string(), sig: None });
                        break;
                    }
                }
                let content = content_parts(&m["content"])?;
                if super::has_openai_breakpoints(&content) {
                    parts.extend(content);
                } else {
                    let text = text_of(&m["content"]);
                    if !text.is_empty() {
                        parts.push(Part::Text(text));
                    }
                }
                for tc in m["tool_calls"].as_array().into_iter().flatten() {
                    let f = &tc["function"];
                    parts.push(Part::ToolCall {
                        id: tc["id"].as_str().unwrap_or_default().to_string(),
                        name: f["name"].as_str().unwrap_or_default().to_string(),
                        args: args_string(&f["arguments"]),
                        sig: None,
                    });
                }
                req.messages.push(Message { role: Role::Assistant, parts });
            }
            "tool" | "function" => {
                let id = m["tool_call_id"].as_str().or_else(|| m["name"].as_str()).unwrap_or_default();
                req.messages.push(Message {
                    role: Role::User,
                    parts: vec![Part::ToolResult {
                        id: id.to_string(),
                        name: m["name"].as_str().map(String::from),
                        content: content_parts(&m["content"])?,
                        is_error: false,
                    }],
                });
            }
            _ => req.messages.push(Message { role: Role::User, parts: content_parts(&m["content"])? }),
        }
    }
    for t in v["tools"].as_array().into_iter().flatten() {
        let f = if t["type"] == "function" { &t["function"] } else { t };
        if let Some(name) = f["name"].as_str() {
            req.tools.push(Tool {
                name: name.to_string(),
                description: f["description"].as_str().unwrap_or_default().to_string(),
                parameters: params_or_empty(&f["parameters"]),
            });
        }
    }
    req.tool_choice = match &v["tool_choice"] {
        Value::String(s) if s == "none" => ToolChoice::None,
        Value::String(s) if s == "required" => ToolChoice::Required,
        Value::Object(o) if o.get("type").and_then(Value::as_str) == Some("allowed_tools") => {
            let cfg = o.get("allowed_tools").filter(|v| v.is_object()).unwrap_or(&v["tool_choice"]);
            let mode = cfg["mode"].as_str().unwrap_or("auto");
            if mode == "none" {
                ToolChoice::None
            } else {
                let tools: Vec<String> = cfg["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| {
                        item["function"]["name"]
                            .as_str()
                            .or_else(|| item["name"].as_str())
                            .filter(|n| !n.is_empty())
                            .map(String::from)
                    })
                    .collect();
                if tools.is_empty() {
                    ToolChoice::None
                } else {
                    ToolChoice::Allowed { required: mode == "required", tools }
                }
            }
        }
        Value::Object(o) => o
            .get("function")
            .and_then(|f| f["name"].as_str())
            .map(|n| ToolChoice::Tool(n.to_string()))
            .unwrap_or_default(),
        _ => ToolChoice::Auto,
    };
    Ok(req)
}

pub(crate) fn params_or_empty(v: &Value) -> Value {
    if v.is_object() { v.clone() } else { json!({ "type": "object", "properties": {} }) }
}

fn content_parts(v: &Value) -> Result<Vec<Part>, String> {
    match v {
        Value::String(s) => Ok(vec![Part::Text(s.clone())]),
        Value::Array(items) => {
            let mut out = Vec::new();
            for it in items {
                let part = match it["type"].as_str() {
                    Some("text") | Some("input_text") => it["text"].as_str().map(|t| Part::Text(t.to_string())),
                    Some("image_url") => it["image_url"]["url"]
                        .as_str()
                        .or_else(|| it["image_url"].as_str())
                        .map(|url| Part::Image(Image::from_url(url))),
                    Some("input_audio") => Some(Part::Audio(Audio::from_openai_part(it).ok_or_else(|| {
                        "invalid `input_audio` content part: missing audio data or `audio_url`".to_string()
                    })?)),
                    Some(kind @ ("video_url" | "input_video")) => {
                        return Err(format!(
                            "unsupported content part type `{kind}`: target does not support video inputs"
                        ));
                    }
                    Some("file") => {
                        let f = &it["file"];
                        let filename = f["filename"].as_str().filter(|s| !s.is_empty()).map(String::from);
                        f["file_data"].as_str().and_then(|d| Document::from_file_data(d, filename)).map(Part::Document)
                    }
                    _ => it.as_str().map(|t| Part::Text(t.to_string())),
                };
                if let Some(p) = part {
                    out.push(p);
                    if it["prompt_cache_breakpoint"]["mode"] == "explicit" {
                        out.push(Part::CacheBreakpoint(it["prompt_cache_breakpoint"].clone()));
                    }
                }
            }
            Ok(out)
        }
        Value::Null => Ok(vec![]),
        other => Ok(vec![Part::Text(other.to_string())]),
    }
}

/// Adapt translated requests for an explicitly configured strict local template.
/// Native Chat bodies and the default OpenAI translation retain their boundaries.
pub(crate) fn normalize_strict_template(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else { return };
    let mut system: Option<Value> = None;
    let mut turns: Vec<Value> = Vec::new();
    for mut message in std::mem::take(messages) {
        match message["role"].as_str() {
            Some("system" | "developer") => {
                if let Some(system) = &mut system {
                    append_content(&mut system["content"], message["content"].take());
                } else {
                    message["role"] = "system".into();
                    system = Some(message);
                }
            }
            Some("user" | "assistant") if turns.last().is_some_and(|last| last["role"] == message["role"]) => {
                let last = turns.last_mut().unwrap();
                append_content(&mut last["content"], message["content"].take());
                if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                    if !last["tool_calls"].is_array() {
                        last["tool_calls"] = json!([]);
                    }
                    last["tool_calls"].as_array_mut().unwrap().append(calls);
                }
            }
            _ => turns.push(message),
        }
    }
    if let Some(system) = system {
        turns.insert(0, system);
    }
    *messages = turns;
}

fn append_content(left: &mut Value, right: Value) {
    if right.is_null() {
        return;
    }
    if left.is_null() {
        *left = right;
        return;
    }
    if let (Value::String(left), Value::String(right)) = (&mut *left, &right) {
        left.push_str("\n\n");
        left.push_str(right);
        return;
    }
    let blocks = |content| match content {
        Value::String(text) => vec![json!({"type":"text","text":text})],
        Value::Array(blocks) => blocks,
        other => vec![other],
    };
    let mut combined = blocks(left.take());
    let right = blocks(right);
    if !combined.is_empty() && !right.is_empty() {
        combined.push(json!({"type":"text","text":"\n\n"}));
    }
    combined.extend(right);
    *left = Value::Array(combined);
}

// ----------------------------------------------------------------- request out

fn image_part(image: &Image) -> Value {
    super::object([("type", "image_url".into()), ("image_url", super::object([("url", image.to_url().into())]))])
}

fn audio_part(audio: &Audio) -> Value {
    match audio {
        Audio::Base64 { format, data } => super::object([
            ("type", "input_audio".into()),
            ("input_audio", super::object([("data", data.as_str().into()), ("format", format.as_str().into())])),
        ]),
        Audio::Url(url) => super::object([("type", "input_audio".into()), ("audio_url", url.as_str().into())]),
    }
}

/// Chat Completions upstreams in Fusebox are Kimi and Compat endpoints, which do not
/// reliably accept OpenAI's `type: "file"` block; emit decoded plain text or a redacted
/// placeholder so attached PDFs never poison a session with 400s.
fn document_part(doc: &Document) -> Value {
    if let Some(text) = doc.decode_plain_text() {
        json!({ "type": "text", "text": text })
    } else {
        json!({ "type": "text", "text": format!("[document: {}]", doc.safe_label()) })
    }
}

pub fn build_request(req: &Request, model: &str) -> Value {
    let mut messages = Vec::new();
    for index in 0..req.system.len() {
        let role = if req.system_roles.get(&index) == Some(&Role::Developer) { "developer" } else { "system" };
        let content = if req.system_cache_blocks.contains_key(&index) {
            super::openai_system_blocks(req, index, "text")
        } else {
            Value::String(req.system[index].clone())
        };
        messages.push(super::object([("role", role.into()), ("content", content)]));
    }
    let mut pending_tool_images: Vec<Value> = Vec::new();
    let flush_pending_images = |pending: &mut Vec<Value>, messages: &mut Vec<Value>| {
        if !pending.is_empty() {
            messages.push(super::object([("role", "user".into()), ("content", Value::Array(std::mem::take(pending)))]));
        }
    };
    for m in super::openai_chat_messages(&req.messages).iter() {
        match m.role {
            Role::System | Role::Developer => {
                flush_pending_images(&mut pending_tool_images, &mut messages);
                let role = if m.role == Role::System { "system" } else { "developer" };
                messages.push(super::object([
                    ("role", role.into()),
                    ("content", Value::Array(cached_text_parts(&m.parts))),
                ]));
            }
            Role::Assistant => {
                // Responses reasoning items have no standalone Chat message.
                // Dropping their empty shell keeps subsequent tool replies valid.
                if !m
                    .parts
                    .iter()
                    .any(|part| matches!(part, Part::Text(_) | Part::Commentary(_) | Part::ToolCall { .. }))
                {
                    continue;
                }
                flush_pending_images(&mut pending_tool_images, &mut messages);
                let has_commentary = m.parts.iter().any(|p| matches!(p, Part::Commentary(_)));
                let mut text = String::new();
                for p in &m.parts {
                    match p {
                        Part::Text(t) | Part::Commentary(t) if has_commentary => super::push_separated(&mut text, t),
                        Part::Text(t) => text.push_str(t),
                        _ => {}
                    }
                }
                let calls: Vec<Value> = m
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::ToolCall { id, name, args, .. } => Some(json!({
                            "id": id, "type": "function",
                            "function": { "name": name, "arguments": if args.is_empty() { "{}" } else { args } }
                        })),
                        _ => None,
                    })
                    .collect();
                let content = if super::has_openai_breakpoints(&m.parts) {
                    Value::Array(cached_text_parts(&m.parts))
                } else if text.is_empty() {
                    Value::Null
                } else {
                    Value::String(text)
                };
                let mut msg = super::object([("role", "assistant".into()), ("content", content)]);
                if !calls.is_empty() {
                    msg["tool_calls"] = Value::Array(calls);
                }
                messages.push(msg);
            }
            Role::User => {
                let mut content: Vec<Value> = Vec::new();
                for p in &m.parts {
                    match p {
                        Part::ToolResult { id, content: c, .. } => {
                            let result = if super::has_openai_breakpoints(c) {
                                Value::Array(cached_text_parts(c))
                            } else {
                                let mut text = parts_text(c);
                                for doc in
                                    c.iter().filter_map(|p| if let Part::Document(d) = p { Some(d) } else { None })
                                {
                                    if !text.is_empty() {
                                        text.push('\n');
                                    }
                                    if let Some(plain) = doc.decode_plain_text() {
                                        text.push_str(&plain);
                                    } else {
                                        text.push_str(&format!("[document: {}]", doc.safe_label()));
                                    }
                                }
                                Value::String(text)
                            };
                            messages.push(super::object([
                                ("role", "tool".into()),
                                ("tool_call_id", id.as_str().into()),
                                ("content", result),
                            ]));
                            for p in c {
                                match p {
                                    Part::Image(i) => pending_tool_images.push(image_part(i)),
                                    Part::Audio(a) => pending_tool_images.push(audio_part(a)),
                                    _ => {}
                                }
                            }
                        }
                        Part::Text(t) => content.push(json!({ "type": "text", "text": t })),
                        Part::Image(i) => content.push(image_part(i)),
                        Part::Audio(a) => content.push(audio_part(a)),
                        Part::Document(d) => content.push(document_part(d)),
                        Part::CacheBreakpoint(metadata) => super::mark_openai_breakpoint(&mut content, metadata),
                        _ => {}
                    }
                }
                if content.is_empty() {
                    continue;
                }
                if !pending_tool_images.is_empty() {
                    if super::has_openai_breakpoints(&m.parts) {
                        flush_pending_images(&mut pending_tool_images, &mut messages);
                    } else {
                        let mut combined = std::mem::take(&mut pending_tool_images);
                        combined.append(&mut content);
                        content = combined;
                    }
                }
                let all_text = content.iter().all(|c| c["type"] == "text" && c["prompt_cache_breakpoint"].is_null());
                let value = if all_text {
                    Value::String(content.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n"))
                } else {
                    Value::Array(content)
                };
                messages.push(super::object([("role", "user".into()), ("content", value)]));
            }
        }
    }
    flush_pending_images(&mut pending_tool_images, &mut messages);

    let mut o = Map::with_capacity(14);
    o.insert("model".into(), model.into());
    o.insert("messages".into(), Value::Array(messages));
    o.insert("stream".into(), true.into());
    o.insert("stream_options".into(), json!({ "include_usage": true }));
    if let Some(verbosity) = &req.verbosity {
        o.insert("verbosity".into(), verbosity.clone().into());
    }
    if let Some(tier) = &req.service_tier {
        o.insert("service_tier".into(), tier.clone().into());
    }
    if !req.tools.is_empty() {
        let permitted = match &req.tool_choice {
            ToolChoice::Allowed { .. } => req.permitted_tools(),
            _ => req.tools.iter().collect(),
        };
        if !permitted.is_empty() {
            o.insert(
                "tools".into(),
                permitted
                    .iter()
                    .map(|t| json!({ "type": "function", "function": { "name": t.name, "description": t.description, "parameters": t.parameters } }))
                    .collect(),
            );
            o.insert(
                "tool_choice".into(),
                match &req.tool_choice {
                    ToolChoice::Auto => json!("auto"),
                    ToolChoice::None => json!("none"),
                    ToolChoice::Required => json!("required"),
                    ToolChoice::Tool(n) => json!({ "type": "function", "function": { "name": n } }),
                    ToolChoice::Allowed { required: true, .. } => json!("required"),
                    ToolChoice::Allowed { required: false, .. } => json!("auto"),
                },
            );
            if let Some(p) = req.parallel_tool_calls {
                o.insert("parallel_tool_calls".into(), p.into());
            }
        }
    }
    if let Some(m) = req.max_tokens {
        o.insert("max_tokens".into(), m.into());
    }
    if let Some(t) = req.temperature {
        o.insert("temperature".into(), t.into());
    }
    if let Some(t) = req.top_p {
        o.insert("top_p".into(), t.into());
    }
    if !req.stop.is_empty() {
        o.insert("stop".into(), req.stop.clone().into());
    }
    if let Some(e) = req.reasoning.as_ref().and_then(|r| r.effort_level()) {
        o.insert("reasoning_effort".into(), e.into());
    }
    match &req.response_format {
        Some(ResponseFormat::JsonObject) => {
            o.insert("response_format".into(), json!({ "type": "json_object" }));
        }
        Some(ResponseFormat::JsonSchema { name, schema, strict }) => {
            o.insert(
                "response_format".into(),
                json!({ "type": "json_schema", "json_schema": { "name": name, "schema": schema, "strict": strict } }),
            );
        }
        None => {}
    }
    Value::Object(o)
}

fn cached_text_parts(parts: &[Part]) -> Vec<Value> {
    let mut content = Vec::new();
    for part in parts {
        match part {
            Part::Text(text) | Part::Commentary(text) => content.push(json!({"type": "text", "text": text})),
            Part::Document(doc) => content.push(document_part(doc)),
            Part::CacheBreakpoint(metadata) => super::mark_openai_breakpoint(&mut content, metadata),
            _ => {}
        }
    }
    content
}

// --------------------------------------------------------------- stream parser

#[derive(Default)]
pub struct Parser {
    started: bool,
    finished: bool,
    errored: bool,
    tools: HashMap<u64, usize>,
    next_key: usize,
}

fn finish_of(s: &str) -> Finish {
    match s {
        "length" => Finish::Length,
        "tool_calls" | "function_call" => Finish::ToolCalls,
        "content_filter" => Finish::Filter,
        _ => Finish::Stop,
    }
}

fn usage_of(u: &Value) -> Option<Usage> {
    super::openai_usage(u, crate::ir::Format::Chat)
}

impl StreamParser for Parser {
    fn feed_event(&mut self, _name: Option<&str>, data: &str, v: Option<&Value>, out: &mut Vec<Event>) {
        if data.trim() == "[DONE]" {
            if !self.finished && !self.errored {
                self.errored = true;
                out.push(Event::Error { status: 502, message: "Upstream ended without a finish reason".into() });
            }
            return;
        }
        let Some(v) = v else { return };
        if let Some(err) = v.get("error") {
            self.errored = true;
            let status = err["code"]
                .as_u64()
                .or_else(|| err["code"].as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                .or_else(|| err["status"].as_u64())
                .or_else(|| v["status"].as_u64())
                .and_then(|s| u16::try_from(s).ok())
                .filter(|s| (400..=599).contains(s))
                .unwrap_or(500);
            out.push(Event::Error {
                status,
                message: err["message"].as_str().map(String::from).unwrap_or_else(|| err.to_string()),
            });
            return;
        }
        if !self.started {
            self.started = true;
            out.push(Event::Start {
                id: v["id"].as_str().map(String::from),
                model: v["model"].as_str().map(String::from),
            });
        }
        if let Some(choice) = v["choices"].get(0) {
            let d = &choice["delta"];
            for key in ["reasoning_content", "reasoning"] {
                if let Some(r) = d[key].as_str().filter(|s| !s.is_empty()) {
                    out.push(Event::Reasoning(r.to_string()));
                    break;
                }
            }
            if let Some(t) = d["content"].as_str().filter(|s| !s.is_empty()) {
                out.push(Event::Text(t.to_string()));
            }
            for tc in d["tool_calls"].as_array().into_iter().flatten() {
                let idx = tc["index"].as_u64().unwrap_or(0);
                let key = match self.tools.get(&idx) {
                    Some(k) => *k,
                    None => {
                        let k = self.next_key;
                        self.next_key += 1;
                        self.tools.insert(idx, k);
                        out.push(Event::ToolStart {
                            key: k,
                            id: tc["id"].as_str().map(String::from).unwrap_or_else(|| new_id("call_")),
                            name: tc["function"]["name"].as_str().unwrap_or_default().to_string(),
                        });
                        k
                    }
                };
                if let Some(a) = tc["function"]["arguments"].as_str().filter(|s| !s.is_empty()) {
                    out.push(Event::ToolArgs { key, delta: a.to_string() });
                }
            }
            if let Some(f) = choice["finish_reason"].as_str() {
                self.finished = true;
                out.push(Event::Finish(finish_of(f)));
            }
        }
        if let Some(u) = usage_of(&v["usage"]) {
            out.push(Event::Usage(u));
        }
    }
}

pub fn full_to_events(v: &Value) -> Vec<Event> {
    let mut out =
        vec![Event::Start { id: v["id"].as_str().map(String::from), model: v["model"].as_str().map(String::from) }];
    let choice = &v["choices"][0];
    let m = &choice["message"];
    for key in ["reasoning_content", "reasoning"] {
        if let Some(r) = m[key].as_str().filter(|s| !s.is_empty()) {
            out.push(Event::Reasoning(r.to_string()));
            break;
        }
    }
    if let Some(t) = m["content"].as_str().filter(|s| !s.is_empty()) {
        out.push(Event::Text(t.to_string()));
    }
    for (i, tc) in m["tool_calls"].as_array().into_iter().flatten().enumerate() {
        out.push(Event::ToolStart {
            key: i,
            id: tc["id"].as_str().unwrap_or_default().to_string(),
            name: tc["function"]["name"].as_str().unwrap_or_default().to_string(),
        });
        out.push(Event::ToolArgs { key: i, delta: args_string(&tc["function"]["arguments"]) });
    }
    if let Some(u) = usage_of(&v["usage"]) {
        out.push(Event::Usage(u));
    }
    out.push(Event::Finish(finish_of(choice["finish_reason"].as_str().unwrap_or("stop"))));
    out
}

// ------------------------------------------------------------- stream renderer

#[derive(Serialize)]
struct Chunk<'a, D> {
    id: &'a str,
    object: &'static str,
    created: i64,
    model: &'a str,
    choices: [ChunkChoice<'a, D>; 1],
}

#[derive(Serialize)]
struct ChunkChoice<'a, D> {
    index: u8,
    delta: D,
    finish_reason: Option<&'a str>,
}

#[derive(Serialize)]
struct TextDelta<'a> {
    content: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReasoningKind {
    Summary,
    Commentary,
}

pub struct Renderer {
    id: String,
    model: String,
    created: i64,
    include_usage: bool,
    sent_role: bool,
    tools: HashMap<usize, usize>,
    usage: Usage,
    finish: Option<Finish>,
    any_tool: bool,
    errored: bool,
    has_text: bool,
    text_trailing_newlines: u8,
    pending_text_sep: bool,
    last_reasoning_kind: Option<ReasoningKind>,
    reasoning_trailing_newlines: u8,
    pending_reasoning_sep: bool,
}

impl Renderer {
    pub fn new(model: &str, include_usage: bool) -> Self {
        Self {
            id: new_id("chatcmpl-"),
            model: model.to_string(),
            created: now_secs(),
            include_usage,
            sent_role: false,
            tools: HashMap::new(),
            usage: Usage::default(),
            finish: None,
            any_tool: false,
            errored: false,
            has_text: false,
            text_trailing_newlines: 0,
            pending_text_sep: false,
            last_reasoning_kind: None,
            reasoning_trailing_newlines: 0,
            pending_reasoning_sep: false,
        }
    }

    fn push_reasoning(&mut self, kind: ReasoningKind, t: &str, out: &mut Vec<Frame>) {
        if !t.is_empty() && self.last_reasoning_kind.is_some_and(|prev| prev != kind || self.pending_reasoning_sep) {
            let sep = super::blank_line_separator(self.reasoning_trailing_newlines, t);
            if !sep.is_empty() {
                self.reasoning_trailing_newlines =
                    super::update_trailing_newlines(self.reasoning_trailing_newlines, sep);
                let f = self.chunk(delta("reasoning_content", sep.into()), None);
                out.push(f);
            }
        }
        if !t.is_empty() {
            self.last_reasoning_kind = Some(kind);
            self.pending_reasoning_sep = false;
            self.reasoning_trailing_newlines = super::update_trailing_newlines(self.reasoning_trailing_newlines, t);
        }
        let f = self.chunk(delta("reasoning_content", t.into()), None);
        out.push(f);
    }

    fn chunk(&mut self, mut delta: Map<String, Value>, finish: Option<&str>) -> Frame {
        if !self.sent_role {
            self.sent_role = true;
            delta.insert("role".into(), "assistant".into());
        }
        self.serialize_chunk(delta, finish)
    }

    fn serialize_chunk(&self, delta: impl Serialize, finish_reason: Option<&str>) -> Frame {
        let chunk = Chunk {
            id: &self.id,
            object: "chat.completion.chunk",
            created: self.created,
            model: &self.model,
            choices: [ChunkChoice { index: 0, delta, finish_reason }],
        };
        Frame::data(serde_json::to_string(&chunk).expect("serializable Chat chunk"))
    }
}

fn delta(k: &str, v: Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(k.into(), v);
    m
}

fn finish_str(f: Finish) -> &'static str {
    match f {
        Finish::Stop => "stop",
        Finish::Length => "length",
        Finish::ToolCalls => "tool_calls",
        Finish::Filter => "content_filter",
    }
}

pub(crate) fn usage_json(u: &Usage) -> Value {
    let mut usage = json!({
        "prompt_tokens": u.prompt_total(),
        "completion_tokens": u.output,
        "total_tokens": u.prompt_total() + u.output,
        "prompt_tokens_details": { "cached_tokens": u.cache_read },
        "completion_tokens_details": { "reasoning_tokens": u.reasoning },
    });
    super::write_openai_cache_details(&mut usage["prompt_tokens_details"], u);
    usage
}

impl StreamRenderer for Renderer {
    fn push(&mut self, ev: &Event, out: &mut Vec<Frame>) {
        match ev {
            Event::Text(t) => {
                if !t.is_empty() && self.pending_text_sep && self.has_text {
                    let sep = super::blank_line_separator(self.text_trailing_newlines, t);
                    if !sep.is_empty() {
                        self.text_trailing_newlines = super::update_trailing_newlines(self.text_trailing_newlines, sep);
                        let role = (!std::mem::replace(&mut self.sent_role, true)).then_some("assistant");
                        out.push(self.serialize_chunk(TextDelta { content: sep, role }, None));
                    }
                }
                if !t.is_empty() {
                    self.pending_text_sep = false;
                    self.has_text = true;
                    self.text_trailing_newlines = super::update_trailing_newlines(self.text_trailing_newlines, t);
                }
                let role = (!std::mem::replace(&mut self.sent_role, true)).then_some("assistant");
                out.push(self.serialize_chunk(TextDelta { content: t, role }, None));
            }
            Event::Reasoning(t) => self.push_reasoning(ReasoningKind::Summary, t, out),
            Event::Commentary(t) => self.push_reasoning(ReasoningKind::Commentary, t, out),
            Event::MessageBreak => {
                if self.has_text {
                    self.pending_text_sep = true;
                }
                if self.last_reasoning_kind == Some(ReasoningKind::Commentary) {
                    self.pending_reasoning_sep = true;
                }
            }
            Event::ToolStart { key, id, name } => {
                self.any_tool = true;
                let idx = self.tools.len();
                self.tools.insert(*key, idx);
                let f = self.chunk(
                    delta(
                        "tool_calls",
                        json!([{ "index": idx, "id": id, "type": "function", "function": { "name": name, "arguments": "" } }]),
                    ),
                    None,
                );
                out.push(f);
            }
            Event::ToolArgs { key, delta: d } => {
                if let Some(idx) = self.tools.get(key).copied() {
                    let f = self
                        .chunk(delta("tool_calls", json!([{ "index": idx, "function": { "arguments": d } }])), None);
                    out.push(f);
                }
            }
            Event::Image { mime, data } => {
                // OpenRouter-style image output.
                let img =
                    json!([{ "type": "image_url", "image_url": { "url": format!("data:{mime};base64,{data}") } }]);
                let f = self.chunk(delta("images", img), None);
                out.push(f);
            }
            Event::Usage(u) => self.usage.merge(u),
            Event::Finish(f) => self.finish = Some(*f),
            Event::Error { status, message } => {
                self.errored = true;
                out.push(Frame::data(super::error_body(crate::ir::Format::Chat, *status, message).to_string()));
            }
            Event::Start { model: Some(_), .. } | Event::Start { .. } => {}
            Event::ReasoningStart | Event::ReasoningSig(_) | Event::RedactedReasoning(_) | Event::ToolSig { .. } => {}
        }
    }

    fn finish(&mut self, out: &mut Vec<Frame>) {
        if self.errored {
            out.push(Frame::data("[DONE]"));
            return;
        }
        let mut f = self.finish.unwrap_or(Finish::Stop);
        if self.any_tool && f == Finish::Stop {
            f = Finish::ToolCalls;
        }
        let frame = self.chunk(Map::new(), Some(finish_str(f)));
        out.push(frame);
        if self.include_usage {
            out.push(Frame::data(
                json!({
                    "id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model,
                    "choices": [], "usage": usage_json(&self.usage)
                })
                .to_string(),
            ));
        }
        out.push(Frame::data("[DONE]"));
    }
}

pub fn render_full(agg: &Aggregate, model: &str) -> Value {
    let mut msg = json!({ "role": "assistant", "content": Value::Null });
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut last_reasoning_kind: Option<ReasoningKind> = None;
    for (i, p) in agg.parts.iter().enumerate() {
        match p {
            Part::Text(t) => {
                if !text.is_empty() && agg.has_message_break(i) {
                    super::push_separated(&mut text, t);
                } else {
                    text.push_str(t);
                }
            }
            Part::Reasoning { text: r, .. } if !r.is_empty() => {
                if last_reasoning_kind.is_some_and(|prev| prev != ReasoningKind::Summary || agg.has_message_break(i)) {
                    super::push_separated(&mut reasoning, r);
                } else {
                    reasoning.push_str(r);
                }
                last_reasoning_kind = Some(ReasoningKind::Summary);
            }
            Part::Commentary(r) if !r.is_empty() => {
                if last_reasoning_kind.is_some_and(|prev| prev != ReasoningKind::Commentary || agg.has_message_break(i))
                {
                    super::push_separated(&mut reasoning, r);
                } else {
                    reasoning.push_str(r);
                }
                last_reasoning_kind = Some(ReasoningKind::Commentary);
            }
            _ => {}
        }
    }
    if !text.is_empty() {
        msg["content"] = text.into();
    }
    if !reasoning.is_empty() {
        msg["reasoning_content"] = reasoning.into();
    }
    let calls: Vec<Value> = agg
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::ToolCall { id, name, args, .. } => Some(json!({
                "id": id, "type": "function", "function": { "name": name, "arguments": if args.is_empty() { "{}" } else { args } }
            })),
            _ => None,
        })
        .collect();
    if !calls.is_empty() {
        msg["tool_calls"] = Value::Array(calls);
    }
    let images: Vec<Value> = agg
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::Image(i) => Some(json!({ "type": "image_url", "image_url": { "url": i.to_url() } })),
            _ => None,
        })
        .collect();
    if !images.is_empty() {
        msg["images"] = Value::Array(images);
    }
    json!({
        "id": new_id("chatcmpl-"),
        "object": "chat.completion",
        "created": now_secs(),
        "model": model,
        "choices": [{ "index": 0, "message": msg, "finish_reason": finish_str(agg.finish_reason()) }],
        "usage": usage_json(&agg.usage),
    })
}
