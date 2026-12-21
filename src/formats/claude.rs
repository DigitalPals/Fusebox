//! Anthropic Messages API.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{Frame, StreamParser, StreamRenderer, text_of};
use crate::ir::*;

#[cfg(test)]
#[path = "claude_thinking_tests.rs"]
mod claude_thinking_tests;

/// Foreign reasoning state rides in the thinking `signature` so Claude clients
/// (Claude Code) send it back on the next turn.
const CODEX_SIG: &str = "cpx-codex:";
const GEMINI_SIG: &str = "cpx-gemini:";
const DEVIN_SIG: &str = "cpx-devin:";

fn sig_from_signature(s: &str) -> Sig {
    if let Some(enc) = s.strip_prefix(CODEX_SIG) {
        Sig::Codex { id: None, encrypted: enc.to_string() }
    } else if let Some(g) = s.strip_prefix(GEMINI_SIG) {
        Sig::Gemini(g.to_string())
    } else if let Some(d) = s.strip_prefix(DEVIN_SIG) {
        Sig::Devin(d.to_string())
    } else {
        Sig::Claude(s.to_string())
    }
}

fn sig_to_signature(sig: &Sig) -> String {
    match sig {
        Sig::Claude(s) => s.clone(),
        Sig::Codex { encrypted, .. } => format!("{CODEX_SIG}{encrypted}"),
        Sig::Gemini(g) => format!("{GEMINI_SIG}{g}"),
        Sig::Devin(d) => format!("{DEVIN_SIG}{d}"),
    }
}

// ------------------------------------------------------------------ request in

pub fn parse_request(v: &Value) -> Result<Request, String> {
    let mut req = Request {
        max_tokens: v["max_tokens"].as_u64(),
        temperature: v["temperature"].as_f64(),
        top_p: v["top_p"].as_f64(),
        ..Default::default()
    };
    req.stop = v["stop_sequences"]
        .as_array()
        .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
        .unwrap_or_default();

    match &v["system"] {
        Value::String(s) if !s.is_empty() => req.system.push(s.clone()),
        Value::Array(blocks) => {
            for b in blocks {
                if let Some(t) = b["text"].as_str().filter(|t| !t.is_empty()) {
                    req.system.push(t.to_string());
                }
            }
        }
        _ => {}
    }

    let effort = v["output_config"]["effort"].as_str().map(String::from);
    req.reasoning = match v["thinking"]["type"].as_str() {
        Some("enabled") => Some(Reasoning { budget: v["thinking"]["budget_tokens"].as_u64(), effort, disabled: false }),
        Some("adaptive") => Some(Reasoning { effort: effort.or(Some("medium".into())), ..Default::default() }),
        Some("disabled") => Some(Reasoning { disabled: true, ..Default::default() }),
        _ => effort.map(|e| Reasoning { effort: Some(e), ..Default::default() }),
    };

    let messages = v["messages"].as_array().ok_or("`messages` must be an array")?;
    let mut added = Vec::new();
    for m in messages {
        let role = match m["role"].as_str() {
            Some("assistant") => Role::Assistant,
            Some("system") => {
                let t = text_of(&m["content"]);
                if !t.is_empty() {
                    req.system.push(t);
                }
                added.extend(tool_additions(&m["content"]));
                continue;
            }
            _ => Role::User,
        };
        req.messages.push(Message { role, parts: blocks_to_parts(&m["content"]) });
    }
    req.tools.extend(v["tools"].as_array().into_iter().flatten().filter_map(tool_of));
    // Tools added mid-conversation follow the top-level ones; a name already listed keeps its first definition.
    for t in added.into_iter().filter_map(tool_of) {
        if !req.tools.iter().any(|known| known.name == t.name) {
            req.tools.push(t);
        }
    }
    req.tool_choice = match v["tool_choice"]["type"].as_str() {
        Some("any") => ToolChoice::Required,
        Some("none") => ToolChoice::None,
        Some("tool") => ToolChoice::Tool(v["tool_choice"]["name"].as_str().unwrap_or_default().to_string()),
        _ => ToolChoice::Auto,
    };
    if v["tool_choice"]["disable_parallel_tool_use"].as_bool() == Some(true) {
        req.parallel_tool_calls = Some(false);
    }
    Ok(req)
}

fn tool_of(t: &Value) -> Option<Tool> {
    // Anthropic-defined server/client tools (web_search_*, bash_*, ...) have no schema.
    let name = t["name"].as_str()?;
    t.get("input_schema")?;
    Some(Tool {
        name: name.to_string(),
        description: t["description"].as_str().unwrap_or_default().to_string(),
        parameters: super::chat::params_or_empty(&t["input_schema"]),
    })
}

/// Tool definitions that Claude Code declares mid-conversation in `tool_addition`
/// blocks of system messages. A `tool_reference` names a tool that is already sent
/// (`defer_loading` tools are sent up front), and a `tool_removal` leaves the tool
/// callable, so neither changes the tool list.
fn tool_additions(content: &Value) -> impl Iterator<Item = &Value> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_addition")
        .map(|b| &b["tool"]["definition"])
        .filter(|definition| definition.is_object())
}

