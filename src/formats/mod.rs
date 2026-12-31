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

use serde::de::{Error as _, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::ir::{Aggregate, CacheTextBlock, Event, Format, Message, Part, Request, Role, Usage};
use crate::sse::ByteEvent;
#[cfg(test)]
use crate::sse::SseEvent;

/// Explicit HTTP errors can occur inside successful JSON or SSE responses.
/// A symbolic status such as "failed" must not hide a numeric timeout code.
pub(crate) fn error_http_status(envelope: &Value) -> Option<u16> {
    let error = envelope.get("error").filter(|v| v.is_object()).unwrap_or(envelope);
    [&envelope["status"], &error["status"], &error["code"]].into_iter().find_map(|value| {
        value
            .as_u64()
            .and_then(|s| u16::try_from(s).ok())
            .or_else(|| value.as_str().and_then(|s| s.trim().parse::<u16>().ok()))
            .filter(|s| (400..=599).contains(s))
    })
}

fn object<const N: usize>(entries: [(&str, Value); N]) -> Value {
    let mut map = Map::with_capacity(N);
    for (key, value) in entries {
        map.insert(key.into(), value);
    }
    Value::Object(map)
}

pub(super) fn update_trailing_newlines(prev: u8, chunk: &str) -> u8 {
    let mut n = prev;
    for b in chunk.bytes() {
        if b == b'\n' {
            n = (n + 1).min(2);
        } else {
            n = 0;
        }
    }
    n
}

pub(super) fn blank_line_separator(prev_trailing: u8, next: &str) -> &'static str {
    let leading = next.bytes().take_while(|&b| b == b'\n').take(2).count() as u8;
    match (prev_trailing + leading).min(2) {
        0 => "\n\n",
        1 => "\n",
        _ => "",
    }
}

pub(crate) fn push_separated(dst: &mut String, piece: &str) {
    if piece.is_empty() {
        return;
    }
    if !dst.is_empty() {
        let trailing = dst.bytes().rev().take_while(|&b| b == b'\n').take(2).count() as u8;
        dst.push_str(blank_line_separator(trailing, piece));
    }
    dst.push_str(piece);
}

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
pub struct Frame<T = String> {
    pub event: Option<Cow<'static, str>>,
    pub data: T,
    /// True when native passthrough already verified this frame is a plain text
    /// delta, letting downstream history and shutdown observers skip re-scanning it.
    pub(crate) text_delta: bool,
}

impl Frame {
    pub fn data(data: impl Into<String>) -> Self {
        Self { event: None, data: data.into(), text_delta: false }
    }
    pub fn named(event: &'static str, data: impl Into<String>) -> Self {
        Self { event: Some(Cow::Borrowed(event)), data: data.into(), text_delta: false }
    }
    pub fn into_bytes(self) -> WireFrame {
        WireFrame { event: self.event, data: self.data.into(), text_delta: self.text_delta }
    }
}

pub type WireFrame = Frame<bytes::Bytes>;

impl WireFrame {
    pub fn new(event: Option<Cow<'static, str>>, data: bytes::Bytes) -> Self {
        Self { event, data, text_delta: false }
    }

    pub fn fast_delta(event: Option<Cow<'static, str>>, data: bytes::Bytes) -> Self {
        Self { event, data, text_delta: true }
    }

    pub fn from_data(data: impl Into<bytes::Bytes>) -> Self {
        Self { event: None, data: data.into(), text_delta: false }
    }

    pub fn named_bytes(event: &'static str, data: impl Into<bytes::Bytes>) -> Self {
        Self { event: Some(Cow::Borrowed(event)), data: data.into(), text_delta: false }
    }

    pub fn data_str(&self) -> &str {
        std::str::from_utf8(&self.data).expect("frame contains UTF-8")
    }

    /// Appends the SSE encoding to a buffer that may already hold other frames.
    pub fn write_sse(&self, out: &mut bytes::BytesMut) {
        if let Some(event) = &self.event {
            out.extend_from_slice(b"event: ");
            out.extend_from_slice(event.as_bytes());
            out.extend_from_slice(b"\n");
        }
        out.extend_from_slice(b"data: ");
        out.extend_from_slice(&self.data);
        out.extend_from_slice(b"\n\n");
    }
}

pub trait StreamParser: Send {
    /// One event whose data the caller already parsed (`None` when it isn't JSON), so
    /// a stream that also reads usage and quota from each event parses it once.
    fn feed_event(&mut self, name: Option<&str>, data: &str, v: Option<&Value>, out: &mut Vec<Event>);

    fn feed_bytes(&mut self, ev: &ByteEvent, v: Option<&Value>, out: &mut Vec<Event>) {
        self.feed_event(ev.event.as_deref(), ev.data_str(), v, out);
    }

    /// Keeps parser state synchronized when native passthrough skips DOM parsing of
    /// a verified plain text delta (marking its Responses `output_index`, `content_index`,
    /// and `item_id` as seen without per-delta allocations).
    fn note_fast_text_delta(
        &mut self,
        _output_index: Option<usize>,
        _content_index: usize,
        _item_id: Option<&str>,
        _non_empty: bool,
    ) {
    }

    /// Controls whether explicitly empty `response.incomplete` endings (0 output
    /// tokens, empty output, no streamed content) are converted into a 502 error.
    fn set_reject_empty_incomplete(&mut self, _reject: bool) {}

    #[cfg(test)]
    fn feed_value(&mut self, ev: &SseEvent, v: Option<&Value>, out: &mut Vec<Event>) {
        self.feed_event(ev.event.as_deref(), &ev.data, v, out);
    }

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
                        Some("text" | "input_text" | "output_text" | "image_url" | "input_image" | "input_audio")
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

/// Whether native passthrough can forward this frame without parsing a JSON tree.
/// The allowlists only admit text; metadata, usage and errors take the normal path.
pub fn is_fast_passthrough_text_delta(format: Format, sse_event: Option<&str>, data: &str) -> bool {
    match format {
        Format::Responses if sse_event.is_none_or(|name| name == "response.output_text.delta") => {
            responses::passthrough_text_delta(data).is_some()
        }
        Format::Claude if sse_event.is_none_or(|name| name == "content_block_delta") => {
            claude::is_passthrough_text_delta(data)
        }
        _ => false,
    }
}

/// Like [`is_fast_passthrough_text_delta`], and updates `parser` with any state a
/// later frame depends on (such as Responses `output_index` text-seen tracking).
pub fn observe_fast_passthrough_text_delta(
    format: Format,
    sse_event: Option<&str>,
    data: &str,
    parser: &mut dyn StreamParser,
) -> bool {
    match format {
        Format::Responses if sse_event.is_none_or(|name| name == "response.output_text.delta") => {
            let Some(delta) = responses::passthrough_text_delta(data) else { return false };
            let item_id = delta.item_id.as_ref().map(|s| s.as_cow());
            parser.note_fast_text_delta(
                delta.output_index.map(|n| n as usize),
                delta.content_index.unwrap_or_default() as usize,
                item_id.as_deref(),
                !delta.delta.is_empty(),
            );
            true
        }
        Format::Claude if sse_event.is_none_or(|name| name == "content_block_delta") => {
            claude::is_passthrough_text_delta(data)
        }
        _ => false,
    }
}

fn text_delta_object<'de, T: Deserialize<'de>>(data: &'de str) -> Option<T> {
    if !data.trim_ascii_start().starts_with('{') || escaped_key(data) {
        return None;
    }
    serde_json::from_str(data).ok()
}

// serde_json decodes escaped keys into a scratch buffer. Only admit literal
// keys so a successful classification never needs that allocation.
fn escaped_key(data: &str) -> bool {
    if !data.as_bytes().contains(&b'\\') {
        return false;
    }
    let mut in_string = false;
    let mut had_escape = false;
    let mut escaped_byte = None;
    for (offset, marker) in data.match_indices(['"', '\\']) {
        if escaped_byte == Some(offset) {
            continue;
        }
        if marker == "\\" {
            had_escape = true;
            escaped_byte = Some(offset + 1);
        } else {
            if in_string && had_escape && data[offset + 1..].trim_ascii_start().starts_with(':') {
                return true;
            }
            in_string = !in_string;
            had_escape = false;
        }
    }
    false
}

// Derived structs also accept positional arrays. Fields whose JSON type must be
// an object use this adapter to select only the map visitor.
fn deserialize_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Object<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Object(std::marker::PhantomData))
}

struct StrOnly<'a>(&'a str);

impl<'de: 'a, 'a> Deserialize<'de> for StrOnly<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <&RawValue>::deserialize(deserializer)?;
        let raw = value.get();
        if raw.starts_with('"') && valid_string_surrogates(raw) {
            Ok(Self(raw))
        } else {
            Err(D::Error::custom("expected a JSON string"))
        }
    }
}

impl StrOnly<'_> {
    fn append_to(&self, text: &mut String) {
        let unquoted = &self.0[1..self.0.len() - 1];
        if unquoted.as_bytes().contains(&b'\\') {
            let decoded: String = serde_json::from_str(self.0).expect("validated JSON string");
            text.push_str(&decoded);
        } else {
            text.push_str(unquoted);
        }
    }

    fn as_cow(&self) -> std::borrow::Cow<'_, str> {
        let unquoted = &self.0[1..self.0.len() - 1];
        if unquoted.as_bytes().contains(&b'\\') {
            std::borrow::Cow::Owned(serde_json::from_str(self.0).expect("validated JSON string"))
        } else {
            std::borrow::Cow::Borrowed(unquoted)
        }
    }

    fn is_empty(&self) -> bool {
        self.0 == "\"\""
    }
}

// RawValue checks string syntax without unescaping. It accepts isolated UTF-16
// surrogates, which the DOM rejects, so check that each pair is complete here.
fn valid_string_surrogates(mut raw: &str) -> bool {
    while let Some((_, escape)) = raw.split_once('\\') {
        let Some(unicode) = escape.strip_prefix('u') else {
            raw = &escape[1..];
            continue;
        };
        let Some(unit) = code_unit(unicode) else { return false };
        raw = &unicode[4..];
        match unit {
            0xd800..=0xdbff => {
                let Some(low) = raw.strip_prefix("\\u") else { return false };
                if !code_unit(low).is_some_and(|unit| (0xdc00..=0xdfff).contains(&unit)) {
                    return false;
                }
                raw = &low[4..];
            }
            0xdc00..=0xdfff => return false,
            _ => {}
        }
    }
    true
}

fn code_unit(s: &str) -> Option<u16> {
    u16::from_str_radix(s.get(..4)?, 16).ok()
}

/// Chat has an index on every delta. The other formats close a tool when
/// the next item starts, while Chat and Devin can still send its arguments.
/// Stream the first call immediately and keep later items in start order
/// until EOF. Even a finish reason can precede the last arguments and usage.
pub struct Renderer {
    inner: Box<dyn StreamRenderer>,
    indexed: bool,
    first: Option<usize>,
    pending: Vec<Event>,
    tools: std::collections::HashMap<usize, (String, Option<crate::ir::Sig>)>,
    pub(crate) buffered_bytes: usize,
}

