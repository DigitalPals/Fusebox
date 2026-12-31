//! Devin (Windsurf / Codeium): `GetChatMessage` over Connect-RPC with
//! hand-rolled protobuf. The IR is turned into a list of prompts, and the
//! streamed frames back into IR events.

use std::collections::HashMap;
use std::io::Read;
use std::pin::Pin;
use std::sync::LazyLock;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use bytes::{Buf, BytesMut};
use futures::{Stream, StreamExt};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::accounts::{Credential, OAuth};
use crate::device::Signed;
use crate::ir::{Event, Finish, Image, Part, Request, Role, Sig, Usage};
use crate::state::App;
use crate::upstream::{Prepared, Target};

pub const SERVER: &str = "https://server.codeium.com";
const CHAT_PATH: &str = "/exa.api_server_pb.ApiServerService/GetChatMessage";
const APP_BASE: &str = "https://app.devin.ai";
const API_BASE: &str = "https://api.devin.ai";
const CLIENT_NAME: &str = "chisel";
pub(crate) const CLIENT_VERSION: &str = "3000.11.234";
const FINGERPRINT_LEN: usize = 732;
const DEFAULT_MAX_TOKENS: u64 = 64_000;
const MAX_TOKENS: u64 = 128_000;
const TOKEN_PREFIX: &str = "devin-session-token$";

/// Thinking levels each Devin model accepts (model UID = `<model>-<level>`,
/// or `<stem>-<level>-lightning` for `-lightning` tiers).
const LEVELS: &[(&str, &[&str])] = &[
    ("claude-fable-5-2", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-opus-5-6", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-opus-5-5", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-fable-5-1", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-sonnet-5-6", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-sonnet-5-5", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-haiku-5-5", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-sonnet-5", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-opus-5", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-5-fable", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-opus-4-8", &["low", "medium", "high", "xhigh", "max"]),
    ("claude-opus-4-7", &["low", "medium", "high", "xhigh", "max"]),
    ("gpt-6-3-astra", &["low", "medium", "high", "xhigh", "max"]),
    ("gpt-6-2-astra", &["low", "medium", "high", "xhigh", "max"]),
    ("gpt-6-astra", &["low", "medium", "high", "xhigh", "max"]),
    ("gpt-6-2-sol", &["low", "medium", "high", "xhigh", "max"]),
    ("gpt-6-1-sol", &["low", "medium", "high", "xhigh", "max"]),
    ("gpt-6-1-terra", &["low", "medium", "high", "xhigh", "max"]),
    ("gpt-6-sol", &["none", "low", "medium", "high", "xhigh", "max"]),
    ("gpt-6-luna", &["none", "low", "medium", "high", "xhigh", "max"]),
    ("gpt-5-6-sol", &["none", "low", "medium", "high", "xhigh", "max"]),
    ("gpt-5-6-terra", &["none", "low", "medium", "high", "xhigh", "max"]),
    ("gpt-5-6-luna", &["none", "low", "medium", "high", "xhigh", "max"]),
    ("gpt-5-5", &["none", "low", "medium", "high", "xhigh"]),
    ("gpt-5-4", &["none", "low", "medium", "high", "xhigh"]),
    ("gpt-5-4-mini", &["low", "medium", "high", "xhigh"]),
    ("gpt-5-3-codex", &["low", "medium", "high", "xhigh"]),
    ("gemini-helium", &["minimal", "low", "medium", "high", "xhigh"]),
    ("gemini-4-neon", &["low", "medium", "high", "xhigh"]),
    ("gemini-4-hydrogen", &["low", "medium", "high", "xhigh"]),
    ("gemini-4-carbon", &["low", "medium", "high"]),
    ("gemini-4-argon", &["low", "medium", "high"]),
    ("gemini-3-8-flash", &["low", "medium", "high"]),
    ("gemini-3-7-flash", &["low", "medium", "high"]),
    ("gemini-3-6-flash", &["minimal", "low", "medium", "high"]),
    ("gemini-3-5-flash", &["minimal", "low", "medium", "high"]),
    ("grok-4-7", &["low", "medium", "high", "xhigh"]),
    ("grok-4-6", &["low", "medium", "high", "xhigh"]),
    ("grok-4-5", &["low", "medium", "high"]),
    ("kimi-k3-1-pro", &["low", "medium", "high", "max"]),
    ("kimi-k3", &["low", "high", "max"]),
    ("glm-5-3", &["low", "high", "max"]),
    ("glm-5-3-flash", &["low", "high", "max"]),
    ("deepseek-v4-pro", &["high", "max"]),
    ("deepseek-v4-flash", &["high", "max"]),
    ("deepseek-v4-1-flash-1214", &["none", "low", "high", "max"]),
    ("deepseek-v4-1-flash-1017", &["none", "low", "high", "max"]),
    ("swe-2-1", &["low", "medium", "high", "xhigh", "max"]),
    ("swe-2-1-lightning", &["low", "medium", "high", "xhigh", "max"]),
    ("swe-2", &["medium", "high", "max"]),
    ("swe-2-lightning", &["medium", "high", "max"]),
    ("swe-2-flash", &["medium", "high", "max"]),
    ("swe-2-flash-lightning", &["medium", "high", "max"]),
    ("inkling", &["none", "low", "medium", "high", "xhigh", "max"]),
    ("nemotron-3-5-super", &["none", "medium", "high"]),
    ("nemotron-3-5-lightning", &["none", "high"]),
    ("nemotron-3-ultra", &["none", "medium", "high"]),
    ("muse-wonder-1-0", &["minimal", "low", "medium", "high", "xhigh", "max"]),
    ("ergo-1-0", &["low", "medium", "high", "xhigh", "max"]),
];

const ORDER: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];

/// Models Devin also serves in fast mode, as `<model>-<level>-fast` UIDs.
const FAST: &[&str] = &["claude-opus-5-5", "claude-opus-5"];

fn has_effort_suffix(m: &str) -> bool {
    [
        "-none",
        "-minimal",
        "-low",
        "-medium",
        "-high",
        "-xhigh",
        "-max",
        "-fast",
        "-slow",
        "-priority",
        "-thinking",
        "-thinking-1m",
        "-max-1m",
        "-none-1m",
        "-minimal-lightning",
        "-low-lightning",
        "-medium-lightning",
        "-high-lightning",
        "-xhigh-lightning",
        "-max-lightning",
        "-none-lightning",
        "_low",
        "_medium",
        "_high",
        "_xhigh",
        "_max",
        "_minimal",
        "_none",
        "_thinking",
    ]
    .iter()
    .any(|s| m.ends_with(s))
}

fn clamp(requested: Option<&str>, allowed: &[&str], default: &str) -> String {
    let Some(req) = requested else { return default.into() };
    if let Some(a) = allowed.iter().find(|a| a.eq_ignore_ascii_case(req)) {
        return a.to_string();
    }
    let Some(ri) = ORDER.iter().position(|o| o.eq_ignore_ascii_case(req)) else { return default.into() };
    allowed
        .iter()
        .filter_map(|a| ORDER.iter().position(|o| o == a).map(|i| (a, i)))
        .min_by_key(|(_, i)| (ri.abs_diff(*i), usize::MAX - i))
        .map(|(a, _)| a.to_string())
        .unwrap_or_else(|| default.into())
}

fn default_effort(model: &str, levels: &[&str]) -> String {
    let has = |l: &str| levels.contains(&l);
    if model.contains("swe-2") {
        return "high".into();
    }
    if has("none") && has("low") && model.starts_with("gpt-5") {
        return "low".into();
    }
    if has("high") && ["gemini", "grok", "glm", "deepseek", "kimi", "nemotron"].iter().any(|k| model.contains(k)) {
        return "high".into();
    }
    for l in ["medium", "high", "low"] {
        if has(l) {
            return l.into();
        }
    }
    levels.first().copied().unwrap_or("medium").into()
}

/// Maps a public model name plus requested effort to Devin's model UID.
pub fn model_uid(model: &str, effort: Option<&str>) -> String {
    let trimmed = model.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("model_") {
        return trimmed.to_string();
    }
    let base = lower.replace('.', "-");
    if has_effort_suffix(&base) {
        return base;
    }
    let effort_owned = effort.map(|e| e.trim().to_ascii_lowercase()).filter(|e| !e.is_empty());
    let effort = effort_owned.as_deref().map(|e| match e {
        "off" | "disabled" => "none",
        "auto" | "adaptive" => "high",
        other => other,
    });
    let thinking = effort.is_some_and(|e| e != "none");
    match base.as_str() {
        "claude-haiku-4-5" => return "MODEL_PRIVATE_11".into(),
        "gpt-4-1" => return "MODEL_CHAT_GPT_4_1_2025_04_14".into(),
        b if b.contains("sonnet-4-5") => return if thinking { "MODEL_PRIVATE_3" } else { "MODEL_PRIVATE_2" }.into(),
        "claude-opus-4-6" | "claude-sonnet-4-6" => {
            return if thinking { format!("{base}-thinking") } else { base };
        }
        "claude-opus-4-6-1m" => {
            return if thinking { "claude-opus-4-6-thinking-1m" } else { "claude-opus-4-6-1m" }.into();
        }
        "claude-sonnet-4-6-1m" => {
            return if thinking { "claude-sonnet-4-6-thinking-1m" } else { "claude-sonnet-4-6-1m" }.into();
        }
        "glm-5-2" => {
            return match effort {
                Some("none") => "glm-5-2-none",
                Some("max") => "glm-5-2-max",
                _ => "glm-5-2",
            }
            .into();
        }
        "glm-5-2-1m" => {
            return match effort {
                Some("none") => "glm-5-2-none-1m",
                Some("max") => "glm-5-2-max-1m",
                _ => "glm-5-2-1m",
            }
            .into();
        }
        "swe-1-7" => return if effort == Some("medium") { "swe-1-7-medium" } else { "swe-1-7" }.into(),
        "swe-1-6" => {
            return match effort {
                Some("fast") => "swe-1-6-fast",
                Some("slow") => "swe-1-6-slow",
                _ => "swe-1-6",
            }
            .into();
        }
        _ => {}
    }
    let base = if base == "gemini-3-flash" { "gemini-3-8-flash".to_string() } else { base };
    match LEVELS.iter().find(|(m, _)| *m == base) {
        Some((_, levels)) => {
            let lightning_stem = base.strip_suffix("-lightning");
            let def = default_effort(lightning_stem.unwrap_or(&base), levels);
            // `(high-fast)` picks the fast UID at that level, and `(fast)` at the default
            // level, where the model has fast UIDs. `Some(None)` is the default level.
            let fast = effort.filter(|_| FAST.contains(&base.as_str())).and_then(|e| match e {
                "fast" => Some(None),
                e => e.strip_suffix("-fast").filter(|l| *l == "none" || ORDER.contains(l)).map(Some),
            });
            let effort = fast.unwrap_or(effort);
            let level =
                if effort == Some("none") && !levels.contains(&"none") { def } else { clamp(effort, levels, &def) };
            if let Some(stem) = lightning_stem {
                format!("{stem}-{level}-lightning")
            } else {
                format!("{base}-{level}{}", if fast.is_some() { "-fast" } else { "" })
            }
        }
        None => base,
    }
}

