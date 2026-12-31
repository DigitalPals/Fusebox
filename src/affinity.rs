//! Shared coding-session assignments. Only identifiers and account ids are persisted;
//! conversation input stays in a bounded, process-local continuation cache.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use axum::http::HeaderMap;
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::accounts::{Account, Only, PROVIDERS, Pick, Pool, Provider};
use crate::config::{Config, RebindOn, Routing};
use crate::ir::Format;

mod persistence;
use persistence::Persistence;

const MAX_SESSIONS: usize = 10_000;
const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_RESPONSES: usize = 1_000;
/// Recent assignments count immediately, including the gaps between coding turns.
const LOAD_IDLE_SECONDS: i64 = 5 * 60;
/// For display only: a session quiet for longer than the load window, waiting on its
/// user or a long tool run, is still going on. Routing never reads this.
const ONGOING_IDLE_SECONDS: i64 = 30 * 60;
/// Session source for a client that sent no session id: the conversation's first user message.
pub const INFERRED_SOURCE: &str = "conversation_start";

fn digest(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    hex::encode(h.finalize())
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim).filter(|s| !s.is_empty())
}

fn identifier(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty() && s.len() <= 1024)
}

/// The internal scope header. Authentication middleware overwrites it (and strips
/// [`LEGACY_SCOPE_HEADER`]), including for query-string keys.
pub const SCOPE_HEADER: &str = "x-fusebox-client-scope";
/// The scope header's name before the rename to Fusebox.
pub const LEGACY_SCOPE_HEADER: &str = "x-cliproxy-client-scope";

/// A header sent under its Fusebox name or its pre-rename `x-cliproxy-*` name; the new name wins.
pub fn renamed_header<'a>(headers: &'a HeaderMap, name: &str, legacy: &str) -> Option<&'a str> {
    header(headers, name).or_else(|| header(headers, legacy))
}

/// True when the client asks to end its session (`x-fusebox-session-end: true`).
pub fn ends_session(headers: &HeaderMap) -> bool {
    renamed_header(headers, "x-fusebox-session-end", "x-cliproxy-session-end") == Some("true")
}

pub fn client_scope(headers: &HeaderMap) -> String {
    if let Some(scope) = renamed_header(headers, SCOPE_HEADER, LEGACY_SCOPE_HEADER) {
        return scope.to_string();
    }
    let key = header(headers, "authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .or_else(|| header(headers, "x-api-key"))
        .or_else(|| header(headers, "x-goog-api-key"))
        .unwrap_or("anonymous");
    digest(&["client", key])
}

pub fn scope_for_key(key: Option<&str>) -> String {
    digest(&["client", key.unwrap_or("anonymous")])
}

pub struct SessionIdentity {
    pub key: String,
    pub source: &'static str,
}

/// Explicit client-specific session headers, most specific first.
const PRIMARY_SESSION_HEADERS: &[&str] = &[
    "x-fusebox-session-id",
    // The same header before the rename to Fusebox.
    "x-cliproxy-session-id",
    "thread-id",
    "x-codex-thread-id",
    "session_id",
    "session-id",
    "x-claude-code-session-id",
    // OpenCode child sessions carry their own ID here and their parent's ID in
    // `x-session-id` / `x-session-affinity`, so this must rank above both.
    "x-opencode-session-id",
];

/// Generic HTTP session headers read after Claude's `metadata.user_id` and before
/// generic body fields. `x-client-request-id` is intentionally excluded because
/// Claude Code rotates it on every request.
const GENERIC_SESSION_HEADERS: &[&str] = &[
    "x-http-session-id",
    "x-session-id",
    "x-session-affinity",
    "x-slot-session-id",
    "x-conversation-id",
    "x-thread-id",
];

/// Read the original client request before provider translation or Claude cloaking.
/// The source identifies a field; the raw client identifier is never returned.
pub fn session_identity(headers: &HeaderMap, body: &Value) -> Option<SessionIdentity> {
    let claude_user = body["metadata"]["user_id"].as_str().unwrap_or_default();
    let claude_json: Value = serde_json::from_str(claude_user).unwrap_or(Value::Null);
    let (id, source) = PRIMARY_SESSION_HEADERS
        .iter()
        .copied()
        .find_map(|name| header(headers, name).filter(|s| s.len() <= 1024).map(|id| (id, name)))
        .or_else(|| identifier(&claude_json["session_id"]).map(|id| (id, "metadata.user_id.session_id")))
        .or_else(|| {
            claude_user
                .strip_prefix("user_")
                .filter(|s| s.contains("_account_"))?
                .rsplit_once("_session_")
                .map(|(_, s)| s)
                .filter(|s| !s.is_empty() && s.len() <= 1024)
                .map(|id| (id, "metadata.user_id"))
        })
        .or_else(|| {
            GENERIC_SESSION_HEADERS
                .iter()
                .copied()
                .find_map(|name| header(headers, name).filter(|s| s.len() <= 1024).map(|id| (id, name)))
        })
        .or_else(|| identifier(&body["metadata"]["session_id"]).map(|id| (id, "metadata.session_id")))
        .or_else(|| identifier(&body["metadata"]["thread_id"]).map(|id| (id, "metadata.thread_id")))
        .or_else(|| identifier(&body["conversation"]["id"]).map(|id| (id, "conversation.id")))
        .or_else(|| identifier(&body["conversation"]).map(|id| (id, "conversation")))
        .or_else(|| identifier(&body["prompt_cache_key"]).map(|id| (id, "prompt_cache_key")))?;
    Some(SessionIdentity { key: digest(&[&client_scope(headers), "session", id]), source })
}

/// The session a subagent, fork or Codex Guardian review was started from, for its first
/// request to join that session's account (`session-affinity-subagents`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParentSession {
    /// The parent's session key, as [`session_identity`] gives it for the parent's own
    /// requests: scoped to the same client, so no client ever finds another's sessions.
    pub key: Option<String>,
    /// Codex's approval reviewer (`x-openai-subagent: guardian`), which may ask a model of
    /// its own: it may join the parent's latest account whatever that served.
    pub guardian: bool,
}

/// Headers naming a parent session or thread, most specific first.
const PARENT_HEADERS: &[&str] = &[
    "x-fusebox-parent-session-id",
    "x-codex-parent-thread-id",
    "x-claude-code-parent-session-id",
    "x-parent-session-id",
    "x-parent-thread-id",
    "parent-session-id",
    "parent-thread-id",
];

/// Body fields naming a parent session, at the top level, in `metadata` or `client_metadata`.
const PARENT_FIELDS: &[&str] = &[
    "parent_session_id",
    "parentSessionId",
    "parent_thread_id",
    "parentThreadId",
    "forked_from_thread_id",
    "forked_from_id",
];

/// Whether a top-level body field is one [`parent_session`] reads (with `metadata`).
pub fn names_parent(key: &str) -> bool {
    key == "client_metadata" || PARENT_FIELDS.contains(&key)
}

/// Read a child session's link to its parent from the original client request, as
/// CLIProxyAPI does: explicit parent headers, Codex's turn metadata and its root
/// `session_id` beside a spawned thread's own `thread-id`, then body metadata.
pub fn parent_session(headers: &HeaderMap, body: &Value) -> Option<ParentSession> {
    let guardian = header(headers, "x-openai-subagent").is_some_and(|v| v.eq_ignore_ascii_case("guardian"));
    let turn: Value =
        header(headers, "x-codex-turn-metadata").and_then(|m| serde_json::from_str(m).ok()).unwrap_or(Value::Null);
    let claude: Value =
        body["metadata"]["user_id"].as_str().and_then(|u| serde_json::from_str(u).ok()).unwrap_or_default();
    let field = |object: &Value| PARENT_FIELDS.iter().find_map(|name| identifier(&object[*name]).map(str::to_string));
    let id = PARENT_HEADERS
        .iter()
        .find_map(|name| header(headers, name).filter(|s| s.len() <= 1024).map(str::to_string))
        .or_else(|| field(&turn))
        .or_else(|| identifier(&claude["parent_session_id"]).map(str::to_string))
        .or_else(|| [&body["metadata"], &body["client_metadata"], body].into_iter().find_map(field))
        .or_else(|| {
            // Codex names a spawned thread in `thread-id`, its root session in `session_id`.
            let thread = header(headers, "thread-id").or_else(|| header(headers, "x-codex-thread-id"))?;
            let root = header(headers, "session_id").or_else(|| header(headers, "session-id"))?;
            (thread != root && root.len() <= 1024).then(|| root.to_string())
        })
        .or_else(|| {
            // OpenCode child sessions send their own id in `x-opencode-session-id` and
            // their parent's id in `x-session-id` or `x-session-affinity`.
            let overridden = PRIMARY_SESSION_HEADERS
                .iter()
                .copied()
                .take_while(|name| *name != "x-opencode-session-id")
                .any(|name| header(headers, name).is_some_and(|s| s.len() <= 1024));
            if overridden {
                return None;
            }
            let child = header(headers, "x-opencode-session-id").filter(|s| s.len() <= 1024)?;
            let parent = ["x-session-id", "x-session-affinity"]
                .into_iter()
                .find_map(|name| header(headers, name).filter(|s| s.len() <= 1024 && *s != child))?;
            Some(parent.to_string())
        });
    let key = id.map(|id| digest(&[&client_scope(headers), "session", &id]));
    (key.is_some() || guardian).then_some(ParentSession { key, guardian })
}

/// Identify a request without a session id by the start of its conversation. Every turn
/// repeats the first user message, so a conversation's turns share an account and with
/// it the provider's prompt cache. Cache markers are ignored because clients move them
/// from turn to turn. Conversations that start identically simply share an account.
pub fn inferred_identity(headers: &HeaderMap, format: Format, body: &Value) -> Option<SessionIdentity> {
    let content = first_user_content(format, body)?;
    let mut hasher = Sha256::new();
    if !hash_content(content, &mut hasher) {
        return None;
    }
    Some(inferred_from_hash(headers, hasher))
}

pub fn inferred_lazy_identity(
    headers: &HeaderMap,
    format: Format,
    body: &crate::lazy_json::LazyBody,
) -> Option<SessionIdentity> {
    use crate::lazy_json::{array_items, object_field};
    let (key, content_key) = match format {
        Format::Responses => ("input", "content"),
        Format::Chat | Format::Claude => ("messages", "content"),
        Format::Gemini => ("contents", "parts"),
    };
    let Some(raw) = body.raw(key) else {
        return inferred_identity(headers, format, &body.project(|name| name == key));
    };
    let content = if format == Format::Responses && raw.starts_with('"') {
        raw
    } else {
        let user = array_items(raw).find(|item| {
            let role = object_field(item, "role");
            role == Some("\"user\"") || (format == Format::Gemini && matches!(role, None | Some("null")))
        })?;
        object_field(user, content_key)?
    };
    let mut hasher = Sha256::new();
    if let Some(text) = raw_text(content) {
        if text.is_empty() {
            return None;
        }
        hash_part(&mut hasher, text.as_bytes());
    } else if content.starts_with('[') {
        let mut fed = false;
        for part in array_items(content) {
            if let Some(text) = object_field(part, "text").and_then(raw_text) {
                hash_part(&mut hasher, text.as_bytes());
            } else if part.starts_with('{') {
                if part.contains("\"cache_control\"") || part.contains("\"prompt_cache_breakpoint\"") {
                    let part: Value = serde_json::from_str(part).expect("validated input");
                    hash_part(&mut hasher, &serde_json::to_vec(&WithoutCacheMarkers(&part)).unwrap_or_default());
                } else {
                    hash_part(&mut hasher, part.as_bytes());
                }
            } else {
                continue;
            }
            fed = true;
        }
        if !fed {
            return None;
        }
    } else {
        return None;
    }
    Some(inferred_from_hash(headers, hasher))
}

fn raw_text(text: &str) -> Option<std::borrow::Cow<'_, str>> {
    let literal = text.strip_prefix('"')?.strip_suffix('"')?;
    if literal.as_bytes().contains(&b'\\') {
        serde_json::from_str::<String>(text).ok().map(std::borrow::Cow::Owned)
    } else {
        Some(std::borrow::Cow::Borrowed(literal))
    }
}

fn hash_part(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn inferred_from_hash(headers: &HeaderMap, hasher: Sha256) -> SessionIdentity {
    let start = hex::encode(hasher.finalize());
    SessionIdentity { key: digest(&[&client_scope(headers), "conversation", &start]), source: INFERRED_SOURCE }
}

fn first_user_content(format: Format, body: &Value) -> Option<&Value> {
    let is_user = |m: &&Value| m["role"] == "user";
    match format {
        Format::Claude | Format::Chat => body["messages"].as_array()?.iter().find(is_user).map(|m| &m["content"]),
        Format::Responses => match &body["input"] {
            text @ Value::String(_) => Some(text),
            Value::Array(items) => items.iter().find(is_user).map(|m| &m["content"]),
            _ => None,
        },
        Format::Gemini => body["contents"]
            .as_array()?
            .iter()
            .find(|c| c["role"] == "user" || c["role"].is_null())
            .map(|c| &c["parts"]),
    }
}

/// Feed a message's text (and any other parts, without cache markers) to the hasher.
/// A plain string and a single text block hash the same. Returns whether anything was fed.
fn hash_content(content: &Value, hasher: &mut Sha256) -> bool {
    let mut feed = |bytes: &[u8]| hash_part(hasher, bytes);
    match content {
        Value::String(text) if !text.is_empty() => feed(text.as_bytes()),
        Value::Array(parts) => {
            let mut fed = false;
            for part in parts {
                match &part["text"] {
                    Value::String(text) => feed(text.as_bytes()),
                    _ if part.is_object() => {
                        feed(&serde_json::to_vec(&WithoutCacheMarkers(part)).unwrap_or_default());
                    }
                    _ => continue,
                }
                fed = true;
            }
            return fed;
        }
        _ => return false,
    }
    true
}

/// Serialize the same marker-free JSON as before without cloning potentially
/// large image/tool blocks. Reproduce Map::remove's swap removal order so
/// existing inferred session keys remain stable.
struct WithoutCacheMarkers<'a>(&'a Value);

impl Serialize for WithoutCacheMarkers<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self.0 {
            Value::Object(object) => {
                let mut fields: Vec<_> = object.iter().collect();
                for marker in ["cache_control", "prompt_cache_breakpoint"] {
                    if let Some(index) = fields.iter().position(|(key, _)| key.as_str() == marker) {
                        fields.swap_remove(index);
                    }
                }
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (key, value) in fields {
                    map.serialize_entry(key, &WithoutCacheMarkers(value))?;
                }
                map.end()
            }
            Value::Array(items) => serializer.collect_seq(items.iter().map(WithoutCacheMarkers)),
            value => value.serialize(serializer),
        }
    }
}

/// A provider cache key for a session: stable per session, never the session key itself.
/// Shaped like the UUIDs Codex sends as its own `prompt_cache_key`.
pub fn prompt_cache_key(session: &str) -> String {
    let d = digest(&["prompt-cache-key", session]);
    format!("{}-{}-{}-{}-{}", &d[..8], &d[8..12], &d[12..16], &d[16..20], &d[20..32])
}

pub fn session_key(headers: &HeaderMap, body: &Value) -> Option<String> {
    session_identity(headers, body).map(|identity| identity.key)
}

pub fn connection_key(headers: &HeaderMap, id: &str) -> String {
    digest(&[&client_scope(headers), "connection", id])
}

