//! Format translators. Each module knows how to:
//! * parse a client request into the IR (`parse_request`)
//! * build an upstream request from the IR (`build_request`)
//! * decode the upstream stream into IR events (`Parser`)
//! * render IR events back to its own wire format (`Renderer`, `render_full`)

pub mod chat;
pub mod claude;
pub mod gemini;
pub mod responses;

#[cfg(test)]
mod cache_translation_tests;
#[cfg(test)]
mod efficiency_tests;
#[cfg(test)]
mod props;

use std::borrow::Cow;

use serde_json::Value;

use crate::ir::{Aggregate, CacheTextBlock, Event, Format, Message, Part, Request, Role, Usage};
use crate::sse::SseEvent;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct TranslationConfig {
    /// Tiers may increase cost and subscription backends differ. Explicit opt-in.
    pub allow_service_tier: bool,
}

/// Restrict translated OpenAI controls to a verified backend. Native requests
/// remain under the caller's control. Never invent a tier or lower an effort.
/// Translated Claude requests also lose a prefill that their model rejects.
pub fn generation_controls(body: &mut Value, wire: Format, openai: bool, allow_tier: bool) -> Vec<&'static str> {
    let mut dropped = Vec::new();
    if wire == Format::Claude && claude::drop_rejected_prefill(body) {
        dropped.push("prefill_unsupported");
    }
    if !openai {
        let removed = if wire == Format::Responses {
            body.get_mut("text").and_then(Value::as_object_mut).and_then(|t| t.remove("verbosity"))
        } else {
            body.as_object_mut().and_then(|b| b.remove("verbosity"))
        };
        if removed.is_some() {
            dropped.push("verbosity_unsupported");
        }
    }
    if (!openai || !allow_tier) && body.as_object_mut().and_then(|b| b.remove("service_tier")).is_some() {
        dropped.push("service_tier_not_enabled");
    }
    dropped
}

/// One outgoing stream frame. `event` is the SSE event name (also used as the
/// websocket message type for the Responses API).
#[derive(Debug, Clone)]
pub struct Frame {
    pub event: Option<Cow<'static, str>>,
    pub data: String,
}

impl Frame {
    pub fn data(data: impl Into<String>) -> Self {
        Self { event: None, data: data.into() }
    }
    pub fn named(event: &'static str, data: impl Into<String>) -> Self {
        Self { event: Some(Cow::Borrowed(event)), data: data.into() }
    }
    /// Appends the SSE encoding to a buffer that may already hold other frames.
    pub fn write_sse(&self, out: &mut Vec<u8>) {
        if let Some(event) = &self.event {
            out.extend_from_slice(b"event: ");
            out.extend_from_slice(event.as_bytes());
            out.push(b'\n');
        }
        for line in self.data.split('\n') {
            out.extend_from_slice(b"data: ");
            out.extend_from_slice(line.strip_suffix('\r').unwrap_or(line).as_bytes());
            out.push(b'\n');
        }
        out.push(b'\n');
    }
}

pub trait StreamParser: Send {
    /// One event whose data the caller already parsed (`None` when it isn't JSON), so
    /// a stream that also reads usage and quota from each event parses it once.
    fn feed_value(&mut self, ev: &SseEvent, v: Option<&Value>, out: &mut Vec<Event>);

    /// Parses the data itself; production paths always hold the parsed value already.
    #[cfg(test)]
    fn feed(&mut self, ev: &SseEvent, out: &mut Vec<Event>) {
        let v = serde_json::from_str::<Value>(&ev.data).ok();
        self.feed_value(ev, v.as_ref(), out);
    }
}

pub trait StreamRenderer: Send {
    fn push(&mut self, ev: &Event, out: &mut Vec<Frame>);
    fn finish(&mut self, out: &mut Vec<Frame>);
}

pub fn parse_request(format: Format, body: &Value) -> Result<Request, String> {
    match format {
        Format::Chat => chat::parse_request(body),
        Format::Claude => claude::parse_request(body),
        Format::Responses => responses::parse_request(body),
        Format::Gemini => gemini::parse_request(body),
    }
}

/// Keep compatible OpenAI cache controls, including explicit caller extensions,
/// when translating into either OpenAI wire format.
/// Provider-specific cache controls (such as Anthropic's TTLs) are not interchangeable.
///
/// Only prewarming fails a request: it asks for a different kind of request. Hints
/// that can't be carried over exactly are dropped, so the upstream falls back to its
/// default caching rather than the client losing its answer.
pub fn preserve_cache_hints(
    source: Format,
    target: Format,
    original: &Value,
    translated: &mut Value,
) -> Result<Option<String>, String> {
    if target != Format::Responses && original["prompt_cache_options"]["prewarm"] == true {
        return Err("Prompt cache prewarming is only supported by the Responses API".into());
    }
    if let Err(reason) = carry_cache_hints(source, target, original, translated) {
        // Every attempt of every such request would log this; once per reason is
        // enough. An inspection logs nothing.
        if crate::upstream::is_inspecting() {
        } else if crate::diagnostics::warn_once(&format!("cache:{reason}"), std::time::Duration::from_secs(600)) {
            tracing::warn!(
                "dropping explicit prompt cache hints: {reason} (repeats are logged at debug for ten minutes)"
            );
        } else {
            tracing::debug!("dropping explicit prompt cache hints: {reason}");
        }
        strip_breakpoints(translated);
        if let Some(body) = translated.as_object_mut() {
            body.remove("prompt_cache_options");
        }
        if matches!(target, Format::Chat | Format::Responses) {
            for field in ["prompt_cache_key", "prompt_cache_retention"] {
                if !original[field].is_null() {
                    translated[field] = original[field].clone();
                }
            }
        }
        return Ok(Some(reason));
    }
    if source == Format::Claude && target != Format::Claude && crate::cache::has_claude_controls(original) {
        return Ok(Some(
            "Anthropic cache controls and TTLs cannot be preserved on this provider; use its native cache controls"
                .into(),
        ));
    }
    if target == Format::Chat && !original["prompt_cache_options"]["comparison_response_id"].is_null() {
        return Ok(Some(
            "Prompt cache comparison diagnostics require the Responses API; comparison_response_id was dropped".into(),
        ));
    }
    Ok(None)
}

fn strip_breakpoints(body: &mut Value) {
    // get_mut, not indexing: indexing a missing key would insert a null field.
    for field in ["messages", "input"] {
        for item in body.get_mut(field).and_then(Value::as_array_mut).into_iter().flatten() {
            for part in ["content", "output"] {
                for block in item.get_mut(part).and_then(Value::as_array_mut).into_iter().flatten() {
                    if let Some(block) = block.as_object_mut() {
                        block.remove("prompt_cache_breakpoint");
                    }
                }
            }
        }
    }
}

fn carry_cache_hints(source: Format, target: Format, original: &Value, translated: &mut Value) -> Result<(), String> {
    let breakpoints = openai_breakpoint_count(source, original);
    if !matches!(target, Format::Chat | Format::Responses) {
        if breakpoints > 0 || original["prompt_cache_options"]["mode"] == "explicit" {
            return Err(
                "Explicit OpenAI prompt caching cannot be translated to this provider; use its native cache controls"
                    .into(),
            );
        }
        if original["prompt_cache_options"].as_object().is_some_and(|options| !options.is_empty()) {
            return Err(
                "OpenAI prompt cache options cannot be preserved on this provider; use its native cache controls"
                    .into(),
            );
        }
        return Ok(());
    }
    if breakpoints != openai_breakpoint_count(target, translated) {
        return Err("This request's prompt cache breakpoints cannot be preserved during format translation; use the upstream's native API format".into());
    }
    if breakpoints > 0 {
        let field = if source == Format::Chat { "messages" } else { "input" };
        let mut assistant_tools_seen = false;
        for item in original[field].as_array().into_iter().flatten() {
            if source == Format::Responses && target == Format::Chat {
                if matches!(item["type"].as_str(), Some("function_call" | "custom_tool_call")) {
                    assistant_tools_seen = true;
                } else if item["role"] == "user"
                    || matches!(item["type"].as_str(), Some("function_call_output" | "custom_tool_call_output"))
                {
                    assistant_tools_seen = false;
                } else if assistant_tools_seen
                    && item["role"] == "assistant"
                    && item["content"]
                        .as_array()
                        .is_some_and(|blocks| blocks.iter().any(|b| !b["prompt_cache_breakpoint"].is_null()))
                {
                    return Err("A cache breakpoint after an assistant tool call requires the Responses API".into());
                }
            }
            if item["content"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    !matches!(
                        block["type"].as_str(),
                        Some("text" | "input_text" | "output_text" | "image_url" | "input_image")
                    )
                })
            }) {
                return Err(
                    "Cache breakpoints with unsupported content require the upstream's native API format".into()
                );
            }
            // Chat tool messages support text only; moving an image into a
            // separate user message would move the cache boundary as well.
            if target == Format::Chat
                && item["output"].as_array().is_some_and(|blocks| blocks.iter().any(|b| b["type"] != "input_text"))
            {
                return Err("Cache breakpoints with non-text tool outputs require the Responses API".into());
            }
            if item["role"] == "assistant"
                && item["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|b| !matches!(b["type"].as_str(), Some("text" | "output_text")))
                })
            {
                return Err(
                    "Cache breakpoints with non-text assistant content require the upstream's native API format".into(),
                );
            }
        }
    }
    for field in ["prompt_cache_key", "prompt_cache_retention"] {
        if !original[field].is_null() {
            translated[field] = original[field].clone();
        }
    }
    if let Some(options) = original["prompt_cache_options"].as_object() {
        let mut compatible = serde_json::Map::new();
        for field in ["mode", "ttl", "prewarm", "comparison_response_id"] {
            if matches!(field, "prewarm" | "comparison_response_id") && target == Format::Chat {
                continue;
            }
            if let Some(value) = options.get(field) {
                compatible.insert(field.into(), value.clone());
            }
        }
        if !compatible.is_empty() {
            translated["prompt_cache_options"] = Value::Object(compatible);
        }
    }
    Ok(())
}