// ------------------------------------------------------------------- protobuf

fn varint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn tag(buf: &mut Vec<u8>, field: u32, wire: u8) {
    varint(buf, ((field as u64) << 3) | wire as u64);
}

fn put_bytes(buf: &mut Vec<u8>, field: u32, b: &[u8]) {
    tag(buf, field, 2);
    varint(buf, b.len() as u64);
    buf.extend_from_slice(b);
}

fn put_str(buf: &mut Vec<u8>, field: u32, s: &str) {
    put_bytes(buf, field, s.as_bytes());
}

fn put_uint(buf: &mut Vec<u8>, field: u32, v: u64) {
    tag(buf, field, 0);
    varint(buf, v);
}

fn put_f64(buf: &mut Vec<u8>, field: u32, v: f64) {
    tag(buf, field, 1);
    buf.extend_from_slice(&v.to_bits().to_le_bytes());
}

fn read_varint(b: &[u8], pos: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*pos)?;
        *pos += 1;
        v |= ((byte & 0x7f) as u64) << shift;
        if byte < 0x80 {
            return Some(v);
        }
    }
    None
}

enum Field<'a> {
    Int(u64),
    Bytes(&'a [u8]),
    Fixed32(f32),
    Fixed64,
}

/// Iterates the top-level fields of a protobuf message.
fn fields(b: &[u8]) -> Vec<(u32, Field<'_>)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < b.len() {
        let Some(key) = read_varint(b, &mut pos) else { break };
        let (num, wire) = ((key >> 3) as u32, (key & 7) as u8);
        match wire {
            0 => match read_varint(b, &mut pos) {
                Some(v) => out.push((num, Field::Int(v))),
                None => break,
            },
            1 => {
                let Some(chunk) = b.get(pos..pos + 8) else { break };
                let _ = chunk;
                out.push((num, Field::Fixed64));
                pos += 8;
            }
            2 => {
                let Some(len) = read_varint(b, &mut pos) else { break };
                let Some(chunk) = b[pos..].get(..len as usize) else { break };
                out.push((num, Field::Bytes(chunk)));
                pos += len as usize;
            }
            5 => {
                let Some(chunk) = b.get(pos..pos + 4) else { break };
                out.push((num, Field::Fixed32(f32::from_le_bytes(chunk.try_into().unwrap()))));
                pos += 4;
            }
            _ => break,
        }
    }
    out
}

fn fingerprint(seed: &str) -> String {
    let mut out = String::new();
    let mut i = 0;
    while out.len() < FINGERPRINT_LEN {
        out.push_str(&hex::encode(Sha256::digest(format!("{seed}-{i}").as_bytes())));
        i += 1;
    }
    out.truncate(FINGERPRINT_LEN);
    out
}

fn os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

fn metadata(token: &str, seed: &str) -> Vec<u8> {
    let mut m = Vec::new();
    put_str(&mut m, 1, "devin-cli");
    let version = crate::clients::version(crate::clients::DEVIN);
    put_str(&mut m, 2, &version);
    put_str(&mut m, 3, token);
    put_str(&mut m, 4, "en");
    put_str(&mut m, 5, os_name());
    put_str(&mut m, 7, &version);
    put_str(&mut m, 12, CLIENT_NAME);
    put_str(&mut m, 28, CLIENT_NAME);
    put_str(&mut m, 31, &fingerprint(seed));
    m
}