fn blocks_to_parts(content: &Value) -> Vec<Part> {
    let blocks = match content {
        Value::String(s) => return vec![Part::Text(s.clone())],
        Value::Array(b) => b,
        _ => return vec![],
    };
    let mut parts = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => {
                if let Some(t) = b["text"].as_str() {
                    parts.push(Part::Text(t.to_string()));
                }
            }
            Some("image") => {
                let src = &b["source"];
                match src["type"].as_str() {
                    Some("base64") => parts.push(Part::Image(Image::Base64 {
                        mime: src["media_type"].as_str().unwrap_or("image/png").to_string(),
                        data: src["data"].as_str().unwrap_or_default().to_string(),
                    })),
                    Some("url") => {
                        parts.push(Part::Image(Image::Url(src["url"].as_str().unwrap_or_default().to_string())))
                    }
                    _ => {}
                }
            }
            Some("thinking") => parts.push(Part::Reasoning {
                text: b["thinking"].as_str().unwrap_or_default().to_string(),
                sig: b["signature"].as_str().filter(|s| !s.is_empty()).map(sig_from_signature),
            }),
            Some("redacted_thinking") => {
                parts.push(Part::RedactedReasoning(b["data"].as_str().unwrap_or_default().to_string()))
            }
            Some("tool_use") => parts.push(Part::ToolCall {
                id: b["id"].as_str().unwrap_or_default().to_string(),
                name: b["name"].as_str().unwrap_or_default().to_string(),
                args: b["input"].to_string(),
                sig: None,
            }),
            Some("tool_result") => parts.push(Part::ToolResult {
                id: b["tool_use_id"].as_str().unwrap_or_default().to_string(),
                name: None,
                content: blocks_to_parts(&b["content"]),
                is_error: b["is_error"].as_bool().unwrap_or(false),
            }),
            Some("document") => {
                let src = &b["source"];
                let title = b["title"].as_str().filter(|s| !s.is_empty()).map(String::from);
                let context = b["context"].as_str().filter(|s| !s.is_empty()).map(String::from);
                let doc_header = || -> Option<String> {
                    match (title.as_deref(), context.as_deref()) {
                        (Some(t), Some(c)) => Some(format!("[Document: {t}]\n{c}")),
                        (Some(t), None) => Some(format!("[Document: {t}]")),
                        (None, Some(c)) => Some(c.to_string()),
                        (None, None) => None,
                    }
                };
                match src["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = src["data"].as_str() {
                            if let Some(hdr) = doc_header() {
                                parts.push(Part::Text(format!("{hdr}\n{t}")));
                            } else {
                                parts.push(Part::Text(t.to_string()));
                            }
                        }
                    }
                    Some("content") => {
                        if let Some(hdr) = doc_header() {
                            parts.push(Part::Text(hdr));
                        }
                        parts.extend(blocks_to_parts(&src["content"]));
                    }
                    Some("base64") => {
                        if let Some(data) = src["data"].as_str().filter(|s| !s.is_empty()) {
                            let mime =
                                src["media_type"].as_str().filter(|s| !s.is_empty()).unwrap_or("application/pdf");
                            parts.push(Part::Document(Document::Base64 {
                                mime: mime.to_string(),
                                data: data.to_string(),
                                filename: None,
                                title,
                                context,
                            }));
                        }
                    }
                    Some("url") => {
                        if let Some(url) =
                            src["url"].as_str().filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                        {
                            parts.push(Part::Document(Document::Url {
                                url: url.to_string(),
                                mime: None,
                                title,
                                context,
                            }));
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    parts
}

// ----------------------------------------------------------------- request out

/// Older Claude models that need `budget_tokens` instead of adaptive thinking.
pub fn uses_budget_thinking(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.contains("claude-3")
        || m.contains("haiku-4-5")
        || m.contains("sonnet-4-5")
        || m.contains("opus-4-5")
        || m.contains("opus-4-1")
        || m.starts_with("claude-opus-4-2025")
        || m.starts_with("claude-sonnet-4-2025")
        || m == "claude-opus-4"
        || m == "claude-sonnet-4"
}

/// Opus 4.7 and later, Sonnet/Haiku 5.5, Fable and Mythos reject `temperature`
/// and `top_p` (Sonnet 5.5 any non-default value), so they are left out.
fn rejects_sampling(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    ["opus-4-7", "opus-4-8", "opus-5", "sonnet-5", "haiku-5-5", "fable", "mythos"].iter().any(|k| m.contains(k))
}

/// Claude 4.6 and later, Fable and Mythos answer a final assistant message (prefill)
/// with a 400; Haiku 4.5 and older still continue from it.
fn rejects_prefill(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    if m.contains("fable") || m.contains("mythos") {
        return true;
    }
    // One- or two-digit version numbers; a date such as `20250514` is not a minor version.
    let number = |s: &str| {
        let digits = &s[..s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len())];
        (1..=2).contains(&digits.len()).then(|| digits.parse::<u32>().ok()).flatten()
    };
    ["opus-", "sonnet-", "haiku-"].iter().any(|family| {
        m.match_indices(family).any(|(at, _)| {
            let mut version = m[at + family.len()..].split(['-', '.']);
            version
                .next()
                .and_then(number)
                .is_some_and(|major| (major, version.next().and_then(number).unwrap_or(0)) >= (4, 6))
        })
    })
}

/// Drops the final assistant message (prefill) of a translated Claude body when its
/// model rejects prefill, unless it is the only message. Manual thinking, the only
/// mode whose setup depends on the last assistant turn, is limited to models that
/// accept prefill, so dropping it here cannot change that choice.
pub(crate) fn drop_rejected_prefill(body: &mut Value) -> bool {
    if !body["model"].as_str().is_some_and(rejects_prefill) {
        return false;
    }
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else { return false };
    if messages.len() < 2 || messages.last().is_none_or(|m| m["role"] != "assistant") {
        return false;
    }
    messages.pop();
    true
}

pub(crate) const OPUS_5_6: &str = "claude-opus-5-6";
pub(crate) const SONNET_5_6: &str = "claude-sonnet-5-6";

fn is_sonnet_5_6(lower: &str) -> bool {
    let base = lower.strip_suffix("[1m]").unwrap_or(lower);
    exact_or_dated(base, SONNET_5_6) || exact_or_dated(base, "claude-sonnet-5.6")
}

pub(crate) fn is_claude_5_6(lower: &str) -> bool {
    let base = lower.strip_suffix("[1m]").unwrap_or(lower);
    exact_or_dated(base, OPUS_5_6) || exact_or_dated(base, "claude-opus-5.6") || is_sonnet_5_6(lower)
}

pub(crate) fn exact_or_dated(base: &str, prefix: &str) -> bool {
    base == prefix || base.strip_prefix(prefix).and_then(|s| s.strip_prefix('-')).is_some_and(is_date)
}

fn is_date(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Models that reject forced tool use (`tool_choice` `any` or `tool`) even with thinking off.
fn rejects_forced_tool_use(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    is_claude_5_6(&m)
        || ["opus-5-5", "sonnet-5-5", "fable-5-1", "mythos-5-1", "fable-5-2", "mythos-5-2"]
            .iter()
            .any(|k| m.contains(k))
}

pub fn default_max_tokens(model: &str) -> u64 {
    let m = model.to_ascii_lowercase();
    if m.contains("claude-3") {
        8192
    } else if uses_budget_thinking(&m) {
        32_000
    } else {
        64_000
    }
}

/// Manual thinking needs at least 1024 tokens and a strictly larger output cap.
/// Keep the usual answer reserve when possible, but never increase a caller's cap.
pub fn thinking_budget(max_tokens: u64, requested: u64) -> Result<u64, String> {
    if max_tokens <= 1024 {
        return Err(
            "Manual Claude thinking requires max_tokens greater than 1024; increase the limit or disable thinking"
                .into(),
        );
    }
    let ceiling = max_tokens.saturating_sub(1024).max(1024);
    Ok(requested.clamp(1024, ceiling))
}

fn manual_thinking_allowed(req: &Request) -> bool {
    // Responses encodes reasoning and calls as separate items. They form one
    // assistant turn on Claude even while the IR keeps OpenAI message endings.
    let parts = req
        .messages
        .iter()
        .rev()
        .filter(|message| !message.parts.is_empty())
        .skip_while(|message| message.role != Role::Assistant)
        .take_while(|message| message.role == Role::Assistant)
        .flat_map(|message| &message.parts);
    let mut tools = false;
    let mut signed_thinking = false;
    for part in parts {
        tools |= matches!(part, Part::ToolCall { .. });
        signed_thinking |=
            matches!(part, Part::Reasoning { sig: Some(Sig::Claude(_)), .. } | Part::RedactedReasoning(_));
    }
    !tools || signed_thinking
}

pub fn validate_thinking_budget(req: &Request, model: &str) -> Result<(), String> {
    if uses_budget_thinking(model)
        && manual_thinking_allowed(req)
        && let Some(budget) = req.reasoning.as_ref().and_then(Reasoning::budget_tokens)
    {
        thinking_budget(req.max_tokens.unwrap_or_else(|| default_max_tokens(model)), budget)?;
    }
    Ok(())
}

/// Validate native requests too, including ones configured by a model suffix.
pub fn validate_native_thinking_budget(body: &Value, model: &str) -> Result<(), String> {
    if uses_budget_thinking(model) && body["thinking"]["type"] == "enabled" {
        let max = body["max_tokens"].as_u64().unwrap_or_else(|| default_max_tokens(model));
        let budget =
            body["thinking"]["budget_tokens"].as_u64().ok_or("Manual Claude thinking requires budget_tokens")?;
        if budget < 1024 || budget >= max {
            return Err("Manual Claude thinking requires 1024 <= budget_tokens < max_tokens".into());
        }
    }
    Ok(())
}

/// Enable Anthropic's moving cache boundary for translated conversations.
/// Call only for an actual Claude provider, not every provider using its wire format.
/// Explicit controls, including OpenAI's intentional explicit-with-no-markers mode,
/// take precedence. With no existing markers, the default 5m TTL cannot conflict.
#[cfg(test)]
pub fn apply_translated_cache_policy(original: &Value, body: &mut Value) {
    let explicit = original["prompt_cache_options"]["mode"] == "explicit";
    apply_translated_cache_policy_with(explicit, !explicit && crate::cache::has_markers(original), body);
}

/// The same, with the caller's mode and markers already known for this request.
#[cfg(test)]
pub fn apply_translated_cache_policy_with(explicit_mode: bool, original_markers: bool, body: &mut Value) {
    if !explicit_mode && !original_markers && !crate::cache::has_markers(body) {
        body["cache_control"] = json!({ "type": "ephemeral" });
    }
}

pub fn sanitize_tool_id(id: &str) -> String {
    let s: String =
        id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    if s.is_empty() { new_id("toolu_") } else { s }
}

fn image_block(img: &Image) -> Value {
    match img {
        Image::Base64 { mime, data } => {
            json!({ "type": "image", "source": { "type": "base64", "media_type": mime, "data": data } })
        }
        Image::Url(u) => json!({ "type": "image", "source": { "type": "url", "url": u } }),
    }
}

fn document_block(doc: &Document) -> Value {
    let placeholder = || json!({ "type": "text", "text": format!("[document: {}]", doc.safe_label()) });
    let (mut block, title, context) = match doc {
        Document::Base64 { mime, data, title, context, .. } => {
            if mime.eq_ignore_ascii_case("application/pdf") {
                (
                    json!({
                        "type": "document",
                        "source": { "type": "base64", "media_type": "application/pdf", "data": data }
                    }),
                    title,
                    context,
                )
            } else if let Some(text) = doc.decode_plain_text() {
                (
                    json!({
                        "type": "document",
                        "source": { "type": "text", "media_type": "text/plain", "data": text }
                    }),
                    title,
                    context,
                )
            } else {
                // Anthropic only accepts PDF base64 or plain-text documents; downgrade other
                // binary types (docx, octet-stream, audio) to a safe text placeholder.
                return placeholder();
            }
        }
        Document::Url { url, mime, title, context, .. } => {
            if !(url.starts_with("http://") || url.starts_with("https://"))
                || !mime.as_deref().is_none_or(|m| m.eq_ignore_ascii_case("application/pdf"))
            {
                return placeholder();
            }
            (json!({ "type": "document", "source": { "type": "url", "url": url } }), title, context)
        }
    };
    if let Some(t) = title.as_deref().filter(|s| !s.is_empty()) {
        block["title"] = t.into();
    }
    if let Some(c) = context.as_deref().filter(|s| !s.is_empty()) {
        block["context"] = c.into();
    }
    block
}

/// Map explicit disable requests to the lowest supported thinking configuration.
/// Sonnet 5.5 supports between_tools. Sonnet 5.6 replaces it with adaptive thinking at low effort.
pub fn normalize_disabled_thinking(body: &mut Value, model: &str) {
    let mode = body["thinking"]["type"].as_str();
    if !matches!(mode, Some("disabled" | "between_tools")) {
        return;
    }
    let model = model.to_ascii_lowercase();
    if mode == Some("between_tools") {
        if is_sonnet_5_6(&model) {
            body["thinking"]["type"] = "adaptive".into();
            body["output_config"]["effort"] = "low".into();
        }
    } else if model.contains("sonnet-5-5") {
        body["thinking"] = json!({ "type": "between_tools" });
        // between_tools only accepts low, medium and high effort.
        if matches!(body["output_config"]["effort"].as_str(), Some("xhigh" | "max")) {
            body["output_config"]["effort"] = "high".into();
        }
    } else if model.contains("opus-5-5")
        || model.contains("fable-5")
        || model.contains("mythos-5")
        || model.contains("mythos-preview")
        || crate::discovery::thinking_always_on(&model).unwrap_or_else(|| is_claude_5_6(&model))
    {
        body["thinking"] = json!({ "type": "adaptive" });
        body["output_config"]["effort"] = "low".into();
    }
}

/// Models verified to accept mid-conversation `{"role": "system"}` turns
/// without a beta header on Anthropic's official API. Uses a strict allowlist
/// (rejecting slash-prefixed gateway aliases, legacy models, `claude-sonnet-5`,
/// and arbitrary unknown suffixes) so unverified targets keep hoisting into
/// top-level `system`.
pub fn supports_mid_session_system(model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.contains('/') {
        return false;
    }
    let normalized = trimmed.to_ascii_lowercase();
    let base = normalized.strip_suffix("[1m]").unwrap_or(&normalized);
    if base.contains('[') || base.contains(']') {
        return false;
    }
    let bytes = base.as_bytes();
    let mut normalized_base = String::with_capacity(base.len());
    for (i, ch) in base.char_indices() {
        if ch == '.' && i > 0 && i + 1 < bytes.len() && bytes[i - 1].is_ascii_digit() && bytes[i + 1].is_ascii_digit() {
            normalized_base.push('-');
        } else {
            normalized_base.push(ch);
        }
    }
    let base = normalized_base.as_str();
    let exact_or_dated = |prefix: &str| exact_or_dated(base, prefix);
    let minor_or_dated = |prefix: &str| {
        if exact_or_dated(prefix) {
            return true;
        }
        let Some(rest) = base.strip_prefix(prefix).and_then(|r| r.strip_prefix('-')) else {
            return false;
        };
        let (minor, tail) = rest.split_once('-').map_or((rest, None), |(m, t)| (m, Some(t)));
        (1..=2).contains(&minor.len()) && minor.bytes().all(|b| b.is_ascii_digit()) && tail.is_none_or(is_date)
    };
    exact_or_dated("claude-opus-4-8")
        || exact_or_dated("claude-opus-5")
        || exact_or_dated("claude-opus-5-5")
        || exact_or_dated(OPUS_5_6)
        || minor_or_dated("claude-fable-5")
        || minor_or_dated("claude-mythos-5")
        || exact_or_dated("claude-mythos-preview")
        || exact_or_dated("claude-sonnet-5-5")
        || exact_or_dated(SONNET_5_6)
        || exact_or_dated("claude-haiku-5-5")
}

#[derive(Default)]
struct ClaudeMessageAccumulator {
    messages: Vec<Value>,
    role: Option<&'static str>,
    results: Vec<Value>,
    blocks: Vec<Value>,
    pending_system: Vec<(usize, Vec<Value>)>,
    leftover_system: Vec<(usize, Value)>,
}

impl ClaudeMessageAccumulator {
    fn started(&self) -> bool {
        !self.messages.is_empty() || self.role.is_some()
    }

    fn append_turn(&mut self, role: &'static str, results: Vec<Value>, blocks: Vec<Value>) {
        if results.is_empty() && blocks.is_empty() {
            return;
        }
        if self.role.is_some_and(|current| current != role) {
            self.flush();
        }
        self.role = Some(role);
        self.results.extend(results);
        self.blocks.extend(blocks);
    }

    fn queue_system(&mut self, seq: usize, blocks: Vec<Value>) {
        if blocks.is_empty() {
            return;
        }
        if !self.started() {
            for block in blocks {
                self.leftover_system.push((seq, block));
            }
            return;
        }
        self.pending_system.push((seq, blocks));
    }

    fn flush(&mut self) {
        let Some(role) = self.role.take() else {
            return;
        };
        let mut content = std::mem::take(&mut self.results);
        content.extend(std::mem::take(&mut self.blocks));
        if content.is_empty() {
            return;
        }
        self.messages.push(super::object([("role", role.into()), ("content", Value::Array(content))]));
        if role == "user" && !self.pending_system.is_empty() {
            for (_, turn_blocks) in std::mem::take(&mut self.pending_system) {
                if !turn_blocks.is_empty() {
                    self.messages
                        .push(super::object([("role", "system".into()), ("content", Value::Array(turn_blocks))]));
                }
            }
        }
    }

    fn finish(mut self) -> (Vec<Value>, Vec<(usize, Value)>) {
        self.flush();
        for (seq, turn_blocks) in std::mem::take(&mut self.pending_system) {
            for block in turn_blocks {
                self.leftover_system.push((seq, block));
            }
        }
        (self.messages, self.leftover_system)
    }
}

pub fn build_request(req: &Request, model: &str) -> Value {
    let mut o = Map::with_capacity(11);
    o.insert("model".into(), model.into());

    let max_tokens = req.max_tokens.unwrap_or_else(|| default_max_tokens(model));
    if let Some(r) = &req.reasoning {
        if r.disabled {
            o.insert("thinking".into(), json!({ "type": "disabled" }));
        } else if uses_budget_thinking(model) {
            if let Some(b) = r.budget_tokens() {
                // The request pipeline validates incompatible limits before building.
                // Still keep this builder panic-free for every parsed input.
                let budget = thinking_budget(max_tokens, b).unwrap_or(1024);
                o.insert("thinking".into(), json!({ "type": "enabled", "budget_tokens": budget }));
            }
        } else {
            let effort = match r.effort_level().as_deref() {
                Some("minimal") | Some("low") => "low",
                Some("medium") => "medium",
                Some("xhigh") if model.contains("4-6") => "max",
                Some("xhigh") if crate::discovery::lacks_effort(model, "xhigh") => {
                    if crate::discovery::lacks_effort(model, "max") { "high" } else { "max" }
                }
                Some("xhigh") => "xhigh",
                Some("max") => "max",
                _ => "high",
            };
            o.insert("thinking".into(), json!({ "type": "adaptive" }));
            o.insert("output_config".into(), json!({ "effort": effort }));
        }
    }

    let mut out = Value::Object(o);
    normalize_disabled_thinking(&mut out, model);
    let mut thinking_on = matches!(out["thinking"]["type"].as_str(), Some("enabled" | "adaptive" | "between_tools"));
    let manual_thinking = out["thinking"]["type"] == "enabled";
    let o = out.as_object_mut().unwrap();

    // Only manual thinking requires a signed thinking block on the last tool turn.
    // Adaptive thinking accepts unsigned history; keep its mode and effort stable.
    if manual_thinking && !manual_thinking_allowed(req) {
        o.insert("thinking".into(), json!({ "type": "disabled" }));
        o.remove("output_config");
        thinking_on = false;
    }
    o.insert("max_tokens".into(), max_tokens.into());

    let mut next_system_seq = 0usize;
    let mut top_level_system: Vec<(usize, Value)> = req
        .system
        .iter()
        .map(|t| {
            let seq = next_system_seq;
            next_system_seq += 1;
            (seq, json!({ "type": "text", "text": t }))
        })
        .collect();
    let in_place_system = supports_mid_session_system(model);
    let mut acc = ClaudeMessageAccumulator::default();

    for m in &req.messages {
        if matches!(m.role, Role::System | Role::Developer) {
            let seq = next_system_seq;
            next_system_seq += 1;
            let has_non_text = m.parts.iter().any(|p| !matches!(p, Part::Text(_) | Part::CacheBreakpoint(_)));
            if in_place_system && !has_non_text && acc.started() {
                let text_blocks: Vec<Value> = m
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text(t) if !t.trim().is_empty() => Some(json!({ "type": "text", "text": t })),
                        _ => None,
                    })
                    .collect();
                acc.queue_system(seq, text_blocks);
            } else {
                let joined = m
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !joined.trim().is_empty() {
                    top_level_system.push((seq, json!({ "type": "text", "text": joined })));
                }
            }
            continue;
        }
        let mut blocks = Vec::new();
        let mut results = Vec::new();
        for p in &m.parts {
            match p {
                Part::Text(t) | Part::Commentary(t) if !t.trim().is_empty() => {
                    blocks.push(json!({ "type": "text", "text": t }))
                }
                Part::Image(i) => blocks.push(image_block(i)),
                Part::Document(d) if m.role == Role::User => blocks.push(document_block(d)),
                Part::Reasoning { text, sig: Some(Sig::Claude(s)) } if m.role == Role::Assistant => {
                    blocks.push(json!({ "type": "thinking", "thinking": text, "signature": s }))
                }
                Part::RedactedReasoning(d) if m.role == Role::Assistant => {
                    blocks.push(json!({ "type": "redacted_thinking", "data": d }))
                }
                Part::ToolCall { id, name, args, .. } => blocks.push(json!({
                    "type": "tool_use", "id": sanitize_tool_id(id), "name": name, "input": parse_args(args)
                })),
                Part::ToolResult { id, content, is_error, .. } => {
                    let inner: Vec<Value> = content
                        .iter()
                        .filter_map(|c| match c {
                            Part::Text(t) if !t.is_empty() => Some(json!({ "type": "text", "text": t })),
                            Part::Image(i) => Some(image_block(i)),
                            Part::Document(d) => Some(document_block(d)),
                            _ => None,
                        })
                        .collect();
                    let mut r = super::object([
                        ("type", "tool_result".into()),
                        ("tool_use_id", sanitize_tool_id(id).into()),
                        ("content", Value::Array(inner)),
                    ]);
                    if *is_error {
                        r["is_error"] = true.into();
                    }
                    results.push(r);
                }
                _ => {}
            }
        }
        let role = if m.role == Role::Assistant { "assistant" } else { "user" };
        acc.append_turn(role, results, blocks);
    }
    let (messages, leftover_system) = acc.finish();
    top_level_system.extend(leftover_system);
    top_level_system.sort_by_key(|(seq, _)| *seq);
    if !top_level_system.is_empty() {
        o.insert("system".into(), Value::Array(top_level_system.into_iter().map(|(_, v)| v).collect()));
    }
    o.insert("messages".into(), Value::Array(messages));

    let mut permitted = req.permitted_tools();
    if !permitted.is_empty() {
        let mut tc = match &req.tool_choice {
            ToolChoice::Required | ToolChoice::Allowed { required: true, .. } => json!({ "type": "any" }),
            ToolChoice::Tool(n) => json!({ "type": "tool", "name": n }),
            _ => json!({ "type": "auto" }),
        };
        // Haiku 5.5 supports forced tools with adaptive thinking (the response
        // starts with the tool call). Other thinking models still require auto.
        if tc["type"] != "auto" && ((thinking_on && !model.contains("haiku-5-5")) || rejects_forced_tool_use(model)) {
            // Keep a single-tool restriction when weakening forced tool choice to auto.
            if let ToolChoice::Tool(n) = &req.tool_choice {
                permitted.retain(|t| t.name == *n);
            }
            tc = json!({ "type": "auto" });
        }
        if !permitted.is_empty() {
            o.insert(
                "tools".into(),
                permitted
                    .iter()
                    .map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.parameters }))
                    .collect(),
            );
            if req.parallel_tool_calls == Some(false) {
                tc["disable_parallel_tool_use"] = true.into();
            }
            o.insert("tool_choice".into(), tc);
        }
    }
    if !thinking_on && !rejects_sampling(model) {
        if let Some(t) = req.temperature {
            o.insert("temperature".into(), t.clamp(0.0, 1.0).into());
        } else if let Some(p) = req.top_p {
            o.insert("top_p".into(), p.into());
        }
    }
    if !req.stop.is_empty() {
        o.insert("stop_sequences".into(), req.stop.clone().into());
    }
    if let Some(ResponseFormat::JsonSchema { schema, .. }) = &req.response_format {
        let oc = o.entry("output_config").or_insert_with(|| json!({}));
        oc["format"] = json!({ "type": "json_schema", "schema": schema });
    }
    o.insert("stream".into(), true.into());
    out
}