// Keep a subscription across model changes within a provider, while respecting
// explicit account prefixes and intentional switches to another provider.
fn route_scope(pool: &Pool, model: &str, only: Option<&Only>) -> String {
    match only {
        Some(Only::Prefix(p)) => format!("prefix:{}", p.to_ascii_lowercase()),
        Some(Only::Provider(p)) => format!("provider:{}", p.as_str()),
        None => {
            let vendor = |name: &str| {
                PROVIDERS
                    .iter()
                    .find(|p| {
                        !matches!(p, Provider::Antigravity | Provider::Devin | Provider::Compat) && p.family(name)
                    })
                    .copied()
            };
            vendor(model)
                .or_else(|| {
                    pool.all().iter().find_map(|a| pool.resolve_account(a, model, None).and_then(|m| vendor(&m)))
                })
                .map(|p| format!("provider:{}", p.as_str()))
                .unwrap_or_else(|| format!("model:{}", model.to_ascii_lowercase()))
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Binding {
    #[serde(default)]
    session: String,
    account: String,
    last_seen: i64,
    /// Made for a client without a session id; expires sooner and is evicted first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    inferred: bool,
    /// Names this one assignment while the process runs: a session that moves, even back to
    /// the same account, gets another. Never saved, so a restart renames them all.
    #[serde(skip, default = "assignment_id")]
    id: u64,
}

fn assignment_id() -> u64 {
    rand::random()
}

/// Immutable shared history segments. Incremental native WebSocket turns append
/// only their delta; deep copies and full serialization happen only for fallback.
#[derive(Clone)]
pub struct History {
    tail: Option<Arc<HistorySegment>>,
    len: usize,
    bytes: usize,
    depth: usize,
}

impl Default for History {
    fn default() -> Self {
        Self { tail: None, len: 0, bytes: 2, depth: 0 }
    }
}

struct HistorySegment {
    previous: Option<Arc<HistorySegment>>,
    items: Items,
}

enum Items {
    Values(Vec<Value>),
    /// A validated compact input or output array, parsed only on replay. Arrays
    /// built from Values are encoded here only if the round trip is lossless.
    Json(bytes::Bytes),
    /// A single string input as sent, expanded into one user message on replay.
    InputText(bytes::Bytes),
}

impl From<Vec<Value>> for History {
    fn from(items: Vec<Value>) -> Self {
        let mut history = Self::default();
        history.extend(items);
        history
    }
}

impl History {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn extend(&mut self, items: Vec<Value>) {
        if items.is_empty() {
            return;
        }
        let size = history_size(&items, &[], MAX_RESPONSE_BYTES).unwrap_or(MAX_RESPONSE_BYTES + 1);
        let len = items.len();
        self.append(Items::Values(items), len, size);
    }

    fn extend_raw(&mut self, json: bytes::Bytes, len: usize) {
        if len > 0 {
            let size = json.len().min(MAX_RESPONSE_BYTES + 1);
            self.append(Items::Json(json), len, size);
        }
    }

    fn append(&mut self, items: Items, len: usize, size: usize) {
        // Array brackets are shared; the joining comma is needed only when nonempty.
        let bytes = if self.len == 0 { size } else { self.bytes.saturating_add(size.saturating_sub(1)) };
        if self.depth >= 1024 {
            let values = self.to_values();
            self.tail = Some(Arc::new(HistorySegment { previous: None, items: Items::Values(values) }));
            self.depth = 1;
        }
        self.len += len;
        self.bytes = bytes;
        self.depth += 1;
        self.tail = Some(Arc::new(HistorySegment { previous: self.tail.take(), items }));
    }

    pub fn of_lazy_input(body: &crate::lazy_json::LazyBody) -> Self {
        if let Some((json, len)) = body.raw_array("input") {
            let mut history = Self::default();
            history.extend_raw(json, len);
            return history;
        }
        if let Some(text) = body.raw_string("input") {
            // Compact length of the existing string-to-message expansion.
            let size =
                br#"[{"type":"message","role":"user","content":[{"type":"input_text","text":}]}]"#.len() + text.len();
            let mut history = Self::default();
            history.append(Items::InputText(text), 1, size.min(MAX_RESPONSE_BYTES + 1));
            return history;
        }
        Self::of_input(&body.project(|key| key == "input"))
    }

    /// The history a request's own input starts, as `From<input_items(body)>` gives.
    /// An input array is kept as the JSON it serializes to rather than copied: its
    /// exact size comes with it, and most turns never continue from it, so it is
    /// parsed only when one does.
    pub fn of_input(body: &Value) -> Self {
        if let Value::Array(items) = &body["input"]
            && !items.is_empty()
            && !items.iter().any(has_float)
            && let Ok(json) = serde_json::to_vec(items)
        {
            let size = if json.len() > MAX_RESPONSE_BYTES { MAX_RESPONSE_BYTES + 1 } else { json.len() };
            return Self {
                tail: Some(Arc::new(HistorySegment { previous: None, items: Items::Json(json.into()) })),
                len: items.len(),
                bytes: size,
                depth: 1,
            };
        }
        Self::from(input_items(body))
    }

    pub fn to_values(&self) -> Vec<Value> {
        let mut segments = Vec::with_capacity(self.depth);
        let mut next = self.tail.as_deref();
        while let Some(segment) = next {
            segments.push(segment);
            next = segment.previous.as_deref();
        }
        let mut values = Vec::with_capacity(self.len);
        for segment in segments.into_iter().rev() {
            match &segment.items {
                Items::Values(items) => values.extend(items.iter().cloned()),
                // Written by `serde_json` from values it parses back unchanged.
                Items::Json(json) => values.extend(serde_json::from_slice::<Vec<Value>>(json).unwrap_or_default()),
                Items::InputText(json) => {
                    let text: String = serde_json::from_slice(json).expect("validated input text");
                    values.push(text_input(&text));
                }
            }
        }
        values
    }
}

/// Whether a value holds a floating-point number anywhere, which JSON text need not
/// give back bit for bit.
fn has_float(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.is_f64(),
        Value::Array(items) => items.iter().any(has_float),
        Value::Object(map) => map.values().any(has_float),
        _ => false,
    }
}

struct Conversation {
    session: String,
    input: History,
    bytes: usize,
    last_seen: i64,
}

#[derive(Default)]
struct Registry {
    bindings: HashMap<String, Binding>,
    responses: HashMap<String, Conversation>,
    history_bytes: usize,
    dirty: bool,
    last_flush: i64,
    active: HashMap<String, usize>,
    /// When the request path last pruned; it prunes at most every few seconds.
    last_prune: i64,
    /// Binding keys per owner, for releasing a lease without scanning every binding.
    /// Kept current as bindings are added and removed; rebuilt only when invalidated,
    /// or when the number of bindings changed without it (tests edit `bindings` directly).
    by_session: HashMap<String, Vec<String>>,
    indexed: Option<usize>,
}

/// Takes `key` out of `owner`'s entry in the owner index.
fn unindex(by_session: &mut HashMap<String, Vec<String>>, owner: &str, key: &str) {
    if let Some(keys) = by_session.get_mut(owner) {
        keys.retain(|k| k != key);
        if keys.is_empty() {
            by_session.remove(owner);
        }
    }
}

/// How often the request path sweeps expired assignments. The binding a request
/// looks up is always checked exactly; the sweep only frees memory.
const PRUNE_EVERY_SECONDS: i64 = 5;

impl Registry {
    fn ensure_index(&mut self) {
        if self.indexed != Some(self.bindings.len()) {
            self.by_session.clear();
            for (key, b) in &self.bindings {
                self.by_session.entry(b.session.clone()).or_default().push(key.clone());
            }
            self.indexed = Some(self.bindings.len());
        }
    }

    fn session_keys(&mut self, owner: &str) -> Vec<String> {
        self.ensure_index();
        self.by_session.get(owner).cloned().unwrap_or_default()
    }

    fn invalidate_index(&mut self) {
        self.indexed = None;
    }

    /// Adds or replaces a binding, keeping the owner index current.
    fn insert_binding(&mut self, key: String, binding: Binding) -> Option<Binding> {
        if self.indexed != Some(self.bindings.len()) {
            self.indexed = None;
            return self.bindings.insert(key, binding);
        }
        let owner = binding.session.clone();
        let previous = self.bindings.insert(key.clone(), binding);
        match &previous {
            Some(old) if old.session == owner => {}
            Some(old) => {
                unindex(&mut self.by_session, &old.session, &key);
                self.by_session.entry(owner).or_default().push(key);
            }
            None => self.by_session.entry(owner).or_default().push(key),
        }
        self.indexed = Some(self.bindings.len());
        previous
    }

    /// Removes a binding, keeping the owner index current.
    fn remove_binding(&mut self, key: &str) -> Option<Binding> {
        let current = self.indexed == Some(self.bindings.len());
        let removed = self.bindings.remove(key);
        match &removed {
            Some(b) if current => {
                unindex(&mut self.by_session, &b.session, key);
                self.indexed = Some(self.bindings.len());
            }
            Some(_) => self.indexed = None,
            None => {}
        }
        removed
    }

    /// The sessions assigned to `account`, by owner digest.
    fn assigned(&self, account: &str) -> HashMap<String, Assigned> {
        let mut out: HashMap<String, Assigned> = HashMap::new();
        for (key, b) in self.bindings.iter().filter(|(_, b)| b.account == account) {
            let owner = if b.session.is_empty() { key } else { &b.session };
            let entry = out.entry(owner.clone()).or_default();
            entry.keys.push(key.clone());
            entry.ids.push(b.id);
            entry.last_seen = entry.last_seen.max(b.last_seen);
        }
        out
    }

    fn account_load(&self, cfg: &Config) -> HashMap<String, usize> {
        if !weighs_session_load(cfg) {
            return HashMap::new();
        }
        self.recent_sessions(cfg.session_affinity_idle_seconds)
    }

    /// Sessions per account seen in the last few minutes or with a call in flight.
    fn recent_sessions(&self, idle: u64) -> HashMap<String, usize> {
        let mut load = HashMap::new();
        let cutoff = Utc::now().timestamp() - LOAD_IDLE_SECONDS.min(idle.min(i64::MAX as u64) as i64);
        let mut seen = HashSet::new();
        for (key, b) in &self.bindings {
            let session = if b.session.is_empty() { key.as_str() } else { b.session.as_str() };
            if (b.last_seen > cutoff || self.active.contains_key(session)) && seen.insert((&b.account, session)) {
                *load.entry(b.account.clone()).or_insert(0) += 1;
            }
        }
        load
    }
}

impl Registry {
    /// Per account, in one pass: sessions in the load window (as `recent_sessions`) and
    /// sessions still going on (seen within `ONGOING_IDLE_SECONDS`). Calls in flight
    /// count in both.
    fn session_counts(&self, idle: u64) -> HashMap<String, (usize, usize)> {
        let idle = idle.min(i64::MAX as u64) as i64;
        let now = Utc::now().timestamp();
        let (recent, ongoing) = (now - LOAD_IDLE_SECONDS.min(idle), now - ONGOING_IDLE_SECONDS.min(idle));
        let mut latest: HashMap<(&str, &str), i64> = HashMap::new();
        for (key, b) in &self.bindings {
            let session = if b.session.is_empty() { key.as_str() } else { b.session.as_str() };
            let seen = if self.active.contains_key(session) { i64::MAX } else { b.last_seen };
            let entry = latest.entry((b.account.as_str(), session)).or_insert(i64::MIN);
            *entry = (*entry).max(seen);
        }
        let mut counts: HashMap<String, (usize, usize)> = HashMap::new();
        for ((account, _), seen) in latest.into_iter().filter(|(_, seen)| *seen > ongoing) {
            let count = counts.entry(account.to_string()).or_default();
            count.0 += usize::from(seen > recent);
            count.1 += 1;
        }
        counts
    }
}

fn weighs_session_load(cfg: &Config) -> bool {
    cfg.routing == Routing::SmartQuota && cfg.session_affinity
}

pub struct Sessions {
    registry: Arc<Mutex<Registry>>,
    persistence: Option<Persistence>,
    provider_sessions: crate::provider_sessions::Sessions,
}

/// Keep an assignment alive until a call (including its response stream) ends.
pub struct Lease {
    sessions: Arc<Sessions>,
    session: String,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut registry = self.sessions.registry.lock();
        if let Some(count) = registry.active.get_mut(&self.session) {
            *count -= 1;
            if *count == 0 {
                registry.active.remove(&self.session);
            }
        }
        let now = Utc::now().timestamp();
        registry.ensure_index();
        let Registry { by_session, bindings, .. } = &mut *registry;
        if let Some(keys) = by_session.get(&self.session) {
            for key in keys {
                if let Some(binding) = bindings.get_mut(key)
                    && binding.session == self.session
                {
                    binding.last_seen = now;
                }
            }
        }
        registry.dirty = true;
    }
}

/// A session assignment, as the dashboard lists it.
pub struct Pinned {
    pub owner: String,
    pub last_seen: i64,
    pub active: bool,
    /// Names exactly the assignments listed here, for [`Sessions::release`].
    pub assignment: String,
}

/// What [`Sessions::release`] did with the assignments it was given.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Released {
    /// Sessions that left the account.
    pub released: usize,
    /// How many of those have a call in flight, which finishes where it is.
    pub active: usize,
    /// Sessions left alone: moved, reassigned, ended or expired since they were listed.
    pub changed: usize,
}

/// One session's assignments on an account (one per provider or prefix it uses there).
#[derive(Default)]
struct Assigned {
    keys: Vec<String>,
    ids: Vec<u64>,
    last_seen: i64,
}

impl Assigned {
    fn name(&mut self) -> String {
        self.ids.sort_unstable();
        self.ids.iter().map(|id| format!("{id:016x}")).collect::<Vec<_>>().join("-")
    }
}

/// How an assignment names its session: request logs carry the session key, assignments this.
pub fn owner_of(session: &str) -> String {
    digest(&["owner", session])
}

pub type Selection = Result<(Arc<Account>, String), (u16, String)>;

#[derive(Clone)]
pub struct Selected {
    pub account: Arc<Account>,
    pub model: String,
    pub strategy: Routing,
    pub reason: &'static str,
    pub previous_account: Option<String>,
}

fn selection(pick: Pick, model: &str) -> Selection {
    match pick {
        Pick::Ok(a, m) => Ok((a, m)),
        Pick::Cooling(t) => Err((
            429,
            format!(
                "all accounts for {model} are rate limited; next available in {}s",
                (t - Utc::now()).num_seconds().max(1)
            ),
        )),
        Pick::None => Err((404, format!("no available account serves model `{model}`"))),
    }
}

/// When a session's own account is back, if only a pause keeps the session away from it.
/// Accounts the caller ruled out (already tried, wrong residency) don't count.
fn paused_until(acct: &Account, model: &str, exclude: &[String]) -> Option<chrono::DateTime<Utc>> {
    (!exclude.contains(&acct.id)).then(|| acct.cooling_until(model)).flatten()
}

/// Why a session kept on its account (`never`) can't be served by it now. Clients read
/// it, so it never names the account: a label is often its owner's email.
fn kept_away(model: &str, status: u16, why: &str) -> (u16, String) {
    (
        status,
        format!(
            "this session's account {why}, and session-affinity-rebind-on: never keeps the session on it ({model})"
        ),
    )
}

/// The answer for a session kept on its account (`never`) while that account sits out:
/// a 429 saying when it is back, or, for an account this request already tried, its error.
fn pinned_wait(acct: &Account, model: &str, exclude: &[String]) -> (u16, String) {
    match paused_until(acct, model, exclude) {
        Some(until) => (
            429,
            format!(
                "this session's account for {model} is rate limited; session-affinity-rebind-on: never keeps the session on it; next available in {}s",
                (until - Utc::now()).num_seconds().max(1)
            ),
        ),
        None => kept_away(model, 503, "can't take this request now"),
    }
}

/// A session leaving its paused account with no other account free waits for that
/// account (a 429 with the wait), rather than hearing that nothing serves the model.
fn or_paused(pick: Pick, paused: Option<chrono::DateTime<Utc>>) -> Pick {
    match (pick, paused) {
        (Pick::None, Some(until)) => Pick::Cooling(until),
        (Pick::Cooling(other), Some(until)) => Pick::Cooling(other.min(until)),
        (pick, _) => pick,
    }
}

impl Sessions {
    pub fn hold(self: &Arc<Self>, session: &str, idle: u64) -> Lease {
        let session = digest(&["owner", session]);
        let mut registry = self.registry.lock();
        // The full sweep runs every few seconds; this session's own assignments are
        // checked now, before the call in flight keeps them alive.
        Self::prune_due(&mut registry, idle);
        Self::expire_owner(&mut registry, &session, idle);
        *registry.active.entry(session.clone()).or_default() += 1;
        Lease { sessions: self.clone(), session }
    }