/// Lines of other agents' system prompts Devin's backend refuses.
fn sanitize_system(prompt: &str) -> String {
    prompt
        .replace("\r\n", "\n")
        .lines()
        .filter(|l| {
            let t = l.trim();
            !(t.starts_with("You are Claude Code")
                || t.starts_with("x-anthropic-billing-header")
                || t.contains("authorized security testing")
                || t.contains("destructive techniques, DoS attacks")
                || t.contains("Claude Code is available as a CLI")
                || t.contains("Fast mode for Claude Code"))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn split_sig(s: &str) -> (Vec<u8>, String) {
    match s.split_once(':') {
        Some((kind, sig)) if ["anthropic", "openai", "gemini", "sealed"].contains(&kind) => {
            (sig.as_bytes().to_vec(), kind.to_string())
        }
        _ => (s.as_bytes().to_vec(), "sealed".into()),
    }
}

/// IR -> an intermediate JSON description; `prepare` encodes it with the account's token.
pub fn build_request(req: &Request, model: &str) -> Value {
    let effort = req.reasoning.as_ref().and_then(|r| r.effort_level());
    let mut prompts: Vec<Value> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for m in crate::formats::alternating_messages(&req.messages).iter() {
        match m.role {
            Role::User | Role::System | Role::Developer => {
                let mut text = Vec::new();
                let mut images = Vec::new();
                for p in &m.parts {
                    match p {
                        Part::Text(t) => text.push(t.clone()),
                        Part::Image(Image::Base64 { mime, data }) => images.push(json!([data, mime])),
                        Part::Image(Image::Url(u)) => text.push(format!("[image: {u}]")),
                        Part::Document(doc) => {
                            if let Some(plain) = doc.decode_plain_text() {
                                text.push(plain);
                            } else {
                                text.push(format!("[document: {}]", doc.safe_label()));
                            }
                        }
                        Part::ToolResult { id, content, .. } => {
                            let mut body = crate::ir::parts_text(content);
                            for doc in content.iter().filter_map(|c| match c {
                                Part::Document(doc) => Some(
                                    doc.decode_plain_text()
                                        .unwrap_or_else(|| format!("[document: {}]", doc.safe_label())),
                                ),
                                _ => None,
                            }) {
                                if !body.is_empty() {
                                    body.push('\n');
                                }
                                body.push_str(&doc);
                            }
                            let imgs: Vec<Value> = content
                                .iter()
                                .filter_map(|c| match c {
                                    Part::Image(Image::Base64 { mime, data }) => Some(json!([data, mime])),
                                    _ => None,
                                })
                                .collect();
                            if let Some(i) = pending.iter().position(|p| p == id) {
                                pending.remove(i);
                                prompts
                                    .push(json!({ "source": 4, "content": body, "tool_call_id": id, "images": imgs }));
                            } else {
                                // A result without its call would be rejected; keep it as user text.
                                prompts.push(json!({ "source": 1, "content": format!("Tool result ({id}):\n{body}"), "images": imgs }));
                            }
                        }
                        _ => {}
                    }
                }
                if !text.is_empty() || !images.is_empty() {
                    prompts.push(json!({ "source": 1, "content": text.join("\n"), "images": images }));
                }
            }
            Role::Assistant => {
                let mut content = String::new();
                let mut thinking = String::new();
                let mut sig = None;
                let mut calls = Vec::new();
                let has_commentary = m.parts.iter().any(|p| matches!(p, Part::Commentary(_)));
                for p in &m.parts {
                    match p {
                        Part::Text(t) | Part::Commentary(t) if has_commentary => {
                            crate::formats::push_separated(&mut content, t);
                        }
                        Part::Text(t) => content.push_str(t),
                        Part::Reasoning { text, sig: s } => {
                            thinking.push_str(text);
                            if let Some(Sig::Devin(d)) = s {
                                sig = Some(d.clone());
                            }
                        }
                        Part::ToolCall { id, name, args, .. } => {
                            pending.push(id.clone());
                            calls.push(json!([id, name, if args.is_empty() { "{}" } else { args }]));
                        }
                        _ => {}
                    }
                }
                prompts.push(
                    json!({ "source": 2, "content": content, "thinking": thinking, "sig": sig, "tool_calls": calls }),
                );
            }
        }
    }
    let tools: Vec<Value> =
        req.restricted_tools().iter().map(|t| json!([t.name, t.description, t.parameters.to_string()])).collect();
    json!({
        "model_uid": model_uid(model, effort.as_deref()),
        "system": sanitize_system(&req.system.join("\n\n")),
        "prompts": prompts,
        "tools": tools,
        "temperature": req.temperature,
        "max_tokens": req.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS).min(MAX_TOKENS),
    })
}

// Retried attempts need a fresh generation id but keep the same turn on
// each account, even across a model group's fallbacks.
#[derive(Default)]
pub(crate) struct RequestTurns(HashMap<String, (Uuid, u64)>);

impl RequestTurns {
    fn get(&mut self, account: &str, session: Option<&str>, cache: Option<&str>) -> (Uuid, u64) {
        *self.0.entry(account.to_owned()).or_insert_with(|| session_turn(account, session, cache))
    }
}

type TurnMap = HashMap<Uuid, (u64, Instant)>;
static TURNS: LazyLock<Mutex<TurnMap>> = LazyLock::new(Mutex::default);

/// The full history still travels in field 3. Devin uses the cascade as a
/// prompt cache key and numbers requests within it, starting at zero.
fn session_turn(account: &str, provider_session: Option<&str>, cache_key: Option<&str>) -> (Uuid, u64) {
    let Some(key) = provider_session.into_iter().chain(cache_key).map(str::trim).find(|s| !s.is_empty()) else {
        return (Uuid::new_v4(), 0);
    };
    // UUIDv5 over the account and conversation, so the counter is account-scoped too.
    let mut hash = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    hash.update(Uuid::NAMESPACE_OID.as_bytes());
    hash.update(account.as_bytes());
    hash.update(&[0]);
    hash.update(key.as_bytes());
    let id = uuid::Builder::from_sha1_bytes(hash.finish().as_ref()[..16].try_into().unwrap()).into_uuid();

    const MAX_SESSIONS: usize = 5_000;
    if crate::upstream::is_inspecting() {
        return (id, 0);
    }
    let mut turns = TURNS.lock();
    let now = Instant::now();
    if let Some((turn, last)) = turns.get_mut(&id) {
        *last = now;
        *turn += 1;
        return (id, *turn);
    }
    if turns.len() >= MAX_SESSIONS
        && let Some(&oldest) = turns.iter().min_by_key(|(_, (_, last))| *last).map(|(key, _)| key)
    {
        turns.remove(&oldest);
    }
    turns.insert(id, (0, now));
    (id, 0)
}

fn encode(spec: &Value, token: &str, seed: &str, (session, turn): (Uuid, u64)) -> Vec<u8> {
    let mut r = Vec::new();
    put_bytes(&mut r, 1, &metadata(token, seed));
    if let Some(sys) = spec["system"].as_str().filter(|s| !s.is_empty()) {
        put_str(&mut r, 2, sys);
    }
    let prompts = spec["prompts"].as_array().cloned().unwrap_or_default();
    for (index, p) in prompts.iter().enumerate() {
        let mut b = Vec::new();
        put_str(&mut b, 1, &Uuid::new_v4().to_string());
        put_uint(&mut b, 2, p["source"].as_u64().unwrap_or(1));
        put_str(&mut b, 3, p["content"].as_str().unwrap_or_default());
        for c in p["tool_calls"].as_array().into_iter().flatten() {
            let mut tc = Vec::new();
            for (i, f) in [1u32, 2, 3].iter().enumerate() {
                if let Some(s) = c[i].as_str().filter(|s| !s.is_empty()) {
                    put_str(&mut tc, *f, s);
                }
            }
            put_bytes(&mut b, 6, &tc);
        }
        if let Some(id) = p["tool_call_id"].as_str() {
            put_str(&mut b, 7, id);
        }
        // 3000.11.92 marks the current user turn, not earlier history or tool results.
        if index + 1 == prompts.len() && p["source"] == 1 {
            put_bytes(&mut b, 8, &[0x08, 0x01]);
        }
        for img in p["images"].as_array().into_iter().flatten() {
            let mut ib = Vec::new();
            put_str(&mut ib, 1, img[0].as_str().unwrap_or_default());
            put_str(&mut ib, 2, img[1].as_str().unwrap_or("image/png"));
            put_bytes(&mut b, 10, &ib);
        }
        if let Some(t) = p["thinking"].as_str().filter(|t| !t.is_empty()) {
            put_str(&mut b, 11, t);
        }
        if let Some(s) = p["sig"].as_str() {
            let (bytes, kind) = split_sig(s);
            put_bytes(&mut b, 12, &bytes);
            put_str(&mut b, 18, &kind);
        }
        put_bytes(&mut r, 3, &b);
    }
    put_uint(&mut r, 7, 5);
    let mut cfg = Vec::new();
    put_uint(&mut cfg, 1, 1);
    put_uint(&mut cfg, 2, spec["max_tokens"].as_u64().unwrap_or(DEFAULT_MAX_TOKENS).min(MAX_TOKENS));
    put_uint(&mut cfg, 3, 400);
    put_f64(&mut cfg, 5, spec["temperature"].as_f64().unwrap_or(1.0));
    put_uint(&mut cfg, 7, 40);
    put_f64(&mut cfg, 8, 0.95f32 as f64);
    put_bytes(&mut r, 8, &cfg);
    for t in spec["tools"].as_array().into_iter().flatten() {
        let mut tb = Vec::new();
        put_str(&mut tb, 1, t[0].as_str().unwrap_or_default());
        if let Some(d) = t[1].as_str().filter(|d| !d.is_empty()) {
            put_str(&mut tb, 2, d);
        }
        put_str(&mut tb, 3, t[2].as_str().unwrap_or("{}"));
        put_bytes(&mut r, 10, &tb);
    }
    let session = session.to_string();
    let mut s = Vec::new();
    put_str(&mut s, 1, &session);
    if turn != 0 {
        put_uint(&mut s, 2, turn);
    }
    put_uint(&mut s, 3, 4);
    if prompts.last().is_some_and(|p| p["source"] == 1)
        && (turn == 0 || prompts.len() < 2 || prompts[prompts.len() - 2]["source"] != 1)
    {
        put_uint(&mut s, 4, 14);
    }
    put_bytes(&mut r, 15, &s);
    put_str(&mut r, 16, &session);
    put_uint(&mut r, 20, 1);
    put_str(&mut r, 21, spec["model_uid"].as_str().unwrap_or("swe-2-high"));
    put_str(&mut r, 22, &Uuid::new_v4().to_string());
    r
}

fn frame(flag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 5);
    out.push(flag);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn sentry_trace() -> String {
    let b: [u8; 24] = rand::random();
    format!("{}-{}-1", hex::encode(&b[..16]), hex::encode(&b[16..]))
}

pub(crate) fn prepare(t: &Target, body: Value, turns: &mut RequestTurns) -> Prepared {
    let (token, base, seed) = match &*t.acct.cred.read() {
        Credential::OAuth(o) => (
            o.access_token.clone(),
            o.base_url.clone(),
            o.field("device_seed").map(String::from).unwrap_or_else(|| t.acct.device_id.clone()),
        ),
        Credential::ApiKey { key, base_url } => (key.clone(), base_url.clone(), t.acct.device_id.clone()),
    };
    let base = base.filter(|b| !b.trim().is_empty()).unwrap_or_else(|| SERVER.into());
    let session = turns.get(&t.acct.id, t.provider_session, t.cache_key);
    let raw = frame(0, &encode(&body, &token, &seed, session));
    Prepared {
        url: format!("{}{CHAT_PATH}", base.trim_end_matches('/')),
        headers: vec![
            ("authorization".into(), format!("Basic {token}-{token}")),
            ("content-type".into(), "application/connect+proto".into()),
            ("connect-protocol-version".into(), "1".into()),
            ("accept".into(), "*/*".into()),
            ("sentry-trace".into(), sentry_trace()),
        ],
        body,
        raw: Some(raw),
        tool_restore: None,
    }
}

// --------------------------------------------------------------------- stream

/// Devin's MCP tool configuration and content-policy 403 rejections are caused by
/// the request payload rather than credential permissions.
pub(crate) fn is_request_permission_denied(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() || !lower.contains("permission_denied") {
        return false;
    }
    lower.contains("blocked by our content policy")
        || lower.contains("unable to process request due to an mcp configuration issue")
}

/// Connect end-of-stream trailer: `{"error": {"code": "...", "message": "..."}}`.
pub fn trailer_error(payload: &[u8]) -> Option<(u16, String)> {
    let v: Value = serde_json::from_slice(payload).ok()?;
    let e = v.get("error")?;
    let code = e["code"].as_str().unwrap_or_default().to_ascii_lowercase();
    let msg = e["message"].as_str().unwrap_or("upstream error").to_string();
    let lower = msg.to_ascii_lowercase();
    let status = match code.as_str() {
        "invalid_argument" if !lower.contains("internal error") => 400,
        "unauthenticated" => 401,
        "permission_denied" if lower.contains("high demand") => 429,
        "permission_denied" => 403,
        "resource_exhausted" => 429,
        "failed_precondition" if lower.contains("quota") || lower.contains("credit") => 429,
        "unavailable" => 503,
        "deadline_exceeded" => 504,
        "not_found" => 404,
        _ => 502,
    };
    let msg = if status == 403
        && code == "permission_denied"
        && !lower.contains("permission_denied")
        && (lower.contains("blocked by our content policy")
            || lower.contains("unable to process request due to an mcp configuration issue"))
    {
        format!("permission_denied: {msg}")
    } else {
        msg
    };
    Some((status, msg))
}

/// Only an incomplete final code point (at most three bytes) crosses frames.
#[derive(Default)]
struct Utf8Tail(Vec<u8>);

impl Utf8Tail {
    fn feed(&mut self, bytes: &[u8], out: &mut String) {
        let mut joined = std::mem::take(&mut self.0);
        let mut rest = if joined.is_empty() {
            bytes
        } else {
            joined.extend_from_slice(bytes);
            &joined
        };
        loop {
            let e = match str::from_utf8(rest) {
                Ok(s) => {
                    out.push_str(s);
                    return;
                }
                Err(e) => e,
            };
            let (valid, invalid) = rest.split_at(e.valid_up_to());
            out.push_str(str::from_utf8(valid).unwrap());
            let Some(len) = e.error_len() else {
                self.0.extend_from_slice(invalid);
                return;
            };
            out.push(char::REPLACEMENT_CHARACTER);
            rest = &invalid[len..];
        }
    }

    fn finish(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.0)).into_owned()
    }
}