// --------------------------------------------------------------- stream parser

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PassthroughTextDelta<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(rename = "index")]
    _index: u64,
    #[serde(borrow, deserialize_with = "super::deserialize_object")]
    delta: TextDelta<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextDelta<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(rename = "text", borrow)]
    _text: super::StrOnly<'a>,
}

pub(super) fn is_passthrough_text_delta(data: &str) -> bool {
    super::text_delta_object::<PassthroughTextDelta<'_>>(data)
        .is_some_and(|delta| delta.kind == "content_block_delta" && delta.delta.kind == "text_delta")
}

#[derive(Default)]
pub struct Parser {
    started: bool,
}

pub fn finish_of(s: &str) -> Finish {
    match s {
        "max_tokens" | "model_context_window_exceeded" => Finish::Length,
        "tool_use" => Finish::ToolCalls,
        "refusal" => Finish::Filter,
        _ => Finish::Stop,
    }
}

pub fn usage_of(u: &Value) -> Usage {
    Usage {
        input: u["input_tokens"].as_u64().unwrap_or(0),
        output: u["output_tokens"].as_u64().unwrap_or(0),
        cache_read: u["cache_read_input_tokens"].as_u64().unwrap_or(0),
        cache_write: u["cache_creation_input_tokens"].as_u64().unwrap_or(0),
        reasoning: u["output_tokens_details"]["thinking_tokens"]
            .as_u64()
            .or_else(|| u["output_tokens_details"]["reasoning_tokens"].as_u64())
            .unwrap_or(0),
        ..Default::default()
    }
}

