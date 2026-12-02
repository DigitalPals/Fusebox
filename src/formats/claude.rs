//! Anthropic Messages API.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::{Frame, StreamParser, StreamRenderer, args_settled, args_string, is_complete_json, text_of};
use crate::ir::*;
use crate::sse::SseEvent;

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
        Some("adaptive") => Some(Reasoning {
            disabled: effort.as_deref().is_some_and(|e| e.eq_ignore_ascii_case("none")),
            effort: effort.or(Some("medium".into())),
            ..Default::default()
        }),
        Some("disabled") => Some(Reasoning { disabled: true, ..Default::default() }),
        _ => effort.map(|e| Reasoning {
            disabled: e.eq_ignore_ascii_case("none"),
            effort: Some(e),
            ..Default::default()
        }),
    };
    if v["output_config"]["format"]["type"].as_str() == Some("json_schema")
        && v["output_config"]["format"]["schema"].is_object()
    {
        // Anthropic schemas allow optional properties; OpenAI `strict: true` rejects them.
        req.response_format = Some(ResponseFormat::JsonSchema {
            name: "response".into(),
            schema: v["output_config"]["format"]["schema"].clone(),
            strict: false,
        });
    }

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
                args: args_string(&b["input"]),
                sig: None,
            }),
            Some("tool_result") => parts.push(Part::ToolResult {
                id: b["tool_use_id"].as_str().unwrap_or_default().to_string(),
                name: None,
                content: blocks_to_parts(&b["content"]),
                is_error: b["is_error"].as_bool().unwrap_or(false),
            }),
            Some("document") => {
                if let Some(t) = b["source"]["data"].as_str().filter(|_| b["source"]["type"] == "text") {
                    parts.push(Part::Text(t.to_string()));
                } else if b["source"]["type"] == "content" {
                    parts.extend(blocks_to_parts(&b["source"]["content"]));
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

/// Models that reject forced tool use (`tool_choice` `any` or `tool`) even with thinking off.
fn rejects_forced_tool_use(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    ["opus-5-5", "sonnet-5-5", "fable-5-1", "mythos-5-1", "fable-5-2", "mythos-5-2"].iter().any(|k| m.contains(k))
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

fn emits_claude_part(role: Role, part: &Part) -> bool {
    match part {
        Part::Text(t) => !t.trim().is_empty(),
        Part::Image(_) => role != Role::Assistant,
        Part::Reasoning { sig: Some(Sig::Claude(_)), .. } | Part::RedactedReasoning(_) => role == Role::Assistant,
        Part::ToolCall { .. } | Part::ToolResult { .. } => true,
        _ => false,
    }
}

fn manual_thinking_allowed(req: &Request) -> bool {
    // Responses encodes reasoning and calls as separate items. They form one
    // assistant turn on Claude even while the IR keeps OpenAI message endings.
    // Skip turns that emit no Claude blocks (e.g. foreign reasoning) so they
    // cannot hide an earlier unsigned assistant tool turn.
    let parts = req
        .messages
        .iter()
        .rev()
        .filter(|message| message.parts.iter().any(|p| emits_claude_part(message.role, p)))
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

/// Map explicit disable requests to the lowest supported thinking configuration.
/// Sonnet 5.5 can disable up-front thinking; Opus 5.5, Fable and Mythos cannot
/// disable thinking, so use adaptive thinking at low effort instead. Newer models
/// follow Anthropic's model list (`discovery`).
pub fn normalize_disabled_thinking(body: &mut Value, model: &str) {
    if body["thinking"]["type"] != "disabled" {
        return;
    }
    let model = model.to_ascii_lowercase();
    if model.contains("sonnet-5-5") {
        body["thinking"] = json!({ "type": "between_tools" });
        // between_tools only accepts low, medium and high effort.
        if matches!(body["output_config"]["effort"].as_str(), Some("xhigh" | "max")) {
            body["output_config"]["effort"] = "high".into();
        }
    } else if model.contains("opus-5-5")
        || model.contains("fable-5")
        || model.contains("mythos-5")
        || model.contains("mythos-preview")
        || crate::discovery::thinking_always_on(&model)
    {
        body["thinking"] = json!({ "type": "adaptive" });
        body["output_config"]["effort"] = "low".into();
    }
}

pub fn build_request(req: &Request, model: &str) -> Value {
    let mut out = json!({ "model": model });
    let o = out.as_object_mut().unwrap();

    let max_tokens = req.max_tokens.unwrap_or_else(|| default_max_tokens(model));
    if let Some(r) = &req.reasoning {
        let effort_lower = r.effort_level().map(|e| e.to_ascii_lowercase());
        if r.disabled || effort_lower.as_deref() == Some("none") {
            o.insert("thinking".into(), json!({ "type": "disabled" }));
        } else if uses_budget_thinking(model) {
            if let Some(b) = r.budget_tokens() {
                // The request pipeline validates incompatible limits before building.
                // Still keep this builder panic-free for every parsed input.
                let budget = thinking_budget(max_tokens, b).unwrap_or(1024);
                o.insert("thinking".into(), json!({ "type": "enabled", "budget_tokens": budget }));
            }
        } else {
            let effort = match effort_lower.as_deref() {
                Some("minimal") | Some("low") => "low",
                Some("medium") => "medium",
                Some("xhigh") if model.contains("4-6") => "max",
                Some("xhigh") if crate::discovery::lacks_effort(model, "xhigh") => {
                    if crate::discovery::lacks_effort(model, "max") { "high" } else { "max" }
                }
                Some("xhigh") => "xhigh",
                Some("max") if crate::discovery::lacks_effort(model, "max") => "high",
                Some("max") => "max",
                _ => "high",
            };
            o.insert("thinking".into(), json!({ "type": "adaptive" }));
            o.insert("output_config".into(), json!({ "effort": effort }));
        }
    }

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

    if !req.system.is_empty() {
        o.insert("system".into(), req.system.iter().map(|t| json!({ "type": "text", "text": t })).collect());
    }

    let mut messages: Vec<Value> = Vec::new();
    for m in super::alternating_messages(&req.messages).iter() {
        let mut blocks = Vec::new();
        let mut results = Vec::new();
        for p in &m.parts {
            match p {
                Part::Text(t) if !t.trim().is_empty() => blocks.push(json!({ "type": "text", "text": t })),
                Part::Image(i) if m.role != Role::Assistant => blocks.push(image_block(i)),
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
                            _ => None,
                        })
                        .collect();
                    let mut r = json!({ "type": "tool_result", "tool_use_id": sanitize_tool_id(id), "content": inner });
                    if *is_error {
                        r["is_error"] = true.into();
                    }
                    results.push(r);
                }
                _ => {}
            }
        }
        if results.is_empty() && blocks.is_empty() {
            continue;
        }
        let role = if m.role == Role::Assistant { "assistant" } else { "user" };
        // Filtered intermediate turns can leave adjacent messages with the same role;
        // merge them while keeping `tool_result` blocks at the front of user turns.
        if let Some(prev) = messages.last_mut().filter(|prev| prev["role"].as_str() == Some(role))
            && let Some(content) = prev["content"].as_array_mut()
        {
            let at = content.iter().take_while(|b| b["type"] == "tool_result").count();
            content.splice(at..at, results);
            content.extend(blocks);
        } else {
            // tool_result blocks must lead the user turn.
            results.extend(blocks);
            messages.push(json!({ "role": role, "content": results }));
        }
    }
    o.insert("messages".into(), messages.into());

    if !req.tools.is_empty() && req.tool_choice != ToolChoice::None {
        o.insert(
            "tools".into(),
            req.tools
                .iter()
                .map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.parameters }))
                .collect(),
        );
        let mut tc = match &req.tool_choice {
            ToolChoice::Required => json!({ "type": "any" }),
            ToolChoice::Tool(n) => json!({ "type": "tool", "name": n }),
            _ => json!({ "type": "auto" }),
        };
        // Haiku 5.5 supports forced tools with adaptive thinking (the response
        // starts with the tool call). Other thinking models still require auto.
        if tc["type"] != "auto" && ((thinking_on && !model.contains("haiku-5-5")) || rejects_forced_tool_use(model)) {
            tc = json!({ "type": "auto" });
        }
        if req.parallel_tool_calls == Some(false) {
            tc["disable_parallel_tool_use"] = true.into();
        }
        o.insert("tool_choice".into(), tc);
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