/// Field 28 is a repeated group. Each metric has a name (5) and a nested
/// fixed32 float (4.2). Other groups can contain unrelated measurements.
fn dimension_usage(group: &[u8], usage: &mut Usage) {
    let group = fields(group);
    if !group.iter().any(|(n, f)| matches!((n, f), (1, Field::Bytes(b)) if b.eq_ignore_ascii_case(b"Token Usage"))) {
        return;
    }
    for field in group {
        let (2, Field::Bytes(metric)) = field else { continue };
        let (mut name, mut value) = (None, None);
        for field in fields(metric) {
            match field {
                (5, Field::Bytes(b)) => name = Some(b),
                (4, Field::Bytes(b)) => {
                    value = fields(b).into_iter().find_map(|f| match f {
                        (2, Field::Fixed32(v)) if v.is_finite() && v >= 0.0 => Some(v as u64),
                        _ => None,
                    });
                }
                _ => {}
            }
        }
        let Some(value) = value else { continue };
        match name {
            Some(b"input_tokens") => usage.input = usage.input.max(value),
            Some(b"output_tokens") => usage.output = usage.output.max(value),
            Some(b"cached_input_tokens") => usage.cache_read = usage.cache_read.max(value),
            _ => {}
        }
    }
}

/// Recover only complete patch operations. A partial add or update must
/// never become an executable tool call just because both markers arrived.
fn valid_patch(patch: &str) -> bool {
    let mut lines = patch.lines().peekable();
    if lines.next() != Some("*** Begin Patch") || lines.next_back() != Some("*** End Patch") {
        return false;
    }
    let named = |line: &str, prefix: &str| line.strip_prefix(prefix).is_some_and(|s| !s.trim().is_empty());
    lines.next_if(|line| named(line, "*** Environment ID: "));
    if lines.peek().is_none() {
        return false;
    }
    while let Some(header) = lines.next() {
        if named(header, "*** Delete File: ") {
            continue;
        }
        if named(header, "*** Add File: ") {
            if lines.next_if(|line| line.starts_with('+')).is_none() {
                return false;
            }
            while lines.next_if(|line| line.starts_with('+')).is_some() {}
        } else if named(header, "*** Update File: ") {
            lines.next_if(|line| named(line, "*** Move to: "));
            let hunk = |line: &&str| *line == "@@" || line.starts_with("@@ ");
            loop {
                lines.next_if(hunk);
                let body = |line: &&str| line.starts_with(['+', '-', ' ']);
                if lines.next_if(body).is_none() {
                    return false;
                }
                while lines.next_if(body).is_some() {}
                if !lines.peek().is_some_and(hunk) {
                    break;
                }
            }
            lines.next_if_eq(&"*** End of File");
        } else {
            return false;
        }
    }
    true
}

struct Tool {
    id: String,
    // Field 4 can split a bare patch anywhere, including inside a code point.
    patch: Option<Vec<u8>>,
    args_tail: Utf8Tail,
}

#[derive(Default)]
struct Decoder {
    started: bool,
    saw_tokens: bool,
    text_tail: Utf8Tail,
    thought_tail: Utf8Tail,
    tools: Vec<Tool>,
    current_tool: Option<usize>,
    sig: Vec<u8>,
    sig_kind: String,
    sig_sent: bool,
    thinking: bool,
    usage: Usage,
    dimensions: Usage,
    stop: u64,
}

impl Decoder {
    fn start(&mut self, out: &mut Vec<Event>) {
        if !self.started {
            self.started = true;
            out.push(Event::Start { id: None, model: None });
        }
    }

    fn flush_patch(&mut self, out: &mut Vec<Event>) {
        let Some(key) = self.current_tool else { return };
        let Some(bytes) = self.tools[key].patch.take().filter(|b| !b.is_empty()) else { return };
        let delta = match str::from_utf8(&bytes) {
            Ok(raw) if valid_patch(raw.trim()) => json!({ "input": raw.trim() }).to_string(),
            _ => String::from_utf8_lossy(&bytes).into_owned(),
        };
        out.push(Event::ToolArgs { key, delta });
    }

    fn flush_sig(&mut self, out: &mut Vec<Event>) {
        if self.thinking && !self.sig_sent && !self.sig.is_empty() {
            let kind = if self.sig_kind.is_empty() { "sealed" } else { &self.sig_kind };
            out.push(Event::ReasoningSig(Sig::Devin(format!("{kind}:{}", String::from_utf8_lossy(&self.sig)))));
            self.sig_sent = true;
        }
        self.thinking = false;
    }

    fn message(&mut self, payload: &[u8], names: &HashMap<String, String>, out: &mut Vec<Event>) {
        let mut text = String::new();
        let mut thought = String::new();
        let mut calls = Vec::new();
        for (num, f) in fields(payload) {
            match (num, f) {
                (3, Field::Bytes(b)) => self.text_tail.feed(b, &mut text),
                (9, Field::Bytes(b)) => self.thought_tail.feed(b, &mut thought),
                (4, Field::Int(v)) if v > 0 => self.saw_tokens = true,
                (10, Field::Bytes(b)) => self.sig.extend_from_slice(b),
                (21, Field::Bytes(b)) => self.sig_kind = String::from_utf8_lossy(b).into_owned(),
                (5, Field::Int(v)) if v != 0 => self.stop = v,
                (6, Field::Bytes(b)) => {
                    let (mut id, mut name) = (String::new(), String::new());
                    let (mut args, mut invalid) = (&[][..], &[][..]);
                    for field in fields(b) {
                        match field {
                            (1, Field::Bytes(v)) => id = String::from_utf8_lossy(v).into_owned(),
                            (2, Field::Bytes(v)) => name = String::from_utf8_lossy(v).into_owned(),
                            (3, Field::Bytes(v)) => args = v,
                            (4, Field::Bytes(v)) => invalid = v,
                            _ => {}
                        }
                    }
                    if !(id.is_empty() && name.is_empty() && args.is_empty() && invalid.is_empty()) {
                        calls.push((id, name, args, invalid));
                    }
                }
                (7, Field::Bytes(b)) => {
                    let mut u = Usage::default();
                    for (n, f) in fields(b) {
                        if let Field::Int(v) = f {
                            match n {
                                2 => u.input += v,
                                3 => u.output = v,
                                4 => u.cache_write += v,
                                5 => u.cache_read = v,
                                _ => {}
                            }
                        }
                    }
                    self.usage.merge(&u);
                }
                (28, Field::Bytes(b)) => dimension_usage(b, &mut self.dimensions),
                _ => {}
            }
        }
        // Keep metadata-only frames private until there is content or a successful end.
        if !thought.is_empty() || !calls.is_empty() || !text.is_empty() {
            self.start(out);
        }
        if !thought.is_empty() {
            self.flush_patch(out);
            self.thinking = true;
            out.push(Event::Reasoning(thought));
        }
        for (id, name, args, invalid) in calls {
            self.flush_sig(out);
            let known = if id.is_empty() { self.current_tool } else { self.tools.iter().position(|t| t.id == id) };
            if known != self.current_tool {
                self.flush_patch(out);
            }
            let key = match known {
                Some(k) => k,
                None => {
                    let key = self.tools.len();
                    let id = if id.is_empty() { crate::ir::new_id("call_") } else { id };
                    let name = names.get(&name).cloned().unwrap_or(name);
                    self.tools.push(Tool {
                        id: id.clone(),
                        args_tail: Utf8Tail::default(),
                        patch: (name == "apply_patch").then(Vec::new),
                    });
                    out.push(Event::ToolStart { key, id, name });
                    key
                }
            };
            self.current_tool = Some(key);
            let delta = if !args.is_empty() {
                self.tools[key].patch = None;
                args
            } else if let Some(patch) = &mut self.tools[key].patch {
                patch.extend_from_slice(invalid);
                continue;
            } else {
                invalid
            };
            let mut decoded = String::new();
            self.tools[key].args_tail.feed(delta, &mut decoded);
            if !decoded.is_empty() {
                out.push(Event::ToolArgs { key, delta: decoded });
            }
        }
        if !text.is_empty() {
            self.flush_patch(out);
            self.flush_sig(out);
            out.push(Event::Text(text));
        }
    }

    fn end(&mut self, out: &mut Vec<Event>) {
        if self.usage.input == 0 {
            self.usage.input = self.dimensions.input;
        }
        if self.usage.output == 0 {
            self.usage.output = self.dimensions.output;
        }
        if self.usage.cache_read == 0 {
            self.usage.cache_read = self.dimensions.cache_read;
        }
        let thought = self.thought_tail.finish();
        let text = self.text_tail.finish();
        if !self.started
            && thought.is_empty()
            && text.is_empty()
            && !self.saw_tokens
            && self.usage.output == 0
            && self.stop != 11
        {
            out.push(Event::Error { status: 502, message: EMPTY_COMPLETION.into() });
            return;
        }
        self.start(out);
        self.flush_patch(out);
        // Tool ids can interleave. Only the trailer ends all pending arguments.
        for (key, tool) in self.tools.iter_mut().enumerate() {
            let delta = tool.args_tail.finish();
            if !delta.is_empty() {
                out.push(Event::ToolArgs { key, delta });
            }
        }
        if !thought.is_empty() {
            self.thinking = true;
            out.push(Event::Reasoning(thought));
        }
        self.flush_sig(out);
        if !text.is_empty() {
            out.push(Event::Text(text));
        }
        if self.usage != Usage::default() {
            out.push(Event::Usage(self.usage.clone()));
        }
        out.push(Event::Finish(match self.stop {
            1 | 3 => Finish::Length,
            11 => Finish::Filter,
            _ if !self.tools.is_empty() => Finish::ToolCalls,
            _ => Finish::Stop,
        }));
    }
}