fn usage_json(u: &Usage) -> Value {
    let mut usage = json!({
        "input_tokens": u.input,
        "output_tokens": u.output,
        "cache_read_input_tokens": u.cache_read,
        "cache_creation_input_tokens": u.cache_write,
    });
    if u.reasoning > 0 {
        usage["output_tokens_details"] = json!({"thinking_tokens": u.reasoning});
    }
    usage
}

fn status_of_error(kind: &str) -> u16 {
    match kind {
        "invalid_request_error" => 400,
        "authentication_error" => 401,
        "permission_error" => 403,
        "not_found_error" => 404,
        "rate_limit_error" => 429,
        "overloaded_error" => 529,
        _ => 500,
    }
}

impl StreamParser for Parser {
    fn feed_event(&mut self, name: Option<&str>, _data: &str, v: Option<&Value>, out: &mut Vec<Event>) {
        let Some(v) = v else { return };
        let kind = v["type"].as_str().or(name).unwrap_or_default();
        match kind {
            "message_start" => {
                let m = &v["message"];
                if !self.started {
                    self.started = true;
                    out.push(Event::Start {
                        id: m["id"].as_str().map(String::from),
                        model: m["model"].as_str().map(String::from),
                    });
                }
                out.push(Event::Usage(usage_of(&m["usage"])));
            }
            "content_block_start" => {
                let key = v["index"].as_u64().unwrap_or(0) as usize;
                let b = &v["content_block"];
                match b["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = b["text"].as_str().filter(|t| !t.is_empty()) {
                            out.push(Event::Text(t.to_string()));
                        }
                    }
                    Some("thinking") => {
                        out.push(Event::ReasoningStart);
                        if let Some(t) = b["thinking"].as_str().filter(|t| !t.is_empty()) {
                            out.push(Event::Reasoning(t.to_string()));
                        }
                    }
                    Some("redacted_thinking") => {
                        out.push(Event::RedactedReasoning(b["data"].as_str().unwrap_or_default().to_string()))
                    }
                    Some("tool_use") => {
                        out.push(Event::ToolStart {
                            key,
                            id: b["id"].as_str().unwrap_or_default().to_string(),
                            name: b["name"].as_str().unwrap_or_default().to_string(),
                        });
                        if let Some(input) = b["input"].as_object().filter(|o| !o.is_empty()) {
                            out.push(Event::ToolArgs { key, delta: Value::Object(input.clone()).to_string() });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let key = v["index"].as_u64().unwrap_or(0) as usize;
                let d = &v["delta"];
                match d["type"].as_str() {
                    Some("text_delta") => out.push(Event::Text(d["text"].as_str().unwrap_or_default().to_string())),
                    Some("thinking_delta") => {
                        out.push(Event::Reasoning(d["thinking"].as_str().unwrap_or_default().to_string()))
                    }
                    Some("signature_delta") => out.push(Event::ReasoningSig(Sig::Claude(
                        d["signature"].as_str().unwrap_or_default().to_string(),
                    ))),
                    Some("input_json_delta") => {
                        let p = d["partial_json"].as_str().unwrap_or_default();
                        if !p.is_empty() {
                            out.push(Event::ToolArgs { key, delta: p.to_string() });
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(r) = v["delta"]["stop_reason"].as_str() {
                    out.push(Event::Finish(finish_of(r)));
                }
                if v["usage"].is_object() {
                    out.push(Event::Usage(usage_of(&v["usage"])));
                }
            }
            "error" => {
                let e = &v["error"];
                // Preserve Claude's typed errors (especially overload retry semantics).
                // Only an ambiguous gateway timeout takes priority.
                let explicit = super::error_http_status(v).filter(|s| crate::proxy::ambiguous_upstream_status(*s));
                out.push(Event::Error {
                    status: explicit.unwrap_or_else(|| status_of_error(e["type"].as_str().unwrap_or_default())),
                    message: e["message"].as_str().unwrap_or("upstream error").to_string(),
                });
            }
            _ => {}
        }
    }
}

pub fn full_to_events(v: &Value) -> Vec<Event> {
    let mut out =
        vec![Event::Start { id: v["id"].as_str().map(String::from), model: v["model"].as_str().map(String::from) }];
    for (i, b) in v["content"].as_array().into_iter().flatten().enumerate() {
        match b["type"].as_str() {
            Some("text") => out.push(Event::Text(b["text"].as_str().unwrap_or_default().to_string())),
            Some("thinking") => {
                out.push(Event::Reasoning(b["thinking"].as_str().unwrap_or_default().to_string()));
                if let Some(s) = b["signature"].as_str().filter(|s| !s.is_empty()) {
                    out.push(Event::ReasoningSig(Sig::Claude(s.to_string())));
                }
            }
            Some("redacted_thinking") => {
                out.push(Event::RedactedReasoning(b["data"].as_str().unwrap_or_default().to_string()))
            }
            Some("tool_use") => {
                out.push(Event::ToolStart {
                    key: i,
                    id: b["id"].as_str().unwrap_or_default().to_string(),
                    name: b["name"].as_str().unwrap_or_default().to_string(),
                });
                out.push(Event::ToolArgs { key: i, delta: b["input"].to_string() });
            }
            _ => {}
        }
    }
    out.push(Event::Usage(usage_of(&v["usage"])));
    out.push(Event::Finish(finish_of(v["stop_reason"].as_str().unwrap_or("end_turn"))));
    out
}

// ------------------------------------------------------------- stream renderer

#[derive(PartialEq)]
enum Block {
    None,
    Text,
    Thinking,
    Tool(usize),
}

#[derive(Serialize)]
struct BlockDelta<D> {
    #[serde(rename = "type")]
    kind: &'static str,
    index: usize,
    delta: D,
}

#[derive(Serialize)]
struct TextDeltaFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}

pub struct Renderer {
    id: String,
    model: String,
    started: bool,
    block: Block,
    index: usize,
    usage: Usage,
    finish: Option<Finish>,
    any_tool: bool,
    errored: bool,
    text_has_content: bool,
    text_trailing_newlines: u8,
    pending_text_sep: bool,
    last_text_commentary: Option<bool>,
}

impl Renderer {
    pub fn new(model: &str) -> Self {
        Self {
            id: new_id("msg_"),
            model: model.to_string(),
            started: false,
            block: Block::None,
            index: 0,
            usage: Usage::default(),
            finish: None,
            any_tool: false,
            errored: false,
            text_has_content: false,
            text_trailing_newlines: 0,
            pending_text_sep: false,
            last_text_commentary: None,
        }
    }

    fn ensure_started(&mut self, out: &mut Vec<Frame>) {
        if self.started {
            return;
        }
        self.started = true;
        out.push(Frame::named(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": self.id, "type": "message", "role": "assistant", "model": self.model,
                    "content": [], "stop_reason": null, "stop_sequence": null,
                    "usage": {
                        "input_tokens": self.usage.input, "output_tokens": 0,
                        "cache_read_input_tokens": self.usage.cache_read,
                        "cache_creation_input_tokens": self.usage.cache_write
                    }
                }
            })
            .to_string(),
        ));
    }