    pub fn end(&self, session: &str) {
        self.provider_sessions.end(session);
        let owner = digest(&["owner", session]);
        let mut registry = self.registry.lock();
        registry.bindings.retain(|_, b| b.session != owner);
        registry.invalidate_index();
        registry.responses.retain(|_, c| c.session != session);
        registry.history_bytes = registry.responses.values().map(|c| c.bytes).sum();
        registry.dirty = true;
        self.schedule_save();
    }
    pub fn load(auth_dir: &Path, idle: u64) -> Self {
        let path = auth_dir.join(".routing-sessions.state");
        let mut registry = Registry::default();
        match std::fs::read(&path) {
            Ok(data) => match serde_json::from_slice(&data) {
                Ok(bindings) => {
                    registry.bindings = bindings;
                    registry.invalidate_index();
                }
                Err(e) => tracing::warn!(path = %path.display(), "session assignments could not be read: {e}"),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(path = %path.display(), "session assignments could not be read: {e}"),
        }
        let registry = Arc::new(Mutex::new(registry));
        let persistence = Persistence::new(registry.clone(), path);
        let sessions = Self { registry, persistence, provider_sessions: Default::default() };
        sessions.prune(idle);
        sessions
    }

    #[cfg(test)]
    pub fn memory() -> Self {
        Self {
            registry: Arc::new(Mutex::new(Registry::default())),
            persistence: None,
            provider_sessions: Default::default(),
        }
    }

    /// The only account this session can return to under its rebind policy.
    /// Read the binding without assigning or extending it on an error path.
    pub(crate) fn kept_account(
        &self,
        pool: &Pool,
        cfg: &Config,
        model: &str,
        session: &str,
        only: Option<&Only>,
    ) -> Option<String> {
        if !cfg.session_affinity {
            return None;
        }
        let key = digest(&[session, &route_scope(pool, model, only)]);
        let registry = self.registry.lock();
        let binding = registry.bindings.get(&key)?;
        if Self::expired(&registry, binding, cfg.session_affinity_idle_seconds) {
            return None;
        }
        let account = pool.get(&binding.account)?;
        let upstream = pool.resolve_account(&account, model, only);
        (cfg.rebind_on(model, upstream.as_deref()) == RebindOn::Never).then(|| binding.account.clone())
    }

    /// Provider-visible identity follows only the current account stint. It is
    /// never restored from a previous process or conflated with cache routing.
    pub fn provider_session(&self, conversation: Option<&str>, account: &Account, idle: u64) -> String {
        self.provider_sessions.get(conversation, account, idle)
    }

    #[cfg(test)]
    pub fn pick(
        &self,
        pool: &Pool,
        cfg: &Config,
        model: &str,
        session: Option<&str>,
        exclude: &[String],
        only: Option<&Only>,
    ) -> Selection {
        self.pick_with_reason(pool, cfg, model, session, exclude, only)
            .map(|selected| (selected.account, selected.model))
    }

    /// Capture the routing reason while selecting under one lock. Concurrent calls
    /// cannot create competing assignments or report a stale migration decision.
    pub fn pick_with_reason(
        &self,
        pool: &Pool,
        cfg: &Config,
        model: &str,
        session: Option<&str>,
        exclude: &[String],
        only: Option<&Only>,
    ) -> Result<Selected, (u16, String)> {
        self.pick_session(pool, cfg, model, session, false, exclude, only)
    }

    /// [`Self::pick_with_reason`], recording whether a new assignment's session was inferred.
    #[allow(clippy::too_many_arguments)]
    pub fn pick_session(
        &self,
        pool: &Pool,
        cfg: &Config,
        model: &str,
        session: Option<&str>,
        inferred: bool,
        exclude: &[String],
        only: Option<&Only>,
    ) -> Result<Selected, (u16, String)> {
        self.pick_session_with_context(pool, cfg, model, session, inferred, exclude, only, None, None, true)
    }

    /// `codex_client`: the caller is a native Codex client, which decides which of a Sign in
    /// with ChatGPT account's holds keep it away ([`Account::held_out_for`]).
    #[allow(clippy::too_many_arguments)]
    pub fn pick_session_with_context(
        &self,
        pool: &Pool,
        cfg: &Config,
        model: &str,
        session: Option<&str>,
        inferred: bool,
        exclude: &[String],
        only: Option<&Only>,
        context: Option<&crate::latency::Context>,
        parent: Option<&ParentSession>,
        codex_client: bool,
    ) -> Result<Selected, (u16, String)> {
        let Some(session) = session.filter(|_| cfg.session_affinity) else {
            let (account, model) =
                selection(self.pick_unbound(pool, cfg, model, exclude, None, only, codex_client), model)?;
            return Ok(Selected {
                account,
                model,
                strategy: cfg.routing,
                reason: if cfg.session_affinity { "missing_session" } else { "affinity_disabled" },
                previous_account: None,
            });
        };
        let key = digest(&[session, &route_scope(pool, model, only)]);
        let mut registry = self.registry.lock();
        Self::prune_due(&mut registry, cfg.session_affinity_idle_seconds);
        // The sweep runs every few seconds; this request's own assignment is checked now.
        if registry.bindings.get(&key).is_some_and(|b| Self::expired(&registry, b, cfg.session_affinity_idle_seconds)) {
            registry.remove_binding(&key);
            registry.dirty = true;
        }
        let mut excluded = exclude.to_vec();
        // Why an existing assignment has to move, if it does.
        let mut moving: Option<&'static str> = None;
        let mut paused = None;
        if let Some(binding) = registry.bindings.get_mut(&key) {
            binding.last_seen = Utc::now().timestamp();
            let assigned = pool.get(&binding.account);
            let upstream = assigned.as_ref().and_then(|acct| pool.resolve_account(acct, model, only));
            // `never` keeps the session on its account: what keeps that account away is the
            // answer, and the binding stays. Only a removed account lets the session go.
            let never = cfg.rebind_on(model, upstream.as_deref()) == RebindOn::Never;
            match (&assigned, upstream) {
                (None, _) => moving = Some("account_removed"),
                // Waiting for a sign-in is out of rotation the way disabled is.
                (Some(acct), _) if acct.state.lock().disabled || acct.held_out_for(codex_client) => {
                    if never {
                        return Err(kept_away(model, 503, "is switched off or waiting for a sign-in"));
                    }
                    moving = Some("account_disabled")
                }
                (Some(_), None) => {
                    if never {
                        return Err(kept_away(model, 404, "doesn't serve this model"));
                    }
                    moving = Some("model_unavailable")
                }
                (Some(acct), Some(_)) if acct.exhausted_until(model).is_some() => {
                    if never {
                        return Err(pinned_wait(acct, model, exclude));
                    }
                    moving = Some("quota_exhausted");
                    paused = paused_until(acct, model, exclude);
                }
                (Some(acct), Some(upstream)) => {
                    if acct.cooling_until(model).is_none() && !excluded.contains(&acct.id) {
                        registry.dirty = true;
                        return Ok(Selected {
                            account: acct.clone(),
                            model: upstream,
                            strategy: cfg.routing,
                            reason: "session_reused",
                            previous_account: None,
                        });
                    }
                    if never {
                        return Err(pinned_wait(acct, model, exclude));
                    }
                    let assigned_id = acct.id.clone();
                    let paused_here = paused_until(acct, model, exclude);
                    if !excluded.contains(&assigned_id) {
                        excluded.push(assigned_id.clone());
                    }
                    if cfg.rebind_on(model, Some(&upstream)) == RebindOn::Any {
                        // `any`: the account that answers instead keeps the session.
                        moving = Some("account_unavailable");
                        paused = paused_here;
                    } else {
                        // A rate limit or failed attempt is temporary: serve this request from
                        // another account but keep the assignment, so the session comes back
                        // (and finds its prompt cache) once its subscription recovers.
                        let load = registry.account_load(cfg);
                        let pick = pool.pick_for_caller(model, &excluded, cfg, None, only, &load, None, codex_client);
                        let (account, model) = selection(or_paused(pick, paused_here), model)?;
                        return Ok(Selected {
                            account,
                            model,
                            strategy: cfg.routing,
                            reason: "temporary_detour",
                            previous_account: Some(assigned_id),
                        });
                    }
                }
            }
            if let Some(acct) = &assigned
                && !excluded.contains(&acct.id)
            {
                excluded.push(acct.id.clone());
            }
        } else if registry.bindings.len() >= MAX_SESSIONS {
            // Make room by forgetting the longest-idle assignment with nothing in flight,
            // inferred ones first: an explicit session id is the stronger claim.
            let oldest = registry
                .bindings
                .iter()
                .filter(|(_, b)| !registry.active.contains_key(&b.session))
                .min_by_key(|(_, b)| (!b.inferred, b.last_seen))
                .map(|(k, _)| k.clone());
            match oldest {
                Some(oldest) => {
                    registry.remove_binding(&oldest);
                }
                // Every assignment is in use: route this request on its own rather than fail it.
                None => {
                    let load = registry.account_load(cfg);
                    let pick = pool.pick_for_caller(model, exclude, cfg, None, only, &load, None, codex_client);
                    let (account, model) = selection(pick, model)?;
                    return Ok(Selected {
                        account,
                        model,
                        strategy: cfg.routing,
                        reason: "missing_session",
                        previous_account: None,
                    });
                }
            }
        }
        // A new subagent starts where its parent is, for the parent's prompt cache.
        let inherited = parent.filter(|_| moving.is_none() && cfg.session_affinity_subagents).and_then(|parent| {
            Self::parent_account(&mut registry, pool, cfg, model, only, &excluded, session, parent, codex_client)
        });
        let (acct, upstream) = match inherited.clone() {
            Some(found) => found,
            None => {
                let pick = pool.pick_for_caller(
                    model,
                    &excluded,
                    cfg,
                    None,
                    only,
                    &registry.account_load(cfg),
                    context.filter(|_| moving.is_none() && exclude.is_empty()),
                    codex_client,
                );
                selection(or_paused(pick, paused), model)?
            }
        };
        if inherited.is_some() {
            tracing::info!(account = %acct.id, "subagent session joined its parent session's account");
        }
        let previous = registry.insert_binding(
            key,
            Binding {
                session: digest(&["owner", session]),
                account: acct.id.clone(),
                last_seen: Utc::now().timestamp(),
                inferred,
                id: assignment_id(),
            },
        );
        if let Some(old) = &previous {
            tracing::info!(from = %old.account, to = %acct.id, reason = moving.unwrap_or("quota_exhausted"), "session moved to another account");
        }
        registry.dirty = true;
        self.schedule_save();
        let new_reason = if crate::banked_resets::priority_expiry(&acct, &upstream, cfg).is_some() {
            "expiring_reset"
        } else {
            "new_session"
        };
        let reason = match (&previous, &inherited) {
            (Some(_), _) => moving.unwrap_or("quota_exhausted"),
            (None, Some(_)) => "parent_session",
            (None, None) => new_reason,
        };
        Ok(Selected {
            account: acct,
            model: upstream,
            strategy: cfg.routing,
            reason,
            previous_account: previous.map(|binding| binding.account),
        })
    }

    /// The account a new child session joins: its parent's, when that serves `model`
    /// and could take the request now. A Guardian review may follow the parent's latest
    /// account under any model it serves. Read-only: the parent's assignment is neither
    /// refreshed nor changed.
    #[allow(clippy::too_many_arguments)]
    fn parent_account(
        registry: &mut Registry,
        pool: &Pool,
        cfg: &Config,
        model: &str,
        only: Option<&Only>,
        excluded: &[String],
        session: &str,
        parent: &ParentSession,
        codex_client: bool,
    ) -> Option<(Arc<Account>, String)> {
        // A Guardian review sent under its parent's own session id follows that session.
        let parent_key = parent.key.as_deref().or(parent.guardian.then_some(session))?;
        let idle = cfg.session_affinity_idle_seconds;
        let usable = |registry: &Registry, binding: &Binding| -> Option<(Arc<Account>, String)> {
            if Self::expired(registry, binding, idle) {
                return None;
            }
            let acct = pool.get(&binding.account)?;
            if excluded.contains(&acct.id)
                || acct.state.lock().disabled
                || acct.held_out_for(codex_client)
                || acct.cooling_until(model).is_some()
                || acct.at_capacity(cfg)
            {
                return None;
            }
            let upstream = pool.resolve_account(&acct, model, only)?;
            Some((acct, upstream))
        };
        if parent_key != session {
            let same_route = digest(&[parent_key, &route_scope(pool, model, only)]);
            if let Some(found) = registry.bindings.get(&same_route).and_then(|b| usable(registry, b)) {
                return Some(found);
            }
        }
        if !parent.guardian {
            return None;
        }
        let owner = owner_of(parent_key);
        let mut bindings: Vec<Binding> =
            registry.session_keys(&owner).iter().filter_map(|k| registry.bindings.get(k).cloned()).collect();
        bindings.sort_by_key(|b| std::cmp::Reverse(b.last_seen));
        bindings.iter().find_map(|b| usable(registry, b))
    }

    pub fn prune(&self, idle: u64) {
        let mut registry = self.registry.lock();
        Self::prune_locked(&mut registry, idle);
    }

    /// Sessions per account that smart balancing counts right now (empty for other strategies).
    pub fn account_load(&self, cfg: &Config) -> HashMap<String, usize> {
        self.registry.lock().account_load(cfg)
    }

    /// Per account, whatever the routing strategy: sessions seen in the last few minutes
    /// (the dashboard's live sessions) and sessions seen in the last half hour, both
    /// counting calls in flight.
    pub fn session_counts(&self, idle: u64) -> HashMap<String, (usize, usize)> {
        self.registry.lock().session_counts(idle)
    }

    /// Sessions currently assigned to `account`: their owner digest (see [`owner_of`]),
    /// when one was last seen, and whether a call is in flight. Most recent first.
    pub fn pinned(&self, account: &str, idle: u64) -> Vec<Pinned> {
        let mut registry = self.registry.lock();
        Self::prune_locked(&mut registry, idle);
        let mut out: Vec<Pinned> = registry
            .assigned(account)
            .into_iter()
            .map(|(owner, mut assigned)| Pinned {
                last_seen: assigned.last_seen,
                active: registry.active.contains_key(&owner),
                assignment: assigned.name(),
                owner,
            })
            .collect();
        out.sort_by_key(|p| std::cmp::Reverse(p.last_seen));
        out
    }

    /// Frees sessions from `account`, so each one's next request picks an account again.
    /// `assignments` are the [`Pinned::assignment`]s the caller saw: a session that moved or
    /// was assigned again since then is left alone. Unlike [`Self::end`] the session goes on:
    /// calls in flight finish on this account, and its stored responses, provider session and
    /// assignments on other accounts stay.
    pub fn release(&self, account: &str, assignments: &HashSet<String>, idle: u64) -> Released {
        let mut registry = self.registry.lock();
        Self::prune_locked(&mut registry, idle);
        let mut out = Released::default();
        for (owner, mut assigned) in registry.assigned(account) {
            if !assignments.contains(&assigned.name()) {
                continue;
            }
            for key in &assigned.keys {
                registry.remove_binding(key);
            }
            out.released += 1;
            out.active += usize::from(registry.active.contains_key(&owner));
        }
        out.changed = assignments.len() - out.released;
        if out.released > 0 {
            registry.dirty = true;
            self.schedule_save();
        }
        out
    }

    /// Retries and requests without affinity still respect the reserve and current load.
    #[allow(clippy::too_many_arguments)]
    pub fn pick_unbound(
        &self,
        pool: &Pool,
        cfg: &Config,
        model: &str,
        exclude: &[String],
        pinned: Option<&str>,
        only: Option<&Only>,
        codex_client: bool,
    ) -> Pick {
        // Only smart quota balancing weighs session load; other strategies skip the registry.
        let load = if weighs_session_load(cfg) { self.registry.lock().account_load(cfg) } else { HashMap::new() };
        pool.pick_for_caller(model, exclude, cfg, pinned, only, &load, None, codex_client)
    }

    fn cutoff(idle: u64) -> i64 {
        // Account affinity has its own configured lifetime. Provider cache entries
        // may survive for 12 or 24 hours, so an inferred identity must not impose
        // an unrelated one-hour expiry on an otherwise reusable assignment.
        Utc::now().timestamp().saturating_sub(idle.clamp(1, i64::MAX as u64) as i64)
    }

    fn expired(registry: &Registry, b: &Binding, idle: u64) -> bool {
        b.last_seen <= Self::cutoff(idle) && !registry.active.contains_key(&b.session)
    }

    /// The request path's sweep: at most every few seconds.
    fn prune_due(registry: &mut Registry, idle: u64) {
        let now = Utc::now().timestamp();
        if now - registry.last_prune >= PRUNE_EVERY_SECONDS {
            registry.last_prune = now;
            Self::prune_locked(registry, idle);
        }
    }

    /// Drops `owner`'s expired assignments as a full sweep would, before a call in
    /// flight keeps them alive. Other owners' wait for the periodic sweep: their own
    /// lookups check expiry exactly.
    fn expire_owner(registry: &mut Registry, owner: &str, idle: u64) {
        if registry.active.contains_key(owner) {
            return;
        }
        let cutoff = Self::cutoff(idle);
        let mut removed = false;
        for key in registry.session_keys(owner) {
            if registry.bindings.get(&key).is_some_and(|b| b.session == owner && b.last_seen <= cutoff) {
                registry.remove_binding(&key);
                removed = true;
            }
        }
        if removed {
            registry.dirty = true;
        }
    }

    fn prune_locked(registry: &mut Registry, idle: u64) {
        let cutoff = Self::cutoff(idle);
        let count = registry.bindings.len();
        let current = registry.indexed == Some(count);
        let Registry { bindings, active, by_session, .. } = &mut *registry;
        bindings.retain(|key, b| {
            let keep = b.last_seen > cutoff || active.contains_key(&b.session);
            if !keep && current {
                unindex(by_session, &b.session, key);
            }
            keep
        });
        if count != registry.bindings.len() {
            registry.dirty = true;
            registry.indexed = current.then_some(registry.bindings.len());
        }
        let responses = registry.responses.len();
        registry.responses.retain(|_, c| c.last_seen > cutoff);
        if responses != registry.responses.len() {
            registry.history_bytes = registry.responses.values().map(|c| c.bytes).sum();
        }
    }

    pub fn flush(&self, idle: u64) {
        let mut registry = self.registry.lock();
        Self::prune_locked(&mut registry, idle);
        if Utc::now().timestamp() - registry.last_flush >= 30 {
            drop(registry);
            self.schedule_save();
        }
    }

    #[cfg(test)]
    pub fn save(&self) {
        if let Some(writer) = &self.persistence {
            let _ = writer.flush().blocking_recv();
        }
    }

    /// Wait for the serial writer without blocking an async request worker.
    pub async fn save_async(&self) {
        if let Some(writer) = &self.persistence {
            let _ = writer.flush().await;
        }
    }

    /// New assignments and migrations reach disk before the client sees output.
    /// Activity timestamps on an existing assignment use the periodic flush.
    pub async fn persist_selection(&self, selected: &Selected) {
        if let Some(durable) = self.begin_persist(selected) {
            let _ = durable.await;
        }
    }

    /// Starts writing a selection that must be durable and returns its completion,
    /// so the caller can contact the provider meanwhile and wait before replying.
    pub fn begin_persist(&self, selected: &Selected) -> Option<tokio::sync::oneshot::Receiver<()>> {
        let writer = self.persistence.as_ref()?;
        if matches!(
            selected.reason,
            "new_session"
                | "quota_exhausted"
                | "account_removed"
                | "account_disabled"
                | "model_unavailable"
                | "account_unavailable"
                | "parent_session"
        ) {
            Some(writer.flush())
        } else if matches!(selected.reason, "session_reused" | "temporary_detour") {
            writer.pending_write()
        } else {
            None
        }
    }

    fn schedule_save(&self) {
        if let Some(writer) = &self.persistence {
            writer.schedule();
        }
    }

    pub fn previous(&self, headers: &HeaderMap, id: &str, session: Option<&str>) -> Option<(String, History)> {
        let key = digest(&[&client_scope(headers), "response", id]);
        let (session, input) = {
            let mut registry = self.registry.lock();
            let previous = registry.responses.get_mut(&key)?;
            if session.is_some_and(|s| s != previous.session) {
                return None;
            }
            previous.last_seen = Utc::now().timestamp();
            (previous.session.clone(), previous.input.clone())
        };
        Some((session, input))
    }

    /// `previous` without refreshing the stored response's last use, for inspection.
    pub fn peek_previous(&self, headers: &HeaderMap, id: &str, session: Option<&str>) -> Option<(String, History)> {
        let key = digest(&[&client_scope(headers), "response", id]);
        let registry = self.registry.lock();
        let previous = registry.responses.get(&key)?;
        if session.is_some_and(|s| s != previous.session) {
            return None;
        }
        Some((previous.session.clone(), previous.input.clone()))
    }

    /// Takes the input by value: the caller's copy becomes the stored history.
    pub fn remember(&self, headers: &HeaderMap, session: &str, response: &Value, full_input: impl Into<History>) {
        let Some(id) = response["id"].as_str() else {
            return;
        };
        let Some(output) = response["output"].as_array() else {
            return;
        };
        let mut input = full_input.into();
        input.extend(output.iter().cloned().map(replayable_output).collect());
        self.remember_history(headers, session, id, input);
    }

    pub fn remember_raw(
        &self,
        headers: &HeaderMap,
        session: &str,
        id: &str,
        output: bytes::Bytes,
        len: usize,
        mut input: History,
    ) {
        input.extend_raw(output, len);
        self.remember_history(headers, session, id, input);
    }

    fn remember_history(&self, headers: &HeaderMap, session: &str, id: &str, input: History) {
        let bytes = input.bytes;
        if bytes > MAX_RESPONSE_BYTES {
            return;
        }
        let key = digest(&[&client_scope(headers), "response", id]);
        let mut registry = self.registry.lock();
        if let Some(old) = registry.responses.remove(&key) {
            registry.history_bytes -= old.bytes;
        }
        while registry.responses.len() >= MAX_RESPONSES || registry.history_bytes + bytes > MAX_HISTORY_BYTES {
            let Some(oldest) = registry.responses.iter().min_by_key(|(_, c)| c.last_seen).map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(old) = registry.responses.remove(&oldest) {
                registry.history_bytes -= old.bytes;
            }
        }
        registry.history_bytes += bytes;
        registry
            .responses
            .insert(key, Conversation { session: session.into(), input, bytes, last_seen: Utc::now().timestamp() });
    }
}

/// An output item as it is replayed for the next turn. Codex tags its output with a
/// `content_token_count` that is output-only, so it is left out of the replayed copy,
/// with its parent object if nothing else is left in it.
fn replayable_output(mut item: Value) -> Value {
    const PARENT: &str = "internal_chat_message_metadata_passthrough";
    if let Some(metadata) = item.get_mut(PARENT).and_then(Value::as_object_mut)
        && metadata.remove("content_token_count").is_some()
        && metadata.is_empty()
        && let Some(item) = item.as_object_mut()
    {
        item.remove(PARENT);
    }
    item
}

/// Count the exact serialized array size, stopping at the entry limit before
/// copying the history or allocating a second, serialized conversation.
fn history_size(input: &[Value], output: &[Value], limit: usize) -> Option<usize> {
    struct History<'a>(&'a [Value], &'a [Value]);
    impl Serialize for History<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq;
            let mut seq = serializer.serialize_seq(Some(self.0.len() + self.1.len()))?;
            for value in self.0.iter().chain(self.1) {
                seq.serialize_element(value)?;
            }
            seq.end()
        }
    }
    crate::json_size::serialized_size(&History(input, output), limit).ok()
}