fn gunzip(b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(b).take(64 << 20).read_to_end(&mut out).ok()?;
    Some(out)
}

/// The error a confirmed empty completion ends with, before any content: nothing reached
/// the client, so another account may answer.
pub const EMPTY_COMPLETION: &str = "Devin returned an empty completion (0 output tokens)";

pub fn event_stream(
    resp: reqwest::Response,
    names: HashMap<String, String>,
) -> Pin<Box<dyn Stream<Item = Event> + Send>> {
    Box::pin(async_stream::stream! {
        let mut body = resp.bytes_stream();
        let mut buf = BytesMut::new();
        let mut dec = Decoder::default();
        let mut out = Vec::new();
        let mut ended = false;
        'read: while let Some(chunk) = body.next().await {
            match chunk {
                Ok(c) => buf.extend_from_slice(&c),
                Err(e) => {
                    out.push(Event::Error { status: 502, message: format!("upstream stream error: {e}") });
                    break;
                }
            }
            while buf.len() >= 5 {
                let flag = buf[0];
                let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                if buf.len() < 5 + len {
                    break;
                }
                buf.advance(5);
                let raw = buf.split_to(len);
                let payload = if flag & 1 != 0 { gunzip(&raw).unwrap_or_default() } else { raw.to_vec() };
                if flag & 2 != 0 {
                    match trailer_error(&payload) {
                        Some((status, message)) => out.push(Event::Error { status, message }),
                        None => dec.end(&mut out),
                    }
                    ended = true;
                    for ev in out.drain(..) { yield ev; }
                    break 'read;
                }
                dec.message(&payload, &names, &mut out);
            }
            for ev in out.drain(..) { yield ev; }
        }
        if !ended && out.iter().all(|e| !matches!(e, Event::Error { .. })) {
            out.push(Event::Error { status: 502, message: "Devin stream ended before its trailer".into() });
        }
        for ev in out.drain(..) { yield ev; }
    })
}

// ---------------------------------------------------------------------- login

/// Starts the PKCE sign-in: returns the URL and the verifier.
pub fn auth_url(redirect: &str, state: &str, challenge: &str) -> String {
    let q = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("redirect_uri", redirect),
            ("state", state),
            ("prompt", "select_account"),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
        ])
        .finish();
    format!("{APP_BASE}/auth/cli/continue?{q}")
}

fn session_token(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with("eyJ") { format!("{TOKEN_PREFIX}{t}") } else { t.to_string() }
}