    fn close(&mut self, out: &mut Vec<Frame>) {
        if self.block != Block::None {
            out.push(Frame::named(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": self.index }).to_string(),
            ));
            self.index += 1;
            self.block = Block::None;
            self.text_has_content = false;
            self.text_trailing_newlines = 0;
            self.pending_text_sep = false;
            self.last_text_commentary = None;
        }
    }

    fn push_text(&mut self, t: &str, commentary: bool, out: &mut Vec<Frame>) {
        if self.block != Block::Text {
            self.open(Block::Text, json!({ "type": "text", "text": "" }), out);
        }
        if !t.is_empty() {
            if self.text_has_content
                && (self.pending_text_sep || self.last_text_commentary.is_some_and(|was| was != commentary))
            {
                let sep = super::blank_line_separator(self.text_trailing_newlines, t);
                if !sep.is_empty() {
                    self.text_trailing_newlines = super::update_trailing_newlines(self.text_trailing_newlines, sep);
                    self.delta(TextDeltaFrame { kind: "text_delta", text: sep }, out);
                }
            }
            self.pending_text_sep = false;
            self.text_has_content = true;
            self.last_text_commentary = Some(commentary);
            self.text_trailing_newlines = super::update_trailing_newlines(self.text_trailing_newlines, t);
        }
        self.delta(TextDeltaFrame { kind: "text_delta", text: t }, out);
    }