fn openai_breakpoint_count(format: Format, body: &Value) -> usize {
    let field = if matches!(format, Format::Chat | Format::Claude) { "messages" } else { "input" };
    body[field]
        .as_array()
        .into_iter()
        .flatten()
        .map(|message| {
            ["content", "output"]
                .iter()
                .map(|field| {
                    message[field]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|block| !block["prompt_cache_breakpoint"].is_null())
                        .count()
                })
                .sum::<usize>()
        })
        .sum()
}

pub(crate) fn parse_openai_system(content: &Value, role: Role, req: &mut Request) {
    let text = text_of(content);
    if text.is_empty() {
        return;
    }
    if let Some(blocks) = content.as_array()
        && blocks.iter().any(|block| !block["prompt_cache_breakpoint"].is_null())
    {
        let blocks = blocks
            .iter()
            .filter_map(|block| {
                Some(CacheTextBlock {
                    text: block["text"].as_str()?.to_string(),
                    breakpoint: (block["prompt_cache_breakpoint"]["mode"] == "explicit")
                        .then(|| block["prompt_cache_breakpoint"].clone()),
                })
            })
            .collect();
        req.system_cache_blocks.insert(req.system.len(), blocks);
    }
    req.system_roles.insert(req.system.len(), role);
    req.system.push(text);
}

/// Targets without positional instructions (Claude, Gemini, Devin) receive late
/// system/developer messages in their system prompt, as before positions were kept.
/// Demoting them to user turns would lower their privilege. Returns `None` when
/// the request has no late instructions.
pub fn hoist_instructions(req: &Request) -> Option<Request> {
    if !req.messages.iter().any(|m| matches!(m.role, Role::System | Role::Developer)) {
        return None;
    }
    let mut out = req.clone();
    let messages = std::mem::take(&mut out.messages);
    for m in messages {
        if !matches!(m.role, Role::System | Role::Developer) {
            out.messages.push(m);
            continue;
        }
        let text = m
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            out.system.push(text);
        }
    }
    Some(out)
}

pub(crate) fn openai_system_blocks(req: &Request, index: usize, kind: &str) -> Value {
    use serde_json::json;
    match req.system_cache_blocks.get(&index) {
        Some(blocks) => Value::Array(
            blocks
                .iter()
                .map(|block| {
                    let mut value = json!({"type": kind, "text": block.text});
                    if let Some(metadata) = &block.breakpoint {
                        value["prompt_cache_breakpoint"] = metadata.clone();
                    }
                    value
                })
                .collect(),
        ),
        None => json!([{"type": kind, "text": req.system[index]}]),
    }
}

pub(crate) fn mark_openai_breakpoint(content: &mut [Value], metadata: &Value) {
    if let Some(last) = content.last_mut() {
        last["prompt_cache_breakpoint"] = metadata.clone();
    }
}

pub(crate) fn has_openai_breakpoints(parts: &[Part]) -> bool {
    parts.iter().any(|part| match part {
        Part::CacheBreakpoint(_) => true,
        Part::ToolResult { content, .. } => has_openai_breakpoints(content),
        _ => false,
    })
}

/// Preserve marked content boundaries while keeping parallel function calls in
/// one assistant turn, as required by Chat Completions tool-response ordering.
pub(crate) fn merge_openai_tool_calls(messages: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    for message in messages {
        if let Some(last) = out.last_mut()
            && last.role == Role::Assistant
            && message.role == Role::Assistant
            && last.parts.iter().chain(&message.parts).any(|p| matches!(p, Part::ToolCall { .. }))
        {
            last.parts.extend(message.parts);
        } else {
            out.push(message);
        }
    }
    out
}

/// Apply Chat's assistant tool grouping only at its destination. Other OpenAI
/// message boundaries remain stable as a conversation grows.
pub(crate) fn openai_chat_messages(messages: &[Message]) -> Cow<'_, [Message]> {
    if messages.windows(2).any(|pair| {
        pair.iter().all(|message| message.role == Role::Assistant)
            && pair.iter().flat_map(|message| &message.parts).any(|part| matches!(part, Part::ToolCall { .. }))
    }) {
        Cow::Owned(merge_openai_tool_calls(messages.to_vec()))
    } else {
        Cow::Borrowed(messages)
    }
}

/// Claude and Gemini require alternating turns; OpenAI accepts consecutive
/// messages with the same role and uses their boundaries for cache reuse.
pub(crate) fn alternating_messages(messages: &[Message]) -> Cow<'_, [Message]> {
    if messages.iter().any(|message| message.parts.is_empty())
        || messages.windows(2).any(|pair| pair[0].role == pair[1].role)
    {
        Cow::Owned(crate::ir::merge_adjacent(messages.to_vec()))
    } else {
        Cow::Borrowed(messages)
    }
}

/// Translation treats absent counts as zero; durable billing capture separately
/// preserves unknown and partial counts. OpenAI totals include cached input.
pub(crate) fn openai_usage(u: &Value, wire: Format) -> Option<Usage> {
    if !u.is_object() {
        return None;
    }
    let (input, details, output, output_details) = match wire {
        Format::Chat => ("prompt_tokens", "prompt_tokens_details", "completion_tokens", "completion_tokens_details"),
        Format::Responses => ("input_tokens", "input_tokens_details", "output_tokens", "output_tokens_details"),
        _ => return None,
    };
    let details = &u[details];
    let cached = details["cached_tokens"].as_u64().unwrap_or(0);
    let write = details["cache_write_tokens"]
        .as_u64()
        .or_else(|| details["cache_creation_tokens"].as_u64())
        .or_else(|| u["cache_creation_input_tokens"].as_u64())
        .unwrap_or(0);
    Some(Usage {
        input: u[input].as_u64().unwrap_or(0).saturating_sub(cached).saturating_sub(write),
        cache_read: cached,
        output: u[output].as_u64().unwrap_or(0),
        reasoning: u[output_details]["reasoning_tokens"].as_u64().unwrap_or(0),
        cache_write: write,
        write_30m: details["cache_write_tokens_details"]["ttl_30m_tokens"].as_u64(),
        write_12h: details["cache_write_tokens_details"]["ttl_12h_tokens"].as_u64(),
    })
}

pub(crate) fn write_openai_cache_details(details: &mut Value, usage: &Usage) {
    if usage.cache_write > 0 || usage.write_30m.is_some() || usage.write_12h.is_some() {
        details["cache_write_tokens"] = usage.cache_write.into();
        // The legacy spelling is an alias, not an additional amount.
        details["cache_creation_tokens"] = usage.cache_write.into();
    }
    for (field, tokens) in [("ttl_30m_tokens", usage.write_30m), ("ttl_12h_tokens", usage.write_12h)] {
        if let Some(tokens) = tokens {
            details["cache_write_tokens_details"][field] = tokens.into();
        }
    }
}