/// Some Codex backends omit output from the final event after streaming it.
pub fn complete_output(response: &mut Value, aggregate: &crate::ir::Aggregate) {
    if response["output"].as_array().is_none_or(|items| items.is_empty()) {
        let rebuilt = crate::formats::responses::render_full(
            aggregate,
            response["model"].as_str().unwrap_or_default(),
            &crate::ir::Request::default(),
        );
        response["output"] = rebuilt["output"].clone();
    }
}

pub fn input_items(body: &Value) -> Vec<Value> {
    match &body["input"] {
        Value::String(s) => vec![text_input(s)],
        Value::Array(items) => items.clone(),
        _ => vec![],
    }
}

fn text_input(text: &str) -> Value {
    serde_json::json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{KeyEntry, Routing};
    use chrono::Duration;
    use serde_json::json;

    #[test]
    fn lazy_affinity_matches_materialized_prompt_and_replay() {
        for (format, value) in [
            (Format::Responses, json!({"input":"a large prompt — ".repeat(512)})),
            (
                Format::Responses,
                json!({"input":[
                    {"role":"developer","content":"skip me"},
                    {"role":"user","content":[{"type":"input_text","text":"escaped\\nquote \""}]},
                    {"role":"assistant","content":[]}
                ]}),
            ),
            (
                Format::Claude,
                json!({"messages":[{"role":"user","content":[
                    {"type":"text","text":"a"},
                    {"type":"image","source":{"data":"some image"},"cache_control":{"type":"ephemeral"}}
                ]}]}),
            ),
            (Format::Gemini, json!({"contents":[{"parts":[{"inlineData":{"data":"image"}},{"text":"a"}]}]})),
        ] {
            let raw = crate::lazy_json::LazyBody::parse(serde_json::to_vec(&value).unwrap().into()).unwrap();
            let headers = HeaderMap::new();
            let old = inferred_identity(&headers, format, &value).map(|id| id.key);
            let new = inferred_lazy_identity(&headers, format, &raw).map(|id| id.key);
            assert_eq!(old, new);
            if format == Format::Responses {
                let old = History::of_input(&value);
                let new = History::of_lazy_input(&raw);
                assert_eq!(old.to_values(), new.to_values());
                assert_eq!((old.len, old.bytes), (new.len, new.bytes));
            }
        }
    }

    fn config(routing: Routing) -> Config {
        Config {
            auth_dir: "/nonexistent".into(),
            routing,
            codex_api_key: ["a", "b"].map(|key| KeyEntry { api_key: key.into(), ..Default::default() }).to_vec(),
            ..Default::default()
        }
    }

    fn smart_pool() -> (Config, Pool) {
        let cfg = config(Routing::SmartQuota);
        let pool = Pool::default();
        pool.reload(&cfg);
        let now = Utc::now();
        for (a, days) in pool.all().iter().zip([3, 5]) {
            a.state.lock().quota = crate::quota::Quota {
                windows: vec![
                    crate::quota::Window {
                        name: "5h".into(),
                        used: 0.0,
                        resets_at: Some(now + Duration::hours(4)),
                        model: None,
                    },
                    crate::quota::Window {
                        name: "week".into(),
                        used: 30.0,
                        resets_at: Some(now + Duration::days(days)),
                        model: None,
                    },
                ],
                updated_at: Some(now),
                ..Default::default()
            };
        }
        (cfg, pool)
    }

    #[test]
    fn smart_reserve_protects_existing_sessions_and_never_blocks_available_quota() {
        let (cfg, pool) = smart_pool();
        let sessions = Sessions::memory();
        let pick = |task| sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some(task), &[], None).unwrap().0;
        let accounts = pool.all();
        let a = pick("first");
        assert_eq!(a.id, accounts[0].id);
        a.state.lock().quota.windows[0].used = 71.0; // 29% left
        let b = pick("second");
        assert_eq!(b.id, accounts[1].id);
        assert_eq!(pick("first").id, a.id); // reserve never evicts a pinned session
        b.state.lock().quota.windows[0].used = 90.0;
        assert_eq!(pick("third").id, a.id); // all below reserve: use the best available account
        a.state.lock().quota.windows[0].used = 100.0;
        assert_eq!(pick("first").id, b.id); // genuine exhaustion migrates
        a.state.lock().quota.windows[0].used = 0.0;
        assert_eq!(pick("first").id, b.id); // recovery does not disrupt the replacement
    }

    #[test]
    fn smart_reserve_admits_idle_accounts_and_releases_after_completion_or_inactivity() {
        for window in [0, 1] {
            let (cfg, pool) = smart_pool();
            let accounts = pool.all();
            accounts[0].state.lock().quota.windows[window].used = if window == 0 { 80.0 } else { 96.0 };
            let sessions = Arc::new(Sessions::memory());
            let pick = |task| sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some(task), &[], None).unwrap().0;
            assert_eq!(pick("first").id, accounts[0].id); // idle account can consume its reserve
            assert_eq!(pick("second").id, accounts[1].id); // protect the first session from new work
            assert_eq!(pick("first").id, accounts[0].id); // the existing session keeps its cache

            let lease = sessions.hold("first", cfg.session_affinity_idle_seconds);
            sessions
                .registry
                .lock()
                .bindings
                .values_mut()
                .filter(|b| b.account == accounts[0].id)
                .for_each(|b| b.last_seen -= LOAD_IDLE_SECONDS + 1);
            assert_eq!(pick("while-streaming").id, accounts[1].id); // long streams remain active
            drop(lease);
            sessions.end("first");
            assert_eq!(pick("after-completion").id, accounts[0].id); // explicit completion releases the reserve
            assert_eq!(pick("after-admission").id, accounts[1].id);

            sessions
                .registry
                .lock()
                .bindings
                .values_mut()
                .filter(|b| b.account == accounts[0].id)
                .for_each(|b| b.last_seen -= LOAD_IDLE_SECONDS + 1);
            assert_eq!(pick("after-inactivity").id, accounts[0].id); // old pins do not reserve quota
            assert_eq!(pick("after-completion").id, accounts[0].id); // the older affinity survives inactivity

            let unbound = Sessions::memory();
            let request = crate::accounts::RequestLoad::new(&accounts[0]);
            assert_eq!(unbound.pick(&pool, &cfg, "gpt-6.1-sol", None, &[], None).unwrap().0.id, accounts[1].id);
            drop(request);
            assert_eq!(unbound.pick(&pool, &cfg, "gpt-6.1-sol", None, &[], None).unwrap().0.id, accounts[0].id);
        }
    }

    #[test]
    fn smart_reserve_boundaries_unknown_quota_and_expired_windows() {
        let (mut cfg, pool) = smart_pool();
        let accounts = pool.all();
        let _request = crate::accounts::RequestLoad::new(&accounts[0]);
        let pick = |cfg: &Config| {
            Sessions::memory().pick(&pool, cfg, "gpt-6.1-sol", Some("new"), &[], None).unwrap().0.id.clone()
        };
        accounts[0].state.lock().quota.windows[0].used = 61.0;
        accounts[1].state.lock().quota.windows[0].used = 60.0;
        cfg.five_hour_reserve_percent = 40;
        assert_eq!(pick(&cfg), accounts[1].id);
        cfg.five_hour_reserve_percent = 0;
        assert_eq!(pick(&cfg), accounts[0].id);
        cfg.five_hour_reserve_percent = 30;
        accounts[0].state.lock().quota.windows[0].used = 70.0;
        accounts[1].state.lock().quota.windows[0].used = 70.0;
        assert_eq!(pick(&cfg), accounts[0].id); // exactly the reserve remains eligible
        accounts[0].state.lock().quota.windows.remove(0);
        assert_eq!(pick(&cfg), accounts[0].id); // no five-hour reserve is invented for missing data
        accounts[1].state.lock().quota.windows.remove(0);
        assert_eq!(pick(&cfg), accounts[0].id); // both unknown: renewal priority still works
        accounts[0].state.lock().quota.windows.push(crate::quota::Window {
            name: "5h".into(),
            used: 100.0,
            resets_at: Some(Utc::now() - Duration::seconds(1)),
            model: None,
        });
        assert_eq!(pick(&cfg), accounts[0].id); // elapsed window is available again
        cfg.five_hour_reserve_percent = 100;
        assert_eq!(pick(&cfg), accounts[0].id);
    }

    #[test]
    fn simultaneous_smart_assignments_pack_the_earliest_healthy_week() {
        let (cfg, pool) = smart_pool();
        let sessions = Sessions::memory();
        let assign = |sessions: &Sessions| {
            let barrier = std::sync::Barrier::new(24);
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..24)
                    .map(|i| {
                        let (cfg, pool, barrier) = (&cfg, &pool, &barrier);
                        scope.spawn(move || {
                            let task = format!("parallel-{i}");
                            barrier.wait();
                            let account = sessions.pick(pool, cfg, "gpt-6.1-sol", Some(&task), &[], None).unwrap().0;
                            (task, account.id.clone())
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
            })
        };
        let assignments = assign(&sessions);
        let accounts = pool.all();
        let early = assignments.iter().filter(|(_, id)| *id == accounts[0].id).count();
        assert_eq!(early, assignments.len(), "session count must not outweigh the earlier reset");
        accounts[0].state.lock().quota.windows[1].used = 96.0;
        assert_eq!(
            sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("after-draining"), &[], None).unwrap().0.id,
            accounts[1].id
        );
        for (task, id) in assignments {
            assert_eq!(sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some(&task), &[], None).unwrap().0.id, id);
        }
        let idle = Sessions::memory();
        let assignments = assign(&idle);
        assert_eq!(
            assignments.iter().filter(|(_, id)| *id == accounts[0].id).count(),
            1,
            "one new session may drain an idle reserve; later assignments must protect it"
        );
    }

    #[test]
    fn smart_routing_respects_model_specific_quota_through_an_alias() {
        let cfg = Config {
            routing: Routing::SmartQuota,
            auth_dir: "/nonexistent".into(),
            claude_api_key: ["a", "b"]
                .map(|key| KeyEntry {
                    api_key: key.into(),
                    models: vec![crate::config::ModelAlias {
                        name: "claude-opus-5-5".into(),
                        alias: Some("coding".into()),
                    }],
                    ..Default::default()
                })
                .to_vec(),
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::memory();
        let pick = |task| sessions.pick(&pool, &cfg, "coding", Some(task), &[], None).unwrap().0;
        let a = pick("existing");
        a.state.lock().quota.windows.push(crate::quota::Window {
            name: "week opus".into(),
            used: 100.0,
            resets_at: Some(Utc::now() + Duration::days(1)),
            model: Some("opus".into()),
        });
        assert_ne!(pick("new").id, a.id);
        assert_ne!(pick("existing").id, a.id);
    }

    #[test]
    fn smart_session_load_deduplicates_scopes_and_releases_idle_or_ended_work() {
        let (mut cfg, pool) = smart_pool();
        let sessions = Arc::new(Sessions::memory());
        let a = sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap().0;
        {
            let mut registry = sessions.registry.lock();
            let binding = registry.bindings.values().next().unwrap().clone();
            registry.bindings.insert("another-route-scope".into(), binding);
            assert_eq!(registry.account_load(&cfg)[&a.id], 1);
            registry.bindings.values_mut().for_each(|b| b.last_seen -= LOAD_IDLE_SECONDS + 1);
            assert!(registry.account_load(&cfg).is_empty());
        }
        let lease = sessions.hold("task", cfg.session_affinity_idle_seconds);
        assert_eq!(sessions.registry.lock().account_load(&cfg)[&a.id], 1); // long-running stream
        cfg.session_affinity = false;
        assert!(sessions.registry.lock().account_load(&cfg).is_empty());
        cfg.session_affinity = true;
        drop(lease);
        assert_eq!(sessions.registry.lock().account_load(&cfg)[&a.id], 1); // recent after completion
        sessions.end("task");
        assert!(sessions.registry.lock().account_load(&cfg).is_empty());
    }

    #[test]
    fn live_and_ongoing_sessions_count_for_every_strategy_until_idle() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Arc::new(Sessions::memory());
        let a = sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap().0;
        let idle = cfg.session_affinity_idle_seconds;
        assert!(sessions.account_load(&cfg).is_empty()); // routing does not weigh it
        assert_eq!(sessions.session_counts(idle)[&a.id], (1, 1));
        let age = |seconds| sessions.registry.lock().bindings.values_mut().for_each(|b| b.last_seen -= seconds);
        age(LOAD_IDLE_SECONDS + 1);
        // Quiet past the load window: no longer live, still going on.
        assert_eq!(sessions.session_counts(idle)[&a.id], (0, 1));
        let lease = sessions.hold("task", idle);
        assert_eq!(sessions.session_counts(idle)[&a.id], (1, 1)); // long-running stream
        drop(lease);
        age(ONGOING_IDLE_SECONDS);
        assert!(sessions.session_counts(idle).is_empty());
        // A shorter affinity expiry bounds both windows.
        let b = sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("other"), &[], None).unwrap().0;
        sessions.registry.lock().bindings.values_mut().for_each(|b| b.last_seen -= 120);
        assert_eq!(sessions.session_counts(60).get(&b.id), None);
        assert_eq!(sessions.session_counts(idle)[&b.id], (1, 1));
        sessions.end("task");
    }

    #[test]
    fn all_strategies_pin_and_keep_the_replacement_after_recovery() {
        for routing in [Routing::LeastUsed, Routing::SmartQuota, Routing::RoundRobin, Routing::FillFirst] {
            let cfg = config(routing);
            let pool = Pool::default();
            pool.reload(&cfg);
            let sessions = Sessions::memory();
            let pick = || sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap().0;
            let a = pick();
            for _ in 0..5 {
                assert_eq!(pick().id, a.id);
            }
            // A model change inside the same provider also preserves the subscription.
            assert_eq!(sessions.pick(&pool, &cfg, "gpt-6-astra", Some("task"), &[], None).unwrap().0.id, a.id);
            a.exhaust("gpt-6.1-sol", Utc::now() + Duration::minutes(5), "quota exhausted");
            let b = pick();
            assert_ne!(a.id, b.id);
            a.state.lock().quota_cooldowns.clear();
            a.state.lock().cooldowns.clear();
            assert_eq!(pick().id, b.id);
        }
    }

    #[test]
    fn routing_metadata_distinguishes_assignment_reuse_and_quota_migration() {
        for routing in [Routing::LeastUsed, Routing::SmartQuota, Routing::RoundRobin, Routing::FillFirst] {
            let cfg = config(routing);
            let pool = Pool::default();
            pool.reload(&cfg);
            let sessions = Sessions::memory();
            let pick = || sessions.pick_with_reason(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap();
            let first = pick();
            assert_eq!(first.reason, "new_session");
            assert_eq!(first.strategy, routing);
            assert_eq!(first.model, "gpt-6.1-sol");
            assert!(first.previous_account.is_none());

            let reused = pick();
            assert_eq!(reused.reason, "session_reused");
            assert_eq!(reused.account.id, first.account.id);
            assert!(reused.previous_account.is_none());

            first.account.exhaust("gpt-6.1-sol", Utc::now() + Duration::minutes(5), "quota exhausted");
            let migrated = pick();
            assert_eq!(migrated.reason, "quota_exhausted");
            assert_eq!(migrated.strategy, routing);
            assert_eq!(migrated.previous_account.as_deref(), Some(first.account.id.as_str()));
            assert_ne!(migrated.account.id, first.account.id);

            let next = pick();
            assert_eq!(next.reason, "session_reused");
            assert_eq!(next.account.id, migrated.account.id);
            assert!(next.previous_account.is_none());
        }
    }

    #[test]
    fn routing_metadata_explains_why_per_request_selection_is_used() {
        for (enabled, session, reason) in [
            (true, None, "missing_session"),
            (false, None, "affinity_disabled"),
            (false, Some("task"), "affinity_disabled"),
        ] {
            let cfg = Config { session_affinity: enabled, ..config(Routing::RoundRobin) };
            let pool = Pool::default();
            pool.reload(&cfg);
            let sessions = Sessions::memory();
            let pick = || sessions.pick_with_reason(&pool, &cfg, "gpt-6.1-sol", session, &[], None).unwrap();
            let first = pick();
            let second = pick();
            assert_eq!(first.reason, reason);
            assert_eq!(second.reason, reason);
            assert_eq!(first.strategy, Routing::RoundRobin);
            assert_ne!(first.account.id, second.account.id);
            assert!(first.previous_account.is_none());
            assert!(second.previous_account.is_none());
            assert!(sessions.registry.lock().bindings.is_empty());
        }
    }

    #[test]
    fn a_session_whose_only_account_is_paused_waits_for_it() {
        let cfg = Config {
            codex_api_key: vec![KeyEntry { api_key: "only".into(), ..Default::default() }],
            ..config(Routing::RoundRobin)
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::memory();
        let pick = |session: &str, exclude: &[String]| {
            sessions.pick_with_reason(&pool, &cfg, "gpt-6.1-sol", Some(session), exclude, None)
        };
        let wait = |result: Result<Selected, (u16, String)>| match result {
            Err((429, message)) => message.rsplit(' ').next().unwrap().trim_end_matches('s').parse::<i64>().unwrap(),
            Err(other) => panic!("expected a wait, got {other:?}"),
            Ok(selected) => panic!("expected a wait, got {}", selected.account.id),
        };
        let a = pick("task", &[]).unwrap().account;
        // A rate limit: the session hears when its account is back, as a new session does,
        // not that no account serves the model.
        a.rate_limit("gpt-6.1-sol", Utc::now() + Duration::seconds(120), "429: slow down");
        assert!((100..=120).contains(&wait(pick("task", &[]))));
        assert!((100..=120).contains(&wait(pick("new-task", &[]))));
        // An account this request already tried answers with its own upstream error instead.
        assert!(matches!(pick("task", std::slice::from_ref(&a.id)), Err((404, _))));
        a.state.lock().cooldowns.clear();
        let back = pick("task", &[]).unwrap();
        assert_eq!((back.account.id.as_str(), back.reason), (a.id.as_str(), "session_reused"));
        // A spent quota waits for its reset and keeps the assignment too.
        a.exhaust("gpt-6.1-sol", Utc::now() + Duration::hours(3), "spent");
        assert!((10_700..=10_800).contains(&wait(pick("task", &[]))));
        a.state.lock().quota_cooldowns.clear();
        assert_eq!(pick("task", &[]).unwrap().reason, "session_reused");

        // With other accounts paused too, the earliest return counts.
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::memory();
        let assigned = sessions.pick_with_reason(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap().account;
        let other = pool.all().into_iter().find(|a| a.id != assigned.id).unwrap();
        assigned.rate_limit("gpt-6.1-sol", Utc::now() + Duration::seconds(60), "429: slow down");
        other.rate_limit("gpt-6.1-sol", Utc::now() + Duration::seconds(300), "429: slow down");
        assert!((40..=60).contains(&wait(sessions.pick_with_reason(
            &pool,
            &cfg,
            "gpt-6.1-sol",
            Some("task"),
            &[],
            None
        ))));
    }

    #[test]
    fn temporary_cooldowns_detour_and_disabled_accounts_move_the_session() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::memory();
        let pick = || sessions.pick_with_reason(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap();
        let a = pick().account;
        // A rate limit serves the request elsewhere but keeps the assignment.
        a.cool(None, Utc::now() + Duration::seconds(60), "temporary");
        let detour = pick();
        assert_eq!(detour.reason, "temporary_detour");
        assert_ne!(detour.account.id, a.id);
        assert_eq!(detour.previous_account.as_deref(), Some(a.id.as_str()));
        a.state.lock().cooldowns.clear();
        assert_eq!(pick().account.id, a.id);
        // So does a failed attempt within one request.
        let retry = sessions
            .pick_with_reason(&pool, &cfg, "gpt-6.1-sol", Some("task"), std::slice::from_ref(&a.id), None)
            .unwrap();
        assert_eq!(retry.reason, "temporary_detour");
        assert_eq!(pick().account.id, a.id);
        // Disabling the account moves the session for good.
        a.state.lock().disabled = true;
        let moved = pick();
        assert_eq!(moved.reason, "account_disabled");
        assert_ne!(moved.account.id, a.id);
        a.state.lock().disabled = false;
        assert_eq!(pick().account.id, moved.account.id);
    }

    #[test]
    fn inferred_sessions_follow_the_first_user_message_across_turns_and_formats() {
        let client = |key: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
            headers
        };
        let headers = client("first");
        let key = |format, body: Value| inferred_identity(&headers, format, &body).map(|i| i.key);
        // Responses: a string, a text block and a later turn all start the same way.
        let first = key(Format::Responses, json!({"input":"question"})).unwrap();
        assert_eq!(
            key(
                Format::Responses,
                json!({"input":[{"role":"user","content":[{"type":"input_text","text":"question"}]}]})
            )
            .unwrap(),
            first
        );
        let later = json!({"instructions":"changed","input":[
            {"role":"developer","content":"context"},
            {"role":"user","content":"question"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]},
            {"type":"function_call_output","call_id":"c","output":"ok"},
            {"role":"user","content":"next"}
        ]});
        assert_eq!(key(Format::Responses, later).unwrap(), first);
        assert_ne!(key(Format::Responses, json!({"input":"another question"})).unwrap(), first);
        // Claude: the moving cache marker on the latest turn does not change the key.
        let marked = json!({"messages":[{"role":"user","content":[
            {"type":"text","text":"task","cache_control":{"type":"ephemeral"}},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAA"},"cache_control":{"type":"ephemeral"}}
        ]}]});
        let claude = key(Format::Claude, marked).unwrap();
        let next = json!({"system":"s","messages":[
            {"role":"user","content":[{"type":"text","text":"task"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAA"}}]},
            {"role":"assistant","content":"done"},
            {"role":"user","content":[{"type":"text","text":"more","cache_control":{"type":"ephemeral"}}]}
        ]});
        assert_eq!(key(Format::Claude, next).unwrap(), claude);
        let other_image = json!({"messages":[{"role":"user","content":[
            {"type":"text","text":"task"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"BBB"}}
        ]}]});
        assert_ne!(key(Format::Claude, other_image).unwrap(), claude);
        // Chat and Gemini.
        let chat =
            key(Format::Chat, json!({"messages":[{"role":"system","content":"s"},{"role":"user","content":"hello"}]}));
        assert_eq!(
            chat,
            key(
                Format::Chat,
                json!({"messages":[{"role":"user","content":[{"type":"text","text":"hello"}]},{"role":"assistant","content":"hi"}]})
            )
        );
        let gemini = key(Format::Gemini, json!({"contents":[{"parts":[{"text":"hello"}]}]}));
        assert_eq!(
            gemini,
            key(
                Format::Gemini,
                json!({"contents":[{"role":"user","parts":[{"text":"hello"}]},{"role":"model","parts":[{"text":"hi"}]}]})
            )
        );
        // Every client key has its own sessions, and nothing to go on means no session.
        let second = inferred_identity(&client("second"), Format::Responses, &json!({"input":"question"}));
        assert_ne!(second.unwrap().key, first);
        for (format, body) in [
            (Format::Responses, json!({"input":""})),
            (Format::Responses, json!({"input":[{"type":"function_call_output","call_id":"c","output":"ok"}]})),
            (Format::Claude, json!({"messages":[{"role":"user","content":[]}]})),
            (Format::Chat, json!({"messages":[{"role":"system","content":"only instructions"}]})),
            (Format::Gemini, json!({})),
        ] {
            assert!(key(format, body).is_none());
        }
        let identity = inferred_identity(&headers, Format::Responses, &json!({"input":"question"})).unwrap();
        assert_eq!(identity.source, INFERRED_SOURCE);
        // Never the same as an explicit session with the same text.
        assert_ne!(Some(identity.key), session_key(&headers, &json!({"prompt_cache_key":"question"})));
    }

    #[test]
    fn prompt_cache_keys_are_stable_uuid_shaped_and_not_the_session_key() {
        let key = prompt_cache_key("session");
        assert_eq!(key, prompt_cache_key("session"));
        assert_ne!(key, prompt_cache_key("other"));
        assert_eq!(key.split('-').map(str::len).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
        assert!(key.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
        assert!(!digest(&["owner", "session"]).contains(&key.replace('-', "")));
    }

    #[test]
    fn inferred_assignments_follow_configured_idle_lifetime_and_are_evicted_first() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::memory();
        let pick = |session, inferred| {
            sessions.pick_session(&pool, &cfg, "gpt-6.1-sol", Some(session), inferred, &[], None).unwrap()
        };
        let guessed = pick("guessed", true);
        pick("explicit", false);
        assert_eq!(pick("guessed", true).account.id, guessed.account.id);
        assert_eq!(pick("guessed", true).reason, "session_reused");
        {
            let registry = sessions.registry.lock();
            assert_eq!(registry.bindings.values().filter(|b| b.inferred).count(), 1);
            let stored = serde_json::to_string(&registry.bindings).unwrap();
            assert_eq!(stored.matches("\"inferred\":true").count(), 1);
            assert!(!stored.contains("\"inferred\":false"), "explicit assignments keep their old format");
        }
        // A long gap may still reuse an extended cache entry. Inferred account
        // assignments follow the same configured one-day lifetime as explicit ids.
        sessions.registry.lock().bindings.values_mut().for_each(|b| b.last_seen -= 2 * 3600);
        sessions.prune(cfg.session_affinity_idle_seconds);
        let registry = sessions.registry.lock();
        assert_eq!(registry.bindings.len(), 2);
        drop(registry);
        assert_eq!(pick("guessed", true).account.id, guessed.account.id);
        assert_eq!(pick("guessed", true).reason, "session_reused");

        // A shorter operator-selected timeout still applies to both identity types.
        sessions.registry.lock().bindings.values_mut().for_each(|b| b.last_seen -= 2 * 3600);
        sessions.prune(3600);
        assert!(sessions.registry.lock().bindings.is_empty());
        assert_eq!(pick("guessed", true).reason, "new_session");

        // A full table gives up an inferred assignment before an older explicit one.
        let sessions = Sessions::memory();
        {
            let mut registry = sessions.registry.lock();
            let now = Utc::now().timestamp();
            for i in 0..MAX_SESSIONS {
                registry.bindings.insert(
                    format!("old-{i}"),
                    Binding {
                        session: format!("owner-{i}"),
                        account: "gone".into(),
                        last_seen: now - 600 + i as i64,
                        inferred: i == MAX_SESSIONS - 1,
                        id: assignment_id(),
                    },
                );
            }
        }
        sessions.pick_session(&pool, &cfg, "gpt-6.1-sol", Some("new"), false, &[], None).unwrap();
        let registry = sessions.registry.lock();
        assert!(registry.bindings.contains_key("old-0"));
        assert!(!registry.bindings.contains_key(&format!("old-{}", MAX_SESSIONS - 1)));
        assert!(registry.bindings.values().all(|b| !b.inferred));
        // Assignments written before this change still load.
        let old: HashMap<String, Binding> =
            serde_json::from_str(r#"{"k":{"session":"s","account":"a","last_seen":1}}"#).unwrap();
        assert!(!old["k"].inferred);
    }

    #[test]
    fn a_full_table_forgets_the_longest_idle_session_instead_of_failing() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::memory();
        {
            let mut registry = sessions.registry.lock();
            let now = Utc::now().timestamp();
            for i in 0..MAX_SESSIONS {
                registry.bindings.insert(
                    format!("old-{i}"),
                    Binding {
                        session: format!("owner-{i}"),
                        account: "gone".into(),
                        last_seen: now - 20_000 + i as i64,
                        inferred: false,
                        id: assignment_id(),
                    },
                );
            }
        }
        let selected = sessions.pick_with_reason(&pool, &cfg, "gpt-6.1-sol", Some("new-task"), &[], None).unwrap();
        assert_eq!(selected.reason, "new_session");
        let registry = sessions.registry.lock();
        assert_eq!(registry.bindings.len(), MAX_SESSIONS);
        assert!(!registry.bindings.contains_key("old-0"));
    }

    #[test]
    fn borrowed_cache_marker_filter_preserves_existing_serialization_and_session_hashes() {
        fn strip(value: &mut Value) {
            match value {
                Value::Object(object) => {
                    object.remove("cache_control");
                    object.remove("prompt_cache_breakpoint");
                    object.values_mut().for_each(strip);
                }
                Value::Array(items) => items.iter_mut().for_each(strip),
                _ => {}
            }
        }
        for value in [
            json!({"type":"image", "source":{"type":"base64","data":"aBc".repeat(100_000)},
                "cache_control":{"type":"ephemeral"}}),
            json!({"before":1,"cache_control":{},"middle":[{"prompt_cache_breakpoint":true,"text":"é\\\n🦀"},
                null,false,1.25,{"nested":{"cache_control":null,"value":-1}}],"after":2}),
            json!({"prompt_cache_breakpoint":{},"type":"future","value":u64::MAX,"array":[[],{},"*"]}),
        ] {
            let original = value.clone();
            let mut stripped = value.clone();
            strip(&mut stripped);
            assert_eq!(
                serde_json::to_vec(&WithoutCacheMarkers(&value)).unwrap(),
                serde_json::to_vec(&stripped).unwrap()
            );
            let mut expected = Sha256::new();
            let bytes = serde_json::to_vec(&stripped).unwrap();
            expected.update((bytes.len() as u64).to_le_bytes());
            expected.update(bytes);
            let mut actual = Sha256::new();
            assert!(hash_content(&json!([value]), &mut actual));
            assert_eq!(actual.finalize(), expected.finalize());
            assert_eq!(original, value);
        }
    }

    #[test]
    fn identifiers_are_client_scoped_and_claude_metadata_is_read() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer first".parse().unwrap());
        let body = json!({"metadata":{"user_id":json!({"session_id":"coding-task"}).to_string()}});
        let a = session_key(&headers, &body).unwrap();
        headers.insert("thread-id", "coding-task".parse().unwrap());
        assert_eq!(session_key(&headers, &json!({})).unwrap(), a);
        headers.insert("authorization", "Bearer second".parse().unwrap());
        assert_ne!(session_key(&headers, &body).unwrap(), a);
        assert!(session_key(&HeaderMap::new(), &json!({"metadata":{"user_id":"ordinary-user"}})).is_none());
        assert_eq!(
            session_key(&HeaderMap::new(), &json!({"metadata":{"user_id":"user_x_account_y_session_coding-task"}})),
            session_key(&HeaderMap::new(), &json!({"prompt_cache_key":"coding-task"}))
        );
    }

    #[test]
    fn identity_sources_preserve_existing_hashes_and_precedence() {
        let headers = HeaderMap::new();
        let expected = digest(&[&client_scope(&headers), "session", "task"]);
        for (source, body) in [
            ("metadata.user_id.session_id", json!({"metadata":{"user_id":r#"{"session_id":"task"}"#}})),
            ("metadata.user_id", json!({"metadata":{"user_id":"user_u_account_a_session_task"}})),
            ("metadata.session_id", json!({"metadata":{"session_id":"task"}})),
            ("metadata.thread_id", json!({"metadata":{"thread_id":"task"}})),
            ("conversation.id", json!({"conversation":{"id":"task"}})),
            ("conversation", json!({"conversation":"task"})),
            ("prompt_cache_key", json!({"prompt_cache_key":"task"})),
        ] {
            let identity = session_identity(&headers, &body).unwrap();
            assert_eq!(identity.source, source);
            assert_eq!(identity.key, expected);
            assert_eq!(session_key(&headers, &body).as_deref(), Some(expected.as_str()));
        }
        let mut headers = HeaderMap::new();
        for name in [
            "x-claude-code-session-id",
            "session-id",
            "session_id",
            "x-codex-thread-id",
            "thread-id",
            "x-cliproxy-session-id",
            "x-fusebox-session-id",
        ] {
            headers.insert(name, "task".parse().unwrap());
            let identity = session_identity(&headers, &json!({"prompt_cache_key":"lower-priority"})).unwrap();
            assert_eq!(identity.source, name);
            assert_eq!(identity.key, expected);
        }
        let invalid = "x".repeat(1025);
        let mut headers = HeaderMap::new();
        headers.insert("thread-id", invalid.parse().unwrap());
        let body = json!({"metadata":{"session_id":invalid},"prompt_cache_key":"task"});
        let identity = session_identity(&headers, &body).unwrap();
        assert_eq!(identity.source, "prompt_cache_key");
        assert_eq!(identity.key, expected);
        assert!(session_identity(&HeaderMap::new(), &json!({})).is_none());
    }

    #[test]
    fn round_robin_distributes_sessions_and_concurrent_calls_share_assignment() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::memory();
        let a = sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("one"), &[], None).unwrap().0;
        let b = sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("two"), &[], None).unwrap().0;
        assert_ne!(a.id, b.id);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..12)
                .map(|_| {
                    scope.spawn(|| {
                        sessions.pick_with_reason(&pool, &cfg, "gpt-6.1-sol", Some("parallel"), &[], None).unwrap()
                    })
                })
                .collect();
            let selected: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert!(selected.iter().all(|s| s.account.id == selected[0].account.id));
            assert_eq!(selected.iter().filter(|s| s.reason == "new_session").count(), 1);
            assert_eq!(selected.iter().filter(|s| s.reason == "session_reused").count(), selected.len() - 1);
        });
    }

    #[test]
    fn history_cannot_cross_client_or_session_boundaries() {
        let sessions = Sessions::memory();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer first".parse().unwrap());
        sessions.remember(
            &headers,
            "task",
            &json!({"id":"r1", "output":[{"text":"answer"}]}),
            vec![json!({"text":"question"})],
        );
        assert_eq!(sessions.previous(&headers, "r1", Some("task")).unwrap().1.len(), 2);
        assert!(sessions.previous(&headers, "r1", Some("another-task")).is_none());
        headers.insert("authorization", "Bearer second".parse().unwrap());
        assert!(sessions.previous(&headers, "r1", None).is_none());
    }

    #[test]
    fn replayed_output_leaves_out_its_token_counts_but_client_input_is_kept_as_sent() {
        let sessions = Sessions::memory();
        let meta = "internal_chat_message_metadata_passthrough";
        let input = vec![
            json!({"type":"message", "role":"user", "content":"question", meta:{"content_token_count":99}}),
            json!({"type":"function_call_output", "call_id":"c0", "output":"ok", meta:{"content_token_count":7, "turn_id":"t0"}}),
        ];
        let output = json!([
            {"type":"message", "role":"assistant", "content":[], meta:{"turn_id":"t1", "create_time":1.5, "content_token_count":64}},
            {"type":"message", "role":"assistant", "content":[], meta:{"content_token_count":3}},
            {"type":"message", "role":"assistant", "content":[], meta:{"turn_id":"t3"}},
            {"type":"message", "role":"assistant", "content":[], meta:{}},
            {"type":"message", "role":"assistant", "content":[], meta:null},
            {"type":"function_call", "call_id":"c1", "name":"lookup", "arguments":"{}", meta:{"content_token_count":5, "turn_id":"t1"}},
            {"type":"message", "role":"assistant", "content":[], "content_token_count":1},
        ]);
        sessions.remember(&HeaderMap::new(), "task", &json!({"id":"r1", "output":output}), input.clone());
        let history = sessions.previous(&HeaderMap::new(), "r1", Some("task")).unwrap().1.to_values();
        assert_eq!(&history[..2], &input[..], "client input is replayed as the client sent it");
        let replayed = &history[2..];
        assert_eq!(replayed[0][meta], json!({"turn_id":"t1", "create_time":1.5}));
        assert!(replayed[1].get(meta).is_none(), "an object emptied by the removal goes too");
        assert_eq!(replayed[2][meta], json!({"turn_id":"t3"}));
        assert_eq!(replayed[3][meta], json!({}), "only an object the removal emptied is dropped");
        assert!(replayed[4][meta].is_null() && replayed[4].get(meta).is_some());
        assert_eq!(replayed[5][meta], json!({"turn_id":"t1"}));
        assert_eq!(replayed[6]["content_token_count"], 1, "only that key, only under its parent");
        assert_eq!(history.len(), 9);
        let bytes = serde_json::to_vec(&history).unwrap().len();
        assert_eq!(sessions.registry.lock().history_bytes, bytes, "sizes count what is stored");
    }

    #[test]
    fn history_limits_count_escaped_json_exactly_without_retaining_oversized_entries() {
        let input = [json!({"text":"quotes: \" and control: \n and unicode: 🦀"})];
        let output = [json!({"type":"message", "content":[]})];
        let combined: Vec<_> = input.iter().chain(&output).cloned().collect();
        let size = serde_json::to_vec(&combined).unwrap().len();
        assert_eq!(history_size(&input, &output, size), Some(size));
        assert_eq!(history_size(&input, &output, size - 1), None);
        assert_eq!(history_size(&[], &[], 2), Some(2));
        let sessions = Sessions::memory();
        let large = vec![json!("x".repeat(MAX_RESPONSE_BYTES))];
        sessions.remember(&HeaderMap::new(), "session", &json!({"id":"large", "output":[]}), large);
        assert!(sessions.previous(&HeaderMap::new(), "large", None).is_none());
        assert_eq!(sessions.registry.lock().history_bytes, 0);
    }

    #[test]
    fn assignments_survive_restart_and_idle_sessions_expire() {
        let dir = std::env::temp_dir().join(format!("fusebox-affinity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::load(&dir, 86_400);
        let a = sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("sensitive-task-id"), &[], None).unwrap().0;
        sessions.save();
        let loaded = Sessions::load(&dir, 86_400);
        assert_eq!(loaded.pick(&pool, &cfg, "gpt-6.1-sol", Some("sensitive-task-id"), &[], None).unwrap().0.id, a.id);
        let data = std::fs::read_to_string(dir.join(".routing-sessions.state")).unwrap();
        assert!(!data.contains("sensitive-task-id"));
        loaded.registry.lock().bindings.values_mut().for_each(|b| b.last_seen -= 90_000);
        loaded.prune(86_400);
        assert!(loaded.registry.lock().bindings.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn active_calls_prevent_idle_expiry_and_explicit_completion_releases_assignments() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Arc::new(Sessions::memory());
        let lease = sessions.hold("task", 86_400);
        let first = sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap().0;
        sessions.registry.lock().bindings.values_mut().for_each(|b| b.last_seen -= 90_000);
        sessions.prune(86_400);
        assert_eq!(sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap().0.id, first.id);
        drop(lease);
        sessions.end("task");
        assert!(sessions.registry.lock().bindings.is_empty());
        assert_ne!(sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap().0.id, first.id);
    }

    fn listed(sessions: &Sessions, account: &str) -> HashSet<String> {
        sessions.pinned(account, 86_400).into_iter().map(|p| p.assignment).collect()
    }

    #[test]
    fn releasing_a_session_frees_only_its_assignment_on_that_account() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Arc::new(Sessions::memory());
        let model = "gpt-6.1-sol";
        let pick = |session: &str| sessions.pick_with_reason(&pool, &cfg, model, Some(session), &[], None).unwrap();
        let account = pick("task").account.id.clone();
        let others: Vec<_> = (0..4).map(|i| format!("other-{i}")).collect();
        for other in &others {
            pick(other);
        }
        // The same session under another route, wherever it landed.
        let route = Only::Prefix("team".into());
        {
            let mut registry = sessions.registry.lock();
            registry.ensure_index();
            let other_account = pool.all().iter().find(|a| a.id != account).unwrap().id.clone();
            registry.insert_binding(
                digest(&["task", &route_scope(&pool, model, Some(&route))]),
                Binding {
                    session: owner_of("task"),
                    account: other_account,
                    last_seen: Utc::now().timestamp(),
                    inferred: false,
                    id: assignment_id(),
                },
            );
        }
        let headers = HeaderMap::new();
        let response = serde_json::json!({"id":"resp_1","output":[{"type":"message","role":"assistant"}]});
        sessions.remember(&headers, "task", &response, input_items(&serde_json::json!({"input":"hello"})));
        let conversation = sessions.provider_session(Some("task"), &pool.get(&account).unwrap(), 1800);

        let task = sessions.pinned(&account, 86_400).into_iter().find(|p| p.owner == owner_of("task")).unwrap();
        let before = sessions.registry.lock().bindings.len();
        let done = sessions.release(&account, &HashSet::from([task.assignment.clone()]), 86_400);
        assert_eq!(done, Released { released: 1, active: 0, changed: 0 });
        {
            let mut registry = sessions.registry.lock();
            assert_eq!(registry.bindings.len(), before - 1);
            assert_eq!(registry.indexed, Some(before - 1), "the owner index is kept current");
            assert_eq!(registry.session_keys(&owner_of("task")).len(), 1, "its other account keeps it");
        }
        // The conversation itself goes on: its stored turns and provider session stay.
        assert_eq!(sessions.previous(&headers, "resp_1", Some("task")).unwrap().1.len(), 2);
        assert_eq!(sessions.provider_session(Some("task"), &pool.get(&account).unwrap(), 1800), conversation);
        for other in &others {
            assert_eq!(pick(other).reason, "session_reused");
        }
        let next = pick("task");
        assert_eq!((next.reason, next.previous_account), ("new_session", None));
        // A second try finds nothing: the first one's assignment is gone.
        let again = sessions.release(&account, &HashSet::from([task.assignment]), 86_400);
        assert_eq!(again, Released { released: 0, active: 0, changed: 1 });
    }

    #[test]
    fn a_release_leaves_sessions_alone_that_moved_or_came_back_since_they_were_listed() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Arc::new(Sessions::memory());
        let model = "gpt-6.1-sol";
        let pick = |session: &str| sessions.pick(&pool, &cfg, model, Some(session), &[], None).unwrap().0;
        let account = pick("moves").id.clone();
        let seen = listed(&sessions, &account);
        assert_eq!(seen.len(), 1);
        // A further turn on the same assignment doesn't change what was listed.
        pick("moves");
        assert_eq!(listed(&sessions, &account), seen);
        // The account's quota runs out: the session moves away and keeps its new home.
        let spend = |id: &str| {
            let until = Utc::now() + chrono::Duration::hours(1);
            pool.get(id).unwrap().state.lock().quota_cooldowns.insert("*".into(), until);
        };
        spend(&account);
        let moved = pick("moves").id.clone();
        assert_ne!(moved, account);
        let nothing = Released { released: 0, active: 0, changed: 1 };
        assert_eq!(sessions.release(&account, &seen, 86_400), nothing);
        assert_eq!(sessions.release(&moved, &seen, 86_400), nothing);
        assert_eq!(pick("moves").id, moved);
        // It comes back: another assignment than the one listed at first.
        pool.get(&account).unwrap().state.lock().quota_cooldowns.clear();
        spend(&moved);
        assert_eq!(pick("moves").id, account);
        assert_eq!(sessions.release(&account, &seen, 86_400), nothing);
        assert_eq!(pick("moves").id, account);
        // As listed now, it goes.
        assert_eq!(sessions.release(&account, &listed(&sessions, &account), 86_400).released, 1);
        assert!(listed(&sessions, &account).is_empty());
    }

    #[test]
    fn a_call_in_flight_outlives_the_release_of_its_session() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Arc::new(Sessions::memory());
        let pick = || sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap().0;
        let lease = sessions.hold("task", 86_400);
        let account = pick().id.clone();
        let done = sessions.release(&account, &listed(&sessions, &account), 86_400);
        assert_eq!(done, Released { released: 1, active: 1, changed: 0 });
        assert!(sessions.registry.lock().active.contains_key(&owner_of("task")), "the call still counts as running");
        // Its end puts nothing back.
        drop(lease);
        let registry = sessions.registry.lock();
        assert!(registry.bindings.is_empty() && registry.active.is_empty());
    }

    #[test]
    fn a_release_survives_a_restart_and_a_restart_outdates_an_older_list() {
        let dir = std::env::temp_dir().join(format!("fusebox-affinity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::load(&dir, 86_400);
        let a = sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("a"), &[], None).unwrap().0.id.clone();
        let seen = listed(&sessions, &a);
        sessions.save();
        let saved = std::fs::read_to_string(dir.join(".routing-sessions.state")).unwrap();
        let fields: Value = serde_json::from_str(&saved).unwrap();
        let binding = fields.as_object().unwrap().values().next().unwrap().as_object().unwrap();
        assert_eq!(binding.keys().collect::<Vec<_>>(), ["session", "account", "last_seen"], "the file is as it was");

        let loaded = Sessions::load(&dir, 86_400);
        assert_eq!(loaded.release(&a, &seen, 86_400), Released { released: 0, active: 0, changed: 1 });
        assert_eq!(loaded.release(&a, &listed(&loaded, &a), 86_400).released, 1);
        loaded.save();
        assert!(Sessions::load(&dir, 86_400).registry.lock().bindings.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disabling_affinity_restores_per_request_routing_and_nested_config_works() {
        let cfg = Config::parse("routing:\n  strategy: round-robin\n  session-affinity: false\n").unwrap();
        assert!(!cfg.session_affinity);
        assert!(!cfg.ignored.iter().any(|s| s.contains("session affinity")));
        let cfg = Config { session_affinity: false, ..config(Routing::RoundRobin) };
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::memory();
        let first = sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap().0;
        let second = sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap().0;
        assert_ne!(first.id, second.id);
    }

    #[test]
    fn exhaustion_from_usage_windows_and_provider_aliases_preserves_the_new_account() {
        let mut cfg = config(Routing::LeastUsed);
        for entry in &mut cfg.codex_api_key {
            entry.models = vec![
                crate::config::ModelAlias { name: "gpt-6.1-sol".into(), alias: Some("coding".into()) },
                crate::config::ModelAlias { name: "gpt-6-astra".into(), alias: None },
            ];
        }
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::memory();
        let a = sessions.pick(&pool, &cfg, "coding", Some("task"), &[], None).unwrap().0;
        assert_eq!(sessions.pick(&pool, &cfg, "gpt-6-astra", Some("task"), &[], None).unwrap().0.id, a.id);
        a.state.lock().quota = crate::quota::Quota {
            updated_at: Some(Utc::now()),
            windows: vec![crate::quota::Window { name: "5h".into(), used: 100.0, resets_at: None, model: None }],
            ..Default::default()
        };
        let b = sessions.pick(&pool, &cfg, "coding", Some("task"), &[], None).unwrap().0;
        assert_ne!(a.id, b.id);
        a.state.lock().quota = Default::default();
        assert_eq!(sessions.pick(&pool, &cfg, "coding", Some("task"), &[], None).unwrap().0.id, b.id);
    }

    fn client(token: &str, pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        for (name, value) in pairs {
            headers.insert(*name, value.parse().unwrap());
        }
        headers
    }

    fn pick_child(
        sessions: &Sessions,
        pool: &Pool,
        cfg: &Config,
        model: &str,
        session: &str,
        parent: Option<&ParentSession>,
    ) -> Result<Selected, (u16, String)> {
        sessions.pick_session_with_context(pool, cfg, model, Some(session), false, &[], None, None, parent, true)
    }

    #[test]
    fn parent_links_are_read_from_headers_turn_metadata_and_bodies() {
        let first = client("first", &[]);
        let root = |headers: &HeaderMap| Some(digest(&[&client_scope(headers), "session", "root"]));
        for headers in [
            client("first", &[("x-codex-parent-thread-id", "root")]),
            client("first", &[("x-parent-session-id", "root")]),
            client("first", &[("x-codex-turn-metadata", r#"{"parent_thread_id":"root","turn_id":"t"}"#)]),
            // Codex names a spawned thread in `thread-id` and its root session in `session_id`.
            client("first", &[("thread-id", "child"), ("session_id", "root")]),
        ] {
            assert_eq!(
                parent_session(&headers, &json!({})),
                Some(ParentSession { key: root(&headers), guardian: false })
            );
        }
        let claude = json!({"session_id": "child", "parent_session_id": "root"}).to_string();
        for body in [
            json!({"metadata": {"user_id": claude}}),
            json!({"metadata": {"parent_session_id": "root"}}),
            json!({"client_metadata": {"forked_from_thread_id": "root"}}),
            json!({"parent_thread_id": "root"}),
        ] {
            assert_eq!(parent_session(&first, &body).unwrap().key, root(&first), "{body}");
        }
        // A header names the parent before the body does.
        let both = client("first", &[("x-parent-session-id", "root")]);
        assert_eq!(parent_session(&both, &json!({"parent_session_id": "other"})).unwrap().key, root(&both));
        // The same parent id from another client is another session.
        let second = client("second", &[("x-parent-session-id", "root")]);
        assert_ne!(parent_session(&second, &json!({})).unwrap().key, root(&first));
        // Codex's approval reviewer is marked whatever else it sends.
        let guardian = client("first", &[("x-openai-subagent", "Guardian")]);
        assert_eq!(parent_session(&guardian, &json!({})), Some(ParentSession { key: None, guardian: true }));
        // Ordinary sessions name no parent.
        assert_eq!(parent_session(&first, &json!({"metadata": {"user_id": "user_x"}})), None);
        assert_eq!(parent_session(&client("first", &[("thread-id", "a"), ("session_id", "a")]), &json!({})), None);
        assert_eq!(parent_session(&client("first", &[("x-openai-subagent", "memory")]), &json!({})), None);
        assert!(names_parent("parent_thread_id") && names_parent("client_metadata") && !names_parent("input"));

        // OpenCode child sessions isolate their own `x-opencode-session-id` while linking
        // to the parent carried in `x-session-id` or `x-session-affinity`.
        for parent_hdr in ["x-session-id", "x-session-affinity"] {
            let parent_req = client("first", &[(parent_hdr, "root")]);
            let child_req = client("first", &[("x-opencode-session-id", "child"), (parent_hdr, "root")]);
            let resumed_child = client("first", &[("x-opencode-session-id", "child")]);
            let parent_id = session_identity(&parent_req, &json!({})).unwrap();
            let child_id = session_identity(&child_req, &json!({})).unwrap();
            let resumed_id = session_identity(&resumed_child, &json!({})).unwrap();
            assert_eq!(parent_id.source, parent_hdr);
            assert_eq!(child_id.source, "x-opencode-session-id");
            assert_ne!(child_id.key, parent_id.key, "child must not merge into parent session");
            assert_eq!(child_id.key, resumed_id.key, "resumed child keeps identical key");
            assert_eq!(
                parent_session(&child_req, &json!({})),
                Some(ParentSession { key: Some(parent_id.key), guardian: false })
            );
            assert_eq!(parent_session(&parent_req, &json!({})), None);
        }
        // Matching `x-opencode-session-id` and `x-session-id` (root session) has no parent.
        let oc_root = client("first", &[("x-opencode-session-id", "root"), ("x-session-id", "root")]);
        assert_eq!(parent_session(&oc_root, &json!({})), None);
        assert_eq!(session_identity(&oc_root, &json!({})).unwrap().key, root(&oc_root).unwrap());
        // If a proxy mirrors the child id into `x-session-id` while carrying the parent in
        // `x-session-affinity`, fall through to `x-session-affinity`.
        let oc_mirrored = client(
            "first",
            &[("x-opencode-session-id", "child"), ("x-session-id", "child"), ("x-session-affinity", "root")],
        );
        assert_eq!(
            parent_session(&oc_mirrored, &json!({})),
            Some(ParentSession { key: root(&oc_mirrored), guardian: false })
        );
        // Higher-priority session headers suppress OpenCode fallback parent linking.
        let overridden = client(
            "first",
            &[("x-claude-code-session-id", "cc-1"), ("x-opencode-session-id", "child"), ("x-session-id", "root")],
        );
        assert_eq!(session_identity(&overridden, &json!({})).unwrap().source, "x-claude-code-session-id");
        assert_eq!(parent_session(&overridden, &json!({})), None);
        // Generic session headers work, stay below Claude metadata.user_id, and never read x-client-request-id.
        for hdr in [
            "x-http-session-id",
            "x-session-id",
            "x-session-affinity",
            "x-slot-session-id",
            "x-conversation-id",
            "x-thread-id",
        ] {
            let id = session_identity(&client("first", &[(hdr, "s1")]), &json!({})).unwrap();
            assert_eq!(id.source, hdr);
        }
        let cc_body = json!({"metadata": {"user_id": json!({"session_id": "cc-sess"}).to_string()}});
        assert_eq!(
            session_identity(&client("first", &[("x-session-id", "proxy-sess")]), &cc_body).unwrap().source,
            "metadata.user_id.session_id"
        );
        assert!(
            session_identity(&client("first", &[("x-client-request-id", "per-request-uuid")]), &json!({})).is_none()
        );
    }

    #[test]
    fn subagents_join_their_parents_account_without_refreshing_it() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let sessions = Sessions::memory();
        let model = "gpt-6.1-sol";
        let parent_key = session_key(&client("first", &[("thread-id", "root")]), &json!({})).unwrap();
        let parent = pick_child(&sessions, &pool, &cfg, model, &parent_key, None).unwrap();
        // Age the parent's assignment, to see that a child's lookup leaves it alone.
        let aged = Utc::now().timestamp() - 100;
        sessions.registry.lock().bindings.values_mut().for_each(|b| b.last_seen = aged);
        let parent_seen = || {
            let registry = sessions.registry.lock();
            registry
                .bindings
                .values()
                .filter(|b| b.session == owner_of(&parent_key))
                .map(|b| b.last_seen)
                .collect::<Vec<_>>()
        };

        let headers = client("first", &[("thread-id", "child"), ("session_id", "root")]);
        let link = parent_session(&headers, &json!({})).unwrap();
        let child_key = session_key(&headers, &json!({})).unwrap();
        assert_ne!(child_key, parent_key, "the child keeps its own conversation");
        let child = pick_child(&sessions, &pool, &cfg, model, &child_key, Some(&link)).unwrap();
        assert_eq!((child.account.id.as_str(), child.reason), (parent.account.id.as_str(), "parent_session"));
        assert_eq!(child.previous_account, None);
        assert_eq!(parent_seen(), vec![aged], "the parent's assignment is neither refreshed nor moved");
        let again = pick_child(&sessions, &pool, &cfg, model, &child_key, Some(&link)).unwrap();
        assert_eq!((again.account.id.as_str(), again.reason), (parent.account.id.as_str(), "session_reused"));
        // The upstream sees the child as a conversation of its own.
        let idle = cfg.session_affinity_idle_seconds;
        assert_ne!(
            sessions.provider_session(Some(&child_key), &child.account, idle),
            sessions.provider_session(Some(&parent_key), &parent.account, idle)
        );

        // Another client naming the same parent id finds nothing of the first client's.
        let stranger = client("second", &[("thread-id", "child"), ("session_id", "root")]);
        let stranger_link = parent_session(&stranger, &json!({})).unwrap();
        let stranger_key = session_key(&stranger, &json!({})).unwrap();
        assert_eq!(
            pick_child(&sessions, &pool, &cfg, model, &stranger_key, Some(&stranger_link)).unwrap().reason,
            "new_session"
        );
        // A parent's account that can't take the request now isn't joined.
        parent.account.cool(None, Utc::now() + Duration::seconds(60), "temporary");
        let late = pick_child(&sessions, &pool, &cfg, model, "late-child", Some(&link)).unwrap();
        assert_eq!(late.reason, "new_session");
        assert_ne!(late.account.id, parent.account.id);
        parent.account.state.lock().cooldowns.clear();
        // Switched off, children route on their own.
        let off = Config { session_affinity_subagents: false, ..cfg.clone() };
        let alone = pick_child(&sessions, &pool, &off, model, "unlinked-child", Some(&link)).unwrap();
        assert_eq!(alone.reason, "new_session");
        assert_eq!(parent_seen(), vec![aged]);
    }

    #[test]
    fn a_guardian_review_follows_its_parents_latest_account_under_another_model() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            routing: Routing::RoundRobin,
            openai_compatibility: vec![crate::config::CompatEntry {
                name: "local".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                api_keys: vec!["k1".into(), "k2".into()],
                models: ["alpha", "beta"]
                    .map(|name| crate::config::ModelAlias { name: name.into(), alias: None })
                    .to_vec(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        assert_eq!(pool.all().len(), 2);
        let sessions = Sessions::memory();
        let root = session_key(&client("first", &[("thread-id", "root")]), &json!({})).unwrap();
        let parent = pick_child(&sessions, &pool, &cfg, "alpha", &root, None).unwrap();

        // Each model has its own assignment, so a spawned agent asking another model
        // routes on its own...
        let worker = client("first", &[("x-codex-parent-thread-id", "root"), ("thread-id", "worker")]);
        let link = parent_session(&worker, &json!({})).unwrap();
        let worker_key = session_key(&worker, &json!({})).unwrap();
        assert_eq!(pick_child(&sessions, &pool, &cfg, "beta", &worker_key, Some(&link)).unwrap().reason, "new_session");
        // ...but Codex's approval reviewer follows the parent's latest account.
        let review = client(
            "first",
            &[("x-codex-parent-thread-id", "root"), ("thread-id", "review"), ("x-openai-subagent", "guardian")],
        );
        let link = parent_session(&review, &json!({})).unwrap();
        let review_key = session_key(&review, &json!({})).unwrap();
        let picked = pick_child(&sessions, &pool, &cfg, "beta", &review_key, Some(&link)).unwrap();
        assert_eq!((picked.account.id.as_str(), picked.reason), (parent.account.id.as_str(), "parent_session"));
        // So does one sent under the parent's own session id.
        let own = client("first", &[("thread-id", "root"), ("x-openai-subagent", "guardian")]);
        let link = parent_session(&own, &json!({})).unwrap();
        assert_eq!(link, ParentSession { key: None, guardian: true });
        let picked = pick_child(&sessions, &pool, &cfg, "beta", &root, Some(&link)).unwrap();
        assert_eq!((picked.account.id.as_str(), picked.reason), (parent.account.id.as_str(), "parent_session"));
    }

    /// A refusal for a session kept on its account reaches the client: it never names the
    /// account, whose label is often its owner's email.
    #[test]
    fn a_kept_sessions_refusal_never_names_its_account() {
        let model = "gpt-6.1-sol";
        let mut never = Config { session_affinity_rebind_on: RebindOn::Never, ..config(Routing::RoundRobin) };
        for (key, label) in never.codex_api_key.iter_mut().zip(["alice@example.com", "bob@example.com"]) {
            key.label = Some(label.into());
        }
        let pool = Pool::default();
        pool.reload(&never);
        let sessions = Sessions::memory();
        let pick = || sessions.pick_with_reason(&pool, &never, model, Some("task"), &[], None);
        let a = pick().unwrap().account;
        assert!(a.label.ends_with("@example.com"));
        let mut refusals = Vec::new();
        a.cool(None, Utc::now() + Duration::seconds(60), "temporary");
        refusals.push(pick().err().expect("rate limited"));
        a.state.lock().cooldowns.clear();
        a.exhaust(model, Utc::now() + Duration::hours(1), "spent");
        refusals.push(pick().err().expect("spent"));
        a.state.lock().quota_cooldowns.clear();
        a.state.lock().disabled = true;
        refusals.push(pick().err().expect("switched off"));
        for (status, message) in refusals {
            assert!(!message.contains("@example.com"), "{status}: {message}");
        }
    }

    #[test]
    fn rebind_never_keeps_the_session_any_moves_it_and_quota_detours() {
        let model = "gpt-6.1-sol";
        let never = Config { session_affinity_rebind_on: RebindOn::Never, ..config(Routing::RoundRobin) };
        let pool = Pool::default();
        pool.reload(&never);
        let sessions = Sessions::memory();
        let pick = |cfg: &Config, exclude: &[String]| {
            sessions.pick_with_reason(&pool, cfg, model, Some("task"), exclude, None)
        };
        let refused = |result: Result<Selected, (u16, String)>| match result {
            Err(refusal) => refusal,
            Ok(selected) => panic!("expected a refusal, got {} ({})", selected.account.id, selected.reason),
        };
        let a = pick(&never, &[]).unwrap().account;
        // A rate limit: the session waits for its account instead of detouring.
        a.cool(None, Utc::now() + Duration::seconds(60), "temporary");
        let (status, message) = refused(pick(&never, &[]));
        assert_eq!(status, 429);
        assert!(message.contains("next available in"), "{message}");
        a.state.lock().cooldowns.clear();
        // An attempt that failed in this request is the answer, not another account.
        assert_eq!(refused(pick(&never, std::slice::from_ref(&a.id))).0, 503);
        // A spent quota and a switched-off account keep the session too.
        a.exhaust(model, Utc::now() + Duration::hours(1), "spent");
        assert_eq!(refused(pick(&never, &[])).0, 429);
        a.state.lock().quota_cooldowns.clear();
        a.state.lock().disabled = true;
        assert_eq!(refused(pick(&never, &[])).0, 503);
        a.state.lock().disabled = false;
        let back = pick(&never, &[]).unwrap();
        assert_eq!((back.account.id.as_str(), back.reason), (a.id.as_str(), "session_reused"));

        // `quota` (the default) serves the request elsewhere and keeps the assignment.
        let quota = config(Routing::RoundRobin);
        assert_eq!(quota.session_affinity_rebind_on, RebindOn::Quota);
        a.cool(None, Utc::now() + Duration::seconds(60), "temporary");
        assert_eq!(pick(&quota, &[]).unwrap().reason, "temporary_detour");
        // A listed model is `never` whatever the setting says.
        let listed = Config { session_affinity_rebind_on_models: vec!["GPT-6.1-*".into()], ..quota.clone() };
        assert_eq!(refused(pick(&listed, &[])).0, 429);
        assert_eq!(listed.rebind_on("gpt-6.1-sol(high)", None), RebindOn::Never);
        assert_eq!(listed.rebind_on("gpt-6-astra", None), RebindOn::Quota);
        let exact = Config { session_affinity_rebind_on_models: vec!["gpt-6.1-sol".into()], ..quota.clone() };
        assert_eq!(exact.rebind_on("GPT-6.1-SOL(xhigh)", None), RebindOn::Never);
        assert_eq!(exact.rebind_on("coding", Some("gpt-6.1-sol")), RebindOn::Never, "an alias's upstream counts");
        // `any`: the account that answers instead keeps the session.
        let any = Config { session_affinity_rebind_on: RebindOn::Any, ..quota.clone() };
        let moved = pick(&any, &[]).unwrap();
        assert_eq!(moved.reason, "account_unavailable");
        assert_ne!(moved.account.id, a.id);
        assert_eq!(moved.previous_account.as_deref(), Some(a.id.as_str()));
        a.state.lock().cooldowns.clear();
        assert_eq!(pick(&any, &[]).unwrap().account.id, moved.account.id, "the session stays moved");

        // A removed account can never serve the session again: even `never` lets it go.
        let gone = moved.account.id.clone();
        let kept: Vec<KeyEntry> = never
            .codex_api_key
            .iter()
            .filter(|key| {
                let probe = Pool::default();
                probe.reload(&Config { codex_api_key: vec![(*key).clone()], ..config(Routing::RoundRobin) });
                probe.all()[0].id != gone
            })
            .cloned()
            .collect();
        assert_eq!(kept.len(), 1);
        pool.reload(&Config { codex_api_key: kept, ..never.clone() });
        let rebound = pick(&never, &[]).unwrap();
        assert_eq!((rebound.reason, rebound.previous_account.as_deref()), ("account_removed", Some(gone.as_str())));
    }

    #[test]
    fn new_sessions_prefer_accounts_with_a_free_slot_and_slots_survive_a_reload() {
        let mut cfg = config(Routing::RoundRobin);
        cfg.codex_api_key[0].max_concurrent = Some(1);
        let pool = Pool::default();
        pool.reload(&cfg);
        let limited = pool.all().into_iter().find(|a| a.max_concurrent == Some(1)).unwrap();
        let other = pool.all().into_iter().find(|a| a.id != limited.id).unwrap();
        assert_eq!((limited.concurrency_limit(&cfg), other.concurrency_limit(&cfg)), (1, 0));
        cfg.max_concurrent_per_account = 3;
        assert_eq!(
            (limited.concurrency_limit(&cfg), other.concurrency_limit(&cfg)),
            (1, 3),
            "an account's own limit wins"
        );
        let held = limited.concurrency().try_acquire(1).unwrap();
        assert!(limited.at_capacity(&cfg) && !other.at_capacity(&cfg));
        let sessions = Sessions::memory();
        for i in 0..4 {
            let picked = sessions.pick_with_reason(&pool, &cfg, "gpt-6.1-sol", Some(&format!("s{i}")), &[], None);
            assert_eq!(picked.unwrap().account.id, other.id, "a full account is passed over");
        }
        // A child doesn't join a parent whose account is full.
        let parent = ParentSession { key: Some("s0".into()), guardian: false };
        sessions.registry.lock().bindings.values_mut().for_each(|b| b.account = limited.id.clone());
        let child = pick_child(&sessions, &pool, &cfg, "gpt-6.1-sol", "child", Some(&parent)).unwrap();
        assert_eq!((child.account.id.as_str(), child.reason), (other.id.as_str(), "new_session"));
        // A reload, even one changing the limit, keeps the requests in flight.
        cfg.codex_api_key[0].max_concurrent = Some(2);
        pool.reload(&cfg);
        let reloaded = pool.get(&limited.id).unwrap();
        assert_eq!(reloaded.concurrency().active(), 1);
        assert!(!reloaded.at_capacity(&cfg));
        drop(held);
        assert_eq!(reloaded.concurrency().active(), 0);
    }
}

#[cfg(test)]
mod optimization_measurements {
    use super::*;
    /// Synthetic data-structure measurement, not provider latency or RSS.
    #[test]
    #[ignore]
    fn shared_history_measurement() {
        use std::{hint::black_box, time::Instant};
        for size in [10 << 10, 200 << 10, 1 << 20] {
            let seed = vec![serde_json::json!({"role":"user","content":"x".repeat(size)})];
            let delta = serde_json::json!({"role":"assistant","content":"y".repeat(128)});
            let mut original = seed.clone();
            let start = Instant::now();
            for _ in 0..64 {
                let mut next = black_box(original.clone());
                next.push(delta.clone());
                black_box(history_size(&next, &[], MAX_RESPONSE_BYTES));
                original = black_box(next.clone());
            }
            let old_us = start.elapsed().as_micros();
            let mut shared = History::from(seed);
            let start = Instant::now();
            for _ in 0..64 {
                let mut next = black_box(shared.clone());
                next.extend(vec![delta.clone()]);
                shared = black_box(next.clone());
            }
            let shared_us = start.elapsed().as_micros();
            assert_eq!(original, shared.to_values());
            println!(
                "{{\"seed_bytes\":{size},\"turns\":64,\"deep_copy_and_full_measure_us\":{old_us},\"shared_append_us\":{shared_us}}}"
            );
        }
    }
}

#[cfg(test)]
mod lazy_input_and_index_tests {
    use super::*;
    use crate::config::{KeyEntry, Routing};
    use serde_json::json;

    fn config(routing: Routing) -> Config {
        Config {
            auth_dir: "/nonexistent".into(),
            routing,
            codex_api_key: ["a", "b"].map(|key| KeyEntry { api_key: key.into(), ..Default::default() }).to_vec(),
            ..Default::default()
        }
    }

    fn kept_as_json(history: &History) -> bool {
        matches!(history.tail.as_deref().map(|segment| &segment.items), Some(Items::Json(_)))
    }

    #[test]
    fn an_input_kept_as_json_is_the_history_a_copy_would_be() {
        let body = json!({"input":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"caf\u{e9} \"q\" \n\t \u{2014} \u{1f980} \\ \u{7f}"}]},
            {"type":"function_call_output","call_id":"c","output":"{\"a\":1}"},
            {"n":12,"m":-3,"big":u64::MAX,"small":i64::MIN,"flag":true,"none":null,"z":"","a":[[],{}]}
        ]});
        let kept = History::of_input(&body);
        let copied = History::from(input_items(&body));
        assert!(kept_as_json(&kept));
        assert_eq!(kept.to_values(), copied.to_values());
        assert_eq!((kept.len(), kept.bytes, kept.depth), (copied.len(), copied.bytes, copied.depth));
        // Later turns add to both alike.
        let (mut kept, mut copied) = (kept.clone(), copied.clone());
        let output = vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]})];
        kept.extend(output.clone());
        copied.extend(output);
        assert_eq!(kept.to_values(), copied.to_values());
        assert_eq!((kept.len(), kept.bytes), (copied.len(), copied.bytes));

        // Floats, a string input and an empty or missing one are copied as before.
        for body in [
            json!({"input":[{"t":1.5}]}),
            json!({"input":[{"deep":[{"t":-0.0}]}]}),
            json!({"input":"hi"}),
            json!({"input":[]}),
            json!({}),
        ] {
            let kept = History::of_input(&body);
            let copied = History::from(input_items(&body));
            assert!(!kept_as_json(&kept), "{body}");
            assert_eq!(kept.to_values(), copied.to_values());
            assert_eq!((kept.len(), kept.bytes, kept.depth), (copied.len(), copied.bytes, copied.depth));
        }

        // Past the entry limit both say so the same way.
        let large = json!({"input":[{"text":"x".repeat(MAX_RESPONSE_BYTES)}]});
        let (kept, copied) = (History::of_input(&large), History::from(input_items(&large)));
        assert!(kept_as_json(&kept));
        assert_eq!((kept.bytes, copied.bytes), (MAX_RESPONSE_BYTES + 1, MAX_RESPONSE_BYTES + 1));
    }

    #[test]
    fn a_lazily_kept_input_continues_like_a_copied_one() {
        let sessions = Sessions::memory();
        let headers = HeaderMap::new();
        let body = json!({"input":[{"type":"message","role":"user","content":"first"}]});
        let response = json!({"id":"resp_1","output":[{"type":"message","role":"assistant","content":"answer"}]});
        sessions.remember(&headers, "s", &response, History::of_input(&body));
        let (_, kept) = sessions.previous(&headers, "resp_1", Some("s")).unwrap();
        let copied = {
            let mut copied = History::from(input_items(&body));
            copied.extend(response["output"].as_array().unwrap().clone());
            copied
        };
        assert_eq!(kept.to_values(), copied.to_values());
        assert_eq!(kept.bytes, copied.bytes);
    }

    /// Every (owner, binding key) pair in the owner index, sorted.
    fn owner_pairs(registry: &Registry) -> Vec<(String, String)> {
        let mut pairs: Vec<_> = registry
            .by_session
            .iter()
            .flat_map(|(owner, keys)| keys.iter().map(move |key| (owner.clone(), key.clone())))
            .collect();
        pairs.sort();
        pairs
    }

    type OwnerPairs = Vec<(String, String)>;

    /// The owner index as kept, and as a rebuild from the bindings gives it.
    fn owner_index(sessions: &Sessions) -> (OwnerPairs, OwnerPairs) {
        let mut registry = sessions.registry.lock();
        assert_eq!(registry.indexed, Some(registry.bindings.len()), "kept current without a rebuild");
        let kept = owner_pairs(&registry);
        registry.invalidate_index();
        registry.ensure_index();
        (kept, owner_pairs(&registry))
    }

    #[test]
    fn the_owner_index_stays_current_as_assignments_come_and_go() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let idle = cfg.session_affinity_idle_seconds;
        let sessions = Arc::new(Sessions::memory());
        sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("a"), &[], None).unwrap();
        let lease = sessions.hold("a", idle);
        for task in ["b", "c"] {
            sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some(task), &[], None).unwrap();
        }
        let (kept, rebuilt) = owner_index(&sessions);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept, rebuilt);

        let age = |task: &str, seconds: i64| {
            let owner = owner_of(task);
            let mut registry = sessions.registry.lock();
            registry.bindings.values_mut().filter(|b| b.session == owner).for_each(|b| b.last_seen -= seconds);
        };
        // A sweep removes "b".
        age("b", idle as i64 + 1);
        sessions.prune(idle);
        let (kept, rebuilt) = owner_index(&sessions);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept, rebuilt);

        // "c" expired between sweeps: its lookup replaces it.
        age("c", idle as i64 + 1);
        sessions.registry.lock().last_prune = Utc::now().timestamp();
        sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some("c"), &[], None).unwrap();
        let (kept, rebuilt) = owner_index(&sessions);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept, rebuilt);

        // Ending the held call refreshes its own assignment through the index.
        age("a", 100);
        let before = Utc::now().timestamp() - 1;
        drop(lease);
        let owner = owner_of("a");
        assert!(
            sessions.registry.lock().bindings.values().filter(|b| b.session == owner).all(|b| b.last_seen >= before)
        );
        let (kept, rebuilt) = owner_index(&sessions);
        assert_eq!(kept, rebuilt);
    }

    #[test]
    fn a_held_session_drops_its_own_expired_assignment_between_sweeps() {
        let cfg = config(Routing::RoundRobin);
        let pool = Pool::default();
        pool.reload(&cfg);
        let idle = cfg.session_affinity_idle_seconds;
        let sessions = Arc::new(Sessions::memory());
        for task in ["task", "other"] {
            sessions.pick(&pool, &cfg, "gpt-6.1-sol", Some(task), &[], None).unwrap();
        }
        {
            let mut registry = sessions.registry.lock();
            registry.bindings.values_mut().for_each(|b| b.last_seen -= idle as i64 + 1);
            // The next sweep isn't due.
            registry.last_prune = Utc::now().timestamp();
        }
        let lease = sessions.hold("task", idle);
        let owner = owner_of("task");
        {
            let registry = sessions.registry.lock();
            assert!(!registry.bindings.values().any(|b| b.session == owner), "expired before the call kept it");
            assert_eq!(registry.bindings.len(), 1, "another session waits for the sweep");
        }
        drop(lease);
    }
}