    fn open(&mut self, block: Block, content: Value, out: &mut Vec<Frame>) {
        self.close(out);
        out.push(Frame::named(
            "content_block_start",
            json!({ "type": "content_block_start", "index": self.index, "content_block": content }).to_string(),
        ));
        self.block = block;
    }

    fn delta(&self, delta: impl Serialize, out: &mut Vec<Frame>) {
        let frame = BlockDelta { kind: "content_block_delta", index: self.index, delta };
        out.push(Frame::named(frame.kind, serde_json::to_string(&frame).expect("serializable Claude delta")));
    }
}

fn stop_reason(f: Finish) -> &'static str {
    match f {
        Finish::Stop => "end_turn",
        Finish::Length => "max_tokens",
        Finish::ToolCalls => "tool_use",
        Finish::Filter => "refusal",
    }
}

impl StreamRenderer for Renderer {
    fn push(&mut self, ev: &Event, out: &mut Vec<Frame>) {
        if let Event::Usage(u) = ev {
            self.usage.merge(u);
            return;
        }
        if let Event::Start { .. } | Event::ReasoningStart = ev {
            return;
        }
        if let Event::MessageBreak = ev {
            if self.block == Block::Text && self.text_has_content {
                self.pending_text_sep = true;
            }
            return;
        }
        self.ensure_started(out);
        match ev {
            Event::Text(t) => self.push_text(t, false, out),
            Event::Commentary(t) => self.push_text(t, true, out),
            Event::Reasoning(t) => {
                if self.block != Block::Thinking {
                    self.open(Block::Thinking, json!({ "type": "thinking", "thinking": "", "signature": "" }), out);
                }
                self.delta(json!({ "type": "thinking_delta", "thinking": t }), out);
            }
            Event::ReasoningSig(sig) => {
                if self.block != Block::Thinking {
                    self.open(Block::Thinking, json!({ "type": "thinking", "thinking": "", "signature": "" }), out);
                }
                self.delta(json!({ "type": "signature_delta", "signature": sig_to_signature(sig) }), out);
                // A signature ends the thinking block.
                self.close(out);
            }
            Event::RedactedReasoning(d) => {
                self.open(Block::Thinking, json!({ "type": "redacted_thinking", "data": d }), out);
                self.close(out);
            }
            Event::ToolStart { key, id, name } => {
                self.any_tool = true;
                self.open(
                    Block::Tool(*key),
                    json!({ "type": "tool_use", "id": sanitize_tool_id(id), "name": name, "input": {} }),
                    out,
                );
            }
            Event::ToolArgs { key, delta } if self.block == Block::Tool(*key) => {
                self.delta(json!({ "type": "input_json_delta", "partial_json": delta }), out);
            }
            Event::Image { mime, data } => {
                // Assistant turns can't carry image blocks; inline it as a markdown data URL.
                if self.block != Block::Text {
                    self.open(Block::Text, json!({ "type": "text", "text": "" }), out);
                }
                let text = format!("![image](data:{mime};base64,{data})");
                self.delta(TextDeltaFrame { kind: "text_delta", text: &text }, out);
            }
            Event::Finish(f) => self.finish = Some(*f),
            Event::Error { status, message } => {
                self.errored = true;
                let msg = super::claude_prompt_too_long_message(*status, message);
                out.push(Frame::named("error", super::error_body(Format::Claude, *status, &msg).to_string()));
            }
            _ => {}
        }
    }