pub fn parser(format: Format) -> Box<dyn StreamParser> {
    match format {
        Format::Chat => Box::new(chat::Parser::default()),
        Format::Claude => Box::new(claude::Parser::default()),
        Format::Responses => Box::new(responses::Parser::default()),
        Format::Gemini => Box::new(gemini::Parser::default()),
    }
}

pub fn renderer(format: Format, model: &str, req: &Request) -> Box<dyn StreamRenderer> {
    match format {
        Format::Chat => Box::new(chat::Renderer::new(model, req.include_usage)),
        Format::Claude => Box::new(claude::Renderer::new(model)),
        Format::Responses => Box::new(responses::Renderer::new(model, req)),
        Format::Gemini => Box::new(gemini::Renderer::new(model)),
    }
}

pub fn render_full(format: Format, agg: &Aggregate, model: &str, req: &Request) -> Value {
    match format {
        Format::Chat => chat::render_full(agg, model),
        Format::Claude => claude::render_full(agg, model),
        Format::Responses => responses::render_full(agg, model, req),
        Format::Gemini => gemini::render_full(agg, model),
    }
}

/// Converts a complete (non-streaming) upstream JSON body into events.
pub fn full_to_events(format: Format, body: &Value) -> Vec<Event> {
    match format {
        Format::Chat => chat::full_to_events(body),
        Format::Claude => claude::full_to_events(body),
        Format::Responses => responses::full_to_events(body),
        Format::Gemini => gemini::full_to_events(body),
    }
}

/// Error body in the client's dialect.
pub fn error_body(format: Format, status: u16, message: &str) -> Value {
    use serde_json::json;
    match format {
        Format::Claude => json!({
            "type": "error",
            "error": { "type": claude_error_type(status), "message": message }
        }),
        Format::Gemini => json!({
            "error": { "code": status, "message": message, "status": gemini_status(status) }
        }),
        Format::Chat | Format::Responses => json!({
            "error": { "message": message, "type": openai_error_type(status), "code": status }
        }),
    }
}

/// An upstream's rejection, translated into the client's dialect. Claude says a prompt
/// overflowed its context only in words ("prompt is too long: …"); OpenAI clients look
/// for the `context_length_exceeded` code. Every other body is `error_body`'s.
pub fn translated_error_body(format: Format, upstream: Format, status: u16, message: &str) -> Value {
    let mut body = error_body(format, status, message);
    let prefix = "prompt is too long";
    if matches!(format, Format::Chat | Format::Responses)
        && upstream == Format::Claude
        && status == 400
        && message.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    {
        body["error"]["code"] = "context_length_exceeded".into();
    }
    body
}

fn claude_error_type(status: u16) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        415 => "invalid_request_error",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

fn openai_error_type(status: u16) -> &'static str {
    match status {
        400 | 404 | 413 | 415 => "invalid_request_error",
        401 | 403 => "authentication_error",
        429 => "rate_limit_exceeded",
        _ => "server_error",
    }
}

fn gemini_status(status: u16) -> &'static str {
    match status {
        400 | 413 | 415 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        429 => "RESOURCE_EXHAUSTED",
        503 => "UNAVAILABLE",
        _ => "INTERNAL",
    }
}

// ------------------------------------------------------------ small JSON helpers

pub(crate) fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut out = String::new();
            for it in items {
                let t = it.get("text").and_then(Value::as_str).or_else(|| it.as_str());
                if let Some(t) = t {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            out
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub(crate) fn args_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "{}".into(),
        other => other.to_string(),
    }
}

/// True when `args` already forms a complete JSON value, so a newly starting tool
/// call can close the current one and stream immediately instead of buffering.
pub(crate) fn is_complete_json(args: &str) -> bool {
    let trimmed = args.trim();
    !trimmed.is_empty() && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok()
}