#[derive(Default)]
pub struct Parser {
    started: bool,
    pending_sig: Option<(usize, String)>,
    tool_blocks: HashSet<usize>,
}

impl Parser {
    fn flush_sig(&mut self, out: &mut Vec<Event>) {
        if let Some((_, sig)) = self.pending_sig.take()
            && !sig.is_empty()
        {
            out.push(Event::ReasoningSig(Sig::Claude(sig)));
        }
    }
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
    fn feed_value(&mut self, ev: &SseEvent, v: Option<&Value>, out: &mut Vec<Event>) {
        let Some(v) = v else { return };
        let kind = v["type"].as_str().or(ev.event.as_deref()).unwrap_or_default();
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
                self.flush_sig(out);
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
                        self.tool_blocks.insert(key);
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
                    Some("text_delta") => {
                        if let Some(t) = d["text"].as_str().filter(|t| !t.is_empty()) {
                            out.push(Event::Text(t.to_string()));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(t) = d["thinking"].as_str().filter(|t| !t.is_empty()) {
                            out.push(Event::Reasoning(t.to_string()));
                        }
                    }
                    Some("signature_delta") => {
                        if let Some(s) = d["signature"].as_str().filter(|s| !s.is_empty()) {
                            if self.pending_sig.as_ref().is_some_and(|(k, _)| *k != key) {
                                self.flush_sig(out);
                            }
                            // Match Anthropic's MessageStream: later signature_delta replaces rather than appends.
                            self.pending_sig = Some((key, s.to_string()));
                        }
                    }
                    Some("input_json_delta") => {
                        let p = d["partial_json"].as_str().unwrap_or_default();
                        if !p.is_empty() {
                            out.push(Event::ToolArgs { key, delta: p.to_string() });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let key = v["index"].as_u64().unwrap_or(0) as usize;
                if self.pending_sig.as_ref().is_some_and(|(k, _)| *k == key) {
                    self.flush_sig(out);
                }
                if self.tool_blocks.remove(&key) {
                    out.push(Event::ToolEnd { key });
                }
            }
            "message_delta" => {
                self.flush_sig(out);
                if let Some(r) = v["delta"]["stop_reason"].as_str() {
                    out.push(Event::Finish(finish_of(r)));
                }
                if v["usage"].is_object() {
                    out.push(Event::Usage(usage_of(&v["usage"])));
                }
            }
            "message_stop" => self.flush_sig(out),
            "error" => {
                let e = &v["error"];
                out.push(Event::Error {
                    status: status_of_error(e["type"].as_str().unwrap_or_default()),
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
                out.push(Event::ToolArgs { key: i, delta: args_string(&b["input"]) });
                out.push(Event::ToolEnd { key: i });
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

struct QueuedTool {
    key: usize,
    id: String,
    name: String,
    args: String,
    ended: bool,
}

pub struct Renderer {
    id: String,
    model: String,
    started: bool,
    block: Block,
    tool_args: String,
    queued_tools: Vec<QueuedTool>,
    index: usize,
    usage: Usage,
    finish: Option<Finish>,
    any_tool: bool,
    errored: bool,
}

impl Renderer {
    pub fn new(model: &str) -> Self {
        Self {
            id: new_id("msg_"),
            model: model.to_string(),
            started: false,
            block: Block::None,
            tool_args: String::new(),
            queued_tools: Vec::new(),
            index: 0,
            usage: Usage::default(),
            finish: None,
            any_tool: false,
            errored: false,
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

    fn emit_queued_tool(&mut self, q: QueuedTool, out: &mut Vec<Frame>) {
        out.push(Frame::named(
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": self.index,
                "content_block": { "type": "tool_use", "id": sanitize_tool_id(&q.id), "name": q.name, "input": {} }
            })
            .to_string(),
        ));
        if !q.args.is_empty() {
            self.delta(json!({ "type": "input_json_delta", "partial_json": q.args }), out);
        }
        out.push(Frame::named(
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": self.index }).to_string(),
        ));
        self.index += 1;
    }

    fn close_active(&mut self, out: &mut Vec<Frame>) {
        if self.block != Block::None {
            out.push(Frame::named(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": self.index }).to_string(),
            ));
            self.index += 1;
            self.block = Block::None;
            self.tool_args.clear();
        }
    }

    fn promote_queued(&mut self, out: &mut Vec<Frame>) {
        while !self.queued_tools.is_empty() {
            let next = self.queued_tools.remove(0);
            if next.ended {
                self.emit_queued_tool(next, out);
            } else {
                out.push(Frame::named(
                    "content_block_start",
                    json!({
                        "type": "content_block_start",
                        "index": self.index,
                        "content_block": { "type": "tool_use", "id": sanitize_tool_id(&next.id), "name": next.name, "input": {} }
                    })
                    .to_string(),
                ));
                if !next.args.is_empty() {
                    self.delta(json!({ "type": "input_json_delta", "partial_json": next.args }), out);
                }
                self.block = Block::Tool(next.key);
                self.tool_args = next.args;
                break;
            }
        }
    }

    fn close(&mut self, out: &mut Vec<Frame>) {
        self.close_active(out);
        for q in std::mem::take(&mut self.queued_tools) {
            self.emit_queued_tool(q, out);
        }
    }

    fn open(&mut self, block: Block, content: Value, out: &mut Vec<Frame>) {
        self.close(out);
        out.push(Frame::named(
            "content_block_start",
            json!({ "type": "content_block_start", "index": self.index, "content_block": content }).to_string(),
        ));
        self.block = block;
    }

    fn delta(&self, d: Value, out: &mut Vec<Frame>) {
        out.push(Frame::named(
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": self.index, "delta": d }).to_string(),
        ));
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
        self.ensure_started(out);
        match ev {
            Event::Text(t) => {
                if self.block != Block::Text {
                    self.open(Block::Text, json!({ "type": "text", "text": "" }), out);
                }
                self.delta(json!({ "type": "text_delta", "text": t }), out);
            }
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
                if matches!(self.block, Block::Tool(_))
                    && (!self.queued_tools.is_empty() || !is_complete_json(&self.tool_args))
                {
                    self.queued_tools.push(QueuedTool {
                        key: *key,
                        id: id.clone(),
                        name: name.clone(),
                        args: String::new(),
                        ended: false,
                    });
                } else {
                    self.open(
                        Block::Tool(*key),
                        json!({ "type": "tool_use", "id": sanitize_tool_id(id), "name": name, "input": {} }),
                        out,
                    );
                }
            }
            Event::ToolArgs { key, delta } => {
                if self.block == Block::Tool(*key) {
                    self.tool_args.push_str(delta);
                    self.delta(json!({ "type": "input_json_delta", "partial_json": delta }), out);
                } else if let Some(pos) = self.queued_tools.iter().rposition(|q| q.key == *key) {
                    self.queued_tools[pos].args.push_str(delta);
                    // Arguments for a later call mean the earlier calls are finished when
                    // they have none (no-argument calls) or complete ones: close them and
                    // stream this call. A partial earlier call stays open so its JSON is
                    // never split; this call then waits in the queue.
                    if args_settled(&self.tool_args) && self.queued_tools[..pos].iter().all(|q| args_settled(&q.args)) {
                        self.close_active(out);
                        let finished: Vec<_> = self.queued_tools.drain(..pos).collect();
                        for q in finished {
                            self.emit_queued_tool(q, out);
                        }
                        self.promote_queued(out);
                    }
                }
            }
            Event::ToolEnd { key } => {
                if self.block == Block::Tool(*key) {
                    self.close_active(out);
                    self.promote_queued(out);
                } else if let Some(q) = self.queued_tools.iter_mut().rev().find(|q| q.key == *key) {
                    q.ended = true;
                }
            }
            Event::Image { mime, data } => {
                // Assistant turns can't carry image blocks; inline it as a markdown data URL.
                if self.block != Block::Text {
                    self.open(Block::Text, json!({ "type": "text", "text": "" }), out);
                }
                self.delta(
                    json!({ "type": "text_delta", "text": format!("![image](data:{mime};base64,{data})") }),
                    out,
                );
            }
            Event::Finish(f) => self.finish = Some(*f),
            Event::Error { status, message } => {
                self.queued_tools.clear();
                self.errored = true;
                out.push(Frame::named("error", super::error_body(Format::Claude, *status, message).to_string()));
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
    let mut content = Vec::new();
    for p in &agg.parts {
        match p {
            Part::Text(t) => content.push(json!({ "type": "text", "text": t })),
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