    fn finish(&mut self, out: &mut Vec<Frame>) {
        if self.errored {
            return;
        }
        self.ensure_started(out);
        self.close(out);
        let mut f = self.finish.unwrap_or(Finish::Stop);
        if self.any_tool && f == Finish::Stop {
            f = Finish::ToolCalls;
        }
        out.push(Frame::named(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop_reason(f), "stop_sequence": null },
                "usage": usage_json(&self.usage)
            })
            .to_string(),
        ));
        out.push(Frame::named("message_stop", json!({ "type": "message_stop" }).to_string()));
    }
}

pub fn render_full(agg: &Aggregate, model: &str) -> Value {
    let mut content: Vec<Value> = Vec::new();
    for p in &agg.parts {
        match p {
            Part::Text(t) | Part::Commentary(t) => {
                if let Some(last) = content.last_mut()
                    && last["type"] == "text"
                    && let Some(prev) = last["text"].as_str()
                {
                    let mut joined = prev.to_string();
                    super::push_separated(&mut joined, t);
                    last["text"] = joined.into();
                } else {
                    content.push(json!({ "type": "text", "text": t }));
                }
            }
            Part::Reasoning { text, sig } => {
                let s = sig.as_ref().map(sig_to_signature).unwrap_or_default();
                content.push(json!({ "type": "thinking", "thinking": text, "signature": s }));
            }
            Part::RedactedReasoning(d) => content.push(json!({ "type": "redacted_thinking", "data": d })),
            Part::Image(i) => content.push(json!({ "type": "text", "text": format!("![image]({})", i.to_url()) })),
            Part::ToolCall { id, name, args, .. } => content.push(json!({
                "type": "tool_use", "id": sanitize_tool_id(id), "name": name, "input": parse_args(args)
            })),
            _ => {}
        }
    }
    json!({
        "id": new_id("msg_"),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason(agg.finish_reason()),
        "stop_sequence": null,
        "usage": usage_json(&agg.usage)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefill_is_dropped_only_for_models_that_reject_it() {
        let rejecting = [
            "claude-opus-4-6",
            "claude-sonnet-4-6",
            "claude-opus-4-6[1m]",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-sonnet-4-8",
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5",
            "claude-fable-5-1",
            "claude-mythos-5-1",
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-mythos-preview",
        ];
        let accepting = [
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "claude-sonnet-4-5-20250929",
            "claude-opus-4-5",
            "claude-opus-4-1",
            "claude-opus-4-20250514",
            "claude-sonnet-4",
            "claude-3-7-sonnet-20250219",
            "claude-3-5-haiku-latest",
        ];
        let body = |model: &str| {
            json!({ "model": model, "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "Name a colour." }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "The colour is" }] },
            ] })
        };
        for model in rejecting {
            // Manual thinking inspects the last assistant turn; it never applies here.
            assert!(!uses_budget_thinking(model), "{model}");
            let mut b = body(model);
            assert!(drop_rejected_prefill(&mut b), "{model}");
            assert_eq!(b["messages"], json!([body(model)["messages"][0]]));
            assert!(!drop_rejected_prefill(&mut b), "{model}: only one prefill is dropped");
        }
        for model in accepting {
            let mut b = body(model);
            assert!(!drop_rejected_prefill(&mut b), "{model}");
            assert_eq!(b, body(model));
        }
        let mut only = json!({ "model": "claude-opus-5-5", "messages": [{ "role": "assistant", "content": "Hi" }] });
        assert!(!drop_rejected_prefill(&mut only));
        assert_eq!(only["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn translated_claude_requests_record_the_dropped_prefill() {
        let chat = json!({ "model": "claude-opus-5-5", "messages": [
            { "role": "user", "content": "Name a colour." },
            { "role": "assistant", "content": "The colour is" },
        ] });
        let req = super::super::chat::parse_request(&chat).unwrap();
        let mut body = build_request(&req, "claude-opus-5-5");
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(super::super::generation_controls(&mut body, Format::Claude, false, false), ["prefill_unsupported"]);
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["role"], "user");
        // Other wire formats keep their messages.
        let mut chat_body = chat.clone();
        assert!(super::super::generation_controls(&mut chat_body, Format::Chat, false, false).is_empty());
        assert_eq!(chat_body, chat);
        let mut haiku = build_request(&req, "claude-haiku-4-5");
        assert!(super::super::generation_controls(&mut haiku, Format::Claude, false, false).is_empty());
        assert_eq!(haiku["messages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn mid_conversation_tool_definitions_join_the_tool_list() {
        let read = json!({ "name": "Read", "description": "Read a file",
            "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } } });
        let body = json!({
            "model": "gpt-6.1-sol",
            "tools": [
                read,
                { "name": "deferred_lookup", "description": "Look up notes", "defer_loading": true,
                  "input_schema": { "type": "object", "properties": { "query": { "type": "string" } } } }
            ],
            "messages": [
                { "role": "user", "content": "Start task" },
                { "role": "system", "content": [
                    { "type": "text", "text": "<system-reminder>SubagentHandback is now available</system-reminder>" },
                    { "type": "tool_addition", "tool": { "type": "tool_definition", "definition": {
                        "name": "SubagentHandback", "description": "Deliver subagent report",
                        "input_schema": { "type": "object", "properties": { "summary": { "type": "string" } }, "required": ["summary"] }
                    } } },
                    { "type": "tool_addition", "tool": { "type": "tool_reference", "name": "deferred_lookup" } },
                    { "type": "tool_removal", "tool": { "type": "tool_reference", "name": "Read" } }
                ] },
                { "role": "assistant", "content": [{ "type": "tool_use", "id": "call_1", "name": "Read", "input": { "path": "README.md" } }] },
                { "role": "system", "content": [
                    { "type": "tool_addition", "tool": { "type": "tool_definition", "definition": {
                        "name": "Read", "description": "A redefinition", "input_schema": { "type": "object" }
                    } } },
                    { "type": "tool_addition", "tool": { "type": "tool_definition", "definition": {
                        "name": "SubagentHandback", "description": "Repeated", "input_schema": { "type": "object" }
                    } } },
                    { "type": "tool_addition", "tool": { "type": "tool_definition", "definition": { "name": "no_schema" } } }
                ] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "call_1", "content": "file contents" }] }
            ]
        });
        let req = parse_request(&body).unwrap();
        let names: Vec<_> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Read", "deferred_lookup", "SubagentHandback"]);
        assert_eq!(req.tools[0].description, "Read a file");
        assert_eq!(req.tools[2].description, "Deliver subagent report");
        assert_eq!(req.tools[2].parameters["required"], json!(["summary"]));
        assert_eq!(req.system, ["<system-reminder>SubagentHandback is now available</system-reminder>"]);
        assert_eq!(req.messages.len(), 3);

        let mut plain = body.clone();
        plain["messages"] = json!([{ "role": "user", "content": "Start task" }]);
        let names: Vec<_> = parse_request(&plain).unwrap().tools.into_iter().map(|t| t.name).collect();
        assert_eq!(names, ["Read", "deferred_lookup"]);
    }
}