/// True when a tool call whose arguments are `args` can be treated as finished once a
/// later call's arguments start arriving: it has no arguments (a no-argument call) or
/// complete ones. A call with partial JSON is still receiving interleaved arguments.
pub(crate) fn args_settled(args: &str) -> bool {
    args.trim().is_empty() || is_complete_json(args)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ir::{Event, Part, Sig};
    use crate::sse::SseEvent;

    fn sse(data: serde_json::Value) -> SseEvent {
        SseEvent { event: None, data: data.to_string() }
    }

    fn translated_cache_request(source: Format, target: Format, body: &Value) -> Result<Value, String> {
        let req = parse_request(source, body)?;
        let mut out = match target {
            Format::Chat => chat::build_request(&req, "gpt-6-astra"),
            Format::Responses => responses::build_request(
                &req,
                "gpt-6-astra",
                &responses::BuildOpts { chatgpt_backend: false, custom_tools: true, default_reasoning: false },
            ),
            _ => unreachable!(),
        };
        preserve_cache_hints(source, target, body, &mut out)?;
        Ok(out)
    }

    #[test]
    fn openai_cache_hints_and_exact_text_boundaries_survive_both_translations() {
        let body = json!({
            "model":"gpt-6-astra",
            "prompt_cache_key":"task", "prompt_cache_retention":"24h",
            "prompt_cache_options":{"mode":"explicit","ttl":"30m"},
            "messages":[
                {"role":"system","content":[
                    {"type":"text","text":"stable instructions","prompt_cache_breakpoint":{"mode":"explicit"}},
                    {"type":"text","text":"variable instructions"}
                ]},
                {"role":"user","content":[
                    {"type":"text","text":"stable context","prompt_cache_breakpoint":{"mode":"explicit"}},
                    {"type":"text","text":"changing question"}
                ]},
                {"role":"user","content":"another user turn"},
                {"role":"assistant","content":[
                    {"type":"text","text":"stable answer","prompt_cache_breakpoint":{"mode":"explicit"}},
                    {"type":"text","text":"answer suffix"}
                ]}
            ]
        });
        let responses = translated_cache_request(Format::Chat, Format::Responses, &body).unwrap();
        let chat = translated_cache_request(Format::Responses, Format::Chat, &responses).unwrap();
        for out in [&responses, &chat] {
            for field in ["prompt_cache_key", "prompt_cache_retention", "prompt_cache_options"] {
                assert_eq!(out[field], body[field]);
            }
        }
        assert_eq!(chat["messages"], body["messages"]);
        for index in [0, 1, 3] {
            assert_eq!(responses["input"][index]["content"][0]["prompt_cache_breakpoint"], json!({"mode":"explicit"}));
            assert!(responses["input"][index]["content"][1]["prompt_cache_breakpoint"].is_null());
        }
        assert_eq!(responses["input"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn openai_cache_breakpoints_preserve_images_and_tool_text_boundaries() {
        let body = json!({"messages":[
            {"role":"user","content":[
                {"type":"image_url","image_url":{"url":"https://example.com/image.png"},"prompt_cache_breakpoint":{"mode":"explicit"}},
                {"type":"text","text":"describe this"}
            ]},
            {"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"call_1","content":[
                {"type":"text","text":"stable result","prompt_cache_breakpoint":{"mode":"explicit"}},
                {"type":"text","text":"volatile result"}
            ]}
        ]});
        let responses = translated_cache_request(Format::Chat, Format::Responses, &body).unwrap();
        assert_eq!(responses["input"][0]["content"][0]["prompt_cache_breakpoint"], json!({"mode":"explicit"}));
        assert_eq!(responses["input"][2]["output"][0]["prompt_cache_breakpoint"], json!({"mode":"explicit"}));
        assert!(responses["input"][2]["output"][1]["prompt_cache_breakpoint"].is_null());
        let chat = translated_cache_request(Format::Responses, Format::Chat, &responses).unwrap();
        assert_eq!(chat["messages"][0], body["messages"][0]);
        assert_eq!(chat["messages"][2], body["messages"][2]);
    }

    #[test]
    fn cache_translation_rejects_unsupported_boundaries_and_responses_only_prewarm() {
        let body = json!({"input":[{"role":"user","content":[
            {"type":"input_file","file_id":"file_1","prompt_cache_breakpoint":{"mode":"explicit"}}
        ]}],"prompt_cache_key":"task","prompt_cache_options":{"mode":"explicit"}});
        // Boundaries that can't be kept fall back to default caching; the request still goes.
        let out = translated_cache_request(Format::Responses, Format::Chat, &body).unwrap();
        assert!(out["prompt_cache_options"].is_null());
        assert_eq!(out["prompt_cache_key"], "task");
        assert!(!out.to_string().contains("prompt_cache_breakpoint"));
        let body = json!({"input":"context","prompt_cache_options":{"prewarm":true}});
        assert!(translated_cache_request(Format::Responses, Format::Chat, &body).unwrap_err().contains("prewarming"));
        let body = json!({"input":"context","prompt_cache_options":{"mode":"implicit","ttl":"30m","prewarm":false}});
        let out = translated_cache_request(Format::Responses, Format::Chat, &body).unwrap();
        assert_eq!(out["prompt_cache_options"], json!({"mode":"implicit","ttl":"30m"}));
        let body =
            json!({"messages":[{"role":"user","content":"question"}],"prompt_cache_options":{"mode":"explicit"}});
        let mut claude = json!({});
        preserve_cache_hints(Format::Chat, Format::Claude, &body, &mut claude).unwrap();
        assert_eq!(claude, json!({}));
        let mut out = json!({});
        preserve_cache_hints(
            Format::Claude,
            Format::Responses,
            &json!({"cache_control":{"type":"ephemeral","ttl":"1h"}}),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, json!({}));
    }

    #[test]
    fn cache_translation_keeps_intentional_explicit_mode_without_breakpoints() {
        let body = json!({"input":"uncached question","prompt_cache_options":{"mode":"explicit","ttl":"30m"}});
        let out = translated_cache_request(Format::Responses, Format::Chat, &body).unwrap();
        assert_eq!(out["prompt_cache_options"], body["prompt_cache_options"]);
    }

    #[test]
    fn cache_translation_preserves_explicit_openai_extensions_from_claude() {
        let original = json!({
            "messages":[{"role":"user","content":"question"}],
            "cache_control":{"type":"ephemeral","ttl":"1h"},
            "prompt_cache_key":"task", "prompt_cache_retention":"24h",
            "prompt_cache_options":{"mode":"implicit","ttl":"30m"}
        });
        for target in [Format::Chat, Format::Responses] {
            let mut out = json!({});
            preserve_cache_hints(Format::Claude, target, &original, &mut out).unwrap();
            for field in ["prompt_cache_key", "prompt_cache_retention", "prompt_cache_options"] {
                assert_eq!(out[field], original[field]);
            }
            assert!(out["cache_control"].is_null());
        }
    }

    #[test]
    fn cache_translation_drops_breakpoints_that_reordering_would_move() {
        // Why each request can't keep its breakpoints, and that it still goes out without them.
        let cases = [
            (
                json!({"input":[{"type":"function_call_output","call_id":"call_1","output":[
                    {"type":"input_image","image_url":"https://example.com/image.png"},
                    {"type":"input_text","text":"result","prompt_cache_breakpoint":{"mode":"explicit"}}
                ]}]}),
                "non-text tool",
            ),
            (
                json!({"input":[{"role":"user","content":[
                    {"type":"input_file","file_id":"file_1"},
                    {"type":"input_text","text":"cached suffix","prompt_cache_breakpoint":{"mode":"explicit"}}
                ]}]}),
                "unsupported content",
            ),
        ];
        for (original, reason) in cases {
            let req = parse_request(Format::Responses, &original).unwrap();
            let mut built = chat::build_request(&req, "gpt-6-astra");
            assert!(
                carry_cache_hints(Format::Responses, Format::Chat, &original, &mut built).unwrap_err().contains(reason)
            );
            let out = translated_cache_request(Format::Responses, Format::Chat, &original).unwrap();
            assert!(!out.to_string().contains("prompt_cache_breakpoint"), "{reason}");
        }
    }

    #[test]
    fn cache_translation_keeps_parallel_tool_calls_in_one_assistant_turn() {
        let original = json!({"input":[
            {"role":"user","content":[{"type":"input_text","text":"context","prompt_cache_breakpoint":{"mode":"explicit"}}]},
            {"type":"function_call","call_id":"a","name":"first","arguments":"{}"},
            {"type":"function_call","call_id":"b","name":"second","arguments":"{}"},
            {"type":"function_call_output","call_id":"a","output":"first result"},
            {"type":"function_call_output","call_id":"b","output":"second result"}
        ]});
        let out = translated_cache_request(Format::Responses, Format::Chat, &original).unwrap();
        let messages = out["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(messages[2]["tool_call_id"], "a");
        assert_eq!(messages[3]["tool_call_id"], "b");
    }

    #[test]
    fn chat_to_claude_orders_tool_results_and_drops_unsigned_thinking() {
        let body = json!({
            "model": "claude-opus-5-5",
            "reasoning_effort": "high",
            "messages": [
                { "role": "system", "content": "be brief" },
                { "role": "user", "content": "weather?" },
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "call.1", "type": "function", "function": { "name": "get_weather", "arguments": "{\"city\":\"Paris\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "call.1", "content": "sunny" },
                { "role": "user", "content": "thanks" }
            ]
        });
        let req = parse_request(Format::Chat, &body).unwrap();
        let out = claude::build_request(&req, "claude-opus-5-5");
        assert_eq!(out["system"][0]["text"], "be brief");
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        // Tool ids are sanitized and the result leads the following user turn.
        assert_eq!(msgs[1]["content"][0]["id"], "call_1");
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "call_1");
        assert_eq!(msgs[2]["content"][1]["text"], "thanks");
        // Adaptive thinking accepts unsigned tool history without changing effort.
        assert_eq!(out["thinking"]["type"], "adaptive");
        assert_eq!(out["output_config"]["effort"], "high");
    }

    #[test]
    fn effort_maps_to_adaptive_or_budget_thinking() {
        let body =
            json!({ "model": "x", "reasoning_effort": "low", "messages": [{ "role": "user", "content": "hi" }] });
        let req = parse_request(Format::Chat, &body).unwrap();
        let adaptive = claude::build_request(&req, "claude-sonnet-5-5");
        assert_eq!(adaptive["thinking"]["type"], "adaptive");
        assert_eq!(adaptive["output_config"]["effort"], "low");
        let budget = claude::build_request(&req, "claude-sonnet-4-5-20250929");
        assert_eq!(budget["thinking"]["type"], "enabled");
        assert_eq!(budget["thinking"]["budget_tokens"], 4096);
    }

    #[test]
    fn claude_drops_sampling_and_forced_tools_the_model_rejects() {
        let body = json!({
            "model": "x", "temperature": 0.2, "parallel_tool_calls": false,
            "tool_choice": { "type": "function", "function": { "name": "read_file" } },
            "tools": [{ "type": "function", "function": { "name": "read_file", "parameters": { "type": "object" } } }],
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let req = parse_request(Format::Chat, &body).unwrap();
        for model in
            ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-1", "claude-fable-5-2", "claude-mythos-5-2"]
        {
            let out = claude::build_request(&req, model);
            assert!(out["temperature"].is_null(), "{model}");
            assert_eq!(out["tool_choice"], json!({ "type": "auto", "disable_parallel_tool_use": true }), "{model}");
        }
        // Opus 4.8 keeps forced tools but rejects sampling; Sonnet 4.6 accepts both.
        let opus = claude::build_request(&req, "claude-opus-4-8");
        assert!(opus["temperature"].is_null());
        assert_eq!(opus["tool_choice"]["name"], "read_file");
        let sonnet = claude::build_request(&req, "claude-sonnet-4-6");
        assert_eq!(sonnet["temperature"], 0.2);
        assert_eq!(sonnet["tool_choice"]["type"], "tool");
        assert_eq!(sonnet["tool_choice"]["disable_parallel_tool_use"], true);

        // With thinking on, a forced choice becomes auto but keeps the parallel-call limit.
        let mut thinking = body.clone();
        thinking["reasoning_effort"] = "high".into();
        let req = parse_request(Format::Chat, &thinking).unwrap();
        let out = claude::build_request(&req, "claude-sonnet-4-6");
        assert_eq!(out["thinking"]["type"], "adaptive");
        assert!(out["temperature"].is_null());
        assert_eq!(out["tool_choice"], json!({ "type": "auto", "disable_parallel_tool_use": true }));
    }

    #[test]
    fn codex_stream_aggregates_reasoning_text_and_tools() {
        let mut p = parser(Format::Responses);
        let mut evs = Vec::new();
        for d in [
            json!({ "type": "response.created", "response": { "id": "r1", "model": "gpt-6-astra" } }),
            json!({ "type": "response.reasoning_summary_part.added", "output_index": 0 }),
            json!({ "type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "think" }),
            json!({ "type": "response.output_item.done", "output_index": 0, "item": { "type": "reasoning", "id": "rs", "encrypted_content": "ENC" } }),
            json!({ "type": "response.output_text.delta", "output_index": 1, "delta": "hi" }),
            json!({ "type": "response.output_item.added", "output_index": 2, "item": { "type": "function_call", "call_id": "c1", "name": "f" } }),
            json!({ "type": "response.function_call_arguments.delta", "output_index": 2, "delta": "{\"a\":1}" }),
            json!({ "type": "response.output_item.done", "output_index": 2, "item": { "type": "function_call", "call_id": "c1", "name": "f", "arguments": "{\"a\":1}" } }),
            json!({ "type": "response.completed", "response": { "usage": { "input_tokens": 10, "input_tokens_details": { "cached_tokens": 4 }, "output_tokens": 5 } } }),
        ] {
            p.feed(&sse(d), &mut evs);
        }
        let mut agg = Aggregate::default();
        evs.iter().for_each(|e| agg.push(e));
        assert_eq!(agg.text(), "hi");
        assert_eq!(agg.reasoning_text(), "think");
        assert!(
            matches!(&agg.parts[0], Part::Reasoning { sig: Some(Sig::Codex { encrypted, .. }), .. } if encrypted == "ENC")
        );
        assert!(matches!(&agg.parts[2], Part::ToolCall { args, .. } if args == "{\"a\":1}"));
        assert_eq!((agg.usage.input, agg.usage.cache_read, agg.usage.output), (6, 4, 5));
        assert_eq!(agg.finish_reason(), crate::ir::Finish::ToolCalls);
    }

    #[test]
    fn codex_reasoning_round_trips_through_claude_clients() {
        // Render a Codex signature to a Claude client...
        let req = Request::default();
        let mut r = renderer(Format::Claude, "gpt-6-astra", &req);
        let mut frames = Vec::new();
        r.push(&Event::Reasoning("t".into()), &mut frames);
        r.push(&Event::ReasoningSig(Sig::Codex { id: None, encrypted: "ENC".into() }), &mut frames);
        r.finish(&mut frames);
        let sig = frames
            .iter()
            .filter_map(|f| serde_json::from_str::<serde_json::Value>(&f.data).ok())
            .find_map(|v| v["delta"]["signature"].as_str().map(String::from))
            .unwrap();
        // ...and parse it back when the client replays the conversation.
        let body = json!({ "model": "gpt-6-astra", "messages": [
            { "role": "user", "content": "q" },
            { "role": "assistant", "content": [{ "type": "thinking", "thinking": "t", "signature": sig }, { "type": "text", "text": "a" }] },
            { "role": "user", "content": "q2" }
        ]});
        let parsed = parse_request(Format::Claude, &body).unwrap();
        let out = responses::build_request(
            &parsed,
            "gpt-6-astra",
            &responses::BuildOpts { chatgpt_backend: true, custom_tools: true, default_reasoning: true },
        );
        let reasoning = out["input"].as_array().unwrap().iter().find(|i| i["type"] == "reasoning").unwrap();
        assert_eq!(reasoning["encrypted_content"], "ENC");
    }

    #[test]
    fn responses_renderer_emits_a_complete_sequence() {
        let req = Request::default();
        let mut r = renderer(Format::Responses, "m", &req);
        let mut frames = Vec::new();
        for ev in [
            Event::Text("hel".into()),
            Event::Text("lo".into()),
            Event::ToolStart { key: 0, id: "c1".into(), name: "f".into() },
            Event::ToolArgs { key: 0, delta: "{}".into() },
        ] {
            r.push(&ev, &mut frames);
        }
        r.finish(&mut frames);
        let kinds: Vec<_> = frames.iter().map(|f| f.event.clone().unwrap().into_owned()).collect();
        assert_eq!(kinds.first().unwrap(), "response.created");
        assert_eq!(kinds.last().unwrap(), "response.completed");
        let done: serde_json::Value = serde_json::from_str(&frames.last().unwrap().data).unwrap();
        let output = done["response"]["output"].as_array().unwrap();
        assert_eq!(output[0]["content"][0]["text"], "hello");
        assert_eq!(output[1]["call_id"], "c1");
        // Sequence numbers are strictly increasing.
        let seqs: Vec<u64> = frames
            .iter()
            .map(|f| serde_json::from_str::<serde_json::Value>(&f.data).unwrap()["sequence_number"].as_u64().unwrap())
            .collect();
        assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1));
    }

    #[test]
    fn gemini_function_responses_get_names_and_signatures() {
        let body = json!({ "model": "x", "messages": [
            { "role": "user", "content": "q" },
            { "role": "assistant", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "lookup", "arguments": "{}" } }] },
            { "role": "tool", "tool_call_id": "c1", "content": "42" }
        ]});
        let req = parse_request(Format::Chat, &body).unwrap();
        let out = gemini::build_request(&req, "gemini-3.8-flash");
        let contents = out["contents"].as_array().unwrap();
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "skip_thought_signature_validator");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], "lookup");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["response"]["result"], "42");
    }

    #[test]
    fn model_suffix_parsing() {
        let (m, r) = crate::ir::split_model_suffix("gpt-6-astra(high)");
        assert_eq!(m, "gpt-6-astra");
        assert_eq!(r.unwrap().effort.as_deref(), Some("high"));
        let (m, r) = crate::ir::split_model_suffix("claude-opus-4-1(8000)");
        assert_eq!(m, "claude-opus-4-1");
        assert_eq!(r.unwrap().budget, Some(8000));
        assert!(crate::ir::split_model_suffix("plain").1.is_none());
    }

    #[test]
    fn only_claude_prompt_overflows_name_context_length_exceeded_for_openai_clients() {
        let long = "Prompt is too long: 210000 tokens > 200000 maximum";
        for format in [Format::Chat, Format::Responses] {
            let body = translated_error_body(format, Format::Claude, 400, long);
            assert_eq!(body["error"]["code"], "context_length_exceeded", "{format:?}");
            assert_eq!(body["error"]["message"], long);
            assert_eq!(body["error"]["type"], "invalid_request_error");
            assert_eq!(
                translated_error_body(format, Format::Claude, 400, "prompt is too long")["error"]["code"],
                "context_length_exceeded"
            );
        }
        // Anything else keeps error_body's numeric code, and other dialects keep their own shape.
        for (client, upstream, status, message) in [
            (Format::Chat, Format::Claude, 400, "messages: text content blocks must be non-empty"),
            (Format::Responses, Format::Claude, 413, long),
            (Format::Responses, Format::Claude, 429, long),
            (Format::Responses, Format::Gemini, 400, long),
            (Format::Chat, Format::Responses, 400, long),
            (Format::Responses, Format::Claude, 400, "the prompt is too long"),
            (Format::Responses, Format::Claude, 400, "prompt is too"),
            (Format::Responses, Format::Claude, 400, "prompt is too lon\u{f6}g"),
            (Format::Gemini, Format::Claude, 400, long),
            (Format::Claude, Format::Responses, 400, long),
        ] {
            assert_eq!(
                translated_error_body(client, upstream, status, message),
                error_body(client, status, message),
                "{client:?} {upstream:?} {status} {message}"
            );
        }
        assert_eq!(error_body(Format::Responses, 400, long)["error"]["code"], 400);
    }

    #[test]
    fn multiline_sse_frame_roundtrips_through_decoder() {
        let frame = Frame::named("message", "{\n  \"a\": 1,\n\n  \"b\": 2\n}");
        let mut wire = Vec::new();
        frame.write_sse(&mut wire);
        let mut dec = crate::sse::SseDecoder::default();
        let mut events = dec.push(&wire);
        events.extend(dec.finish());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message"));
        assert_eq!(events[0].data, frame.data);
    }

    #[test]
    fn zero_arg_claude_tool_stream_renders_valid_json_in_chat() {
        let mut parser = claude::Parser::default();
        let mut out = Vec::new();
        for data in [
            json!({"type":"message_start","message":{"id":"m1","model":"claude-sonnet-5-5","usage":{"input_tokens":5,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu_1","name":"get_time","input":{}}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}),
        ] {
            parser.feed(&crate::sse::SseEvent { event: None, data: data.to_string() }, &mut out);
        }
        let mut renderer = chat::Renderer::new("claude-sonnet-5-5", false);
        let mut frames = Vec::new();
        for ev in &out {
            renderer.push(ev, &mut frames);
        }
        renderer.finish(&mut frames);
        let mut args = String::new();
        for f in &frames {
            if let Ok(v) = serde_json::from_str::<Value>(&f.data)
                && let Some(a) = v["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str()
            {
                args.push_str(a);
            }
        }
        assert_eq!(args, "{}");
        assert_eq!(serde_json::from_str::<Value>(&args).unwrap(), json!({}));
    }

    #[test]
    fn missing_tool_args_and_non_object_parse_args_stay_valid_objects() {
        let gem = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "time"}]},
                {"role": "model", "parts": [{"functionCall": {"name": "get_time"}}]}
            ]
        });
        let req = gemini::parse_request(&gem).unwrap();
        let claude_req = claude::build_request(&req, "claude-sonnet-5-5");
        assert_eq!(claude_req["messages"][1]["content"][0]["input"], json!({}));

        let mut gp = gemini::Parser::default();
        let mut evs = Vec::new();
        gp.feed(
            &crate::sse::SseEvent {
                event: None,
                data: json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"get_time"}}]},"finishReason":"STOP"}]}).to_string(),
            },
            &mut evs,
        );
        let mut agg = Aggregate::default();
        evs.iter().for_each(|e| agg.push(e));
        assert!(matches!(&agg.parts[0], Part::ToolCall { args, .. } if args == "{}"));
        assert_eq!(crate::ir::parse_args("null"), json!({}));
        assert_eq!(crate::ir::parse_args("[1,2]"), json!({"_raw": "[1,2]"}));
    }

    #[test]
    fn interleaved_parallel_tool_calls_keep_all_arguments_across_renderers() {
        let events = [
            Event::ToolStart { key: 0, id: "call_0".into(), name: "first".into() },
            Event::ToolStart { key: 1, id: "call_1".into(), name: "second".into() },
            Event::ToolArgs { key: 0, delta: r#"{"a":"#.into() },
            Event::ToolArgs { key: 1, delta: r#"{"b":2}"#.into() },
            Event::ToolArgs { key: 0, delta: r#"1}"#.into() },
            Event::Finish(crate::ir::Finish::ToolCalls),
        ];

        // Responses renderer
        let mut rr = responses::Renderer::new("gpt-6-astra", &Request::default());
        let mut rframes = Vec::new();
        events.iter().for_each(|e| rr.push(e, &mut rframes));
        rr.finish(&mut rframes);
        let completed: Value = rframes
            .iter()
            .filter_map(|f| serde_json::from_str::<Value>(&f.data).ok())
            .find(|v| v["type"] == "response.completed")
            .unwrap();
        assert_eq!(completed["response"]["output"][0]["arguments"], r#"{"a":1}"#);
        assert_eq!(completed["response"]["output"][1]["arguments"], r#"{"b":2}"#);

        // Claude renderer
        let mut cr = claude::Renderer::new("claude-sonnet-5-5");
        let mut cframes = Vec::new();
        events.iter().for_each(|e| cr.push(e, &mut cframes));
        cr.finish(&mut cframes);
        let mut cp = claude::Parser::default();
        let mut cevs = Vec::new();
        for f in &cframes {
            cp.feed(
                &crate::sse::SseEvent { event: f.event.as_ref().map(|s| s.to_string()), data: f.data.clone() },
                &mut cevs,
            );
        }
        let mut cagg = Aggregate::default();
        cevs.iter().for_each(|e| cagg.push(e));
        assert!(matches!(&cagg.parts[0], Part::ToolCall { name, args, .. } if name == "first" && args == r#"{"a":1}"#));
        assert!(
            matches!(&cagg.parts[1], Part::ToolCall { name, args, .. } if name == "second" && args == r#"{"b":2}"#)
        );

        // Gemini renderer
        let mut gr = gemini::Renderer::new("gemini-4-neon");
        let mut gframes = Vec::new();
        events.iter().for_each(|e| gr.push(e, &mut gframes));
        gr.finish(&mut gframes);
        let calls: Vec<Value> = gframes
            .iter()
            .filter_map(|f| serde_json::from_str::<Value>(&f.data).ok())
            .flat_map(|v| v["candidates"][0]["content"]["parts"].as_array().cloned().unwrap_or_default())
            .filter(|p| p.get("functionCall").is_some())
            .collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["functionCall"]["args"], json!({"a": 1}));
        assert_eq!(calls[1]["functionCall"]["args"], json!({"b": 2}));
    }

    #[test]
    fn filtered_empty_turns_merge_same_role_neighbors_in_claude_and_gemini() {
        let req = Request {
            messages: vec![
                Message { role: Role::User, parts: vec![Part::Text("u1".into())] },
                Message { role: Role::Assistant, parts: vec![Part::Text("a1".into())] },
                Message { role: Role::User, parts: vec![Part::Text("   ".into())] },
                Message { role: Role::Assistant, parts: vec![Part::Text("a2".into())] },
                Message { role: Role::User, parts: vec![Part::Text("u2".into())] },
            ],
            ..Default::default()
        };
        let c = claude::build_request(&req, "claude-sonnet-5-5");
        let roles: Vec<&str> = c["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
        assert_eq!(c["messages"][1]["content"].as_array().unwrap().len(), 2);

        let req_gem = Request {
            messages: vec![
                Message { role: Role::User, parts: vec![Part::Text("u1".into())] },
                Message {
                    role: Role::Assistant,
                    parts: vec![Part::Reasoning { text: "t".into(), sig: Some(Sig::Claude("c".into())) }],
                },
                Message { role: Role::User, parts: vec![Part::Text("u2".into())] },
            ],
            ..Default::default()
        };
        let g = gemini::build_request(&req_gem, "gemini-4-neon");
        let groles: Vec<&str> = g["contents"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(groles, vec!["user"]);
        assert_eq!(g["contents"][0]["parts"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn responses_render_full_preserves_multiple_tool_call_arguments() {
        let mut agg = Aggregate::default();
        agg.parts = vec![
            Part::ToolCall { id: "call_1".into(), name: "first".into(), args: r#"{"x":1}"#.into(), sig: None },
            Part::ToolCall { id: "call_2".into(), name: "second".into(), args: r#"{"y":2}"#.into(), sig: None },
        ];
        agg.finish = Some(crate::ir::Finish::ToolCalls);
        let rendered = responses::render_full(&agg, "gpt-6-astra", &Request::default());
        let output = rendered["output"].as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0]["name"], "first");
        assert_eq!(output[0]["arguments"], r#"{"x":1}"#);
        assert_eq!(output[1]["name"], "second");
        assert_eq!(output[1]["arguments"], r#"{"y":2}"#);
    }

    /// A Chat Completions tool-call chunk; Chat upstreams never send a per-call end.
    fn chat_tool_chunk(index: u64, start: Option<(&str, &str)>, args: &str) -> Value {
        let mut tc = json!({ "index": index, "function": { "arguments": args } });
        if let Some((id, name)) = start {
            tc["id"] = id.into();
            tc["type"] = "function".into();
            tc["function"]["name"] = name.into();
        }
        json!({ "id": "chatcmpl-1", "model": "gpt-6-astra", "choices": [{ "index": 0, "delta": { "tool_calls": [tc] } }] })
    }

    /// Feeds Chat upstream chunks through `target`'s renderer and returns the frames
    /// rendered after each chunk (before the stream ends) plus the frames from finish().
    fn render_chat_chunks(target: Format, chunks: &[Value]) -> (Vec<Vec<Frame>>, Vec<Frame>) {
        let mut p = chat::Parser::default();
        let mut r = renderer(target, "gpt-6-astra", &Request::default());
        let mut steps = Vec::new();
        for chunk in chunks {
            let mut events = Vec::new();
            p.feed(&sse(chunk.clone()), &mut events);
            let mut frames = Vec::new();
            for ev in &events {
                r.push(ev, &mut frames);
            }
            steps.push(frames);
        }
        let mut events = Vec::new();
        p.feed(&sse(json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }] })), &mut events);
        let mut tail = Vec::new();
        for ev in &events {
            r.push(ev, &mut tail);
        }
        r.finish(&mut tail);
        (steps, tail)
    }

    /// Parses rendered frames back with `target`'s own parser into (name, args) pairs.
    fn tool_calls_of(target: Format, frames: &[Frame]) -> Vec<(String, Value)> {
        let mut p = parser(target);
        let mut agg = Aggregate::default();
        for f in frames {
            let mut events = Vec::new();
            p.feed(&SseEvent { event: f.event.as_deref().map(String::from), data: f.data.clone() }, &mut events);
            events.iter().for_each(|e| agg.push(e));
        }
        agg.parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolCall { name, args, .. } => Some((name.clone(), crate::ir::parse_args(args))),
                _ => None,
            })
            .collect()
    }

    fn frames_json(frames: &[Frame]) -> Vec<Value> {
        frames.iter().filter_map(|f| serde_json::from_str(&f.data).ok()).collect()
    }

    #[test]
    fn no_argument_tool_calls_do_not_hold_back_later_calls() {
        // No-argument calls (arguments "") followed by a call with arguments, from a Chat
        // upstream that never ends a call before the stream ends. The later call must
        // stream as soon as its arguments arrive, not when the reply ends.
        for no_arg_calls in [1u64, 2] {
            let mut chunks: Vec<Value> =
                (0..no_arg_calls).map(|i| chat_tool_chunk(i, Some((&format!("call_{i}"), "get_time")), "")).collect();
            chunks.push(chat_tool_chunk(no_arg_calls, Some(("call_q", "lookup")), ""));
            chunks.push(chat_tool_chunk(no_arg_calls, None, r#"{"q":"#));
            chunks.push(chat_tool_chunk(no_arg_calls, None, r#""x"}"#));
            let first_args = chunks.len() - 2;
            let mut expected: Vec<(String, Value)> =
                (0..no_arg_calls).map(|_| ("get_time".to_string(), json!({}))).collect();
            expected.push(("lookup".to_string(), json!({ "q": "x" })));
            let last = no_arg_calls;

            let (steps, tail) = render_chat_chunks(Format::Claude, &chunks);
            let early = frames_json(&steps[first_args]);
            assert!(
                early.iter().any(|v| v["type"] == "content_block_start"
                    && v["index"] == last
                    && v["content_block"]["name"] == "lookup"),
                "claude: the later call must start once its arguments arrive ({no_arg_calls} no-arg): {early:?}"
            );
            assert!(
                early.iter().any(|v| v["type"] == "content_block_delta"
                    && v["index"] == last
                    && v["delta"]["partial_json"] == r#"{"q":"#),
                "claude: the later call must stream its arguments ({no_arg_calls} no-arg): {early:?}"
            );
            let next = frames_json(&steps[first_args + 1]);
            assert!(next.iter().any(|v| v["delta"]["partial_json"] == r#""x"}"#), "claude: {next:?}");
            let all: Vec<Frame> = steps.into_iter().flatten().chain(tail).collect();
            assert_eq!(tool_calls_of(Format::Claude, &all), expected, "claude ({no_arg_calls} no-arg)");

            let (steps, tail) = render_chat_chunks(Format::Responses, &chunks);
            let early = frames_json(&steps[first_args]);
            for i in 0..no_arg_calls {
                assert!(
                    early.iter().any(|v| v["type"] == "response.output_item.done"
                        && v["output_index"] == i
                        && v["item"]["arguments"] == "{}"),
                    "responses: no-arg call {i} must finish with {{}} ({no_arg_calls} no-arg): {early:?}"
                );
            }
            assert!(
                early.iter().any(|v| v["type"] == "response.function_call_arguments.delta"
                    && v["output_index"] == last
                    && v["delta"] == r#"{"q":"#),
                "responses: the later call must stream its arguments ({no_arg_calls} no-arg): {early:?}"
            );
            let all: Vec<Frame> = steps.into_iter().flatten().chain(tail).collect();
            assert_eq!(tool_calls_of(Format::Responses, &all), expected, "responses ({no_arg_calls} no-arg)");

            // Gemini sends whole calls: the no-arg calls go out once the later call's
            // arguments show they are finished, without waiting for the reply to end.
            let (steps, tail) = render_chat_chunks(Format::Gemini, &chunks);
            let early = frames_json(&steps[first_args]);
            let sent: Vec<&Value> =
                early.iter().filter_map(|v| v["candidates"][0]["content"]["parts"][0].get("functionCall")).collect();
            assert_eq!(sent.len() as u64, no_arg_calls, "gemini: no-arg calls must go out early: {early:?}");
            assert!(sent.iter().all(|c| c["name"] == "get_time" && c["args"] == json!({})), "gemini: {sent:?}");
            let all: Vec<Frame> = steps.into_iter().flatten().chain(tail).collect();
            assert_eq!(tool_calls_of(Format::Gemini, &all), expected, "gemini ({no_arg_calls} no-arg)");
        }
    }

    #[test]
    fn interleaved_partial_tool_call_stays_buffered() {
        // The first call's JSON is still partial when the second call starts and sends its
        // arguments; the second must wait so neither call's JSON is split or mixed.
        let chunks = [
            chat_tool_chunk(0, Some(("call_a", "first")), r#"{"a":"#),
            chat_tool_chunk(1, Some(("call_b", "second")), r#"{"b":2}"#),
            chat_tool_chunk(0, None, "1}"),
        ];
        let expected = vec![("first".to_string(), json!({ "a": 1 })), ("second".to_string(), json!({ "b": 2 }))];

        let (steps, tail) = render_chat_chunks(Format::Claude, &chunks);
        let held = frames_json(&steps[1]);
        assert!(held.is_empty(), "claude: the second call must stay buffered: {held:?}");
        let resumed = frames_json(&steps[2]);
        assert!(
            resumed.iter().any(|v| v["index"] == 0 && v["delta"]["partial_json"] == "1}"),
            "claude: the first call keeps streaming: {resumed:?}"
        );
        assert!(!resumed.iter().any(|v| v["index"] == 1), "claude: {resumed:?}");
        let all: Vec<Frame> = steps.into_iter().flatten().chain(tail).collect();
        assert_eq!(tool_calls_of(Format::Claude, &all), expected);

        let (steps, tail) = render_chat_chunks(Format::Responses, &chunks);
        let held = frames_json(&steps[1]);
        assert!(held.is_empty(), "responses: the second call must stay buffered: {held:?}");
        let resumed = frames_json(&steps[2]);
        assert!(!resumed.iter().any(|v| v["output_index"] == 1), "responses: {resumed:?}");
        let all: Vec<Frame> = steps.into_iter().flatten().chain(tail).collect();
        assert_eq!(tool_calls_of(Format::Responses, &all), expected);

        let (steps, tail) = render_chat_chunks(Format::Gemini, &chunks);
        assert!(steps[1].is_empty(), "gemini: nothing may go out while the first call is partial");
        let all: Vec<Frame> = steps.into_iter().flatten().chain(tail).collect();
        assert_eq!(tool_calls_of(Format::Gemini, &all), expected);
    }

    #[test]
    fn sequential_tool_calls_stream_incrementally_across_renderers() {
        // Without finish(): tool 0 closes on tool 1 start (complete JSON or ToolEnd), and
        // tool 1 streams its own argument deltas immediately before the stream ends.
        for with_end in [false, true] {
            let mut cr = claude::Renderer::new("claude-sonnet-5-5");
            let mut cframes = Vec::new();
            cr.push(&Event::ToolStart { key: 0, id: "call_0".into(), name: "first".into() }, &mut cframes);
            cr.push(&Event::ToolArgs { key: 0, delta: r#"{"x":1}"#.into() }, &mut cframes);
            if with_end {
                cr.push(&Event::ToolEnd { key: 0 }, &mut cframes);
            }
            cr.push(&Event::ToolStart { key: 1, id: "call_1".into(), name: "second".into() }, &mut cframes);
            cr.push(&Event::ToolArgs { key: 1, delta: r#"{"y":"#.into() }, &mut cframes);
            let parsed: Vec<Value> = cframes.iter().filter_map(|f| serde_json::from_str(&f.data).ok()).collect();
            assert!(
                parsed.iter().any(|v| v["type"] == "content_block_stop" && v["index"] == 0),
                "claude tool 0 must close before finish (with_end={with_end}): {parsed:?}"
            );
            assert!(
                parsed.iter().any(|v| v["type"] == "content_block_delta"
                    && v["index"] == 1
                    && v["delta"]["partial_json"] == r#"{"y":"#),
                "claude tool 1 must stream args before finish (with_end={with_end}): {parsed:?}"
            );

            let mut rr = responses::Renderer::new("gpt-6-astra", &Request::default());
            let mut rframes = Vec::new();
            rr.push(&Event::ToolStart { key: 0, id: "call_0".into(), name: "first".into() }, &mut rframes);
            rr.push(&Event::ToolArgs { key: 0, delta: r#"{"x":1}"#.into() }, &mut rframes);
            if with_end {
                rr.push(&Event::ToolEnd { key: 0 }, &mut rframes);
            }
            rr.push(&Event::ToolStart { key: 1, id: "call_1".into(), name: "second".into() }, &mut rframes);
            rr.push(&Event::ToolArgs { key: 1, delta: r#"{"y":"#.into() }, &mut rframes);
            let rparsed: Vec<Value> = rframes.iter().filter_map(|f| serde_json::from_str(&f.data).ok()).collect();
            assert!(
                rparsed.iter().any(|v| v["type"] == "response.output_item.done" && v["output_index"] == 0),
                "responses tool 0 must finish before stream end (with_end={with_end}): {rparsed:?}"
            );
            assert!(
                rparsed.iter().any(|v| v["type"] == "response.function_call_arguments.delta"
                    && v["output_index"] == 1
                    && v["delta"] == r#"{"y":"#),
                "responses tool 1 must stream args before stream end (with_end={with_end}): {rparsed:?}"
            );

            let mut gr = gemini::Renderer::new("gemini-4-neon");
            let mut gframes = Vec::new();
            gr.push(&Event::ToolStart { key: 0, id: "call_0".into(), name: "first".into() }, &mut gframes);
            gr.push(&Event::ToolArgs { key: 0, delta: r#"{"x":1}"#.into() }, &mut gframes);
            if with_end {
                gr.push(&Event::ToolEnd { key: 0 }, &mut gframes);
            }
            gr.push(&Event::ToolStart { key: 1, id: "call_1".into(), name: "second".into() }, &mut gframes);
            assert!(
                gframes.iter().any(|f| f.data.contains(r#""name":"first""#)),
                "gemini tool 0 must emit before stream end (with_end={with_end})"
            );
        }
    }

    #[test]
    fn claude_parse_request_preserves_output_config_format_and_skips_assistant_images() {
        let body = json!({
            "model": "gpt-6-astra",
            "output_config": {
                "format": {
                    "type": "json_schema",
                    "schema": {
                        "type": "object",
                        "properties": { "ok": { "type": "boolean" }, "note": { "type": "string" } },
                        "required": ["ok"]
                    }
                }
            },
            "messages": [{"role": "user", "content": "hi"}]
        });
        let req = claude::parse_request(&body).unwrap();
        assert!(matches!(req.response_format, Some(crate::ir::ResponseFormat::JsonSchema { strict: false, .. })));
        let chat_req = chat::build_request(&req, "gpt-6-astra");
        assert_eq!(chat_req["response_format"]["json_schema"]["strict"], false);
        let resp_req = responses::build_request(
            &req,
            "gpt-6-astra",
            &responses::BuildOpts { chatgpt_backend: false, custom_tools: false, default_reasoning: false },
        );
        assert_eq!(resp_req["text"]["format"]["strict"], false);

        let with_assistant_img = Request {
            messages: vec![
                Message { role: Role::User, parts: vec![Part::Text("draw".into())] },
                Message {
                    role: Role::Assistant,
                    parts: vec![
                        Part::Text("here".into()),
                        Part::Image(crate::ir::Image::Base64 { mime: "image/png".into(), data: "AA==".into() }),
                    ],
                },
            ],
            ..Default::default()
        };
        let built = claude::build_request(&with_assistant_img, "claude-sonnet-5-5");
        let assistant_blocks = built["messages"][1]["content"].as_array().unwrap();
        assert!(assistant_blocks.iter().all(|b| b["type"] != "image"));
    }

    #[test]
    fn gemini_multimodal_tool_response_is_gated_to_gemini_3_and_up() {
        let req = Request {
            messages: vec![
                Message {
                    role: Role::Assistant,
                    parts: vec![Part::ToolCall { id: "c1".into(), name: "snap".into(), args: "{}".into(), sig: None }],
                },
                Message {
                    role: Role::User,
                    parts: vec![Part::ToolResult {
                        id: "c1".into(),
                        name: Some("snap".into()),
                        content: vec![
                            Part::Text("done".into()),
                            Part::Image(crate::ir::Image::Base64 { mime: "image/png".into(), data: "AA==".into() }),
                        ],
                        is_error: false,
                    }],
                },
            ],
            ..Default::default()
        };
        let g3 = gemini::build_request(&req, "gemini-3-pro");
        assert!(g3["contents"][1]["parts"][0]["functionResponse"].get("parts").is_some());
        let g25 = gemini::build_request(&req, "gemini-2.5-pro");
        assert!(g25["contents"][1]["parts"][0]["functionResponse"].get("parts").is_none());
        let claude_ag = gemini::build_request(&req, "claude-sonnet-4-6");
        assert!(claude_ag["contents"][1]["parts"][0]["functionResponse"].get("parts").is_none());
    }

    #[test]
    fn stream_parsers_handle_null_error_array_chunks_refusals_and_split_signatures() {
        // Chat: `"error": null` must not fail stream, and string rate-limit code maps to 429.
        let mut cp = chat::Parser::default();
        let mut evs = Vec::new();
        cp.feed(
            &crate::sse::SseEvent {
                event: None,
                data: json!({"id":"1","error":null,"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]})
                    .to_string(),
            },
            &mut evs,
        );
        assert!(evs.iter().any(|e| matches!(e, Event::Text(t) if t == "ok")));
        assert!(!evs.iter().any(|e| matches!(e, Event::Error { .. })));

        let mut cp2 = chat::Parser::default();
        let mut evs2 = Vec::new();
        cp2.feed(
            &crate::sse::SseEvent {
                event: None,
                data: json!({"error":{"code":"rate_limit_exceeded","message":"slow down"}}).to_string(),
            },
            &mut evs2,
        );
        assert!(matches!(evs2.last(), Some(Event::Error { status: 429, .. })));

        // Gemini: array-wrapped SSE error chunk must emit Event::Error, and thoughtSignature on text must survive.
        let mut gp = gemini::Parser::default();
        let mut gevs = Vec::new();
        gp.feed(
            &crate::sse::SseEvent { event: None, data: json!([{"error":{"code":429,"message":"quota"}}]).to_string() },
            &mut gevs,
        );
        assert!(matches!(gevs.last(), Some(Event::Error { status: 429, .. })));

        let mut gp2 = gemini::Parser::default();
        let mut gevs2 = Vec::new();
        gp2.feed(
            &crate::sse::SseEvent {
                event: None,
                data: json!({"candidates":[{"content":{"parts":[{"text":"Answer","thoughtSignature":"sig_txt"}]},"finishReason":"STOP"}]}).to_string(),
            },
            &mut gevs2,
        );
        assert!(gevs2.iter().any(|e| matches!(e, Event::ReasoningSig(Sig::Gemini(s)) if s == "sig_txt")));

        // Responses: summary-only reasoning on output_item.done + refusal delta/done.
        let mut rp = responses::Parser::default();
        let mut revs = Vec::new();
        for data in [
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"step 1"},{"type":"summary_text","text":"step 2"}],"encrypted_content":"enc_1"}}),
            json!({"type":"response.refusal.delta","output_index":1,"delta":"cannot comply"}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ] {
            rp.feed(&crate::sse::SseEvent { event: None, data: data.to_string() }, &mut revs);
        }
        assert!(matches!(&revs[0], Event::Reasoning(t) if t == "step 1\n\nstep 2"));
        assert!(matches!(&revs[1], Event::ReasoningSig(Sig::Codex { encrypted, .. }) if encrypted == "enc_1"));
        assert!(revs.iter().any(|e| matches!(e, Event::Text(t) if t == "cannot comply")));

        // Claude: later signature_delta replaces earlier one at content_block_stop, and empty deltas are ignored.
        let mut clp = claude::Parser::default();
        let mut clevs = Vec::new();
        for data in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_1"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_2"}}),
            json!({"type":"content_block_stop","index":0}),
        ] {
            clp.feed(&crate::sse::SseEvent { event: None, data: data.to_string() }, &mut clevs);
        }
        let sigs: Vec<_> = clevs.iter().filter(|e| matches!(e, Event::ReasoningSig(_))).collect();
        assert_eq!(sigs.len(), 1);
        assert!(matches!(sigs[0], Event::ReasoningSig(Sig::Claude(s)) if s == "sig_2"));
        assert!(!clevs.iter().any(|e| matches!(e, Event::Reasoning(t) if t.is_empty())));
    }
}