/// Finishes sign-in from an authorization code (or a pasted session token).
pub async fn complete_login(app: &App, input: &str, verifier: &str) -> Result<Signed> {
    let http = app.http.client(None);
    let input = input.trim();
    let token = if input.starts_with(TOKEN_PREFIX) || input.starts_with("eyJ") {
        session_token(input)
    } else {
        let resp = http
            .post(format!("{API_BASE}/auth/cli/token"))
            .header("accept", "application/json")
            .json(&json!({ "code": input, "code_verifier": verifier }))
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("Devin token exchange returned {status}: {}", text.chars().take(300).collect::<String>());
        }
        let v: Value = serde_json::from_str(&text).context("invalid token response")?;
        session_token(v["token"].as_str().ok_or_else(|| anyhow!("no token in response"))?)
    };
    let me: Value = match http.get(format!("{API_BASE}/v3/self")).bearer_auth(&token).send().await {
        Ok(r) if r.status().is_success() => r.json().await.unwrap_or_default(),
        _ => Value::Null,
    };
    let s = |k: &str| me[k].as_str().filter(|s| !s.is_empty()).map(String::from);
    let who = s("user_name")
        .or_else(|| s("user_id"))
        .unwrap_or_else(|| format!("user-{}", &hex::encode(Sha256::digest(token.as_bytes()))[..16]));
    let mut raw = Map::new();
    for k in ["user_name", "user_id", "org_id"] {
        if let Some(v) = s(k) {
            raw.insert(k.into(), v.into());
        }
    }
    let oauth =
        OAuth { access_token: token, email: s("email").or(Some(who.clone())), raw: raw.clone(), ..Default::default() };
    let mut extra: Vec<(&'static str, Value)> = vec![("auth_kind", "oauth".into())];
    let seed: [u8; 16] = rand::random();
    extra.push(("device_seed", hex::encode(seed).into()));
    for (k, v) in raw {
        let key: &'static str = match k.as_str() {
            "user_name" => "user_name",
            "user_id" => "user_id",
            _ => "org_id",
        };
        extra.push((key, v));
    }
    Ok(Signed { oauth, file: format!("devin-{}.json", crate::oauth::file_safe(&who)), extra })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_test(spec: &Value) -> Vec<u8> {
        encode(spec, "tok", "seed", session_turn("account", None, None))
    }

    fn int_field(b: &[u8], number: u32) -> Option<u64> {
        fields(b).into_iter().find_map(|(n, f)| match f {
            Field::Int(value) if n == number => Some(value),
            _ => None,
        })
    }

    fn bytes_field(b: &[u8], number: u32) -> Option<&[u8]> {
        fields(b).into_iter().find_map(|(n, f)| match f {
            Field::Bytes(value) if n == number => Some(value),
            _ => None,
        })
    }

    #[test]
    fn session_and_turn_are_scoped_to_account_and_conversation() {
        use crate::config::{Config, KeyEntry};
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: ["test-a", "test-b"].map(|s| KeyEntry { api_key: s.into(), ..Default::default() }).into(),
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let accounts = pool.all();
        let request = |account: usize, provider_session: Option<&str>, cache_key: Option<&str>| {
            let target = Target {
                acct: &accounts[account],
                cfg: &cfg,
                client_headers: &Default::default(),
                model: "swe-2",
                wire: crate::ir::Format::Chat,
                passthrough: false,
                stream: true,
                count_tokens: false,
                cache_key,
                provider_session,
                cache_defaults: true,
                siwc: None,
            };
            let raw = prepare(
                &target,
                json!({"prompts": [{"source": 1}, {"source": 2}, {"source": 1}]}),
                &mut RequestTurns::default(),
            )
            .raw
            .unwrap();
            let request = &raw[5..];
            assert_eq!(fields(request).iter().filter(|(n, _)| *n == 3).count(), 3);
            let session = bytes_field(request, 15).unwrap();
            let cascade = bytes_field(request, 16).unwrap();
            assert_eq!(bytes_field(session, 1), Some(cascade));
            assert_eq!(int_field(session, 4), Some(14));
            let id = Uuid::parse_str(str::from_utf8(cascade).unwrap()).unwrap();
            (id, int_field(session, 2), bytes_field(request, 22).unwrap().to_vec())
        };
        let (id, first, generation) = request(0, Some("chat"), Some("cache-a"));
        assert_eq!(first, None);
        assert_eq!(id.get_version_num(), 5);
        let (next, second, next_generation) = request(0, Some("chat"), Some("cache-b"));
        assert_eq!((next, second), (id, Some(1)));
        assert_ne!(generation, next_generation);
        assert_ne!(request(1, Some("chat"), None).0, id);
        assert_ne!(request(0, Some("other"), None).0, id);
        assert_eq!(request(0, Some("chat"), None).1, Some(2));
        let fallback = request(0, None, Some("cache"));
        assert_eq!(request(0, Some(" "), Some("cache")).0, fallback.0);
        assert_ne!(request(0, None, None).0, request(0, None, None).0);
    }

    #[tokio::test]
    async fn inspecting_devin_neither_creates_nor_touches_a_turn() {
        let dir = std::env::temp_dir().join(format!("fusebox-inspect-devin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{}.json", Uuid::new_v4())),
            json!({"type":"devin","session_token":"fake"}).to_string(),
        )
        .unwrap();
        let app = App::new(
            crate::config::Config {
                auth_dir: dir.to_string_lossy().into(),
                management_key: "test-key".into(),
                ..Default::default()
            },
            dir.join("config.yaml"),
        );
        std::fs::remove_dir_all(&dir).unwrap();
        let proxy = crate::routing_tests::serve(crate::server::router(app.clone())).await;
        let acct = app.pool.all().remove(0);
        let turn = || session_turn(&acct.id, Some(crate::inspect::PLACEHOLDER_SESSION), None);
        let id = crate::upstream::inspecting(turn).0;
        for existing in [false, true] {
            if existing {
                turn();
            }
            let before = TURNS.lock().get(&id).copied();
            assert_eq!(before.is_some(), existing);
            let shown: Value = reqwest::Client::new()
                .post(format!("{}/api/inspect", proxy.url))
                .bearer_auth("test-key")
                .json(&json!({"format":"chat","body":{"model":"swe-2","messages":[{"role":"user","content":"hello"}]}}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(shown["account"]["provider"], "devin", "{shown}");
            assert!(shown["request"]["bytes"].as_u64().unwrap() > 0);
            assert_eq!(TURNS.lock().get(&id).copied(), before);
        }
    }

    #[test]
    fn retries_reuse_one_turn_per_account_for_the_whole_request() {
        let session = Uuid::new_v4().to_string();
        let mut turns = RequestTurns::default();
        let a = turns.get("a", Some(&session), None);
        let b = turns.get("b", Some(&session), None);
        assert_ne!(a.0, b.0);
        assert_eq!(turns.get("a", Some(&session), None), a);
        assert_eq!(turns.get("b", Some(&session), None), b);
        assert_eq!(session_turn("a", Some(&session), None), (a.0, 1));
        assert_eq!(session_turn("b", Some(&session), None), (b.0, 1));
    }

    #[test]
    fn explicit_max_tokens_can_exceed_the_default() {
        for (requested, expected) in
            [(None, 64_000), (Some(512), 512), (Some(96_000), 96_000), (Some(200_000), 128_000)]
        {
            let req = Request { max_tokens: requested, ..Default::default() };
            let body = encode_test(&build_request(&req, "swe-2"));
            assert_eq!(int_field(bytes_field(&body, 8).unwrap(), 2), Some(expected));
        }
    }

    #[test]
    fn request_metadata_matches_devin_cli_3000_11_234() {
        let body = encode_test(&json!({}));
        let metadata = bytes_field(&body, 1).unwrap();
        // Existing protobuf layout, with the checksum-verified release's identity.
        for (number, expected) in [
            (1, "devin-cli"),
            (2, "3000.11.234"),
            (3, "tok"),
            (4, "en"),
            (5, os_name()),
            (7, "3000.11.234"),
            (12, "chisel"),
            (28, "chisel"),
        ] {
            assert_eq!(bytes_field(metadata, number), Some(expected.as_bytes()), "metadata field {number}");
        }
    }

    #[test]
    fn each_request_has_a_fresh_generation_id() {
        let first = encode_test(&json!({}));
        let second = encode_test(&json!({}));
        let id = |b: &[u8]| {
            Uuid::parse_str(std::str::from_utf8(bytes_field(b, 22).expect("generation ID")).unwrap()).unwrap()
        };
        assert_eq!(id(&first).get_version_num(), 4);
        assert_ne!(id(&first), id(&second));
    }

    #[test]
    fn only_the_current_user_prompt_gets_the_new_turn_marker() {
        let body = encode_test(&json!({"prompts": [
            {"source": 1, "content": "earlier"},
            {"source": 2, "content": "answer"},
            {"source": 1, "content": "now"}
        ]}));
        let prompts: Vec<_> = fields(&body)
            .into_iter()
            .filter_map(|(n, f)| match f {
                Field::Bytes(b) if n == 3 => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(bytes_field(prompts[0], 8), None);
        assert_eq!(bytes_field(prompts[1], 8), None);
        assert_eq!(bytes_field(prompts[2], 8), Some(&b"\x08\x01"[..]));
        for source in [2, 4] {
            let body = encode_test(&json!({"prompts": [{"source": source, "content": "result"}]}));
            assert_eq!(bytes_field(bytes_field(&body, 3).unwrap(), 8), None);
        }
    }

    #[test]
    fn december_devin_models_use_supported_effort_uids() {
        for model in ["claude-opus-5-6", "claude-sonnet-5-6", "gemini-helium", "deepseek-v4-1-flash-1214"] {
            let default = if model.starts_with("claude") { "medium" } else { "high" };
            assert_eq!(model_uid(model, None), format!("{model}-{default}"));
            let levels = match model {
                "gemini-helium" => &["minimal", "low", "medium", "high", "xhigh"][..],
                "deepseek-v4-1-flash-1214" => &["none", "low", "high", "max"][..],
                _ => &["low", "medium", "high", "xhigh", "max"][..],
            };
            for level in levels {
                assert_eq!(model_uid(model, Some(level)), format!("{model}-{level}"));
            }
        }
        assert_eq!(model_uid("gemini-helium", Some("max")), "gemini-helium-xhigh");
        assert_eq!(model_uid("deepseek-v4-1-flash-1214", Some("medium")), "deepseek-v4-1-flash-1214-high");
    }

    #[test]
    fn model_uids_follow_devin_levels() {
        assert_eq!(model_uid("claude-opus-5-5", None), "claude-opus-5-5-medium");
        assert_eq!(model_uid("claude-opus-5-5", Some("max")), "claude-opus-5-5-max");
        assert_eq!(model_uid("gpt-6-sol", Some("none")), "gpt-6-sol-none");
        assert_eq!(model_uid("gpt-6-astra", Some("none")), "gpt-6-astra-medium");
        assert_eq!(model_uid("kimi-k3", Some("medium")), "kimi-k3-high");
        assert_eq!(model_uid("gemini-3.8-flash", None), "gemini-3-8-flash-high");
        assert_eq!(model_uid("claude-sonnet-4-6", Some("high")), "claude-sonnet-4-6-thinking");
        assert_eq!(model_uid("swe-2", None), "swe-2-high");
        assert_eq!(model_uid("swe-2-max", None), "swe-2-max");
        assert_eq!(model_uid("gpt-6.1-sol", None), "gpt-6-1-sol-medium");
        assert_eq!(model_uid("gpt-6-1-sol", Some("none")), "gpt-6-1-sol-medium");
        assert_eq!(model_uid("claude-haiku-5-5", Some("max")), "claude-haiku-5-5-max");
        assert_eq!(model_uid("claude-sonnet-5-5", Some("xhigh")), "claude-sonnet-5-5-xhigh");
        assert_eq!(model_uid("claude-fable-5-2", None), "claude-fable-5-2-medium");
        assert_eq!(model_uid("claude-fable-5-2", Some("max")), "claude-fable-5-2-max");
        assert_eq!(model_uid("claude-opus-4-6-1m", None), "claude-opus-4-6-1m");
        assert_eq!(model_uid("claude-opus-4-6-1m", Some("high")), "claude-opus-4-6-thinking-1m");
        assert_eq!(model_uid("claude-sonnet-4-6-1m", Some("high")), "claude-sonnet-4-6-thinking-1m");
        assert_eq!(model_uid("claude-opus-4-6-thinking-1m", Some("none")), "claude-opus-4-6-thinking-1m");
        assert_eq!(model_uid("gpt-6-3-astra", None), "gpt-6-3-astra-medium");
        assert_eq!(model_uid("gpt-6.3-astra", Some("xhigh")), "gpt-6-3-astra-xhigh");
        assert_eq!(model_uid("gpt-6-2-astra", Some("max")), "gpt-6-2-astra-max");
        assert_eq!(model_uid("gpt-6-2-sol", Some("low")), "gpt-6-2-sol-low");
        assert_eq!(model_uid("gpt-6-1-terra", Some("high")), "gpt-6-1-terra-high");
        assert_eq!(model_uid("gemini-4-neon", None), "gemini-4-neon-high");
        assert_eq!(model_uid("gemini-4-neon", Some("xhigh")), "gemini-4-neon-xhigh");
        assert_eq!(model_uid("gemini-4-carbon", Some("xhigh")), "gemini-4-carbon-high");
        assert_eq!(model_uid("kimi-k3-1-pro", None), "kimi-k3-1-pro-high");
        assert_eq!(model_uid("kimi-k3-1-pro", Some("medium")), "kimi-k3-1-pro-medium");
        assert_eq!(model_uid("kimi-k2-6", Some("high")), "kimi-k2-6");
        assert_eq!(model_uid("glm-5-2", None), "glm-5-2");
        assert_eq!(model_uid("glm-5-2", Some("none")), "glm-5-2-none");
        assert_eq!(model_uid("glm-5-2", Some("max")), "glm-5-2-max");
        assert_eq!(model_uid("glm-5-2-1m", None), "glm-5-2-1m");
        assert_eq!(model_uid("glm-5-2-1m", Some("none")), "glm-5-2-none-1m");
        assert_eq!(model_uid("glm-5-2-1m", Some("max")), "glm-5-2-max-1m");
        assert_eq!(model_uid("glm-5-2-max-1m", Some("none")), "glm-5-2-max-1m");
        assert_eq!(model_uid("deepseek-v4-1-flash-1017", None), "deepseek-v4-1-flash-1017-high");
        assert_eq!(model_uid("deepseek-v4-1-flash-1017", Some("none")), "deepseek-v4-1-flash-1017-none");
        assert_eq!(model_uid("nemotron-3-5-super", None), "nemotron-3-5-super-high");
        assert_eq!(model_uid("nemotron-3-5-lightning", None), "nemotron-3-5-high-lightning");
        assert_eq!(model_uid("nemotron-3-5-lightning", Some("none")), "nemotron-3-5-none-lightning");
        assert_eq!(model_uid("muse-wonder-1-0", Some("minimal")), "muse-wonder-1-0-minimal");
        assert_eq!(model_uid("ergo-1-0", None), "ergo-1-0-medium");
        assert_eq!(model_uid("swe-2-1", None), "swe-2-1-high");
        assert_eq!(model_uid("swe-2-1", Some("xhigh")), "swe-2-1-xhigh");
        assert_eq!(model_uid("swe-2-1-lightning", None), "swe-2-1-high-lightning");
        assert_eq!(model_uid("swe-2-1-lightning", Some("low")), "swe-2-1-low-lightning");
        assert_eq!(model_uid("swe-2-lightning", None), "swe-2-high-lightning");
        assert_eq!(model_uid("swe-2-lightning", Some("medium")), "swe-2-medium-lightning");
        assert_eq!(model_uid("swe-2-high-lightning", Some("max")), "swe-2-high-lightning");
        assert_eq!(model_uid("swe-2-flash", None), "swe-2-flash-high");
        assert_eq!(model_uid("swe-2-flash-lightning", Some("max")), "swe-2-flash-max-lightning");
        assert_eq!(model_uid("swe-2-1-priority", Some("high")), "swe-2-1-priority");
        assert_eq!(model_uid("swe-2.1-priority", None), "swe-2-1-priority");
        assert_eq!(model_uid("swe-1-6", None), "swe-1-6");
        assert_eq!(model_uid("swe-1-6", Some("fast")), "swe-1-6-fast");
        assert_eq!(model_uid("swe-1-6", Some("slow")), "swe-1-6-slow");
        assert_eq!(model_uid("swe-1-6-slow", Some("high")), "swe-1-6-slow");
        assert_eq!(model_uid("muse-wonder-1-0-minimal", Some("high")), "muse-wonder-1-0-minimal");
        // Mixed-case and whitespace efforts normalize cleanly across all branches.
        assert_eq!(model_uid("claude-opus-4-6-1m", Some(" NONE ")), "claude-opus-4-6-1m");
        assert_eq!(model_uid("claude-opus-4-6-1m", Some("OFF")), "claude-opus-4-6-1m");
        assert_eq!(model_uid("glm-5-2-1m", Some("MAX")), "glm-5-2-max-1m");
        assert_eq!(model_uid("glm-5-2", Some("DISABLED")), "glm-5-2-none");
        assert_eq!(model_uid("swe-1-6", Some("FAST")), "swe-1-6-fast");
        assert_eq!(model_uid("swe-1-6", Some("SLOW")), "swe-1-6-slow");
        assert_eq!(model_uid("swe-2-1-lightning", Some("MINIMAL")), "swe-2-1-low-lightning");
        assert_eq!(model_uid("claude-opus-5-5", Some(" HIGH-FAST ")), "claude-opus-5-5-high-fast");
        for model in crate::accounts::Provider::Devin.builtin_models() {
            for effort in [
                None,
                Some("none"),
                Some("minimal"),
                Some("low"),
                Some("medium"),
                Some("high"),
                Some("xhigh"),
                Some("max"),
            ] {
                let uid = model_uid(model, effort);
                assert!(!uid.is_empty(), "{model} {effort:?}");
                if model.ends_with("-lightning") {
                    assert!(uid.ends_with("-lightning"), "{model} {effort:?} -> {uid}");
                    assert!(has_effort_suffix(&uid), "{model} {effort:?} -> {uid}");
                }
            }
        }
    }

    #[test]
    fn fast_efforts_pick_fast_uids_only_where_devin_has_them() {
        assert_eq!(model_uid("claude-opus-5-5", Some("high-fast")), "claude-opus-5-5-high-fast");
        assert_eq!(model_uid("claude-opus-5-5", Some("max-fast")), "claude-opus-5-5-max-fast");
        assert_eq!(model_uid("claude-opus-5-5", Some("fast")), "claude-opus-5-5-medium-fast");
        assert_eq!(model_uid("claude-opus-5-5", Some("none-fast")), "claude-opus-5-5-medium-fast");
        assert_eq!(model_uid("claude-opus-5", Some("xhigh-fast")), "claude-opus-5-xhigh-fast");
        assert_eq!(model_uid("claude-opus-5", Some("minimal-fast")), "claude-opus-5-low-fast");
        assert_eq!(model_uid("claude-opus-5-5-high-fast", None), "claude-opus-5-5-high-fast");
        // Other models, and unknown levels, keep the plain clamped UID.
        assert_eq!(model_uid("claude-opus-5-5", Some("turbo-fast")), "claude-opus-5-5-medium");
        assert_eq!(model_uid("claude-sonnet-5-5", Some("high-fast")), "claude-sonnet-5-5-medium");
        assert_eq!(model_uid("claude-sonnet-5-5", Some("fast")), "claude-sonnet-5-5-medium");
        assert_eq!(model_uid("claude-haiku-4-5", Some("high-fast")), "MODEL_PRIVATE_11");
        assert_eq!(model_uid("swe-2", Some("high-fast")), "swe-2-high");
        // The model-name suffix reaches the UID.
        let (model, reasoning) = crate::ir::split_model_suffix("claude-opus-5-5(high-fast)");
        let req = Request { reasoning, ..Default::default() };
        assert_eq!(build_request(&req, &model)["model_uid"], "claude-opus-5-5-high-fast");
    }

    #[test]
    fn request_round_trips_through_the_wire_format() {
        let req = Request {
            system: vec!["You are Claude Code, Anthropic's official CLI for Claude.\nBe brief.".into()],
            messages: vec![
                crate::ir::Message { role: Role::User, parts: vec![Part::Text("hi".into())] },
                crate::ir::Message {
                    role: Role::Assistant,
                    parts: vec![Part::ToolCall { id: "c1".into(), name: "f".into(), args: "{}".into(), sig: None }],
                },
                crate::ir::Message {
                    role: Role::User,
                    parts: vec![Part::ToolResult {
                        id: "c1".into(),
                        name: None,
                        content: vec![Part::Text("ok".into())],
                        is_error: false,
                    }],
                },
            ],
            ..Default::default()
        };
        let spec = build_request(&req, "swe-2");
        assert_eq!(spec["system"], "Be brief.");
        let bytes = encode_test(&spec);
        let top = fields(&bytes);
        let prompts: Vec<_> = top.iter().filter(|(n, _)| *n == 3).collect();
        assert_eq!(prompts.len(), 3);
        let Field::Bytes(last) = &prompts[2].1 else { panic!() };
        let f = fields(last);
        assert!(f.iter().any(|(n, v)| *n == 2 && matches!(v, Field::Int(4))));
        assert!(f.iter().any(|(n, v)| *n == 7 && matches!(v, Field::Bytes(b) if *b == b"c1")));
        assert!(top.iter().any(|(n, v)| *n == 21 && matches!(v, Field::Bytes(b) if *b == b"swe-2-high")));
    }

    #[test]
    fn separate_reasoning_and_tool_items_share_the_devin_turn() {
        use crate::ir::Message;
        let req = Request {
            messages: vec![
                Message { role: Role::User, parts: vec![Part::Text("hi".into())] },
                Message {
                    role: Role::Assistant,
                    parts: vec![Part::Reasoning {
                        text: "thinking".into(),
                        sig: Some(Sig::Devin("sealed:signature".into())),
                    }],
                },
                Message {
                    role: Role::Assistant,
                    parts: vec![Part::ToolCall { id: "c1".into(), name: "f".into(), args: "{}".into(), sig: None }],
                },
                Message {
                    role: Role::User,
                    parts: vec![Part::ToolResult {
                        id: "c1".into(),
                        name: None,
                        content: vec![Part::Text("ok".into())],
                        is_error: false,
                    }],
                },
            ],
            ..Default::default()
        };
        let spec = build_request(&req, "swe-2");
        assert_eq!(spec["prompts"].as_array().unwrap().len(), 3);
        assert_eq!(spec["prompts"][1]["thinking"], "thinking");
        assert_eq!(spec["prompts"][1]["sig"], "sealed:signature");
        assert_eq!(spec["prompts"][1]["tool_calls"][0][0], "c1");
        assert_eq!(spec["prompts"][2]["source"], 4);
    }

    async fn decode(messages: &[Vec<u8>]) -> Vec<Event> {
        let mut wire = Vec::new();
        for msg in messages {
            wire.extend(frame(0, msg));
        }
        wire.extend(frame(2, b"{}"));
        let response = axum::http::Response::new(wire);
        event_stream(response.into(), HashMap::new()).collect().await
    }

    fn aggregate(events: &[Event]) -> crate::ir::Aggregate {
        let mut agg = crate::ir::Aggregate::default();
        events.iter().for_each(|e| agg.push(e));
        assert_eq!(agg.error, None);
        agg
    }

    #[tokio::test]
    async fn text_and_thinking_keep_independent_utf8_tails_across_frames() {
        let (mut first, mut second) = (Vec::new(), Vec::new());
        let text = "a😀!".as_bytes();
        let thought = "想?".as_bytes();
        put_bytes(&mut first, 3, &text[..4]);
        put_bytes(&mut first, 9, &thought[..1]);
        put_bytes(&mut second, 3, &text[4..]);
        put_bytes(&mut second, 9, &thought[1..]);
        let agg = aggregate(&decode(&[first, second]).await);
        assert_eq!(agg.text(), "a😀!");
        assert_eq!(agg.reasoning_text(), "想?");

        let mut partial = Vec::new();
        put_bytes(&mut partial, 3, &[0xf0, 0x9f]);
        put_bytes(&mut partial, 9, &[0xe6]);
        let agg = aggregate(&decode(&[partial]).await);
        assert_eq!(agg.text(), "�");
        assert_eq!(agg.reasoning_text(), "�");
    }

    fn tool_message(id: &str, name: &str, args: &str, invalid: &[u8]) -> Vec<u8> {
        let mut tool = Vec::new();
        put_str(&mut tool, 1, id);
        put_str(&mut tool, 2, name);
        put_bytes(&mut tool, 4, invalid);
        put_str(&mut tool, 3, args);
        let mut msg = Vec::new();
        put_bytes(&mut msg, 6, &tool);
        msg
    }

    #[tokio::test]
    async fn interleaved_json_tool_arguments_keep_independent_utf8_tails() {
        let chunk = |id: &str, field, bytes: &[u8]| {
            let mut tool = Vec::new();
            put_str(&mut tool, 1, id);
            put_str(&mut tool, 2, "run");
            put_bytes(&mut tool, field, bytes);
            let mut msg = Vec::new();
            put_bytes(&mut msg, 6, &tool);
            msg
        };
        let a = r#"{"x":"😀"}"#;
        let b = r#"{"x":"想"}"#;
        let events = decode(&[
            chunk("a", 3, &a.as_bytes()[..8]),
            chunk("b", 4, &b.as_bytes()[..7]),
            chunk("a", 3, &a.as_bytes()[8..]),
            chunk("b", 4, &b.as_bytes()[7..]),
            chunk("c", 3, &[0xf0, 0x9f]),
        ])
        .await;
        let agg = aggregate(&events);
        for (part, expected) in agg.parts.iter().zip([a, b, "�"]) {
            assert!(matches!(part,Part::ToolCall{args,..} if args == expected));
        }
        let mut renderer = crate::formats::renderer(crate::ir::Format::Responses, "m", &Request::default());
        let mut frames = Vec::new();
        for ev in events {
            renderer.push(&ev, &mut frames);
        }
        renderer.finish(&mut frames);
        let done: Value = serde_json::from_str(&frames.last().unwrap().data).unwrap();
        assert_eq!(done["response"]["output"][0]["arguments"], a);
        assert_eq!(done["response"]["output"][1]["arguments"], b);
        assert_eq!(agg.parts.len(), 3);
    }

    #[tokio::test]
    async fn only_complete_bare_apply_patch_arguments_are_wrapped() {
        let patch = "*** Begin Patch\n*** Add File: a\n+hello 世界\n*** End Patch";
        let split = patch.find('世').unwrap() + 1;
        let json_args = r#"{ "input" : "already json" }"#;
        let events = decode(&[
            tool_message("a", "apply_patch", "", &patch.as_bytes()[..split]),
            tool_message("", "", "", &patch.as_bytes()[split..]),
            tool_message("b", "apply_patch", json_args, patch.as_bytes()),
            tool_message("c", "other", "", patch.as_bytes()),
        ])
        .await;
        let agg = aggregate(&events);
        assert_eq!(agg.finish, Some(Finish::ToolCalls));
        let Event::ToolArgs { key: 0, delta } = &events[2] else { panic!("expected patch before the next tool") };
        assert_eq!(serde_json::from_str::<Value>(delta).unwrap(), json!({"input": patch}));
        assert!(matches!(&agg.parts[1], Part::ToolCall { args, .. } if args == json_args));
        assert!(matches!(&agg.parts[2], Part::ToolCall { args, .. } if args == patch));
        assert!(!valid_patch("*** Begin Patch\n*** Add File: a\n*** End Patch"));
        assert!(!valid_patch("*** Begin Patch\n*** Delete File: a"));
        assert!(valid_patch("*** Begin Patch\n*** Update File: a\n@@\n-old\n+new\n*** End Patch"));
    }

    #[tokio::test]
    async fn empty_completion_fails_before_start_but_content_and_filters_succeed() {
        let mut usage = Vec::new();
        put_uint(&mut usage, 2, 10);
        put_uint(&mut usage, 3, 0);
        let mut empty = Vec::new();
        put_bytes(&mut empty, 7, &usage);
        put_bytes(&mut empty, 6, &[]);
        put_uint(&mut empty, 5, 2);
        let events = decode(std::slice::from_ref(&empty)).await;
        assert!(matches!(&events[..], [Event::Error { status: 502, message }] if message.contains("0 output tokens")));
        assert!(matches!(&decode(&[]).await[..], [Event::Error { status: 502, .. }]));
        for field in [3, 9] {
            let mut msg = Vec::new();
            put_str(&mut msg, field, "ok");
            let agg = aggregate(&decode(&[msg, empty.clone()]).await);
            assert_eq!(agg.finish, Some(Finish::Stop));
        }
        let tool = tool_message("id", "run", "", &[]);
        assert_eq!(aggregate(&decode(&[tool, empty.clone()]).await).finish, Some(Finish::ToolCalls));
        put_uint(&mut empty, 5, 11);
        assert_eq!(aggregate(&decode(&[empty]).await).finish, Some(Finish::Filter));
    }

    #[tokio::test]
    async fn an_empty_completion_before_any_content_is_answered_by_another_account() {
        check_first_event(false, false).await;
    }

    #[tokio::test]
    async fn silent_devin_stream_fails_over_or_stops_at_absolute_deadline() {
        check_first_event(true, false).await;
        check_first_event(true, true).await;
    }

    async fn check_first_event(stall: bool, absolute: bool) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut usage = Vec::new();
        put_uint(&mut usage, 2, 10);
        put_uint(&mut usage, 3, 0);
        let mut empty = Vec::new();
        put_bytes(&mut empty, 7, &usage);
        put_bytes(&mut empty, 6, &[]);
        put_uint(&mut empty, 5, 2);
        let mut text = Vec::new();
        put_str(&mut text, 3, "hello from the second account");
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let router = axum::Router::new().route(
            CHAT_PATH,
            axum::routing::post({
                let calls = calls.clone();
                move || {
                    // The first account answers with nothing; the next one with text.
                    let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
                    let message = if first { empty.clone() } else { text.clone() };
                    async move {
                        if first && stall {
                            let stream =
                                futures::stream::pending::<std::result::Result<bytes::Bytes, std::io::Error>>();
                            return axum::response::Response::builder()
                                .header("content-type", "application/connect+proto")
                                .body(axum::body::Body::from_stream(stream))
                                .unwrap();
                        }
                        let mut wire = frame(0, &message);
                        wire.extend(frame(2, b"{}"));
                        axum::response::Response::builder()
                            .status(200)
                            .header("content-type", "application/connect+proto")
                            .body(axum::body::Body::from(wire))
                            .unwrap()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = std::env::temp_dir().join(format!("fusebox-devin-empty-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a", "b"] {
            let cred = json!({"type": "devin", "session_token": format!("test-only-{name}"), "base_url": base,
                "email": format!("{name}@example.invalid")});
            std::fs::write(dir.join(format!("devin-{name}.json")), cred.to_string()).unwrap();
        }
        let mut cfg = crate::config::Config {
            auth_dir: dir.to_string_lossy().into(),
            first_token_timeout_seconds: if absolute { 5 } else { 1 },
            ..Default::default()
        };
        cfg.stream_limits.pre_output_timeout_seconds = if absolute { 1 } else { 0 };
        let app = App::new(cfg, dir.join("config.yaml"));
        let _ = std::fs::remove_dir_all(&dir);
        let model = "claude-opus-5-5";
        let call = crate::proxy::Call {
            format: crate::ir::Format::Chat,
            body: json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}),
            raw_body: None,
            headers: Default::default(),
            stream: false,
            transport: "http",
            path_model: None,
            session: None,
            session_source: None,
            routing_selection: None,
            pinned_account: None,
        };
        let reply = tokio::time::timeout(std::time::Duration::from_secs(8), crate::proxy::execute(app.clone(), call))
            .await
            .unwrap();
        if absolute {
            assert!(matches!(reply, crate::proxy::Reply::Error(504, _)));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            server.abort();
            return;
        }
        let body = match reply {
            crate::proxy::Reply::Error(status, body) => panic!("expected an answer, got {status}: {body}"),
            reply => reply.into_json_value().expect("a JSON answer"),
        };
        assert_eq!(body["choices"][0]["message"]["content"], "hello from the second account", "{body}");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "one more account was asked");
        assert_eq!(app.pool.all().iter().filter(|a| a.cooling_until(model).is_some()).count(), usize::from(stall));
        for acct in app.pool.all() {
            assert!(acct.exhausted_until(model).is_none());
        }
        server.abort();
    }

    #[tokio::test]
    async fn dimensions_fill_only_missing_usage_counts() {
        let mut group = Vec::new();
        for (key, count) in [("input_tokens", 90.0_f32), ("output_tokens", 7.0), ("cached_input_tokens", 31.0)] {
            let mut value = Vec::new();
            tag(&mut value, 2, 5);
            value.extend_from_slice(&count.to_le_bytes());
            let mut metric = Vec::new();
            put_bytes(&mut metric, 4, &value);
            put_str(&mut metric, 5, key);
            put_bytes(&mut group, 2, &metric);
        }
        put_str(&mut group, 1, "Token Usage");
        let mut msg = Vec::new();
        put_bytes(&mut msg, 28, &group);
        let usage = aggregate(&decode(std::slice::from_ref(&msg)).await).usage;
        assert_eq!((usage.input, usage.output, usage.cache_read), (90, 7, 31));
        let mut standard = Vec::new();
        put_uint(&mut standard, 2, 4);
        put_uint(&mut standard, 4, 17);
        put_bytes(&mut msg, 7, &standard);
        let usage = aggregate(&decode(&[msg]).await).usage;
        assert_eq!((usage.input, usage.output, usage.cache_read, usage.cache_write), (4, 7, 31, 17));
    }

    #[test]
    fn frames_decode_to_events() {
        let mut msg = Vec::new();
        put_str(&mut msg, 9, "hmm");
        put_bytes(&mut msg, 10, b"SIG");
        put_str(&mut msg, 21, "anthropic");
        let mut tc = Vec::new();
        put_str(&mut tc, 1, "c1");
        put_str(&mut tc, 2, "f");
        put_str(&mut tc, 3, "{\"a\":1}");
        put_bytes(&mut msg, 6, &tc);
        let mut usage = Vec::new();
        put_uint(&mut usage, 2, 10);
        put_uint(&mut usage, 3, 5);
        put_bytes(&mut msg, 7, &usage);
        let mut dec = Decoder::default();
        let mut out = Vec::new();
        dec.message(&msg, &HashMap::new(), &mut out);
        dec.end(&mut out);
        let mut agg = crate::ir::Aggregate::default();
        out.iter().for_each(|e| agg.push(e));
        assert_eq!(agg.reasoning_text(), "hmm");
        assert!(matches!(&agg.parts[0], Part::Reasoning { sig: Some(Sig::Devin(s)), .. } if s == "anthropic:SIG"));
        assert!(matches!(&agg.parts[1], Part::ToolCall { args, .. } if args == "{\"a\":1}"));
        assert_eq!((agg.usage.input, agg.usage.output), (10, 5));
        assert_eq!(agg.finish_reason(), Finish::ToolCalls);
        assert_eq!(trailer_error(br#"{"error":{"code":"resource_exhausted","message":"slow down"}}"#).unwrap().0, 429);
        assert!(trailer_error(b"{}").is_none());
    }
}