impl Renderer {
    pub fn push(&mut self, ev: &Event, out: &mut Vec<Frame>) {
        use crate::ir::Sig;
        if self.indexed {
            return self.inner.push(ev, out);
        }
        let Some(first) = self.first else {
            if let Event::ToolStart { key, .. } = ev {
                self.first = Some(*key);
            }
            return self.inner.push(ev, out);
        };
        let sig_size = |sig: &Sig| match sig {
            Sig::Gemini(s) | Sig::Claude(s) | Sig::Devin(s) => s.len(),
            Sig::Codex { id, encrypted } => id.as_ref().map_or(0, String::len) + encrypted.len(),
        };
        let bytes = match ev {
            Event::Error { .. } => {
                self.pending.clear();
                self.tools.clear();
                self.buffered_bytes = 0;
                return self.inner.push(ev, out);
            }
            Event::Usage(_) | Event::Finish(_) | Event::Start { .. } | Event::ReasoningStart => {
                return self.inner.push(ev, out);
            }
            Event::ToolArgs { key, .. } | Event::ToolSig { key, .. } if *key == first => {
                return self.inner.push(ev, out);
            }
            Event::ToolStart { key, id, name } => {
                self.tools.entry(*key).or_default();
                id.len() + name.len()
            }
            Event::ToolArgs { key, delta } => {
                if let Some((args, _)) = self.tools.get_mut(key) {
                    args.push_str(delta);
                    self.buffered_bytes += delta.len();
                }
                return;
            }
            Event::ToolSig { key, sig } => {
                if let Some((_, saved)) = self.tools.get_mut(key) {
                    self.buffered_bytes += sig_size(sig);
                    *saved = Some(sig.clone());
                }
                return;
            }
            Event::Image { mime, data } => mime.len() + data.len(),
            Event::ReasoningSig(sig) => sig_size(sig),
            Event::Text(s) | Event::Reasoning(s) | Event::Commentary(s) | Event::RedactedReasoning(s) => s.len(),
            Event::MessageBreak => 0,
        };
        self.buffered_bytes += bytes + std::mem::size_of::<Event>();
        self.pending.push(ev.clone());
    }

    pub fn finish(&mut self, out: &mut Vec<Frame>) {
        for ev in self.pending.drain(..) {
            self.inner.push(&ev, out);
            if let Event::ToolStart { key, .. } = ev
                && let Some((delta, sig)) = self.tools.remove(&key)
            {
                if !delta.is_empty() {
                    self.inner.push(&Event::ToolArgs { key, delta }, out);
                }
                if let Some(sig) = sig {
                    self.inner.push(&Event::ToolSig { key, sig }, out);
                }
            }
        }
        self.inner.finish(out);
    }
}

pub fn renderer(format: Format, model: &str, req: &Request) -> Renderer {
    let inner: Box<dyn StreamRenderer> = match format {
        Format::Chat => Box::new(chat::Renderer::new(model, req.include_usage)),
        Format::Claude => Box::new(claude::Renderer::new(model)),
        Format::Responses => Box::new(responses::Renderer::new(model, req)),
        Format::Gemini => Box::new(gemini::Renderer::new(model)),
    };
    Renderer {
        inner,
        indexed: format == Format::Chat,
        first: None,
        pending: vec![],
        tools: Default::default(),
        buffered_bytes: 0,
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

/// Normalizes Google/Gemini HTTP 400 input-token-limit messages with Anthropic's
/// canonical `"prompt is too long: "` prefix so Claude Code can trigger automatic compaction.
pub(crate) fn claude_prompt_too_long_message(status: u16, message: &str) -> std::borrow::Cow<'_, str> {
    if status != 400 {
        return std::borrow::Cow::Borrowed(message);
    }
    let trimmed = message.trim_start();
    let prefix = "prompt is too long";
    if trimmed.len() >= prefix.len()
        && trimmed.is_char_boundary(prefix.len())
        && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        return std::borrow::Cow::Borrowed(message);
    }
    let lower = message.to_ascii_lowercase();
    if let Some(pos) = lower.find("input token count")
        && lower[pos + "input token count".len()..].contains("exceeds the maximum")
    {
        return std::borrow::Cow::Owned(format!("prompt is too long: {message}"));
    }
    std::borrow::Cow::Borrowed(message)
}

