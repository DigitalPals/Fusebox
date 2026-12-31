//! Request pipeline: pick an account, translate, send, retry, stream back.

use std::borrow::Cow;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use axum::http::HeaderMap;
use chrono::{Duration, Utc};
use futures::{Stream, StreamExt};
use serde_json::{Value, json};

use crate::accounts::{Account, AttemptEpoch, Pick, Provider};
use crate::formats::{self, WireFrame as Frame};
use crate::ir::{self, Aggregate, Event, Format, Reasoning, Request, Usage};
use crate::lazy_json::LazyBody;
use crate::sse::SseDecoder;
use crate::state::{App, RequestLog, RoutingAttempt};
use crate::upstream::{self, Target};

pub type FrameStream = Pin<Box<dyn Stream<Item = Frame> + Send>>;

#[cfg(test)]
#[path = "cache_diagnostic_tests.rs"]
mod cache_diagnostic_tests;
#[cfg(test)]
#[path = "diagnostic_tests.rs"]
mod diagnostic_tests;
#[cfg(test)]
#[path = "speed_timing_tests.rs"]
mod speed_timing_tests;
#[cfg(test)]
#[path = "stream_accounting_tests.rs"]
mod stream_accounting_tests;

pub struct Call {
    pub format: Format,
    pub body: Value,
    pub raw_body: Option<LazyBody>,
    pub headers: HeaderMap,
    pub stream: bool,
    pub transport: &'static str,
    /// Model from the URL (Gemini routes).
    pub path_model: Option<String>,
    /// Shared coding-session identity (inferred from the original request for HTTP).
    pub session: Option<String>,
    pub session_source: Option<&'static str>,
    /// A native WebSocket selection made before falling back to this pipeline.
    pub routing_selection: Option<crate::affinity::Selected>,
    /// Pin the call to one account with no failover. Only the dashboard's
    /// account test sets this; no client request can reach it.
    pub pinned_account: Option<Arc<Account>>,
}

impl Call {
    fn requested_model(&self) -> String {
        self.path_model.clone().unwrap_or_else(|| {
            if let Some(raw) = &self.raw_body {
                raw.get("model").and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
            } else {
                self.body["model"].as_str().unwrap_or_default().into()
            }
        })
    }

    fn ensure_value(&mut self) {
        if let Some(raw) = self.raw_body.take() {
            self.body = raw.into_value();
        }
    }

    fn identity_fields(&self) -> Cow<'_, Value> {
        match &self.raw_body {
            Some(raw) => Cow::Owned(raw.project(|key| {
                matches!(key, "metadata" | "conversation" | "prompt_cache_key" | "previous_response_id")
                    || crate::affinity::names_parent(key)
            })),
            None => Cow::Borrowed(&self.body),
        }
    }

    fn routing_fields(&self) -> Cow<'_, Value> {
        match &self.raw_body {
            Some(raw) => Cow::Owned(raw.project(|key| {
                matches!(
                    key,
                    "model"
                        | "type"
                        | "speed"
                        | "service_tier"
                        | "reasoning"
                        | "reasoning_effort"
                        | "output_config"
                        | "prompt_cache_options"
                        | "cache_control"
                        | "prompt_cache_key"
                        | "previous_response_id"
                        | "tools"
                ) || (self.format == Format::Responses
                    && key == "input"
                    && raw.raw(key).is_some_and(|input| {
                        input.starts_with('[')
                            && (input.contains("\"compaction_trigger\"") || input.contains("\"compaction\""))
                    }))
            })),
            None => Cow::Borrowed(&self.body),
        }
    }
}

pub enum Reply {
    Stream { frames: FrameStream, account: String },
    Json(Value),
    RawJson { bytes: bytes::Bytes, response: Option<RawResponseHistory> },
    Error(u16, Value),
}

pub struct RawResponseHistory {
    id: String,
    output: bytes::Bytes,
    len: usize,
}

impl Reply {
    pub fn into_json_value(self) -> Option<Value> {
        match self {
            Self::Json(value) => Some(value),
            Self::RawJson { bytes, .. } => Some(serde_json::from_slice(&bytes).expect("validated response")),
            _ => None,
        }
    }
}

/// Reuse encoded preparation for same-account retries. Bytes clone cheaply;
/// keeping only the latest preparation bounds memory to one payload per request.
type PreparationKey = (String, String, Format, String, bool);
type PreparationCache = Option<(PreparationKey, Arc<WireRequest>)>;

#[derive(Clone)]
pub(crate) struct WireRequest {
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) payload: bytes::Bytes,
    pub(crate) policy: crate::cache::Policy,
    pub(crate) names: HashMap<String, String>,
    /// Whether the body sent asks for Claude fast mode (`speed: "fast"`).
    pub(crate) fast: bool,
    /// Whether `payload` is compressed with a `content-encoding`: zstd for ChatGPT Codex,
    /// gzip for Anthropic.
    pub(crate) compressed: bool,
    /// Advisor tool calls in the request no account is known to have made: the account
    /// that accepts it made them (`upstream::strip_foreign_advisor_blocks`).
    pub(crate) advisor_ids: Vec<String>,
    /// Reversible xAI Responses tool-name remapping (`None` when no names were remapped).
    pub(crate) tool_restore: Option<upstream::XaiToolRestore>,
}

const CODEX_ZSTD_LEVEL: i32 = 3;
const CODEX_ZSTD_BLOCKING_THRESHOLD: usize = 256 * 1024;

fn is_official_codex_responses_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.host_str().is_some_and(|h| h.eq_ignore_ascii_case("chatgpt.com"))
            && u.port().is_none()
            && u.path() == "/backend-api/codex/responses"
            && u.query().is_none()
            && u.fragment().is_none()
    })
}

fn should_compress_codex_request(
    app: &App,
    cfg: &crate::config::Config,
    acct: &Account,
    url: &str,
    headers: &[(String, String)],
    upstream_stream: bool,
    uncompressed_fallback: bool,
) -> bool {
    if uncompressed_fallback
        || !upstream_stream
        || !cfg.codex_request_compression
        || app.codex_compression_disabled.load(std::sync::atomic::Ordering::Relaxed)
        || acct.provider != Provider::Codex
        || !acct.is_oauth()
        || headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
    {
        return false;
    }
    if is_official_codex_responses_url(url) {
        return true;
    }
    #[cfg(test)]
    if app
        .codex_compression_test_origin
        .lock()
        .as_deref()
        .is_some_and(|origin| url == format!("{}/responses", origin.trim_end_matches('/')))
    {
        return true;
    }
    false
}

async fn compress_codex_zstd(payload: bytes::Bytes) -> Result<bytes::Bytes, String> {
    let len = payload.len();
    let encode = move || {
        zstd::stream::encode_all(std::io::Cursor::new(payload.as_ref()), CODEX_ZSTD_LEVEL)
            .map(bytes::Bytes::from)
            .map_err(|e| e.to_string())
    };
    if len >= CODEX_ZSTD_BLOCKING_THRESHOLD {
        tokio::task::spawn_blocking(encode).await.map_err(|e| e.to_string())?
    } else {
        encode()
    }
}

async fn decompress_codex_zstd(payload: bytes::Bytes) -> Result<bytes::Bytes, String> {
    let len = payload.len();
    let decode = move || {
        zstd::stream::decode_all(std::io::Cursor::new(payload.as_ref()))
            .map(bytes::Bytes::from)
            .map_err(|e| e.to_string())
    };
    if len >= 64 * 1024 { tokio::task::spawn_blocking(decode).await.map_err(|e| e.to_string())? } else { decode() }
}

fn compression_rejected(status: u16, body: &str) -> bool {
    if status == 415 {
        return true;
    }
    if status != 400 {
        return false;
    }
    if let Ok(v) = serde_json::from_str::<Value>(body)
        && !v["error"]["param"].is_null()
    {
        // Naming a JSON parameter proves upstream already decompressed and parsed the body.
        return false;
    }
    let lower = body.to_ascii_lowercase();
    ["zstd", "content-encoding", "content encoding", "decompress", "unsupported encoding", "invalid encoding"]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Claude bodies smaller than this go uncompressed, as from Claude Code.
const CLAUDE_GZIP_MIN_BYTES: usize = 4096;

/// Anthropic's own Messages endpoint. Gateways and other base URLs may not take gzip.
pub(crate) fn is_official_claude_messages_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.host_str().is_some_and(|h| h.eq_ignore_ascii_case("api.anthropic.com"))
            && u.port().is_none()
            && u.path() == "/v1/messages"
            && u.fragment().is_none()
    })
}

/// Whether `acct` targets Anthropic's official API (no custom gateway `base_url`).
fn uses_official_claude_base(acct: &Account) -> bool {
    upstream::is_anthropic_base(upstream::creds(acct).1.as_deref())
}

fn uses_official_codex_base(acct: &Account) -> bool {
    if acct.provider != Provider::Codex {
        return false;
    }
    let (_, base, oauth, _) = upstream::creds(acct);
    if oauth {
        return upstream::uses_chatgpt_codex_audio_url(base.as_deref());
    }
    match base.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(url) => {
            let normalized = url.trim_end_matches('/').to_ascii_lowercase();
            normalized == upstream::OPENAI_API
                || url::Url::parse(url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                    .is_some_and(|h| matches!(h.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]"))
        }
    }
}

fn responses_tools_array_flags(tools: &[Value]) -> (bool, bool) {
    let mut has_custom = false;
    let mut has_namespace = false;
    for t in tools {
        match t["type"].as_str() {
            Some("custom") => has_custom = true,
            Some("namespace") => {
                has_namespace = true;
                if let Some(sub) = t["tools"].as_array() {
                    let (sub_custom, _) = responses_tools_array_flags(sub);
                    has_custom |= sub_custom;
                }
            }
            _ => {}
        }
    }
    (has_custom, has_namespace)
}

fn responses_input_tool_flags(body: &Value, raw_body: Option<&LazyBody>) -> (bool, bool, bool) {
    let inspect_items = |items: &[Value]| -> (bool, bool, bool) {
        let mut has_additional = false;
        let mut has_custom = false;
        let mut has_namespace = false;
        for it in items {
            if it["type"].as_str() == Some("additional_tools") {
                has_additional = true;
                if let Some(tools) = it["tools"].as_array() {
                    let (c, ns) = responses_tools_array_flags(tools);
                    has_custom |= c;
                    has_namespace |= ns;
                }
            }
        }
        (has_additional, has_custom, has_namespace)
    };
    if let Some(raw) = raw_body {
        if raw.raw("input").is_some_and(|s| !s.contains("additional_tools")) {
            return (false, false, false);
        }
        return raw.get("input").as_ref().and_then(Value::as_array).map(|a| inspect_items(a)).unwrap_or_default();
    }
    body["input"].as_array().map(|a| inspect_items(a)).unwrap_or_default()
}

fn responses_parts_have_audio(v: &Value) -> bool {
    match v {
        Value::Array(parts) => parts.iter().any(|p| p["type"].as_str() == Some("input_audio")),
        Value::Object(_) => v["type"].as_str() == Some("input_audio"),
        _ => false,
    }
}

fn native_responses_has_audio(body: &Value) -> bool {
    body["input"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| responses_parts_have_audio(&item["content"]) || responses_parts_have_audio(&item["output"]))
    })
}

/// Where a refused gzip body was sent, by account and origin: only that pair stops
/// compressing (`App::claude_compression_rejected`).
fn claude_compression_key(acct: &Account, url: &str) -> String {
    let origin = url::Url::parse(url).map(|u| u.origin().ascii_serialization()).unwrap_or_else(|_| url.to_string());
    format!("{}\n{origin}", acct.id)
}

/// Whether to gzip this Claude request: `claude-request-compression` is on, the body is
/// large enough, it goes to Anthropic's own API, and that endpoint never refused gzip.
fn should_compress_claude_request(
    app: &App,
    cfg: &crate::config::Config,
    acct: &Account,
    url: &str,
    headers: &[(String, String)],
    len: usize,
    uncompressed_fallback: bool,
) -> bool {
    if uncompressed_fallback
        || !cfg.claude_request_compression
        || acct.provider != Provider::Claude
        || len < CLAUDE_GZIP_MIN_BYTES
        || headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
    {
        return false;
    }
    #[cfg(test)]
    let test_origin = app.claude_compression_test_origin.lock().as_deref().is_some_and(|origin| {
        url.strip_prefix(origin.trim_end_matches('/')).is_some_and(|path| path.starts_with("/v1/messages"))
    });
    #[cfg(not(test))]
    let test_origin = false;
    (is_official_claude_messages_url(url) || test_origin)
        && !app.claude_compression_rejected.lock().contains(&claude_compression_key(acct, url))
}

/// The gzip-compressed body, or `None` when compressing doesn't make it smaller.
async fn compress_claude_gzip(payload: bytes::Bytes) -> Option<bytes::Bytes> {
    let len = payload.len();
    let encode = move || {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::with_capacity(len / 4), flate2::Compression::default());
        encoder.write_all(&payload).ok()?;
        let compressed = encoder.finish().ok()?;
        (compressed.len() < len).then(|| bytes::Bytes::from(compressed))
    };
    if len >= CODEX_ZSTD_BLOCKING_THRESHOLD { tokio::task::spawn_blocking(encode).await.ok()? } else { encode() }
}

async fn decompress_claude_gzip(payload: bytes::Bytes) -> Result<bytes::Bytes, String> {
    let decode = move || {
        use std::io::Read;
        let mut out = Vec::with_capacity(payload.len() * 4);
        flate2::read::GzDecoder::new(payload.as_ref()).read_to_end(&mut out).map_err(|e| e.to_string())?;
        Ok(bytes::Bytes::from(out))
    };
    tokio::task::spawn_blocking(decode).await.map_err(|e| e.to_string())?
}

/// Anthropic refused a gzip-compressed body as such: a 415, or a 400 whose error is a
/// `request_body_encoding_*` one or says the Content-Encoding header was refused. Any
/// other 400 is about the request, which was read.
fn claude_compression_rejected(status: u16, body: &str) -> bool {
    if status == 415 {
        return true;
    }
    if status != 400 {
        return false;
    }
    let parsed: Value = serde_json::from_str(body.trim()).unwrap_or_default();
    let field = |error: &str, top: &str| {
        parsed["error"][error]
            .as_str()
            .or_else(|| parsed[top].as_str().filter(|kind| *kind != "error"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    };
    if [field("type", "type"), field("code", "code")].iter().any(|v| v.starts_with("request_body_encoding_")) {
        return true;
    }
    let message = if parsed.is_object() { field("message", "message") } else { body.to_ascii_lowercase() };
    if message.contains("request_body_encoding_") {
        return true;
    }
    let names_header = ["content-encoding", "content encoding"].iter().any(|needle| {
        message.match_indices(needle).any(|(at, _)| {
            let before = message[..at].trim_end_matches([' ', '\t', '\'', '"', ':', '(', '[']);
            ![
                "parameter",
                "param",
                "property",
                "field",
                "argument",
                "attribute",
                "key",
                "tool",
                "schema",
                "input",
                "name",
            ]
            .iter()
            .any(|noun| before.ends_with(noun))
        })
    });
    names_header
        && [
            "unsupported",
            "not supported",
            "not accepted",
            "not allowed",
            "unrecognized",
            "unknown",
            "invalid",
            "bad",
            "failed to decode",
            "failed to decompress",
            "cannot decode",
            "cannot decompress",
            "decompression",
            "corrupt",
            "malformed",
            "rejected",
            "disallowed",
        ]
        .iter()
        .any(|phrase| message.contains(phrase))
}

/// Whether `provider`'s endpoint refused the compressed body as such.
fn request_compression_rejected(provider: Provider, status: u16, body: &str) -> bool {
    match provider {
        Provider::Claude => claude_compression_rejected(status, body),
        _ => compression_rejected(status, body),
    }
}

/// Stops compressing what an endpoint confirmed it refuses: ChatGPT Codex for the rest of
/// the process, a Claude account's origin until `claude-request-compression` is turned on again.
fn latch_compression_off(app: &App, acct: &Account, url: &str) {
    match acct.provider {
        Provider::Claude => {
            app.claude_compression_rejected.lock().insert(claude_compression_key(acct, url));
        }
        _ => app.codex_compression_disabled.store(true, std::sync::atomic::Ordering::Relaxed),
    }
}

/// The Claude account an attempt went to, with the table of who made which advisor call.
type AdvisorTap = (Arc<crate::state::AdvisorOwners>, Arc<str>);

/// The Antigravity account an attempt went to, with the table of who emitted which `thoughtSignature`.
type AgSigTap = (Arc<crate::state::SignatureOwners>, Arc<str>);

/// Records the advisor calls a Claude response makes as the answering account's: a
/// streamed `content_block_start`, or the blocks of a whole message.
fn observe_advisor((owners, account): &AdvisorTap, value: &Value) {
    let blocks = match value["type"].as_str() {
        Some("content_block_start") => std::slice::from_ref(&value["content_block"]),
        Some("message") => value["content"].as_array().map(Vec::as_slice).unwrap_or_default(),
        _ => return,
    };
    for block in blocks {
        if let Some(id) = upstream::advisor_block_id(block) {
            owners.remember(id, account);
        }
    }
}

/// The same upstream value feeds accounting and sanitized cache diagnostics.
#[derive(Clone)]
struct WireTap {
    epoch: AttemptEpoch,
    usage: Option<crate::usage::capture::Capture>,
    diagnostics: crate::cache::DiagnosticObserver,
    advisor: Option<AdvisorTap>,
    ag_sig: Option<AgSigTap>,
}

impl WireTap {
    fn wire(&self, value: &Value) {
        if let Value::Array(items) = value {
            for item in items {
                self.wire(item);
            }
            return;
        }
        self.diagnostics.observe(value);
        if let Some(capture) = &self.usage {
            capture.wire(value);
        }
        if let Some(advisor) = &self.advisor {
            observe_advisor(advisor, value);
        }
        if let Some((owners, account)) = &self.ag_sig {
            for sig in crate::antigravity::extract_response_signatures(value) {
                owners.remember(&sig, account);
            }
        }
    }
}

// --------------------------------------------------------------------- tracker

/// Records the request in stats when finished (or dropped mid-stream).
pub struct Tracker {
    pub(crate) epoch: AttemptEpoch,
    // A model group can move to another model, with a new tracker for it.
    group_routes: Option<Arc<parking_lot::Mutex<Vec<RoutingAttempt>>>>,
    app: Arc<App>,
    log: RequestLog,
    started: Instant,
    attempt_started: Instant,
    prepared_ms: Option<u64>,
    headers_ms: Option<u64>,
    acct: Option<Arc<Account>>,
    /// Stream progress must outlive the suspended generator when its body is dropped.
    stream_usage: Usage,
    cache_diagnostics: crate::cache::DiagnosticObserver,
    stream_error: Option<(u16, String)>,
    limit_scope: Option<Box<LimitScope>>,
    stream_finished: bool,
    /// When generation started, for output speed: the first content or the start of
    /// reasoning, whichever came first. Reasoning may stream nothing a client sees.
    generation_ms: Option<u64>,
    /// A parser marked where reasoning began, so its tokens fall inside the timed span.
    /// Reasoning text alone doesn't count: a summary (Gemini, some Chat providers)
    /// can arrive only after the thinking it sums up.
    reasoning_start_seen: bool,
    /// Generation began with reasoning that arrived only whole (Claude redacted
    /// thinking), so its start is unknown and the call can't be timed.
    start_unknown: bool,
    /// When `bootstrap` saw the first reasoning start in the events it held back,
    /// for the tracker to use when it replays them.
    held_reasoning_at: Option<Instant>,
    load: Option<crate::accounts::RequestLoad>,
    /// The attempt's slot on its account (`max-concurrent-per-account`), until it ends.
    pub(crate) slot: Option<crate::accounts::ConcurrencyPermit>,
    done: bool,
    suppress_account_effects: bool,
    analytics: Option<crate::usage::capture::RequestUsage>,
    downstream: crate::diagnostics::Downstream,
    logical_final: bool,
    latency_context: Option<crate::latency::Context>,
    latency_model: Option<String>,
    batch_completeness: Option<&'static str>,
    /// Keeps the request on the dashboard's connected list until it ends.
    connected: Option<crate::addresses::Guard>,
    /// Set while a Claude account answers: its advisor calls are recorded as its own.
    advisor: Option<AdvisorTap>,
    /// Set while an Antigravity account answers: its `thoughtSignature`s are recorded as its own.
    ag_sig: Option<AgSigTap>,
}

impl Tracker {
    /// This request's id in the request log and journal.
    pub fn request_id(&self) -> u64 {
        self.log.id
    }

    /// The request failed for a reason of its own, not the account's: its failure is not
    /// counted against the account.
    pub fn not_the_accounts_failure(&mut self) {
        self.suppress_account_effects = true;
        self.log.account_id.clear();
    }

    pub fn new(app: &Arc<App>, client: Format, stream: bool, transport: &'static str, model: &str) -> Self {
        app.stats.active.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            app: app.clone(),
            epoch: AttemptEpoch::default(),
            group_routes: None,
            analytics: Some(crate::usage::capture::RequestUsage::new(app.usage.clone(), model)),
            downstream: crate::diagnostics::Downstream::current(),
            logical_final: true,
            batch_completeness: None,
            latency_context: None,
            latency_model: None,
            connected: None,
            advisor: None,
            ag_sig: None,
            started: Instant::now(),
            attempt_started: Instant::now(),
            prepared_ms: None,
            headers_ms: None,
            acct: None,
            stream_usage: Usage::default(),
            cache_diagnostics: crate::cache::DiagnosticObserver::default(),
            stream_error: None,
            limit_scope: None,
            stream_finished: false,
            generation_ms: None,
            reasoning_start_seen: false,
            start_unknown: false,
            held_reasoning_at: None,
            load: None,
            slot: None,
            done: false,
            suppress_account_effects: false,
            log: RequestLog {
                id: app.stats.next_id(),
                ts: Utc::now(),
                client: client.as_str(),
                client_app: None,
                client_version: None,
                unavailable: None,
                source: None,
                key: None,
                key_label: None,
                provider: String::new(),
                model: model.to_string(),
                account: String::new(),
                account_id: String::new(),
                session_id: None,
                session_source: None,
                routing_strategy: app.cfg().routing,
                routing_reason: None,
                routing_warning: None,
                routing_attempts: Vec::new(),
                cache_policy: None,
                cache_diagnostics: None,
                control_downgrades: Vec::new(),
                status: 0,
                latency_ms: 0,
                ttft_ms: None,
                speed: "standard",
                stream_ms: None,
                input_tokens: 0,
                output_tokens: 0,
                cache_tokens: 0,
                stream,
                transport,
                attempts: 0,
                chunks: 0,
                error: None,
                usage_completeness: "missing",
                failure_kind: None,
            },
        }
    }

    pub fn attempt(&mut self, acct: &Arc<Account>) {
        if let Some(c) = self.usage_tap() {
            self.app.stats.performance.lock().attempt(&c.snapshot(None, None, false), self.log.transport);
        }
        self.attempt_started = Instant::now();
        self.prepared_ms = None;
        self.headers_ms = None;
        // Only the attempt that answers is timed.
        self.generation_ms = None;
        self.reasoning_start_seen = false;
        self.start_unknown = false;
        self.held_reasoning_at = None;
        if let Some(a) = &mut self.analytics {
            a.attempt(acct);
        }
        // A whole-request attempt replaces an earlier chunked attempt's accounting;
        // those chunks already recorded their own usage.
        if self.log.chunks > 0 {
            self.log.chunks = 0;
            self.batch_completeness = None;
            self.stream_usage = Usage::default();
        }
        self.account_attempt(acct);
    }
    fn account_attempt(&mut self, acct: &Arc<Account>) {
        self.epoch = acct.attempt_epoch();
        self.suppress_account_effects = false;
        self.cache_diagnostics.reset();
        self.load = Some(crate::accounts::RequestLoad::new(acct));
        self.log.attempts += 1;
        self.log.provider = acct.provider.as_str().to_string();
        self.log.account = acct.label.clone();
        self.log.account_id = acct.id.clone();
        self.advisor = (acct.provider == Provider::Claude)
            .then(|| (self.app.advisor_owners.clone(), Arc::<str>::from(acct.id.as_str())));
        self.ag_sig = (acct.provider == Provider::Antigravity)
            .then(|| (self.app.ag_signatures.clone(), Arc::<str>::from(acct.id.as_str())));
        self.acct = Some(acct.clone());
    }

    pub fn embedding_attempt(&mut self, acct: &Arc<Account>) {
        // End an earlier whole-request attempt the way a normal retry would. Left
        // open, it would be finalized with this attempt's status and usage.
        if let Some(c) = self.usage_tap() {
            self.app.stats.performance.lock().attempt(&c.snapshot(None, None, false), self.log.transport);
        }
        if let Some(a) = &mut self.analytics {
            let _ = a.finish(None, None, false);
        }
        self.attempt_started = Instant::now();
        self.prepared_ms = None;
        self.headers_ms = None;
        self.account_attempt(acct);
        // Concurrent chunks own their individual provider load reservations.
        self.load = None;
    }

    /// A cached result names the account it came from without counting an
    /// attempt or a request against that account.
    pub fn cached(&mut self, acct: &Account) {
        self.log.provider = acct.provider.as_str().to_string();
        self.log.account = acct.label.clone();
        self.log.account_id = acct.id.clone();
    }
    pub fn embedding_child(
        &self,
        acct: &Arc<Account>,
        index: usize,
        model: &str,
    ) -> crate::usage::capture::RequestUsage {
        let mut child = self.analytics.as_ref().expect("unfinished tracker").fork();
        child.attempt(acct);
        if let Some(c) = child.tap() {
            c.metadata("embedding_chunk", index as u64);
            c.model(model);
        }
        child
    }
    pub fn requested_speed(&mut self, body: &Value) {
        if let Some(usage) = &mut self.analytics {
            usage.requested_speed(body);
        }
    }
    pub fn embedding_progress(&mut self, tokens: Option<u64>, estimated: bool) {
        self.log.chunks += 1;
        self.stream_usage.input += tokens.unwrap_or(0);
        let complete = tokens.is_some() && !estimated && self.batch_completeness != Some("partial");
        self.batch_completeness = Some(if complete { "complete" } else { "partial" });
    }

    /// Names the client program from its User-Agent, and the key and address it came
    /// with, for the dashboard.
    pub fn client_app(&mut self, headers: &HeaderMap) {
        self.log.client_app = client_app(headers);
        if let Some((client, version)) = crate::clients::version_of(headers) {
            self.log.client_app.get_or_insert(if client == crate::clients::CLAUDE_CODE {
                "Claude Code"
            } else {
                "Codex"
            });
            self.log.client_version = Some(version);
        }
        self.log.source = crate::source::Source::from_headers(headers);
        self.log.key = crate::usage::capture::client_id(headers).filter(|k| !k.is_empty()).map(String::from);
        self.log.key_label = self.log.key.as_deref().map(|k| crate::mgmt::client_label(&self.app.cfg(), k));
        if let Some(source) = &self.log.source {
            self.connected = Some(self.app.addresses.begin(self.log.key.as_deref().unwrap_or(""), source, false));
        }
        if let Some(a) = &mut self.analytics {
            a.client(headers);
            a.program(self.log.client_app);
            if crate::policy::named_client(&self.app.cfg(), headers).is_some() {
                a.track_limits(self.app.clients.clone());
            }
        }
    }

    pub fn session(&mut self, key: Option<&str>, source: Option<&'static str>, cfg: &crate::config::Config) {
        self.log.session_id = key.map(String::from);
        if let Some(a) = &mut self.analytics {
            a.session(key);
        }
        self.log.session_source = source;
        self.log.routing_strategy = cfg.routing;
        self.log.routing_warning = if !cfg.session_affinity {
            Some("affinity_disabled")
        } else {
            match source {
                None | Some("generated_response") => Some("missing_session_id"),
                Some(crate::affinity::INFERRED_SOURCE) => Some("inferred_session"),
                Some("websocket_connection") => Some("connection_only"),
                Some("previous_response_id") => Some("response_id_only"),
                _ => None,
            }
        };
        if self.log.routing_warning == Some("missing_session_id") {
            // Once per program and transport every ten minutes; the request log marks each one.
            let key = format!("session:{}:{}", self.log.client_app.unwrap_or("unknown"), self.log.transport);
            if crate::diagnostics::warn_once(&key, std::time::Duration::from_secs(600)) {
                tracing::warn!(
                    request_id = self.log.id,
                    transport = self.log.transport,
                    "request has no stable session identifier; send x-fusebox-session-id to preserve its subscription across requests (repeats are logged at debug for ten minutes)"
                );
            } else {
                tracing::debug!(
                    request_id = self.log.id,
                    transport = self.log.transport,
                    "request has no stable session identifier"
                );
            }
        }
    }

    pub fn selected(&mut self, selected: &crate::affinity::Selected) {
        self.latency_model = Some(selected.model.clone());
        // Preserve the initial allocation and any migration even if later retries reuse it.
        if self.log.routing_reason.is_none()
            || !matches!(selected.reason, "new_session" | "session_reused" | "retry_same")
        {
            self.log.routing_reason = Some(selected.reason);
        }
        self.log.routing_strategy = selected.strategy;
        Self::close_attempt(&mut self.log, self.attempt_started);
        self.log.routing_attempts.push(RoutingAttempt::selected(selected));
        self.attempt(&selected.account);
        if let Some(c) = self.usage_tap() {
            c.model(&selected.model);
            if let Some(route) = self.log.routing_attempts.last_mut() {
                route.attempt_id = c.attempt_id();
            }
        }
    }

    fn close_attempt(log: &mut RequestLog, started: Instant) {
        if log.attempts > 0
            && let Some(route) = log.routing_attempts.last_mut()
        {
            route.elapsed_ms.get_or_insert_with(|| started.elapsed().as_millis() as u64);
            if route.failure.is_none() {
                route.failure = route.status.and_then(|s| crate::diagnostics::failure_kind(s, None));
            }
        }
    }

    /// HTTP selects an account before taking a slot. A successful wait is
    /// part of client latency, not upstream performance. A timeout keeps the
    /// original timer, so the timeline still shows how long it waited.
    fn slot_ready(&mut self) {
        self.attempt_started = Instant::now();
        if let Some(attempt) = self.log.routing_attempts.last_mut() {
            attempt.started_at = Utc::now();
        }
    }

    /// Neither the slot nor the failed account's timer should span the retry delay.
    fn before_retry_wait(&mut self) {
        self.slot = None;
        Self::close_attempt(&mut self.log, self.attempt_started);
    }

    pub(crate) fn unavailable(&mut self, scope: &LimitScope) {
        self.log.unavailable = blocked_accounts(&self.app, &self.log.model, scope, &self.log.routing_attempts);
    }

    pub(crate) fn upstream(&mut self, destination: &'static str, transport: &'static str) {
        if let Some(attempt) = self.log.routing_attempts.last_mut() {
            attempt.destination = Some(destination);
            attempt.transport = Some(transport);
        }
    }

    pub(crate) fn attempt_result(&mut self, status: u16, failure: Option<&'static str>) {
        if let Some(attempt) = self.log.routing_attempts.last_mut() {
            attempt.status = Some(status);
            attempt.failure = failure;
        }
    }

    pub(crate) fn embedding_route(&mut self, acct: &Account, model: &str, url: &str) {
        self.log.routing_attempts.push(RoutingAttempt::new(acct, model));
        self.upstream(RoutingAttempt::destination(url), "http");
    }

    pub(crate) fn resume_routes(&mut self, recovery: &mut Recovery) {
        self.log.routing_attempts = std::mem::take(&mut recovery.routes);
    }

    /// The fallback's request panel shows how the turn reached HTTP, without
    /// changing the per-transport counters or billing an extra attempt.
    pub(crate) fn save_routes(&mut self, recovery: &mut Recovery) {
        if !self.done {
            Self::close_attempt(&mut self.log, self.attempt_started);
        }
        recovery.routes = std::mem::take(&mut self.log.routing_attempts);
    }

    pub fn cache_policy(&mut self, policy: crate::cache::Policy) {
        self.log.cache_policy = Some(policy);
    }

    pub(crate) fn latency_context(&mut self, context: Option<crate::latency::Context>) {
        self.latency_context = context;
    }

    pub(crate) fn usage_tap(&self) -> Option<crate::usage::capture::Capture> {
        self.analytics.as_ref().and_then(|a| a.tap())
    }
    fn wire_tap(&self) -> WireTap {
        WireTap {
            epoch: self.epoch,
            usage: self.usage_tap(),
            diagnostics: self.cache_diagnostics.clone(),
            advisor: self.advisor.clone(),
            ag_sig: self.ag_sig.clone(),
        }
    }
    pub(crate) fn observe_wire(&self, value: &Value) {
        self.wire_tap().wire(value);
    }
    pub(crate) fn diagnostic_failure(&self, failure: crate::diagnostics::Failure) {
        if let Some(c) = self.usage_tap() {
            c.failure(failure);
        }
    }
    fn observe_usage_text(&self, text: &str) {
        if let Some(c) = self.usage_tap() {
            c.text(text);
        }
    }

    /// Drops the tracker without recording a request.
    pub fn cancel(&mut self) {
        if !self.done {
            if let Some(a) = &mut self.analytics {
                let _ = a.finish(None, None, false);
            }
            self.done = true;
            self.load = None;
            self.app.stats.active.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn first_token(&mut self) {
        let now = Instant::now();
        if self.log.ttft_ms.is_none() {
            self.log.ttft_ms = Some(now.duration_since(self.started).as_millis() as u64);
        }
        if let Some(attempt) = self.log.routing_attempts.last_mut()
            && attempt.elapsed_ms.is_none()
        {
            attempt.ttft_ms.get_or_insert_with(|| now.duration_since(self.attempt_started).as_millis() as u64);
        }
        self.generation_started();
    }

    fn generation_started(&mut self) {
        self.generation_started_at(Instant::now());
    }

    fn generation_started_at(&mut self, at: Instant) {
        if self.generation_ms.is_none() {
            self.generation_ms = Some(at.saturating_duration_since(self.started).as_millis() as u64);
        }
    }

    /// When the timed span of a call that ends with `status` and `usage` starts, when
    /// it measures output speed: the call succeeded, and every output token it reports
    /// came after that start. Reasoning that was never streamed nor announced, or that
    /// came only whole before anything else, took time the span doesn't hold.
    fn speed_start(&self, status: u16, usage: &Usage) -> Option<u64> {
        let hidden = self.start_unknown || (usage.reasoning > 0 && !self.reasoning_start_seen);
        self.generation_ms.filter(|_| status < 400 && !hidden)
    }

    pub(crate) fn observe_stream_event(&mut self, event: &Event) {
        match event {
            Event::Usage(usage) => self.stream_usage.merge(usage),
            Event::Error { status, message } => {
                if *status == 403 && crate::devin::is_request_permission_denied(message) {
                    self.not_the_accounts_failure();
                }
                self.stream_error = Some((*status, message.clone()));
            }
            // A client may stop reading immediately after the terminal event. Keep
            // consuming while it reads, since Chat can send usage after its finish reason.
            Event::Finish(_) => self.stream_finished = true,
            Event::ReasoningStart => {
                self.reasoning_start_seen = true;
                // Held back by `bootstrap`, it began before this replay.
                let at = self.held_reasoning_at.take().unwrap_or_else(Instant::now);
                self.generation_started_at(at);
            }
            Event::RedactedReasoning(_) if self.generation_ms.is_none() => self.start_unknown = true,
            event if is_content(event) => self.first_token(),
            _ => {}
        }
    }

    fn finish_stream(&mut self) {
        if !self.stream_finished && self.stream_error.is_none() {
            self.observe_stream_event(&premature_end());
        }
        let usage = self.stream_usage.clone();
        match self.stream_error.take() {
            Some((status, message)) => self.finish(status, &usage, Some(message)),
            None => self.finish(200, &usage, None),
        }
    }

    fn observe_quota_value(&self, value: &Value) {
        if let Some(acct) = &self.acct {
            observe_quota_value(acct, self.epoch, &self.log.model, value);
        }
    }

    /// A native transport attempt failed before HTTP fallback; the logical request continues.
    pub(crate) fn finish_fallback(&mut self, status: u16, usage: &Usage, error: Option<String>) {
        self.logical_final = false;
        self.finish(status, usage, error);
    }

    pub fn finish(&mut self, status: u16, usage: &Usage, error: Option<String>) {
        if self.done {
            return;
        }
        self.done = true;
        self.log.cache_diagnostics = self.cache_diagnostics.snapshot();
        // The usage database times the call from this start; the request log keeps
        // the first content a client saw.
        let speed_start = self.speed_start(status, if self.log.chunks > 0 { &self.stream_usage } else { usage });
        // Read once: the usage record and the request log keep the same total.
        let latency_ms = self.started.elapsed().as_millis() as u64;
        if let Some(c) = self.usage_tap() {
            c.metadata("request_latency_ms", latency_ms);
            if let Some(start) = speed_start {
                c.metadata("request_ttft_ms", start);
            }
            if let Some(ms) = self.prepared_ms {
                c.metadata("prepare_ms", ms);
            }
            if let Some(ms) = self.headers_ms {
                c.metadata("headers_ms", ms);
            }
            c.metadata("transport_ws", u64::from(self.log.transport == "ws"));
            c.metadata("attempt_number", u64::from(self.log.attempts));
            c.metadata("control_downgrade_count", self.log.control_downgrades.len() as u64);
            if let Some(p) = &self.log.cache_policy {
                c.metadata("cache_requested", crate::cache::intent_code(p.requested));
                c.metadata("cache_applied", crate::cache::intent_code(p.applied));
                c.metadata("cache_downgraded", u64::from(p.downgrade_reason.is_some()));
            }
        }
        let failure = self.usage_tap().and_then(|c| c.failure_detail());
        let captured = self.analytics.as_mut().and_then(|a| a.finish(Some(status), Some(usage), self.logical_final));
        self.log.usage_completeness =
            self.batch_completeness.unwrap_or(match captured.as_ref().map(|o| o.completeness.as_str()) {
                Some("complete") => "complete",
                Some("partial") => "partial",
                _ => "missing",
            });
        self.log.failure_kind = if status == 499 {
            Some(self.downstream.kind())
        } else if status < 400 {
            None
        } else {
            failure.as_ref().map(|f| f.kind).or_else(|| crate::diagnostics::failure_kind(status, error.as_deref()))
        };
        self.load = None;
        self.slot = None;
        self.connected = None;
        let usage = if self.log.chunks > 0 { &self.stream_usage } else { usage };
        let (input, output, cache) = crate::state::usage_tokens(usage);
        // Keep a provider refusal even when the pool translated the final
        // answer (e.g. into a wait). A stream failure supersedes its 200 headers.
        if self.log.attempts > 0
            && let Some(attempt) = self.log.routing_attempts.last_mut()
            && (attempt.status.is_none() || (attempt.status.is_some_and(|s| s < 400) && status >= 400))
        {
            attempt.status = Some(status);
            attempt.failure = self.log.failure_kind;
        }
        Self::close_attempt(&mut self.log, self.attempt_started);
        if status >= 400
            && status != 499
            && self.log.unavailable.is_none()
            && let Some(scope) = &self.limit_scope
        {
            self.log.unavailable = blocked_accounts(&self.app, &self.log.model, scope, &self.log.routing_attempts);
        }
        if self.log.provider.is_empty()
            && let Some(provider) = self.log.unavailable.as_ref().and_then(|u| u.provider)
        {
            self.log.provider = provider.to_string();
        }
        if let Some(routes) = &self.group_routes {
            routes.lock().clone_from(&self.log.routing_attempts);
        }
        self.log.status = status;
        self.log.latency_ms = latency_ms;
        self.log.input_tokens = input;
        self.log.output_tokens = output;
        self.log.cache_tokens = cache;
        self.log.speed = captured.as_deref().map_or("standard", |o| o.speed().as_str());
        self.log.stream_ms = crate::usage::types::stream_ms(output, speed_start, self.log.latency_ms);
        self.log.error = error.map(|e| e.chars().take(400).collect());
        if !self.suppress_account_effects
            && let Some(a) = &self.acct
        {
            if let Some(message) = &self.log.error
                && names_a_limit(status)
                && quota_exhausted(a, &self.log.model, status, message)
            {
                mark_quota_exhausted(a, self.epoch, &self.log.model, &reqwest::header::HeaderMap::new(), message);
            }
            let mut st = a.state.lock();
            if status < 400
                && self.log.attempts == 1
                && self.log.routing_reason == Some("new_session")
                && captured.as_ref().is_some_and(|o| o.tokens.cache_read == Some(0))
                && let (Some(context), Some(ttft)) = (&self.latency_context, self.log.ttft_ms)
            {
                // Routing compares the resolved upstream name, which may differ
                // from the provider's reported snapshot name.
                let model = self.latency_model.as_ref().unwrap_or(&self.log.model).clone();
                crate::latency::record(&mut st.latency, (model, context.clone()), ttft);
            }
            st.counters.record(&self.log);
            st.last_used = Some(Utc::now());
        }
        {
            let mut performance = self.app.stats.performance.lock();
            if let Some(o) = &captured {
                performance.attempt(o, self.log.transport);
            }
            performance.request(&self.log, captured.as_deref(), self.prepared_ms, self.headers_ms);
        }
        self.app.stats.record(&self.log);
        crate::diagnostics::record(&self.log, captured.as_deref(), failure.as_ref());
        if self.logical_final
            && let Some(store) = &self.app.usage
        {
            store.record_request(&self.log, captured.as_deref());
        }
        // Queue both records before shutdown can see zero outstanding requests.
        drop(captured);
        self.app.stats.active.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        self.app.broadcast("request", &self.log);
    }
}

/// The error of a request Fusebox ended because it was stopping.
pub const STOPPED: &str = "Fusebox stopped before the answer was complete";

impl Drop for Tracker {
    fn drop(&mut self) {
        if !self.done {
            if self.stream_finished || self.stream_error.is_some() {
                self.finish_stream();
            } else {
                let usage = self.stream_usage.clone();
                // Fusebox ended it, at shutdown: the client didn't leave.
                let error = if self.app.cutoff.is_cancelled() {
                    self.downstream.set("server_shutdown");
                    STOPPED
                } else {
                    "client disconnected"
                };
                self.finish(499, &usage, Some(error.into()));
            }
        }
    }
}

/// The client program behind a request, when its headers say so. Unknown agents stay unnamed.
pub fn client_app(headers: &HeaderMap) -> Option<&'static str> {
    let get = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or_default().to_ascii_lowercase();
    let (agent, originator) = (get("user-agent"), get("originator"));
    let has = |s: &str| agent.contains(s);
    Some(if has("claude-cli") || has("claude-code") {
        "Claude Code"
    } else if originator.starts_with("codex")
        || agent.starts_with("codex")
        || originator == "@agentclientprotocol/codex-acp"
        || agent.starts_with("@agentclientprotocol/codex-acp/")
    {
        "Codex"
    } else if has("geminicli") || has("gemini-cli") {
        "Gemini CLI"
    } else if agent.starts_with("openai/") {
        "OpenAI SDK"
    } else if agent.starts_with("anthropic/") {
        "Anthropic SDK"
    } else if agent.starts_with("curl/") {
        "curl"
    } else {
        return None;
    })
}

// -------------------------------------------------------------------- pipeline

fn error_reply(format: Format, status: u16, msg: &str) -> Reply {
    Reply::Error(status, formats::error_body(format, status, msg))
}

/// Pulls a human readable message out of an upstream error body.
pub fn error_message(body: &str) -> String {
    let mut stripped = None;
    if let Ok(mut v) = serde_json::from_str::<Value>(body) {
        let e = if v["error"].is_object() { &v["error"] } else { &v };
        for k in ["message", "detail", "error_description"] {
            if let Some(m) = e[k].as_str() {
                return m.to_string();
            }
        }
        if let Some(m) = v["error"].as_str() {
            return m.to_string();
        }
        // A body shown whole never shows what rides in it for `server::reply`.
        if let Some(object) = v.as_object_mut().filter(|o| o.keys().any(|k| k.starts_with(PRIVATE_KEYS))) {
            object.retain(|k, _| !k.starts_with(PRIVATE_KEYS));
            stripped = Some(v.to_string());
        }
    }
    let t = stripped.as_deref().unwrap_or(body).trim();
    if t.is_empty() { "upstream error".into() } else { t.chars().take(500).collect() }
}

/// When the upstream told us its quota resets.
pub(crate) fn reset_after(headers: &reqwest::header::HeaderMap, body: &str) -> Option<chrono::DateTime<Utc>> {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string());
    if let Some(ra) = h("retry-after") {
        if let Ok(s) = ra.parse::<i64>() {
            return Some(Utc::now() + Duration::seconds(s.clamp(1, 6 * 3600)));
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(&ra) {
            let t = dt.with_timezone(&Utc);
            if t > Utc::now() {
                return Some(t.min(Utc::now() + Duration::hours(6)));
            }
        }
    }
    // The reset of Claude's representative limit, unless that limit is the paid overage:
    // its reset is the monthly billing boundary, not the subscription window's. A reset
    // equal to the overage reset is that boundary too, whatever the claim says.
    let overage =
        h("anthropic-ratelimit-unified-representative-claim").is_some_and(|c| c.eq_ignore_ascii_case("overage"));
    if !overage
        && !claude_reset_is_overage_boundary(headers)
        && let Some(ts) = h("anthropic-ratelimit-unified-reset").and_then(|s| s.parse::<i64>().ok())
    {
        // No subscription window is longer than a week.
        return chrono::DateTime::from_timestamp(ts, 0).map(|t| t.min(Utc::now() + Duration::days(7)));
    }
    let parsed: Value = serde_json::from_str(body).ok()?;
    let v = match parsed.as_array().and_then(|a| a.first()) {
        Some(first) => first,
        None => &parsed,
    };
    let e = if v["response"]["error"].is_object() {
        &v["response"]["error"]
    } else if v["error"].is_object() {
        &v["error"]
    } else {
        v
    };
    if let Some(s) = e["resets_in_seconds"].as_i64().or_else(|| v["resets_in_seconds"].as_i64()) {
        return Some(Utc::now() + Duration::seconds(s.max(1)));
    }
    if let Some(t) = e["resets_at"]
        .as_i64()
        .or_else(|| e["reset_at"].as_i64())
        .or_else(|| v["resets_at"].as_i64())
        .or_else(|| v["reset_at"].as_i64())
    {
        return chrono::DateTime::from_timestamp(t, 0);
    }
    if let Some(ts) = e["resets_at"]
        .as_str()
        .or_else(|| e["reset_at"].as_str())
        .or_else(|| v["resets_at"].as_str())
        .or_else(|| v["reset_at"].as_str())
        && let Ok(t) = chrono::DateTime::parse_from_rfc3339(ts)
    {
        return Some(t.with_timezone(&Utc));
    }
    // Google: check structured RetryInfo (`retryDelay` / `retry_delay`) and ErrorInfo
    // (`metadata.quotaResetDelay` / `quotaResetTimeStamp`) first so prose never overrides them.
    let max_delay_ms: i64 = Duration::days(7).num_milliseconds();
    let clamp_delay = |ms: i64| Utc::now() + Duration::milliseconds(ms.clamp(1000, max_delay_ms));
    let details = e["details"].as_array();
    for d in details.into_iter().flatten() {
        if let Some(ms) = parse_google_retry_delay(&d["retryDelay"])
            .or_else(|| parse_google_retry_delay(&d["retry_delay"]))
            .or_else(|| d["metadata"]["quotaResetDelay"].as_str().and_then(parse_google_duration_ms))
        {
            return Some(clamp_delay(ms));
        }
        if let Some(ts) = d["metadata"]["quotaResetTimeStamp"].as_str()
            && let Ok(t) = chrono::DateTime::parse_from_rfc3339(ts)
        {
            return Some(t.with_timezone(&Utc));
        }
    }
    // Fall back to LocalizedMessage / error message prose `"resets in ..."` / `"reset after ..."`.
    for d in details.into_iter().flatten() {
        if d["@type"].as_str().is_some_and(|t| t.ends_with("LocalizedMessage"))
            && let Some(ms) = d["message"].as_str().and_then(parse_reset_phrase_ms)
        {
            return Some(clamp_delay(ms));
        }
    }
    if let Some(ms) = e["message"].as_str().and_then(parse_reset_phrase_ms) {
        return Some(clamp_delay(ms));
    }
    None
}

/// Parses a Google RetryInfo duration as either a string (`"0s"`, `"3.5s"`, `"1h2m3s"`) or a
/// protobuf Duration object (`{"seconds": 3, "nanos": 500000000}`). Clamps overflow to 7 days.
fn parse_google_retry_delay(v: &Value) -> Option<i64> {
    if let Some(s) = v.as_str() {
        return parse_google_duration_ms(s);
    }
    let obj = v.as_object()?;
    let has_secs = obj.contains_key("seconds");
    let has_nanos = obj.contains_key("nanos");
    if !has_secs && !has_nanos {
        return None;
    }
    let secs = obj
        .get("seconds")
        .map(|s| s.as_i64().or_else(|| s.as_str().and_then(|t| t.parse::<i64>().ok())))
        .unwrap_or(Some(0))?;
    let nanos = obj.get("nanos").map(Value::as_i64).unwrap_or(Some(0))?;
    if secs < 0 || nanos < 0 {
        return None;
    }
    let max_ms = Duration::days(7).num_milliseconds();
    let total = secs.saturating_mul(1000).saturating_add(nanos / 1_000_000);
    Some(total.min(max_ms))
}

/// Parses a compact Go/Google duration string like `"0s"`, `"3.5s"`, `"500ms"`, `"1h2m3s"`, `"2d4h"`.
/// Zero (`"0s"`) parses as `Some(0)` so callers clamp it to the 1 s floor instead of falling back.
fn parse_google_duration_ms(raw: &str) -> Option<i64> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s.starts_with('-') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total_ms: f64 = 0.0;
    let mut matched = false;
    while i < bytes.len() {
        let num_start = i;
        let mut saw_dot = false;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || (!saw_dot && bytes[i] == b'.')) {
            if bytes[i] == b'.' {
                saw_dot = true;
            }
            i += 1;
        }
        if i == num_start {
            return None;
        }
        let val: f64 = s[num_start..i].parse().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let mult = match &s[unit_start..i] {
            "ms" => 1.0,
            "s" => 1_000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            "d" => 86_400_000.0,
            _ => return None,
        };
        total_ms += val * mult;
        matched = true;
    }
    if !matched || !total_ms.is_finite() || total_ms < 0.0 {
        return None;
    }
    Some(total_ms.min((Duration::days(7).num_milliseconds()) as f64) as i64)
}

/// Extracts a reset duration from Google quota error text like
/// `"Your quota will reset after 2h15m30s."` or `"resets in 45s"`.
fn parse_reset_phrase_ms(text: &str) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    for marker in ["reset after ", "resets after ", "resets in ", "reset in "] {
        let mut offset = 0;
        while let Some(rel) = lower[offset..].find(marker) {
            let start = offset + rel + marker.len();
            let tail = lower[start..].trim_start();
            let end = tail.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.')).unwrap_or(tail.len());
            let token = tail[..end].trim_end_matches('.');
            if let Some(ms) = parse_google_duration_ms(token) {
                return Some(ms);
            }
            offset = start;
        }
    }
    None
}

/// Anthropic's `unified-reset` is the paid overage's monthly billing boundary when it
/// equals `unified-overage-reset`, whichever limit the refusal names.
fn claude_reset_is_overage_boundary(headers: &reqwest::header::HeaderMap) -> bool {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty());
    let at = |n: &str| h(n).and_then(|s| s.parse::<f64>().ok()).map(|t| t as i64);
    at("anthropic-ratelimit-unified-reset")
        .is_some_and(|reset| at("anthropic-ratelimit-unified-overage-reset") == Some(reset))
}

/// The status Anthropic gives one of a subscription's limits (`5h`, `7d`, `7d_oi`), lowercased.
fn claude_limit_status(headers: &reqwest::header::HeaderMap, limit: &str) -> Option<String> {
    let name = format!("anthropic-ratelimit-unified-{limit}-status");
    headers
        .get(name.as_str())
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// Whether a Claude refusal says the five-hour or a weekly subscription window is spent:
/// by that window's own status, or by the overall status naming it.
fn claude_window_rejected(headers: &reqwest::header::HeaderMap) -> bool {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_ascii_lowercase());
    claude_five_hour_or_weekly_rejected(headers)
        || (h("anthropic-ratelimit-unified-status").as_deref() == Some("rejected")
            && h("anthropic-ratelimit-unified-representative-claim").is_some_and(|claim| {
                matches!(claim.as_str(), "five_hour" | "seven_day" | "seven_day_opus" | "seven_day_sonnet")
            }))
}

/// The longest any Claude limit keeps a model away: a week, and an hour's leeway.
fn claude_limit_cap() -> chrono::DateTime<Utc> {
    Utc::now() + Duration::days(7) + Duration::hours(1)
}

/// The longest Retry-After a per-minute Claude limit (requests, input or output tokens
/// per minute) is taken at its word for.
const CLAUDE_PER_MINUTE_RETRY: i64 = 120;

/// A Claude 429 from a per-minute limit (requests, input or output tokens per minute):
/// a Retry-After of at most two minutes while neither subscription window refused. The
/// model waits that long and no longer: `unified-reset` names a window's reset, hours
/// away, which this refusal doesn't concern.
fn claude_per_minute_until(
    provider: Provider,
    headers: &reqwest::header::HeaderMap,
    body: &str,
) -> Option<chrono::DateTime<Utc>> {
    if provider != Provider::Claude || claude_five_hour_or_weekly_rejected(headers) {
        return None;
    }
    let retry = headers.get("retry-after")?.to_str().ok()?.trim().parse::<f64>().ok()?;
    if !(retry > 0.0 && retry <= CLAUDE_PER_MINUTE_RETRY as f64) {
        return None;
    }
    let parsed: Value = serde_json::from_str(body).unwrap_or_default();
    let message = parsed["error"]["message"].as_str().unwrap_or_default().to_ascii_lowercase();
    // Anthropic says so ("would exceed the requests per minute rate limit"), or nothing
    // says a subscription limit refused it.
    let per_minute = parsed["error"]["type"] == "rate_limit_error" && message.contains("per minute");
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_ascii_lowercase());
    let unified_rejected = h("anthropic-ratelimit-unified-status").as_deref() == Some("rejected");
    (per_minute || (!unified_rejected && !claude_window_rejected(headers)))
        .then(|| Utc::now() + Duration::milliseconds((retry * 1000.0).ceil() as i64))
}

/// The five-hour or weekly window's own status says it refused.
fn claude_five_hour_or_weekly_rejected(headers: &reqwest::header::HeaderMap) -> bool {
    ["5h", "7d"].iter().any(|limit| claude_limit_status(headers, limit).as_deref() == Some("rejected"))
}

/// The Fable weekly limit (`7d_oi` / `seven_day_overage_included`) itself refused, or
/// the overall status is rejected and names it.
fn claude_fable_weekly_rejected(headers: &reqwest::header::HeaderMap) -> bool {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_ascii_lowercase());
    claude_limit_status(headers, "7d_oi").as_deref() == Some("rejected")
        || (h("anthropic-ratelimit-unified-status").as_deref() == Some("rejected")
            && h("anthropic-ratelimit-unified-representative-claim")
                .is_some_and(|claim| matches!(claim.as_str(), "seven_day_overage_included" | "7d_oi")))
}

/// A Claude subscription's 429 from its Fable weekly limit (`7d_oi`, which Anthropic
/// names `seven_day_overage_included`) alone, while the five-hour and weekly windows still
/// allow: only the requested model sits out, until that limit resets.
fn claude_fable_weekly_until(acct: &Account, headers: &reqwest::header::HeaderMap) -> Option<chrono::DateTime<Utc>> {
    if acct.provider != Provider::Claude || !acct.is_oauth() || claude_window_rejected(headers) {
        return None;
    }
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_ascii_lowercase());
    let allowed = |limit| claude_limit_status(headers, limit).is_some_and(|s| s == "allowed" || s == "allowed_warning");
    if !claude_fable_weekly_rejected(headers) || !(allowed("5h") || allowed("7d")) {
        return None;
    }
    let at = |n: &str| {
        h(n).and_then(|s| s.parse::<f64>().ok())
            .and_then(|t| chrono::DateTime::from_timestamp(t as i64, 0))
            .filter(|t| *t > Utc::now())
    };
    let resets = at("anthropic-ratelimit-unified-7d_oi-reset")
        .or_else(|| at("anthropic-ratelimit-unified-reset").filter(|_| !claude_reset_is_overage_boundary(headers)));
    Some(resets.unwrap_or_else(|| Utc::now() + Duration::minutes(5)).min(claude_limit_cap()))
}

/// A Claude subscription's 429 for a fast-mode request (`speed: "fast"`, sent because
/// `claude-subscription-fast-mode` is on) while neither subscription window refused: fast
/// mode's usage credits ran short, which concerns this request alone. Anthropic's answer
/// goes to the client as it is; no account or model pauses and no other account is tried.
fn claude_fast_refusal(
    acct: &Account,
    model: &str,
    cfg: &crate::config::Config,
    fast: bool,
    status: u16,
    headers: &reqwest::header::HeaderMap,
) -> bool {
    status == 429
        && fast
        && cfg.claude_subscription_fast_mode
        && acct.provider == Provider::Claude
        && acct.is_oauth()
        && !claude_window_rejected(headers)
        && !claude_fable_weekly_rejected(headers)
        && acct.exhausted_until(model).is_none()
}

/// A failure worth retrying on the same account, and how long to wait first:
/// capacity errors (Google's "No capacity available", Codex "at capacity") and
/// rate limits that reset within seconds. Real quota exhaustion is not one of them.
fn soft_failure(
    provider: Provider,
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: &str,
) -> Option<std::time::Duration> {
    let short = |until: chrono::DateTime<Utc>| {
        let secs = (until - Utc::now()).num_milliseconds().max(0) as u64;
        (secs <= 10_000).then(|| std::time::Duration::from_millis(secs))
    };
    match status {
        // Not 504/524: the provider may still be generating, so it is answered, not repeated.
        500 | 502 | 503 | 529 => Some(std::time::Duration::ZERO),
        429 => {
            if body.contains("QUOTA_EXHAUSTED") {
                return None;
            }
            if at_capacity(status, body) {
                // A longer wait is not sat out on the same account (`long_capacity_wait`).
                return match reset_after(headers, body) {
                    Some(until) => short(until),
                    None => Some(std::time::Duration::ZERO),
                };
            }
            match reset_after(headers, body) {
                Some(until) => short(until),
                // Google answers bursts with a bare RESOURCE_EXHAUSTED while quota is left.
                None if matches!(provider, Provider::Antigravity | Provider::Gemini | Provider::Vertex) => {
                    Some(std::time::Duration::ZERO)
                }
                None => None,
            }
        }
        _ => None,
    }
}

/// Anthropic says it is overloaded (529 `overloaded_error`), over HTTP or inside a
/// stream. Such bursts hit a model on every account at once and pass within seconds to
/// minutes, so the same account is asked again for longer than for other blips: moving
/// on would only lose the prompt cache, and with one account the request would fail at
/// once. Other providers' capacity errors keep their own handling.
fn overloaded(status: u16, text: &str) -> bool {
    !ambiguous_upstream_status(status) && (status == 529 || (status >= 500 && text.contains("overloaded_error")))
}

/// Waits before each retry of an overloaded account, about 30 s in all; jittered so
/// sessions refused together don't come back together.
const OVERLOAD_WAITS_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 15_000];

/// How long to wait before asking an overloaded account again after `tries` retries,
/// or `None` once the overload has outlasted them.
fn overload_wait(tries: u32) -> Option<std::time::Duration> {
    let base = *OVERLOAD_WAITS_MS.get(tries as usize)?;
    // Tests wait a thousandth as long.
    let base = if cfg!(test) { base / 1_000 } else { base };
    let jitter = base / 5;
    let spread = rand::random::<u64>() % (2 * jitter + 1);
    Some(std::time::Duration::from_millis(base - jitter + spread))
}

fn xai_free_usage_exhausted(provider: Provider, body: &str) -> bool {
    if provider != Provider::Xai {
        return false;
    }
    let b = body.to_ascii_lowercase();
    b.contains("free-usage-exhausted") || b.contains("included free usage")
}

/// A 429 is also used for burst limits. Move a pinned task only when quota
/// headers or an explicit provider error confirm subscription exhaustion.
pub fn quota_exhausted(acct: &Account, model: &str, status: u16, body: &str) -> bool {
    // A refused token is a problem of its own, whatever the quota.
    if status != 401 && acct.exhausted_until(model).is_some() {
        return true;
    }
    if !names_a_limit(status) {
        return false;
    }
    if status == 429 && xai_free_usage_exhausted(acct.provider, body) {
        return true;
    }
    let b = body.to_ascii_lowercase();
    [
        "quota_exhausted",
        "quota_exceeded",
        "insufficient_quota",
        "usage_limit_reached",
        "usage limit reached",
        "hit your usage limit",
        "hit your chatgpt usage limit",
        "reached your usage limit",
        "weekly limit",
        "weekly usage",
        "credit_balance_exhausted",
        "subscription_sharing_usage_limit_exceeded",
        "credit balance is too low",
        "credits exhausted",
        "quota has been exhausted",
    ]
    .iter()
    .any(|s| b.contains(s))
}

/// Whether an answer with this status can say how long a limit lasts. Any other failure of
/// an account whose quota is spent is taken for that (`quota_exhausted`), but its
/// Retry-After, say an overloaded server's, is no wait for the quota.
pub fn names_a_limit(status: u16) -> bool {
    matches!(status, 402 | 429)
}

/// Codex answers "Codex is at capacity, please try again later" with a 429 when OpenAI
/// is short of servers, or limits turns with `turn_rate_limit_exceeded`. Like a 529 it
/// says nothing about the subscription, so it is retried and shown but pauses no model:
/// a pause would turn away working sessions. The code counts even when the message
/// doesn't say "at capacity".
pub fn at_capacity(status: u16, body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    status == 429 && ["at capacity", "overloaded", "turn_rate_limit_exceeded"].iter().any(|s| b.contains(s))
}

/// A capacity shortage whose own wait is too long to sit out on the same account (over
/// the ten seconds `soft_failure` waits): the request moves on to another account at
/// once. Codex's turn limit names waits of several minutes, and retries within them fail.
fn long_capacity_wait(status: u16, headers: &reqwest::header::HeaderMap, body: &str) -> bool {
    at_capacity(status, body)
        && reset_after(headers, body).is_some_and(|until| until - Utc::now() > Duration::seconds(10))
}

/// The longest wait a capacity shortage passes on to a client left without an account,
/// so it sits out only this turn.
const CAPACITY_WAIT_LIMIT: u64 = 600;
/// The longest pause a dry pool advertises as Retry-After. Clients sleep through whatever
/// they are told, and Claude Code may give up past a minute.
const ADVERTISED_WAIT_LIMIT: u64 = 60;

/// The Retry-After a capacity shortage passes on to the client, if the provider named one.
fn capacity_retry_after(status: u16, headers: &reqwest::header::HeaderMap, body: &str) -> Option<u64> {
    let until = reset_after(headers, body).filter(|_| at_capacity(status, body))?;
    Some(seconds_until(until).min(CAPACITY_WAIT_LIMIT))
}

/// Whole seconds until `until`, rounded up, at least one.
fn seconds_until(until: chrono::DateTime<Utc>) -> u64 {
    ((until - Utc::now()).num_milliseconds().max(1) as u64).div_ceil(1000)
}

fn antigravity_tos_pause_message(until: chrono::DateTime<Utc>) -> String {
    format!(
        "Antigravity direct-proxy accounts are paused for {}s after a Google Terms of Service violation",
        seconds_until(until)
    )
}

/// Which limit refused a Claude request, for the journal: the five-hour or weekly window,
/// paid overage, or fast mode without usage credits. It logs the rate-limit headers, the
/// error type and which known phrases the message uses, never the message itself.
pub(crate) fn log_claude_refusal(
    request_id: u64,
    acct: &Account,
    status: u16,
    fast: bool,
    headers: &reqwest::header::HeaderMap,
    body: &str,
) {
    let parsed: Value = serde_json::from_str(body).unwrap_or_default();
    let error_type = parsed["error"]["type"].as_str().filter(|t| plain_value(t)).unwrap_or("unknown");
    let message = error_message(body).to_ascii_lowercase();
    let mentions: Vec<&str> = [
        ("fast mode", "fast_mode"),
        ("speed", "speed"),
        ("usage credits", "usage_credits"),
        ("extra usage", "extra_usage"),
        ("overage", "overage"),
    ]
    .into_iter()
    .filter(|(phrase, _)| message.contains(phrase))
    .map(|(_, mention)| mention)
    .collect();
    tracing::info!(request_id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)), status, fast,
        error_type = %error_type, mentions = %mentions.join(","), limits = %claude_limit_headers(headers), "Claude refusal");
}

/// Claude's rate-limit headers, as sorted `name=value` pairs for the log. A value other
/// than a short plain token (a number, status, time or reason code) is `redacted`.
fn claude_limit_headers(headers: &reqwest::header::HeaderMap) -> String {
    let mut pairs: Vec<String> = headers
        .iter()
        .filter(|(name, _)| {
            let name = name.as_str();
            name.len() <= 80
                && (name.starts_with("anthropic-ratelimit-") || name == "retry-after" || name == "x-should-retry")
        })
        .map(|(name, value)| {
            let value = value.to_str().ok().filter(|v| plain_value(v)).unwrap_or("redacted");
            format!("{name}={value}")
        })
        .collect();
    pairs.sort();
    pairs.join(" ")
}

/// A short token safe to log: letters, digits and `._:+-`, at most 64 bytes.
fn plain_value(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:+-".contains(&b))
}

/// The provider's own Retry-After in seconds, for logs.
fn upstream_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers.get("retry-after")?.to_str().ok()?.trim().parse().ok()
}

/// `Reply::Error` has no headers, so a Retry-After rides in the error body under this key
/// until `server::reply` turns it into the header. No client sees the key.
const RETRY_AFTER_KEY: &str = "__fusebox_retry_after";
/// What every such key starts with.
const PRIVATE_KEYS: &str = "__fusebox_";

pub(crate) fn with_retry_after(mut body: Value, seconds: u64) -> Value {
    if let Some(object) = body.as_object_mut() {
        object.insert(RETRY_AFTER_KEY.into(), seconds.into());
    }
    body
}

/// Takes the Retry-After an error reply carries out of its body.
pub fn take_retry_after(body: &mut Value) -> Option<u64> {
    body.as_object_mut()?.remove(RETRY_AFTER_KEY)?.as_u64()
}

/// The Retry-After an error body carries for its client, without removing it.
pub fn retry_after_of(body: &Value) -> Option<u64> {
    body.get(RETRY_AFTER_KEY)?.as_u64()
}

/// The limit headers of an error reply ride in its body under this key, as the Retry-After
/// does, until `server::reply` sets them. No client sees the key.
const LIMIT_HEADERS_KEY: &str = "__fusebox_limit_headers";

/// Names the spent subscription limit as Anthropic's own 429 does. Claude Code tells a
/// usage limit from a server-side one by these headers: with them it says "You've hit
/// your 5-hour limit · resets 3pm" and reports the reset to whatever drives it, which can
/// then resume by itself. It reads them only from a server it takes for Claude or for a
/// gateway, which is what `server::GATEWAY_KEY_PREFIX` is for; with a plain key it shows
/// the message as an API error. Nothing is said about paid overage, which Fusebox doesn't
/// know.
fn with_limit_headers(mut body: Value, claim: &str, resets: chrono::DateTime<Utc>) -> Value {
    if let Some(object) = body.as_object_mut() {
        let headers = json!({
            "anthropic-ratelimit-unified-status": "rejected",
            "anthropic-ratelimit-unified-representative-claim": claim,
            "anthropic-ratelimit-unified-reset": resets.timestamp().to_string(),
        });
        object.insert(LIMIT_HEADERS_KEY.into(), headers);
    }
    body
}

/// The subscription limit a Claude refusal names as the one it enforces, by Anthropic's
/// name for it, and when Anthropic says it resets. A pause can end sooner (a Retry-After
/// counts for six hours at most), so the reset is kept apart from it. Paid overage is no
/// such limit: its reset is the billing month's, which pauses nothing.
fn claimed_limit(
    acct: &Account,
    headers: &reqwest::header::HeaderMap,
) -> Option<(&'static str, chrono::DateTime<Utc>)> {
    if acct.provider != Provider::Claude || !acct.is_oauth() {
        return None;
    }
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(str::trim);
    if h("anthropic-ratelimit-unified-status") != Some("rejected") {
        return None;
    }
    let named = h("anthropic-ratelimit-unified-representative-claim")?;
    let claim = ["five_hour", "seven_day", "seven_day_opus", "seven_day_sonnet", "seven_day_overage_included"]
        .into_iter()
        .find(|known| named.eq_ignore_ascii_case(known))?;
    if claude_reset_is_overage_boundary(headers) {
        return None;
    }
    let resets = h("anthropic-ratelimit-unified-reset")?.parse::<i64>().ok()?;
    let resets = chrono::DateTime::from_timestamp(resets, 0).filter(|at| *at > Utc::now())?;
    Some((claim, resets))
}

/// Takes the limit headers an error reply carries out of its body.
pub fn take_limit_headers(body: &mut Value) -> Vec<(String, String)> {
    let Some(Value::Object(headers)) = body.as_object_mut().and_then(|object| object.remove(LIMIT_HEADERS_KEY)) else {
        return Vec::new();
    };
    headers.into_iter().filter_map(|(name, value)| Some((name, value.as_str()?.to_string()))).collect()
}

/// Anthropic answers an API key whose prepaid credit ran out with a 400. Only adding
/// credit fixes it, so the key sits out (`refuse`). Subscriptions are left alone: the same
/// text was seen on them with an unclear cause, and a usage reading would undo the pause.
fn credit_exhausted(acct: &Account, status: u16, message: &str) -> bool {
    acct.provider == Provider::Claude
        && !acct.is_oauth()
        && status == 400
        && message.trim_start().to_ascii_lowercase().starts_with("your credit balance is too low")
}

/// ChatGPT refuses this payload as sent. Only a 502 with undeclared search
/// history permits a corrected retry. Other refusals leave the account alone.
pub(crate) fn protection_refused(provider: Provider, status: u16, message: &str) -> bool {
    provider == Provider::Codex
        && (500..600).contains(&status)
        && !ambiguous_upstream_status(status)
        && message.to_ascii_lowercase().contains("response protection is unavailable")
}

/// Inspect the actual wire body only on rejection. This also covers lazy
/// passthrough input and avoids changing the original for any other account.
async fn search_replay(prepared: &WireRequest, status: u16, budget: &mut RetryBudget) -> Option<Arc<WireRequest>> {
    if status != 502 || budget.recovery.search_retried || !budget.available() {
        return None;
    }
    let bytes = if prepared.compressed {
        decompress_codex_zstd(prepared.payload.clone()).await.ok()?
    } else {
        prepared.payload.clone()
    };
    let mut body: Value = serde_json::from_slice(&bytes).ok()?;
    if !upstream::repair_search_replay(&mut body) {
        return None;
    }
    let mut retry = prepared.clone();
    retry.payload = serde_json::to_vec(&body).ok()?.into();
    if retry.compressed {
        retry.payload = compress_codex_zstd(retry.payload).await.ok()?;
    }
    budget.recovery.search_retried = true;
    Some(Arc::new(retry))
}

/// What keeps every account for a model away, judged by the one back first.
enum Dry {
    /// A refusal only the owner can fix, to give again: status and message.
    Refused(u16, String),
    /// A rate limit, spent quota or a quota check, until then: when an account is really
    /// back, which is after its pause when its limit resets later. With Anthropic's name
    /// for the limit when a Claude subscription's limit is what the wait is for.
    Limit(chrono::DateTime<Utc>, Option<&'static str>),
    /// A stalled upstream, until then: no rate limit, but a short wait worth telling.
    Stalled(chrono::DateTime<Utc>),
    /// Anything else, such as a sign-in or permission pause: not a wait to advertise.
    Other,
}

/// Which accounts could answer a retry, including those just tried. A
/// pinned probe or a session that may never move can only wait for its own.
#[derive(Default)]
pub(crate) struct LimitScope {
    pub(crate) only: Option<crate::accounts::Only>,
    pub(crate) exclude: Vec<String>,
    pub(crate) codex_client: bool,
    pub(crate) session: Option<String>,
    pub(crate) pinned: Option<String>,
}

impl LimitScope {
    fn for_call(
        call: &Call,
        only: Option<&crate::accounts::Only>,
        excluded: &[String],
        budget: &RetryBudget,
        codex_client: bool,
    ) -> Self {
        Self {
            only: only.cloned(),
            exclude: excluded.iter().chain(&budget.skipped).cloned().collect(),
            codex_client,
            session: call.session.as_ref().filter(|_| call.session_source != Some("generated_response")).cloned(),
            pinned: call.pinned_account.as_ref().map(|a| a.id.clone()),
        }
    }
}

/// Only accounts that could serve this route. Keep the distinction between an
/// exhausted retry budget and every account being blocked. Sign-in holds and
/// concurrency limits have no predictable recovery time.
fn blocked_accounts(
    app: &App,
    model: &str,
    scope: &LimitScope,
    attempts: &[RoutingAttempt],
) -> Option<crate::state::Unavailable> {
    let cfg = app.cfg();
    let only = scope.only.as_ref();
    let pinned = scope
        .pinned
        .clone()
        .or_else(|| app.sessions.kept_account(&app.pool, &cfg, model, scope.session.as_deref()?, only));
    let mut snapshot = crate::state::Unavailable::default();
    for a in app.pool.all() {
        if a.watch.is_some()
            || pinned.as_ref().is_some_and(|id| id != &a.id)
            || scope.exclude.contains(&a.id)
            || app.pool.resolve_account(&a, model, only).is_none()
        {
            continue;
        }
        let disabled = a.state.lock().disabled;
        let reason = if disabled {
            "disabled"
        } else if a.held_out_for(scope.codex_client) {
            "sign_in"
        } else if let Some(until) = a.cooling_until(model) {
            let resolved = a.resolve(model);
            let quota_model = resolved.as_deref().unwrap_or(model);
            let (checking, unknown) = {
                let state = a.state.lock();
                (state.quota_refreshing, state.quota.reset_unknown(quota_model))
            };
            let spent = a.spent_limit(model, until);
            // The router rechecks these accounts after a short wait. That internal
            // deadline is no evidence about when the provider will serve again.
            if !checking && !unknown {
                let back = spent.map_or(until, |(_, reset)| reset);
                snapshot.earliest_retry = Some(snapshot.earliest_retry.map_or(back, |at| at.min(back)));
            }
            if a.refusal().is_some() {
                "refused"
            } else if a.paused_by_stall(model) {
                "stalled"
            } else if !a.paused_by_limit(model) {
                "paused"
            } else if checking {
                "checking_quota"
            } else if spent.is_some() || a.exhausted_until(model).is_some() {
                let claim =
                    spent.map(|(name, _)| name).or_else(|| a.state.lock().quota.blocking_window(quota_model, until));
                match claim {
                    Some("five_hour") => "five_hour",
                    Some(name) if name.starts_with("seven_day") => "seven_day",
                    _ => "quota",
                }
            } else {
                "rate_limit"
            }
        } else if let Some("upstream_overloaded") =
            attempts.iter().rev().find(|r| r.account_id == a.id).and_then(|r| r.failure)
        {
            // Capacity is request-specific. It must not put other sessions on hold.
            "overloaded"
        } else if a.at_capacity(&cfg) {
            "busy"
        } else {
            "available"
        };
        if snapshot.counts.is_empty() {
            snapshot.provider = Some(a.provider.as_str());
        } else if snapshot.provider != Some(a.provider.as_str()) {
            snapshot.provider = None;
        }
        *snapshot.counts.entry(reason).or_default() += 1;
    }
    snapshot.counts.keys().any(|k| *k != "available").then_some(snapshot)
}

/// None when an account for `model` is free: the request used up its own choices.
fn dry_pool(app: &App, model: &str, scope: &LimitScope) -> Option<Dry> {
    let only = scope.only.as_ref();
    let pinned = scope
        .pinned
        .clone()
        .or_else(|| app.sessions.kept_account(&app.pool, &app.cfg(), model, scope.session.as_deref()?, only));
    let mut first: Option<(chrono::DateTime<Utc>, Dry)> = None;
    for a in app.pool.all() {
        let disabled = a.state.lock().disabled;
        // As at selection: a held account is out until a sign-in, not back at some time.
        if pinned.as_ref().is_some_and(|id| id != &a.id)
            || scope.exclude.contains(&a.id)
            || disabled
            || a.held_out_for(scope.codex_client)
            || app.pool.resolve_account(&a, model, only).is_none()
        {
            continue;
        }
        let until = a.cooling_until(model)?;
        // Compare by actual recovery, not by the internal cap on Retry-After.
        // Keep the reason beside its own deadline so a stall never becomes a 429.
        let (back, reason) = if let Some((status, message)) = a.refusal() {
            (until, Dry::Refused(status, message))
        } else if a.paused_by_limit(model) {
            let spent = a.spent_limit(model, until);
            let back = spent.map_or(until, |(_, reset)| reset);
            (back, Dry::Limit(back, spent.map(|(claim, _)| claim)))
        } else if a.paused_by_stall(model) {
            (until, Dry::Stalled(until))
        } else {
            (until, Dry::Other)
        };
        if first.as_ref().is_none_or(|(earliest, _)| back < *earliest) {
            first = Some((back, reason));
        }
    }
    first.map(|(_, reason)| reason)
}

/// Whether an account outside `exclude` could take `model` right now.
/// OpenAI refused a capability the shared subscription lacks
/// (`subscription_sharing_unsupported_capability`): a per-request refusal, so the account
/// is neither cooled nor marked, and the failure isn't counted against it. Every account
/// on its grant would refuse the same, so they are skipped for this request; whether an
/// account off the grant may serve it instead is the answer.
#[allow(clippy::too_many_arguments)]
fn siwc_unsupported(
    app: &App,
    call: &Call,
    model: &str,
    only: Option<&crate::accounts::Only>,
    excluded: &[String],
    acct: &Account,
    budget: &mut RetryBudget,
    tracker: &mut Tracker,
) -> bool {
    tracing::info!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
        "Sign in with ChatGPT doesn't include what this request needs; the account is fine");
    let on_grant: Vec<String> =
        app.pool.all().into_iter().filter(|a| crate::siwc::applies(a, &call.headers)).map(|a| a.id.clone()).collect();
    budget.skipped.extend(on_grant.iter().cloned());
    tracker.not_the_accounts_failure();
    let others: Vec<String> = excluded.iter().chain(&on_grant).chain(std::iter::once(&acct.id)).cloned().collect();
    // Only a non-Codex caller goes on a grant.
    call.pinned_account.is_none() && another_account_free(app, model, only, &others, false)
}

/// Whether an account outside `exclude` could take `model` right now, for this caller
/// (see [`Account::held_out_for`]).
fn another_account_free(
    app: &App,
    model: &str,
    only: Option<&crate::accounts::Only>,
    exclude: &[String],
    codex_client: bool,
) -> bool {
    app.pool.all().into_iter().any(|a| {
        let disabled = a.state.lock().disabled;
        !exclude.contains(&a.id)
            && !disabled
            && !a.held_out_for(codex_client)
            && app.pool.resolve_account(&a, model, only).is_some()
            && a.cooling_until(model).is_none()
    })
}

/// Whether an account outside `exclude` could take `model` right now with a request slot free.
pub(crate) fn another_slot_free(
    app: &App,
    cfg: &crate::config::Config,
    model: &str,
    only: Option<&crate::accounts::Only>,
    exclude: &[String],
    codex_client: bool,
) -> bool {
    app.pool.all().into_iter().any(|a| {
        let disabled = a.state.lock().disabled;
        !exclude.contains(&a.id)
            && !disabled
            && !a.held_out_for(codex_client)
            && app.pool.resolve_account(&a, model, only).is_some()
            && a.cooling_until(model).is_none()
            && !a.at_capacity(cfg)
    })
}

/// The Retry-After for a request that found its account's request slots all taken.
const BUSY_RETRY_AFTER: u64 = 5;

/// How long a stalled account sits out the model, when another account can take it.
const STALL_PAUSE_MINUTES: i64 = 2;

/// How many first-token deadlines an attempt waits when no other account could take the
/// request. Cutting it off would only have the client send the same prompt to the same
/// account again. Meta's Wonder Full, with one account, often sends its headers only after
/// 30 to 120 s and its first token as late as 209 s. Twice the default 120 s stays under
/// the 300 s a Codex client waits on a silent stream.
const LONE_STALL_FACTOR: u32 = 2;

/// An account whose upstream stalled sits out the model while another account can take
/// it. With none free, a pause would only turn the client's retries into errors when this
/// account may well answer them, so the stall is just shown on the account. True if paused.
fn bench_stalled(
    app: &App,
    attempt: (&Account, AttemptEpoch),
    model: &str,
    only: Option<&crate::accounts::Only>,
    unreachable: &[String],
    message: &str,
    codex_client: bool,
) -> bool {
    let (acct, epoch) = attempt;
    let exclude: Vec<String> = std::iter::once(acct.id.clone()).chain(unreachable.iter().cloned()).collect();
    if another_account_free(app, model, only, &exclude, codex_client) {
        acct.stall_for(epoch, model, Utc::now() + Duration::minutes(STALL_PAUSE_MINUTES), message);
        true
    } else {
        acct.attempt_error(epoch, message, None);
        false
    }
}

/// The answer for a request left without an account. A 429 tells when the next account
/// is back if a rate limit, spent quota or a quota check is all that keeps it away: within
/// a minute as Retry-After; later with no such header, which clients would sleep through
/// for hours: to OpenAI clients as `usage_limit_reached` with `resets_at`, and to Claude
/// clients, for a spent Claude subscription, in Anthropic's limit headers. A sign-in or
/// permission pause is no wait. A stalled upstream is no rate limit either: a 503 says so,
/// with Retry-After for the wait (at most a minute, told again on the next try). With `refusals`, a refusal only the owner can fix (a
/// used-up API credit balance) is given instead while it keeps the next account away.
pub(crate) fn no_account_left(
    app: &App,
    format: Format,
    model: &str,
    scope: &LimitScope,
    status: u16,
    mut body: Value,
    refusals: bool,
) -> (u16, Value) {
    if status != 429 || body.get(RETRY_AFTER_KEY).is_some() {
        return (status, body);
    }
    match dry_pool(app, model, scope) {
        Some(Dry::Refused(status, message)) if refusals => (status, formats::error_body(format, status, &message)),
        Some(Dry::Stalled(until)) => {
            let wait = seconds_until(until);
            let message = format!(
                "the upstream for {model} stalled (it sent nothing before the first-token deadline); next try in {wait}s"
            );
            (503, with_retry_after(formats::error_body(format, 503, &message), wait.min(ADVERTISED_WAIT_LIMIT)))
        }
        Some(Dry::Limit(back, claim)) => {
            let wait = seconds_until(back);
            if matches!(format, Format::Chat | Format::Responses) {
                if is_usage_limit(&body["error"]) {
                    body["error"]["type"] = "usage_limit_reached".into();
                    set_reset(&mut body["error"], back, wait);
                } else if wait > ADVERTISED_WAIT_LIMIT {
                    let message = error_message(&body.to_string());
                    body =
                        json!({"error":{"type":"usage_limit_reached","code":"usage_limit_reached","message":message}});
                    set_reset(&mut body["error"], back, wait);
                }
            }
            if wait <= ADVERTISED_WAIT_LIMIT {
                (status, with_retry_after(body, wait))
            } else if let (Format::Claude, Some(claim)) = (format, claim) {
                (status, with_limit_headers(body, claim, back))
            } else {
                (status, body)
            }
        }
        _ => (status, body),
    }
}

fn is_usage_limit(error: &Value) -> bool {
    error["type"] == "usage_limit_reached" || error["code"] == "usage_limit_reached"
}

fn set_reset(error: &mut Value, back: chrono::DateTime<Utc>, wait: u64) {
    error["resets_at"] = back.timestamp().into();
    error["resets_in_seconds"] = wait.into();
}

/// A native stream that already sent content cannot switch accounts. Keep
/// its event shape but give the next turn the same deadline as an HTTP 429.
pub(crate) fn update_limit_frame(
    app: &App,
    model: &str,
    scope: &LimitScope,
    frame: &mut Value,
    websocket: bool,
) -> bool {
    let path = if frame["response"]["error"].is_object() {
        "/response/error"
    } else if frame["error"].is_object() {
        "/error"
    } else {
        ""
    };
    let Some(error) = frame.pointer_mut(path).filter(|e| is_usage_limit(e)) else { return false };
    let Some(Dry::Limit(back, _)) = dry_pool(app, model, scope) else { return false };
    let wait = seconds_until(back);
    set_reset(error, back, wait);
    if websocket {
        for path in ["/headers", "/response/error/headers", "/error/headers", "/body/headers"] {
            if let Some(headers) = frame.pointer_mut(path).and_then(Value::as_object_mut) {
                headers.retain(|key, _| !key.eq_ignore_ascii_case("retry-after"));
            }
        }
        if wait <= ADVERTISED_WAIT_LIMIT && (frame["headers"].is_null() || frame["headers"].is_object()) {
            frame["headers"]["retry-after"] = wait.to_string().into();
        }
    }
    true
}

/// The failure a stream opened with, before any content: its error object, to match
/// codes, and its `code` and `type` as logs may show them.
struct FirstError {
    raw: String,
    code: String,
    kind: String,
}

impl FirstError {
    /// The failure a stream event reports, if it reports one.
    fn of(event: &Value) -> Option<Self> {
        if let Value::Array(items) = event {
            return items.iter().find_map(Self::of);
        }
        let (error, typed) = if event["type"] == "response.failed" {
            (&event["response"]["error"], true)
        } else if event["error"].is_object() {
            (&event["error"], true)
        } else if event["type"] == "error" {
            // A bare `error` event carries the code itself; its type names only the event.
            (event, false)
        } else {
            return None;
        };
        let kind = if typed { log_label(&error["type"]) } else { "none" };
        Some(Self { raw: error.to_string(), code: log_label(&error["code"]).into(), kind: kind.into() })
    }
}

/// A provider's error code or type as logs may show it: a plain identifier, or "other"
/// for anything else, so no message or account detail is ever logged.
fn log_label(value: &Value) -> &str {
    match value {
        Value::Null => "none",
        Value::String(s)
            if (1..=64).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b)) =>
        {
            s
        }
        _ => "other",
    }
}

fn xai_free_usage_reset_after(headers: &reqwest::header::HeaderMap, body: &str) -> Option<chrono::DateTime<Utc>> {
    if let Some(ra) = headers.get("retry-after").and_then(|v| v.to_str().ok()).map(str::trim) {
        if let Ok(s) = ra.parse::<i64>() {
            return Some(Utc::now() + Duration::seconds(s.clamp(1, 7 * 86_400)));
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(ra) {
            let t = dt.with_timezone(&Utc);
            if t > Utc::now() {
                return Some(t.min(Utc::now() + Duration::days(7)));
            }
        }
    }
    reset_after(headers, body)
}

pub fn mark_quota_exhausted(
    acct: &Account,
    epoch: AttemptEpoch,
    model: &str,
    headers: &reqwest::header::HeaderMap,
    body: &str,
) {
    let xai_free = xai_free_usage_exhausted(acct.provider, body);
    let default_wait = if xai_free { Duration::hours(24) } else { Duration::minutes(5) };
    // The usage window and the refusals of overlapping requests can each name a wait: the
    // longest holds. OpenAI being short of servers meanwhile is no wait for the quota.
    let running = acct.exhausted_until(model);
    let named = if xai_free {
        xai_free_usage_reset_after(headers, body)
    } else if running.is_some() && at_capacity(429, body) {
        None
    } else {
        claude_per_minute_until(acct.provider, headers, body).or_else(|| reset_after(headers, body))
    };
    let until = running.max(named).unwrap_or_else(|| Utc::now() + default_wait);
    let reason = format!("subscription quota exhausted: {}", error_message(body));
    if acct.provider == Provider::Antigravity
        && acct.watch.is_none()
        && body.to_ascii_lowercase().contains("quota_exhausted")
    {
        acct.exhaust_antigravity_family(epoch, model, until, &reason);
    } else {
        acct.exhaust_for(epoch, model, until, &reason);
    }
}

fn observe_quota_value(acct: &Account, epoch: AttemptEpoch, model: &str, v: &Value) {
    if let Value::Array(items) = v {
        for item in items {
            observe_quota_value(acct, epoch, model, item);
        }
        return;
    }
    if acct.provider == Provider::Meta {
        crate::quota::observe_meta_frame_for(acct, v, epoch);
    }
    let error = if v["response"]["error"].is_object() { &v["response"]["error"] } else { &v["error"] };
    if error.is_object() {
        let status = v["status"].as_u64().unwrap_or(429) as u16;
        if names_a_limit(status) && quota_exhausted(acct, model, status, &error.to_string()) {
            mark_quota_exhausted(acct, epoch, model, &reqwest::header::HeaderMap::new(), &error.to_string());
        }
    }
}

/// Responses backends that understand freeform `custom` tools.
fn native_custom_tools(p: Provider) -> bool {
    matches!(p, Provider::Codex | Provider::Compat)
}

/// Upper bound on non-2xx upstream error bodies read into memory before classification.
/// Legitimate 2xx responses (such as image generations) are unaffected.
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 512 * 1024;

pub(crate) async fn read_bounded_error_body(mut resp: reqwest::Response) -> Result<String, reqwest::Error> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Request-scoped HTTP status codes that must fail immediately without cooling or
/// failing over across accounts. Google uses HTTP 409 for retryable `ABORTED` conflicts,
/// so 409 stays retryable on Google providers.
pub(crate) fn request_scoped_status(provider: Provider, status: u16) -> bool {
    status == 405 || (status == 409 && !matches!(provider, Provider::Gemini | Provider::Vertex | Provider::Antigravity))
}

/// Upstream timeout statuses whose outcome is unknown: the proxy or edge timed out
/// waiting for the origin after forwarding the request, so generation may still be
/// running. Neither same-account retries nor failover (across accounts, model groups,
/// media, embeddings, pre-content streams, or WebSocket fallbacks) may replay it.
pub(crate) fn ambiguous_upstream_status(status: u16) -> bool {
    matches!(status, 504 | 524)
}

/// True when `text` looks like an HTML document (such as a Cloudflare 524 or reverse-proxy
/// 504 error page) rather than a plain-text or JSON error message.
fn looks_like_html(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    let head: String = trimmed.chars().take(128).collect();
    let lower = head.to_ascii_lowercase();
    lower.starts_with("<!doctype")
        || lower.starts_with("<html")
        || lower.starts_with("<!--")
        || lower.starts_with("<head")
        || lower.starts_with("<body")
        || lower.starts_with("<title")
        || lower.contains("<!doctype html")
        || lower.contains("<html")
        || (trimmed.starts_with('<') && trimmed.contains("</"))
}

/// Actionable client-facing message for an ambiguous upstream timeout (HTTP 504/524).
/// Makes the unknown outcome explicit and drops raw HTML error pages (such as Cloudflare's).
pub(crate) fn ambiguous_upstream_message(status: u16, raw_body: &str) -> String {
    let detail = error_message(raw_body);
    let detail = detail.trim();
    let prefix = match status {
        524 => {
            "upstream timed out after connecting (HTTP 524); outcome unknown — the provider may still be processing this request, so Fusebox did not retry automatically"
        }
        _ => {
            "upstream gateway timed out (HTTP 504); outcome unknown — the provider may still be processing this request, so Fusebox did not retry automatically"
        }
    };
    if detail.starts_with(prefix) && !looks_like_html(detail) {
        return detail.chars().take(400).collect();
    }
    let useful = (!detail.is_empty() && detail != "upstream error" && !looks_like_html(detail))
        .then(|| detail.split_whitespace().collect::<Vec<_>>().join(" "))
        .map(|s| s.chars().take(200).collect::<String>())
        .filter(|s| !s.is_empty());
    match useful {
        Some(detail) => format!("{prefix} (upstream: {detail})"),
        None => prefix.to_string(),
    }
}

/// Builds the log message and client-facing JSON error body for an ambiguous upstream
/// timeout (HTTP 504/524), keeping the provider status and avoiding raw HTML pages.
pub(crate) fn ambiguous_upstream_error(
    format: Format,
    status: u16,
    raw_body: &str,
    passthrough: bool,
) -> (String, Value) {
    // Preserve clean structured JSON error bodies already returned for HTTP 504,
    // while replacing HTML pages, empty/plain bodies, and HTTP 524 responses with an
    // actionable message that makes the unknown outcome explicit.
    if status == 504
        && let Ok(mut parsed) = serde_json::from_str::<Value>(raw_body)
        && let Some(raw_msg) = parsed["error"]["message"].as_str().map(str::trim).map(str::to_string)
        && !raw_msg.is_empty()
        && !looks_like_html(&raw_msg)
    {
        if let Some(fields) = parsed.as_object_mut() {
            fields.retain(|key, _| !key.starts_with(PRIVATE_KEYS));
        }
        let body = if passthrough { parsed } else { formats::error_body(format, status, &raw_msg) };
        return (raw_msg, body);
    }
    let msg = ambiguous_upstream_message(status, raw_body);
    let body = formats::error_body(format, status, &msg);
    (msg, body)
}

/// Cloudflare's plain-text HTTP 403 browser-signature rejection (`error code: 1010`).
/// Caused by client headers rather than account credentials, so it must not refresh,
/// cool down, or fail over to other accounts.
pub(crate) fn cloudflare_signature_block(status: u16, body: &str) -> bool {
    status == 403 && body.trim().eq_ignore_ascii_case("error code: 1010")
}

/// Devin HTTP 403 responses caused deterministically by the request payload (content policy
/// or MCP tool configuration filter), not account credentials.
pub(crate) fn devin_request_refusal(provider: Provider, status: u16, body: &str) -> bool {
    provider == Provider::Devin && status == 403 && crate::devin::is_request_permission_denied(body)
}

/// 403s that a token refresh won't fix (region / plan / ToS blocks).
pub(crate) fn forbidden_for_good(body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    ["not available in your", "unsupported_country", "permission_denied", "terms of service"]
        .iter()
        .any(|k| b.contains(k))
}

/// Meta's 403 for a Muse Code subscription used from another client (it looks at the
/// request's tools). It refuses this request, not the account.
fn attestation_denied(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|v| v["error"]["code"] == "client_attestation_denied")
}

/// Whether Codex access tokens die before `expires_at`: the refused token's age from its
/// `iat` and the time it had left, in whole hours. Never the token or another claim.
pub(crate) fn log_codex_401(acct: &Account, sent: Option<&str>, request_id: u64) {
    let crate::accounts::Credential::OAuth(o) = &*acct.cred.read() else { return };
    let now = Utc::now();
    let hours = |h: Option<i64>| h.map_or_else(|| "unknown".to_string(), |h| h.to_string());
    // The token the request carried, which a refresh meanwhile may have replaced on file.
    let token = sent.unwrap_or(&o.access_token);
    let claims = crate::oauth::jwt_claims(token);
    let age = claims["iat"].as_i64().map(|iat| (now.timestamp() - iat) / 3600);
    let left = claims["exp"]
        .as_i64()
        .map(|exp| (exp - now.timestamp()) / 3600)
        .or_else(|| o.expires_at.filter(|_| token == o.access_token).map(|t| (t - now).num_hours()));
    tracing::info!(request_id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
        token_age_hours = %hours(age), expires_in_hours = %hours(left), "Codex refused its access token");
}

/// The access token a prepared request carries (Bearer token, or Devin's `Basic {token}-{token}`).
fn sent_access_token(provider: Provider, headers: &[(String, String)]) -> Option<String> {
    if let Some(tok) = bearer(headers) {
        return Some(tok.to_string());
    }
    if provider == Provider::Devin {
        let (_, value) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("authorization"))?;
        let raw = value.strip_prefix("Basic ")?.trim();
        let mid = raw.len() / 2;
        if raw.len() % 2 == 1
            && mid > 0
            && raw.is_char_boundary(mid)
            && raw.as_bytes()[mid] == b'-'
            && raw[..mid] == raw[mid + 1..]
        {
            return Some(raw[..mid].to_string());
        }
    }
    None
}

/// The bearer token a prepared request carries.
fn bearer(headers: &[(String, String)]) -> Option<&str> {
    let (_, value) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("authorization"))?;
    value.strip_prefix("Bearer ")
}

fn backoff(acct: &Account, epoch: AttemptEpoch, model: &str) -> chrono::DateTime<Utc> {
    let Some(strikes) = acct.strike(epoch, model) else { return Utc::now() };
    let secs = (30u64 << (strikes - 1).min(6)).min(30 * 60);
    Utc::now() + Duration::seconds(secs as i64)
}

/// Applies a `model(effort)` suffix to a body that is passed through untouched.
fn apply_native_reasoning(format: Format, body: &mut Value, r: &Reasoning, model: &str) {
    match format {
        Format::Chat => {
            if let Some(e) = r.effort_level() {
                body["reasoning_effort"] = e.into();
            }
        }
        Format::Responses => {
            if let Some(e) = r.effort_level() {
                body["reasoning"]["effort"] = e.into();
            }
        }
        Format::Claude => {
            if r.disabled {
                body["thinking"] = json!({ "type": "disabled" });
            } else if formats::claude::uses_budget_thinking(model) {
                if let Some(b) = r.budget_tokens() {
                    let max = body["max_tokens"].as_u64().unwrap_or(formats::claude::default_max_tokens(model));
                    body["thinking"] = json!({ "type": "enabled", "budget_tokens": formats::claude::thinking_budget(max, b).unwrap_or(1024) });
                }
            } else if let Some(e) = r.effort_level() {
                body["thinking"] = json!({ "type": "adaptive" });
                body["output_config"]["effort"] = e.into();
            }
        }
        Format::Gemini => formats::gemini::apply_native_reasoning(body, r, model),
    }
}

/// OpenAI and Gemini limit tool names to 64 characters.
fn has_long_tool_names(req: &Request) -> bool {
    req.tools.iter().any(|tool| tool.name.len() > 64)
        || req.custom_tools.iter().any(|name| name.len() > 64)
        || match &req.tool_choice {
            ir::ToolChoice::Tool(name) => name.len() > 64,
            ir::ToolChoice::Allowed { tools, .. } => tools.iter().any(|name| name.len() > 64),
            _ => false,
        }
        || req
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .any(|part| matches!(part, ir::Part::ToolCall { name, .. } if name.len() > 64))
}

fn shorten_tool_names(req: &mut Request) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut short = |name: &mut String| {
        if name.len() <= 64 {
            return;
        }
        use sha2::{Digest, Sha256};
        let h = hex::encode(Sha256::digest(name.as_bytes()));
        let mut cut = 55;
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        let s = format!("{}_{}", &name[..cut], &h[..8]);
        map.insert(s.clone(), name.clone());
        *name = s;
    };
    for t in &mut req.tools {
        short(&mut t.name);
    }
    for n in &mut req.custom_tools {
        short(n);
    }
    match &mut req.tool_choice {
        ir::ToolChoice::Tool(n) => short(n),
        ir::ToolChoice::Allowed { tools, .. } => {
            for n in tools {
                short(n);
            }
        }
        _ => {}
    }
    for m in &mut req.messages {
        for p in &mut m.parts {
            if let ir::Part::ToolCall { name, .. } = p {
                short(name);
            }
        }
    }
    map
}

/// Claude Code, with a key in a gateway's form, asks how the user stands with their limits
/// when it starts: one throwaway message, "quota", for one token, whose answer it reads
/// only for the limit headers.
pub(crate) fn asks_quota(body: &Value) -> bool {
    let asked = |content: &Value| match content {
        Value::String(text) => text == "quota",
        Value::Array(parts) => parts.len() == 1 && parts[0]["type"] == "text" && parts[0]["text"] == "quota",
        _ => false,
    };
    body["max_tokens"] == 1
        && body["stream"].as_bool() != Some(true)
        && body.get("tools").is_none()
        && body["messages"]
            .as_array()
            .is_some_and(|m| m.len() == 1 && m[0]["role"] == "user" && asked(&m[0]["content"]))
}

/// Fusebox answers that question itself, from the pool: "allowed" while an account can
/// take the model, else what a request would be told, with the limit and its reset when a
/// spent subscription is the wait. Sent on, the question carries no Claude Code prompt,
/// and Anthropic refuses such a request on a subscription with a bare 429, on every
/// account tried; each refusal would pause the model on that account. Only for a key in
/// the gateway form: with a plain key Claude Code never asks, and the same words from
/// another client are a request like any other.
fn quota_question(app: &App, call: &Call) -> Option<Reply> {
    if call.format != Format::Claude
        || call.transport != "http"
        || call.pinned_account.is_some()
        || !crate::server::key_in_gateway_form(&call.headers)
    {
        return None;
    }
    let quota_body = call.raw_body.as_ref().map(|raw| {
        let options = raw.project(|key| matches!(key, "max_tokens" | "stream") || key == "tools");
        if options["max_tokens"] == 1 && options["stream"].as_bool() != Some(true) && options.get("tools").is_none() {
            raw.project(|key| matches!(key, "max_tokens" | "stream" | "messages"))
        } else {
            options
        }
    });
    if !asks_quota(quota_body.as_ref().unwrap_or(&call.body)) {
        return None;
    }
    let cfg = app.cfg();
    let asked = call.requested_model();
    let (base, _) = ir::split_model_suffix(&asked);
    // A model group answers for its members: allowed while any of them can be served.
    let members: Vec<&str> = match cfg.model_groups.get(&base) {
        Some(group) => group_order_preview(group, None),
        None => vec![base.as_str()],
    };
    let mut refused = None;
    let codex_client = crate::clients::is_codex(&call.headers);
    for member in members {
        let (member, _) = ir::split_model_suffix(member);
        let (only, model) = app.pool.route(&member);
        let model = app.pool.canonical(&model, only.as_ref());
        if another_account_free(app, &model, only.as_ref(), &[], codex_client) {
            let answer = json!({"id": "msg_fusebox_quota", "type": "message", "role": "assistant", "model": asked,
                "content": [], "stop_reason": "max_tokens", "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0},
                LIMIT_HEADERS_KEY: {"anthropic-ratelimit-unified-status": "allowed"}});
            return Some(Reply::Json(answer));
        }
        if refused.is_none() {
            let scope = LimitScope { only, codex_client, ..Default::default() };
            refused = Some(match dry_pool(app, &model, &scope) {
                Some(_) => {
                    let message = format!("all accounts for {model} are rate limited");
                    let body = formats::error_body(Format::Claude, 429, &message);
                    no_account_left(app, Format::Claude, &model, &scope, 429, body, true)
                }
                None => {
                    let message = format!("no available account serves model `{model}`");
                    (404, formats::error_body(Format::Claude, 404, &message))
                }
            });
        }
    }
    let (status, body) = refused?;
    Some(Reply::Error(status, body))
}

pub async fn execute(app: Arc<App>, call: Call) -> Reply {
    execute_with_recovery(app, call, Default::default()).await
}

/// A native WebSocket and its HTTP fallback share one turn's retry limits.
#[derive(Default)]
pub(crate) struct Recovery {
    pub(crate) routes: Vec<RoutingAttempt>,
    group_routes: Option<Arc<parking_lot::Mutex<Vec<RoutingAttempt>>>>,
    pub(crate) skip: Option<String>,
    pub(crate) refreshed: Option<String>,
    pub(crate) search_retried: bool,
}

pub(crate) async fn execute_with_recovery(app: Arc<App>, mut call: Call, recovery: Recovery) -> Reply {
    let cfg = app.cfg();
    if let Err(message) = upstream::residency_requirement(&call.headers) {
        return error_reply(call.format, 400, &message);
    }
    if crate::clients::observe_trusted(&call.headers, crate::policy::trusted_identity_source(&cfg, &call.headers)) {
        app.models.save_clients();
    }
    let raw = call.requested_model();
    // A named client's model-map rewrites the request first; its allowlist
    // then applies to the mapped model. Without a map nothing changes here.
    let admitted = match crate::policy::admit_model(&app, &call.headers, &raw) {
        Ok(admitted) => admitted,
        Err(d) => return error_reply(call.format, d.status, &d.message),
    };
    if let Some((client, from)) = &admitted.mapped {
        tracing::info!(client, from, to = %admitted.model, "model mapped by client");
        set_model(&mut call, &admitted.model);
    }
    let (base, _) = ir::split_model_suffix(&admitted.model);
    // Claude Code asks its Haiku model for quick background work (titles, summaries,
    // checks); `background-model` sends those calls elsewhere.
    if let Some(background) = cfg.background_model.as_deref()
        && base.to_ascii_lowercase().contains("haiku")
        && crate::upstream::is_claude_code(&call.headers)
    {
        set_model(&mut call, background);
    }
    if let Some(reply) = quota_question(&app, &call) {
        return reply;
    }
    let fields = call.identity_fields();
    let previous_id = fields["previous_response_id"].as_str().map(String::from);
    let identity = crate::affinity::session_identity(&call.headers, &fields);
    drop(fields);
    if let Some(identity) = identity {
        call.session = Some(identity.key);
        call.session_source = Some(identity.source);
    }
    let mut previous_id = previous_id;
    let mut continuation_history = None;
    if call.format == Format::Responses
        && let Some(id) = previous_id.as_deref()
        && let Some((session, mut previous)) = app.sessions.previous(&call.headers, id, call.session.as_deref())
    {
        call.ensure_value();
        previous.extend(crate::affinity::input_items(&call.body));
        call.body["input"] = Value::Array(previous.to_values());
        continuation_history = Some(previous);
        call.body.as_object_mut().unwrap().remove("previous_response_id");
        previous_id = None;
        if call.session.is_none() {
            call.session_source = Some("previous_response_id");
        }
        call.session = Some(session);
    }
    // Without a session id, a conversation is recognised by its first user message.
    // A continuation by response id already has its session, or names one we don't know.
    if call.session.is_none()
        && previous_id.is_none()
        && let Some(identity) = match &call.raw_body {
            Some(raw) => crate::affinity::inferred_lazy_identity(&call.headers, call.format, raw),
            None => crate::affinity::inferred_identity(&call.headers, call.format, &call.body),
        }
    {
        call.session = Some(identity.key);
        call.session_source = Some(identity.source);
    }
    if call.format == Format::Responses && call.session.is_none() {
        // A response id can identify subsequent turns even without client session metadata.
        call.session = Some(crate::affinity::connection_key(&call.headers, &uuid::Uuid::new_v4().to_string()));
        call.session_source = Some("generated_response");
    }
    // Public API backends may resolve ids outside our local history. Do not
    // record an unknown continuation as though its input were complete.
    let capture = (call.format == Format::Responses && previous_id.is_none()).then(|| call.session.clone()).flatten();
    let headers = call.headers.clone();
    let session = call.session.clone();
    let lease = session.as_deref().map(|s| app.sessions.hold(s, app.cfg().session_affinity_idle_seconds));
    let end_session = crate::affinity::ends_session(&headers);
    let full = continuation_history.unwrap_or_else(|| {
        capture
            .as_ref()
            .map(|_| match &call.raw_body {
                Some(raw) => crate::affinity::History::of_lazy_input(raw),
                None => crate::affinity::History::of_input(&call.body),
            })
            .unwrap_or_default()
    });
    let (cutoff, format) = (app.cutoff.clone(), call.format);
    let reply = match execute_models(app.clone(), call, recovery).await {
        Reply::Stream { frames, account } if lease.is_some() => {
            struct LeaseStream<L> {
                frames: FrameStream,
                _lease: L,
                history: History,
                capture: Option<String>,
                app: Arc<App>,
                headers: HeaderMap,
                full: crate::affinity::History,
                end_session: bool,
                session: Option<String>,
                saving: Option<Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
                done: bool,
            }

            impl<L: Unpin> Stream for LeaseStream<L> {
                type Item = Frame;

                fn poll_next(
                    mut self: Pin<&mut Self>,
                    cx: &mut std::task::Context<'_>,
                ) -> std::task::Poll<Option<Self::Item>> {
                    use std::{future::Future, task::Poll};

                    let this = self.as_mut().get_mut();
                    if this.done {
                        return Poll::Ready(None);
                    }
                    if let Some(saving) = &mut this.saving {
                        return match saving.as_mut().poll(cx) {
                            Poll::Ready(()) => {
                                this.saving = None;
                                this.done = true;
                                Poll::Ready(None)
                            }
                            Poll::Pending => Poll::Pending,
                        };
                    }
                    match this.frames.as_mut().poll_next(cx) {
                        Poll::Ready(Some(frame)) => {
                            if let Some(session) = &this.capture
                                && let Some(response) = this.history.observe(&frame)
                            {
                                this.app.sessions.remember(
                                    &this.headers,
                                    session,
                                    &response,
                                    std::mem::take(&mut this.full),
                                );
                            }
                            Poll::Ready(Some(frame))
                        }
                        Poll::Ready(None) => {
                            if this.end_session
                                && let Some(session) = this.session.take()
                            {
                                this.app.sessions.end(&session);
                                let app = this.app.clone();
                                let mut saving = Box::pin(async move {
                                    app.sessions.save_async().await;
                                });
                                return match saving.as_mut().poll(cx) {
                                    Poll::Ready(()) => {
                                        this.done = true;
                                        Poll::Ready(None)
                                    }
                                    Poll::Pending => {
                                        this.saving = Some(saving);
                                        Poll::Pending
                                    }
                                };
                            }
                            this.done = true;
                            Poll::Ready(None)
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
            }

            let frames = Box::pin(LeaseStream {
                frames,
                _lease: lease,
                history: History::default(),
                capture,
                app,
                headers,
                full,
                end_session,
                session,
                saving: None,
                done: false,
            });
            Reply::Stream { frames, account }
        }
        Reply::Json(v) => {
            if let Some(session) = capture {
                app.sessions.remember(&headers, &session, &v, full);
            }
            if end_session && let Some(session) = &session {
                app.sessions.end(session);
                app.sessions.save_async().await;
            }
            Reply::Json(v)
        }
        Reply::RawJson { bytes, response } => {
            if let (Some(session), Some(response)) = (capture, response) {
                app.sessions.remember_raw(&headers, &session, &response.id, response.output, response.len, full);
            }
            if end_session && let Some(session) = &session {
                app.sessions.end(session);
                app.sessions.save_async().await;
            }
            Reply::RawJson { bytes, response: None }
        }
        other => other,
    };
    ending_at(cutoff, format, reply)
}

/// A streamed answer ends when `cutoff` fires, at the end of the time requests get to
/// finish at shutdown. Its tracker then records what was used so far, in time for the
/// usage database's last save; left open, the stream would die with the process, unrecorded.
/// The client is told with an error event, so a cut answer is not taken for a whole one;
/// an answer that already ended, with only its connection still open, gets none.
fn ending_at(cutoff: tokio_util::sync::CancellationToken, format: Format, reply: Reply) -> Reply {
    let Reply::Stream { frames, account } = reply else { return reply };

    struct EndingStream {
        frames: Option<FrameStream>,
        cutoff: tokio_util::sync::CancellationToken,
        cancelled: Option<Pin<Box<tokio_util::sync::WaitForCancellationFutureOwned>>>,
        format: Format,
        ended: bool,
    }

    impl Stream for EndingStream {
        type Item = Frame;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
            use std::{future::Future, task::Poll};

            let this = self.as_mut().get_mut();
            let Some(frames) = this.frames.as_mut() else {
                return Poll::Ready(None);
            };
            if this.cutoff.is_cancelled() {
                // Recorded before the client hears of it.
                this.frames = None;
                return Poll::Ready((!this.ended).then(|| stopped_frame(this.format)));
            }
            match frames.as_mut().poll_next(cx) {
                Poll::Ready(Some(frame)) => {
                    if !this.ended {
                        this.ended = ends_answer(this.format, &frame);
                    }
                    Poll::Ready(Some(frame))
                }
                Poll::Ready(None) => {
                    this.frames = None;
                    Poll::Ready(None)
                }
                Poll::Pending => {
                    let cancelled =
                        this.cancelled.get_or_insert_with(|| Box::pin(this.cutoff.clone().cancelled_owned()));
                    match cancelled.as_mut().poll(cx) {
                        Poll::Ready(()) => {
                            this.frames = None;
                            Poll::Ready((!this.ended).then(|| stopped_frame(this.format)))
                        }
                        Poll::Pending => Poll::Pending,
                    }
                }
            }
        }
    }

    let frames = Box::pin(EndingStream { frames: Some(frames), cutoff, cancelled: None, format, ended: false });
    Reply::Stream { frames, account }
}

/// Whether this frame is the last word on an answer: its end, or an error. An event with
/// no name says what it is in its `type`; it is parsed only when it mentions an ending.
fn ends_answer(format: Format, frame: &Frame) -> bool {
    if frame.text_delta {
        return false;
    }
    const LAST: [&str; 6] =
        ["message_stop", "response.completed", "response.incomplete", "response.failed", "response.done", "error"];
    match frame.event.as_deref() {
        Some(event) => LAST.contains(&event),
        None => match format {
            Format::Chat => frame.data == "[DONE]",
            // A quote inside the answer's text is escaped, so only the key matches.
            Format::Gemini => frame.data_str().contains("\"finishReason\""),
            Format::Claude | Format::Responses => {
                let data = frame.data_str();
                LAST.iter().any(|last| data.contains(last))
                    && !formats::is_fast_passthrough_text_delta(format, None, data)
                    && serde_json::from_slice::<Value>(&frame.data)
                        .is_ok_and(|event| event["type"].as_str().is_some_and(|kind| LAST.contains(&kind)))
            }
        },
    }
}

/// The error event that ends an answer cut at shutdown. Codex reads an error's `code`
/// only as a string, and drops the whole event otherwise.
fn stopped_frame(format: Format) -> Frame {
    let mut body = formats::error_body(format, 503, STOPPED);
    if format == Format::Responses {
        body["type"] = "error".into();
        body["status"] = 503.into();
        body["error"]["code"] = formats::responses::error_code(503).into();
    }
    Frame::named_bytes("error", body.to_string())
}

/// Builds a Responses turn's continuation history from the frames sent to the client.
///
/// The terminal response normally carries the output. Some Codex backends leave it
/// empty: most then sent each finished item, which is kept; for a backend that sent
/// only deltas, the turn is rebuilt from them as before. Named deltas are buffered
/// unparsed (until the first finished item makes them unnecessary) and parsed only
/// when that rebuild is needed, so ordinary turns parse just a few frames.
#[derive(Default)]
struct History {
    items: Vec<(u64, Value)>,
    deltas: Vec<Frame>,
    buffered: usize,
    overflow: bool,
}

impl History {
    /// The rebuild is bounded like a stored history entry; past it, deltas are dropped.
    const LIMIT: usize = 8 << 20;

    fn buffer_delta(&mut self, frame: &Frame) {
        if self.items.is_empty() && !self.overflow {
            self.buffered = self.buffered.saturating_add(frame.data.len());
            self.overflow = self.buffered > Self::LIMIT;
            if self.overflow {
                self.deltas = Vec::new();
            } else {
                self.deltas.push(frame.clone());
            }
        }
    }

    /// The finished response to remember, once the terminal frame arrives.
    fn observe(&mut self, frame: &Frame) -> Option<Value> {
        let named = frame.event.as_deref();
        let wanted = named.is_none_or(|e| {
            matches!(e, "response.output_item.done" | "response.completed" | "response.incomplete" | "response.done")
        });
        // An unnamed plain text delta is one by its shape: it needs no parse to be buffered.
        if frame.text_delta
            || !wanted
            || (named.is_none() && formats::is_fast_passthrough_text_delta(Format::Responses, None, frame.data_str()))
        {
            self.buffer_delta(frame);
            return None;
        }
        let mut value = serde_json::from_slice::<Value>(&frame.data).ok()?;
        match value["type"].as_str() {
            Some("response.output_item.done") => {
                let index = value["output_index"].as_u64().unwrap_or(self.items.len() as u64);
                self.items.push((index, value["item"].take()));
                self.deltas = Vec::new();
                None
            }
            Some("response.completed" | "response.incomplete" | "response.done") => {
                let mut response = value["response"].take();
                if response["output"].as_array().is_none_or(|o| o.is_empty()) {
                    if !self.items.is_empty() {
                        self.items.sort_by_key(|(index, _)| *index);
                        response["output"] = Value::Array(self.items.drain(..).map(|(_, item)| item).collect());
                    } else if !self.deltas.is_empty() {
                        use crate::formats::StreamParser;
                        let mut parser = formats::responses::Parser::default();
                        let mut aggregate = Aggregate::default();
                        let mut events = Vec::new();
                        for delta in self.deltas.drain(..) {
                            if parser.append_passthrough_text_delta(delta.data_str(), &mut aggregate) {
                                continue;
                            }
                            let parsed = serde_json::from_slice::<Value>(&delta.data).ok();
                            let sse = crate::sse::ByteEvent { event: delta.event, data: delta.data };
                            parser.feed_bytes(&sse, parsed.as_ref(), &mut events);
                            for event in events.drain(..) {
                                aggregate.push(&event);
                            }
                        }
                        crate::affinity::complete_output(&mut response, &aggregate);
                    }
                }
                Some(response)
            }
            _ => {
                self.buffer_delta(frame);
                None
            }
        }
    }
}

/// Points a call at another model, keeping a reasoning suffix the client added.
pub(crate) fn set_model(call: &mut Call, model: &str) {
    let raw = call.requested_model();
    let (base, _) = ir::split_model_suffix(&raw);
    let suffix = raw.trim().strip_prefix(base.as_str()).unwrap_or_default();
    let (_, own) = ir::split_model_suffix(model);
    let model = if own.is_some() { model.to_string() } else { format!("{model}{suffix}") };
    if call.path_model.is_some() {
        call.path_model = Some(model.clone());
    }
    if let Some(raw) = &mut call.raw_body {
        if call.path_model.is_none() || raw.get("model").is_some() {
            raw.insert("model", model.into());
        }
    } else if call.body.is_object() && (call.path_model.is_none() || call.body.get("model").is_some()) {
        call.body["model"] = model.into();
    }
}

/// Whether the next model of a group should take over from an answer like this one:
/// no account, rate limits, used-up quota or an upstream failure, not a bad request.
fn group_moves_on(reply: &Reply) -> bool {
    // An ambiguous upstream timeout (504/524) can represent work still running.
    // The inner pipeline's terminal decision also applies to the outer model group.
    matches!(reply, Reply::Error(status, _) if !ambiguous_upstream_status(*status) && (matches!(status, 401 | 403 | 404 | 408 | 429) || *status >= 500))
}

struct RetryBudget {
    devin_turns: crate::devin::RequestTurns,
    recovery: Recovery,
    started: Instant,
    remaining_accounts: usize,
    remaining_attempts: usize,
    selected: std::collections::HashSet<(String, String)>,
    /// Accounts no model of this request may reach, apart from those it tried: Meta's,
    /// once Meta refused this client's tools. Kept across a model group's models.
    skipped: Vec<String>,
    /// The answer refuses the request itself, so a model group stops there too.
    terminal: bool,
    /// This model couldn't carry a compaction. A group can still try another model.
    unsupported_compaction: bool,
}

impl RetryBudget {
    fn new(attempts: u32) -> Self {
        Self {
            started: Instant::now(),
            recovery: Recovery::default(),
            devin_turns: Default::default(),
            remaining_accounts: (attempts as usize).clamp(1, MAX_ACCOUNTS),
            remaining_attempts: MAX_ACCOUNTS,
            selected: Default::default(),
            skipped: Vec::new(),
            terminal: false,
            unsupported_compaction: false,
        }
    }

    fn available(&self) -> bool {
        self.remaining_attempts > 0 && self.started.elapsed() < RETRY_BUDGET
    }

    /// Once the upstream accepted a generation and we are collecting its
    /// output, a local 502 must not send it again through another model.
    /// HTTP errors and pre-content refusals are handled before collection.
    fn collected(&mut self, reply: Reply) -> Reply {
        self.terminal |= matches!(reply, Reply::Error(502, _));
        reply
    }

    fn next_model(&self) -> bool {
        self.available() && self.remaining_accounts > 0
    }

    fn take(&mut self, model: &str, account: &str) -> bool {
        if !self.available() {
            return false;
        }
        let selection = (model.to_string(), account.to_string());
        if !self.selected.contains(&selection) {
            if self.remaining_accounts == 0 {
                return false;
            }
            self.remaining_accounts -= 1;
            self.selected.insert(selection);
        }
        self.remaining_attempts -= 1;
        true
    }

    async fn wait(&self, delay: std::time::Duration) -> bool {
        if !self.available() || delay >= RETRY_BUDGET.saturating_sub(self.started.elapsed()) {
            return false;
        }
        tokio::time::sleep(delay).await;
        self.available()
    }
}

static GROUP_TURN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A model group's models in the order this call tries them. In order by default; with
/// `balance`, new sessions start at different models (a session always the same one,
/// so its prompt cache keeps working) and the rest follow.
pub(crate) fn group_order<'a>(group: &'a crate::config::ModelGroup, session: Option<&str>) -> Vec<&'a str> {
    ordered_group(group, session, true)
}

/// The order the next request without a session would get, without taking its
/// turn (for inspection).
pub(crate) fn group_order_preview<'a>(group: &'a crate::config::ModelGroup, session: Option<&str>) -> Vec<&'a str> {
    ordered_group(group, session, false)
}

fn ordered_group<'a>(group: &'a crate::config::ModelGroup, session: Option<&str>, take_turn: bool) -> Vec<&'a str> {
    let n = group.models.len();
    let start = if !group.balance || n == 0 {
        0
    } else if let Some(s) = session {
        use sha2::{Digest, Sha256};
        let h = Sha256::digest(s.as_bytes());
        u64::from_le_bytes(h[..8].try_into().unwrap()) as usize % n
    } else if take_turn {
        GROUP_TURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % n
    } else {
        GROUP_TURN.load(std::sync::atomic::Ordering::Relaxed) % n
    };
    (0..n).map(|i| group.models[(start + i) % n].as_str()).collect()
}

#[cfg(test)]
pub fn group_order_for_tests(group: &crate::config::ModelGroup, session: Option<&str>) -> Vec<String> {
    group_order(group, session).into_iter().map(String::from).collect()
}

/// Runs a call, or for a model group, each of its models until one answers.
async fn execute_models(app: Arc<App>, mut call: Call, mut recovery: Recovery) -> Reply {
    let cfg = app.cfg();
    let mut budget = RetryBudget::new(cfg.request_retry);
    budget.skipped.extend(recovery.skip.take());
    budget.recovery = recovery;
    let raw = call.requested_model();
    let (base, _) = ir::split_model_suffix(&raw);
    let Some(group) = cfg.model_groups.get(&base) else { return execute_inner(app, call, &mut budget).await };
    budget.recovery.group_routes = Some(Default::default());
    let order = group_order(group, call.session.as_deref());
    let mut last = None;
    for (i, model) in order.iter().enumerate() {
        let mut attempt = Call {
            format: call.format,
            body: if i + 1 == order.len() { call.body.take() } else { call.body.clone() },
            raw_body: if i + 1 == order.len() { call.raw_body.take() } else { call.raw_body.clone() },
            headers: call.headers.clone(),
            stream: call.stream,
            transport: call.transport,
            path_model: call.path_model.clone(),
            session: call.session.clone(),
            session_source: call.session_source,
            routing_selection: if i == 0 { call.routing_selection.clone() } else { None },
            pinned_account: call.pinned_account.clone(),
        };
        set_model(&mut attempt, model);
        let mut reply = execute_inner(app.clone(), attempt, &mut budget).await;
        // A model left without accounts by this request's own refusal (Meta's) adds nothing:
        // the refusal stays the answer.
        if matches!(reply, Reply::Error(404, _))
            && !budget.skipped.is_empty()
            && let Some(earlier) = last.take()
        {
            reply = earlier;
        }
        let unsupported = std::mem::take(&mut budget.unsupported_compaction);
        if i + 1 < order.len() && !budget.terminal && (unsupported || group_moves_on(&reply)) && budget.next_model() {
            tracing::info!(group = %base, model = %model, "model group: trying the next model");
            last = Some(reply);
            continue;
        }
        return reply;
    }
    last.unwrap_or_else(|| error_reply(call.format, 404, &format!("model group {base} lists no models")))
}

fn needs_tool_translation(provider: Provider, format: Format, body: &Value, raw_body: Option<&LazyBody>) -> bool {
    // Freeform (custom) tools only exist on OpenAI's own Responses backends; Meta lacks
    // `additional_tools`, and Kimi's Responses endpoint lacks `namespace` / `additional_tools`.
    if format == Format::Responses
        && provider.wires().contains(&Format::Responses)
        && (!native_custom_tools(provider) || matches!(provider, Provider::Meta | Provider::Kimi))
    {
        let (mut custom_tools, mut has_namespace) =
            body["tools"].as_array().map(|t| responses_tools_array_flags(t)).unwrap_or_default();
        let (has_additional, add_custom, add_ns) = responses_input_tool_flags(body, raw_body);
        custom_tools |= add_custom;
        has_namespace |= add_ns;
        (custom_tools && !native_custom_tools(provider))
            || (provider == Provider::Meta && has_additional)
            || (provider == Provider::Kimi && (has_namespace || has_additional))
    } else {
        false
    }
}

// Both the trigger and the opaque item replayed on later turns would be
// discarded by translation. Only a native Responses request can carry them.
fn requires_compaction(format: Format, body: &Value) -> bool {
    format == Format::Responses
        && body["input"].as_array().is_some_and(|items| {
            items.iter().any(|i| matches!(i["type"].as_str(), Some("compaction_trigger" | "compaction")))
        })
}

fn can_compact(provider: Provider, passthrough: bool) -> bool {
    passthrough && matches!(provider, Provider::Codex | Provider::Xai)
}

fn compaction_refusal(model: &str) -> String {
    format!(
        "{model} has no route that supports remote Codex compaction. Set `capabilities.remote_compaction = \"unsupported\"` in this model's provider entry so Codex compacts locally"
    )
}

/// Exclude accounts that cannot honor a requested residency or carry a compaction.
/// A non-Codex caller (`codex_client` false) on a Codex subscription with Sign in with
/// ChatGPT on goes to the public API on the grant, which can't carry a residency: with
/// one asked for, those accounts sit out too, rather than drop it or fall back to the
/// outer sign-in. `Err` when every account that could serve a compaction is one that
/// can't. Reads only, so inspection uses it too.
pub(crate) fn ineligible_accounts(
    app: &App,
    format: Format,
    body: &Value,
    model: &str,
    only: Option<&crate::accounts::Only>,
    residency: bool,
    codex_client: bool,
) -> Result<Vec<String>, String> {
    let mut excluded: Vec<String> = if residency {
        app.pool
            .all()
            .into_iter()
            .filter(|a| a.provider != Provider::Codex || !a.is_oauth() || crate::siwc::route(a, codex_client))
            .map(|a| a.id.clone())
            .collect()
    } else {
        Vec::new()
    };
    if requires_compaction(format, body) {
        let serving: Vec<_> = app
            .pool
            .all()
            .into_iter()
            .filter(|a| {
                let disabled = a.state.lock().disabled;
                !excluded.contains(&a.id)
                    && !disabled
                    && !a.held_out_for(codex_client)
                    && app.pool.resolve_account(a, model, only).is_some()
            })
            .collect();
        let cannot = |a: &Account| {
            let passthrough =
                a.provider.wires().contains(&format) && !needs_tool_translation(a.provider, format, body, None);
            !can_compact(a.provider, passthrough)
        };
        if !serving.is_empty() && serving.iter().all(|a| cannot(a)) {
            return Err(compaction_refusal(model));
        }
        excluded.extend(serving.iter().filter(|a| cannot(a)).map(|a| a.id.clone()));
    }
    Ok(excluded)
}

/// The wire an attempt on one account uses, decided before anything is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AttemptShape {
    /// The client's own format is one of the provider's wires: its body is sent as it came.
    pub(crate) passthrough: bool,
    /// The wire the provider is spoken to in.
    pub(crate) native: Format,
    /// Always when translating (the answer is re-rendered), and for Codex subscriptions.
    pub(crate) upstream_stream: bool,
    pub(crate) devin: bool,
}

/// What stays the same on every attempt of one request.
#[derive(Clone)]
pub(crate) struct PlanInput<'a> {
    pub(crate) format: Format,
    pub(crate) body: Cow<'a, Value>,
    pub(crate) raw_body: Option<&'a LazyBody>,
    pub(crate) headers: &'a HeaderMap,
    pub(crate) stream: bool,
    /// The canonical model the client asked for, without its reasoning suffix.
    pub(crate) model: &'a str,
    pub(crate) suffix: Option<&'a Reasoning>,
    pub(crate) cfg: &'a crate::config::Config,
    pub(crate) requested_cache: &'a crate::cache::Requested,
    pub(crate) cache_key: Option<&'a str>,
    pub(crate) cache_scope: &'static str,
    /// The client asked for a Codex residency.
    pub(crate) residency: bool,
    /// Which Claude account made each advisor call, so another account gets none of them.
    pub(crate) advisor_owners: Option<&'a crate::state::AdvisorOwners>,
    /// Which Antigravity account emitted each `thoughtSignature`, for cross-account scrubbing.
    pub(crate) ag_signatures: Option<&'a crate::state::SignatureOwners>,
}

/// Translation work the attempts of one request share.
#[derive(Default)]
pub(crate) struct PlanMemo {
    full_body: Option<Value>,
    parsed: Option<Request>,
    shortened: Option<(Request, HashMap<String, String>)>,
}

/// What one attempt sends.
pub(crate) struct Plan {
    pub(crate) shape: AttemptShape,
    pub(crate) wire: WireRequest,
    /// Generation controls dropped: by a translation, or Claude fast mode on an account
    /// that can't run it (`upstream::claude_speed_downgrade`). `None` when nothing could be.
    pub(crate) control_downgrades: Option<Vec<&'static str>>,
}

/// Why a request can't be sent on this account, and what the client is told.
pub(crate) struct Refusal {
    pub(crate) status: u16,
    pub(crate) body: Value,
    pub(crate) message: String,
    /// The cache policy that refused it, when the cache hints did.
    pub(crate) cache_policy: Option<crate::cache::Policy>,
    /// Controls the translation had already dropped.
    pub(crate) control_downgrades: Option<Vec<&'static str>>,
}

impl Refusal {
    fn new(format: Format, status: u16, message: impl Into<String>) -> Box<Self> {
        let message = message.into();
        Box::new(Self {
            status,
            body: formats::error_body(format, status, &message),
            message,
            cache_policy: None,
            control_downgrades: None,
        })
    }
}

/// Records a refusal on the request's log and answers it.
fn refuse(tracker: &mut Tracker, refusal: Refusal) -> Reply {
    note_downgrades(tracker, refusal.control_downgrades.unwrap_or_default());
    if let Some(policy) = refusal.cache_policy {
        tracker.cache_policy(policy);
    }
    tracker.finish(refusal.status, &Usage::default(), Some(refusal.message));
    Reply::Error(refusal.status, refusal.body)
}

fn note_downgrades(tracker: &mut Tracker, dropped: Vec<&'static str>) {
    for reason in &dropped {
        if crate::diagnostics::warn_once(reason, std::time::Duration::from_secs(600)) {
            tracing::warn!(request_id = tracker.log.id, reason, "generation control dropped");
        }
    }
    tracker.log.control_downgrades = dropped;
}

/// How a request goes to this account, or why it can't. Reads nothing but its inputs.
pub(crate) fn attempt_shape(input: &PlanInput, acct: &Account) -> Result<AttemptShape, Box<Refusal>> {
    let provider = acct.provider;
    // Sign in with ChatGPT's public API takes no residency: a non-Codex caller's request
    // on its grant would go without it.
    if input.residency && (provider != Provider::Codex || !acct.is_oauth() || crate::siwc::applies(acct, input.headers))
    {
        let message = "Requested Codex residency requires a Codex subscription route; this route cannot honor it";
        return Err(Refusal::new(input.format, 400, message));
    }
    if input.body["previous_response_id"].is_string()
        && ((provider == Provider::Codex && acct.is_oauth()) || !provider.wires().contains(&Format::Responses))
    {
        let message =
            "Previous response is unavailable; resend the full conversation input without previous_response_id";
        return Err(Box::new(Refusal {
            status: 400,
            body: json!({"error":{"message":message,"type":"invalid_request_error","code":"previous_response_not_found","param":"previous_response_id"}}),
            message: message.into(),
            cache_policy: None,
            control_downgrades: None,
        }));
    }
    let devin = provider == Provider::Devin;
    let passthrough = provider.wires().contains(&input.format)
        && !needs_tool_translation(provider, input.format, &input.body, input.raw_body);
    if requires_compaction(input.format, &input.body) && !can_compact(provider, passthrough) {
        return Err(Refusal::new(input.format, 400, compaction_refusal(input.model)));
    }
    let native = if passthrough { input.format } else { provider.wires().first().copied().unwrap_or(Format::Chat) };
    let upstream_stream = !passthrough || input.stream || (provider == Provider::Codex && acct.is_oauth());
    Ok(AttemptShape { passthrough, native, upstream_stream, devin })
}

/// The exact request one attempt sends to `acct`: URL, headers and body bytes,
/// or the refusal the client gets instead. It neither sends nor records
/// anything: the caller logs the outcome, and passes in the provider session
/// it chose, so planning never creates one.
pub(crate) fn plan_attempt(
    input: PlanInput,
    acct: &Account,
    upstream_model: &str,
    provider_session: &str,
    memo: &mut PlanMemo,
    devin_turns: &mut crate::devin::RequestTurns,
) -> Result<Plan, Box<Refusal>> {
    let shape = attempt_shape(&input, acct)?;
    let AttemptShape { passthrough, native, upstream_stream, devin } = shape;
    let provider = acct.provider;
    let cfg = input.cfg;
    let format = input.format;
    let raw_native = input.raw_body.filter(|_| passthrough);
    let credentials =
        (raw_native.is_some() && matches!(provider, Provider::Claude | Provider::Codex)).then(|| upstream::creds(acct));
    // Non-Codex callers on a Codex sign-in with Sign in with ChatGPT on use its grant.
    let siwc = (provider == Provider::Codex && crate::siwc::applies(acct, input.headers))
        .then(|| crate::siwc::Route { keep_effort: input.suffix.is_some() });
    let mut deferred = raw_native.map_or_else(Vec::new, |raw| {
        upstream::deferred_fields(
            provider,
            credentials.as_ref().is_some_and(|creds| creds.2),
            cfg,
            input.headers,
            native,
            raw,
        )
    });
    // Its `configuration_update` items fold into the top-level effort, so `input` is edited.
    if siwc.is_some()
        && raw_native.and_then(|raw| raw.raw("input")).is_some_and(|input| input.contains("configuration_update"))
    {
        deferred.retain(|field| *field != "input");
    }
    // Advisor blocks another account made are taken out, which needs the messages parsed.
    let advisor_owners = input.advisor_owners.filter(|_| provider == Provider::Claude && passthrough);
    if advisor_owners.is_some()
        && raw_native.and_then(|raw| raw.raw("messages")).is_some_and(upstream::raw_may_have_advisor_blocks)
    {
        deferred.retain(|field| *field != "messages");
    }
    // So are empty text blocks, for Anthropic itself.
    if deferred.contains(&"messages")
        && provider == Provider::Claude
        && raw_native.and_then(|raw| raw.raw("messages")).is_some_and(upstream::raw_may_have_empty_text)
        && uses_official_claude_base(acct)
    {
        deferred.retain(|field| *field != "messages");
    }
    // A request that isn't native Claude Code replaying signed thinking with its messages
    // left unparsed: whether it does is read from the raw text.
    let signed_raw_thinking = provider == Provider::Claude
        && !upstream::is_claude_code(input.headers)
        && deferred.contains(&"messages")
        && raw_native.and_then(|raw| raw.raw("messages")).is_some_and(upstream::raw_messages_may_have_signed_thinking);
    let mut names = HashMap::new();
    let mut advisor_ids = Vec::new();
    let (mut body, original) = if passthrough {
        let mut b = match input.raw_body {
            Some(raw) if !deferred.is_empty() => raw.with_deferred(&deferred),
            Some(raw) => raw.clone().into_value(),
            None => input.body.into_owned(),
        };
        if provider == Provider::Xai && native_responses_has_audio(&b) {
            return Err(Refusal::new(format, 400, format!("{} does not support audio inputs", provider.as_str())));
        }
        if let Some(r) = input.suffix {
            apply_native_reasoning(native, &mut b, r, upstream_model);
        }
        if let Some(owners) = advisor_owners {
            let strip = upstream::strip_foreign_advisor_blocks(&mut b, &acct.id, |id| owners.lookup(id));
            if strip.stripped > 0 {
                tracing::info!(account = ?crate::diagnostics::fingerprint(Some(&acct.id)), stripped = strip.stripped,
                    "removed advisor blocks another Claude account made");
                // The history changed under any signed thinking, native Claude Code's too.
                let signed = upstream::messages_have_signed_thinking(&b["messages"]);
                upstream::bind_preserved_thinking(&mut b, upstream_model, signed);
            }
            advisor_ids = strip.unknown;
        }
        if signed_raw_thinking {
            upstream::bind_preserved_thinking(&mut b, upstream_model, true);
        }
        (b, None)
    } else {
        let original: &Value = match input.raw_body {
            Some(raw) => memo.full_body.get_or_insert_with(|| raw.clone().into_value()),
            None => &input.body,
        };
        if memo.parsed.is_none() {
            let body = if format == Format::Gemini {
                let mut body = original.clone();
                body["model"] = input.model.into();
                Cow::Owned(body)
            } else {
                Cow::Borrowed(original)
            };
            let mut r = formats::parse_request(format, &body).map_err(|e| Refusal::new(format, 400, e))?;
            if input.suffix.is_some() {
                r.reasoning = input.suffix.cloned();
            }
            memo.parsed = Some(r);
        }
        let parsed = memo.parsed.as_ref().unwrap();
        let req = if native != Format::Claude && has_long_tool_names(parsed) {
            let (req, mapping) = memo.shortened.get_or_insert_with(|| {
                let mut req = parsed.clone();
                let mapping = shorten_tool_names(&mut req);
                (req, mapping)
            });
            names = mapping.clone();
            &*req
        } else {
            parsed
        };
        if req.has_audio() && (devin || matches!(provider, Provider::Claude | Provider::Xai)) {
            return Err(Refusal::new(format, 400, format!("{} does not support audio inputs", provider.as_str())));
        }
        let in_place_claude_system = provider == Provider::Claude
            && native == Format::Claude
            && !devin
            && uses_official_claude_base(acct)
            && formats::claude::supports_mid_session_system(upstream_model);
        let hoisted = (devin || (!matches!(native, Format::Chat | Format::Responses) && !in_place_claude_system))
            .then(|| formats::hoist_instructions(req))
            .flatten();
        let req = hoisted.as_ref().unwrap_or(req);
        if native == Format::Claude
            && !devin
            && let Err(message) = formats::claude::validate_thinking_budget(req, upstream_model)
        {
            return Err(Refusal::new(format, 400, message));
        }
        let official_codex = siwc
            .is_some_and(|_| crate::siwc::credentials(acct).1.trim_end_matches('/') == upstream::OPENAI_API)
            || (siwc.is_none() && uses_official_codex_base(acct));
        let translated = match native {
            _ if devin => crate::devin::build_request(req, upstream_model),
            Format::Claude => formats::claude::build_request(req, upstream_model),
            Format::Responses => formats::responses::build_request(
                req,
                upstream_model,
                &formats::responses::BuildOpts {
                    chatgpt_backend: provider == Provider::Codex && acct.is_oauth(),
                    custom_tools: native_custom_tools(provider),
                    default_reasoning: provider == Provider::Codex,
                    // Only API-key Codex (`!acct.is_oauth()`) sends native `input_file`; ChatGPT OAuth
                    // backend and non-Codex Responses providers get safe decoded text / placeholders.
                    supports_input_file: provider == Provider::Codex && !acct.is_oauth(),
                    emit_assistant_phase: official_codex
                        && formats::responses::should_emit_assistant_phase(provider == Provider::Codex, upstream_model),
                },
            ),
            Format::Gemini => formats::gemini::build_request(req, upstream_model),
            Format::Chat => formats::chat::build_request(req, upstream_model),
        };
        (translated, Some(original))
    };
    let mut control_downgrades = original.map(|original| {
        let openai =
            provider == Provider::Codex && (upstream_model.starts_with("gpt-5") || upstream_model.starts_with("gpt-6"));
        let mut dropped = formats::generation_controls(&mut body, native, openai, cfg.translation.allow_service_tier);
        let verbosity_requested = format == Format::Chat && original["verbosity"].is_string()
            || format == Format::Responses && original["text"]["verbosity"].is_string();
        if verbosity_requested && !matches!(native, Format::Chat | Format::Responses) {
            dropped.push("verbosity_unsupported");
        }
        if matches!(format, Format::Chat | Format::Responses)
            && original["service_tier"].is_string()
            && !matches!(native, Format::Chat | Format::Responses)
        {
            dropped.push("service_tier_not_enabled");
        }
        dropped
    });
    // Only a native Claude body can carry `speed`: translation has no field for it.
    if provider == Provider::Claude
        && let Some(reason) = upstream::claude_speed_downgrade(acct, cfg, upstream_model, &body)
    {
        control_downgrades.get_or_insert_with(Vec::new).push(reason);
    }
    let rejected = |body: &Value, reason: &str, downgrade: Option<String>| {
        let mut policy =
            crate::cache::Policy::for_request(input.requested_cache, body, native, input.cache_scope, downgrade);
        policy.applied = "rejected";
        policy.key_scope = "not_sent";
        let mut refusal = Refusal::new(format, 400, reason);
        refusal.cache_policy = Some(policy);
        refusal.control_downgrades = control_downgrades.clone();
        refusal
    };
    let cache_downgrade = match original {
        Some(original) => match formats::preserve_cache_hints(format, native, original, &mut body) {
            Ok(downgrade) => downgrade,
            Err(message) => return Err(rejected(&body, &message, Some(message.clone()))),
        },
        None => None,
    };
    if let Some(reason) = &cache_downgrade
        && cfg.prompt_cache.on_incompatible == crate::cache::Incompatible::Reject
    {
        return Err(rejected(&body, reason, cache_downgrade.clone()));
    }
    if native == Format::Claude
        && !devin
        && let Err(message) = formats::claude::validate_native_thinking_budget(&body, upstream_model)
    {
        let mut refusal = Refusal::new(format, 400, message);
        refusal.control_downgrades = control_downgrades;
        return Err(refusal);
    }
    let requested = input.requested_cache;
    let cache_defaults = passthrough
        || (!requested.explicit_mode && !requested.markers)
        || (cache_downgrade.is_some()
            && cfg.prompt_cache.on_incompatible == crate::cache::Incompatible::Automatic
            && requested.markers);
    if provider == Provider::Antigravity
        && let Some(owners) = input.ag_signatures
    {
        let scrubbed =
            crate::antigravity::scrub_foreign_signatures(&mut body, upstream_model, &acct.id, |sig| owners.lookup(sig));
        if scrubbed > 0 {
            tracing::info!(
                account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                scrubbed,
                "scrubbed foreign Antigravity thought signatures before failover"
            );
        }
    }
    let prepared = upstream::prepare_with_credentials(
        &Target {
            acct,
            cfg,
            client_headers: input.headers,
            model: upstream_model,
            wire: native,
            passthrough,
            stream: upstream_stream,
            count_tokens: false,
            cache_key: input.cache_key,
            cache_defaults,
            provider_session: Some(provider_session),
            siwc,
        },
        body,
        credentials,
        devin_turns,
    );
    let mut policy = match input.raw_body {
        Some(raw) if !deferred.is_empty() => {
            crate::cache::Policy::for_lazy(requested, raw, &prepared.body, &deferred, native, input.cache_scope)
        }
        _ => crate::cache::Policy::for_request(requested, &prepared.body, native, input.cache_scope, cache_downgrade),
    };
    if prepared.headers.iter().any(|(name, _)| name == "x-grok-conv-id") {
        policy.key_scope = input.cache_scope;
    }
    let mut prepared = prepared;
    // A 1h breakpoint in a field left unparsed still needs its beta.
    if provider == Provider::Claude
        && !(passthrough && upstream::is_claude_code(input.headers))
        && let Some(raw) = input.raw_body.filter(|_| !deferred.is_empty())
        && deferred.iter().any(|field| raw.raw(field).is_some_and(upstream::raw_has_long_cache_ttl))
    {
        upstream::ensure_claude_beta(&mut prepared.headers, upstream::CLAUDE_EXTENDED_CACHE_TTL_BETA);
    }
    let fast = prepared.body.get("speed").and_then(Value::as_str) == Some("fast");
    let payload = match (prepared.raw, input.raw_body) {
        (Some(raw), _) => raw.into(),
        (None, Some(raw)) if !deferred.is_empty() => raw.serialize_prepared(&prepared.body, &deferred),
        (None, Some(raw)) if passthrough => {
            let mut out = Vec::with_capacity(raw.raw_len().saturating_add(256));
            serde_json::to_writer(&mut out, &prepared.body).expect("a JSON value serializes to memory");
            out.into()
        }
        (None, _) => serde_json::to_vec(&prepared.body).unwrap_or_default().into(),
    };
    if !passthrough && let Some(restore) = &prepared.tool_restore {
        for (upstream, orig) in &restore.by_upstream {
            names.entry(upstream.clone()).or_insert_with(|| orig.name.clone());
        }
    }
    Ok(Plan {
        shape,
        wire: WireRequest {
            url: prepared.url,
            headers: prepared.headers,
            payload,
            policy,
            names,
            fast,
            compressed: false,
            advisor_ids,
            tool_restore: prepared.tool_restore,
        },
        control_downgrades,
    })
}

async fn execute_inner(app: Arc<App>, mut call: Call, budget: &mut RetryBudget) -> Reply {
    let mut pending_selection = call.routing_selection.take();
    let cfg = app.cfg();
    let residency = upstream::residency_requirement(&call.headers).ok().flatten();
    // A native Codex client never goes on a Sign in with ChatGPT grant; anyone else does
    // where one is on, which changes which holds keep an account away.
    let codex_client = crate::clients::is_codex(&call.headers);
    let raw_model = call.requested_model();
    if raw_model.is_empty() {
        return error_reply(call.format, 400, "`model` is required");
    }
    let (model, suffix) = ir::split_model_suffix(&raw_model);
    let (only, model) = app.pool.route(&model);
    let model = app.pool.canonical(&model, only.as_ref());
    let mut tracker = Tracker::new(&app, call.format, call.stream, call.transport, &model);
    tracker.resume_routes(&mut budget.recovery);
    tracker.group_routes.clone_from(&budget.recovery.group_routes);
    if let Some(routes) = &tracker.group_routes {
        tracker.log.routing_attempts.append(&mut routes.lock());
    }
    tracker.client_app(&call.headers);
    let routing_body = call.routing_fields();
    tracker.requested_speed(&routing_body);
    tracker.session(call.session.as_deref(), call.session_source, &cfg);
    let requested_cache = match &call.raw_body {
        Some(raw) => crate::cache::Requested::of_lazy(raw, &routing_body),
        None => crate::cache::Requested::of(&routing_body),
    };
    tracker.latency_context = cfg.latency_routing.then(|| match &call.raw_body {
        Some(raw) => {
            crate::latency::Context::with_len(&routing_body, call.transport, requested_cache.intent, raw.compact_len())
        }
        None => crate::latency::Context::with_intent(&routing_body, call.transport, requested_cache.intent),
    });

    let mut preparation_cache: PreparationCache = None;
    let mut corrected_replay: PreparationCache = None;
    let mut memo = PlanMemo::default();
    let mut tried: Vec<String> = Vec::new();
    let mut residency_excluded = match ineligible_accounts(
        &app,
        call.format,
        &routing_body,
        &model,
        only.as_ref(),
        residency.is_some(),
        codex_client,
    ) {
        Ok(ids) => ids,
        Err(message) => {
            budget.unsupported_compaction = true;
            tracker.finish(400, &Usage::default(), Some(message.clone()));
            return error_reply(call.format, 400, &message);
        }
    };
    let ag_tos_pause = app.antigravity_tos_paused_until();
    let mut ag_tos_blocked = false;
    if let Some(pause_until) = ag_tos_pause {
        if let Some(pinned) = &call.pinned_account
            && pinned.provider == Provider::Antigravity
            && pinned.watch.is_none()
        {
            let msg = antigravity_tos_pause_message(pause_until);
            let wait = seconds_until(pause_until);
            tracker.finish(503, &Usage::default(), Some(msg.clone()));
            return Reply::Error(503, with_retry_after(formats::error_body(call.format, 503, &msg), wait));
        }
        for a in app.pool.all() {
            if a.provider == Provider::Antigravity && a.watch.is_none() {
                if !a.state.lock().disabled && app.pool.resolve_account(&a, &model, only.as_ref()).is_some() {
                    ag_tos_blocked = true;
                }
                if !residency_excluded.contains(&a.id) {
                    residency_excluded.push(a.id.clone());
                }
            }
        }
    }
    let mut refreshed: Vec<String> = budget.recovery.refreshed.iter().cloned().collect();
    let mut last_error: Option<(u16, Value)> = None;
    let mut retry_same: Option<String> = None;
    let mut uncompressed_fallback = false;
    let mut pending_compression_latch: Option<(String, u16)> = None;
    // Same-account retries for blips (capacity errors, soft rate limits).
    let mut soft_tries: HashMap<String, u32> = HashMap::new();
    // A pinned call (the dashboard's account test) gets exactly one account:
    // its failure is the answer, never a reason to try another account.
    let attempts = if call.pinned_account.is_some() { 1 } else { (cfg.request_retry as usize).clamp(1, MAX_ACCOUNTS) };
    let first_token =
        (cfg.first_token_timeout_seconds > 0).then(|| std::time::Duration::from_secs(cfg.first_token_timeout_seconds));
    let inferred = call.session_source == Some(crate::affinity::INFERRED_SOURCE);
    // A per-request random id would split the provider's cache rather than route to it.
    let (cache_key, cache_scope) = crate::cache::key(
        &call.headers,
        &routing_body,
        call.session.as_deref(),
        call.session_source,
        &cfg.prompt_cache,
    );

    let lazy_fields = match routing_body {
        Cow::Owned(fields) => Some(fields),
        Cow::Borrowed(_) => None,
    };
    // A subagent's first request may join its parent session's account.
    let parent = (cfg.session_affinity && cfg.session_affinity_subagents)
        .then(|| crate::affinity::parent_session(&call.headers, &call.identity_fields()))
        .flatten();

    while tried.len() < attempts {
        // The last attempt's slot goes back first: it is never held while this one waits,
        // picks or refreshes, or waits for itself.
        tracker.slot = None;
        let excluded: Vec<_> = tried.iter().chain(&residency_excluded).chain(&budget.skipped).cloned().collect();
        // Past the budget, the error so far is the answer rather than another wait.
        if !budget.available() {
            break;
        }
        let pin = retry_same.take();
        // A retry on a temporary detour must stay on that account without
        // replacing the session's long-lived assignment to its original account.
        let retry = pin.as_deref().and_then(|id| app.pool.get(id)).and_then(|account| {
            if tried.contains(&account.id)
                || account.state.lock().disabled
                || account.held_out_for(codex_client)
                || account.cooling_until(&model).is_some()
            {
                return None;
            }
            app.pool.resolve_account(&account, &model, only.as_ref()).map(|model| crate::affinity::Selected {
                account,
                model,
                strategy: cfg.routing,
                reason: "retry_same",
                previous_account: None,
            })
        });
        // A search correction is scoped to the refusing account. If it
        // disappeared or paused in the meantime, return its original refusal.
        if corrected_replay.is_some() && retry.is_none() {
            budget.terminal = true;
            break;
        }
        // A generated id only threads previous_response_id continuations; it must not
        // create an assignment for every request that arrives without a session.
        let picked = if let Some(retry) = retry {
            Ok(retry)
        } else if let Some(pinned) = &call.pinned_account {
            match app.pool.resolve_account(pinned, &model, only.as_ref()) {
                Some(m) => Ok(crate::affinity::Selected {
                    account: pinned.clone(),
                    model: m,
                    strategy: cfg.routing,
                    reason: "pinned_test",
                    previous_account: None,
                }),
                None => Err((404, format!("that account doesn't serve model `{model}`"))),
            }
        } else if cfg.session_affinity && call.session.is_some() && call.session_source != Some("generated_response") {
            app.sessions.pick_session_with_context(
                &app.pool,
                &cfg,
                &model,
                call.session.as_deref(),
                inferred,
                &excluded,
                only.as_ref(),
                tracker.latency_context.as_ref(),
                parent.as_ref(),
                codex_client,
            )
        } else {
            match app.sessions.pick_unbound(
                &app.pool,
                &cfg,
                &model,
                &excluded,
                pin.as_deref(),
                only.as_ref(),
                codex_client,
            ) {
                Pick::Ok(a, m) => Ok(crate::affinity::Selected {
                    reason: if pin.as_deref() == Some(a.id.as_str()) {
                        "retry_same"
                    } else if !cfg.session_affinity {
                        "affinity_disabled"
                    } else {
                        "missing_session"
                    },
                    account: a,
                    model: m,
                    strategy: cfg.routing,
                    previous_account: None,
                }),
                Pick::Cooling(until) => Err((
                    429,
                    format!(
                        "all accounts for {model} are rate limited; next available in {}s",
                        (until - Utc::now()).num_seconds().max(1)
                    ),
                )),
                Pick::None => Err((404, format!("no available account serves model `{model}`"))),
            }
        };
        let mut selected = match picked {
            Ok(pair) => pair,
            Err((mut status, mut msg)) => {
                if residency.is_some() && status == 404 {
                    status = 400;
                    msg = "Requested Codex residency requires an available Codex subscription route".into();
                }
                if last_error.is_none()
                    && status == 404
                    && ag_tos_blocked
                    && let Some(pause_until) = ag_tos_pause
                {
                    let msg = antigravity_tos_pause_message(pause_until);
                    let wait = seconds_until(pause_until);
                    tracker.finish(503, &Usage::default(), Some(msg.clone()));
                    return Reply::Error(503, with_retry_after(formats::error_body(call.format, 503, &msg), wait));
                }
                // Judged by the accounts this request could reach, including those it tried.
                let scope = LimitScope::for_call(&call, only.as_ref(), &residency_excluded, budget, codex_client);
                tracker.unavailable(&scope);
                let left =
                    |status, body, refusals| no_account_left(&app, call.format, &model, &scope, status, body, refusals);
                if let Some((s, b)) = last_error {
                    let (s, b) = left(s, b, false);
                    tracker.finish(s, &Usage::default(), Some(error_message(&b.to_string())));
                    return Reply::Error(s, b);
                }
                let (status, body) = left(status, formats::error_body(call.format, status, &msg), true);
                tracker.finish(status, &Usage::default(), Some(error_message(&body.to_string())));
                return Reply::Error(status, body);
            }
        };
        // Native eligibility checks can assign a session before HTTP sends anything.
        // Keep that decision when this selection merely reuses the same assignment.
        if let Some(pending) = pending_selection.take()
            && selected.reason == "session_reused"
            && selected.account.id == pending.account.id
            && matches!(pending.reason, "new_session" | "quota_exhausted" | "parent_session" | "account_unavailable")
        {
            selected.reason = pending.reason;
            selected.strategy = pending.strategy;
            selected.previous_account = pending.previous_account;
        }
        if !budget.take(&model, &selected.account.id) {
            break;
        }
        tracker.selected(&selected);
        // A non-Codex caller on a sign-in with Sign in with ChatGPT on goes on its grant,
        // never on the outer token: a grant that can't serve moves the request on. The
        // account is readied before its slot is taken: a renewal, or a wait for another
        // process's lock on the file, never holds a slot.
        let siwc = crate::siwc::applies(&selected.account, &call.headers);
        {
            let acct = &selected.account;
            if siwc {
                if let Err(e) = crate::siwc::ready(&app, acct).await {
                    tracker.attempt_result(401, Some("credential_refresh"));
                    tracker.diagnostic_failure(crate::diagnostics::Failure::classified("siwc_unavailable"));
                    tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                        "Sign in with ChatGPT can't serve this request: {e:#}");
                    app.broadcast("accounts", Value::Null);
                    tried.push(acct.id.clone());
                    last_error = Some((401, formats::error_body(call.format, 401, &format!("{e:#}"))));
                    continue;
                }
            } else if let Err(e) = crate::oauth::ensure_ready(&app, acct).await {
                tracker.attempt_result(401, Some("credential_refresh"));
                let failure = crate::diagnostics::Failure {
                    kind: "credential_refresh",
                    causes: crate::diagnostics::cause_chain(e.as_ref()),
                };
                tracker.diagnostic_failure(failure.clone());
                tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                    failure_kind = failure.kind, error_causes = ?failure.causes, "credential refresh failed");
                // Waiting for a sign-in already keeps it out; a cooldown would hide why. Another
                // process refreshing the same file is no fault of the account either.
                if !acct.held_out() && !crate::oauth::lock_busy(&e) {
                    acct.cool(None, Utc::now() + Duration::minutes(5), &format!("token refresh failed: {e}"));
                }
                tried.push(acct.id.clone());
                last_error = Some((401, formats::error_body(call.format, 401, &format!("token refresh failed: {e}"))));
                continue;
            }
        }
        // A slot on the account (`max-concurrent-per-account`). The last attempt gave its
        // own back at the top of the loop, so a retry never waits for itself.
        let limit = selected.account.concurrency_limit(&cfg);
        let gate = selected.account.concurrency();
        let slot = match gate.try_acquire(limit) {
            Some(slot) => Some(slot),
            None => {
                let wait = std::time::Duration::from_secs(cfg.account_concurrency_wait_seconds)
                    .min(RETRY_BUDGET.saturating_sub(budget.started.elapsed()));
                tracing::info!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&selected.account.id)),
                    limit, wait_seconds = wait.as_secs(), "account has every request slot taken; waiting for one");
                gate.acquire(limit, wait).await
            }
        };
        let Some(slot) = slot else {
            // Clients read it: it never names the account (a label is often an email).
            let msg = format!(
                "the selected account is busy: {limit} requests are already in flight on it, and none finished in time"
            );
            let body = with_retry_after(formats::error_body(call.format, 429, &msg), BUSY_RETRY_AFTER);
            tried.push(selected.account.id.clone());
            // Its own limit turned the request away, not a failure of the account, whether
            // another account answers or not.
            tracker.attempt_result(429, Some("account_busy"));
            tracker.acct = None;
            // Another account with a free slot may take it, if the session's policy lets it
            // go there (`never` keeps it on its account); otherwise waiting again would only
            // stack waits.
            let kept = cfg.session_affinity
                && call.session.is_some()
                && call.session_source != Some("generated_response")
                && cfg.rebind_on(&model, Some(&selected.model)) == crate::config::RebindOn::Never;
            let others: Vec<String> = excluded.iter().chain(&tried).cloned().collect();
            if !kept
                && call.pinned_account.is_none()
                && another_slot_free(&app, &cfg, &model, only.as_ref(), &others, codex_client)
            {
                last_error = Some((429, body));
                continue;
            }
            tracker.unavailable(&LimitScope::for_call(&call, only.as_ref(), &residency_excluded, budget, codex_client));
            tracker.finish(429, &Usage::default(), Some(msg));
            return Reply::Error(429, body);
        };
        tracker.slot = Some(slot);
        tracker.slot_ready();
        // An inferred assignment is a best guess: it is written in the background, so
        // requests without a session id never wait for the disk. Other new assignments
        // are written while the provider is contacted, and are durable before the
        // client sees any of the answer.
        let mut durable = if inferred { None } else { app.sessions.begin_persist(&selected) };
        let (acct, upstream_model) = (selected.account, selected.model);
        // Consumed on this attempt only so refresh/connect/timeout failovers never leak it.
        let compression_latch = pending_compression_latch.take().filter(|(id, _)| id == &acct.id);
        tracker.epoch = acct.attempt_epoch();
        let epoch = tracker.epoch;
        let provider = acct.provider;
        // An API-key dashboard probe is pinned and cannot retry. OAuth probes
        // still need the original body if refreshing a refused token succeeds.
        let body = if call.pinned_account.is_some() && lazy_fields.is_none() && !acct.is_oauth() {
            Cow::Owned(call.body.take())
        } else {
            Cow::Borrowed(lazy_fields.as_ref().unwrap_or(&call.body))
        };
        let input = PlanInput {
            format: call.format,
            body,
            raw_body: call.raw_body.as_ref(),
            headers: &call.headers,
            stream: call.stream,
            model: &model,
            suffix: suffix.as_ref(),
            cfg: &cfg,
            requested_cache: &requested_cache,
            cache_key: cache_key.as_deref(),
            cache_scope,
            residency: residency.is_some(),
            advisor_owners: Some(&app.advisor_owners),
            ag_signatures: Some(&app.ag_signatures),
        };
        let AttemptShape { passthrough, native, upstream_stream, devin } = match attempt_shape(&input, &acct) {
            Ok(shape) => shape,
            Err(refusal) => return refuse(&mut tracker, *refusal),
        };
        let provider_session =
            app.sessions.provider_session(call.session.as_deref(), &acct, cfg.provider_session_idle_seconds);
        let compress_codex = cfg.codex_request_compression
            && !siwc
            && !uncompressed_fallback
            && !app.codex_compression_disabled.load(std::sync::atomic::Ordering::Relaxed)
            && provider == Provider::Codex
            && acct.is_oauth()
            && upstream_stream;
        let compress_claude = cfg.claude_request_compression && !uncompressed_fallback && provider == Provider::Claude;
        let preparation_key = (
            acct.id.clone(),
            upstream_model.clone(),
            native,
            format!("{}:{provider_session}", upstream::credential_stamp(&acct)),
            compress_codex || compress_claude,
        );
        // Antigravity and Devin stamp each prepared request with fresh request and
        // session ids, so a retry must prepare again rather than resend them.
        let memoizable = !matches!(provider, Provider::Antigravity | Provider::Devin);
        let prepared = if let Some((key, retry)) = corrected_replay.take() {
            if key != preparation_key {
                budget.terminal = true;
                break;
            }
            retry
        } else if let Some((_, cached)) =
            preparation_cache.as_ref().filter(|(key, _)| memoizable && key == &preparation_key)
        {
            cached.clone()
        } else {
            let mut plan = match plan_attempt(
                input,
                &acct,
                &upstream_model,
                &provider_session,
                &mut memo,
                &mut budget.devin_turns,
            ) {
                Ok(plan) => plan,
                Err(refusal) => return refuse(&mut tracker, *refusal),
            };
            // A new plan's reasons replace the last account's, even when it dropped nothing.
            note_downgrades(&mut tracker, plan.control_downgrades.unwrap_or_default());
            if !siwc
                && should_compress_codex_request(
                    &app,
                    &cfg,
                    &acct,
                    &plan.wire.url,
                    &plan.wire.headers,
                    upstream_stream,
                    uncompressed_fallback,
                )
            {
                let raw_len = plan.wire.payload.len();
                let started = Instant::now();
                #[cfg(test)]
                app.codex_compression_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                match compress_codex_zstd(plan.wire.payload.clone()).await {
                    Ok(compressed) => {
                        tracing::debug!(
                            request_id = tracker.log.id,
                            pre_compression_bytes = raw_len,
                            post_compression_bytes = compressed.len(),
                            compression_duration_ms = started.elapsed().as_millis() as u64,
                            "compressed Codex upstream request with zstd"
                        );
                        plan.wire.payload = compressed;
                        plan.wire.headers.push(("content-encoding".into(), "zstd".into()));
                        plan.wire.compressed = true;
                    }
                    Err(error) => {
                        tracing::warn!(
                            request_id = tracker.log.id,
                            error = %error,
                            "zstd compression failed; sending Codex request uncompressed"
                        );
                    }
                }
            }
            if should_compress_claude_request(
                &app,
                &cfg,
                &acct,
                &plan.wire.url,
                &plan.wire.headers,
                plan.wire.payload.len(),
                uncompressed_fallback,
            ) && let Some(compressed) = compress_claude_gzip(plan.wire.payload.clone()).await
            {
                tracing::debug!(
                    request_id = tracker.log.id,
                    pre_compression_bytes = plan.wire.payload.len(),
                    post_compression_bytes = compressed.len(),
                    "compressed Claude upstream request with gzip"
                );
                plan.wire.payload = compressed;
                plan.wire.headers.push(("content-encoding".into(), "gzip".into()));
                plan.wire.compressed = true;
            }
            if cfg.debug {
                tracing::debug!(provider = provider.as_str(), "upstream request prepared");
            }
            let wire = Arc::new(plan.wire);
            preparation_cache = Some((preparation_key.clone(), wire.clone()));
            wire
        };
        let mut names = prepared.names.clone();
        let tool_restore = prepared.tool_restore.clone();
        tracker.cache_policy(prepared.policy.clone());
        let client = app.http.for_account(&acct);
        tracker.upstream(RoutingAttempt::destination(&prepared.url), if devin { "connect_rpc" } else { "http" });
        let mut rb = client.post(&prepared.url);
        for (k, v) in &prepared.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let payload = prepared.payload.clone();
        let absolute_deadline = (cfg.stream_limits.pre_output_timeout_seconds > 0).then(|| {
            tokio::time::Instant::now() + std::time::Duration::from_secs(cfg.stream_limits.pre_output_timeout_seconds)
        });
        tracker.prepared_ms = Some(tracker.attempt_started.elapsed().as_millis() as u64);
        let send = rb.body(payload).send();
        // With no other account to move to, a slow first token is still the best answer
        // to wait for, so the deadline is longer (see `LONE_STALL_FACTOR`).
        let first_token = first_token.map(|limit| {
            let mut others: Vec<String> = excluded.clone();
            others.push(acct.id.clone());
            if another_account_free(&app, &model, only.as_ref(), &others, codex_client) {
                limit
            } else {
                limit * LONE_STALL_FACTOR
            }
        });
        // A stream's headers come before its first token; an upstream that hasn't even
        // sent those by the first-token deadline has stalled.
        let header_limit = first_token
            .filter(|_| upstream_stream)
            .into_iter()
            .chain(absolute_deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now())))
            .min();
        let sent = match header_limit {
            Some(limit) => tokio::time::timeout(limit, send).await.ok(),
            None => Some(send.await),
        };
        let Some(sent) = sent else {
            if absolute_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                let msg = "upstream pre-output deadline exceeded; inference may still be running";
                budget.terminal = true;
                tracker.finish(504, &Usage::default(), Some(msg.into()));
                return error_reply(call.format, 504, msg);
            }
            let msg = stalled_message(first_token);
            tracker.attempt_result(504, Some("upstream_stalled"));
            tracker.diagnostic_failure(crate::diagnostics::Failure::classified("upstream_stalled"));
            let benched =
                bench_stalled(&app, (&acct, epoch), &model, only.as_ref(), &residency_excluded, &msg, codex_client);
            tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                benched, "upstream sent nothing before the first-token deadline; trying another account");
            app.broadcast("accounts", Value::Null);
            tried.push(acct.id.clone());
            last_error = Some((504, formats::error_body(call.format, 504, &msg)));
            continue;
        };
        tracker.headers_ms = Some(tracker.attempt_started.elapsed().as_millis() as u64);
        let resp = match sent {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("upstream connection failed: {e}");
                tracker.attempt_result(502, Some("upstream_connect"));
                let failure = crate::diagnostics::Failure::http("upstream_connect", &e);
                tracker.diagnostic_failure(failure.clone());
                tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                    failure_kind = failure.kind, error_causes = ?failure.causes, "upstream connection failed");
                acct.attempt_error(epoch, msg.clone(), Some(Utc::now() + Duration::seconds(30)));
                app.broadcast("accounts", Value::Null);
                // A connection that never opened is a blip worth one more try on the same
                // account. Once the request went out, the provider may have run it, so it
                // moves on rather than running it twice on one account.
                // A pinned call (the account test) sends once; its failure is the answer.
                let n = soft_tries.entry(acct.id.clone()).or_default();
                if call.pinned_account.is_none() && *n < 1 && e.is_connect() {
                    *n += 1;
                    last_error = Some((502, formats::error_body(call.format, 502, &msg)));
                    // No slot is held while the retry waits: other requests may use it.
                    tracker.before_retry_wait();
                    if !budget.wait(std::time::Duration::from_secs(1)).await {
                        break;
                    }
                    retry_same = Some(acct.id.clone());
                    continue;
                }
                tried.push(acct.id.clone());
                last_error = Some((502, formats::error_body(call.format, 502, &msg)));
                continue;
            }
        };
        if let Some(durable) = durable.take() {
            let _ = durable.await;
        }

        let status = resp.status().as_u16();
        let destination = RoutingAttempt::destination(resp.url().as_str());
        tracker.upstream(destination, if devin { "connect_rpc" } else { "http" });
        tracker.attempt_result(status, None);
        if let Some(c) = tracker.usage_tap() {
            c.headers(resp.headers(), status);
        }
        crate::quota::observe(&acct, resp.headers(), epoch.quota);
        if !resp.status().is_success() {
            let headers = resp.headers().clone();
            let text = match read_bounded_error_body(resp).await {
                Ok(text) => text,
                Err(error) => {
                    tracker.diagnostic_failure(crate::diagnostics::Failure::http("upstream_body_read", &error));
                    String::new()
                }
            };
            tracker.observe_usage_text(&text);
            // Ambiguous upstream timeouts (504/524) may still be running on the origin:
            // stop before compression, quota, overload, soft-failure or account/group retries.
            if ambiguous_upstream_status(status) {
                let (msg, client_body) = ambiguous_upstream_error(call.format, status, &text, passthrough);
                let failure =
                    crate::diagnostics::Failure::classified(crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME);
                tracker.diagnostic_failure(failure.clone());
                tracing::warn!(
                    request_id = tracker.log.id,
                    account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                    status,
                    failure_kind = failure.kind,
                    "upstream timed out with unknown outcome; answering without a retry"
                );
                acct.attempt_error(epoch, format!("{status}: {msg}"), None);
                budget.terminal = true;
                tracker.finish(status, &Usage::default(), Some(msg));
                return Reply::Error(status, client_body);
            }
            let msg = error_message(&text);
            tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                status, failure_kind = crate::diagnostics::failure_kind(status, Some(&msg)), "upstream rejected request");
            if provider == Provider::Claude && (status == 429 || prepared.fast) {
                log_claude_refusal(tracker.log.id, &acct, status, prepared.fast, &headers, &text);
            }
            let client_body = if passthrough {
                serde_json::from_str(&text).unwrap_or_else(|_| formats::error_body(call.format, status, &msg))
            } else {
                formats::translated_error_body(call.format, native, status, &msg)
            };
            if let Some((_, initial_status)) = compression_latch {
                let confirmed = if initial_status == 415 {
                    !request_compression_rejected(provider, status, &text) && !matches!(status, 429 | 500..=599)
                } else {
                    matches!(status, 400 | 422) && !request_compression_rejected(provider, status, &text)
                };
                if confirmed {
                    latch_compression_off(&app, &acct, &prepared.url);
                    tracing::warn!(
                        request_id = tracker.log.id,
                        account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                        provider = provider.as_str(),
                        initial_status,
                        status,
                        "confirmed the upstream rejected request compression; sending this endpoint uncompressed requests"
                    );
                }
            }
            if prepared.compressed && !uncompressed_fallback && request_compression_rejected(provider, status, &text) {
                uncompressed_fallback = true;
                pending_compression_latch = Some((acct.id.clone(), status));
                tracing::warn!(
                    request_id = tracker.log.id,
                    account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                    provider = provider.as_str(),
                    status,
                    "upstream rejected the compressed request body; retrying once uncompressed"
                );
                let plain = match provider {
                    Provider::Claude => decompress_claude_gzip(prepared.payload.clone()).await,
                    _ => decompress_codex_zstd(prepared.payload.clone()).await,
                };
                if let Ok(plain) = plain {
                    let mut headers = prepared.headers.clone();
                    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-encoding"));
                    let plain_wire = Arc::new(WireRequest {
                        url: prepared.url.clone(),
                        headers,
                        payload: plain,
                        policy: prepared.policy.clone(),
                        names: prepared.names.clone(),
                        fast: prepared.fast,
                        compressed: false,
                        advisor_ids: prepared.advisor_ids.clone(),
                        tool_restore: prepared.tool_restore.clone(),
                    });
                    let mut fallback_key = preparation_key.clone();
                    fallback_key.4 = false;
                    preparation_cache = Some((fallback_key, plain_wire));
                } else {
                    preparation_cache = None;
                }
                if budget.remaining_attempts == 0 {
                    budget.remaining_attempts = 1;
                }
                last_error = Some((status, client_body));
                retry_same = Some(acct.id.clone());
                continue;
            }
            // The shared subscription lacks what this request needs: the request fails,
            // the account is fine. Only a route off the grant may serve it.
            if siwc && crate::siwc::unsupported_capability(&text) {
                match siwc_unsupported(&app, &call, &model, only.as_ref(), &excluded, &acct, budget, &mut tracker) {
                    true => {
                        last_error = Some((400, client_body));
                        continue;
                    }
                    false => {
                        tracker.finish(400, &Usage::default(), Some(msg));
                        return Reply::Error(400, client_body);
                    }
                }
            }
            // Fast mode's usage credits ran short: this request fails, the account is fine.
            if claude_fast_refusal(&acct, &model, &cfg, prepared.fast, status, &headers) {
                tracing::info!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                    "Claude refused fast mode on a subscription; answering without a pause or another account");
                let client_body = match upstream_retry_after(&headers) {
                    Some(wait) => with_retry_after(client_body, wait),
                    None => client_body,
                };
                budget.terminal = true;
                tracker.not_the_accounts_failure();
                tracker.finish(status, &Usage::default(), Some(msg));
                return Reply::Error(status, client_body);
            }
            // Only the Fable weekly limit is spent: only this model sits out on this account.
            if status == 429
                && let Some(until) = claude_fable_weekly_until(&acct, &headers)
            {
                acct.exhaust_for(epoch, &model, until, &format!("Fable weekly limit reached: {msg}"));
                acct.name_limit_for(epoch, &model, until, "seven_day_overage_included", until);
                app.broadcast("accounts", Value::Null);
                tried.push(acct.id.clone());
                last_error = Some((status, client_body));
                continue;
            }
            // The request itself is refused: answered at once, and the account is fine.
            if protection_refused(provider, status, &msg) {
                if let Some(retry) = search_replay(&prepared, status, budget).await {
                    preparation_cache = None;
                    corrected_replay = Some((preparation_key, retry));
                    retry_same = Some(acct.id.clone());
                    last_error = Some((status, client_body));
                    continue;
                }
                let failure = crate::diagnostics::Failure::classified("response_protection_unavailable");
                tracker.diagnostic_failure(failure.clone());
                tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                    status, failure_kind = failure.kind, "upstream refused the request as sent; answering without a retry");
                budget.terminal = true;
                tracker.finish(status, &Usage::default(), Some(msg));
                return Reply::Error(status, client_body);
            }
            // Request-scoped refusals (Cloudflare 1010, Devin content-policy/MCP 403, HTTP 405,
            // and non-Google HTTP 409) must stop before quota_exhausted checks so a concurrent
            // exhaustion cannot turn a request fault into a pool failover.
            if cloudflare_signature_block(status, &text)
                || devin_request_refusal(provider, status, &text)
                || request_scoped_status(provider, status)
            {
                let mut body = client_body;
                if call.format == Format::Responses
                    && status == 403
                    && let Some(err) = body.get_mut("error").and_then(Value::as_object_mut)
                {
                    err.insert("code".into(), "unauthorized_client".into());
                }
                budget.terminal = true;
                tracker.not_the_accounts_failure();
                tracker.finish(status, &Usage::default(), Some(msg));
                return Reply::Error(status, body);
            }
            if quota_exhausted(&acct, &model, status, &text) {
                if names_a_limit(status) {
                    mark_quota_exhausted(&acct, epoch, &model, &headers, &text);
                }
                if let (Some((claim, resets)), Some(until)) =
                    (claimed_limit(&acct, &headers), acct.cooling_until(&model))
                {
                    acct.name_limit_for(epoch, &model, until, claim, resets);
                }
                app.broadcast("accounts", Value::Null);
                tried.push(acct.id.clone());
                last_error = Some((status, client_body));
                continue;
            }
            if credit_exhausted(&acct, status, &msg) {
                let reason = format!("API credit balance too low: {msg}");
                acct.refuse_for(epoch, Utc::now() + Duration::minutes(30), &reason, status, &msg);
                app.broadcast("accounts", Value::Null);
                tried.push(acct.id.clone());
                last_error = Some((status, client_body));
                continue;
            }
            if at_capacity(status, &text) || overloaded(status, &text) {
                tracker.attempt_result(status, Some("upstream_overloaded"));
            }
            // A capacity shortage names the client's wait, should no other account answer.
            let client_wait = capacity_retry_after(status, &headers, &text);
            let client_body = match client_wait {
                Some(wait) => with_retry_after(client_body, wait),
                None => client_body,
            };
            if long_capacity_wait(status, &headers, &text) {
                // Retrying within the wait fails, and a pause would turn away the account's
                // other sessions: only this request moves on.
                tracing::info!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                    status, upstream_retry_after_seconds = upstream_retry_after(&headers),
                    client_retry_after_seconds = client_wait, "upstream at capacity for longer than a retry; trying another account");
                acct.attempt_error(epoch, format!("{status}: {msg}"), Some(Utc::now() + Duration::seconds(30)));
                app.broadcast("accounts", Value::Null);
                tried.push(acct.id.clone());
                last_error = Some((status, client_body));
                continue;
            }
            if let Some(delay) = soft_failure(provider, status, &headers, &text) {
                let n = soft_tries.entry(acct.id.clone()).or_default();
                let next = if overloaded(status, &text) {
                    overload_wait(*n)
                } else {
                    (*n < 2).then(|| std::time::Duration::from_secs(if *n == 0 { 1 } else { 3 }))
                };
                if call.pinned_account.is_none()
                    && let Some(next) = next
                {
                    *n += 1;
                    let wait = delay.max(next);
                    let upstream_wait = upstream_retry_after(&headers).filter(|_| at_capacity(status, &text));
                    tracing::info!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                        status, retry_delay_seconds = wait.as_secs(), upstream_retry_after_seconds = upstream_wait,
                        "upstream busy; retrying");
                    last_error = Some((status, client_body));
                    tracker.before_retry_wait();
                    if !budget.wait(wait).await {
                        break;
                    }
                    retry_same = Some(acct.id.clone());
                    continue;
                }
                // Still busy: step aside briefly, without the escalating backoff. A capacity
                // shortage only fails this request; the account's other sessions carry on.
                if status == 429 && !at_capacity(status, &text) {
                    acct.rate_limit_for(epoch, &model, Utc::now() + Duration::seconds(15), &format!("429: {msg}"));
                } else {
                    acct.attempt_error(epoch, format!("{status}: {msg}"), Some(Utc::now() + Duration::seconds(30)));
                }
                app.broadcast("accounts", Value::Null);
                tried.push(acct.id.clone());
                last_error = Some((status, client_body));
                continue;
            }
            let google_hold = (status == 403 && provider == Provider::Antigravity)
                .then(|| crate::antigravity::hold_of(&text))
                .flatten();
            match status {
                429 => {
                    // Quota exhaustion was handled above; this is a rate limit. A per-minute
                    // limit waits its own short Retry-After and names no subscription window.
                    let per_minute = claude_per_minute_until(provider, &headers, &text);
                    let until = per_minute
                        .or_else(|| reset_after(&headers, &text))
                        .unwrap_or_else(|| backoff(&acct, epoch, &model));
                    acct.rate_limit_for(epoch, &model, until, &format!("429: {msg}"));
                    if per_minute.is_none()
                        && let Some((claim, resets)) = claimed_limit(&acct, &headers)
                    {
                        acct.name_limit_for(epoch, &model, until, claim, resets);
                    }
                    app.broadcast("accounts", Value::Null);
                }
                // Google suspended the account, or wants it verified: no token fixes that, and
                // asking again only adds refusals. It sits out until its owner acts.
                403 if google_hold.is_some() => {
                    let hold = google_hold.expect("checked");
                    let is_tos_suspension = hold.kind == crate::antigravity::HoldKind::Suspended;
                    tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                        reason = ?hold.kind, "Google holds this Antigravity account out; trying another");
                    acct.hold_for_google(hold);
                    app.broadcast("accounts", Value::Null);
                    if is_tos_suspension
                        && acct.watch.is_none()
                        && cfg.antigravity_tos_pause_seconds > 0
                        && let Some(pause_until) = app.arm_antigravity_tos_pause(cfg.antigravity_tos_pause_seconds)
                    {
                        let wait = seconds_until(pause_until);
                        tracing::warn!(
                            request_id = tracker.log.id,
                            pause_seconds = wait,
                            "Antigravity TOS violation armed pool-wide direct-proxy pause; halting sibling failover"
                        );
                        budget.skipped.extend(
                            app.pool
                                .all()
                                .into_iter()
                                .filter(|a| a.provider == Provider::Antigravity && a.watch.is_none())
                                .map(|a| a.id.clone()),
                        );
                        let next_excluded: Vec<String> = excluded
                            .iter()
                            .chain(&tried)
                            .chain(std::iter::once(&acct.id))
                            .chain(&budget.skipped)
                            .cloned()
                            .collect();
                        if call.pinned_account.is_some()
                            || !another_account_free(&app, &model, only.as_ref(), &next_excluded, codex_client)
                        {
                            let pause_msg = antigravity_tos_pause_message(pause_until);
                            budget.terminal = true;
                            tracker.finish(503, &Usage::default(), Some(pause_msg.clone()));
                            return Reply::Error(
                                503,
                                with_retry_after(formats::error_body(call.format, 503, &pause_msg), wait),
                            );
                        }
                    }
                }
                // Meta refuses this client's tools, not the account: no new key, pause or
                // account error. Its other accounts would refuse the same, so only another
                // provider's route for this model may serve it; otherwise Meta's 403 answers.
                403 if provider == Provider::Meta && attestation_denied(&text) => {
                    tracing::info!(request_id = tracker.log.id, "Meta refused this client's tools; skipping Meta");
                    let meta = app.pool.all().into_iter().filter(|a| a.provider == Provider::Meta);
                    budget.skipped.extend(meta.map(|a| a.id.clone()));
                    // Not the account's failure, so not in its failed-requests count.
                    tracker.log.account_id.clear();
                }
                // The grant's token was refused: renew the grant (never the outer sign-in)
                // and try once more. Neither refusal cools the account: Codex clients
                // still use it on the outer sign-in.
                401 if siwc && !refreshed.contains(&acct.id) => {
                    let sent = bearer(&prepared.headers);
                    refreshed.push(acct.id.clone());
                    // The failed attempt's slot isn't held through the renewal.
                    tracker.slot = None;
                    if crate::siwc::ensure_fresh_for_token(&app, &acct, crate::siwc::refresh_lead(), true, sent)
                        .await
                        .is_ok()
                    {
                        retry_same = Some(acct.id.clone());
                        last_error = Some((status, client_body));
                        continue;
                    }
                    crate::siwc::refuse_access(&acct, sent);
                    app.broadcast("accounts", Value::Null);
                }
                401 if siwc => {
                    crate::siwc::refuse_access(&acct, bearer(&prepared.headers));
                    app.broadcast("accounts", Value::Null);
                }
                403 if siwc => {
                    crate::siwc::pause(&acct, &text);
                    app.broadcast("accounts", Value::Null);
                }
                401 | 403 if acct.is_oauth() && !refreshed.contains(&acct.id) && !forbidden_for_good(&text) => {
                    let sent = sent_access_token(provider, &prepared.headers);
                    if status == 401 && provider == Provider::Codex {
                        log_codex_401(&acct, sent.as_deref(), tracker.log.id);
                    }
                    refreshed.push(acct.id.clone());
                    // The failed attempt's slot isn't held through the refresh.
                    tracker.slot = None;
                    match crate::oauth::ensure_fresh_for_token(&app, &acct, Duration::minutes(5), true, sent.as_deref())
                        .await
                    {
                        Ok(()) => {
                            // Retry the same account with the new token.
                            retry_same = Some(acct.id.clone());
                            last_error = Some((status, client_body));
                            continue;
                        }
                        Err(e) if crate::oauth::lock_busy(&e) => {
                            // Another process is refreshing this file; leave the account uncooled.
                        }
                        Err(_) => {
                            // Atomically check rotation, refuse-hold, or cool under one lock so
                            // a concurrent rotation cannot have its replacement token cooled.
                            acct.handle_auth_failure(
                                status,
                                sent.as_deref(),
                                Utc::now() + Duration::minutes(10),
                                &format!("{status}: {msg}"),
                                true,
                            );
                        }
                    }
                }
                401 | 403 => {
                    let sent = sent_access_token(provider, &prepared.headers);
                    if status == 401 && provider == Provider::Codex && acct.is_oauth() {
                        log_codex_401(&acct, sent.as_deref(), tracker.log.id);
                    }
                    acct.handle_auth_failure(
                        status,
                        sent.as_deref(),
                        Utc::now() + Duration::minutes(10),
                        &format!("{status}: {msg}"),
                        false,
                    );
                }
                // Google offers each Antigravity account its own models and answers 404 for
                // the rest ("Requested entity was not found"): another account may have it.
                404 if provider == Provider::Antigravity => {
                    app.models.forget(&acct, &upstream_model);
                    acct.not_offered(
                        epoch,
                        &upstream_model,
                        Utc::now() + Duration::hours(6),
                        &format!("{status}: {msg} (Google does not offer {upstream_model} to this account)"),
                    );
                    tracing::info!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                        model = %upstream_model, "Antigravity does not offer this model to the account; trying another");
                    app.broadcast("accounts", Value::Null);
                }
                // Ambiguous upstream timeouts (504/524) were already answered above.
                400 | 404 | 413 | 422 => {
                    acct.attempt_error(epoch, format!("{status}: {msg}"), None);
                    tracker.finish(status, &Usage::default(), Some(msg));
                    return Reply::Error(status, client_body);
                }
                _ => {
                    acct.attempt_error(epoch, format!("{status}: {msg}"), None);
                }
            }
            tried.push(acct.id.clone());
            last_error = Some((status, client_body));
            continue;
        }

        // The account accepted the advisor calls nobody was known to have made: they are its own.
        for id in &prepared.advisor_ids {
            app.advisor_owners.remember(id, &acct.id);
        }
        if compression_latch.is_some() {
            latch_compression_off(&app, &acct, &prepared.url);
            tracing::warn!(
                request_id = tracker.log.id,
                account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                provider = provider.as_str(),
                "uncompressed retry succeeded after an encoding rejection; sending this endpoint uncompressed requests"
            );
        }

        let reject_empty_incomplete = provider == Provider::Codex && acct.is_oauth();
        // The ChatGPT backend streams without any Content-Type, so a stream we
        // asked for counts as one unless it says it's JSON.
        let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default();
        let is_sse = ctype.contains("event-stream") || (upstream_stream && !ctype.contains("json"));
        let mut resp = Some(resp);
        // A stream is held back until it shows content, so an overload or rate limit
        // that arrives inside a 200 still goes to another account (see `bootstrap`).
        let mut body: Option<ByteStream> = None;
        let mut stalled = false;
        if is_sse && !devin {
            tracker.upstream(destination, "sse");
            // A wait the provider names for a failure inside the stream is in these headers.
            let stream_headers = resp.as_ref().map(|r| r.headers().clone()).unwrap_or_default();
            let stream: ByteStream = Box::pin(resp.take().expect("response").bytes_stream());
            let first_event = first_token
                .into_iter()
                .chain(absolute_deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now())))
                .min();
            let mut first_error = None;
            let boot = bootstrap(
                stream,
                native,
                first_event,
                &cfg.stream_limits,
                &upstream_model,
                &mut first_error,
                reject_empty_incomplete,
            )
            .await;
            if provider == Provider::Codex
                && let Some(error) = &first_error
            {
                tracing::info!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                    error_code = %error.code, error_type = %error.kind, "codex stream opened with an error");
            }
            match boot {
                Boot::Ready(stream, reasoning_at) => {
                    tracker.held_reasoning_at = reasoning_at.map(|at| at.into_std());
                    body = Some(stream);
                }
                Boot::Failed { status, message, held } => {
                    tracker.attempt_result(status, None);
                    if !ambiguous_upstream_status(status) {
                        tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                            status, "upstream failed before its first token");
                    }
                    // What it reported before failing still counts for this attempt.
                    let tap = tracker.wire_tap();
                    let mut dec = SseDecoder::with_limit(cfg.stream_limits.for_model(&upstream_model));
                    let mut events: Vec<_> = held.iter().flat_map(|chunk| dec.push_bytes(chunk)).collect();
                    events.extend(dec.finish_bytes());
                    // Record usage, but leave the refusal to the handler below.
                    // observe_sse would set a fallback cooldown without Retry-After
                    // and mask the actual reset in the response headers.
                    for sse in &events {
                        if let Ok(value) = serde_json::from_slice::<Value>(&sse.data) {
                            if provider == Provider::Meta {
                                crate::quota::observe_meta_frame_for(&acct, &value, epoch);
                            }
                            tap.wire(&value);
                        }
                    }
                    if let Some(c) = &tap.usage {
                        c.headers(&HeaderMap::new(), status);
                    }
                    // Like an HTTP 504/524, an ambiguous timeout event before content means
                    // the provider may still be generating: answer without repeating.
                    if ambiguous_upstream_status(status) {
                        let msg = ambiguous_upstream_message(status, &message);
                        let failure = crate::diagnostics::Failure::classified(
                            crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME,
                        );
                        tracker.diagnostic_failure(failure.clone());
                        tracing::warn!(
                            request_id = tracker.log.id,
                            account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                            status,
                            failure_kind = failure.kind,
                            "upstream stream timed out with unknown outcome before its first token; answering without a retry"
                        );
                        acct.attempt_error(epoch, format!("{status}: {msg}"), None);
                        budget.terminal = true;
                        tracker.finish(status, &Usage::default(), Some(msg.clone()));
                        return error_reply(call.format, status, &msg);
                    }
                    // As over plain HTTP: the request itself is refused, the account is fine.
                    if protection_refused(provider, status, &message) {
                        if let Some(retry) = search_replay(&prepared, status, budget).await {
                            preparation_cache = None;
                            corrected_replay = Some((preparation_key, retry));
                            retry_same = Some(acct.id.clone());
                            last_error = Some((status, formats::error_body(call.format, status, &message)));
                            continue;
                        }
                        let failure = crate::diagnostics::Failure::classified("response_protection_unavailable");
                        tracker.diagnostic_failure(failure.clone());
                        tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                            status, failure_kind = failure.kind, "upstream refused the request as sent; answering without a retry");
                        budget.terminal = true;
                        tracker.finish(status, &Usage::default(), Some(message.clone()));
                        return error_reply(call.format, status, &message);
                    }
                    if siwc
                        && (crate::siwc::unsupported_capability(&message)
                            || first_error.as_ref().is_some_and(|e| crate::siwc::unsupported_capability(&e.raw)))
                    {
                        let body = formats::error_body(call.format, 400, &message);
                        if siwc_unsupported(&app, &call, &model, only.as_ref(), &excluded, &acct, budget, &mut tracker)
                        {
                            last_error = Some((400, body));
                            continue;
                        }
                        tracker.finish(400, &Usage::default(), Some(message.clone()));
                        return Reply::Error(400, body);
                    }
                    // The error's code tells a capacity shortage too, whatever its message says.
                    let capacity = at_capacity(status, &message)
                        || first_error.as_ref().is_some_and(|e| at_capacity(status, &e.raw));
                    // The client has seen nothing of this stream, so an overload is asked
                    // again on the same account, as over plain HTTP: the session keeps its
                    // account and prompt cache, and a lone account rides out the burst.
                    let raw = first_error.as_ref().map_or("", |e| e.raw.as_str());
                    if call.pinned_account.is_none() && (overloaded(status, &message) || overloaded(status, raw)) {
                        let n = soft_tries.entry(acct.id.clone()).or_default();
                        if let Some(wait) = overload_wait(*n) {
                            *n += 1;
                            tracing::info!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                                status, retry_delay_seconds = wait.as_secs(), "upstream busy before its first token; retrying");
                            last_error = Some((status, formats::error_body(call.format, status, &message)));
                            tracker.before_retry_wait();
                            if !budget.wait(wait).await {
                                break;
                            }
                            retry_same = Some(acct.id.clone());
                            continue;
                        }
                    }
                    if status == 429
                        && (quota_exhausted(&acct, &model, status, &message)
                            || first_error.as_ref().is_some_and(|e| quota_exhausted(&acct, &model, status, &e.raw)))
                    {
                        mark_quota_exhausted(
                            &acct,
                            epoch,
                            &model,
                            &stream_headers,
                            first_error.as_ref().map_or(message.as_str(), |e| e.raw.as_str()),
                        );
                    } else if status == 429 && !capacity {
                        acct.rate_limit_for(
                            epoch,
                            &model,
                            Utc::now() + Duration::seconds(30),
                            &format!("429: {message}"),
                        );
                    } else if matches!(status, 429 | 500 | 502 | 503 | 529) {
                        acct.attempt_error(
                            epoch,
                            format!("{status}: {message}"),
                            Some(Utc::now() + Duration::seconds(30)),
                        );
                    } else {
                        acct.attempt_error(epoch, format!("{status}: {message}"), None);
                    }
                    app.broadcast("accounts", Value::Null);
                    tried.push(acct.id.clone());
                    let mut body = formats::translated_error_body(call.format, native, status, &message);
                    if status == 429
                        && passthrough
                        && call.format == Format::Responses
                        && let Some(error) = first_error.as_ref()
                        && let Ok(detail) = serde_json::from_str::<Value>(&error.raw)
                        && is_usage_limit(&detail)
                    {
                        body["error"] = detail;
                    }
                    // A capacity shortage passes its wait on, as over plain HTTP, should no
                    // other account answer.
                    let error =
                        first_error.as_ref().map_or_else(|| message.clone(), |e| format!("{{\"error\":{}}}", e.raw));
                    let body = match capacity_retry_after(status, &stream_headers, &error) {
                        Some(wait) => with_retry_after(body, wait),
                        None => body,
                    };
                    last_error = Some((status, body));
                    continue;
                }
                Boot::Stalled => stalled = true,
            }
        }
        // Devin's frames are decoded here, not by `bootstrap`. Its first event comes with
        // its first content, so waiting for it holds nothing back; a confirmed empty
        // completion comes first instead, before the client saw anything, and another
        // account answers. The account is fine: it isn't paused or marked.
        let mut devin_events: Option<EventStream> = None;
        if devin {
            let mut events = crate::devin::event_stream(resp.take().expect("response"), std::mem::take(&mut names));
            let first_event = first_token
                .into_iter()
                .chain(absolute_deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now())))
                .min();
            let first = match first_event {
                Some(limit) => tokio::time::timeout(limit, events.next()).await.ok(),
                None => Some(events.next().await),
            };
            match first {
                Some(Some(Event::Error { status, message })) if message == crate::devin::EMPTY_COMPLETION => {
                    tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                        status, "Devin returned an empty completion before any content; trying another account");
                    tracker.attempt_result(502, Some("upstream_empty_completion"));
                    tracker.diagnostic_failure(crate::diagnostics::Failure::classified("upstream_empty_completion"));
                    tried.push(acct.id.clone());
                    last_error = Some((status, formats::error_body(call.format, status, &message)));
                    continue;
                }
                Some(Some(Event::Error { status, message })) if devin_request_refusal(provider, status, &message) => {
                    let mut body = formats::error_body(call.format, status, &message);
                    if call.format == Format::Responses
                        && let Some(err) = body.get_mut("error").and_then(Value::as_object_mut)
                    {
                        err.insert("code".into(), "unauthorized_client".into());
                    }
                    budget.terminal = true;
                    tracker.not_the_accounts_failure();
                    tracker.finish(status, &Usage::default(), Some(message));
                    return Reply::Error(status, body);
                }
                Some(Some(event)) => {
                    devin_events = Some(Box::pin(futures::stream::once(async move { event }).chain(events)));
                }
                Some(None) => {
                    tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                        "Devin closed the stream before any event; trying another account");
                    tracker.attempt_result(502, Some("upstream_empty_completion"));
                    tracker.diagnostic_failure(crate::diagnostics::Failure::classified("upstream_empty_completion"));
                    tried.push(acct.id.clone());
                    last_error = Some((502, formats::error_body(call.format, 502, crate::devin::EMPTY_COMPLETION)));
                    continue;
                }
                None => stalled = true,
            }
        }
        if stalled {
            if absolute_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                let msg = "upstream pre-output deadline exceeded; inference may still be running";
                budget.terminal = true;
                tracker.finish(504, &Usage::default(), Some(msg.into()));
                return error_reply(call.format, 504, msg);
            }
            let msg = stalled_message(first_token);
            tracker.attempt_result(504, Some("upstream_stalled"));
            tracker.diagnostic_failure(crate::diagnostics::Failure::classified("upstream_stalled"));
            let benched =
                bench_stalled(&app, (&acct, epoch), &model, only.as_ref(), &residency_excluded, &msg, codex_client);
            tracing::warn!(request_id = tracker.log.id, account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                        benched, "upstream stream stayed silent past the first-token deadline; trying another account");
            if let Some(c) = tracker.usage_tap() {
                c.headers(&HeaderMap::new(), 504);
            }
            app.broadcast("accounts", Value::Null);
            tried.push(acct.id.clone());
            last_error = Some((504, formats::error_body(call.format, 504, &msg)));
            continue;
        }
        acct.record_ok_for(epoch, &model);
        let account = acct.label.clone();
        let req = Arc::new(memo.parsed.take().unwrap_or_default());

        let unwrap = provider == Provider::Antigravity;
        // Limits follow the resolved upstream model, as in `bootstrap`; a client alias
        // need not name the media type.
        let event_limit = cfg.stream_limits.for_model(&upstream_model);
        if passthrough {
            if let Some(body) = body {
                if call.stream {
                    if matches!(native, Format::Responses | Format::Claude) {
                        tracker.limit_scope = Some(Box::new(LimitScope::for_call(
                            &call,
                            only.as_ref(),
                            &residency_excluded,
                            budget,
                            codex_client,
                        )));
                    }
                    return Reply::Stream {
                        frames: passthrough_stream_with_restore(
                            body,
                            native,
                            tracker,
                            unwrap,
                            event_limit,
                            !reads_private_events(&call.headers),
                            tool_restore,
                        ),
                        account,
                    };
                }
                // Codex only streams: rebuild the final response object.
                let reply =
                    collect_passthrough_with_restore(body, native, tracker, call.format, event_limit, tool_restore)
                        .await;
                return budget.collected(reply);
            }
            let resp = resp.take().expect("response");
            let body = match resp.bytes().await {
                Ok(body) => body,
                Err(e) => {
                    budget.terminal = true;
                    tracker.diagnostic_failure(crate::diagnostics::Failure {
                        kind: crate::diagnostics::UPSTREAM_RESULT_UNKNOWN,
                        causes: crate::diagnostics::cause_chain(&e),
                    });
                    let message = "upstream response read failed (outcome unknown)".to_string();
                    tracker.finish(502, &Usage::default(), Some(message.clone()));
                    return error_reply(call.format, 502, &message);
                }
            };
            if status == 200
                && !unwrap
                && tool_restore.is_none()
                && let Some(raw) = native_json_metadata(native, &body, reject_empty_incomplete)
            {
                // Only the metadata is parsed here; a message with advisor calls is read whole.
                if let Some(advisor) = &tracker.advisor
                    && body.windows(8).any(|window| window == b"\"advisor")
                    && let Ok(message) = serde_json::from_slice::<Value>(&body)
                {
                    observe_advisor(advisor, &message);
                }
                tracker.observe_wire(&raw.metadata);
                tracker.finish(status, &raw.usage, None);
                return Reply::RawJson { bytes: raw.bytes, response: raw.response };
            }
            let mut v: Value = match json_or_text(body) {
                Ok(v) => v,
                // An unlabelled stream after all: rebuild the final object from it.
                Err(text) if text.contains("data:") => {
                    let body = futures::stream::once(async move { Ok(bytes::Bytes::from(text)) });
                    let reply = collect_passthrough_with_restore(
                        Box::pin(body),
                        native,
                        tracker,
                        call.format,
                        event_limit,
                        tool_restore,
                    )
                    .await;
                    return budget.collected(reply);
                }
                Err(_) => {
                    budget.terminal = true;
                    tracker.diagnostic_failure(crate::diagnostics::Failure::classified(
                        crate::diagnostics::UPSTREAM_RESULT_UNKNOWN,
                    ));
                    let message = "upstream returned an invalid JSON response (outcome unknown)";
                    tracker.finish(502, &Usage::default(), Some(message.into()));
                    return error_reply(call.format, 502, message);
                }
            };
            if unwrap {
                v = crate::antigravity::unwrap(v);
            }
            if let Some(restore) = &tool_restore {
                restore.restore_value(&mut v);
            }
            tracker.observe_wire(&v);
            // The body goes back as it came: only its usage and error count here, so
            // its content isn't gathered up as an `Aggregate` would.
            let (mut usage, mut error) = (Usage::default(), None);
            for event in checked_full_events(native, &v, reject_empty_incomplete) {
                match event {
                    Event::Usage(u) => usage.merge(&u),
                    Event::Error { status, message } => error = Some((status, message)),
                    _ => {}
                }
            }
            if let Some((status, message)) = &error {
                if message == PREMATURE_END {
                    budget.terminal = true;
                    tracker.diagnostic_failure(crate::diagnostics::Failure::classified(
                        crate::diagnostics::UPSTREAM_RESULT_UNKNOWN,
                    ));
                }
                let message = if ambiguous_upstream_status(*status) {
                    tracker.diagnostic_failure(crate::diagnostics::Failure::classified(
                        crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME,
                    ));
                    budget.terminal = true;
                    ambiguous_upstream_message(*status, message)
                } else {
                    message.clone()
                };
                tracker.finish(*status, &usage, Some(message.clone()));
                return error_reply(call.format, *status, &message);
            }
            tracker.finish(status, &usage, None);
            return Reply::Json(v);
        }

        let events = if let Some(events) = devin_events {
            events
        } else if let Some(body) = body {
            sse_events(
                body,
                native,
                names,
                acct.clone(),
                model.clone(),
                tracker.wire_tap(),
                cfg.stream_limits.for_model(&upstream_model),
            )
        } else {
            full_events(
                resp.take().expect("response"),
                native,
                names,
                acct.clone(),
                model.clone(),
                tracker.wire_tap(),
                cfg.stream_limits.for_model(&upstream_model),
            )
        };
        let client_model = model.clone();
        if call.stream {
            let frames = render_stream(events, call.format, client_model, req, tracker);
            return Reply::Stream { frames, account };
        }
        let reply = collect(events, call.format, native, &client_model, &req, tracker).await;
        if matches!(
            &reply,
            Reply::Error(403, body) if provider == Provider::Devin && crate::devin::is_request_permission_denied(&body.to_string())
        ) {
            budget.terminal = true;
        }
        return budget.collected(reply);
    }

    let (status, body) = last_error.unwrap_or_else(|| {
        (404, formats::error_body(call.format, 404, &format!("no available account serves model `{model}`")))
    });
    let scope = LimitScope::for_call(&call, only.as_ref(), &residency_excluded, budget, codex_client);
    tracker.unavailable(&scope);
    let (status, body) = no_account_left(&app, call.format, &model, &scope, status, body, false);
    tracker.finish(status, &Usage::default(), Some(error_message(&body.to_string())));
    Reply::Error(status, body)
}

// -------------------------------------------------------------------- streams

type EventStream = Pin<Box<dyn Stream<Item = Event> + Send>>;

const PREMATURE_END: &str = "upstream ended before completing the response";

fn premature_end() -> Event {
    Event::Error { status: 502, message: PREMATURE_END.into() }
}

/// A clean transport EOF is not evidence that the model completed its turn.
fn require_completion(mut events: EventStream) -> EventStream {
    Box::pin(async_stream::stream! {
        let mut finished = false;
        while let Some(event) = events.next().await {
            let failed = matches!(event, Event::Error { .. });
            finished |= matches!(event, Event::Finish(_));
            yield event;
            if failed { return; }
        }
        if !finished { yield premature_end(); }
    })
}

fn stream_error_frame(format: Format, status: u16, message: &str) -> Frame {
    let mut body = formats::error_body(format, status, message);
    if format == Format::Responses {
        body["type"] = "error".into();
        body["status"] = status.into();
        body["error"]["code"] = formats::responses::error_code(status).into();
    }
    Frame::named_bytes("error", body.to_string())
}

struct NativeJson {
    bytes: bytes::Bytes,
    metadata: Value,
    usage: Usage,
    response: Option<RawResponseHistory>,
}

/// Extract the fields usage and diagnostic observers read. The body can go
/// directly to the client once it is in the same form serde_json would emit.
fn native_json_metadata(format: Format, bytes: &bytes::Bytes, reject_empty_incomplete: bool) -> Option<NativeJson> {
    use crate::lazy_json::{array_items, object_field};

    if !matches!(format, Format::Responses | Format::Claude | Format::Chat) {
        return None;
    }
    let body = LazyBody::try_fast(bytes.clone())?;
    if body.compact_len() != body.raw_len()
        || body.raw_fields().any(|(key, value)| {
            matches!(key, LIMIT_HEADERS_KEY | RETRY_AFTER_KEY)
                || value.contains(LIMIT_HEADERS_KEY)
                || value.contains(RETRY_AFTER_KEY)
        })
        || body.raw("error").is_some_and(|error| error != "null")
        || body.raw("response").is_some_and(|value| value.starts_with('{'))
        || body.raw("message").is_some_and(|value| value.starts_with('{'))
        || body.raw("type") == Some("\"response.output_item.done\"")
    {
        return None;
    }

    let output = match format {
        Format::Responses => {
            let status = body.raw("status");
            if !matches!(status, Some("\"completed\"" | "\"incomplete\"")) {
                return None;
            }
            let output = body.raw("output").filter(|output| output.starts_with('['))?;
            if reject_empty_incomplete && status == Some("\"incomplete\"") && output == "[]" {
                return None;
            }
            if output.contains("\"internal_chat_message_metadata_passthrough\"") {
                return None;
            }
            Some(output)
        }
        Format::Claude => {
            if !body.raw("stop_reason").is_some_and(|reason| reason.starts_with('"'))
                || !body.raw("content").is_some_and(|content| content.starts_with('['))
            {
                return None;
            }
            None
        }
        Format::Chat => {
            let first = array_items(body.raw("choices")?).next()?;
            if !object_field(first, "finish_reason").is_some_and(|reason| reason.starts_with('"')) {
                return None;
            }
            None
        }
        Format::Gemini => return None,
    };

    let mut metadata = body.project(|key| {
        matches!(
            key,
            "type"
                | "usage"
                | "usageMetadata"
                | "id"
                | "responseId"
                | "model"
                | "modelVersion"
                | "service_tier"
                | "inference_geo"
                | "prompt_cache_diagnostics"
        )
    });
    let wire_usage = &metadata["usage"];
    let usage = if format == Format::Claude {
        formats::claude::usage_of(wire_usage)
    } else {
        formats::openai_usage(wire_usage, format).unwrap_or_default()
    };
    // Capture also accepts an output array on compatible wires. Its only use
    // of that array is search counting, so keep just the matching item types.
    let tool_output = output.or_else(|| body.raw("output").filter(|output| output.starts_with('[')));
    if let Some(output) = tool_output {
        let searches = if output.contains("\"web_search_call\"") {
            array_items(output).filter(|item| object_field(item, "type") == Some("\"web_search_call\"")).count()
        } else {
            0
        };
        metadata["output"] = Value::Array((0..searches).map(|_| json!({"type": "web_search_call"})).collect());
    }
    let response = output.and_then(|_| {
        let id = metadata["id"].as_str()?.to_owned();
        let (output, len) = body.raw_array("output")?;
        Some(RawResponseHistory { id, output, len })
    });
    Some(NativeJson { bytes: body.raw_bytes(), metadata, usage, response })
}

/// Full-body parsers assume a valid completed object; validate that assumption
/// before allowing their default finish reasons to turn partial JSON into success.
fn checked_full_events(format: Format, body: &Value, reject_empty_incomplete: bool) -> Vec<Event> {
    let mut events = if format == Format::Responses {
        formats::responses::full_to_events_checked(body, reject_empty_incomplete)
    } else {
        formats::full_to_events(format, body)
    };
    let response = if format == Format::Responses && body["response"].is_object() { &body["response"] } else { body };
    if response["error"].is_object() || (format == Format::Responses && response["status"] == "failed") {
        events.retain(|e| !matches!(e, Event::Finish(_) | Event::Error { .. }));
        events.push(Event::Error {
            status: formats::error_http_status(response).unwrap_or(502),
            message: if response["error"].is_object() {
                error_message(&response.to_string())
            } else {
                "upstream response failed".into()
            },
        });
        return events;
    }
    let valid = match format {
        Format::Chat => body["choices"][0]["finish_reason"].is_string(),
        Format::Claude => body["stop_reason"].is_string(),
        Format::Responses => {
            matches!(response["status"].as_str(), Some("completed" | "incomplete"))
        }
        // Gemini's parser already requires an explicit finishReason.
        Format::Gemini => true,
    };
    if !valid || !events.iter().any(|e| matches!(e, Event::Finish(_) | Event::Error { .. })) {
        events.retain(|e| !matches!(e, Event::Finish(_)));
        events.push(premature_end());
    }
    events
}

/// At most this many accounts answer one request, whatever `request-retry` says.
const MAX_ACCOUNTS: usize = 10;
/// After this long, a failed request stops starting new attempts and answers instead.
const RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);
/// How long a stream that already sent events is held back waiting for its content.
/// Rate limits and overloads inside a 200 arrive at once; past this, it streams as is.
const BOOT_HOLD: std::time::Duration =
    if cfg!(test) { std::time::Duration::from_millis(300) } else { std::time::Duration::from_secs(5) };

fn stalled_message(limit: Option<std::time::Duration>) -> String {
    format!("upstream sent nothing within {}s", limit.map_or(0, |d| d.as_secs()))
}

/// What the first moments of a streamed answer showed.
enum Boot {
    /// The stream, with everything read so far put back in front, and when reasoning
    /// began in what was held: held events reach the tracker only when released.
    Ready(ByteStream, Option<tokio::time::Instant>),
    /// It failed before the client saw anything, so another account can answer.
    /// `held` is what it sent first, for the usage it reported.
    Failed { status: u16, message: String, held: Vec<bytes::Bytes> },
    /// Not a single event before the first-token deadline.
    Stalled,
}

/// Holds a stream back until its first content (text, reasoning or a tool call), its
/// end or an error, so a rate limit or overload that arrives inside a 200 response
/// can go to another account before the client sees anything. The first event must
/// come within `first_event`; after it, content gets `BOOT_HOLD` before the stream is
/// let through as it is. An error that comes before any content or end is noted in
/// `first_error`, whether or not it fails the stream here.
async fn bootstrap(
    mut body: ByteStream,
    native: Format,
    first_event: Option<std::time::Duration>,
    limits: &crate::stream_limits::Limits,
    model: &str,
    first_error: &mut Option<FirstError>,
    reject_empty_incomplete: bool,
) -> Boot {
    let start = tokio::time::Instant::now();
    let stall_at = first_event.map(|d| start + d);
    let mut release_at = stall_at.is_none().then(|| start + BOOT_HOLD);
    let mut held: Vec<bytes::Bytes> = Vec::new();
    let mut held_bytes = 0usize;
    let mut dec = SseDecoder::with_limit(limits.for_model(model));
    let mut parser = formats::parser(native);
    parser.set_reject_empty_incomplete(reject_empty_incomplete);
    let mut events = Vec::new();
    let mut reasoning_at = None;
    let ready = |held: Vec<bytes::Bytes>, rest: ByteStream, reasoning_at| -> Boot {
        Boot::Ready(Box::pin(futures::stream::iter(held.into_iter().map(Ok)).chain(rest)), reasoning_at)
    };
    loop {
        let Some(deadline) = release_at.or(stall_at) else { return ready(held, body, reasoning_at) };
        let next = match tokio::time::timeout_at(deadline, body.next()).await {
            Ok(next) => next,
            Err(_) if release_at.is_none() => return Boot::Stalled,
            Err(_) => return ready(held, body, reasoning_at),
        };
        let chunk = match next {
            Some(Ok(chunk)) => chunk,
            // The connection failed or ended before any content: nothing reached the client.
            Some(Err(e)) => return Boot::Failed { status: 502, message: format!("upstream stream error: {e}"), held },
            None => return Boot::Failed { status: 502, message: PREMATURE_END.into(), held },
        };
        held_bytes = held_bytes.saturating_add(chunk.len());
        held.push(chunk.clone());
        for sse in dec.push_bytes(&chunk) {
            release_at.get_or_insert_with(|| tokio::time::Instant::now() + BOOT_HOLD);
            let parsed = serde_json::from_slice::<Value>(&sse.data).ok();
            let before = events.len();
            parser.feed_bytes(&sse, parsed.as_ref(), &mut events);
            if reasoning_at.is_none() && events[before..].iter().any(|e| matches!(e, Event::ReasoningStart)) {
                reasoning_at = Some(tokio::time::Instant::now());
            }
            let opens = |e: &Event| is_content(e) || matches!(e, Event::Error { .. } | Event::Finish(_));
            if native == Format::Responses
                && !events[..before].iter().any(opens)
                && let Some(v) = parsed.as_ref()
                && (v["type"] == "response.incomplete" || v["response"]["status"] == "incomplete")
            {
                let r = &v["response"];
                let reason = r["incomplete_details"]["reason"].as_str();
                let output_tokens = r["usage"]["output_tokens"].as_u64();
                let failing_over = events[before..].iter().any(|e| matches!(e, Event::Error { status: 502, .. }));
                tracing::warn!(
                    model,
                    reason,
                    output_tokens,
                    failing_over,
                    "responses stream opened with content-less response.incomplete"
                );
            }
            if first_error.is_none()
                && !events[..before].iter().any(opens)
                && events[before..].iter().any(|e| matches!(e, Event::Error { .. }))
            {
                *first_error = parsed.as_ref().and_then(FirstError::of);
            }
            // The first content, error or end decides the stream; the events after it in
            // this chunk reach the client unread from `held`, so they aren't parsed here.
            if events[before..].iter().any(opens) {
                break;
            }
        }
        if dec.failed() {
            return ready(held, body, reasoning_at);
        }
        for ev in events.drain(..) {
            match ev {
                Event::Error { status, message }
                    if matches!(status, 429 | 500 | 502 | 503 | 529) || ambiguous_upstream_status(status) =>
                {
                    return Boot::Failed { status, message, held };
                }
                Event::Error { .. } | Event::Finish(_) => return ready(held, body, reasoning_at),
                ev if is_content(&ev) => return ready(held, body, reasoning_at),
                _ => {}
            }
        }
        // Once an event has arrived, release the bounded bootstrap buffer to the
        // normal decoder, which still enforces event limits. Before the first
        // event the first-event deadline must keep applying, so buffering
        // continues there, bounded by the decoder's event limit instead.
        if release_at.is_some() && held_bytes >= limits.bootstrap_bytes {
            return ready(held, body, reasoning_at);
        }
    }
}

/// Decodes a complete (non-streamed) upstream body into IR events.
fn full_events(
    resp: reqwest::Response,
    native: Format,
    names: HashMap<String, String>,
    acct: Arc<Account>,
    model: String,
    usage_tap: WireTap,
    event_limit: usize,
) -> EventStream {
    let rename = renamer(names);
    Box::pin(async_stream::stream! {
        let body = match resp.bytes().await {
            Ok(body) => body,
            Err(e) => {
                if let Some(c) = &usage_tap.usage { c.failure(crate::diagnostics::Failure::http("upstream_body_read", &e)); }
                yield Event::Error { status: 502, message: format!("upstream response read failed: {e}") };
                return;
            }
        };
        let reject_empty_incomplete = acct.provider == Provider::Codex && acct.is_oauth();
        let evs = match json_or_text(body) {
            Ok(v) => {
                observe_quota_value(&acct, usage_tap.epoch, &model, &v);
                usage_tap.wire(&v);
                checked_full_events(native, &v, reject_empty_incomplete)
            }
            // Mislabelled stream: decode it as SSE after all.
            Err(text) => {
                let mut dec = SseDecoder::with_limit(event_limit);
                let mut parser = formats::parser(native);
                parser.set_reject_empty_incomplete(reject_empty_incomplete);
                let mut out = Vec::new();
                for sse in dec.push_bytes(&bytes::Bytes::from(text)).into_iter().chain(dec.finish_bytes()) {
                    let parsed = observe_sse(&acct, &model, &usage_tap, &sse);
                    parser.feed_bytes(&sse, parsed.as_ref(), &mut out);
                }
                if dec.failed() { out.push(Event::Error { status:502, message: crate::sse::LIMIT_ERROR.into() }); }
                out
            }
        };
        for ev in evs {
            yield rename(ev);
        }
    })
}

/// A response body as JSON, parsed straight from its bytes; or, when it isn't JSON, its
/// text, with invalid UTF-8 replaced as reading it as text always did. Valid UTF-8 fails as
/// text exactly as it failed as bytes, so only text that the replacement changed is parsed
/// again, and the bytes become the text without a copy where they can.
fn json_or_text(body: bytes::Bytes) -> Result<Value, String> {
    if let Ok(value) = serde_json::from_slice(&body) {
        return Ok(value);
    }
    match String::from_utf8(Vec::from(body)) {
        Ok(text) => Err(text),
        Err(invalid) => {
            let text = String::from_utf8_lossy(invalid.as_bytes()).into_owned();
            drop(invalid);
            serde_json::from_str(&text).map_err(|_| text)
        }
    }
}

#[cfg(test)]
mod json_or_text_tests {
    use super::json_or_text;

    /// What reading the body as text, then parsing that text, always gave.
    fn as_text_did(body: &[u8]) -> Result<serde_json::Value, String> {
        let text = String::from_utf8_lossy(body).into_owned();
        serde_json::from_str(&text).map_err(|_| text)
    }

    #[test]
    fn matches_the_text_path() {
        for body in [
            &b"{\"a\":[1,2.5,\"x\"]}"[..],
            b"data: {\"type\":\"response.completed\"}\n\n",
            b"{\"a\":\"caf\xe9\"}",
            b"\xff\xfe not json",
            b"{\"a\": 1",
            b"",
        ] {
            assert_eq!(json_or_text(bytes::Bytes::copy_from_slice(body)), as_text_did(body), "{body:?}");
        }
    }
}

fn renamer(names: HashMap<String, String>) -> impl Fn(Event) -> Event + Send {
    move |ev: Event| match ev {
        Event::ToolStart { key, id, name } => {
            let name = names.get(&name).cloned().unwrap_or(name);
            Event::ToolStart { key, id, name }
        }
        other => other,
    }
}

/// Decodes an upstream event stream into IR events.
fn sse_events(
    mut body: ByteStream,
    native: Format,
    names: HashMap<String, String>,
    acct: Arc<Account>,
    model: String,
    usage_tap: WireTap,
    event_limit: usize,
) -> EventStream {
    let rename = renamer(names);
    Box::pin(async_stream::stream! {
        let mut dec = SseDecoder::with_limit(event_limit);
        let mut parser = formats::parser(native);
        parser.set_reject_empty_incomplete(acct.provider == Provider::Codex && acct.is_oauth());
        let mut out = Vec::new();
        let mut finished = false;
        loop {
            match body.next().await {
                Some(Ok(chunk)) => {
                    for sse in dec.push_bytes(&chunk) {
                        let parsed = observe_sse(&acct, &model, &usage_tap, &sse);
                        parser.feed_bytes(&sse, parsed.as_ref(), &mut out);
                    }
                }
                Some(Err(e)) => {
                    if finished { return; }
                    if let Some(c) = &usage_tap.usage { c.failure(crate::diagnostics::Failure::http("upstream_body_read", &e)); }
                    out.push(Event::Error { status: 502, message: format!("upstream stream error: {e}") });
                    for ev in out.drain(..) { yield rename(ev); }
                    return;
                }
                None => {
                    for sse in dec.finish_bytes() {
                        let parsed = observe_sse(&acct, &model, &usage_tap, &sse);
                        parser.feed_bytes(&sse, parsed.as_ref(), &mut out);
                    }
                    if dec.failed() {
                        out.push(Event::Error { status:502, message: crate::sse::LIMIT_ERROR.into() });
                    }
                    for ev in out.drain(..) { yield rename(ev); }
                    return;
                }
            }
            if dec.failed() {
                out.push(Event::Error { status:502, message: crate::sse::LIMIT_ERROR.into() });
            }
            for ev in out.drain(..) {
                finished |= matches!(ev, Event::Finish(_));
                yield rename(ev);
            }
            if dec.failed() { return; }
        }
    })
}

/// Quota, usage and the stream parser all read the event's JSON: parse it once, here.
fn observe_sse(acct: &Account, model: &str, usage_tap: &WireTap, sse: &crate::sse::ByteEvent) -> Option<Value> {
    let v = serde_json::from_slice::<Value>(&sse.data).ok()?;
    observe_quota_value(acct, usage_tap.epoch, model, &v);
    usage_tap.wire(&v);
    Some(v)
}

fn is_content(ev: &Event) -> bool {
    matches!(
        ev,
        Event::Text(_) | Event::Commentary(_) | Event::Reasoning(_) | Event::ToolStart { .. } | Event::Image { .. }
    )
}

fn render_stream(
    events: EventStream,
    format: Format,
    model: String,
    req: Arc<Request>,
    mut tracker: Tracker,
) -> FrameStream {
    let buffer_limit = tracker.app.cfg().stream_limits.for_model(tracker.latency_model.as_deref().unwrap_or(&model));
    let mut renderer = formats::renderer(format, &model, &req);
    Box::pin(async_stream::stream! {
        let mut events = require_completion(events);
        let mut frames = Vec::new();
        while let Some(ev) = events.next().await {
            tracker.observe_stream_event(&ev);
            renderer.push(&ev, &mut frames);
            if renderer.buffered_bytes > buffer_limit {
                let error = Event::Error { status: 502, message: "pending tool calls exceed configured stream limit".into() };
                tracker.observe_stream_event(&error);
                renderer.push(&error, &mut frames);
                break;
            }
            for f in frames.drain(..) { yield f.into_bytes(); }
        }
        // Commit before yielding final frames: the client need not poll for EOF.
        tracker.finish_stream();
        renderer.finish(&mut frames);
        for f in frames.drain(..) { yield f.into_bytes(); }
    })
}

async fn collect(
    events: EventStream,
    format: Format,
    native: Format,
    model: &str,
    req: &Request,
    mut tracker: Tracker,
) -> Reply {
    let mut events = require_completion(events);
    let mut agg = Aggregate::default();
    while let Some(ev) = events.next().await {
        tracker.observe_stream_event(&ev);
        agg.push(&ev);
    }
    if let Some((status, msg)) = agg.error.clone() {
        let msg = if ambiguous_upstream_status(status) {
            tracker.diagnostic_failure(crate::diagnostics::Failure::classified(
                crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME,
            ));
            ambiguous_upstream_message(status, &msg)
        } else {
            msg
        };
        let mut body = formats::translated_error_body(format, native, status, &msg);
        if status == 403 && crate::devin::is_request_permission_denied(&msg) {
            tracker.not_the_accounts_failure();
            if format == Format::Responses
                && let Some(err) = body.get_mut("error").and_then(Value::as_object_mut)
            {
                err.insert("code".into(), "unauthorized_client".into());
            }
        }
        tracker.finish(status, &agg.usage, Some(msg));
        return Reply::Error(status, body);
    }
    tracker.finish(200, &agg.usage, None);
    Reply::Json(formats::render_full(format, &agg, model, req))
}

/// Private Responses events left out, by client program, for `/metrics`: a client
/// wrongly taken for one that isn't Codex shows up here.
static PRIVATE_DROPPED: parking_lot::Mutex<std::collections::BTreeMap<&'static str, u64>> =
    parking_lot::Mutex::new(std::collections::BTreeMap::new());

pub fn count_private_dropped(client_app: Option<&'static str>) {
    *PRIVATE_DROPPED.lock().entry(client_app.unwrap_or("other")).or_default() += 1;
}

pub fn private_dropped() -> Vec<(&'static str, u64)> {
    PRIVATE_DROPPED.lock().iter().map(|(k, v)| (*k, *v)).collect()
}

/// Codex reads its private events (`response.metadata` drives its routing and safety
/// buffering), so every Codex client keeps them, including app-server hosts such as
/// T3 Code that name themselves only in `originator`. `client_app` doesn't know those
/// hosts, so it must not decide this.
pub(crate) fn reads_private_events(headers: &HeaderMap) -> bool {
    crate::clients::is_codex(headers) || headers.contains_key("originator")
}

/// Codex's own events (`response.metadata`, `codex.*`), Meta's `response.subscription_usage`
/// and the Responses websocket's timing telemetry are not public Responses events, and
/// strict clients reject an event they don't know.
pub(crate) fn private_event(name: &str) -> bool {
    matches!(name, "response.metadata" | "response.subscription_usage")
        || name.starts_with("codex.")
        || name.starts_with("responsesapi.")
}

/// Whether a frame is one of those, by its SSE event name or its `type`. A frame that
/// produced an IR event (usage, an error, the end) is never one: it is always forwarded.
pub(crate) fn private_frame(event: Option<&str>, data: Option<&Value>, events: &[Event]) -> bool {
    events.is_empty()
        && (event.is_some_and(private_event) || data.and_then(|v| v["type"].as_str()).is_some_and(private_event))
}

/// Preserve the provider's numbering except for the numbered events we
/// actually removed. Telemetry without a sequence number consumes no slot.
#[derive(Default)]
pub(crate) struct PublicSequence {
    dropped: u64,
}

impl PublicSequence {
    pub fn omit(&mut self, data: Option<&Value>) {
        if let Some(number) = data.and_then(|v| v["sequence_number"].as_u64()) {
            self.dropped = if number == 0 { 1 } else { self.dropped + 1 };
        }
    }

    pub fn shifted(&self) -> bool {
        self.dropped != 0
    }

    pub fn adjust(&mut self, event: Option<&str>, data: &mut Value) -> bool {
        // Numbered private metadata can precede response.created. In that
        // case the first public frame still needs its offset.
        if (event == Some("response.created") || data["type"] == "response.created")
            && data["sequence_number"].as_u64().is_none_or(|n| n == 0)
        {
            self.dropped = 0;
        }
        if self.shifted()
            && let Some(n) = data["sequence_number"].as_u64().and_then(|n| n.checked_sub(self.dropped))
        {
            data["sequence_number"] = n.into();
            return true;
        }
        false
    }
}

fn tracker_rejects_empty_incomplete(tracker: &Tracker) -> bool {
    tracker.acct.as_ref().is_some_and(|acct| acct.provider == Provider::Codex && acct.is_oauth())
}

/// Forwards upstream SSE events untouched while tapping usage. With `drop_private`, a
/// native Responses stream leaves out the private events of `private_event`.
#[cfg(test)]
fn passthrough_stream(
    body: ByteStream,
    native: Format,
    tracker: Tracker,
    unwrap: bool,
    event_limit: usize,
    drop_private: bool,
) -> FrameStream {
    passthrough_stream_with_restore(body, native, tracker, unwrap, event_limit, drop_private, None)
}

fn passthrough_stream_with_restore(
    body: ByteStream,
    native: Format,
    tracker: Tracker,
    unwrap: bool,
    event_limit: usize,
    drop_private: bool,
    tool_restore: Option<upstream::XaiToolRestore>,
) -> FrameStream {
    let drop_private = drop_private && native == Format::Responses;
    // Once the first token was counted, a plain text delta changes nothing Fusebox
    // records (usage, quota, cache diagnostics, errors, the end), so it is relayed
    // without being parsed. Antigravity rewrites every event, and Meta reads its
    // usage from frames, so their events are always parsed.
    let fast_deltas = !unwrap
        && tool_restore.is_none()
        && matches!(native, Format::Responses | Format::Claude)
        && !tracker.acct.as_ref().is_some_and(|acct| acct.provider == Provider::Meta);

    struct PassthroughStream {
        body: ByteStream,
        native: Format,
        tracker: Tracker,
        unwrap: bool,
        tool_restore: Option<upstream::XaiToolRestore>,
        drop_private: bool,
        fast_deltas: bool,
        sequence: PublicSequence,
        dec: SseDecoder,
        parser: Box<dyn formats::StreamParser>,
        evs: Vec<Event>,
        batch: Vec<crate::sse::ByteEvent>,
        batch_cursor: usize,
        received: Vec<(usize, Option<Value>, Vec<Event>)>,
        recv_cursor: usize,
        transport_error: Option<String>,
        pending_done: bool,
        eof_reached: bool,
        finished: bool,
    }

    impl Stream for PassthroughStream {
        type Item = Frame;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
            use std::task::Poll;

            let this = self.as_mut().get_mut();
            if this.pending_done {
                this.pending_done = false;
                this.finished = true;
                this.tracker.finish_stream();
                return Poll::Ready(Some(Frame::from_data("[DONE]")));
            }
            if this.finished {
                return Poll::Ready(None);
            }
            loop {
                while this.batch_cursor < this.batch.len() {
                    let index = this.batch_cursor;
                    this.batch_cursor += 1;
                    let sse = std::mem::take(&mut this.batch[index]);
                    if !this.received.get(this.recv_cursor).is_some_and(|(parsed_at, _, _)| *parsed_at == index) {
                        // A numbered private event may have preceded this delta in
                        // the same pre-parsed batch.
                        if this.sequence.shifted()
                            && let Ok(mut v) = serde_json::from_slice::<Value>(&sse.data)
                            && this.sequence.adjust(sse.event.as_deref(), &mut v)
                        {
                            return Poll::Ready(Some(Frame::fast_delta(sse.event, v.to_string().into())));
                        }
                        return Poll::Ready(Some(Frame::fast_delta(sse.event, sse.data)));
                    }
                    let (_, parsed, events) = std::mem::take(&mut this.received[this.recv_cursor]);
                    this.recv_cursor += 1;
                    if this.native == Format::Chat && sse.data_str().trim() == "[DONE]" {
                        if !this.tracker.stream_finished && this.tracker.stream_error.is_none() {
                            this.tracker.observe_stream_event(&premature_end());
                            this.tracker.finish_stream();
                            this.pending_done = true;
                            return Poll::Ready(Some(stream_error_frame(this.native, 502, PREMATURE_END)));
                        }
                        this.tracker.finish_stream();
                        this.finished = true;
                        return Poll::Ready(Some(Frame::from_data("[DONE]")));
                    }
                    // Fusebox's own observers below have already read it.
                    if this.drop_private && private_frame(sse.event.as_deref(), parsed.as_ref(), &events) {
                        this.sequence.omit(parsed.as_ref());
                        count_private_dropped(this.tracker.log.client_app);
                        tracing::debug!(
                            request_id = this.tracker.log.id,
                            client_app = this.tracker.log.client_app,
                            event = sse.event.as_deref().or(parsed.as_ref().and_then(|v| v["type"].as_str())),
                            "left out a private Responses event this client does not read"
                        );
                        continue;
                    }
                    let mut empty_incomplete_error: Option<(u16, String)> = None;
                    for ev in events {
                        this.tracker.observe_stream_event(&ev);
                        if this.native == Format::Responses
                            && let Event::Error { status, message } = &ev
                            && message == formats::responses::EMPTY_INCOMPLETE_ERROR
                        {
                            empty_incomplete_error = Some((*status, message.clone()));
                        }
                    }
                    if let Some((status, message)) = empty_incomplete_error {
                        this.tracker.finish_stream();
                        this.finished = true;
                        return Poll::Ready(Some(stream_error_frame(this.native, status, &message)));
                    }
                    let claude_stop = this.native == Format::Claude
                        && (sse.event.as_deref() == Some("message_stop")
                            || parsed.as_ref().is_some_and(|v| v["type"] == "message_stop"));
                    if claude_stop && !this.tracker.stream_finished && this.tracker.stream_error.is_none() {
                        this.tracker.observe_stream_event(&premature_end());
                        this.tracker.finish_stream();
                        this.finished = true;
                        return Poll::Ready(Some(stream_error_frame(this.native, 502, PREMATURE_END)));
                    }
                    let data = match parsed {
                        Some(mut v) => {
                            let mut modified = this.drop_private && this.sequence.adjust(sse.event.as_deref(), &mut v);
                            if this.native == Format::Responses
                                && matches!(this.tracker.stream_error, Some((429, _)))
                                && let Some(scope) = &this.tracker.limit_scope
                            {
                                modified |= update_limit_frame(
                                    &this.tracker.app,
                                    &this.tracker.log.model,
                                    scope,
                                    &mut v,
                                    false,
                                );
                            }
                            if this.unwrap {
                                v = crate::antigravity::unwrap(v);
                                modified = true;
                            }
                            if let Some(restore) = &this.tool_restore
                                && restore.restore_value(&mut v)
                            {
                                modified = true;
                            }
                            if modified { v.to_string().into() } else { sse.data }
                        }
                        None => sse.data,
                    };
                    return Poll::Ready(Some(Frame::new(sse.event, data)));
                }
                if this.dec.failed() {
                    this.tracker.diagnostic_failure(crate::diagnostics::Failure::classified("upstream_event_limit"));
                    this.tracker
                        .observe_stream_event(&Event::Error { status: 502, message: crate::sse::LIMIT_ERROR.into() });
                    this.tracker.finish_stream();
                    this.finished = true;
                    return Poll::Ready(Some(stream_error_frame(this.native, 502, crate::sse::LIMIT_ERROR)));
                }
                if this.eof_reached {
                    this.finished = true;
                    if !this.tracker.stream_finished && this.tracker.stream_error.is_none() {
                        let message = this.transport_error.take().unwrap_or_else(|| PREMATURE_END.into());
                        this.tracker.observe_stream_event(&Event::Error { status: 502, message: message.clone() });
                        this.tracker.finish_stream();
                        return Poll::Ready(Some(stream_error_frame(this.native, 502, &message)));
                    }
                    this.tracker.finish_stream();
                    return Poll::Ready(None);
                }
                this.batch.clear();
                this.batch_cursor = 0;
                this.received.clear();
                this.recv_cursor = 0;
                match this.body.as_mut().poll_next(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(Ok(chunk))) => this.dec.push_bytes_into(&chunk, &mut this.batch),
                    Poll::Ready(Some(Err(e))) => {
                        if !this.tracker.stream_finished {
                            this.tracker
                                .diagnostic_failure(crate::diagnostics::Failure::http("upstream_body_read", &e));
                        }
                        this.transport_error = Some(format!("upstream stream error: {e}"));
                        this.dec.finish_bytes_into(&mut this.batch);
                        this.eof_reached = true;
                    }
                    Poll::Ready(None) => {
                        this.dec.finish_bytes_into(&mut this.batch);
                        this.eof_reached = true;
                    }
                }
                // Capture every event already received before yielding anything to
                // the client. Dropping the body during an early frame must not
                // discard usage later in the same upstream chunk. Keep terminal
                // state tied to forwarded events so an early disconnect stays 499.
                for (index, sse) in this.batch.iter().enumerate() {
                    if this.fast_deltas
                        && this.tracker.log.ttft_ms.is_some()
                        && formats::observe_fast_passthrough_text_delta(
                            this.native,
                            sse.event.as_deref(),
                            sse.data_str(),
                            this.parser.as_mut(),
                        )
                    {
                        continue;
                    }
                    let done = this.native == Format::Chat && sse.data_str().trim() == "[DONE]";
                    let parsed = serde_json::from_slice::<Value>(&sse.data).ok();
                    if let Some(v) = &parsed {
                        this.tracker.observe_quota_value(v);
                        this.tracker.observe_wire(v);
                    }
                    this.parser.feed_bytes(sse, parsed.as_ref(), &mut this.evs);
                    for ev in &this.evs {
                        if let Event::Usage(usage) = ev {
                            this.tracker.stream_usage.merge(usage);
                        }
                    }
                    this.received.push((index, parsed, std::mem::take(&mut this.evs)));
                    if done {
                        break;
                    }
                }
            }
        }
    }

    let mut parser = formats::parser(native);
    parser.set_reject_empty_incomplete(tracker_rejects_empty_incomplete(&tracker));
    Box::pin(PassthroughStream {
        body,
        native,
        tracker,
        unwrap,
        tool_restore,
        drop_private,
        fast_deltas,
        sequence: PublicSequence::default(),
        dec: SseDecoder::with_limit(event_limit),
        parser,
        evs: Vec::new(),
        batch: Vec::new(),
        batch_cursor: 0,
        received: Vec::new(),
        recv_cursor: 0,
        transport_error: None,
        pending_done: false,
        eof_reached: false,
        finished: false,
    })
}

/// Non-streaming client on a stream-only upstream (Codex): return the final response object.
type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<bytes::Bytes>> + Send>>;

#[cfg(test)]
async fn collect_passthrough(
    body: ByteStream,
    native: Format,
    tracker: Tracker,
    format: Format,
    event_limit: usize,
) -> Reply {
    collect_passthrough_with_restore(body, native, tracker, format, event_limit, None).await
}

async fn collect_passthrough_with_restore(
    mut body: ByteStream,
    native: Format,
    mut tracker: Tracker,
    format: Format,
    event_limit: usize,
    tool_restore: Option<upstream::XaiToolRestore>,
) -> Reply {
    let mut dec = SseDecoder::with_limit(event_limit);
    let mut parser = formats::parser(native);
    parser.set_reject_empty_incomplete(tracker_rejects_empty_incomplete(&tracker));
    let mut agg = Aggregate::default();
    let mut final_obj: Option<Value> = None;
    let mut evs = Vec::new();
    let mut handle =
        |tracker: &mut Tracker, sse: crate::sse::ByteEvent, agg: &mut Aggregate, final_obj: &mut Option<Value>| {
            let parsed = serde_json::from_slice::<Value>(&sse.data).ok();
            if let Some(v) = &parsed {
                tracker.observe_quota_value(v);
                tracker.observe_wire(v);
            }
            parser.feed_bytes(&sse, parsed.as_ref(), &mut evs);
            for e in evs.drain(..) {
                tracker.observe_stream_event(&e);
                agg.push(&e);
            }
            if let Some(mut v) = parsed
                && matches!(v["type"].as_str(), Some("response.completed" | "response.incomplete" | "response.done"))
            {
                *final_obj = Some(v["response"].take());
            }
        };
    while let Some(chunk) = body.next().await {
        match chunk {
            Ok(c) => dec.push_bytes(&c).into_iter().for_each(|s| handle(&mut tracker, s, &mut agg, &mut final_obj)),
            Err(e) => {
                if agg.finish.is_none() {
                    tracker.diagnostic_failure(crate::diagnostics::Failure::http("upstream_body_read", &e));
                    agg.error = Some((502, format!("upstream stream error: {e}")));
                }
                break;
            }
        }
        if dec.failed() {
            agg.error = Some((502, crate::sse::LIMIT_ERROR.into()));
            break;
        }
    }
    dec.finish_bytes().into_iter().for_each(|s| handle(&mut tracker, s, &mut agg, &mut final_obj));
    // A trailing multiline event can first cross the limit in the final flush.
    if dec.failed() {
        tracker.diagnostic_failure(crate::diagnostics::Failure::classified("upstream_event_limit"));
        agg.error.get_or_insert_with(|| (502, crate::sse::LIMIT_ERROR.into()));
    }
    if let Some((status, msg)) = agg.error.clone() {
        let msg = if ambiguous_upstream_status(status) {
            tracker.diagnostic_failure(crate::diagnostics::Failure::classified(
                crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME,
            ));
            ambiguous_upstream_message(status, &msg)
        } else {
            msg
        };
        let mut body = formats::error_body(format, status, &msg);
        if status == 403 && crate::devin::is_request_permission_denied(&msg) {
            tracker.not_the_accounts_failure();
            if format == Format::Responses
                && let Some(err) = body.get_mut("error").and_then(Value::as_object_mut)
            {
                err.insert("code".into(), "unauthorized_client".into());
            }
        }
        tracker.finish(status, &agg.usage, Some(msg));
        return Reply::Error(status, body);
    }
    if agg.finish.is_none() {
        tracker.finish(502, &agg.usage, Some(PREMATURE_END.into()));
        return error_reply(format, 502, PREMATURE_END);
    }
    tracker.finish(200, &agg.usage, None);
    match final_obj {
        Some(mut obj) => {
            // Codex omits streamed output from the final event; fill it in.
            if obj["output"].as_array().is_none_or(|a| a.is_empty()) {
                let req = Request::default();
                let rebuilt = formats::responses::render_full(&agg, obj["model"].as_str().unwrap_or_default(), &req);
                obj["output"] = rebuilt["output"].clone();
            }
            if let Some(restore) = &tool_restore {
                restore.restore_value(&mut obj);
            }
            Reply::Json(obj)
        }
        None => {
            let mut obj =
                formats::render_full(format, &agg, agg.model.as_deref().unwrap_or_default(), &Request::default());
            if let Some(restore) = &tool_restore {
                restore.restore_value(&mut obj);
            }
            Reply::Json(obj)
        }
    }
}

// ------------------------------------------------------------------ utilities

/// `/v1/messages/count_tokens`: ask Claude when possible, otherwise estimate.
pub async fn count_tokens(app: Arc<App>, headers: HeaderMap, mut body: Value) -> (Value, bool) {
    let cfg = app.cfg();
    // The client's model-map and allowlist apply as to any request; a model it
    // may not use is counted here, never on an account.
    let raw = body["model"].as_str().unwrap_or_default().to_string();
    let admitted = match crate::policy::admit_model(&app, &headers, &raw) {
        Ok(admitted) => admitted,
        Err(_) => return (json!({ "input_tokens": estimate_tokens(&body) }), true),
    };
    if admitted.mapped.is_some() {
        body["model"] = admitted.model.clone().into();
    }
    let (model, _) = ir::split_model_suffix(&admitted.model);
    let (only, model) = app.pool.route(&model);
    let model = app.pool.canonical(&model, only.as_ref());
    let session = crate::affinity::session_key(&headers, &body);
    if let Ok(selected) = app.sessions.pick_with_reason(&app.pool, &cfg, &model, session.as_deref(), &[], only.as_ref())
        && selected.account.provider == Provider::Claude
        && crate::oauth::ensure_fresh(&app, &selected.account, Duration::minutes(5), false).await.is_ok()
    {
        app.sessions.persist_selection(&selected).await;
        let acct = selected.account;
        let upstream_model = selected.model;
        let mut body = body.clone();
        upstream::strip_foreign_advisor_blocks(&mut body, &acct.id, |id| app.advisor_owners.lookup(id));
        let p = upstream::prepare(
            &Target {
                acct: &acct,
                cfg: &cfg,
                client_headers: &headers,
                model: &upstream_model,
                wire: Format::Claude,
                passthrough: true,
                stream: false,
                count_tokens: true,
                cache_key: None,
                provider_session: None,
                cache_defaults: true,
                siwc: None,
            },
            body,
        );
        let mut rb = app.http.control_for_account(&acct).post(&p.url);
        for (k, v) in &p.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        if let Ok(resp) = rb.json(&p.body).send().await
            && resp.status().is_success()
            && let Ok(v) = resp.json::<Value>().await
            && v["input_tokens"].is_u64()
        {
            return (v, false);
        }
    }
    (json!({ "input_tokens": estimate_tokens(&body) }), true)
}

pub fn estimate_tokens(body: &Value) -> u64 {
    crate::token_count::estimate_tokens(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a stream cut at shutdown ends with, after these frames.
    async fn cut_after(format: Format, sent: Vec<Frame>) -> Vec<Frame> {
        let cutoff = tokio_util::sync::CancellationToken::new();
        let frames: FrameStream = Box::pin(futures::stream::iter(sent).chain(futures::stream::pending()));
        let Reply::Stream { mut frames, .. } =
            ending_at(cutoff.clone(), format, Reply::Stream { frames, account: "a".into() })
        else {
            unreachable!()
        };
        let mut seen = Vec::new();
        loop {
            match tokio::time::timeout(std::time::Duration::from_millis(50), frames.next()).await {
                Ok(Some(frame)) => seen.push(frame),
                Ok(None) => return seen,
                // Everything sent has arrived and the answer hangs: the time to finish runs out.
                Err(_) => cutoff.cancel(),
            }
        }
    }

    /// An answer cut at shutdown ends with an error event its client can read, so it isn't
    /// taken for a whole one. An answer that had already ended, or failed, gets none: only
    /// its connection was still open.
    #[tokio::test]
    async fn a_cut_answer_ends_with_an_error_unless_it_had_ended() {
        let delta = || Frame::named_bytes("content_block_delta", r#"{"type":"content_block_delta"}"#);
        let cut = cut_after(Format::Claude, vec![delta()]).await;
        let last: Value = serde_json::from_slice(&cut[1].data).unwrap();
        assert_eq!((cut.len(), cut[1].event.as_deref()), (2, Some("error")));
        assert_eq!((&last["type"], &last["error"]["message"]), (&json!("error"), &json!(STOPPED)));

        // Codex reads an error's code only as a string, and drops the event otherwise.
        let cut = cut_after(Format::Responses, vec![Frame::named_bytes("response.created", "{}")]).await;
        let last: Value = serde_json::from_slice(&cut[1].data).unwrap();
        assert_eq!((&last["type"], &last["status"]), (&json!("error"), &json!(503)));
        assert_eq!(last["error"]["code"], "server_is_overloaded");

        for (format, end) in [
            (Format::Claude, Frame::named_bytes("message_stop", r#"{"type":"message_stop"}"#)),
            (Format::Claude, Frame::from_data(r#"{"type":"message_stop"}"#)),
            (Format::Claude, Frame::named_bytes("error", r#"{"type":"error","error":{"message":"overloaded"}}"#)),
            (Format::Responses, Frame::named_bytes("response.completed", r#"{"type":"response.completed"}"#)),
            (Format::Responses, Frame::from_data(r#"{"type":"response.failed","response":{}}"#)),
            (Format::Responses, Frame::named_bytes("response.done", r#"{"type":"response.done"}"#)),
            (
                Format::Responses,
                Frame::from_data(r#"{"response": {"status":"completed"}, "type": "response.completed"}"#),
            ),
            (Format::Claude, Frame::from_data(r#"{ "type" : "message_stop" }"#)),
            (Format::Chat, Frame::from_data("[DONE]")),
            (Format::Gemini, Frame::from_data(r#"{"candidates":[{"finishReason":"STOP"}]}"#)),
        ] {
            let cut = cut_after(format, vec![delta(), end]).await;
            assert_eq!(cut.len(), 2, "{format:?}: {:?}", cut.last().map(|frame| &frame.data));
        }
        // An event that only mentions an ending is not one.
        for mention in
            [r#"{"type":"response.completed_part"}"#, r#"{"type":"response.output_text.delta","delta":"error"}"#]
        {
            let cut = cut_after(Format::Responses, vec![Frame::from_data(mention)]).await;
            assert_eq!((cut.len(), cut[1].event.as_deref()), (2, Some("error")), "{mention}");
        }
    }

    fn upstream_headers(pairs: &[(&'static str, String)]) -> reqwest::header::HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (reqwest::header::HeaderName::from_static(name), value.parse().unwrap()))
            .collect()
    }

    #[test]
    fn attempt_destinations_are_public_names_only() {
        for (url, public) in [
            ("https://user:pass@api.openai.com:443/org/name?key=secret#fragment", "api.openai.com"),
            ("wss://chatgpt.com/backend-api/codex/responses?auth=secret", "chatgpt.com"),
            ("https://eu-aiplatform.googleapis.com/v1/projects/secret", "aiplatform.googleapis.com"),
            ("https://api.openai.com.tenant.example/key", "custom"),
            ("http://user:secret@127.0.0.1:8000", "custom"),
            ("https://api.openai.com@private.example/secret", "custom"),
            ("invalid url", "custom"),
        ] {
            assert_eq!(RoutingAttempt::destination(url), public);
        }
    }

    #[test]
    fn claude_overage_reset_is_never_taken_for_a_cooldown() {
        const CLAIM: &str = "anthropic-ratelimit-unified-representative-claim";
        const RESET: &str = "anthropic-ratelimit-unified-reset";
        let now = Utc::now().timestamp();
        let month = (now + 20 * 86_400).to_string();
        // Paid overage resets at the monthly billing boundary, not with a subscription window.
        let overage = upstream_headers(&[(CLAIM, "overage".into()), (RESET, month.clone())]);
        assert_eq!(reset_after(&overage, ""), None);
        let five_hour = upstream_headers(&[(CLAIM, "five_hour".into()), (RESET, (now + 7200).to_string())]);
        assert_eq!(reset_after(&five_hour, "").map(|t| t.timestamp()), Some(now + 7200));
        // No subscription window runs longer than a week.
        let unclaimed = reset_after(&upstream_headers(&[(RESET, month)]), "").unwrap();
        assert!(unclaimed > Utc::now() + Duration::days(6) && unclaimed <= Utc::now() + Duration::days(7));
        let retry = upstream_headers(&[("retry-after", "30".into()), (CLAIM, "overage".into())]);
        assert!(reset_after(&retry, "").is_some_and(|t| t <= Utc::now() + Duration::seconds(30)));

        // Without a window reading, an overage refusal pauses the model briefly.
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "test".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        let refusal = r#"{"type":"error","error":{"type":"rate_limit_error","message":"weekly limit"}}"#;
        assert!(quota_exhausted(&acct, "claude-opus-5-5", 429, refusal));
        mark_quota_exhausted(&acct, acct.attempt_epoch(), "claude-opus-5-5", &overage, refusal);
        let until = acct.exhausted_until("claude-opus-5-5").unwrap();
        assert!(until <= Utc::now() + Duration::minutes(5), "{until}");
    }

    #[test]
    fn claude_limit_headers_list_only_rate_limit_names_and_values() {
        let headers = upstream_headers(&[
            ("anthropic-ratelimit-unified-status", "rejected".into()),
            ("anthropic-ratelimit-unified-overage-disabled-reason", "out_of_credits".into()),
            ("retry-after", "60".into()),
            ("x-should-retry", "true".into()),
            ("anthropic-ratelimit-unified-note", "Bearer sk-secret https://private.test/?key=secret".into()),
            ("request-id", "req_secret".into()),
            ("set-cookie", "session=secret".into()),
        ]);
        assert_eq!(
            claude_limit_headers(&headers),
            "anthropic-ratelimit-unified-note=redacted \
             anthropic-ratelimit-unified-overage-disabled-reason=out_of_credits \
             anthropic-ratelimit-unified-status=rejected retry-after=60 x-should-retry=true"
        );
    }

    #[test]
    fn continuation_deltas_are_bounded_with_or_without_named_sse_events() {
        for named in [false, true] {
            let mut history = History::default();
            let mut frame =
                Frame::from_data(json!({"type":"response.output_text.delta","delta":"x".repeat(1 << 20)}).to_string());
            if named {
                frame.event = Some("response.output_text.delta".into());
            }
            for _ in 0..7 {
                assert!(history.observe(&frame).is_none());
            }
            assert!(!history.deltas.is_empty());
            assert_eq!(history.buffered, 7 * frame.data.len());
            assert!(!history.overflow);
            for _ in 0..3 {
                history.observe(&frame);
            }
            assert!(history.overflow, "named: {named}");
            assert!(history.deltas.is_empty(), "oversized history must be discarded");
            // Once discarded, later small deltas must not produce a partial history.
            history.observe(&Frame::from_data(json!({"type":"response.output_text.delta","delta":"tail"}).to_string()));
            assert!(history.deltas.is_empty());
        }
    }

    #[test]
    fn bounded_continuation_deltas_still_rebuild_the_completed_output() {
        for named in [false, true] {
            let mut history = History::default();
            for delta in ["hello", " world"] {
                let mut frame = Frame::from_data(
                    json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":delta})
                        .to_string(),
                );
                if named {
                    frame.event = Some("response.output_text.delta".into());
                }
                history.observe(&frame);
            }
            let response = history
                .observe(&Frame::from_data(json!({"type":"response.completed","response":{"output":[]}}).to_string()))
                .unwrap();
            assert_eq!(response["output"][0]["content"][0]["text"], "hello world", "named: {named}");
        }
    }

    #[tokio::test]
    async fn retry_budget_bounds_soft_retries_models_and_waits() {
        let mut budget = RetryBudget::new(2);
        assert!(budget.take("one", "a"));
        assert!(budget.take("one", "a")); // A soft retry preserves its account choice.
        assert!(budget.take("two", "a"));
        assert!(!budget.take("three", "a"));
        assert!(!budget.next_model());
        for _ in 3..MAX_ACCOUNTS {
            assert!(budget.take("two", "a"));
        }
        assert!(!budget.take("two", "a"));
        let mut budget = RetryBudget::new(10);
        budget.started = Instant::now() - (RETRY_BUDGET - std::time::Duration::from_secs(1));
        assert!(!budget.wait(std::time::Duration::from_secs(2)).await);
        budget.started = Instant::now() - RETRY_BUDGET;
        assert!(!budget.take("one", "a"));
    }

    #[test]
    fn only_anthropics_overload_waits_longer_and_its_waits_are_bounded_and_jittered() {
        assert!(overloaded(529, "{}"));
        assert!(overloaded(500, r#"{"type":"error","error":{"type":"overloaded_error"}}"#));
        assert!(!overloaded(503, r#"{"error":{"code":"server_is_overloaded"}}"#), "Codex keeps its own handling");
        assert!(!overloaded(429, "overloaded_error"), "a 429 is a rate limit or capacity");
        for (tries, base) in OVERLOAD_WAITS_MS.iter().enumerate() {
            // Tests wait a thousandth as long, so `base` is in microseconds here.
            let wait = overload_wait(tries as u32).unwrap().as_micros() as u64;
            assert!(wait >= base * 4 / 5 && wait <= base * 6 / 5, "try {tries}: {wait}");
        }
        assert_eq!(overload_wait(OVERLOAD_WAITS_MS.len() as u32), None, "a lasting overload stops retrying");
        let spread: std::collections::HashSet<_> =
            (0..50).map(|_| overload_wait(OVERLOAD_WAITS_MS.len() as u32 - 1).unwrap()).collect();
        assert!(spread.len() > 1, "waits are jittered");
    }

    #[test]
    fn soft_failures_retry_and_quota_does_not() {
        let h = reqwest::header::HeaderMap::new();
        let busy = r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;
        assert!(soft_failure(Provider::Antigravity, 429, &h, busy).is_some());
        assert!(soft_failure(Provider::Claude, 429, &h, busy).is_none());
        let quota = r#"{"error":{"status":"RESOURCE_EXHAUSTED","details":[{"reason":"QUOTA_EXHAUSTED"}]}}"#;
        assert!(soft_failure(Provider::Antigravity, 429, &h, quota).is_none());
        assert!(soft_failure(Provider::Antigravity, 503, &h, "No capacity available").is_some());
        let mut later = reqwest::header::HeaderMap::new();
        later.insert("retry-after", "3600".parse().unwrap());
        assert!(soft_failure(Provider::Codex, 429, &later, "{}").is_none());
        let mut soon = reqwest::header::HeaderMap::new();
        soon.insert("retry-after", "2".parse().unwrap());
        assert!(soft_failure(Provider::Codex, 429, &soon, "{}").is_some());
        assert!(soft_failure(Provider::Codex, 400, &h, "{}").is_none());
        // OpenAI's capacity shortage is retried on the same account only when its wait is
        // brief. A longer one moves the request on at once, and its wait goes to the client.
        let capacity = r#"{"error":{"message":"Codex is at capacity, please try again later"}}"#;
        assert_eq!(soft_failure(Provider::Codex, 429, &h, capacity), Some(std::time::Duration::ZERO));
        assert_eq!(soft_failure(Provider::Codex, 429, &later, capacity), None);
        assert_eq!(soft_failure(Provider::Codex, 429, &soon, capacity).map(|d| d.as_secs() <= 2), Some(true));
        assert!(long_capacity_wait(429, &later, capacity));
        assert!(!long_capacity_wait(429, &soon, capacity));
        assert!(!long_capacity_wait(429, &h, capacity), "no named wait: retried as before");
        assert!(!long_capacity_wait(429, &later, "{}"), "a plain rate limit is not a capacity shortage");
        assert_eq!(capacity_retry_after(429, &later, capacity), Some(CAPACITY_WAIT_LIMIT));
        assert_eq!(capacity_retry_after(429, &soon, capacity), Some(2));
        assert_eq!(capacity_retry_after(429, &h, capacity), None);
        assert_eq!(capacity_retry_after(429, &later, "{}"), None);
        let mut minutes = reqwest::header::HeaderMap::new();
        minutes.insert("retry-after", "256".parse().unwrap());
        // Codex's turn limit counts by its code, even when the message doesn't say "at capacity".
        let turn = r#"{"error":{"code":"turn_rate_limit_exceeded","message":"Too many turns, try again later"}}"#;
        assert!(at_capacity(429, turn));
        assert_eq!(soft_failure(Provider::Codex, 429, &minutes, turn), None);
        assert!(long_capacity_wait(429, &minutes, turn));
        assert_eq!(capacity_retry_after(429, &minutes, turn), Some(256));
        assert!(at_capacity(429, r#"{"error":{"code":"server_is_overloaded"}}"#));
        assert!(!at_capacity(503, capacity), "only 429s need telling apart from rate limits");
        assert!(!at_capacity(429, r#"{"error":{"code":"rate_limit_exceeded"}}"#));
    }

    #[test]
    fn codex_turn_limits_inside_a_stream_are_429s() {
        use crate::formats::StreamParser;
        for event in [
            json!({"type":"response.failed","response":{"error":{"code":"turn_rate_limit_exceeded","message":"Too many turns"}}}),
            json!({"type":"error","code":"turn_rate_limit_exceeded","message":"Too many turns"}),
        ] {
            let mut parser = formats::responses::Parser::default();
            let mut out = Vec::new();
            parser.feed_value(&crate::sse::SseEvent { event: None, data: event.to_string() }, Some(&event), &mut out);
            assert!(matches!(out.last(), Some(Event::Error { status: 429, .. })), "{event}");
        }
    }

    #[test]
    fn stream_errors_are_logged_by_plain_codes_only() {
        let labels = |event: Value| FirstError::of(&event).map(|e| (e.code, e.kind));
        let failed = json!({"type":"response.failed","response":{"error":{"code":"auth_unavailable","type":"invalid_request_error","message":"private detail"}}});
        assert_eq!(labels(failed.clone()), Some(("auth_unavailable".into(), "invalid_request_error".into())));
        assert!(FirstError::of(&failed).unwrap().raw.contains("auth_unavailable"));
        // A bare error event's type names the event, not the error.
        let bare = json!({"type":"error","code":"rate_limit_exceeded","message":"private detail"});
        assert_eq!(labels(bare), Some(("rate_limit_exceeded".into(), "none".into())));
        let odd = json!({"type":"error","error":{"code":"Has Spaces","type":"x".repeat(65)}});
        assert_eq!(labels(odd), Some(("other".into(), "other".into())));
        let numeric = json!({"type":"error","error":{"code":429,"type":"rate_limit_error"}});
        assert_eq!(labels(numeric), Some(("other".into(), "rate_limit_error".into())));
        assert_eq!(labels(json!({"type":"response.created","response":{"id":"r"}})), None);
        assert_eq!(labels(json!({"type":"response.output_text.delta","delta":"error"})), None);
    }

    #[test]
    fn only_a_claude_api_keys_empty_credit_balance_sits_it_out() {
        let directory = std::env::temp_dir().join(format!("fusebox-credit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("signed-in.json"),
            json!({"type":"claude","access_token":"token","email":"owner@example.com"}).to_string(),
        )
        .unwrap();
        let cfg = crate::config::Config {
            auth_dir: directory.to_string_lossy().into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "key".into(), ..Default::default() }],
            codex_api_key: vec![crate::config::KeyEntry { api_key: "codex".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let find = |provider: Provider, oauth: bool| {
            pool.all().into_iter().find(|a| a.provider == provider && a.is_oauth() == oauth).unwrap()
        };
        let (key, subscription, codex) =
            (find(Provider::Claude, false), find(Provider::Claude, true), find(Provider::Codex, false));
        let empty = "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing.";
        assert!(credit_exhausted(&key, 400, empty));
        assert!(credit_exhausted(&key, 400, &format!("  {}", empty.to_uppercase())));
        assert!(!credit_exhausted(&key, 429, empty));
        assert!(!credit_exhausted(&key, 400, "prompt is too long: your credit balance is too low"));
        assert!(!credit_exhausted(&subscription, 400, empty), "subscriptions are left alone");
        assert!(!credit_exhausted(&codex, 400, empty));
        // The pause covers the whole account and keeps the refusal, but is no wait to advertise.
        let until = Utc::now() + Duration::minutes(30);
        key.refuse(until, "API credit balance too low: empty", 400, empty);
        assert_eq!(key.cooling_until("claude-sonnet-4-6"), Some(until));
        assert_eq!(key.refusal(), Some((400, empty.to_string())));
        assert!(!key.paused_by_limit("claude-sonnet-4-6"));
        assert_eq!(key.state.lock().last_error(Utc::now()), Some("API credit balance too low: empty"));
        assert!(!quota_exhausted(&key, "claude-sonnet-4-6", 400, empty), "no subscription migration");
        key.state.lock().cooldowns.clear();
        assert_eq!(key.refusal(), None, "the refusal ends with its pause");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn only_limits_are_waits_to_advertise() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "test".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let account = pool.all().remove(0);
        let model = "gpt-6.1-sol";
        let soon = Utc::now() + Duration::seconds(30);
        let clear = || {
            let mut st = account.state.lock();
            st.cooldowns.clear();
            st.quota_cooldowns.clear();
            st.quota_refreshing = false;
            st.clear_error();
        };
        account.rate_limit(model, soon, "429: slow down");
        assert!(account.paused_by_limit(model));
        clear();
        account.exhaust(model, soon, "subscription quota exhausted: spent");
        assert!(account.paused_by_limit(model));
        clear();
        account.state.lock().quota_refreshing = true;
        assert!(account.paused_by_limit(model));
        clear();
        // A sign-in or permission pause, and a stalled model, are not waits however short.
        account.cool(None, soon, "401: unauthorized");
        assert!(!account.paused_by_limit(model));
        clear();
        account.cool(Some(model), soon, "upstream sent nothing within 120s");
        assert!(!account.paused_by_limit(model));
        assert!(!account.paused_by_stall(model), "only `stall` marks a stall");
        clear();
        // A stall is no rate limit, but a wait of its own, also next to a rate limit.
        account.stall(model, soon, "upstream sent nothing within 120s");
        assert!(!account.paused_by_limit(model));
        assert!(account.paused_by_stall(model));
        account.rate_limit("other-model", soon, "429: slow down");
        assert!(account.paused_by_stall(model));
        // A later pause of another kind replaces it.
        account.cool(Some(model), soon + Duration::seconds(5), "403: forbidden");
        assert!(!account.paused_by_stall(model));
        clear();
        account.stall(model, soon, "upstream sent nothing within 120s");
        account.cool(None, soon, "401: unauthorized");
        assert!(!account.paused_by_stall(model), "a sign-in pause is no wait");
        clear();
        account.cool(Some(model), soon, "upstream sent nothing within 120s");
        // Nor is a rate limit stacked on one.
        account.rate_limit(model, soon, "429: slow down");
        account.cool(None, Utc::now() + Duration::minutes(10), "403: forbidden");
        assert!(!account.paused_by_limit(model));
    }

    #[test]
    fn only_confirmed_subscription_exhaustion_triggers_migration() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "test".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let account = pool.all().remove(0);
        for code in ["rate_limit_exceeded", "RESOURCE_EXHAUSTED", "context_length_exceeded", "invalid_api_key"] {
            assert!(!quota_exhausted(&account, "gpt-6.1-sol", 429, &json!({"error":{"code":code}}).to_string()));
        }
        for code in [
            "usage_limit_reached",
            "insufficient_quota",
            "QUOTA_EXHAUSTED",
            "credit_balance_exhausted",
            "subscription_sharing_usage_limit_exceeded",
        ] {
            assert!(quota_exhausted(&account, "gpt-6.1-sol", 429, &json!({"error":{"code":code}}).to_string()));
        }
        assert!(!quota_exhausted(&account, "gpt-6.1-sol", 400, "context length exceeded"));
    }
}

#[cfg(test)]
mod fast_relay_tests {
    //! Plain text deltas are relayed without being parsed once the first token was
    //! counted; what reaches the client and what is recorded stay as they were.
    use super::*;
    use crate::config::{Config, KeyEntry};

    type Events = Vec<(&'static str, Value)>;

    fn tracker(format: Format) -> (Arc<App>, Tracker) {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![KeyEntry { api_key: "mock-only".into(), ..Default::default() }],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let mut tracker = Tracker::new(&app, format, true, "http", "model-x");
        tracker.attempt(&app.pool.all()[0]);
        (app, tracker)
    }

    #[tokio::test]
    async fn account_timing_excludes_retry_wait_and_previous_attempts() {
        let (app, mut tracker) = tracker(Format::Responses);
        let account = app.pool.all()[0].clone();
        tracker.log.routing_attempts.push(RoutingAttempt::new(&account, "model-x"));
        tracker.attempt_result(529, None);
        tracker.before_retry_wait();
        let elapsed = tracker.log.routing_attempts[0].elapsed_ms.unwrap();
        // Simulate time passing while the tracker waits for the next selection.
        tracker.started -= std::time::Duration::from_secs(30);
        tracker.attempt_started -= std::time::Duration::from_secs(30);
        Tracker::close_attempt(&mut tracker.log, tracker.attempt_started);
        assert_eq!(tracker.log.routing_attempts[0].elapsed_ms, Some(elapsed));
        tracker.log.routing_attempts.push(RoutingAttempt::new(&account, "model-x"));
        tracker.attempt(&account);
        tracker.attempt_started -= std::time::Duration::from_secs(10);
        tracker.slot_ready();
        tracker.first_token();
        tracker.finish(200, &Usage::default(), None);
        let served = &tracker.log.routing_attempts[1];
        assert!(tracker.log.ttft_ms.unwrap() >= served.ttft_ms.unwrap() + 30_000);
        assert!(tracker.log.latency_ms >= served.elapsed_ms.unwrap() + 30_000);
    }

    #[tokio::test]
    async fn unfinished_parallel_tools_never_emit_done_on_cancel_or_overflow() {
        for limit in [1024, 4096] {
            let (app, tracker) = tracker(Format::Responses);
            let mut cfg = (*app.cfg()).clone();
            cfg.stream_limits.event_bytes = limit;
            app.set_config(cfg);
            let events = vec![
                Event::ToolStart { key: 0, id: "a".into(), name: "read".into() },
                Event::ToolArgs { key: 0, delta: "{".into() },
                Event::ToolStart { key: 1, id: "b".into(), name: "read".into() },
                Event::ToolArgs { key: 1, delta: " ".repeat(1024) },
                Event::Error { status: 499, message: "cancelled".into() },
            ];
            let frames: Vec<_> = render_stream(
                Box::pin(futures::stream::iter(events)),
                Format::Responses,
                "m".into(),
                Arc::new(Request::default()),
                tracker,
            )
            .collect()
            .await;
            assert!(frames.iter().all(|f| !f.event.as_deref().is_some_and(|name| name.ends_with(".done"))));
            assert_eq!(frames.last().unwrap().event.as_deref(), Some("response.failed"));
            assert_eq!(app.stats.recent.lock().back().unwrap().status, if limit == 1024 { 502 } else { 499 });
        }
    }

    fn body(chunks: &[Events], named: bool) -> ByteStream {
        let chunks: Vec<reqwest::Result<bytes::Bytes>> = chunks
            .iter()
            .map(|events| {
                let text: String =
                    events
                        .iter()
                        .map(|(name, data)| {
                            if named { format!("event: {name}\ndata: {data}\n\n") } else { format!("data: {data}\n\n") }
                        })
                        .collect();
                Ok(bytes::Bytes::from(text))
            })
            .collect();
        Box::pin(futures::stream::iter(chunks))
    }

    /// A Claude answer in three upstream chunks: its start and first delta, fifty
    /// deltas (some mentioning endings), and its end with the usage.
    fn claude_answer() -> Vec<Events> {
        let delta = |text: String| {
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            )
        };
        vec![
            vec![
                (
                    "message_start",
                    json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"model-x","content":[],"usage":{"input_tokens":10,"output_tokens":1}}}),
                ),
                (
                    "content_block_start",
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                ),
                delta("Hel".into()),
            ],
            (0..50).map(|i| delta(format!("w{i} \"quoted\" \u{2014} an error, message_stop \\n "))).collect(),
            vec![
                ("content_block_stop", json!({"type":"content_block_stop","index":0})),
                (
                    "message_delta",
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":51}}),
                ),
                ("message_stop", json!({"type":"message_stop"})),
            ],
        ]
    }

    fn responses_answer() -> Vec<Events> {
        let delta = |text: String| {
            (
                "response.output_text.delta",
                json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":text}),
            )
        };
        vec![
            vec![
                (
                    "response.created",
                    json!({"type":"response.created","response":{"id":"resp_1","model":"model-x","status":"in_progress","output":[]}}),
                ),
                (
                    "response.output_item.added",
                    json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}),
                ),
                delta("Hel".into()),
            ],
            (0..50).map(|i| delta(format!("w{i} \"quoted\" \u{2014} response.completed error "))).collect(),
            vec![(
                "response.completed",
                json!({"type":"response.completed","response":{"id":"resp_1","model":"model-x","status":"completed","output":[],"usage":{"input_tokens":10,"output_tokens":51}}}),
            )],
        ]
    }

    #[tokio::test]
    async fn relayed_text_deltas_reach_the_client_unchanged_and_the_answer_still_counts() {
        for (format, chunks, named) in [
            (Format::Claude, claude_answer(), true),
            (Format::Responses, responses_answer(), true),
            (Format::Responses, responses_answer(), false),
        ] {
            let (app, tracker) = tracker(format);
            let frames: Vec<Frame> =
                passthrough_stream(body(&chunks, named), format, tracker, false, 16 << 20, false).collect().await;
            let sent: Vec<_> = chunks
                .iter()
                .flatten()
                .map(|(name, data)| (named.then(|| name.to_string()), data.to_string()))
                .collect();
            let got: Vec<_> =
                frames.iter().map(|f| (f.event.as_deref().map(String::from), f.data_str().to_owned())).collect();
            assert_eq!(got, sent, "{format:?}");
            let log = app.stats.recent.lock()[0].clone();
            assert_eq!((log.status, log.input_tokens, log.output_tokens), (200, 10, 51), "{format:?}");
        }
    }

    #[tokio::test]
    async fn leaving_while_deltas_are_relayed_is_still_a_disconnect() {
        let (app, tracker) = tracker(Format::Claude);
        let mut frames =
            passthrough_stream(body(&claude_answer(), true), Format::Claude, tracker, false, 16 << 20, false);
        // The first chunk, then one delta of the second.
        for _ in 0..4 {
            frames.next().await.unwrap();
        }
        drop(frames);
        let log = app.stats.recent.lock()[0].clone();
        assert_eq!((log.status, log.input_tokens, log.output_tokens), (499, 10, 1));
    }

    #[test]
    fn a_text_delta_that_mentions_an_ending_does_not_end_the_answer() {
        let frame = |v: Value| Frame::from_data(v.to_string());
        let text = json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":"response.completed error message_stop"});
        assert!(!ends_answer(Format::Responses, &frame(text)));
        let text = json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"an error: message_stop"}});
        assert!(!ends_answer(Format::Claude, &frame(text)));
        assert!(ends_answer(Format::Responses, &frame(json!({"type":"response.completed","response":{}}))));
        assert!(ends_answer(Format::Claude, &frame(json!({"type":"error","error":{"type":"overloaded_error"}}))));
        assert!(ends_answer(Format::Claude, &frame(json!({"type":"message_stop"}))));
    }

    #[test]
    fn unnamed_deltas_are_buffered_for_the_rebuild_as_named_ones_are() {
        let mut history = History::default();
        let chunks = responses_answer();
        for (_, data) in chunks.iter().flatten().take(chunks[0].len() + chunks[1].len()) {
            assert!(history.observe(&Frame::from_data(data.to_string())).is_none());
        }
        // `response.created` and the item's start are buffered too, as before.
        assert_eq!(history.deltas.len(), chunks[0].len() + chunks[1].len());
        let response = history.observe(&Frame::from_data(chunks[2][0].1.to_string())).unwrap();
        let text: String = (0..50).map(|i| format!("w{i} \"quoted\" \u{2014} response.completed error ")).collect();
        assert_eq!(response["output"][0]["content"][0]["text"], format!("Hel{text}"));
    }

    async fn boot(events: Events) -> Boot {
        let limits = crate::stream_limits::Limits::default();
        let mut first_error = None;
        bootstrap(body(&[events], true), Format::Claude, None, &limits, "model-x", &mut first_error, false).await
    }

    #[tokio::test]
    async fn the_first_content_error_or_end_in_a_chunk_decides_the_stream() {
        let answer = claude_answer();
        let (start, text) = (answer[0][0].clone(), answer[0][2].clone());
        let overloaded = ("error", json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}));
        let mut late_error = vec![start.clone(), text.clone(), overloaded.clone()];
        late_error.extend(answer[1].iter().cloned());
        assert!(matches!(boot(late_error).await, Boot::Ready(..)));
        let early_error = vec![start, overloaded, text];
        assert!(matches!(boot(early_error).await, Boot::Failed { status: 529, .. }));
    }

    #[test]
    fn codex_zstd_url_and_rejection_guards() {
        assert!(is_official_codex_responses_url("https://chatgpt.com/backend-api/codex/responses"));
        assert!(is_official_codex_responses_url("https://CHATGPT.COM/backend-api/codex/responses"));
        for excluded in [
            "http://chatgpt.com/backend-api/codex/responses",
            "https://user@chatgpt.com/backend-api/codex/responses",
            "https://chatgpt.com:8443/backend-api/codex/responses",
            "https://chatgpt.com/backend-api/codex/responses/compact",
            "https://chatgpt.com/backend-api/codex/responses?foo=1",
            "https://api.openai.com/v1/responses",
            "https://custom.example/backend-api/codex/responses",
        ] {
            assert!(!is_official_codex_responses_url(excluded), "{excluded}");
        }
        assert!(compression_rejected(415, ""));
        assert!(compression_rejected(400, r#"{"error":{"message":"invalid Content-Encoding: zstd"}}"#));
        assert!(compression_rejected(400, r#"{"error":{"message":"failed to decompress request body"}}"#));
        assert!(!compression_rejected(
            400,
            r#"{"error":{"message":"Invalid tool name 'decompress_logs'","param":"tools[0].name"}}"#
        ));
        assert!(!compression_rejected(400, r#"{"error":{"message":"unknown parameter foo"}}"#));
        assert!(!compression_rejected(500, "zstd"));
    }

    async fn mock_codex_app(
        base: &str,
        oauth: bool,
        compression_enabled: bool,
        compression_origin: Option<&str>,
    ) -> Arc<App> {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_request_compression: compression_enabled,
            codex_api_key: vec![crate::config::KeyEntry {
                api_key: "loopback-only".into(),
                base_url: Some(base.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        if let Some(origin) = compression_origin {
            *app.codex_compression_test_origin.lock() = Some(origin.into());
        }
        if oauth {
            let acct = &app.pool.all()[0];
            *acct.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
                access_token: "loopback-only".into(),
                base_url: Some(base.into()),
                ..Default::default()
            });
            acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);
        }
        app
    }

    fn codex_sse_ok() -> axum::response::Response {
        let sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"m1\",\"output_index\":0,\"content_index\":0,\"delta\":\"ok\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        );
        axum::response::Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from(sse))
            .unwrap()
    }

    async fn drain_reply_status(reply: Reply) -> u16 {
        match reply {
            Reply::Stream { mut frames, .. } => {
                while frames.next().await.is_some() {}
                200
            }
            Reply::Json(_) | Reply::RawJson { .. } => 200,
            Reply::Error(status, _) => status,
        }
    }

    fn codex_call(body: Value) -> Call {
        Call {
            raw_body: None,
            format: Format::Responses,
            body,
            headers: HeaderMap::new(),
            stream: true,
            transport: "http",
            path_model: None,
            session: None,
            session_source: None,
            routing_selection: None,
            pinned_account: None,
        }
    }

    #[tokio::test]
    async fn a_full_account_queues_requests_and_answers_429_when_none_finish_in_time() {
        let router = axum::Router::new().route("/responses", axum::routing::post(|| async { codex_sse_ok() }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let app = mock_codex_app(&origin, false, false, None).await;
        let mut cfg = (*app.cfg()).clone();
        cfg.max_concurrent_per_account = 1;
        cfg.account_concurrency_wait_seconds = 1;
        app.set_config(cfg);
        let acct = app.pool.all()[0].clone();
        let body = json!({"model": "gpt-6.1-sol", "stream": true, "input": "hi"});

        // Every slot taken and none given back in time: a 429 that says when to come back.
        let held = acct.concurrency().try_acquire(1).unwrap();
        let started = std::time::Instant::now();
        match execute(app.clone(), codex_call(body.clone())).await {
            Reply::Error(status, body) => {
                assert_eq!(status, 429, "{body}");
                assert_eq!(retry_after_of(&body), Some(BUSY_RETRY_AFTER));
            }
            other => panic!("expected a 429, got {}", drain_reply_status(other).await),
        }
        assert!(started.elapsed() >= std::time::Duration::from_millis(900));
        assert!(acct.cooling_until("gpt-6.1-sol").is_none(), "its own limit is no failure of the account");
        assert_eq!(acct.concurrency().active(), 1);

        // A slot given back while the request waits lets it through.
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(held);
        });
        assert_eq!(drain_reply_status(execute(app.clone(), codex_call(body)).await).await, 200);
        release.await.unwrap();
        assert_eq!(acct.concurrency().active(), 0, "the slot is given back when the answer ends");
        server.abort();
    }

    /// A request waiting out a backoff before it tries the same account again holds no
    /// request slot meanwhile: others may use it.
    #[tokio::test]
    async fn a_backoff_wait_gives_the_request_slot_back() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let router = axum::Router::new().route(
            "/responses",
            axum::routing::post(move || {
                let seen = seen.clone();
                async move {
                    if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        axum::response::Response::builder()
                            .status(503)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(r#"{"error":{"message":"busy"}}"#))
                            .unwrap()
                    } else {
                        codex_sse_ok()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let app = mock_codex_app(&origin, false, false, None).await;
        let mut cfg = (*app.cfg()).clone();
        cfg.max_concurrent_per_account = 1;
        app.set_config(cfg);
        let acct = app.pool.all()[0].clone();
        let body = json!({"model": "gpt-6.1-sol", "stream": true, "input": "hi"});
        let request = tokio::spawn(execute(app.clone(), codex_call(body)));
        // The 503 is retried on the same account after a 1 s wait; the slot is free during it.
        let freed = tokio::time::timeout(std::time::Duration::from_millis(900), async {
            loop {
                if calls.load(std::sync::atomic::Ordering::SeqCst) == 1 && acct.concurrency().active() == 0 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(freed.is_ok(), "the slot was held through the backoff");
        assert_eq!(drain_reply_status(request.await.unwrap()).await, 200);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.abort();
    }

    /// A session's account with every slot taken: the request moves to an account with a
    /// free slot unless `never` keeps the session there, and a 429 never names the account.
    #[tokio::test]
    async fn a_full_session_account_moves_the_request_unless_never_keeps_it() {
        let served: Arc<parking_lot::Mutex<Vec<String>>> = Default::default();
        let record = served.clone();
        let router = axum::Router::new().route(
            "/responses",
            axum::routing::post(move |headers: HeaderMap| {
                let record = record.clone();
                async move {
                    let token = headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ");
                    record.lock().push(token.to_string());
                    codex_sse_ok()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        for never in [false, true] {
            let key = |key: &str, label: &str| crate::config::KeyEntry {
                api_key: key.into(),
                base_url: Some(origin.clone()),
                label: Some(label.into()),
                ..Default::default()
            };
            let cfg = Config {
                auth_dir: "/nonexistent".into(),
                codex_api_key: vec![key("key-a", "alice@example.com"), key("key-b", "bob@example.com")],
                max_concurrent_per_account: 1,
                account_concurrency_wait_seconds: 1,
                session_affinity_rebind_on: if never {
                    crate::config::RebindOn::Never
                } else {
                    crate::config::RebindOn::Quota
                },
                ..Default::default()
            };
            let app = App::new(cfg, "/nonexistent/config.yaml".into());
            let call = || Call {
                session: Some("task".into()),
                session_source: Some("session_id"),
                ..codex_call(json!({"model": "gpt-6.1-sol", "stream": true, "input": "hi"}))
            };
            assert_eq!(drain_reply_status(execute(app.clone(), call()).await).await, 200);
            let first = served.lock().last().cloned().unwrap();
            let label = if first == "key-a" { "alice@example.com" } else { "bob@example.com" };
            let bound = app.pool.all().into_iter().find(|a| a.label == label).unwrap();
            let held = bound.concurrency().try_acquire(1).unwrap();
            match execute(app.clone(), call()).await {
                Reply::Error(status, body) => {
                    assert!(never, "the request should have moved: {status} {body}");
                    assert_eq!(status, 429, "{body}");
                    let text = body.to_string();
                    assert!(!text.contains("@example.com"), "a client error never names the account: {text}");
                }
                other => {
                    assert!(!never, "never keeps the session on its account");
                    assert_eq!(drain_reply_status(other).await, 200);
                    assert_ne!(served.lock().last(), Some(&first), "it went to the account with a free slot");
                }
            }
            drop(held);
        }
        server.abort();
    }

    #[tokio::test]
    async fn codex_zstd_request_compression_round_trips_and_respects_exclusions_and_kill_switch() {
        type Recorded = Arc<parking_lot::Mutex<Vec<(Option<String>, bytes::Bytes)>>>;
        let seen: Recorded = Default::default();
        let seen_cb = seen.clone();
        let router = axum::Router::new().route(
            "/responses",
            axum::routing::post(move |headers: HeaderMap, body: bytes::Bytes| {
                let seen_cb = seen_cb.clone();
                async move {
                    let enc = headers.get("content-encoding").and_then(|v| v.to_str().ok()).map(String::from);
                    seen_cb.lock().push((enc, body));
                    codex_sse_ok()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        // 1. OAuth Codex compresses with zstd and decompresses byte-for-byte identically to plain JSON.
        let req_body = json!({
            "text": {"format": {"type": "text"}},
            "prompt_cache_options": {"retention": "24h"},
            "prompt_cache_key": "cache-k",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}],
            "model": "gpt-6.1-sol",
            "stream": true
        });
        let app_compressed = mock_codex_app(&origin, true, true, Some(&origin)).await;
        assert_eq!(drain_reply_status(execute(app_compressed.clone(), codex_call(req_body.clone())).await).await, 200);
        let (enc, wire_bytes) = seen.lock().pop().unwrap();
        assert_eq!(enc.as_deref(), Some("zstd"));
        let decoded = zstd::stream::decode_all(std::io::Cursor::new(wire_bytes.as_ref())).unwrap();

        // Compare byte-for-byte against the kill-switch uncompressed request (preserving field order).
        let app_plain = mock_codex_app(&origin, true, false, Some(&origin)).await;
        assert_eq!(drain_reply_status(execute(app_plain, codex_call(req_body.clone())).await).await, 200);
        let (plain_enc, plain_bytes) = seen.lock().pop().unwrap();
        assert_eq!(plain_enc, None);
        assert_eq!(decoded, plain_bytes.as_ref(), "zstd payload must match uncompressed JSON byte for byte");

        // 2. API-key Codex route is never compressed.
        let app_api_key = mock_codex_app(&origin, false, true, Some(&origin)).await;
        assert_eq!(drain_reply_status(execute(app_api_key, codex_call(req_body.clone())).await).await, 200);
        assert_eq!(seen.lock().pop().unwrap().0, None);

        // 3. OAuth Codex with non-official base URL is never compressed.
        let app_custom_base = mock_codex_app(&origin, true, true, Some("http://127.0.0.1:1")).await;
        assert_eq!(drain_reply_status(execute(app_custom_base, codex_call(req_body)).await).await, 200);
        assert_eq!(seen.lock().pop().unwrap().0, None);

        // 4. An 8 MiB payload round-trips cleanly via spawn_blocking.
        let big_text = "x".repeat(8 * 1024 * 1024);
        let big_body = json!({
            "model": "gpt-6.1-sol",
            "stream": true,
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": big_text}]}]
        });
        assert_eq!(drain_reply_status(execute(app_compressed, codex_call(big_body)).await).await, 200);
        let (big_enc, big_wire) = seen.lock().pop().unwrap();
        assert_eq!(big_enc.as_deref(), Some("zstd"));
        assert!(big_wire.len() < 128 * 1024, "8 MiB repetitive JSON should compress well, got {} B", big_wire.len());
        let big_decoded: Value =
            serde_json::from_slice(&zstd::stream::decode_all(std::io::Cursor::new(big_wire.as_ref())).unwrap())
                .unwrap();
        assert_eq!(big_decoded["input"][0]["content"][0]["text"].as_str().map(str::len), Some(8 * 1024 * 1024));

        server.abort();
    }

    #[tokio::test]
    async fn codex_zstd_fallback_and_retry_caching() {
        let mode = Arc::new(parking_lot::Mutex::new("415"));
        let requests: Arc<parking_lot::Mutex<Vec<Option<String>>>> = Default::default();
        let watched_app: Arc<parking_lot::Mutex<Option<Arc<App>>>> = Default::default();
        let error_seen_before_retry: Arc<parking_lot::Mutex<Option<Option<String>>>> = Default::default();
        let mode_cb = mode.clone();
        let reqs_cb = requests.clone();
        let watched_cb = watched_app.clone();
        let err_cb = error_seen_before_retry.clone();
        let router = axum::Router::new().route(
            "/responses",
            axum::routing::post(move |headers: HeaderMap, _body: bytes::Bytes| {
                let mode_cb = mode_cb.clone();
                let reqs_cb = reqs_cb.clone();
                let watched_cb = watched_cb.clone();
                let err_cb = err_cb.clone();
                async move {
                    let enc = headers.get("content-encoding").and_then(|v| v.to_str().ok()).map(String::from);
                    let attempt = {
                        let mut list = reqs_cb.lock();
                        list.push(enc.clone());
                        list.len()
                    };
                    if attempt == 2
                        && let Some(app) = watched_cb.lock().clone()
                    {
                        let current = app.pool.all()[0].state.lock().last_error(Utc::now()).map(String::from);
                        *err_cb.lock() = Some(current);
                    }
                    match *mode_cb.lock() {
                        "415" if enc.is_some() => axum::response::Response::builder()
                            .status(415)
                            .body(axum::body::Body::from(r#"{"error":{"message":"unsupported media type"}}"#))
                            .unwrap(),
                        "400-enc" if enc.is_some() => axum::response::Response::builder()
                            .status(400)
                            .body(axum::body::Body::from(r#"{"error":{"message":"invalid Content-Encoding: zstd"}}"#))
                            .unwrap(),
                        "400-both-decompress" => axum::response::Response::builder()
                            .status(400)
                            .body(axum::body::Body::from(r#"{"error":{"message":"tool decompress failed"}}"#))
                            .unwrap(),
                        "400-then-504" if enc.is_some() => axum::response::Response::builder()
                            .status(400)
                            .body(axum::body::Body::from(r#"{"error":{"message":"invalid Content-Encoding: zstd"}}"#))
                            .unwrap(),
                        "400-then-504" => axum::response::Response::builder()
                            .status(504)
                            .body(axum::body::Body::from(r#"{"error":{"message":"gateway timeout"}}"#))
                            .unwrap(),
                        "400-param" => axum::response::Response::builder()
                            .status(400)
                            .body(axum::body::Body::from(
                                r#"{"error":{"message":"Invalid tool name 'decompress_logs'","param":"tools[0].name"}}"#,
                            ))
                            .unwrap(),
                        "400-plain" => axum::response::Response::builder()
                            .status(400)
                            .body(axum::body::Body::from(r#"{"error":{"message":"unknown parameter foo"}}"#))
                            .unwrap(),
                        "503-once" if attempt == 1 => axum::response::Response::builder()
                            .status(503)
                            .body(axum::body::Body::from(r#"{"error":{"message":"temporarily unavailable"}}"#))
                            .unwrap(),
                        _ => codex_sse_ok(),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let sample = || json!({ "model": "gpt-6.1-sol", "stream": true, "input": "hi" });

        // A. HTTP 415 falls back once uncompressed without recording an account error, and disables compression.
        let app_415 = mock_codex_app(&origin, true, true, Some(&origin)).await;
        *watched_app.lock() = Some(app_415.clone());
        assert_eq!(drain_reply_status(execute(app_415.clone(), codex_call(sample())).await).await, 200);
        assert_eq!(*requests.lock(), vec![Some("zstd".into()), None]);
        assert_eq!(*error_seen_before_retry.lock(), Some(None), "415 fallback must not record an account error");
        assert!(app_415.codex_compression_disabled.load(std::sync::atomic::Ordering::Relaxed));
        // Next request on the same App goes uncompressed right away.
        requests.lock().clear();
        assert_eq!(drain_reply_status(execute(app_415.clone(), codex_call(sample())).await).await, 200);
        assert_eq!(*requests.lock(), vec![None]);
        // Toggling codex-request-compression off and back on via config reload clears the latch.
        let mut reloaded = (*app_415.cfg()).clone();
        reloaded.codex_request_compression = false;
        app_415.set_config(reloaded.clone());
        reloaded.codex_request_compression = true;
        app_415.set_config(reloaded);
        assert!(!app_415.codex_compression_disabled.load(std::sync::atomic::Ordering::Relaxed));
        *watched_app.lock() = None;

        // B. Encoding-mentioning 400 also falls back cleanly and disables compression once confirmed.
        *mode.lock() = "400-enc";
        requests.lock().clear();
        let app_400_enc = mock_codex_app(&origin, true, true, Some(&origin)).await;
        assert_eq!(drain_reply_status(execute(app_400_enc.clone(), codex_call(sample())).await).await, 200);
        assert_eq!(*requests.lock(), vec![Some("zstd".into()), None]);
        assert!(app_400_enc.codex_compression_disabled.load(std::sync::atomic::Ordering::Relaxed));

        // C. A 400 echoing a JSON param name is never retried and never disables compression.
        *mode.lock() = "400-param";
        requests.lock().clear();
        let app_400_param = mock_codex_app(&origin, true, true, Some(&origin)).await;
        assert_eq!(drain_reply_status(execute(app_400_param.clone(), codex_call(sample())).await).await, 400);
        assert_eq!(*requests.lock(), vec![Some("zstd".into())]);
        assert!(!app_400_param.codex_compression_disabled.load(std::sync::atomic::Ordering::Relaxed));

        // D. A false-positive 400 that repeats uncompressed must NOT disable compression for the process.
        *mode.lock() = "400-both-decompress";
        requests.lock().clear();
        let app_400_both = mock_codex_app(&origin, true, true, Some(&origin)).await;
        assert_eq!(drain_reply_status(execute(app_400_both.clone(), codex_call(sample())).await).await, 400);
        assert_eq!(*requests.lock(), vec![Some("zstd".into()), None]);
        assert!(!app_400_both.codex_compression_disabled.load(std::sync::atomic::Ordering::Relaxed));

        // D2. A 400 followed by a transient 5xx on the uncompressed retry must NOT disable compression.
        *mode.lock() = "400-then-504";
        requests.lock().clear();
        let app_400_5xx = mock_codex_app(&origin, true, true, Some(&origin)).await;
        assert_eq!(drain_reply_status(execute(app_400_5xx.clone(), codex_call(sample())).await).await, 504);
        assert_eq!(*requests.lock(), vec![Some("zstd".into()), None]);
        assert!(!app_400_5xx.codex_compression_disabled.load(std::sync::atomic::Ordering::Relaxed));

        // E. Ordinary 400 is never retried and never disables compression.
        *mode.lock() = "400-plain";
        requests.lock().clear();
        let app_400 = mock_codex_app(&origin, true, true, Some(&origin)).await;
        assert_eq!(drain_reply_status(execute(app_400.clone(), codex_call(sample())).await).await, 400);
        assert_eq!(*requests.lock(), vec![Some("zstd".into())]);
        assert!(!app_400.codex_compression_disabled.load(std::sync::atomic::Ordering::Relaxed));

        // F. Same-account retry (503) reuses cached compressed WireRequest without compressing twice.
        *mode.lock() = "503-once";
        requests.lock().clear();
        let app_retry = mock_codex_app(&origin, true, true, Some(&origin)).await;
        assert_eq!(drain_reply_status(execute(app_retry.clone(), codex_call(sample())).await).await, 200);
        assert_eq!(*requests.lock(), vec![Some("zstd".into()), Some("zstd".into())]);
        assert_eq!(app_retry.codex_compression_calls.load(std::sync::atomic::Ordering::Relaxed), 1);

        server.abort();
    }

    #[test]
    fn stream_error_frame_uses_string_code_for_responses() {
        let frame = stream_error_frame(Format::Responses, 502, "upstream failed");
        assert_eq!(frame.event.as_deref(), Some("error"));
        let parsed: Value = serde_json::from_str(frame.data_str()).unwrap();
        assert_eq!(parsed["type"], "error");
        assert_eq!(parsed["status"], 502);
        assert_eq!(parsed["error"]["code"], "server_error");
        assert_eq!(parsed["error"]["message"], "upstream failed");
    }

    #[tokio::test]
    async fn empty_incomplete_response_fails_over_in_bootstrap_and_errors_in_passthrough_and_collect() {
        let empty_incomplete = json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_empty",
                "status": "incomplete",
                "output": [],
                "usage": { "input_tokens": 5, "output_tokens": 0 }
            }
        });
        let created = json!({
            "type": "response.created",
            "response": { "id": "resp_empty", "status": "in_progress" }
        });

        // 1. bootstrap turns empty response.incomplete into Boot::Failed(502) for Codex OAuth,
        // while content_filter and non-Codex Responses providers stay Ready.
        let limits = crate::stream_limits::Limits::default();
        let mut first_error = None;
        let failed = bootstrap(
            body(
                &[vec![("response.created", created.clone()), ("response.incomplete", empty_incomplete.clone())]],
                true,
            ),
            Format::Responses,
            None,
            &limits,
            "gpt-6.1-sol",
            &mut first_error,
            true,
        )
        .await;
        assert!(matches!(failed, Boot::Failed { status: 502, .. }));

        let mut first_error = None;
        let non_codex_ready = bootstrap(
            body(
                &[vec![("response.created", created.clone()), ("response.incomplete", empty_incomplete.clone())]],
                true,
            ),
            Format::Responses,
            None,
            &limits,
            "grok-4",
            &mut first_error,
            false,
        )
        .await;
        assert!(matches!(non_codex_ready, Boot::Ready(..)));

        let filtered = json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_filter",
                "status": "incomplete",
                "incomplete_details": { "reason": "content_filter" },
                "output": [],
                "usage": { "input_tokens": 5, "output_tokens": 0 }
            }
        });
        let mut first_error = None;
        let ready = bootstrap(
            body(&[vec![("response.created", created.clone()), ("response.incomplete", filtered)]], true),
            Format::Responses,
            None,
            &limits,
            "gpt-6.1-sol",
            &mut first_error,
            true,
        )
        .await;
        assert!(matches!(ready, Boot::Ready(..)));

        // 2. PassthroughStream converts empty response.incomplete into a Responses error frame for Codex OAuth,
        // and leaves non-Codex/API-key Responses providers untouched.
        let codex_oauth_tracker = || {
            let (app, mut tr) = tracker(Format::Responses);
            let acct = app.pool.all()[0].clone();
            *acct.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
                access_token: "loopback-only".into(),
                ..Default::default()
            });
            tr.acct = Some(acct);
            (app, tr)
        };
        let (app, tr) = codex_oauth_tracker();
        let frames: Vec<Frame> = passthrough_stream(
            body(
                &[vec![("response.created", created.clone()), ("response.incomplete", empty_incomplete.clone())]],
                true,
            ),
            Format::Responses,
            tr,
            false,
            16 << 20,
            false,
        )
        .collect()
        .await;
        let last: Value = serde_json::from_str(frames.last().unwrap().data_str()).unwrap();
        assert_eq!(last["type"], "error");
        assert_eq!(last["status"], 502);
        assert_eq!(last["error"]["code"], "server_error");
        assert_eq!(app.stats.recent.lock()[0].status, 502);

        let (app_other, tr_other) = tracker(Format::Responses);
        let frames_other: Vec<Frame> = passthrough_stream(
            body(
                &[vec![("response.created", created.clone()), ("response.incomplete", empty_incomplete.clone())]],
                true,
            ),
            Format::Responses,
            tr_other,
            false,
            16 << 20,
            false,
        )
        .collect()
        .await;
        let last_other: Value = serde_json::from_str(frames_other.last().unwrap().data_str()).unwrap();
        assert_eq!(last_other["type"], "response.incomplete");
        assert_eq!(app_other.stats.recent.lock()[0].status, 200);

        // 3. collect_passthrough returns Reply::Error(502, ...) for Codex OAuth and Reply::Json otherwise.
        let (_app, tr) = codex_oauth_tracker();
        let collected = collect_passthrough(
            body(
                &[vec![("response.created", created.clone()), ("response.incomplete", empty_incomplete.clone())]],
                true,
            ),
            Format::Responses,
            tr,
            Format::Responses,
            16 << 20,
        )
        .await;
        assert!(matches!(collected, Reply::Error(502, _)));

        let (_app, tr) = tracker(Format::Responses);
        let collected_other = collect_passthrough(
            body(&[vec![("response.created", created), ("response.incomplete", empty_incomplete.clone())]], true),
            Format::Responses,
            tr,
            Format::Responses,
            16 << 20,
        )
        .await;
        assert!(matches!(collected_other, Reply::Json(_)));

        // 4. native_json_metadata and checked_full_events reject empty incomplete only when enabled.
        let raw_json = bytes::Bytes::from(empty_incomplete["response"].to_string());
        assert!(native_json_metadata(Format::Responses, &raw_json, true).is_none());
        assert!(native_json_metadata(Format::Responses, &raw_json, false).is_some());
        let events = checked_full_events(Format::Responses, &empty_incomplete["response"], true);
        assert!(events.iter().any(|e| matches!(e, Event::Error { status: 502, .. })));
        let events_other = checked_full_events(Format::Responses, &empty_incomplete["response"], false);
        assert!(events_other.iter().any(|e| matches!(e, Event::Finish(crate::ir::Finish::Stop))));
    }

    type ClaudeAnswer = (u16, Vec<(&'static str, String)>, String);
    type ClaudeSeen = Arc<parking_lot::Mutex<Vec<(String, Option<String>, Value)>>>;

    fn claude_message() -> String {
        json!({"id":"msg_1","type":"message","role":"assistant","model":"claude-opus-5-5",
            "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","stop_sequence":null,
            "usage":{"input_tokens":1,"output_tokens":1}})
        .to_string()
    }

    /// A local Anthropic: what each request carried (key, content-encoding, body), and an
    /// answer from `answer`.
    async fn claude_mock(
        answer: impl Fn(&str, Option<&str>, &Value) -> ClaudeAnswer + Send + Sync + 'static,
    ) -> (String, ClaudeSeen, tokio::task::JoinHandle<()>) {
        let seen: ClaudeSeen = Default::default();
        let answer = Arc::new(answer);
        let record = seen.clone();
        let router = axum::Router::new().route(
            "/v1/messages",
            axum::routing::post(move |headers: HeaderMap, body: bytes::Bytes| {
                let (answer, record) = (answer.clone(), record.clone());
                async move {
                    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(String::from);
                    let key = header("x-api-key")
                        .or_else(|| header("authorization").map(|v| v.trim_start_matches("Bearer ").to_string()))
                        .unwrap_or_default();
                    let encoding = header("content-encoding");
                    let plain = if encoding.as_deref() == Some("gzip") {
                        use std::io::Read;
                        let mut out = Vec::new();
                        flate2::read::GzDecoder::new(body.as_ref()).read_to_end(&mut out).unwrap();
                        out
                    } else {
                        body.to_vec()
                    };
                    let parsed: Value = serde_json::from_slice(&plain).unwrap_or_default();
                    let (status, extra, text) = answer(&key, encoding.as_deref(), &parsed);
                    record.lock().push((key, encoding, parsed));
                    let mut response =
                        axum::response::Response::builder().status(status).header("content-type", "application/json");
                    for (name, value) in extra {
                        response = response.header(name, value);
                    }
                    response.body(axum::body::Body::from(text)).unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (origin, seen, server)
    }

    /// Claude accounts with these keys on `base`; with `oauth`, as subscriptions whose
    /// access tokens are the keys.
    fn mock_claude_app(base: &str, keys: &[&str], oauth: bool, edit: impl FnOnce(&mut Config)) -> Arc<App> {
        let mut cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: keys
                .iter()
                .map(|key| crate::config::KeyEntry {
                    api_key: key.to_string(),
                    base_url: Some(base.into()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        edit(&mut cfg);
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        if oauth {
            for acct in app.pool.all() {
                let (key, ..) = upstream::creds(&acct);
                *acct.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
                    access_token: key,
                    base_url: Some(base.into()),
                    ..Default::default()
                });
                acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);
            }
        }
        app
    }

    fn claude_call(body: Value) -> Call {
        Call { format: Format::Claude, stream: false, ..codex_call(body) }
    }

    fn by_key(app: &App, key: &str) -> Arc<Account> {
        app.pool.all().into_iter().find(|acct| upstream::creds(acct).0 == key).unwrap()
    }

    fn reply_status(reply: &Reply) -> u16 {
        match reply {
            Reply::Error(status, _) => *status,
            _ => 200,
        }
    }

    #[tokio::test]
    async fn unavailable_counts_follow_the_route_and_ignore_unrelated_accounts() {
        let app = mock_claude_app("http://127.0.0.1:9", &["spent", "slow", "off", "limited", "excluded"], true, |_| {});
        let model = "claude-sonnet-5-5";
        let soon = Utc::now() + Duration::seconds(30);
        let late = soon + Duration::minutes(10);
        by_key(&app, "spent").exhaust(model, late, "quota");
        by_key(&app, "slow").stall(model, soon, "stalled");
        by_key(&app, "off").state.lock().disabled = true;
        by_key(&app, "limited").rate_limit(model, late, "rate limit");
        let mut scope = LimitScope { exclude: vec![by_key(&app, "excluded").id.clone()], ..Default::default() };
        let report = blocked_accounts(&app, model, &scope, &[]).unwrap();
        assert_eq!(report.provider, Some("claude"));
        assert_eq!(json!(report.counts), json!({"quota":1, "stalled":1, "disabled":1, "rate_limit":1}));
        assert_eq!(report.earliest_retry, Some(soon));
        let other = by_key(&app, "excluded");
        scope.exclude.clear();
        let mut attempt = RoutingAttempt::new(&other, model);
        attempt.failure = Some("upstream_overloaded");
        let report = blocked_accounts(&app, model, &scope, &[attempt]).unwrap();
        assert_eq!(report.counts.get("overloaded"), Some(&1));
        assert!(other.cooling_until(model).is_none());
        scope.pinned = Some(by_key(&app, "spent").id.clone());
        let pinned = blocked_accounts(&app, model, &scope, &[]).unwrap();
        assert_eq!(json!(pinned.counts), json!({"quota":1}));
        assert_eq!(pinned.earliest_retry, Some(late));
        assert!(blocked_accounts(&app, "gpt-6.1-sol", &scope, &[]).is_none());
    }

    #[tokio::test]
    async fn dry_pool_keeps_a_stall_distinct_from_a_longer_named_subscription_reset() {
        let app = mock_claude_app("http://127.0.0.1:9", &["spent", "slow"], true, |_| {});
        let model = "claude-opus-5-5";
        let capped = Utc::now() + Duration::minutes(5);
        let soon = capped + Duration::minutes(5);
        let reset = capped + Duration::days(2);
        let spent = by_key(&app, "spent");
        spent.exhaust(model, capped, "spent");
        spent.name_limit(model, capped, "seven_day", reset);
        let slow = by_key(&app, "slow");
        slow.stall(model, soon, "stalled");
        let reason = || dry_pool(&app, model, &LimitScope::default());
        assert!(matches!(reason(), Some(Dry::Stalled(t)) if t == soon));
        slow.cool(None, soon + Duration::minutes(10), "forbidden");
        assert!(matches!(reason(), Some(Dry::Other)));
        slow.state.lock().disabled = true;
        assert!(matches!(reason(), Some(Dry::Limit(t, Some("seven_day"))) if t == reset));
        // A banked reset probes for quota after 30s. It cannot end a 403.
        slow.state.lock().disabled = false;
        slow.state.lock().quota_refreshing = true;
        spent.state.lock().end_pause();
        spent.rate_limit(model, capped, "slow down");
        assert!(matches!(reason(), Some(Dry::Limit(t, None)) if t == capped));
    }

    #[tokio::test]
    async fn unavailable_counts_name_quota_windows_and_sign_in_holds_without_guessing_a_reset() {
        let app = mock_claude_app("http://127.0.0.1:9", &["hour", "week", "restricted", "busy"], true, |cfg| {
            cfg.max_concurrent_per_account = 1;
        });
        let model = "claude-opus-5-5";
        let first = Utc::now() + Duration::hours(2);
        for (key, name, until) in [("hour", "5h", first), ("week", "week", first + Duration::days(1))] {
            by_key(&app, key).state.lock().set_quota(
                vec![crate::quota::Window { name: name.into(), used: 100.0, resets_at: Some(until), model: None }],
                None,
            );
        }
        let restricted = by_key(&app, "restricted");
        restricted.state.lock().refresh_hold =
            Some(crate::accounts::RefreshHold::new_account_on_hold("", "restricted", "sign in".into()));
        let _slot = by_key(&app, "busy").concurrency().try_acquire(1).unwrap();
        let mut scope = LimitScope::default();
        let report = blocked_accounts(&app, model, &scope, &[]).unwrap();
        assert_eq!(json!(report.counts), json!({"five_hour":1, "seven_day":1, "sign_in":1, "busy":1}));
        assert_eq!(report.earliest_retry, Some(first));
        let hour = by_key(&app, "hour");
        hour.state.lock().quota_refreshing = true;
        let checking = blocked_accounts(&app, model, &scope, &[]).unwrap();
        assert_eq!(checking.counts["checking_quota"], 1);
        assert_eq!(checking.earliest_retry, Some(first + Duration::days(1)));
        hour.state.lock().quota_refreshing = false;
        hour.state.lock().set_quota(
            vec![crate::quota::Window { name: "5h".into(), used: 100.0, resets_at: None, model: None }],
            None,
        );
        assert_eq!(blocked_accounts(&app, model, &scope, &[]).unwrap().earliest_retry, Some(first + Duration::days(1)));
        scope.pinned = Some(hour.id.clone());
        assert_eq!(blocked_accounts(&app, model, &scope, &[]).unwrap().earliest_retry, None);
        scope.pinned = Some(restricted.id.clone());
        assert_eq!(blocked_accounts(&app, model, &scope, &[]).unwrap().earliest_retry, None);
    }

    #[tokio::test]
    async fn a_fast_mode_429_on_a_subscription_answers_without_pausing_or_moving_on() {
        let windows = Arc::new(parking_lot::Mutex::new("allowed"));
        let five_hour = windows.clone();
        let (origin, seen, server) = claude_mock(move |_, _, body| {
            assert_eq!(body["speed"], "fast");
            let retry = if *five_hour.lock() == "allowed" { "7" } else { "600" };
            (
                429,
                vec![
                    ("retry-after", retry.into()),
                    ("anthropic-ratelimit-unified-5h-status", five_hour.lock().to_string()),
                    ("anthropic-ratelimit-unified-7d-status", "allowed".into()),
                ],
                json!({"type":"error","error":{"type":"rate_limit_error","message":"Fast mode credits exhausted"}})
                    .to_string(),
            )
        })
        .await;
        let app = mock_claude_app(&origin, &["a", "b"], true, |cfg| cfg.claude_subscription_fast_mode = true);
        let fast = json!({"model":"claude-opus-5-5","max_tokens":16,"speed":"fast",
            "messages":[{"role":"user","content":"q"}]});
        let reply = execute(app.clone(), claude_call(fast.clone())).await;
        let Reply::Error(429, body) = reply else { panic!("expected Anthropic's 429, got {}", reply_status(&reply)) };
        assert_eq!(body["error"]["message"], "Fast mode credits exhausted");
        assert_eq!(retry_after_of(&body), Some(7));
        assert_eq!(seen.lock().len(), 1, "no other account, no same-account retry");
        for acct in app.pool.all() {
            assert!(acct.cooling_until("claude-opus-5-5").is_none(), "no pause");
            assert!(acct.exhausted_until("claude-opus-5-5").is_none());
            assert_eq!(acct.state.lock().counters.failures, 0);
            assert!(acct.state.lock().last_error(Utc::now()).is_none(), "no account error");
        }

        // A spent five-hour window is the account's, as before: paused, and the next tried.
        *windows.lock() = "rejected";
        seen.lock().clear();
        let reply = execute(app.clone(), claude_call(fast)).await;
        assert_eq!(reply_status(&reply), 429);
        assert_eq!(seen.lock().len(), 2);
        assert!(app.pool.all().iter().all(|acct| acct.cooling_until("claude-opus-5-5").is_some()));
        server.abort();
    }

    #[tokio::test]
    async fn a_fable_weekly_429_pauses_only_the_model_and_a_per_minute_429_names_no_window() {
        let now = Utc::now().timestamp();
        let (origin, _seen, server) = claude_mock(move |_, _, body| {
            if body["model"] == "claude-fable-5-2" {
                (
                    429,
                    vec![
                        ("anthropic-ratelimit-unified-status", "rejected".into()),
                        ("anthropic-ratelimit-unified-representative-claim", "seven_day_overage_included".into()),
                        ("anthropic-ratelimit-unified-7d_oi-status", "rejected".into()),
                        ("anthropic-ratelimit-unified-7d_oi-reset", (now + 3 * 86_400).to_string()),
                        ("anthropic-ratelimit-unified-5h-status", "allowed".into()),
                        ("anthropic-ratelimit-unified-7d-status", "allowed".into()),
                        ("anthropic-ratelimit-unified-reset", (now + 3 * 86_400).to_string()),
                    ],
                    json!({"type":"error","error":{"type":"rate_limit_error","message":"Fable weekly limit"}}).to_string(),
                )
            } else {
                (
                    429,
                    vec![
                        ("retry-after", "45".into()),
                        ("anthropic-ratelimit-unified-status", "rejected".into()),
                        ("anthropic-ratelimit-unified-representative-claim", "five_hour".into()),
                        ("anthropic-ratelimit-unified-5h-status", "allowed".into()),
                        ("anthropic-ratelimit-unified-reset", (now + 3 * 3600).to_string()),
                    ],
                    json!({"type":"error","error":{"type":"rate_limit_error",
                        "message":"This request would exceed the input tokens per minute rate limit. Please try again later."}})
                    .to_string(),
                )
            }
        })
        .await;
        let app = mock_claude_app(&origin, &["a"], true, |_| {});
        let acct = app.pool.all()[0].clone();
        let ask = |model: &str| {
            claude_call(json!({"model": model,"max_tokens":16,"messages":[{"role":"user","content":"q"}]}))
        };

        assert_eq!(reply_status(&execute(app.clone(), ask("claude-fable-5-2")).await), 429);
        let until = acct.exhausted_until("claude-fable-5-2").expect("Fable sits out");
        assert!((until.timestamp() - (now + 3 * 86_400)).abs() <= 2, "until the Fable limit resets");
        assert_eq!(
            acct.spent_limit("claude-fable-5-2", until).map(|(claim, _)| claim),
            Some("seven_day_overage_included")
        );
        assert!(acct.cooling_until("claude-opus-5-5").is_none(), "other models still serve");

        assert_eq!(reply_status(&execute(app.clone(), ask("claude-opus-5-5")).await), 429);
        let paused = acct.cooling_until("claude-opus-5-5").expect("paused for the minute");
        assert!(paused <= Utc::now() + Duration::seconds(46), "the Retry-After, not the window's reset: {paused}");
        assert!(acct.spent_limit("claude-opus-5-5", paused).is_none(), "no five-hour limit is named");
        server.abort();
    }

    #[test]
    fn claude_limit_headers_are_read_as_anthropic_means_them() {
        let now = Utc::now().timestamp();
        let headers = |pairs: &[(&'static str, &str)]| -> reqwest::header::HeaderMap {
            pairs
                .iter()
                .map(|(name, value)| (reqwest::header::HeaderName::from_static(name), value.parse().unwrap()))
                .collect()
        };
        let per_minute = r#"{"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed the requests per minute rate limit. Please try again later."}}"#;
        // Per-minute limits: a short Retry-After while neither window refused.
        let short = headers(&[("retry-after", "30")]);
        let until = claude_per_minute_until(Provider::Claude, &short, "{}").unwrap();
        assert!(until <= Utc::now() + Duration::seconds(30) && until > Utc::now() + Duration::seconds(25));
        assert!(claude_per_minute_until(Provider::Codex, &short, per_minute).is_none());
        assert!(claude_per_minute_until(Provider::Claude, &headers(&[("retry-after", "600")]), per_minute).is_none());
        assert!(claude_per_minute_until(Provider::Claude, &headers(&[]), per_minute).is_none());
        let spent = headers(&[("retry-after", "30"), ("anthropic-ratelimit-unified-5h-status", "rejected")]);
        assert!(claude_per_minute_until(Provider::Claude, &spent, per_minute).is_none());
        let named = [
            ("retry-after", "30"),
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-representative-claim", "seven_day"),
        ];
        assert!(claude_per_minute_until(Provider::Claude, &headers(&named), "{}").is_none());
        assert!(claude_per_minute_until(Provider::Claude, &headers(&named), per_minute).is_some(), "the body says so");

        // A unified reset equal to the overage reset is the billing boundary, whatever the claim.
        let month = (now + 20 * 86_400).to_string();
        let boundary = headers(&[
            ("anthropic-ratelimit-unified-reset", month.as_str()),
            ("anthropic-ratelimit-unified-overage-reset", month.as_str()),
            ("anthropic-ratelimit-unified-representative-claim", "five_hour"),
            ("anthropic-ratelimit-unified-status", "rejected"),
        ]);
        assert_eq!(reset_after(&boundary, ""), None);
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "k".into(), ..Default::default() }],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let acct = app.pool.all()[0].clone();
        *acct.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
            access_token: "t".into(),
            ..Default::default()
        });
        assert!(claimed_limit(&acct, &boundary).is_none());
        let in_two_hours = (now + 7200).to_string();
        let distinct = headers(&[
            ("anthropic-ratelimit-unified-reset", in_two_hours.as_str()),
            ("anthropic-ratelimit-unified-overage-reset", month.as_str()),
        ]);
        assert_eq!(reset_after(&distinct, "").map(|t| t.timestamp()), Some(now + 7200));

        // Fable's weekly limit alone, by its status or by the claim, while the windows allow.
        let oi_reset = (now + 86_400).to_string();
        let fable = [
            ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
            ("anthropic-ratelimit-unified-7d_oi-reset", oi_reset.as_str()),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-status", "allowed_warning"),
        ];
        assert_eq!(claude_fable_weekly_until(&acct, &headers(&fable)).map(|t| t.timestamp()), Some(now + 86_400));
        let by_claim = headers(&[
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-representative-claim", "seven_day_overage_included"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-reset", in_two_hours.as_str()),
        ]);
        assert_eq!(claude_fable_weekly_until(&acct, &by_claim).map(|t| t.timestamp()), Some(now + 7200));
        let mut weekly_spent = fable.to_vec();
        weekly_spent[3] = ("anthropic-ratelimit-unified-7d-status", "rejected");
        assert!(
            claude_fable_weekly_until(&acct, &headers(&weekly_spent)).is_none(),
            "the weekly window is the account's"
        );
        assert!(
            claude_fable_weekly_until(&acct, &headers(&fable[..2])).is_none(),
            "the windows must be known to allow"
        );

        // Fast mode on a subscription: request-scoped unless a window refused.
        let mut fast = Config::default();
        assert!(!claude_fast_refusal(&acct, "opus", &fast, true, 429, &headers(&[])), "only with the setting on");
        fast.claude_subscription_fast_mode = true;
        assert!(claude_fast_refusal(
            &acct,
            "opus",
            &fast,
            true,
            429,
            &headers(&[("anthropic-ratelimit-unified-5h-status", "allowed")])
        ));
        assert!(!claude_fast_refusal(&acct, "opus", &fast, false, 429, &headers(&[])), "only fast requests");
        assert!(!claude_fast_refusal(&acct, "opus", &fast, true, 529, &headers(&[])));
        assert!(!claude_fast_refusal(&acct, "opus", &fast, true, 429, &spent));
        assert!(!claude_fast_refusal(&acct, "opus", &fast, true, 429, &headers(&fable)));
        for claim in ["five_hour", "seven_day", "seven_day_overage_included", "7d_oi"] {
            let h = headers(&[
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-representative-claim", claim),
            ]);
            assert!(!claude_fast_refusal(&acct, "opus", &fast, true, 429, &h), "{claim}");
            let allowed = headers(&[
                ("anthropic-ratelimit-unified-status", "allowed"),
                ("anthropic-ratelimit-unified-7d_oi-status", "allowed"),
                ("anthropic-ratelimit-unified-representative-claim", claim),
            ]);
            assert!(
                claude_fast_refusal(&acct, "opus", &fast, true, 429, &allowed),
                "allowed {claim} must not turn a fast-mode 429 into quota exhaustion"
            );
        }
        acct.exhaust("opus", Utc::now() + Duration::minutes(10), "spent");
        assert!(!claude_fast_refusal(&acct, "opus", &fast, true, 429, &headers(&[])));
    }

    #[test]
    fn claude_gzip_goes_only_to_anthropic_and_stops_where_refused() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_request_compression: true,
            claude_api_key: vec![
                crate::config::KeyEntry { api_key: "a".into(), ..Default::default() },
                crate::config::KeyEntry { api_key: "b".into(), ..Default::default() },
                crate::config::KeyEntry {
                    api_key: "gateway".into(),
                    base_url: Some("https://gateway.example".into()),
                    ..Default::default()
                },
            ],
            kimi_api_key: vec![crate::config::KeyEntry { api_key: "kimi".into(), ..Default::default() }],
            ..Default::default()
        };
        let app = App::new(cfg.clone(), "/nonexistent/config.yaml".into());
        let (a, b) = (by_key(&app, "a"), by_key(&app, "b"));
        let kimi = app.pool.all().into_iter().find(|acct| acct.provider == Provider::Kimi).unwrap();
        let official = "https://api.anthropic.com/v1/messages?beta=true";
        let go = |acct: &Account, url: &str, len: usize| {
            should_compress_claude_request(&app, &cfg, acct, url, &[], len, false)
        };
        assert!(go(&a, official, 4096));
        assert!(go(&a, "https://api.anthropic.com/v1/messages", 100_000));
        assert!(!go(&a, official, 4095), "small bodies stay plain");
        assert!(!go(&a, "https://gateway.example/v1/messages", 100_000), "custom base URLs never");
        assert!(!go(&a, "https://api.anthropic.com:8443/v1/messages", 100_000));
        assert!(!go(&a, "http://api.anthropic.com/v1/messages", 100_000));
        assert!(!go(&a, "https://api.anthropic.com/v1/messages/count_tokens", 100_000));
        assert!(!go(&kimi, official, 100_000), "Kimi never");
        assert!(
            !should_compress_claude_request(&app, &cfg, &a, official, &[], 100_000, true),
            "not on the plain retry"
        );
        let encoded = [("content-encoding".to_string(), "br".to_string())];
        assert!(!should_compress_claude_request(&app, &cfg, &a, official, &encoded, 100_000, false));
        let off = Config { claude_request_compression: false, ..cfg.clone() };
        assert!(!should_compress_claude_request(&app, &off, &a, official, &[], 100_000, false), "off by default");
        // A refusal stops it for that account and origin only.
        latch_compression_off(&app, &a, official);
        assert!(!go(&a, official, 100_000));
        assert!(go(&b, official, 100_000));
        assert!(!app.codex_compression_disabled.load(std::sync::atomic::Ordering::Relaxed), "Codex unaffected");

        // What counts as refusing the encoding.
        assert!(claude_compression_rejected(415, ""));
        for refusal in [
            r#"{"type":"error","error":{"type":"request_body_encoding_unsupported","message":"x"}}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","code":"request_body_encoding_invalid"}}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"Unsupported Content-Encoding header: gzip"}}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"failed to decompress body (content-encoding gzip)"}}"#,
            "unsupported content encoding",
        ] {
            assert!(claude_compression_rejected(400, refusal), "{refusal}");
        }
        for ordinary in [
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages: field required"}}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"invalid tool input: parameter 'content-encoding' is unknown"}}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}}"#,
        ] {
            assert!(!claude_compression_rejected(400, ordinary), "{ordinary}");
        }
        assert!(!claude_compression_rejected(500, "unsupported content-encoding"));
    }

    #[tokio::test]
    async fn a_refused_gzip_body_is_sent_once_more_plain_and_that_endpoint_gets_plain_ones() {
        let refuse = Arc::new(parking_lot::Mutex::new(415u16));
        let status = refuse.clone();
        let (origin, seen, server) = claude_mock(move |_, encoding, _| match (encoding, *status.lock()) {
            (Some("gzip"), 415) => (415, vec![], r#"{"type":"error","error":{"message":"unsupported"}}"#.into()),
            (Some("gzip"), 400) => (
                400,
                vec![],
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages: field required"}}"#
                    .into(),
            ),
            _ => (200, vec![], claude_message()),
        })
        .await;
        let app = mock_claude_app(&origin, &["a"], false, |cfg| cfg.claude_request_compression = true);
        *app.claude_compression_test_origin.lock() = Some(origin.clone());
        let big = || {
            claude_call(json!({"model":"claude-opus-5-5","max_tokens":16,
                "messages":[{"role":"user","content":"compressible ".repeat(1000)}]}))
        };
        let encodings = |seen: &ClaudeSeen| seen.lock().iter().map(|(_, e, _)| e.clone()).collect::<Vec<_>>();
        assert_eq!(reply_status(&execute(app.clone(), big()).await), 200);
        assert_eq!(encodings(&seen), [Some("gzip".to_string()), None]);
        let bodies: Vec<Value> = seen.lock().iter().map(|(_, _, body)| body.clone()).collect();
        assert_eq!(bodies[0], bodies[1], "the same request, decompressed");
        let acct = app.pool.all()[0].clone();
        assert!(acct.state.lock().last_error(Utc::now()).is_none(), "no account error");
        seen.lock().clear();
        assert_eq!(reply_status(&execute(app.clone(), big()).await), 200);
        assert_eq!(encodings(&seen), [None], "plain from now on");
        // Small bodies were never compressed.
        let app = mock_claude_app(&origin, &["a"], false, |cfg| cfg.claude_request_compression = true);
        *app.claude_compression_test_origin.lock() = Some(origin.clone());
        seen.lock().clear();
        let small =
            claude_call(json!({"model":"claude-opus-5-5","max_tokens":16,"messages":[{"role":"user","content":"q"}]}));
        assert_eq!(reply_status(&execute(app.clone(), small).await), 200);
        assert_eq!(encodings(&seen), [None]);
        // A 400 about the request itself is answered, not retried plain, and stops nothing.
        *refuse.lock() = 400;
        seen.lock().clear();
        assert_eq!(reply_status(&execute(app.clone(), big()).await), 400);
        assert_eq!(encodings(&seen), [Some("gzip".to_string())]);
        assert!(app.claude_compression_rejected.lock().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn advisor_calls_belong_to_the_account_that_made_them() {
        // Account "a" answers with an advisor call; "b" answers plainly.
        let (origin, seen, server) = claude_mock(move |key, _, _| {
            let content = if key == "a" {
                json!([{"type":"server_tool_use","id":"srvtoolu_new","name":"advisor","input":{}},{"type":"text","text":"ok"}])
            } else {
                json!([{"type":"text","text":"ok"}])
            };
            let message = json!({"id":"msg_1","type":"message","role":"assistant","model":"claude-opus-5-5",
                "content": content,"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}});
            (200, vec![], message.to_string())
        })
        .await;
        let app = mock_claude_app(&origin, &["a", "b"], false, |_| {});
        let (a, b) = (by_key(&app, "a"), by_key(&app, "b"));
        let pinned =
            |acct: &Arc<Account>, body: Value| Call { pinned_account: Some(acct.clone()), ..claude_call(body) };
        let history = |ids: &[&str]| {
            let mut messages = vec![json!({"role":"user","content":"plan"})];
            for id in ids {
                messages.push(json!({"role":"assistant","content":[
                    {"type":"server_tool_use","id": id,"name":"advisor","input":{}},
                    {"type":"advisor_tool_result","tool_use_id": id,"content":{"type":"advisor_redacted_result","encrypted_content":"x"}},
                    {"type":"text","text":"noted"}]}));
                messages.push(json!({"role":"user","content":"go on"}));
            }
            json!({"model":"claude-opus-5-5","max_tokens":16,"messages": messages})
        };

        // An answer's advisor call is its account's, from a whole message.
        assert_eq!(reply_status(&execute(app.clone(), pinned(&a, history(&[]))).await), 200);
        assert_eq!(app.advisor_owners.lookup("srvtoolu_new").as_deref(), Some(a.id.as_str()));
        // A call nobody was known to have made belongs to the account that accepts it.
        assert_eq!(reply_status(&execute(app.clone(), pinned(&b, history(&["srvtoolu_old"]))).await), 200);
        assert_eq!(app.advisor_owners.lookup("srvtoolu_old").as_deref(), Some(b.id.as_str()));
        // On "b", "a"'s advisor blocks go; its own stay.
        seen.lock().clear();
        assert_eq!(
            reply_status(&execute(app.clone(), pinned(&b, history(&["srvtoolu_new", "srvtoolu_old"]))).await),
            200
        );
        let sent = seen.lock()[0].2.clone();
        let ids: Vec<&str> = sent["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .filter_map(|block| upstream::advisor_block_id(block))
            .collect();
        assert_eq!(ids, ["srvtoolu_old", "srvtoolu_old"], "{sent}");
        assert!(sent.to_string().contains("noted"), "the rest of that turn stays");
        // Streamed answers record theirs too.
        let tap: AdvisorTap = (app.advisor_owners.clone(), Arc::from("account-c"));
        observe_advisor(
            &tap,
            &json!({"type":"content_block_start","index":0,
            "content_block":{"type":"server_tool_use","id":"srvtoolu_streamed","name":"advisor","input":{}}}),
        );
        observe_advisor(
            &tap,
            &json!({"type":"content_block_start","index":1,
            "content_block":{"type":"server_tool_use","id":"srvtoolu_other_tool","name":"web_search","input":{}}}),
        );
        assert_eq!(app.advisor_owners.lookup("srvtoolu_streamed").as_deref(), Some("account-c"));
        assert_eq!(app.advisor_owners.lookup("srvtoolu_other_tool"), None);
        server.abort();
    }

    #[test]
    fn unparsed_claude_messages_lose_empty_text_blocks_only_for_anthropic() {
        let key = |api_key: &str, base: Option<&str>| crate::config::KeyEntry {
            api_key: api_key.into(),
            base_url: base.map(String::from),
            ..Default::default()
        };
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![key("anthropic", None), key("gateway", Some("https://gateway.example"))],
            ..Default::default()
        };
        let app = App::new(cfg.clone(), "/nonexistent/config.yaml".into());
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", "claude-cli/2.1.351 (external, cli)".parse().unwrap());
        let tool = json!({"type":"tool_use","id":"call_1","name":"edit","input":{"text":""}});
        let result = json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"ok"}]});
        let whole = json!([
            {"role":"user","content":"Say hello."},
            {"role":"assistant","content":[{"type":"text","text":""}]},
            {"role":"user","content":[{"type":"text","text":" "},{"type":"text","text":"Try again."}]},
            {"role":"assistant","content":[{"type":"text","text":""}, tool.clone()]},
            result.clone()
        ]);
        let cleaned = json!([
            {"role":"user","content":"Say hello."},
            {"role":"user","content":[{"type":"text","text":" "},{"type":"text","text":"Try again."}]},
            {"role":"assistant","content":[tool]},
            result
        ]);
        for stream in [false, true] {
            let body = json!({"model":"claude-opus-5-5","max_tokens":16,"stream":stream,"messages":whole});
            for (compact, encoded) in [
                (true, body.to_string()),
                (false, serde_json::to_string_pretty(&body).unwrap()),
                (false, body.to_string().replace(r#""text":"""#, r#""text" : """#)),
            ] {
                let raw = LazyBody::parse(bytes::Bytes::from(encoded)).unwrap();
                if compact {
                    assert!(raw.raw("messages").is_some(), "the fast path leaves messages unparsed");
                }
                // The fast path only exposes compact fields. Other layouts are parsed.
                if let Some(messages) = raw.raw("messages") {
                    assert!(upstream::raw_may_have_empty_text(messages));
                }
                let requested = crate::cache::Requested::of(&body);
                for (account, want) in [("anthropic", &cleaned), ("gateway", &whole)] {
                    let input = PlanInput {
                        format: Format::Claude,
                        body: std::borrow::Cow::Borrowed(&body),
                        raw_body: Some(&raw),
                        headers: &headers,
                        stream,
                        model: "claude-opus-5-5",
                        suffix: None,
                        cfg: &cfg,
                        requested_cache: &requested,
                        cache_key: None,
                        cache_scope: "none",
                        residency: false,
                        advisor_owners: Some(&app.advisor_owners),
                        ag_signatures: None,
                    };
                    let plan = plan_attempt(
                        input,
                        &by_key(&app, account),
                        "claude-opus-5-5",
                        "sess-1",
                        &mut PlanMemo::default(),
                        &mut Default::default(),
                    )
                    .unwrap_or_else(|_| panic!("planned"));
                    let mut expected = body.clone();
                    expected["messages"] = want.clone();
                    let sent: Value = serde_json::from_slice(&plan.wire.payload).unwrap();
                    assert_eq!(sent, expected, "{account} stream={stream}");
                }
            }
        }
    }

    #[test]
    fn unparsed_claude_messages_still_get_thinking_binding_and_the_long_cache_beta() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "k".into(), ..Default::default() }],
            ..Default::default()
        };
        let app = App::new(cfg.clone(), "/nonexistent/config.yaml".into());
        let acct = app.pool.all()[0].clone();
        let body = json!({"model":"claude-opus-5-5","max_tokens":16,"messages":[
            {"role":"user","content":[{"type":"text","text":"q","cache_control":{"type":"ephemeral","ttl":"1h"}}]},
            {"role":"assistant","content":[{"type":"thinking","thinking":"hmm","signature":"sig"},{"type":"text","text":"a"}]},
            {"role":"user","content":[{"type":"text","text":"again"}]}]});
        let raw = LazyBody::parse(bytes::Bytes::from(body.to_string())).unwrap();
        assert!(raw.raw("messages").is_some(), "the fast path leaves messages unparsed");
        let requested = crate::cache::Requested::of(&body);
        let plan = |headers: &HeaderMap| {
            let input = PlanInput {
                format: Format::Claude,
                body: std::borrow::Cow::Borrowed(&body),
                raw_body: Some(&raw),
                headers,
                stream: false,
                model: "claude-opus-5-5",
                suffix: None,
                cfg: &cfg,
                requested_cache: &requested,
                cache_key: None,
                cache_scope: "none",
                residency: false,
                advisor_owners: Some(&app.advisor_owners),
                ag_signatures: Some(&app.ag_signatures),
            };
            plan_attempt(
                input,
                &acct,
                "claude-opus-5-5",
                "11111111-2222-4333-8444-555555555555",
                &mut PlanMemo::default(),
                &mut Default::default(),
            )
            .unwrap_or_else(|_| panic!("planned"))
            .wire
        };
        let beta = |wire: &WireRequest| {
            wire.headers.iter().find(|(name, _)| name == "anthropic-beta").map(|(_, v)| v.clone()).unwrap_or_default()
        };
        let third_party = HeaderMap::new();
        let wire = plan(&third_party);
        let sent: Value = serde_json::from_slice(&wire.payload).unwrap();
        assert_eq!(
            sent["thinking"],
            json!({"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"drop_block"}})
        );
        assert_eq!(sent["messages"], body["messages"], "messages go as they came");
        assert!(beta(&wire).contains(upstream::CLAUDE_THINKING_BINDING_BETA), "{}", beta(&wire));
        assert!(beta(&wire).contains(upstream::CLAUDE_EXTENDED_CACHE_TTL_BETA), "{}", beta(&wire));
        // Native Claude Code keeps its own thinking settings.
        let mut native = HeaderMap::new();
        native.insert("user-agent", upstream::CC_USER_AGENT.parse().unwrap());
        let wire = plan(&native);
        let sent: Value = serde_json::from_slice(&wire.payload).unwrap();
        assert!(sent.get("thinking").is_none(), "{sent}");
        assert!(!beta(&wire).contains(upstream::CLAUDE_THINKING_BINDING_BETA));
        assert!(!beta(&wire).contains(upstream::CLAUDE_EXTENDED_CACHE_TTL_BETA));
    }

    #[tokio::test]
    async fn bootstrap_429_preserves_provider_codes_reset_fields_and_headers() {
        for (provider, retry, expected) in
            [("xai", None, 86_400), ("xai", Some("3600"), 3600), ("antigravity", None, 7200)]
        {
            let ag = provider == "antigravity";
            let error = if ag {
                json!({"error":{"code":429,"message":"spent","details":[{"reason":"QUOTA_EXHAUSTED","retryDelay":"7200s"}]}})
            } else {
                json!({"type":"response.failed","response":{"error":{"code":"free-usage-exhausted","message":"spent"}}})
            };
            let server = crate::routing_tests::serve(axum::Router::new().fallback(move || {
                let payload = format!("data: {error}\n\n");
                async move {
                    let mut response = axum::response::Response::builder().header("content-type", "text/event-stream");
                    if let Some(wait) = retry {
                        response = response.header("retry-after", wait);
                    }
                    response.body(axum::body::Body::from(payload)).unwrap()
                }
            }))
            .await;
            let dir = std::env::temp_dir().join(format!("fusebox-bootstrap-quota-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("acct.json"),
                json!({"type":provider,"access_token":"fake","project_id":"p","base_url":server.url}).to_string(),
            )
            .unwrap();
            let app = App::new(
                Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() },
                dir.join("config.yaml"),
            );
            std::fs::remove_dir_all(&dir).unwrap();
            let model = if ag { "gemini-4-neon-high" } else { "grok-4.7" };
            let reply = execute(app.clone(), codex_call(json!({"model":model,"input":"hello","stream":true}))).await;
            assert_eq!(reply_status(&reply), 429, "{provider}");
            let acct = app.pool.all().remove(0);
            let until = acct.exhausted_until(model).expect("quota pause");
            let wait = (until - Utc::now()).num_seconds();
            assert!((expected - 10..=expected).contains(&wait), "{provider}: {wait}");
            if ag {
                assert_eq!(acct.exhausted_until("gemini-4-neon-medium"), Some(until));
            }
        }
    }

    #[test]
    fn xai_free_usage_exhausted_uses_upstream_reset_or_24h_fallback() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            xai_api_key: vec![crate::config::KeyEntry { api_key: "xai-k".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);

        let body_code = r#"{"error":{"code":"free-usage-exhausted","message":"Monthly quota spent"}}"#;
        let body_phrase = r#"{"error":{"message":"You have exhausted your Included Free Usage for Grok"}}"#;
        assert!(quota_exhausted(&acct, "grok-4.7", 429, body_code));
        assert!(quota_exhausted(&acct, "grok-4.7", 429, body_phrase));
        assert!(!quota_exhausted(&acct, "grok-4.7", 500, body_code));

        // Honors upstream Retry-After when present.
        let mut with_retry = reqwest::header::HeaderMap::new();
        with_retry.insert("retry-after", "3600".parse().unwrap());
        mark_quota_exhausted(&acct, acct.attempt_epoch(), "grok-4.7", &with_retry, body_code);
        let until = acct.exhausted_until("grok-4.7").unwrap();
        let secs = (until - Utc::now()).num_seconds();
        assert!((3500..=3610).contains(&secs), "expected ~3600s, got {secs}s");

        // Falls back to 24 hours when no upstream reset timestamp is given.
        acct.state.lock().quota_cooldowns.clear();
        mark_quota_exhausted(&acct, acct.attempt_epoch(), "grok-4.7", &reqwest::header::HeaderMap::new(), body_phrase);
        let until = acct.exhausted_until("grok-4.7").unwrap();
        let secs = (until - Utc::now()).num_seconds();
        assert!((86_300..=86_410).contains(&secs), "expected ~24h (86400s), got {secs}s");
    }

    #[test]
    fn antigravity_quota_exhausted_cools_whole_quota_family_only() {
        let dir = std::env::temp_dir().join(format!("fusebox-ag-family-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("antigravity-a.json"),
            json!({
                "type": "antigravity",
                "access_token": "tok",
                "refresh_token": "r",
                "project_id": "p"
            })
            .to_string(),
        )
        .unwrap();
        let cfg = Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let _ = std::fs::remove_dir_all(&dir);
        let acct = pool.all().remove(0);

        let body = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"QUOTA_EXHAUSTED"}}"#;
        assert!(quota_exhausted(&acct, "gemini-4-neon-high", 429, body));
        mark_quota_exhausted(
            &acct,
            acct.attempt_epoch(),
            "gemini-4-neon-high",
            &reqwest::header::HeaderMap::new(),
            body,
        );

        // Every sibling in GeminiOther is cooled, while Argon, Carbon, and 3p Claude/GPT stay free.
        assert!(acct.cooling_until("gemini-4-neon-high").is_some());
        assert!(acct.cooling_until("gemini-4-neon-medium").is_some());
        assert!(acct.cooling_until("gemini-4-hydrogen-high").is_some());
        assert!(acct.cooling_until("gemini-3.8-flash-high").is_some());
        assert!(acct.cooling_until("gemini-4-unlisted-future").is_some());
        assert!(acct.cooling_until("gemini-4-argon-high").is_none());
        assert!(acct.cooling_until("gemini-4-carbon-high").is_none());
        assert!(acct.cooling_until("claude-opus-5-5").is_none());

        // Cooling Argon cools sibling Argon models without cooling Carbon or 3p.
        mark_quota_exhausted(
            &acct,
            acct.attempt_epoch(),
            "gemini-4-argon-high",
            &reqwest::header::HeaderMap::new(),
            body,
        );
        assert!(acct.cooling_until("gemini-4-argon-low").is_some());
        assert!(acct.cooling_until("gemini-4-carbon-high").is_none());
        assert!(acct.cooling_until("claude-opus-5-5").is_none());

        // Cooling 3p Claude cools sibling Claude & GPT models without cooling Carbon.
        mark_quota_exhausted(&acct, acct.attempt_epoch(), "claude-opus-5-5", &reqwest::header::HeaderMap::new(), body);
        assert!(acct.cooling_until("claude-sonnet-5-5").is_some());
        assert!(acct.cooling_until("gpt-oss-120b-medium").is_some());
        assert!(acct.cooling_until("gemini-4-carbon-high").is_none());
    }

    #[tokio::test]
    async fn xai_passthrough_restores_flattened_and_aliased_tool_names_in_json_and_sse() {
        use axum::response::IntoResponse;
        use axum::routing::post;

        let seen: Arc<parking_lot::Mutex<Vec<Value>>> = Arc::default();
        let seen2 = seen.clone();
        let app_mock = axum::Router::new().route(
            "/v1/responses",
            post(move |axum::Json(req): axum::Json<Value>| {
                let seen = seen2.clone();
                async move {
                    let streaming = req["stream"].as_bool().unwrap_or(false);
                    seen.lock().push(req);
                    if streaming {
                        let ev1 = json!({
                            "type": "response.output_item.added",
                            "item": {"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "github__list_2", "arguments": ""}
                        });
                        let ev2 = json!({
                            "type": "response.output_item.done",
                            "item": {"type": "function_call", "id": "fc_2", "call_id": "c2", "name": "clientfn_web_search", "arguments": "{\"q\":\"hi\"}"}
                        });
                        let ev3 = json!({
                            "type": "response.completed",
                            "response": {
                                "id": "resp_sse",
                                "status": "completed",
                                "output": [
                                    {"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "github__list_2", "arguments": "{}"},
                                    {"type": "function_call", "id": "fc_2", "call_id": "c2", "name": "clientfn_web_search", "arguments": "{\"q\":\"hi\"}"}
                                ],
                                "usage": {"input_tokens": 5, "output_tokens": 3, "total_tokens": 8}
                            }
                        });
                        let sse = format!(
                            "event: response.output_item.added\ndata: {ev1}\n\nevent: response.output_item.done\ndata: {ev2}\n\nevent: response.completed\ndata: {ev3}\n\n"
                        );
                        ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
                    } else {
                        axum::Json(json!({
                            "id": "resp_json",
                            "status": "completed",
                            "output": [
                                {"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "github__list_2", "arguments": "{}"},
                                {"type": "function_call", "id": "fc_2", "call_id": "c2", "name": "clientfn_web_search", "arguments": "{\"q\":\"hi\"}"}
                            ],
                            "usage": {"input_tokens": 5, "output_tokens": 3, "total_tokens": 8}
                        }))
                        .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app_mock).await.unwrap() });

        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            xai_api_key: vec![crate::config::KeyEntry {
                api_key: "xai-k".into(),
                base_url: Some(format!("http://{addr}/v1")),
                ..Default::default()
            }],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let make_body = |stream: bool| {
            json!({
                "model": "grok-4.7",
                "stream": stream,
                "input": [{"role": "user", "content": "hi"}],
                "tools": [
                    {"type": "function", "name": "github__list", "parameters": {"type": "object", "properties": {}}},
                    {"type": "namespace", "name": "github", "tools": [{"type": "function", "name": "list", "parameters": {"type": "object", "properties": {}}}]},
                    {"type": "function", "name": "web_search", "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}}
                ]
            })
        };

        // 1. Non-streaming JSON round-trip.
        let reply = execute(
            app.clone(),
            Call {
                format: Format::Responses,
                body: make_body(false),
                raw_body: None,
                headers: HeaderMap::new(),
                stream: false,
                path_model: None,
                session: None,
                session_source: None,
                transport: "http",
                pinned_account: None,
                routing_selection: None,
            },
        )
        .await;
        let Reply::Json(v) = reply else { panic!("expected Reply::Json") };
        assert_eq!(v["output"][0]["name"], "list");
        assert_eq!(v["output"][0]["namespace"], "github");
        assert_eq!(v["output"][1]["name"], "web_search");
        assert!(v["output"][1].get("namespace").is_none());

        // 2. Streaming SSE round-trip.
        let reply = execute(
            app,
            Call {
                format: Format::Responses,
                body: make_body(true),
                raw_body: None,
                headers: HeaderMap::new(),
                stream: true,
                path_model: None,
                session: None,
                session_source: None,
                transport: "http",
                pinned_account: None,
                routing_selection: None,
            },
        )
        .await;
        let Reply::Stream { mut frames, .. } = reply else { panic!("expected Reply::Stream") };
        let mut parsed = Vec::new();
        while let Some(frame) = frames.next().await {
            if let Ok(v) = serde_json::from_slice::<Value>(&frame.data) {
                parsed.push(v);
            }
        }
        assert_eq!(parsed[0]["item"]["name"], "list");
        assert_eq!(parsed[0]["item"]["namespace"], "github");
        assert_eq!(parsed[1]["item"]["name"], "web_search");
        assert!(parsed[1]["item"].get("namespace").is_none());
        assert_eq!(parsed[2]["response"]["output"][0]["name"], "list");
        assert_eq!(parsed[2]["response"]["output"][0]["namespace"], "github");
        assert_eq!(parsed[2]["response"]["output"][1]["name"], "web_search");

        server.abort();
    }

    #[test]
    fn cloudflare_1010_and_devin_request_refusal_match_strictly() {
        assert!(cloudflare_signature_block(403, "error code: 1010"));
        assert!(cloudflare_signature_block(403, "  ERROR CODE: 1010 \n"));
        assert!(!cloudflare_signature_block(403, "error code: 10101"));
        assert!(!cloudflare_signature_block(403, r#"{"error":{"message":"error code: 1010"}}"#));
        assert!(!cloudflare_signature_block(401, "error code: 1010"));

        assert!(devin_request_refusal(
            Provider::Devin,
            403,
            "permission_denied: Your prompt was blocked by our content policy."
        ));
        assert!(devin_request_refusal(
            Provider::Devin,
            403,
            "permission_denied: Unable to process request due to an MCP configuration issue."
        ));
        assert!(!devin_request_refusal(Provider::Devin, 403, "permission_denied: subscription expired"));
        assert!(!devin_request_refusal(Provider::Claude, 403, "permission_denied: blocked by our content policy"));
    }

    #[tokio::test]
    async fn request_scoped_405_409_cloudflare_1010_and_policy_sse_do_not_fail_over_or_cool() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(parking_lot::Mutex::new("405"));
        let calls_ref = calls.clone();
        let mode_ref = mode.clone();
        let app_mock = axum::Router::new().route(
            "/v1/responses",
            axum::routing::post(move || {
                let calls = calls_ref.clone();
                let mode = mode_ref.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    match *mode.lock() {
                        "405" => (axum::http::StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response(),
                        "409" => (axum::http::StatusCode::CONFLICT, "conflict").into_response(),
                        "cf1010" => (axum::http::StatusCode::FORBIDDEN, "error code: 1010").into_response(),
                        "policy_sse" => (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"cyber_policy_violation\",\"message\":\"flagged\"}}}\n\n",
                        )
                            .into_response(),
                        _ => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "x".repeat(MAX_ERROR_BODY_BYTES + 128 * 1024))
                            .into_response(),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app_mock).await.unwrap() });

        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![
                crate::config::KeyEntry {
                    api_key: "k1".into(),
                    base_url: Some(format!("http://{addr}/v1")),
                    ..Default::default()
                },
                crate::config::KeyEntry {
                    api_key: "k2".into(),
                    base_url: Some(format!("http://{addr}/v1")),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let call = |stream: bool| Call {
            format: Format::Responses,
            body: json!({"model": "gpt-6-astra", "stream": stream, "input": [{"role": "user", "content": "hi"}]}),
            raw_body: None,
            headers: HeaderMap::new(),
            stream,
            path_model: None,
            session: None,
            session_source: None,
            transport: "http",
            pinned_account: None,
            routing_selection: None,
        };

        for (case, want_status) in [("405", 405), ("409", 409), ("cf1010", 403)] {
            calls.store(0, Ordering::SeqCst);
            *mode.lock() = case;
            let reply = execute(app.clone(), call(false)).await;
            let Reply::Error(status, body) = reply else { panic!("{case}: expected Reply::Error") };
            assert_eq!(status, want_status, "{case}");
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{case} must not fail over across accounts");
            if case == "cf1010" {
                assert_eq!(body["error"]["code"], "unauthorized_client");
            }
            for acct in app.pool.all() {
                assert!(acct.cooling_until("gpt-6-astra").is_none(), "{case} must not cool account");
                assert!(acct.state.lock().last_error(Utc::now()).is_none(), "{case} must not mark account error");
            }
        }

        // In-stream policy block delivers directly to the client with zero failover and zero cooldown.
        calls.store(0, Ordering::SeqCst);
        *mode.lock() = "policy_sse";
        let reply = execute(app.clone(), call(true)).await;
        let Reply::Stream { mut frames, .. } = reply else { panic!("expected Reply::Stream") };
        let mut saw_policy = false;
        while let Some(frame) = frames.next().await {
            if frame.data.windows(b"cyber_policy_violation".len()).any(|w| w == b"cyber_policy_violation") {
                saw_policy = true;
            }
        }
        assert!(saw_policy);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "policy SSE must not fail over");
        for acct in app.pool.all() {
            assert!(acct.cooling_until("gpt-6-astra").is_none());
            assert!(acct.state.lock().last_error(Utc::now()).is_none());
        }

        // Oversized error bodies are truncated to MAX_ERROR_BODY_BYTES.
        *mode.lock() = "huge";
        let resp = reqwest::Client::new().post(format!("http://{addr}/v1/responses")).send().await.unwrap();
        let text = read_bounded_error_body(resp).await.unwrap();
        assert_eq!(text.len(), MAX_ERROR_BODY_BYTES);

        // `@agentclientprotocol/codex-acp` is labeled "Codex" in client_app.
        let mut acp_headers = HeaderMap::new();
        acp_headers.insert(
            "user-agent",
            "@agentclientprotocol/codex-acp/0.166.0 (Mac OS 26.5.2; arm64) unknown (@agentclientprotocol/codex-acp; 2.6.0)"
                .parse()
                .unwrap(),
        );
        acp_headers.insert("originator", "@agentclientprotocol/codex-acp".parse().unwrap());
        assert_eq!(client_app(&acp_headers), Some("Codex"));

        // Google 409 ABORTED stays retryable, while non-Google 409 is request-scoped.
        assert!(!request_scoped_status(Provider::Gemini, 409));
        assert!(!request_scoped_status(Provider::Vertex, 409));
        assert!(!request_scoped_status(Provider::Antigravity, 409));
        assert!(request_scoped_status(Provider::Codex, 409));
        assert!(request_scoped_status(Provider::Gemini, 405));

        // Devin Basic `{token}-{token}` (including tokens with hyphens) extracts the exact token.
        let devin_headers = vec![("authorization".into(), "Basic sk-dev-123-sk-dev-123".into())];
        assert_eq!(sent_access_token(Provider::Devin, &devin_headers).as_deref(), Some("sk-dev-123"));
        assert_eq!(
            sent_access_token(Provider::Devin, &[("authorization".into(), "Basic mismatched-other".into())]),
            None
        );

        // Event::Image counts as committed content (never treated as empty).
        assert!(is_content(&crate::ir::Event::Image { mime: "image/png".into(), data: "AA==".into() }));

        // Google 429 reset durations: retryDelay, protobuf retry_delay, quotaResetDelay,
        // LocalizedMessage, and plain message "resets in ...".
        let empty_h = reqwest::header::HeaderMap::new();
        for (label, body, min_secs, max_secs) in [
            (
                "retryDelay",
                r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"45s"}]}}"#,
                40,
                50,
            ),
            (
                "proto_retry_delay",
                r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retry_delay":{"seconds":120,"nanos":500000000}}]}}"#,
                115,
                126,
            ),
            (
                "quotaResetDelay",
                r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","metadata":{"quotaResetDelay":"1h2m3s"}}]}}"#,
                3715,
                3730,
            ),
            (
                "localized_message",
                r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.LocalizedMessage","message":"Your quota will reset after 2h15m30s."}]}}"#,
                8120,
                8140,
            ),
            ("message_resets_in", r#"{"error":{"message":"Quota exhausted; resets in 90s"}}"#, 85, 95),
            ("zero_seconds_clamps_to_1s", r#"{"error":{"details":[{"retryDelay":"0s"}]}}"#, 0, 2),
            ("subsecond_clamps_to_1s", r#"{"error":{"details":[{"retryDelay":"500ms"}]}}"#, 0, 2),
            (
                "overflow_caps_at_7d",
                r#"{"error":{"details":[{"retry_delay":{"seconds":999999999999999}}]}}"#,
                604_790,
                604_805,
            ),
            ("array_wrapped_and_uppercase", r#"[{"error":{"message":"Quota reset after 2H15M."}}]"#, 8090, 8110),
            (
                "structured_beats_localized_prose",
                r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.LocalizedMessage","message":"resets in 5h"},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"30s"}]}}"#,
                25,
                35,
            ),
        ] {
            let until = reset_after(&empty_h, body).unwrap_or_else(|| panic!("{label}: expected reset_after"));
            let secs = (until - Utc::now()).num_seconds();
            assert!((min_secs..=max_secs).contains(&secs), "{label}: got {secs}s");
        }
        assert!(reset_after(&empty_h, r#"{"error":{"details":[{"retryDelay":"-5s"}]}}"#).is_none());
        assert!(reset_after(&empty_h, r#"{"error":{"details":[{"retryDelay":"garbage"}]}}"#).is_none());

        // WireTap::wire recurses into array-wrapped Gemini RPC chunks so Antigravity
        // signatures are remembered for account isolation.
        let owners = Arc::new(crate::state::SignatureOwners::default());
        let tap = WireTap {
            epoch: AttemptEpoch::default(),
            usage: None,
            diagnostics: crate::cache::DiagnosticObserver::default(),
            advisor: None,
            ag_sig: Some((owners.clone(), "ag-acct-1".into())),
        };
        tap.wire(&json!([
            {"candidates": [{"content": {"parts": [{"text": "hi"}]}}]},
            {"candidates": [{"content": {"parts": [{"thought": true, "text": "t", "thoughtSignature": "sig-array-1"}]}}]}
        ]));
        assert_eq!(owners.lookup("sig-array-1").as_deref(), Some("ag-acct-1"));

        // Non-streaming collect() applies Gemini->Claude "prompt is too long: " prefix on 400 errors.
        let (_app_c, tracker_c) = tracker(Format::Claude);
        let evs: EventStream = Box::pin(futures::stream::iter(vec![crate::ir::Event::Error {
            status: 400,
            message: "The input token count (1050000) exceeds the maximum allowed.".into(),
        }]));
        let reply =
            collect(evs, Format::Claude, Format::Gemini, "gemini-4-neon", &crate::ir::Request::default(), tracker_c)
                .await;
        let Reply::Error(status, body) = reply else { panic!("expected Reply::Error") };
        assert_eq!(status, 400);
        assert!(body["error"]["message"].as_str().unwrap().starts_with("prompt is too long: "));

        // FirstError::of unwraps array-wrapped Gemini stream error frames.
        let fe = FirstError::of(&json!([{"error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": "quota"}}]))
            .expect("expected FirstError from array-wrapped error");
        assert!(fe.raw.contains("RESOURCE_EXHAUSTED"));

        server.abort();
    }

    #[tokio::test]
    async fn stale_http_401_retries_on_rotated_token_without_cooling_or_holding_account() {
        use crate::accounts::Credential;
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!("fusebox-http-stale-401-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let fresh_exp = (Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
        std::fs::write(
            dir.join("codex-a.json"),
            serde_json::to_vec(&json!({
                "type": "codex",
                "email": "a@example.com",
                "access_token": "tok-old",
                "refresh_token": "ref-old",
                "expired": fresh_exp,
            }))
            .unwrap(),
        )
        .unwrap();

        let cfg = Config { auth_dir: dir.display().to_string(), ..Default::default() };
        let app = App::new(cfg, dir.join("config.yaml"));
        let acct = app.pool.all().into_iter().next().unwrap();

        // Simulate a concurrent rotation that replaces `tok-old` with `tok-new` while the
        // first request carrying `tok-old` is in flight and receives a 401.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let acct_ref = acct.clone();
        let fresh_exp_ref = fresh_exp.clone();
        let app_mock = axum::Router::new().route(
            "/responses",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let calls = calls_ref.clone();
                let acct = acct_ref.clone();
                let fresh_exp = fresh_exp_ref.clone();
                async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
                    if n == 0 {
                        assert_eq!(auth, "Bearer tok-old");
                        if let Credential::OAuth(ref mut o) = *acct.cred.write() {
                            o.access_token = "tok-new".into();
                            o.refresh_token = "ref-new".into();
                            o.expires_at = chrono::DateTime::parse_from_rfc3339(&fresh_exp)
                                .ok()
                                .map(|d| d.with_timezone(&Utc));
                        }
                        return (axum::http::StatusCode::UNAUTHORIZED, "stale token").into_response();
                    }
                    assert_eq!(auth, "Bearer tok-new");
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n",
                    )
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app_mock).await.unwrap() });
        if let Credential::OAuth(ref mut o) = *acct.cred.write() {
            o.base_url = Some(format!("http://{addr}"));
        }
        acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);

        let reply = execute(
            app.clone(),
            Call {
                format: Format::Responses,
                body: json!({"model": "gpt-6-astra", "stream": false, "input": [{"role": "user", "content": "hi"}]}),
                raw_body: None,
                headers: HeaderMap::new(),
                stream: false,
                path_model: None,
                session: None,
                session_source: None,
                transport: "http",
                pinned_account: None,
                routing_selection: None,
            },
        )
        .await;
        assert_eq!(drain_reply_status(reply).await, 200, "expected retry on rotated token to succeed");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(acct.cooling_until("gpt-6-astra").is_none());
        assert!(!acct.held_out());

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_attempt_keeps_mid_session_system_in_place_only_for_allowlisted_claude() {
        let dir = std::env::temp_dir().join(format!("fusebox-mid-sys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("devin.json"), json!({"type": "devin", "access_token": "devin-tok"}).to_string())
            .unwrap();
        std::fs::write(
            dir.join("claude-oauth.json"),
            json!({
                "type": "claude",
                "email": "oauth@example.com",
                "access_token": "claude-oat",
                "refresh_token": "claude-rt",
                "expired": (Utc::now() + chrono::Duration::hours(2)).to_rfc3339()
            })
            .to_string(),
        )
        .unwrap();
        let cfg = Config {
            auth_dir: dir.display().to_string(),
            claude_api_key: vec![
                crate::config::KeyEntry { api_key: "sk-official".into(), ..Default::default() },
                crate::config::KeyEntry {
                    api_key: "sk-gateway".into(),
                    base_url: Some("https://gateway.example.com".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let app = App::new(cfg.clone(), dir.join("config.yaml"));
        let all = app.pool.all();
        let claude_acct = all
            .iter()
            .find(|a| a.provider == Provider::Claude && !a.is_oauth() && uses_official_claude_base(a))
            .unwrap();
        let claude_gw = all
            .iter()
            .find(|a| a.provider == Provider::Claude && !a.is_oauth() && !uses_official_claude_base(a))
            .unwrap();
        let claude_oauth = all.iter().find(|a| a.provider == Provider::Claude && a.is_oauth()).unwrap();
        let devin_acct = all.iter().find(|a| a.provider == Provider::Devin).unwrap();
        let headers = HeaderMap::new();
        let turn1_body = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "system", "content": "leading"},
                {"role": "user", "content": "q1"}
            ]
        });
        let body = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "system", "content": "leading"},
                {"role": "user", "content": "q1"},
                {"role": "developer", "content": "mid-rule"},
                {"role": "assistant", "content": "a1"},
                {"role": "user", "content": "q2"}
            ]
        });
        let plan_with = |acct: &Account, model: &str, req_body: &Value| {
            let mut memo = PlanMemo::default();
            let mut turns = crate::devin::RequestTurns::default();
            let requested_cache = crate::cache::Requested::of(req_body);
            let input = PlanInput {
                format: Format::Chat,
                body: Cow::Borrowed(req_body),
                raw_body: None,
                headers: &headers,
                stream: false,
                model,
                suffix: None,
                cfg: &cfg,
                requested_cache: &requested_cache,
                cache_key: None,
                cache_scope: "none",
                residency: false,
                advisor_owners: None,
                ag_signatures: None,
            };
            plan_attempt(input, acct, model, "sess-1", &mut memo, &mut turns).unwrap_or_else(|_| panic!("planned"))
        };

        let opus_plan = plan_with(claude_acct, "claude-opus-5-5", &body);
        let opus_json: Value = serde_json::from_slice(&opus_plan.wire.payload).unwrap();
        assert_eq!(opus_json["system"], json!([{"type": "text", "text": "leading"}]));
        assert_eq!(opus_json["messages"][1]["role"], "system");
        assert_eq!(opus_json["messages"][1]["content"][0]["text"], "mid-rule");

        // Cloaked OAuth end-to-end through `plan_attempt` keeps Turn 1 prefix byte-identical.
        let oauth_t1: Value =
            serde_json::from_slice(&plan_with(claude_oauth, "claude-opus-5-5", &turn1_body).wire.payload).unwrap();
        let oauth_t2: Value =
            serde_json::from_slice(&plan_with(claude_oauth, "claude-opus-5-5", &body).wire.payload).unwrap();
        assert_eq!(oauth_t1["system"], oauth_t2["system"]);
        assert_eq!(oauth_t1["messages"][0], oauth_t2["messages"][0]);
        assert_eq!(oauth_t2["messages"][1]["role"], "system");
        assert_eq!(oauth_t2["messages"][1]["content"][0]["text"], "mid-rule");

        // Custom `base_url` gateway on `Provider::Claude` and slash-prefixed gateway aliases must hoist.
        for (acct, model) in [(claude_gw, "claude-opus-5-5"), (claude_acct, "anthropic/claude-opus-5-5")] {
            let gw_json: Value = serde_json::from_slice(&plan_with(acct, model, &body).wire.payload).unwrap();
            assert_eq!(
                gw_json["system"],
                json!([{"type": "text", "text": "leading"}, {"type": "text", "text": "mid-rule"}]),
                "{model}"
            );
            assert!(gw_json["messages"].as_array().unwrap().iter().all(|m| m["role"] != "system"));
        }

        // Sonnet 5 on Claude must still hoist mid-session system to top-level `system`.
        let sonnet5_plan = plan_with(claude_acct, "claude-sonnet-5", &body);
        let sonnet5_json: Value = serde_json::from_slice(&sonnet5_plan.wire.payload).unwrap();
        assert_eq!(
            sonnet5_json["system"],
            json!([{"type": "text", "text": "leading"}, {"type": "text", "text": "mid-rule"}])
        );
        assert!(sonnet5_json["messages"].as_array().unwrap().iter().all(|m| m["role"] != "system"));

        // Devin serving `claude-opus-5-5` must hoist mid-session system (never emit in-place system turns).
        let devin_plan = plan_with(devin_acct, "claude-opus-5-5", &body);
        let raw_devin = String::from_utf8_lossy(&devin_plan.wire.payload);
        assert!(raw_devin.contains("leading") && raw_devin.contains("mid-rule"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_attempt_handles_codex_audio_and_rejects_unsupported_audio_and_video() {
        let dir = std::env::temp_dir().join(format!("fusebox-audio-plan-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("codex-oauth.json"),
            json!({
                "type": "codex",
                "email": "codex@example.com",
                "access_token": "codex-oat",
                "refresh_token": "codex-rt",
                "account_id": "acct-1",
                "expired": (Utc::now() + chrono::Duration::hours(2)).to_rfc3339()
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(dir.join("devin.json"), json!({"type": "devin", "access_token": "devin-tok"}).to_string())
            .unwrap();
        let cfg = Config {
            auth_dir: dir.display().to_string(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "sk-claude".into(), ..Default::default() }],
            codex_api_key: vec![crate::config::KeyEntry { api_key: "sk-openai".into(), ..Default::default() }],
            xai_api_key: vec![crate::config::KeyEntry { api_key: "xai-key".into(), ..Default::default() }],
            ..Default::default()
        };
        let app = App::new(cfg.clone(), dir.join("config.yaml"));
        let all = app.pool.all();
        let codex_oauth = all.iter().find(|a| a.provider == Provider::Codex && a.is_oauth()).unwrap();
        let codex_key = all.iter().find(|a| a.provider == Provider::Codex && !a.is_oauth()).unwrap();
        let claude_acct = all.iter().find(|a| a.provider == Provider::Claude).unwrap();
        let xai_acct = all.iter().find(|a| a.provider == Provider::Xai).unwrap();
        let devin_acct = all.iter().find(|a| a.provider == Provider::Devin).unwrap();
        let headers = HeaderMap::new();

        let chat_audio = json!({
            "model": "gpt-6-astra",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "transcribe"},
                    {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}
                ]
            }]
        });
        let run = |format: Format, acct: &Account, model: &str, body: &Value| {
            let mut memo = PlanMemo::default();
            let mut turns = crate::devin::RequestTurns::default();
            let requested_cache = crate::cache::Requested::of(body);
            let input = PlanInput {
                format,
                body: Cow::Borrowed(body),
                raw_body: None,
                headers: &headers,
                stream: false,
                model,
                suffix: None,
                cfg: &cfg,
                requested_cache: &requested_cache,
                cache_key: None,
                cache_scope: "none",
                residency: false,
                advisor_owners: None,
                ag_signatures: None,
            };
            plan_attempt(input, acct, model, "sess-audio", &mut memo, &mut turns)
        };

        // Chat -> Codex OAuth rewrites to audio_url data URL.
        let oauth_plan = run(Format::Chat, codex_oauth, "gpt-6-astra", &chat_audio)
            .unwrap_or_else(|e| panic!("unexpected refusal {}: {}", e.status, e.body));
        let oauth_json: Value = serde_json::from_slice(&oauth_plan.wire.payload).unwrap();
        assert_eq!(
            oauth_json["input"][0]["content"][1],
            json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="})
        );

        // Chat -> Codex API key keeps nested input_audio.
        let key_plan = run(Format::Chat, codex_key, "gpt-6-astra", &chat_audio)
            .unwrap_or_else(|e| panic!("unexpected refusal {}: {}", e.status, e.body));
        let key_json: Value = serde_json::from_slice(&key_plan.wire.payload).unwrap();
        assert_eq!(
            key_json["input"][0]["content"][1],
            json!({"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}})
        );

        // Native Responses lazy HTTP -> Codex OAuth materializes and normalizes to audio_url.
        let native_audio = json!({
            "model": "gpt-6-astra",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}]
            }]
        });
        let raw_bytes = bytes::Bytes::from(native_audio.to_string());
        let lazy = crate::lazy_json::LazyBody::parse(raw_bytes).unwrap();
        let mut memo = PlanMemo::default();
        let mut turns = crate::devin::RequestTurns::default();
        let requested_cache = crate::cache::Requested::of(&native_audio);
        let native_plan = plan_attempt(
            PlanInput {
                format: Format::Responses,
                body: Cow::Borrowed(&native_audio),
                raw_body: Some(&lazy),
                headers: &headers,
                stream: false,
                model: "gpt-6-astra",
                suffix: None,
                cfg: &cfg,
                requested_cache: &requested_cache,
                cache_key: None,
                cache_scope: "none",
                residency: false,
                advisor_owners: None,
                ag_signatures: None,
            },
            codex_oauth,
            "gpt-6-astra",
            "sess-audio-native",
            &mut memo,
            &mut turns,
        )
        .unwrap_or_else(|e| panic!("unexpected refusal {}: {}", e.status, e.body));
        let native_json: Value = serde_json::from_slice(&native_plan.wire.payload).unwrap();
        assert_eq!(
            native_json["input"][0]["content"][0],
            json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="})
        );

        // Unsupported audio targets (Claude, Devin, xAI) refuse with HTTP 400 instead of dropping audio.
        for (acct, model) in [(claude_acct, "claude-opus-5-5"), (devin_acct, "swe-2"), (xai_acct, "grok-4.7")] {
            let err = run(Format::Chat, acct, model, &chat_audio).err().expect("must refuse audio");
            assert_eq!(err.status, 400, "{model}");
            assert!(err.body.to_string().contains("audio"), "{}", err.body);
        }

        // Mixed text + video_url refuses with HTTP 400.
        let chat_video = json!({
            "model": "gpt-6-astra",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "describe"},
                    {"type": "video_url", "video_url": {"url": "https://example.com/clip.mp4"}}
                ]
            }]
        });
        let err = run(Format::Chat, codex_oauth, "gpt-6-astra", &chat_video).err().expect("must refuse video");
        assert_eq!(err.status, 400);
        assert!(err.body.to_string().contains("video_url"), "{}", err.body);

        // Native Responses -> xAI also refuses input_audio with HTTP 400 (not bypassed by passthrough).
        let xai_native_err =
            run(Format::Responses, xai_acct, "grok-4.7", &native_audio).err().expect("xAI must refuse native audio");
        assert_eq!(xai_native_err.status, 400);
        assert!(xai_native_err.body.to_string().contains("audio"), "{}", xai_native_err.body);

        // Custom-base Codex API key does not receive inferred assistant `phase`, while official API key does.
        let custom_cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry {
                api_key: "sk-custom".into(),
                base_url: Some("https://azure-gateway.example.com/v1".into()),
                ..Default::default()
            }],
            meta_api_key: vec![crate::config::KeyEntry { api_key: "meta-key".into(), ..Default::default() }],
            kimi_api_key: vec![crate::config::KeyEntry { api_key: "kimi-key".into(), ..Default::default() }],
            ..Default::default()
        };
        let custom_app = App::new(custom_cfg.clone(), dir.join("custom-config.yaml"));
        let custom_all = custom_app.pool.all();
        let codex_custom = custom_all.iter().find(|a| a.provider == Provider::Codex).unwrap();
        let meta_acct = custom_all.iter().find(|a| a.provider == Provider::Meta).unwrap();
        let kimi_acct = custom_all.iter().find(|a| a.provider == Provider::Kimi).unwrap();
        let chat_replay = json!({
            "model": "gpt-6-astra",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
                {"role": "user", "content": "next"}
            ]
        });
        let official_phase_json: Value = serde_json::from_slice(
            &run(Format::Chat, codex_key, "gpt-6-astra", &chat_replay)
                .unwrap_or_else(|e| panic!("unexpected refusal {}: {}", e.status, e.body))
                .wire
                .payload,
        )
        .unwrap();
        assert_eq!(official_phase_json["input"][1]["phase"], "final_answer");
        let custom_phase_json: Value = serde_json::from_slice(
            &run(Format::Chat, codex_custom, "gpt-6-astra", &chat_replay)
                .unwrap_or_else(|e| panic!("unexpected refusal {}: {}", e.status, e.body))
                .wire
                .payload,
        )
        .unwrap();
        assert!(custom_phase_json["input"][1].get("phase").is_none());

        // Nested custom tools in namespace / additional_tools disable passthrough on xAI, Meta and Kimi.
        let nested_custom = json!({
            "model": "grok-4.7",
            "tools": [{
                "type": "namespace",
                "name": "editor",
                "tools": [{"type": "custom", "name": "apply_patch", "description": "patch"}]
            }],
            "input": [{"type": "message", "role": "user", "content": "hi"}]
        });
        let add_tools = json!({
            "model": "muse-spark-1.3",
            "input": [
                {"type": "additional_tools", "tools": [{"type": "function", "name": "ping", "parameters": {"type": "object"}}]},
                {"type": "message", "role": "user", "content": "hi"}
            ]
        });
        for (acct, model, payload) in [
            (xai_acct, "grok-4.7", &nested_custom),
            (meta_acct, "muse-spark-1.3", &add_tools),
            (kimi_acct, "kimi-k3", &add_tools),
        ] {
            let requested_cache = crate::cache::Requested::of(payload);
            let raw_bytes = bytes::Bytes::from(payload.to_string());
            let lazy = crate::lazy_json::LazyBody::parse(raw_bytes).unwrap();
            let shape = attempt_shape(
                &PlanInput {
                    format: Format::Responses,
                    body: Cow::Owned(lazy.project(|k| matches!(k, "model" | "tools" | "previous_response_id"))),
                    raw_body: Some(&lazy),
                    headers: &headers,
                    stream: false,
                    model,
                    suffix: None,
                    cfg: &cfg,
                    requested_cache: &requested_cache,
                    cache_key: None,
                    cache_scope: "none",
                    residency: false,
                    advisor_owners: None,
                    ag_signatures: None,
                },
                acct,
            )
            .unwrap_or_else(|e| panic!("unexpected refusal {}: {}", e.status, e.body));
            assert!(!shape.passthrough, "{model} must translate nested custom / additional_tools");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ambiguous_upstream_status_helpers_and_html_sanitization() {
        assert!(ambiguous_upstream_status(504));
        assert!(ambiguous_upstream_status(524));
        for status in [400, 408, 429, 500, 502, 503, 522, 529] {
            assert!(!ambiguous_upstream_status(status), "status {status} must not be ambiguous");
        }

        // Overload and soft-failure classification must never fire on 504/524.
        let empty = reqwest::header::HeaderMap::new();
        for status in [504, 524] {
            assert!(!overloaded(status, r#"{"error":{"type":"overloaded_error"}}"#));
            assert!(soft_failure(Provider::Claude, status, &empty, "overloaded_error").is_none());
            assert!(!protection_refused(Provider::Codex, status, "response protection is unavailable"));
            assert!(!group_moves_on(&Reply::Error(status, json!({"error":{"message":"timeout"}}))));
        }
        assert!(overloaded(529, ""));
        assert!(overloaded(503, "overloaded_error"));
        assert!(soft_failure(Provider::Codex, 503, &empty, "").is_some());
        assert!(soft_failure(Provider::Claude, 529, &empty, "").is_some());
        for status in [429, 503, 522, 529] {
            assert!(group_moves_on(&Reply::Error(status, json!({"error":{"message":"retryable"}}))), "{status}");
        }

        let clean = ambiguous_upstream_message(524, "<html>outcome unknown</html>");
        assert!(!clean.contains("<html>"));
        let (_, clean) = ambiguous_upstream_error(
            Format::Chat,
            504,
            r#"{"error":{"message":"timeout"},"__fusebox_retry_after":1}"#,
            true,
        );
        assert!(retry_after_of(&clean).is_none());
        // Cloudflare HTML 524 and nginx HTML 504 never forward raw HTML.
        let cf_html = "<!DOCTYPE html>\n<!--[if lt IE 7]><html><head><title>api.example.com | 524: A timeout occurred</title></head><body><h1>Error 524</h1></body></html>";
        let (msg_524, body_524) = ambiguous_upstream_error(Format::Chat, 524, cf_html, true);
        assert!(msg_524.contains("HTTP 524") && msg_524.contains("outcome unknown"), "{msg_524}");
        assert!(!msg_524.contains("<!DOCTYPE") && !msg_524.contains("<html") && !msg_524.contains("<title"));
        assert_eq!(body_524["error"]["code"], 524);
        assert_eq!(body_524["error"]["message"], msg_524);

        let nginx_html = "<html><head><title>504 Gateway Time-out</title></head><body>504</body></html>";
        let (msg_504_html, body_504_html) = ambiguous_upstream_error(Format::Claude, 504, nginx_html, true);
        assert!(msg_504_html.contains("HTTP 504") && msg_504_html.contains("outcome unknown"), "{msg_504_html}");
        assert!(!msg_504_html.contains("<html"));
        assert_eq!(body_504_html["error"]["message"], msg_504_html);

        // JSON 524 makes unknown outcome clear while keeping the short non-HTML upstream detail.
        let (msg_524_json, _) =
            ambiguous_upstream_error(Format::Chat, 524, r#"{"error":{"message":"mock gateway timeout"}}"#, true);
        assert!(msg_524_json.contains("outcome unknown") && msg_524_json.contains("mock gateway timeout"));

        // Clean structured JSON 504 preserves the upstream's message, while HTML wrapped in JSON is replaced.
        let (msg_504_json, body_504_json) =
            ambiguous_upstream_error(Format::Chat, 504, r#"{"error":{"message":"generation still running"}}"#, true);
        assert_eq!(msg_504_json, "generation still running");
        assert_eq!(body_504_json["error"]["message"], "generation still running");

        let (msg_504_wrapped_html, _) = ambiguous_upstream_error(
            Format::Chat,
            504,
            r#"{"error":{"message":"<!DOCTYPE html><html>504</html>"}}"#,
            true,
        );
        assert!(msg_504_wrapped_html.contains("outcome unknown") && !msg_504_wrapped_html.contains("<html"));

        // SSE parsers preserve 524 across Responses (numeric & string code), Chat, and Claude.
        let mut resp_parser = formats::parser(Format::Responses);
        let mut out = Vec::new();
        let ev = json!({"type":"error","error":{"code":"524","message":"edge timeout"}});
        resp_parser.feed_event(None, "", Some(&ev), &mut out);
        assert!(matches!(out.last(), Some(Event::Error { status: 524, .. })), "{out:?}");

        let mut chat_parser = formats::parser(Format::Chat);
        out.clear();
        let ev = json!({"error":{"status":524,"message":"edge timeout"}});
        chat_parser.feed_event(None, "", Some(&ev), &mut out);
        assert!(matches!(out.last(), Some(Event::Error { status: 524, .. })), "{out:?}");

        let mut gemini_parser = formats::parser(Format::Gemini);
        out.clear();
        let ev = json!({"error":{"status":"GATEWAY_TIMEOUT", "code":"524","message":"edge timeout"}});
        gemini_parser.feed_event(None, "", Some(&ev), &mut out);
        assert!(matches!(out.last(), Some(Event::Error { status: 524, .. })), "{out:?}");

        let mut claude_parser = formats::parser(Format::Claude);
        out.clear();
        let ev = json!({"type":"error","error":{"code":500,"type":"overloaded_error","message":"busy"}});
        claude_parser.feed_event(None, "", Some(&ev), &mut out);
        assert!(matches!(out.last(), Some(Event::Error { status: 529, .. })), "{out:?}");
        out.clear();
        let ev = json!({"type":"error","status":"524","error":{"type":"overloaded_error","message":"edge timeout"}});
        claude_parser.feed_event(None, "", Some(&ev), &mut out);
        assert!(matches!(out.last(), Some(Event::Error { status: 524, .. })), "{out:?}");
    }
}