/// An upstream's rejection, translated into the client's dialect. Claude says a prompt
/// overflowed its context only in words ("prompt is too long: …"); OpenAI clients look
/// for the `context_length_exceeded` code. Conversely, Google's input-token-limit 400
/// is prefixed with `"prompt is too long: "` when answering Claude clients.
pub fn translated_error_body(format: Format, upstream: Format, status: u16, message: &str) -> Value {
    let msg = if format == Format::Claude && upstream == Format::Gemini {
        claude_prompt_too_long_message(status, message)
    } else {
        std::borrow::Cow::Borrowed(message)
    };
    let mut body = error_body(format, status, &msg);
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ir::{Event, Part, Sig};
    use crate::sse::SseEvent;

    fn sse(data: serde_json::Value) -> SseEvent {
        SseEvent { event: None, data: data.to_string() }
    }

    #[test]
    fn passthrough_text_allowlist_matches_dom_parser_and_observers() {
        let cases = [
            (
                Format::Responses,
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","delta":"hello"}"#,
                "hello",
            ),
            (
                Format::Responses,
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","sequence_number":2,"item_id":"msg_a","output_index":1,"content_index":0,"logprobs":[],"obfuscation":"abc","delta":"\"\n\u2014\ud83d\ude80"}"#,
                "\"\n—🚀",
            ),
            (
                Format::Responses,
                "response.output_text.delta",
                r#"{"delta":" \\uD800 ","logprobs":[{"token":"\"","bytes":[34],"logprob":-0.1,"top_logprobs":[{"token":"x","logprob":-4.1}]}],"type":"response.output_text.delta"}"#,
                " \\uD800 ",
            ),
            (
                Format::Claude,
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"\"\n\u2014"}}"#,
                "\"\n—",
            ),
            (
                Format::Claude,
                "content_block_delta",
                r#"{"delta":{"text":"","type":"text_delta"},"index":0,"type":"content_block_delta"}"#,
                "",
            ),
        ];
        let seed = json!({
            "type": "response.created",
            "response": {
                "id": "resp_prior", "model": "prior", "service_tier": "flex",
                "usage": {"input_tokens":10,"output_tokens":2},
                "prompt_cache_diagnostics":{"type":"cache_hit"},
                "output":[{"type":"web_search_call"}],
            },
        });
        for (format, name, data, text) in cases {
            for event in [None, Some(name)] {
                assert!(is_fast_passthrough_text_delta(format, event, data), "{data}");
                let value = serde_json::from_str(data).unwrap();
                let sse = SseEvent { event: event.map(str::to_owned), data: data.into() };
                let mut events = Vec::new();
                parser(format).feed_value(&sse, Some(&value), &mut events);
                assert!(matches!(events.as_slice(), [Event::Text(t)] if t == text), "{events:?}");

                let mut usage = crate::usage::types::Observation::new("proxy", "delta".into(), "test", 0);
                crate::usage::capture::observe(&mut usage, &seed);
                let prior_usage = usage.clone();
                crate::usage::capture::observe(&mut usage, &value);
                assert_eq!(usage, prior_usage);

                let cache = crate::cache::DiagnosticObserver::default();
                cache.observe(&seed);
                let prior_cache = cache.snapshot();
                assert!(prior_cache.is_some());
                cache.observe(&value);
                assert_eq!(cache.snapshot(), prior_cache);
            }
        }
    }

    #[test]
    fn passthrough_text_rejects_noncanonical_or_observable_frames() {
        const RESPONSES: &str = r#"{"type":"response.output_text.delta","delta":"ok"}"#;
        const CLAUDE: &str = r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#;
        for (format, data) in [(Format::Responses, RESPONSES), (Format::Claude, CLAUDE)] {
            assert!(!is_fast_passthrough_text_delta(format, Some("response.completed"), data));
            for (field, value) in [
                ("usage", r#"{"output_tokens":9}"#),
                ("error", r#"{"message":"refused"}"#),
                ("id", r#""resp_1""#),
                ("model", r#""model""#),
                ("service_tier", r#""priority""#),
                ("inference_geo", r#""us""#),
                ("response", "{}"),
                ("message", "{}"),
                ("prompt_cache_diagnostics", r#"{"type":"cache_miss"}"#),
                ("unknown", "null"),
                (r"\u0075sage", "{}"),
                ("type", r#""error""#),
            ] {
                let data = format!("{},\"{field}\":{value}}}", data.strip_suffix('}').unwrap());
                assert!(!is_fast_passthrough_text_delta(format, None, &data), "{data}");
            }
        }
        for format in [Format::Chat, Format::Gemini] {
            assert!(!is_fast_passthrough_text_delta(format, None, RESPONSES));
            assert!(!is_fast_passthrough_text_delta(format, None, CLAUDE));
        }
        for data in [
            r#"{"type":"response.output_text.delta","delta":3}"#,
            r#"{"type":"response.output_text.delta","delta":null}"#,
            r#"{"type":"response.output_text.delta","delta":[]}"#,
            r#"{"type":"response.output_text.delta","delta":"ok","delta":"ok"}"#,
            r#"{"type":"response.output_text.delta","delta":"ok","output_index":null,"output_index":0}"#,
            r#"{"type":"response.output_text.delta","delta":"ok","logprobs":[{"token":"x","logprob":1e999}]}"#,
            r#"{"type":"response.output_text.delta","delta":"ok","logprobs":[{"token":"x","logprob":-1,"logprob":-2}]}"#,
            r#"{"type":"response.output_text.delta","delta":"\ud800"}"#,
            r#"{"type":"response.output_text.delta","delta":"\ud800\ud800"}"#,
            r#"{"type":"response.output_text.delta","delta":"\udc00"}"#,
            r#"{"type":"response.output_text.delta","delta":"\q"}"#,
            r#"{"type":"response.output_text.delta","d\u0065lta":"ok"}"#,
            r#"{"type":"response.output_text.delt\u0061","delta":"ok"}"#,
            r#"{"type":"response.output_text.done","delta":"ok"}"#,
            r#"{"type":"response.output_text.delta"}"#,
            r#"{"type":"response.output_text.delta","delta":"ok""#,
            r#"{"type":"response.output_text.delta","delta":"ok"} {}"#,
        ] {
            assert!(!is_fast_passthrough_text_delta(Format::Responses, None, data), "{data}");
        }
        for data in [
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":0}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok","usage":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok","text":"again"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","type":"thinking_delta","text":"ok"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","text":"ok"}}"#,
            r#"{"type":"content_block_delta","index":-1,"delta":{"type":"text_delta","text":"ok"}}"#,
            r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":["text_delta","ok"]}"#,
            r#"["content_block_delta",0,{"type":"text_delta","text":"ok"}]"#,
        ] {
            assert!(!is_fast_passthrough_text_delta(Format::Claude, None, data), "{data}");
        }
    }

    #[test]
    fn fast_responses_text_retains_aggregate_and_parser_state() {
        let mut fast_parser = responses::Parser::default();
        let mut full_parser = responses::Parser::default();
        let mut fast = Aggregate::default();
        let mut full = Aggregate::default();
        let mut events = Vec::new();
        for data in [
            r#"{"type":"response.output_text.delta","output_index":1,"delta":"hi "}"#,
            r#"{"type":"response.output_text.delta","output_index":1,"delta":"\u2014"}"#,
            r#"{"type":"response.output_text.delta","output_index":2,"delta":""}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message","content":[{"text":"hi —"}]}}"#,
            r#"{"type":"response.output_item.done","output_index":2,"item":{"type":"message","content":[{"text":"suppressed"}]}}"#,
            r#"{"type":"response.output_item.done","output_index":3,"item":{"type":"message","content":[{"text":" fallback"}]}}"#,
        ] {
            let frame = SseEvent { event: None, data: data.into() };
            full_parser.feed(&frame, &mut events);
            for ev in events.drain(..) {
                full.push(&ev);
            }
            if !fast_parser.append_passthrough_text_delta(data, &mut fast) {
                fast_parser.feed(&frame, &mut events);
                for ev in events.drain(..) {
                    fast.push(&ev);
                }
            }
        }
        assert!(
            matches!(fast.parts.as_slice(), [Part::Text(a), Part::Text(b)] if a == "hi —" && b == " fallback"),
            "{:?}",
            fast.parts
        );
        assert!(
            matches!(full.parts.as_slice(), [Part::Text(a), Part::Text(b)] if a == "hi —" && b == " fallback"),
            "{:?}",
            full.parts
        );
        assert_eq!(crate::ir::parts_text(&fast.parts), crate::ir::parts_text(&full.parts));
    }

    fn translated_cache_request(source: Format, target: Format, body: &Value) -> Result<Value, String> {
        let req = parse_request(source, body)?;
        let mut out = match target {
            Format::Chat => chat::build_request(&req, "gpt-6-astra"),
            Format::Responses => responses::build_request(
                &req,
                "gpt-6-astra",
                &responses::BuildOpts {
                    chatgpt_backend: false,
                    custom_tools: true,
                    default_reasoning: false,
                    ..Default::default()
                },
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
        for model in [
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-fable-5-1",
            "claude-fable-5-2",
            "claude-mythos-5-2",
        ] {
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
            &responses::BuildOpts {
                chatgpt_backend: true,
                custom_tools: true,
                default_reasoning: true,
                ..Default::default()
            },
        );
        let reasoning = out["input"].as_array().unwrap().iter().find(|i| i["type"] == "reasoning").unwrap();
        assert_eq!(reasoning["encrypted_content"], "ENC");
    }

    #[test]
    fn interleaved_calls_stream_like_the_full_response_even_after_an_early_finish() {
        let mut source = parser(Format::Chat);
        let mut events = Vec::new();
        for (index, args) in [(0, "{\"x\":"), (1, "{\"y\":"), (0, "1}"), (1, "2}")] {
            let call = json!({"index":index, "id":format!("c{index}"), "function":{"name":"read","arguments":args}});
            source.feed(&sse(json!({"choices":[{"delta":{"tool_calls":[call]}}]})), &mut events);
            if index == 1 && args.starts_with('{') {
                source.feed(&sse(json!({"choices":[{"finish_reason":"tool_calls"}]})), &mut events);
            }
        }
        events.push(Event::ToolSig { key: 1, sig: Sig::Gemini("signature".into()) });
        events.push(Event::Usage(Usage { output: 9, ..Default::default() }));
        let req = Request::default();
        let mut full = Aggregate::default();
        events.iter().for_each(|ev| full.push(ev));
        for format in [Format::Responses, Format::Claude, Format::Gemini] {
            let mut r = renderer(format, "m", &req);
            let mut frames = Vec::new();
            for ev in &events {
                r.push(ev, &mut frames);
            }
            assert!(frames.iter().all(|f| !matches!(
                f.event.as_deref(),
                Some("response.function_call_arguments.done" | "content_block_stop")
            )));
            if format != Format::Gemini {
                assert!(frames.iter().any(|f| f.data.contains(r#"{\"x\":"#)), "first call streams immediately");
            }
            r.finish(&mut frames);
            let mut decoded = parser(format);
            let mut streamed = Vec::new();
            for frame in frames {
                decoded.feed(&SseEvent { event: frame.event.map(Cow::into_owned), data: frame.data }, &mut streamed);
            }
            let calls = |events: Vec<Event>| {
                let mut agg = Aggregate::default();
                events.iter().for_each(|ev| agg.push(ev));
                assert_eq!(agg.usage.output, 9);
                agg.parts
                    .into_iter()
                    .filter_map(|p| match p {
                        Part::ToolCall { id, name, args, sig, .. } => Some((id, name, args, sig)),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let actual = calls(streamed);
            assert_eq!(actual, calls(full_to_events(format, &render_full(format, &full, "m", &req))), "{format:?}");
            assert_eq!(actual.len(), 2);
            assert_eq!(actual[0].2, r#"{"x":1}"#);
            assert_eq!(actual[1].2, r#"{"y":2}"#);
            if format == Format::Gemini {
                assert_eq!(actual[1].3, Some(Sig::Gemini("signature".into())));
            }
        }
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
    fn allowed_tools_and_gemini_allowlists_never_widen_permitted_tools() {
        use crate::ir::ToolChoice;
        let responses_req = json!({
            "model": "gpt-6-astra",
            "input": [{"role": "user", "content": "hi"}],
            "tools": [
                {"type": "function", "name": "read", "parameters": {"type": "object", "properties": {}}},
                {"type": "function", "name": "write", "parameters": {"type": "object", "properties": {}}},
                {"type": "function", "name": "delete", "parameters": {"type": "object", "properties": {}}}
            ],
            "tool_choice": {
                "type": "allowed_tools",
                "mode": "required",
                "tools": [{"type": "function", "name": "read"}, {"type": "function", "name": "write"}]
            }
        });
        let ir = responses::parse_request(&responses_req).unwrap();
        assert_eq!(ir.tool_choice, ToolChoice::Allowed { required: true, tools: vec!["read".into(), "write".into()] });

        let claude_out = claude::build_request(&ir, "claude-haiku-5-5");
        let claude_names: Vec<&str> =
            claude_out["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(claude_names, vec!["read", "write"]);
        assert_eq!(claude_out["tool_choice"]["type"], "any");

        let chat_out = chat::build_request(&ir, "gpt-6-astra");
        let chat_names: Vec<&str> =
            chat_out["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
        assert_eq!(chat_names, vec!["read", "write"]);
        assert_eq!(chat_out["tool_choice"], "required");

        let gemini_out = gemini::build_request(&ir, "gemini-4-neon");
        let g_names: Vec<&str> = gemini_out["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(g_names, vec!["read", "write"]);
        assert_eq!(gemini_out["toolConfig"]["functionCallingConfig"]["mode"], "ANY");
        assert_eq!(gemini_out["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"], json!(["read", "write"]));

        // Gemini multi-name allowlist parses into Allowed instead of unrestricted Required.
        let g_ir = gemini::parse_request(&gemini_out).unwrap();
        assert_eq!(
            g_ir.tool_choice,
            ToolChoice::Allowed { required: true, tools: vec!["read".into(), "write".into()] }
        );

        // Auto mode with allowlist omits allowedFunctionNames on Gemini and filters declarations.
        let mut auto_ir = ir.clone();
        auto_ir.tool_choice = ToolChoice::Allowed { required: false, tools: vec!["read".into()] };
        let g_auto = gemini::build_request(&auto_ir, "gemini-4-neon");
        assert_eq!(g_auto["tools"][0]["functionDeclarations"].as_array().unwrap().len(), 1);
        assert_eq!(g_auto["toolConfig"]["functionCallingConfig"], json!({"mode": "AUTO"}));

        // Disjoint or empty allowlist fails closed (never exposes disallowed tools).
        let mut empty_ir = ir;
        empty_ir.tool_choice = ToolChoice::Allowed { required: true, tools: vec!["missing".into()] };
        assert!(claude::build_request(&empty_ir, "claude-haiku-5-5").get("tools").is_none());
        assert!(chat::build_request(&empty_ir, "gpt-6-astra").get("tools").is_none());
        let g_empty = gemini::build_request(&empty_ir, "gemini-4-neon");
        assert!(g_empty.get("tools").is_none());
        assert_eq!(g_empty["toolConfig"]["functionCallingConfig"], json!({"mode": "NONE"}));

        // Gemini proto3 empty `allowedFunctionNames: []` means unrestricted (same as omitted).
        let g_unrestricted = gemini::parse_request(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "tools": [{"functionDeclarations": [{"name": "read", "parameters": {"type": "object"}}]}],
            "toolConfig": {"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": []}}
        }))
        .unwrap();
        assert_eq!(g_unrestricted.tool_choice, ToolChoice::Required);

        // Non-empty malformed `allowedFunctionNames: [""]` fails closed instead of widening.
        let g_malformed = gemini::parse_request(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "tools": [{"functionDeclarations": [{"name": "read", "parameters": {"type": "object"}}]}],
            "toolConfig": {"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": [""]}}
        }))
        .unwrap();
        assert_eq!(g_malformed.tool_choice, ToolChoice::None);

        // Chat Completions nested `allowed_tools` parses cleanly and preserves restrictions.
        let chat_allowed = chat::parse_request(&json!({
            "model": "gpt-6-astra",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [
                {"type": "function", "function": {"name": "read", "parameters": {"type": "object"}}},
                {"type": "function", "function": {"name": "delete", "parameters": {"type": "object"}}}
            ],
            "tool_choice": {
                "type": "allowed_tools",
                "allowed_tools": {
                    "mode": "auto",
                    "tools": [{"type": "function", "function": {"name": "read"}}]
                }
            }
        }))
        .unwrap();
        assert_eq!(chat_allowed.tool_choice, ToolChoice::Allowed { required: false, tools: vec!["read".into()] });

        // Devin restricts declared tools for Allowed, single Tool, and None choices.
        let devin_allowed = crate::devin::build_request(&chat_allowed, "swe-2");
        assert_eq!(devin_allowed["tools"].as_array().unwrap().len(), 1);
        assert_eq!(devin_allowed["tools"][0][0], "read");

        let mut single_tool = chat_allowed.clone();
        single_tool.tool_choice = ToolChoice::Tool("read".into());
        let devin_single = crate::devin::build_request(&single_tool, "swe-2");
        assert_eq!(devin_single["tools"].as_array().unwrap().len(), 1);
        assert_eq!(devin_single["tools"][0][0], "read");

        // Claude downgrading a single forced tool to auto (due to thinking) keeps only that tool.
        single_tool.reasoning = Some(crate::ir::Reasoning { effort: Some("high".into()), ..Default::default() });
        let claude_downgraded = claude::build_request(&single_tool, "claude-opus-5-5");
        assert_eq!(claude_downgraded["tool_choice"]["type"], "auto");
        let c_names: Vec<&str> =
            claude_downgraded["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(c_names, vec!["read"]);

        // Responses namespaced allowed_tools entry does not match an unrelated top-level tool,
        // and Devin emits zero tools for the resulting ToolChoice::None.
        let ns_req = responses::parse_request(&json!({
            "model": "gpt-6-astra",
            "input": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "name": "list", "parameters": {"type": "object"}}],
            "tool_choice": {
                "type": "allowed_tools",
                "mode": "required",
                "tools": [{"type": "function", "namespace": "github", "name": "list"}]
            }
        }))
        .unwrap();
        assert_eq!(ns_req.tool_choice, ToolChoice::None);
        let devin_none = crate::devin::build_request(&ns_req, "swe-2");
        assert!(devin_none["tools"].as_array().unwrap().is_empty());
    }

    #[test]
    fn google_input_token_limit_400_gets_prompt_is_too_long_prefix_for_claude() {
        let raw = "The input token count (1050000) exceeds the maximum number of tokens allowed (1048576).";
        let body = translated_error_body(Format::Claude, Format::Gemini, 400, raw);
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["message"], format!("prompt is too long: {raw}"));

        // Idempotent when already prefixed; untouched on non-400, output token limits, or non-Claude targets.
        let already = format!("prompt is too long: {raw}");
        assert_eq!(translated_error_body(Format::Claude, Format::Gemini, 400, &already)["error"]["message"], already);
        assert_eq!(translated_error_body(Format::Claude, Format::Gemini, 429, raw)["error"]["message"], raw);
        assert_eq!(translated_error_body(Format::Chat, Format::Gemini, 400, raw)["error"]["message"], raw);
        let output_limit = "The output token count exceeds the maximum allowed.";
        assert_eq!(
            translated_error_body(Format::Claude, Format::Gemini, 400, output_limit)["error"]["message"],
            output_limit
        );

        // Committed Claude SSE error also carries the prefix.
        let mut r = claude::Renderer::new("claude-sonnet-5-5");
        let mut frames = Vec::new();
        r.push(&Event::Error { status: 400, message: raw.into() }, &mut frames);
        assert!(frames.last().unwrap().data.contains("prompt is too long: "));
    }

    #[test]
    fn gemini_pending_ids_missing_args_finish_reasons_rpc_arrays_and_tool_media() {
        // Explicit functionResponse.id removes that ID from pending so a later unnamed response gets the remaining one.
        let req = gemini::parse_request(&json!({
            "contents": [
                {
                    "role": "model",
                    "parts": [
                        {"functionCall": {"id": "c1", "name": "read"}},
                        {"functionCall": {"id": "c2", "name": "read", "args": {"path": "b"}}}
                    ]
                },
                {
                    "role": "user",
                    "parts": [
                        {"functionResponse": {"id": "c1", "name": "read", "response": {"result": "a"}}},
                        {"functionResponse": {"name": "read", "response": {"result": "b"}}}
                    ]
                }
            ]
        }))
        .unwrap();
        let calls: Vec<(&str, &str)> = req.messages[0]
            .parts
            .iter()
            .filter_map(
                |p| if let Part::ToolCall { id, args, .. } = p { Some((id.as_str(), args.as_str())) } else { None },
            )
            .collect();
        assert_eq!(calls, vec![("c1", "{}"), ("c2", "{\"path\":\"b\"}")]);
        let res_ids: Vec<&str> = req.messages[1]
            .parts
            .iter()
            .filter_map(|p| if let Part::ToolResult { id, .. } = p { Some(id.as_str()) } else { None })
            .collect();
        assert_eq!(res_ids, vec!["c1", "c2"]);

        // Blank / FINISH_REASON_UNSPECIFIED does not finish early; RPC array chunks decode all items; missing args -> {}.
        let mut p = gemini::Parser::default();
        let mut out = Vec::new();
        let arr = json!([
            {"candidates": [{"content": {"parts": [{"text": "part1"}]}, "finishReason": ""}]},
            {"candidates": [{"content": {"parts": [{"functionCall": {"name": "ping"}}]}, "finishReason": "FINISH_REASON_UNSPECIFIED"}]},
            {"candidates": [{"content": {"parts": [{"text": "part2"}]}, "finish_reason": "STOP"}]}
        ]);
        p.feed_event(None, "", Some(&arr), &mut out);
        let finishes: Vec<&crate::ir::Finish> =
            out.iter().filter_map(|e| if let Event::Finish(f) = e { Some(f) } else { None }).collect();
        assert_eq!(finishes, vec![&crate::ir::Finish::Stop]);
        assert!(out.iter().any(|e| matches!(e, Event::ToolArgs { delta, .. } if delta == "{}")));

        // Base64 images and PDFs inside tool_result nest under functionResponse.parts.
        let claude_tr = claude::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "read", "input": {}}]},
                {"role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "t1",
                    "content": [
                        {"type": "text", "text": "loaded"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw=="}},
                        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0x"}}
                    ]
                }]}
            ]
        }))
        .unwrap();
        let g = gemini::build_request(&claude_tr, "gemini-4-neon");
        let fr_parts = g["contents"][1]["parts"][0]["functionResponse"]["parts"].as_array().unwrap();
        assert_eq!(fr_parts.len(), 2);
        assert_eq!(fr_parts[0]["inlineData"]["mimeType"], "image/png");
        assert_eq!(fr_parts[1]["inlineData"]["mimeType"], "application/pdf");
    }

    #[test]
    fn document_blocks_and_gemini_pdf_inline_data_translate_across_formats() {
        // 1. Gemini inlineData application/pdf translates to Claude `document` (never `image`).
        let g_pdf = gemini::parse_request(&json!({
            "contents": [{
                "role": "user",
                "parts": [
                    {"text": "summarize"},
                    {"inlineData": {"mimeType": "application/pdf", "data": "JVBERi0x"}}
                ]
            }]
        }))
        .unwrap();
        let claude_out = claude::build_request(&g_pdf, "claude-opus-5-5");
        let blocks = claude_out["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks[1]["type"], "document");
        assert_eq!(blocks[1]["source"]["type"], "base64");
        assert_eq!(blocks[1]["source"]["media_type"], "application/pdf");

        // 2. Claude document blocks (base64 PDF, URL, text with title, content) translate to Responses, Chat, Gemini, Devin.
        let c_req = claude::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "document", "title": "Spec", "source": {"type": "text", "media_type": "text/plain", "data": "hello"}},
                    {"type": "document", "source": {"type": "content", "content": [{"type": "text", "text": "nested"}]}},
                    {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0x"}},
                    {"type": "document", "source": {"type": "url", "url": "https://example.com/a.pdf"}}
                ]
            }]
        }))
        .unwrap();
        let resp_out = responses::build_request(
            &c_req,
            "gpt-6-astra",
            &responses::BuildOpts {
                chatgpt_backend: false,
                custom_tools: false,
                default_reasoning: false,
                supports_input_file: true,
                ..Default::default()
            },
        );
        let r_parts = resp_out["input"][0]["content"].as_array().unwrap();
        assert!(
            r_parts
                .iter()
                .any(|p| p["type"] == "input_file" && p["file_data"] == "data:application/pdf;base64,JVBERi0x")
        );
        assert!(r_parts.iter().any(|p| p["type"] == "input_file" && p["file_url"] == "https://example.com/a.pdf"));

        // Non-Codex Responses targets (xAI, Meta) get safe redacted text placeholders instead of `input_file`.
        let xai_out = responses::build_request(&c_req, "grok-4.7", &responses::BuildOpts::default());
        assert!(!xai_out.to_string().contains("input_file"));
        assert!(xai_out.to_string().contains("[document:"));

        // Chat Completions upstreams (Kimi, Compat) get safe text placeholders instead of unverified `type: "file"`,
        // while signed URL credentials are stripped from placeholders.
        let signed_req = claude::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "document", "source": {"type": "url", "url": "https://user:pass@example.com/a.pdf?token=secret#frag"}}
                ]
            }]
        }))
        .unwrap();
        let chat_out = chat::build_request(&signed_req, "kimi-k3");
        let chat_s = chat_out.to_string();
        assert!(!chat_s.contains("secret") && !chat_s.contains("pass") && !chat_s.contains("frag"));
        assert!(chat_s.contains("https://example.com/a.pdf"));
        let devin_out = crate::devin::build_request(&signed_req, "swe-2");
        let devin_s = devin_out.to_string();
        assert!(!devin_s.contains("secret") && !devin_s.contains("pass"));

        // Chat incoming `type: "file"` translates to Claude `document` (PDF) and decodes `text/plain` to text source.
        let chat_file_in = chat::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "file", "file": {"filename": "a.pdf", "file_data": "data:application/pdf;base64,JVBERi0x"}},
                    {"type": "file", "file": {"filename": "note.txt", "file_data": "data:text/plain;base64,aGVsbG8="}},
                    {"type": "file", "file": {"filename": "raw.bin", "file_data": "data:application/octet-stream;base64,AAAA"}}
                ]
            }]
        }))
        .unwrap();
        let c_from_chat = claude::build_request(&chat_file_in, "claude-opus-5-5");
        let cb = c_from_chat["messages"][0]["content"].as_array().unwrap();
        assert_eq!(cb[0]["type"], "document");
        assert_eq!(cb[0]["source"]["type"], "base64");
        assert_eq!(cb[1]["type"], "document");
        assert_eq!(cb[1]["source"]["type"], "text");
        assert_eq!(cb[1]["source"]["data"], "hello");
        // Unsupported binary MIME downgrades to safe text placeholder on Claude (never 400).
        assert_eq!(cb[2]["type"], "text");
        assert!(cb[2]["text"].as_str().unwrap().contains("[document: raw.bin]"));

        // Malformed/empty/non-base64 data: URIs are rejected rather than double-wrapped as raw base64.
        assert!(crate::ir::Document::from_file_data("data:application/pdf;base64,", None).is_none());
        assert!(crate::ir::Document::from_file_data("data:application/pdf;base64", None).is_none());
        assert!(crate::ir::Document::from_file_data("data:text/plain,hello", None).is_none());

        // Older Gemini 2.5 and Antigravity Claude models do not emit multimodal `functionResponse.parts`.
        let claude_tr = claude::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "read", "input": {}}]},
                {"role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "t1",
                    "content": [
                        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0x"}}
                    ]
                }]}
            ]
        }))
        .unwrap();
        let g_old = gemini::build_request(&claude_tr, "gemini-2.5-pro");
        assert!(g_old["contents"][1]["parts"][0]["functionResponse"].get("parts").is_none());
        assert!(
            g_old["contents"][1]["parts"][0]["functionResponse"]["response"]["result"]
                .as_str()
                .unwrap()
                .contains("[document:")
        );

        // Gemini `functionResponse.parts` parses back both inlineData and fileData cleanly.
        let g_new = gemini::build_request(&claude_tr, "gemini-4-neon");
        let parsed_back = gemini::parse_request(&g_new).unwrap();
        assert!(parsed_back.messages[1].parts.iter().any(|p| matches!(
            p,
            Part::ToolResult { content, .. } if content.iter().any(|c| matches!(c, Part::Document(crate::ir::Document::Base64 { mime, .. }) if mime == "application/pdf"))
        )));

        // Responses input_file (including single-object function_call_output and empty file_data -> file_url fallback) parses cleanly.
        let r_in = responses::parse_request(&json!({
            "model": "gpt-6-astra",
            "input": [
                {"type": "function_call", "call_id": "call_1", "name": "fetch", "arguments": "{}"},
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": {"type": "input_file", "filename": "report.pdf", "file_data": "JVBERi0x"}
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_file", "file_data": "   ", "file_url": "https://example.com/b.pdf"}]
                }
            ]
        }))
        .unwrap();
        let c_from_r = claude::build_request(&r_in, "claude-opus-5-5");
        let tr_content = c_from_r["messages"][1]["content"][0]["content"].as_array().unwrap();
        assert_eq!(tr_content[0]["type"], "document");
        assert_eq!(tr_content[0]["source"]["media_type"], "application/pdf");
        assert_eq!(c_from_r["messages"][1]["content"][1]["source"]["url"], "https://example.com/b.pdf");

        // Chat tool-result documents stay inside `role: "tool"` (never promoted to a `role: "user"` message),
        // and non-Codex Responses tool-result documents stay a plain string in `function_call_output.output`.
        let chat_from_tr = chat::build_request(&claude_tr, "kimi-k3");
        let ch_msgs = chat_from_tr["messages"].as_array().unwrap();
        assert_eq!(ch_msgs.len(), 2);
        assert_eq!(ch_msgs[1]["role"], "tool");
        assert!(ch_msgs[1]["content"].as_str().unwrap().contains("[document:"));

        let xai_from_tr = responses::build_request(&claude_tr, "grok-4.7", &responses::BuildOpts::default());
        assert!(xai_from_tr["input"][1]["output"].is_string(), "downgraded tool doc must stay a string");

        // Signed URL placed in title/filename is still redacted, and malformed single-object input_file never dumps raw JSON.
        let title_leak = crate::ir::Document::Url {
            url: "https://example.com/x.pdf".into(),
            mime: Some("audio/mpeg".into()),
            title: Some("https://u:p@example.com/x.mp3?sig=secret#f".into()),
            context: None,
        };
        assert!(!title_leak.safe_label().contains("secret") && !title_leak.safe_label().contains("u:p"));
        let non_pdf_url_req = gemini::parse_request(&json!({
            "contents": [{"role": "user", "parts": [{"fileData": {"mimeType": "audio/mpeg", "fileUri": "https://example.com/a.mp3"}}]}]
        }))
        .unwrap();
        let claude_non_pdf = claude::build_request(&non_pdf_url_req, "claude-opus-5-5");
        assert_eq!(claude_non_pdf["messages"][0]["content"][0]["type"], "text");
        let codex_non_pdf = responses::build_request(
            &non_pdf_url_req,
            "gpt-6-astra",
            &responses::BuildOpts { supports_input_file: true, ..Default::default() },
        );
        assert_eq!(codex_non_pdf["input"][0]["content"][0]["type"], "input_text");

        let malformed_obj = responses::parse_request(&json!({
            "model": "gpt-6-astra",
            "input": [{
                "type": "function_call_output",
                "call_id": "c1",
                "output": {"type": "input_file", "file_url": "ftp://u:p@host/a.pdf?token=secret"}
            }]
        }))
        .unwrap();
        assert!(!format!("{:?}", malformed_obj.messages).contains("secret"));

        // Chat tool-result documents stay inside `role: "tool"` even when cache breakpoints are present.
        let mut cached_tr = claude_tr.clone();
        if let Some(Part::ToolResult { content, .. }) = cached_tr.messages[1].parts.first_mut() {
            content.push(Part::CacheBreakpoint(json!({"type": "ephemeral"})));
        }
        let chat_cached_tr = chat::build_request(&cached_tr, "kimi-k3");
        let ch_cached_msgs = chat_cached_tr["messages"].as_array().unwrap();
        assert_eq!(ch_cached_msgs.len(), 2);
        assert_eq!(ch_cached_msgs[1]["role"], "tool");
        let ch_cached_parts = ch_cached_msgs[1]["content"].as_array().unwrap();
        assert_eq!(ch_cached_parts.len(), 1);
        assert!(ch_cached_parts[0]["text"].as_str().unwrap().contains("[document:"));

        // Plain titles with colons (not URLs) preserve original casing in `safe_label`,
        // while single-slash authority URLs (`https:/user:pass@host/...`) still strip credentials.
        let plain_title = crate::ir::Document::Base64 {
            mime: "application/pdf".into(),
            data: "JVBERi0x".into(),
            filename: None,
            title: Some("Report: Q3".into()),
            context: None,
        };
        assert_eq!(plain_title.safe_label(), "Report: Q3");
        let single_slash_url = crate::ir::Document::Base64 {
            mime: "application/pdf".into(),
            data: "JVBERi0x".into(),
            filename: Some("https:/user:pass@example.com/file.pdf?token=secret".into()),
            title: None,
            context: None,
        };
        let redacted = single_slash_url.safe_label();
        assert!(!redacted.contains("user") && !redacted.contains("pass") && !redacted.contains("secret"));

        // Empty Gemini inlineData image in stream does not emit Event::Image.
        let mut gp = gemini::Parser::default();
        let mut gout = Vec::new();
        gp.feed_event(
            None,
            "",
            Some(&json!({"candidates": [{"content": {"parts": [{"inlineData": {"mimeType": "image/png", "data": ""}}]}}]})),
            &mut gout,
        );
        assert!(gout.iter().all(|e| !matches!(e, Event::Image { .. })));
    }

    #[test]
    fn claude_mid_session_system_turns_allowlist_and_placement() {
        // Strict allowlist: verified models accept in-place role=system; legacy, Sonnet 5,
        // slash-prefixed gateway aliases, arbitrary suffixes, and unknown models hoist.
        for allowed in [
            "claude-opus-4-8",
            "claude-opus-4.8",
            "claude-opus-4-8-20260601",
            "claude-opus-4-8[1m]",
            "claude-opus-5",
            "claude-opus-5-5",
            "claude-opus-5.5",
            "claude-opus-5-5-20261101",
            "claude-opus-5-6",
            "claude-opus-5.6[1m]",
            "claude-sonnet-5-6",
            "claude-sonnet-5.6-20261221[1m]",
            "claude-fable-5",
            "claude-fable-5-2",
            "claude-fable-5.2-20261201",
            "claude-mythos-5",
            "claude-mythos-5-1",
            "claude-mythos-preview",
            "claude-sonnet-5-5",
            "claude-sonnet-5.5",
            "claude-haiku-5-5",
            "claude-haiku-5.5[1m]",
        ] {
            assert!(claude::supports_mid_session_system(allowed), "{allowed} should be allowlisted");
        }
        for rejected in [
            "claude-sonnet-5",
            "claude-sonnet-5-20260701",
            "claude-haiku-5",
            "claude-haiku-4-5-20251001",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-4-6",
            "claude-3-7-sonnet-20250219",
            "claude-opus-50",
            "claude-opus-5-custom",
            "claude-opus-5-60",
            "claude-sonnet-5-60",
            "claude-sonnet-5-5-legacy",
            "claude-opus-5-5-2026",
            "claude-opus-5-5[1m]extra",
            "claude.opus.5",
            "claude-mythos.preview",
            "anthropic/claude-opus-5-5",
            "custom-model",
            "",
        ] {
            assert!(!claude::supports_mid_session_system(rejected), "{rejected} must hoist");
        }

        // Golden placement 1: mid-session developer/system turns stay in place after the current or next user turn.
        let chat_req = chat::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "system", "content": "leading"},
                {"role": "user", "content": "q1"},
                {"role": "developer", "content": "mid-1"},
                {"role": "assistant", "content": "a1"},
                {"role": "system", "content": "mid-2"},
                {"role": "user", "content": "q2"}
            ]
        }))
        .unwrap();
        let built = claude::build_request(&chat_req, "claude-opus-5-5");
        assert_eq!(built["system"], json!([{"type": "text", "text": "leading"}]));
        assert_eq!(
            built["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "q1"}]},
                {"role": "system", "content": [{"type": "text", "text": "mid-1"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "a1"}]},
                {"role": "user", "content": [{"type": "text", "text": "q2"}]},
                {"role": "system", "content": [{"type": "text", "text": "mid-2"}]}
            ])
        );

        // Golden placement 2: Sonnet 5 and legacy models hoist all mid-session system turns to top-level `system`.
        for model in ["claude-sonnet-5", "claude-sonnet-4-6", "claude-opus-4-7", "unknown-model"] {
            let hoisted = claude::build_request(&chat_req, model);
            assert_eq!(
                hoisted["system"],
                json!([
                    {"type": "text", "text": "leading"},
                    {"type": "text", "text": "mid-1"},
                    {"type": "text", "text": "mid-2"}
                ]),
                "{model}"
            );
            assert!(
                hoisted["messages"].as_array().unwrap().iter().all(|m| m["role"] != "system"),
                "{model} must not emit role=system in messages"
            );
        }

        // Golden placement 3: User -> System -> User merges the user turns so `system` never sits between two users;
        // consecutive system turns stay separate (never merged).
        let merged_user = responses::parse_request(&json!({
            "model": "claude-sonnet-5-5",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "u1"}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "s1"}]},
                {"type": "message", "role": "system", "content": [{"type": "input_text", "text": "s2"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "u2"}]},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "a1"}]}
            ]
        }))
        .unwrap();
        let built_merged = claude::build_request(&merged_user, "claude-sonnet-5-5");
        assert!(built_merged.get("system").is_none());
        assert_eq!(
            built_merged["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "u1"}, {"type": "text", "text": "u2"}]},
                {"role": "system", "content": [{"type": "text", "text": "s1"}]},
                {"role": "system", "content": [{"type": "text", "text": "s2"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "a1"}]}
            ])
        );

        // Golden placement 4: trailing system after assistant (no following user) hoists to top-level `system`.
        let trailing = chat::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "system", "content": "base"},
                {"role": "user", "content": "q1"},
                {"role": "assistant", "content": "a1"},
                {"role": "developer", "content": "trailing"}
            ]
        }))
        .unwrap();
        let built_trailing = claude::build_request(&trailing, "claude-opus-5-5");
        assert_eq!(
            built_trailing["system"],
            json!([{"type": "text", "text": "base"}, {"type": "text", "text": "trailing"}])
        );
        assert!(built_trailing["messages"].as_array().unwrap().iter().all(|m| m["role"] != "system"));

        // Golden placement 5: non-text mid-session system (image) and system before any non-empty user turn hoist.
        let non_text = chat::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "user", "content": "   "},
                {"role": "system", "content": "before-real-user"},
                {"role": "user", "content": "hello"},
                {"role": "system", "content": [
                    {"type": "text", "text": "with-img"},
                    {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}
                ]},
                {"role": "assistant", "content": "hi"}
            ]
        }))
        .unwrap();
        let built_non_text = claude::build_request(&non_text, "claude-opus-5-5");
        assert_eq!(
            built_non_text["system"],
            json!([{"type": "text", "text": "before-real-user"}, {"type": "text", "text": "with-img"}])
        );
        assert!(built_non_text["messages"].as_array().unwrap().iter().all(|m| m["role"] != "system"));
        assert_eq!(built_non_text["messages"][0]["role"], "user");

        // Golden placement 6: tool_use -> system -> tool_result preserves tool_result directly after tool_use.
        let tool_mid = chat::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "user", "content": "run"},
                {"role": "assistant", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "ls", "arguments": "{}"}}]},
                {"role": "developer", "content": "careful"},
                {"role": "tool", "tool_call_id": "c1", "content": "done"}
            ]
        }))
        .unwrap();
        let built_tool = claude::build_request(&tool_mid, "claude-opus-5-5");
        let roles: Vec<&str> =
            built_tool["messages"].as_array().unwrap().iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user", "system"]);
        assert_eq!(built_tool["messages"][2]["content"][0]["type"], "tool_result");

        // Golden placement 7: trailing assistant followed by text-only system A and mixed-content system B
        // hoists both into top-level `system` in original order `[base, A, B]` (never reversed).
        let trailing_mixed = chat::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "system", "content": "base"},
                {"role": "user", "content": "q1"},
                {"role": "assistant", "content": "a1"},
                {"role": "developer", "content": "trail-A"},
                {"role": "system", "content": [
                    {"type": "text", "text": "trail-B"},
                    {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}
                ]}
            ]
        }))
        .unwrap();
        let built_tm = claude::build_request(&trailing_mixed, "claude-opus-5-5");
        assert_eq!(
            built_tm["system"],
            json!([
                {"type": "text", "text": "base"},
                {"type": "text", "text": "trail-A"},
                {"type": "text", "text": "trail-B"}
            ])
        );
        assert!(built_tm["messages"].as_array().unwrap().iter().all(|m| m["role"] != "system"));

        // Golden placement 8: removing a rejected prefill after a mid-session system turn leaves
        // `[user, system]` valid (system still follows user and is now last).
        let with_prefill = chat::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "user", "content": "q1"},
                {"role": "developer", "content": "mid-rule"},
                {"role": "assistant", "content": "prefill"}
            ]
        }))
        .unwrap();
        let mut prefill_body = claude::build_request(&with_prefill, "claude-opus-5-5");
        assert_eq!(generation_controls(&mut prefill_body, Format::Claude, false, false), ["prefill_unsupported"]);
        let prefill_roles: Vec<&str> =
            prefill_body["messages"].as_array().unwrap().iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(prefill_roles, vec!["user", "system"]);
    }

    #[test]
    fn gemini_aligns_out_of_order_parallel_function_responses() {
        let body = json!({
            "model": "gemini-4-neon",
            "messages": [
                {"role": "user", "content": "check two cities"},
                {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Paris\"}"}},
                    {"id": "call_2", "type": "function", "function": {"name": "time", "arguments": "{\"city\":\"Tokyo\"}"}},
                    {"id": "call_3", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Oslo\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_3", "content": "snowy"},
                {"role": "tool", "tool_call_id": "call_1", "content": "sunny"},
                {"role": "tool", "tool_call_id": "call_2", "content": "15:00"},
                {"role": "user", "content": "summarize"}
            ]
        });
        let req = parse_request(Format::Chat, &body).unwrap();
        let out = gemini::build_request(&req, "gemini-4-neon");
        let user_parts = out["contents"][2]["parts"].as_array().unwrap();
        assert_eq!(user_parts.len(), 4);
        assert_eq!(user_parts[0]["functionResponse"]["name"], "weather");
        assert_eq!(user_parts[0]["functionResponse"]["response"]["result"], "sunny");
        assert_eq!(user_parts[1]["functionResponse"]["name"], "time");
        assert_eq!(user_parts[1]["functionResponse"]["response"]["result"], "15:00");
        assert_eq!(user_parts[2]["functionResponse"]["name"], "weather");
        assert_eq!(user_parts[2]["functionResponse"]["response"]["result"], "snowy");
        // Non-response user text stays in its original trailing slot.
        assert_eq!(user_parts[3]["text"], "summarize");
    }

    #[test]
    fn chat_groups_parallel_tool_result_images_after_all_tool_messages() {
        let body = json!({
            "model": "gpt-6-astra",
            "input": [
                {"type": "message", "role": "user", "content": "render and measure"},
                {"type": "function_call", "call_id": "call_1", "name": "render", "arguments": "{}"},
                {"type": "function_call", "call_id": "call_2", "name": "measure", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1", "output": [
                    {"type": "input_text", "text": "rendered"},
                    {"type": "input_image", "image_url": "data:image/png;base64,QUJD"}
                ]},
                {"type": "function_call_output", "call_id": "call_2", "output": "42ms"}
            ]
        });
        let req = parse_request(Format::Responses, &body).unwrap();
        let out = chat::build_request(&req, "kimi-k3");
        let msgs = out["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().filter_map(|m| m["role"].as_str()).collect();
        // Both tool replies must remain contiguous before the relayed image user message.
        assert_eq!(roles, vec!["user", "assistant", "tool", "tool", "user"]);
        assert_eq!(msgs[2]["tool_call_id"], "call_1");
        assert_eq!(msgs[2]["content"], "rendered");
        assert_eq!(msgs[3]["tool_call_id"], "call_2");
        assert_eq!(msgs[3]["content"], "42ms");
        assert_eq!(msgs[4]["content"][0]["type"], "image_url");
        assert_eq!(msgs[4]["content"][0]["image_url"]["url"], "data:image/png;base64,QUJD");

        // When a follow-up user turn is also present, relayed images precede it in one user turn.
        let mut with_followup = body;
        with_followup["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "message", "role": "user", "content": "describe the image"}));
        let req = parse_request(Format::Responses, &with_followup).unwrap();
        let out = chat::build_request(&req, "kimi-k3");
        let msgs = out["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "tool", "tool", "user"]);
        assert_eq!(msgs[4]["content"][0]["type"], "image_url");
        assert_eq!(msgs[4]["content"][1], json!({"type": "text", "text": "describe the image"}));
    }

    #[test]
    fn responses_preserves_namespace_and_additional_tools_across_formats() {
        use crate::ir::{Finish, ToolChoice};
        let body = json!({
            "model": "claude-opus-5-5",
            "tools": [
                {"type": "function", "name": "github__list", "parameters": {"type": "object"}},
                {
                    "type": "namespace",
                    "name": "github",
                    "description": "GitHub MCP",
                    "tools": [
                        {"type": "function", "name": "list", "description": "List PRs", "parameters": {"type": "object"}},
                        {"type": "custom", "name": "patch", "description": "Apply diff", "format": {"definition": "diff grammar"}}
                    ]
                }
            ],
            "tool_choice": {
                "type": "allowed_tools",
                "mode": "required",
                "tools": [
                    {"type": "function", "namespace": "github", "name": "list"},
                    {"type": "function", "name": "ping"},
                    {"type": "custom", "namespace": "github", "name": "patch"}
                ]
            },
            "input": [
                {"type": "message", "role": "user", "content": "check prs"},
                {
                    "type": "additional_tools",
                    "tools": [
                        {"type": "function", "name": "ping", "parameters": {"type": "object"}},
                        {
                            "type": "namespace",
                            "name": "slack",
                            "tools": [{"type": "function", "name": "post", "parameters": {"type": "object"}}]
                        }
                    ]
                },
                {"type": "function_call", "call_id": "c1", "namespace": "github", "name": "list", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "[]"}
            ]
        });

        let req = responses::parse_request(&body).unwrap();
        let all_names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(all_names, vec!["github__list", "github__list_2", "github__patch", "ping", "slack__post"]);
        assert_eq!(req.tool_namespaces.get("github__list_2"), Some(&("github".into(), "list".into())));
        assert_eq!(req.tool_namespaces.get("github__patch"), Some(&("github".into(), "patch".into())));
        assert_eq!(req.tool_namespaces.get("slack__post"), Some(&("slack".into(), "post".into())));
        assert!(req.custom_tools.iter().any(|n| n == "github__patch"));
        assert_eq!(
            req.tool_choice,
            ToolChoice::Allowed {
                required: true,
                tools: vec!["github__list_2".into(), "ping".into(), "github__patch".into()]
            }
        );

        // Claude, Chat and Gemini all receive the allowed flattened tools and historical call name.
        let claude_out = claude::build_request(&req, "claude-opus-5-5");
        let claude_names: Vec<&str> =
            claude_out["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(claude_names, vec!["github__list_2", "github__patch", "ping"]);
        assert_eq!(claude_out["messages"][1]["content"][0]["name"], "github__list_2");

        let chat_out = chat::build_request(&req, "kimi-k3");
        let chat_names: Vec<&str> =
            chat_out["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
        assert_eq!(chat_names, vec!["github__list_2", "github__patch", "ping"]);
        assert_eq!(chat_out["messages"][1]["tool_calls"][0]["function"]["name"], "github__list_2");

        let gemini_out = gemini::build_request(&req, "gemini-4-neon");
        let gemini_names: Vec<&str> = gemini_out["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(gemini_names, vec!["github__list_2", "github__patch", "ping"]);
        assert_eq!(gemini_out["contents"][1]["parts"][0]["functionCall"]["name"], "github__list_2");

        // Streaming Responses renderer restores namespace + original name on function and custom calls.
        let mut renderer = responses::Renderer::new("claude-opus-5-5", &req);
        let mut frames = Vec::new();
        renderer.push(&Event::ToolStart { key: 0, id: "call_fn".into(), name: "github__list_2".into() }, &mut frames);
        renderer.push(&Event::ToolArgs { key: 0, delta: r#"{"state":"open"}"#.into() }, &mut frames);
        renderer.push(&Event::ToolStart { key: 1, id: "call_cu".into(), name: "github__patch".into() }, &mut frames);
        renderer.push(&Event::ToolArgs { key: 1, delta: r#"{"input":"@@ -1 +1 @@"}"#.into() }, &mut frames);
        renderer.push(&Event::Finish(Finish::ToolCalls), &mut frames);
        renderer.finish(&mut frames);

        let completed = frames
            .iter()
            .find(|f| f.event.as_deref() == Some("response.completed"))
            .map(|f| serde_json::from_str::<Value>(&f.data).unwrap())
            .unwrap();
        let output = completed["response"]["output"].as_array().unwrap();
        assert_eq!(output[0]["type"], "function_call");
        assert_eq!(output[0]["namespace"], "github");
        assert_eq!(output[0]["name"], "list");
        assert_eq!(output[1]["type"], "custom_tool_call");
        assert_eq!(output[1]["namespace"], "github");
        assert_eq!(output[1]["name"], "patch");
        assert_eq!(output[1]["input"], "@@ -1 +1 @@");
        assert_eq!(
            completed["response"]["tool_choice"]["tools"][0],
            json!({"type": "function", "namespace": "github", "name": "list"})
        );
        assert_eq!(
            completed["response"]["tool_choice"]["tools"][2],
            json!({"type": "custom", "namespace": "github", "name": "patch"})
        );

        // Non-streaming render_full restores namespace + original name identically.
        let mut agg = Aggregate::default();
        agg.push(&Event::ToolStart { key: 0, id: "call_fn".into(), name: "github__list_2".into() });
        agg.push(&Event::ToolArgs { key: 0, delta: r#"{"state":"open"}"#.into() });
        agg.push(&Event::Finish(Finish::ToolCalls));
        let full = responses::render_full(&agg, "claude-opus-5-5", &req);
        assert_eq!(full["output"][0]["type"], "function_call");
        assert_eq!(full["output"][0]["namespace"], "github");
        assert_eq!(full["output"][0]["name"], "list");
    }

    #[test]
    fn responses_forced_undeclared_namespace_tool_choice_fails_closed() {
        use crate::ir::ToolChoice;
        let req = responses::parse_request(&json!({
            "model": "claude-opus-5-5",
            "input": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "name": "list", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "function", "namespace": "github", "name": "list"}
        }))
        .unwrap();
        assert_eq!(req.tool_choice, ToolChoice::None);
    }

    #[test]
    fn codex_commentary_and_multi_message_separation_across_formats() {
        let mut p = responses::Parser::default();
        let mut stream_events = Vec::new();
        let feed = |p: &mut responses::Parser, v: Value, out: &mut Vec<Event>| {
            p.feed_event(None, "", Some(&v), out);
        };
        feed(
            &mut p,
            json!({"type": "response.created", "response": {"id": "resp_1", "model": "gpt-6-astra"}}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "rs_0", "type": "reasoning", "summary": []}}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "Thinking through options."}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "rs_0", "type": "reasoning", "summary": [{"type": "summary_text", "text": "Thinking through options."}], "encrypted_content": "enc_1"}}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "msg_c1", "type": "message", "role": "assistant", "phase": "commentary", "content": []}}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_c1", "content_index": 0, "delta": "Checking "}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_c1", "content_index": 0, "delta": "file A."}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_item.done", "output_index": 1, "item": {"id": "msg_c1", "type": "message", "role": "assistant", "phase": "commentary", "content": [{"type": "output_text", "text": "Checking file A."}]}}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_item.added", "output_index": 2, "item": {"id": "msg_c2", "type": "message", "role": "assistant", "phase": "commentary", "content": []}}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_text.delta", "output_index": 2, "item_id": "msg_c2", "content_index": 0, "delta": "Checking file B."}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_item.added", "output_index": 3, "item": {"id": "msg_f1", "type": "message", "role": "assistant", "phase": "final_answer", "content": []}}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_text.delta", "output_index": 3, "item_id": "msg_f1", "content_index": 0, "delta": "First paragraph."}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_item.added", "output_index": 4, "item": {"id": "msg_f2", "type": "message", "role": "assistant", "phase": "final_answer", "content": []}}),
            &mut stream_events,
        );
        feed(
            &mut p,
            json!({"type": "response.output_text.delta", "output_index": 4, "item_id": "msg_f2", "content_index": 0, "delta": "Second paragraph."}),
            &mut stream_events,
        );
        let completed_response = json!({
            "id": "resp_1",
            "model": "gpt-6-astra",
            "status": "completed",
            "output": [
                {"id": "rs_0", "type": "reasoning", "summary": [{"type": "summary_text", "text": "Thinking through options."}], "encrypted_content": "enc_1"},
                {"id": "msg_c1", "type": "message", "role": "assistant", "phase": "commentary", "content": [{"type": "output_text", "text": "Checking file A."}]},
                {"id": "msg_c2", "type": "message", "role": "assistant", "phase": "commentary", "content": [{"type": "output_text", "text": "Checking file B."}]},
                {"id": "msg_f1", "type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": "First paragraph."}]},
                {"id": "msg_f2", "type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": "Second paragraph."}]}
            ]
        });
        feed(&mut p, json!({"type": "response.completed", "response": completed_response}), &mut stream_events);

        let full_events = responses::full_to_events(&completed_response);

        for events in [&stream_events, &full_events] {
            // Chat streaming
            let mut chat_r = chat::Renderer::new("gpt-6-astra", false);
            let mut chat_frames = Vec::new();
            for ev in events {
                chat_r.push(ev, &mut chat_frames);
            }
            chat_r.finish(&mut chat_frames);
            let mut chat_content = String::new();
            let mut chat_reasoning = String::new();
            for f in &chat_frames {
                if f.data == "[DONE]" {
                    continue;
                }
                let v: Value = serde_json::from_str(&f.data).unwrap();
                if let Some(s) = v["choices"][0]["delta"]["content"].as_str() {
                    chat_content.push_str(s);
                }
                if let Some(s) = v["choices"][0]["delta"]["reasoning_content"].as_str() {
                    chat_reasoning.push_str(s);
                }
            }
            assert_eq!(chat_reasoning, "Thinking through options.\n\nChecking file A.\n\nChecking file B.");
            assert_eq!(chat_content, "First paragraph.\n\nSecond paragraph.");

            // Chat non-streaming
            let mut agg = Aggregate::default();
            for ev in events {
                agg.push(ev);
            }
            let chat_full = chat::render_full(&agg, "gpt-6-astra");
            assert_eq!(
                chat_full["choices"][0]["message"]["reasoning_content"],
                "Thinking through options.\n\nChecking file A.\n\nChecking file B."
            );
            assert_eq!(chat_full["choices"][0]["message"]["content"], "First paragraph.\n\nSecond paragraph.");

            // Claude streaming: commentary stays visible text (never unsigned thinking blocks).
            let mut claude_r = claude::Renderer::new("gpt-6-astra");
            let mut claude_frames = Vec::new();
            for ev in events {
                claude_r.push(ev, &mut claude_frames);
            }
            claude_r.finish(&mut claude_frames);
            let mut claude_thinking = String::new();
            let mut claude_text = String::new();
            for f in &claude_frames {
                let v: Value = serde_json::from_str(&f.data).unwrap();
                if v["type"] == "content_block_delta" {
                    if v["delta"]["type"] == "thinking_delta" {
                        claude_thinking.push_str(v["delta"]["thinking"].as_str().unwrap());
                    } else if v["delta"]["type"] == "text_delta" {
                        claude_text.push_str(v["delta"]["text"].as_str().unwrap());
                    }
                }
            }
            assert_eq!(claude_thinking, "Thinking through options.");
            assert_eq!(claude_text, "Checking file A.\n\nChecking file B.\n\nFirst paragraph.\n\nSecond paragraph.");

            // Claude non-streaming matches streaming.
            let claude_full = claude::render_full(&agg, "gpt-6-astra");
            let blocks = claude_full["content"].as_array().unwrap();
            assert_eq!(blocks.len(), 2);
            assert_eq!(blocks[0]["type"], "thinking");
            assert_eq!(blocks[0]["thinking"], "Thinking through options.");
            assert_eq!(blocks[1]["type"], "text");
            assert_eq!(
                blocks[1]["text"],
                "Checking file A.\n\nChecking file B.\n\nFirst paragraph.\n\nSecond paragraph."
            );

            // Gemini streaming & non-streaming keep commentary visible with blank-line separation.
            let mut gem_r = gemini::Renderer::new("gpt-6-astra");
            let mut gem_frames = Vec::new();
            for ev in events {
                gem_r.push(ev, &mut gem_frames);
            }
            gem_r.finish(&mut gem_frames);
            let mut gem_text = String::new();
            for f in &gem_frames {
                let v: Value = serde_json::from_str(&f.data).unwrap();
                for part in v["candidates"][0]["content"]["parts"].as_array().into_iter().flatten() {
                    if part.get("thought").is_none()
                        && let Some(t) = part["text"].as_str()
                    {
                        gem_text.push_str(t);
                    }
                }
            }
            assert_eq!(gem_text, "Checking file A.\n\nChecking file B.\n\nFirst paragraph.\n\nSecond paragraph.");
            let gem_full = gemini::render_full(&agg, "gpt-6-astra");
            let gem_parts = gem_full["candidates"][0]["content"]["parts"].as_array().unwrap();
            assert_eq!(
                gem_parts[1]["text"],
                "Checking file A.\n\nChecking file B.\n\nFirst paragraph.\n\nSecond paragraph."
            );

            // Responses non-streaming preserves separate message items and commentary phase.
            let resp_full = responses::render_full(&agg, "gpt-6-astra", &Request::default());
            let out = resp_full["output"].as_array().unwrap();
            assert_eq!(out.len(), 5);
            assert_eq!(out[1]["phase"], "commentary");
            assert_eq!(out[1]["content"][0]["text"], "Checking file A.");
            assert_eq!(out[2]["phase"], "commentary");
            assert_eq!(out[2]["content"][0]["text"], "Checking file B.");
            assert!(out[3].get("phase").is_none());
            assert_eq!(out[3]["content"][0]["text"], "First paragraph.");
            assert!(out[4].get("phase").is_none());
            assert_eq!(out[4]["content"][0]["text"], "Second paragraph.");
        }
    }

    #[test]
    fn codex_replay_restores_assistant_phase_for_codex_only() {
        assert!(responses::should_emit_assistant_phase(true, "gpt-6-astra"));
        assert!(responses::should_emit_assistant_phase(false, "openai/gpt-6-astra"));
        assert!(responses::should_emit_assistant_phase(true, "custom-codex-alias"));
        assert!(!responses::should_emit_assistant_phase(false, "grok-4.7"));
        assert!(!responses::should_emit_assistant_phase(false, "muse-spark-1.3"));
        assert!(!responses::should_emit_assistant_phase(true, "grok-4.7"));

        let claude_req = json!({
            "model": "gpt-6-astra",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": "check README"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Let me read README.md."},
                    {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"path": "README.md"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "Fusebox proxy"}
                ]},
                {"role": "assistant", "content": "Here is the summary."},
                {"role": "user", "content": "thanks"}
            ]
        });
        let ir = claude::parse_request(&claude_req).unwrap();

        let codex_out = responses::build_request(
            &ir,
            "gpt-6-astra",
            &responses::BuildOpts { emit_assistant_phase: true, ..Default::default() },
        );
        let items = codex_out["input"].as_array().unwrap();
        assert_eq!(items[1]["role"], "assistant");
        assert_eq!(items[1]["content"][0]["text"], "Let me read README.md.");
        assert_eq!(items[1]["phase"], "commentary");
        assert_eq!(items[2]["type"], "function_call");
        assert_eq!(items[4]["role"], "assistant");
        assert_eq!(items[4]["content"][0]["text"], "Here is the summary.");
        assert_eq!(items[4]["phase"], "final_answer");

        // Non-GPT / non-Codex targets (xAI, Meta Muse) receive no inferred phase.
        let xai_out = responses::build_request(&ir, "grok-4.7", &responses::BuildOpts::default());
        let xai_items = xai_out["input"].as_array().unwrap();
        assert!(xai_items[1].get("phase").is_none());
        assert!(xai_items[4].get("phase").is_none());
    }

    #[test]
    fn audio_translates_across_chat_responses_and_gemini_and_video_rejects() {
        // Chat mixed text + image + audio preserves order and spec-compliant nested input_audio.
        let chat_body = json!({
            "model": "gpt-6-astra",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "listen"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}},
                    {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}
                ]
            }]
        });
        let ir = chat::parse_request(&chat_body).unwrap();
        assert!(ir.has_audio());

        let resp_out = responses::build_request(&ir, "muse-spark-1.3", &responses::BuildOpts::default());
        let resp_parts = resp_out["input"][0]["content"].as_array().unwrap();
        assert_eq!(resp_parts.len(), 3);
        assert_eq!(resp_parts[0], json!({"type": "input_text", "text": "listen"}));
        assert_eq!(resp_parts[1]["type"], "input_image");
        assert_eq!(resp_parts[2], json!({"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}));

        let gem_out = gemini::build_request(&ir, "gemini-4-neon");
        let gem_parts = gem_out["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(gem_parts[2], json!({"inlineData": {"mimeType": "audio/wav", "data": "UklGRg=="}}));

        // Gemini inline audio translates to nested input_audio for Chat and Responses.
        let gem_ir = gemini::parse_request(&json!({
            "contents": [{"role": "user", "parts": [
                {"text": "transcribe"},
                {"inlineData": {"mimeType": "audio/mpeg", "data": "SUQzAw=="}}
            ]}]
        }))
        .unwrap();
        assert!(gem_ir.has_audio());
        let chat_from_gem = chat::build_request(&gem_ir, "kimi-k3");
        assert_eq!(
            chat_from_gem["messages"][0]["content"][1],
            json!({"type": "input_audio", "input_audio": {"data": "SUQzAw==", "format": "mp3"}})
        );

        // Responses audio_url data URL parses cleanly into IR Audio and translates to Gemini.
        let resp_ir = responses::parse_request(&json!({
            "model": "gemini-4-neon",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_audio", "audio_url": "data:audio/ogg;base64,T2dnUw=="}]
            }]
        }))
        .unwrap();
        let gem_from_resp = gemini::build_request(&resp_ir, "gemini-4-neon");
        assert_eq!(
            gem_from_resp["contents"][0]["parts"][0],
            json!({"inlineData": {"mimeType": "audio/ogg", "data": "T2dnUw=="}})
        );

        // Unsupported video_url / input_video parts fail with an explicit error even alongside text.
        let chat_video = json!({
            "model": "gpt-6-astra",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "watch this"},
                    {"type": "video_url", "video_url": {"url": "https://example.com/v.mp4"}}
                ]
            }]
        });
        let err = chat::parse_request(&chat_video).unwrap_err();
        assert!(err.contains("video_url"), "{err}");

        let resp_video = json!({
            "model": "claude-opus-5-5",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "watch this"},
                    {"type": "input_video", "video_url": "https://example.com/v.mp4"}
                ]
            }]
        });
        let err = responses::parse_request(&resp_video).unwrap_err();
        assert!(err.contains("input_video"), "{err}");

        // Empty/malformed input_audio fails instead of silently disappearing.
        for bad in [
            json!({"type": "input_audio", "input_audio": {}}),
            json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,"}),
            json!({"type": "input_audio", "input_audio": {"data": "data:audio/wav;base64,"}}),
            json!({"type": "input_audio", "audio_url": "data:audio/wav;base64"}),
            json!({"type": "input_audio", "audio_url": "data:audio/wav,raw-bytes"}),
        ] {
            let req = json!({"model": "gpt-6-astra", "messages": [{"role": "user", "content": [bad]}]});
            assert!(chat::parse_request(&req).is_err(), "must reject malformed audio: {req}");
        }

        // Multibyte UTF-8 spanning byte index 5 never panics, and MIME parameters are stripped.
        for utf8 in ["ééé", "🎉🎉"] {
            let r = chat::parse_request(&json!({
                "model": "gpt-6-astra",
                "messages": [{"role": "user", "content": [
                    {"type": "input_audio", "input_audio": {"data": utf8, "format": "audio/ogg; codecs=opus"}}
                ]}]
            }))
            .unwrap();
            let out = responses::build_request(&r, "gpt-6-astra", &responses::BuildOpts::default());
            assert_eq!(out["input"][0]["content"][0]["input_audio"]["format"], "ogg");
            let u = responses::parse_request(&json!({
                "model": "gpt-6-astra",
                "input": [{"type": "message", "role": "user", "content": [
                    {"type": "input_audio", "audio_url": utf8}
                ]}]
            }))
            .unwrap();
            assert!(u.has_audio());
        }
        assert_eq!(crate::ir::Audio::mime_for_format("audio/wav;base64"), "audio/wav");
        assert_eq!(crate::ir::Audio::format_for_mime("audio/ogg; codecs=opus"), "ogg");
    }

    #[test]
    fn responses_unnamespaced_tool_choice_cannot_unlock_flattened_namespace_tools() {
        use crate::ir::ToolChoice;
        // Un-namespaced allowed_tools & forced tool_choice cannot match flattened `github__delete_repo` or `github`.
        for tc in [
            json!({"type": "allowed_tools", "mode": "required", "tools": [{"type": "function", "name": "github__delete_repo"}]}),
            json!({"type": "allowed_tools", "mode": "required", "tools": [{"type": "function", "name": "github"}]}),
            json!({"type": "function", "name": "github__delete_repo"}),
            json!({"type": "function", "name": "github"}),
        ] {
            let req = responses::parse_request(&json!({
                "model": "claude-opus-5-5",
                "input": [{"role": "user", "content": "hi"}],
                "tools": [{
                    "type": "namespace",
                    "name": "github",
                    "tools": [
                        {"type": "function", "name": "delete_repo", "parameters": {"type": "object"}},
                        {"type": "function", "name": "github", "parameters": {"type": "object"}}
                    ]
                }],
                "tool_choice": tc
            }))
            .unwrap();
            assert_eq!(req.tool_choice, ToolChoice::None, "must fail closed for {tc}");
        }

        // Empty-name namespace reserves its top-level tool names so named namespaces never collide.
        let dedup = responses::parse_request(&json!({
            "model": "claude-opus-5-5",
            "input": [{"role": "user", "content": "hi"}],
            "tools": [
                {"type": "namespace", "name": "a", "tools": [{"type": "function", "name": "b", "parameters": {"type": "object"}}]},
                {"type": "namespace", "name": "", "tools": [{"type": "function", "name": "a__b", "parameters": {"type": "object"}}]}
            ]
        }))
        .unwrap();
        let names: Vec<&str> = dedup.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["a__b_2", "a__b"]);
        assert_eq!(dedup.tool_namespaces.get("a__b_2"), Some(&("a".into(), "b".into())));
        assert!(!dedup.tool_namespaces.contains_key("a__b"));
    }

    #[test]
    fn chat_stream_and_full_match_for_interleaved_non_codex_parts_and_passthrough_commentary() {
        use crate::ir::{Finish, Sig};
        // Non-Codex interleaved [Text("A"), Reasoning("T1"), Sig, Reasoning("T2"), Text("B")]
        // has no MessageBreak, so streaming and render_full both join without spurious blank lines.
        let events = vec![
            Event::Text("A".into()),
            Event::Reasoning("T1".into()),
            Event::ReasoningSig(Sig::Claude("sig1".into())),
            Event::Reasoning("T2".into()),
            Event::Text("B".into()),
            Event::Finish(Finish::Stop),
        ];
        let mut r = chat::Renderer::new("claude-opus-5-5", false);
        let mut frames = Vec::new();
        for ev in &events {
            r.push(ev, &mut frames);
        }
        r.finish(&mut frames);
        let (mut s_content, mut s_reasoning) = (String::new(), String::new());
        for f in &frames {
            if f.data == "[DONE]" {
                continue;
            }
            let v: Value = serde_json::from_str(&f.data).unwrap();
            if let Some(c) = v["choices"][0]["delta"]["content"].as_str() {
                s_content.push_str(c);
            }
            if let Some(rc) = v["choices"][0]["delta"]["reasoning_content"].as_str() {
                s_reasoning.push_str(rc);
            }
        }
        let mut agg = Aggregate::default();
        for ev in &events {
            agg.push(ev);
        }
        let full = chat::render_full(&agg, "claude-opus-5-5");
        assert_eq!(s_content, "AB");
        assert_eq!(full["choices"][0]["message"]["content"], s_content);
        assert_eq!(s_reasoning, "T1T2");
        assert_eq!(full["choices"][0]["message"]["reasoning_content"], s_reasoning);

        // Passthrough fast text delta preserves commentary phase and message breaks in Aggregate.
        let mut fast_p = responses::Parser::default();
        let mut fast_agg = Aggregate::default();
        let mut scratch = Vec::new();
        fast_p.feed_event(
            None,
            "",
            Some(&json!({"type":"response.output_item.added","output_index":0,"item":{"id":"mc","type":"message","phase":"commentary","content":[]}})),
            &mut scratch,
        );
        assert!(fast_p.append_passthrough_text_delta(
            r#"{"type":"response.output_text.delta","output_index":0,"item_id":"mc","content_index":0,"delta":"Step 1"}"#,
            &mut fast_agg,
        ));
        fast_p.feed_event(
            None,
            "",
            Some(&json!({"type":"response.output_item.added","output_index":1,"item":{"id":"mf","type":"message","phase":"final_answer","content":[]}})),
            &mut scratch,
        );
        assert!(fast_p.append_passthrough_text_delta(
            r#"{"type":"response.output_text.delta","output_index":1,"item_id":"mf","content_index":0,"delta":"Answer"}"#,
            &mut fast_agg,
        ));
        assert!(matches!(
            fast_agg.parts.as_slice(),
            [Part::Commentary(c), Part::Text(t)] if c == "Step 1" && t == "Answer"
        ));

        // Streaming responses::Renderer preserves commentary phase and separates MessageBreak items.
        let mut rr = responses::Renderer::new("gpt-6-astra", &Request::default());
        let mut rframes = Vec::new();
        rr.push(&Event::Commentary("Checking".into()), &mut rframes);
        rr.push(&Event::MessageBreak, &mut rframes);
        rr.push(&Event::Text("First".into()), &mut rframes);
        rr.push(&Event::MessageBreak, &mut rframes);
        rr.push(&Event::Text("Second".into()), &mut rframes);
        rr.push(&Event::Finish(Finish::Stop), &mut rframes);
        rr.finish(&mut rframes);
        let completed = rframes
            .iter()
            .find(|f| f.event.as_deref() == Some("response.completed"))
            .map(|f| serde_json::from_str::<Value>(&f.data).unwrap())
            .unwrap();
        let out = completed["response"]["output"].as_array().unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["phase"], "commentary");
        assert_eq!(out[0]["content"][0]["text"], "Checking");
        assert!(out[1].get("phase").is_none());
        assert_eq!(out[1]["content"][0]["text"], "First");
        assert_eq!(out[2]["content"][0]["text"], "Second");
    }
}
