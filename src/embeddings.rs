//! `/v1/embeddings` in OpenAI's shape. OpenAI and OpenAI-compatible keys answer it
//! natively; Gemini keys through `batchEmbedContents` and Vertex AI through `predict`.
//! Subscriptions don't offer embeddings, so they never take these requests.

use futures::{StreamExt, stream::FuturesUnordered};
use sha2::{Digest, Sha256};
use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use bytes::Bytes;
use chrono::Utc;
use serde_json::{Value, json};

use crate::accounts::{Account, Credential, Only, Provider};
use crate::ir::{Format, Usage};
#[cfg(test)]
use crate::media::Outcome;
use crate::media::{fail, openai_base, read_json, send};
use crate::proxy::Tracker;
use crate::state::App;
use crate::upstream::{self, Target};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    pub concurrency: usize,
    pub cache_seconds: u64,
    pub cache_bytes: usize,
}
impl Default for Config {
    fn default() -> Self {
        Self { concurrency: 1, cache_seconds: 0, cache_bytes: 16 << 20 }
    }
}
impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=16).contains(&self.concurrency) || self.cache_seconds > 86400 || self.cache_bytes > 256 << 20 {
            return Err(
                "embeddings: concurrency must be 1–16, cache-seconds 0–86400, cache-bytes at most 256 MiB".into()
            );
        }
        Ok(())
    }
}
struct Cached {
    payload: Bytes,
    created: std::time::Instant,
    expires: std::time::Instant,
    used: std::time::Instant,
}
#[derive(Default)]
pub struct Cache {
    entries: std::collections::HashMap<String, Cached>,
    bytes: usize,
    hits: u64,
    misses: u64,
    next_expiry: Option<std::time::Instant>,
    limits: Option<(u64, usize)>,
}
impl Cache {
    fn key(headers: &HeaderMap, acct: &Account, model: &str, requested: &str, body: &Value) -> String {
        struct HashWriter<'a> {
            hash: &'a mut Sha256,
            bytes: u64,
        }
        impl std::io::Write for HashWriter<'_> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.hash.update(buf);
                self.bytes = self.bytes.saturating_add(buf.len() as u64);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // Read each lock on its own: a guard would otherwise stay held while
        // the credential lock is taken inside `backend_stamp`.
        let identity = acct.state.lock().credential_identity.clone();
        let backend = upstream::backend_stamp(acct);
        let scope = crate::affinity::client_scope(headers);
        let mut hash = Sha256::new();
        for part in [
            scope.as_bytes(),
            acct.id.as_bytes(),
            identity.as_bytes(),
            backend.as_bytes(),
            model.as_bytes(),
            requested.as_bytes(),
        ] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        }
        let mut writer = HashWriter { hash: &mut hash, bytes: 0 };
        let _ = serde_json::to_writer(&mut writer, body);
        let body_len = writer.bytes;
        hash.update(body_len.to_le_bytes());
        hex::encode(hash.finalize())
    }
    fn get(&mut self, key: &str, cfg: &Config) -> Option<Bytes> {
        let now = std::time::Instant::now();
        self.trim(cfg, now);
        let Some(cached) = self.entries.get_mut(key) else {
            self.misses = self.misses.saturating_add(1);
            return None;
        };
        self.hits = self.hits.saturating_add(1);
        cached.used = now;
        Some(cached.payload.clone())
    }
    fn trim(&mut self, cfg: &Config, now: std::time::Instant) {
        let limits = (cfg.cache_seconds, cfg.cache_bytes);
        if cfg.cache_seconds == 0 {
            self.clear();
        } else if self.limits != Some(limits) || self.next_expiry.is_some_and(|expires| expires <= now) {
            // Hits only need a sweep once the earliest deadline arrives or the
            // operator changes a limit. Keep each original deadline when the
            // TTL grows; a shorter TTL still applies to already cached results.
            self.next_expiry = None;
            self.entries.retain(|_, e| {
                let expires = e.expires.min(e.created + std::time::Duration::from_secs(cfg.cache_seconds));
                if expires <= now {
                    let len = e.payload.len();
                    debug_assert!(self.bytes >= len);
                    self.bytes -= len;
                    false
                } else {
                    self.next_expiry = Some(self.next_expiry.map_or(expires, |next| next.min(expires)));
                    true
                }
            });
        }
        self.limits = Some(limits);
        while self.bytes > cfg.cache_bytes || self.entries.len() > 1000 {
            let Some(old) = self.entries.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k.clone()) else {
                break;
            };
            let removed = self.entries.remove(&old).unwrap();
            let len = removed.payload.len();
            debug_assert!(self.bytes >= len);
            self.bytes -= len;
        }
        if self.entries.is_empty() {
            self.bytes = 0;
            self.next_expiry = None;
        }
    }
    fn insert(&mut self, key: String, payload: Bytes, cfg: &Config) {
        let bytes = payload.len();
        if cfg.cache_seconds == 0 || bytes > cfg.cache_bytes {
            return;
        }
        let now = std::time::Instant::now();
        let expires = now + std::time::Duration::from_secs(cfg.cache_seconds);
        if let Some(old) = self.entries.insert(key, Cached { payload, created: now, expires, used: now }) {
            let old_len = old.payload.len();
            debug_assert!(self.bytes >= old_len);
            self.bytes -= old_len;
        }
        self.bytes += bytes;
        self.next_expiry = Some(self.next_expiry.map_or(expires, |next| next.min(expires)));
        self.trim(cfg, now);
    }
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
        self.next_expiry = None;
    }
    pub fn stats(&mut self, cfg: &Config) -> (u64, u64, usize, usize) {
        self.trim(cfg, std::time::Instant::now());
        (self.hits, self.misses, self.entries.len(), self.bytes)
    }
}

/// Serialize `value` directly to `Bytes` if its encoded JSON fits within `limit`.
/// Oversized values stop early without allocating a full buffer.
fn serialize_bounded(value: &Value, limit: usize, capacity_hint: Option<usize>) -> Option<Bytes> {
    if limit == 0 {
        return None;
    }
    struct BoundedVec {
        buf: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for BoundedVec {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.buf.len()) {
                return Err(std::io::Error::other("JSON exceeds size limit"));
            }
            self.buf.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let reserve = match capacity_hint {
        Some(hint) if hint.saturating_add(64) <= limit => hint.saturating_add(64),
        _ => crate::json_size::serialized_size(value, limit).ok()?,
    };
    let mut out = BoundedVec { buf: Vec::with_capacity(reserve), limit };
    serde_json::to_writer(&mut out, value).ok()?;
    Some(Bytes::from(out.buf))
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn shorter_ttl_and_capacity_apply_to_existing_results() {
        let mut cache = Cache::default();
        let mut cfg = Config { cache_seconds: 60, cache_bytes: 1024, ..Default::default() };
        cache.insert("old".into(), Bytes::from_static(br#"{"data":[]}"#), &cfg);
        cache.entries.get_mut("old").unwrap().created -= std::time::Duration::from_secs(10);
        cfg.cache_seconds = 5;
        assert!(cache.get("old", &cfg).is_none());
        cache.insert("new".into(), Bytes::from_static(br#"{"data":[]}"#), &cfg);
        assert!(cache.get("new", &cfg).is_some());
        cfg.cache_bytes = 0;
        assert!(cache.get("new", &cfg).is_none());
        assert_eq!(cache.stats(&cfg), (1, 2, 0, 0));
    }

    #[test]
    fn expiry_boundary_and_longer_ttl_preserve_original_deadline() {
        let mut cache = Cache::default();
        let mut cfg = Config { cache_seconds: 2, cache_bytes: 1024, ..Default::default() };
        cache.insert("short".into(), Bytes::from_static(b"[]"), &cfg);
        let deadline = cache.entries["short"].expires;
        cfg.cache_seconds = 60;
        cache.insert("long".into(), Bytes::from_static(b"[1]"), &cfg);
        assert_eq!(cache.next_expiry, Some(deadline));
        cache.trim(&cfg, deadline - std::time::Duration::from_nanos(1));
        assert_eq!(cache.bytes, 5);
        cache.trim(&cfg, deadline);
        assert!(!cache.entries.contains_key("short"));
        assert_eq!(cache.bytes, 3);
        assert_eq!(cache.next_expiry, Some(cache.entries["long"].expires));
    }

    #[test]
    fn replacement_eviction_disable_and_clear_keep_byte_accounting_exact() {
        let mut cache = Cache::default();
        let mut cfg = Config { cache_seconds: 60, cache_bytes: 10, ..Default::default() };
        cache.insert("a".into(), Bytes::from_static(b"[1]"), &cfg);
        cache.insert("b".into(), Bytes::from_static(b"[2]"), &cfg);
        cache.entries.get_mut("a").unwrap().used -= std::time::Duration::from_secs(1);
        cache.insert("b".into(), Bytes::from_static(b"[2,3,4]"), &cfg);
        assert_eq!(cache.bytes, 10);
        cache.insert("c".into(), Bytes::from_static(b"[5]"), &cfg);
        assert!(!cache.entries.contains_key("a"));
        assert_eq!(cache.bytes, 10);
        cfg.cache_seconds = 0;
        assert_eq!(cache.stats(&cfg), (0, 0, 0, 0));
        assert!(cache.next_expiry.is_none());
        cfg.cache_seconds = 60;
        cache.insert("fresh".into(), Bytes::from_static(b"[]"), &cfg);
        assert!(cache.get("fresh", &cfg).is_some());
        cache.clear();
        assert_eq!(cache.stats(&cfg), (1, 0, 0, 0));
        assert!(cache.next_expiry.is_none());
    }

    #[test]
    fn deferred_maintenance_matches_eager_reference_across_limits_and_deadlines() {
        fn eager_trim(cache: &mut Cache, cfg: &Config, now: std::time::Instant) {
            cache.entries.retain(|_, e| {
                cfg.cache_seconds > 0 && e.expires > now && now.duration_since(e.created).as_secs() < cfg.cache_seconds
            });
            cache.bytes = cache.entries.values().map(|e| e.payload.len()).sum();
            while cache.bytes > cfg.cache_bytes || cache.entries.len() > 1000 {
                let oldest = cache.entries.iter().min_by_key(|(_, e)| e.used).unwrap().0.clone();
                cache.bytes -= cache.entries.remove(&oldest).unwrap().payload.len();
            }
        }
        let start = std::time::Instant::now();
        let fixture = || {
            let mut cache = Cache::default();
            for index in 0..1003 {
                let created = start - std::time::Duration::from_millis(index as u64);
                let expires = start + std::time::Duration::from_millis(50 + index as u64 * 3);
                let bytes = index % 11;
                cache.entries.insert(
                    index.to_string(),
                    Cached { payload: Bytes::from(vec![0u8; bytes]), created, expires, used: created },
                );
                cache.bytes += bytes;
                cache.next_expiry = Some(cache.next_expiry.map_or(expires, |next| next.min(expires)));
            }
            cache
        };
        for scenario in 0..8 {
            let (mut actual, mut expected) = (fixture(), fixture());
            for step in 0..40 {
                let cfg = Config {
                    cache_seconds: [60, 1, 60, 2, 0][(scenario + step / 9) % 5],
                    cache_bytes: [20_000, 2_000, 0, 20_000][(scenario + step / 7) % 4],
                    ..Default::default()
                };
                let now = start + std::time::Duration::from_millis(step as u64 * 100);
                actual.trim(&cfg, now);
                eager_trim(&mut expected, &cfg, now);
                assert_eq!(actual.bytes, expected.bytes, "scenario={scenario} step={step}");
                assert_eq!(actual.entries.len(), expected.entries.len(), "scenario={scenario} step={step}");
                assert!(actual.entries.keys().all(|key| expected.entries.contains_key(key)));
            }
        }
    }

    #[test]
    fn serialize_bounded_matches_json_bytes_and_enforces_limit() {
        let value = json!({"object":"list","model":"text-embedding-3-small","data":[{"embedding":[0.25,-0.5]}],"usage":{"prompt_tokens":0,"total_tokens":0},"fusebox_cache_hit":true});
        let expected = serde_json::to_vec(&value).unwrap();
        assert_eq!(serialize_bounded(&value, expected.len(), None).as_deref(), Some(expected.as_slice()));
        assert_eq!(
            serialize_bounded(&value, expected.len(), Some(expected.len())).as_deref(),
            Some(expected.as_slice())
        );
        assert_eq!(
            serialize_bounded(&value, expected.len() + 128, Some(expected.len())).as_deref(),
            Some(expected.as_slice())
        );
        assert!(serialize_bounded(&value, expected.len() - 1, None).is_none());
        assert!(serialize_bounded(&value, expected.len() - 1, Some(expected.len() - 1)).is_none());
        assert!(serialize_bounded(&value, 0, None).is_none());
    }
}

/// Google's embedding models (`gemini-embedding-001`, `text-embedding-005`, ...).
fn google_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.starts_with("gemini-embedding") || m.starts_with("text-embedding-0") || m.contains("multilingual-embedding")
}

/// Whether an account can embed with `model`.
fn serves(a: &Account, model: &str) -> bool {
    let api_key = matches!(*a.cred.read(), Credential::ApiKey { .. });
    match a.provider {
        Provider::Codex => api_key && (model.starts_with("text-embedding-") || a.resolve(model).is_some()),
        // A compatible provider that lists its models must list this one.
        Provider::Compat => a.models.is_empty() || a.resolve(model).is_some(),
        Provider::Gemini | Provider::Vertex => google_model(model),
        _ => false,
    }
}

/// The texts to embed. OpenAI also takes token ids, which only OpenAI-shaped upstreams read.
fn texts(input: &Value) -> Option<Vec<String>> {
    match input {
        Value::String(s) => Some(vec![s.clone()]),
        Value::Array(items) if items.iter().all(Value::is_string) => {
            Some(items.iter().filter_map(Value::as_str).map(String::from).collect())
        }
        _ => None,
    }
}

fn validate(body: &Value) -> Result<(), (u16, Value)> {
    let tokens = |v: &Value| v.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(|n| n.as_u64().is_some()));
    let text = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
    let input = &body["input"];
    if !(text(input)
        || tokens(input)
        || input.as_array().is_some_and(|a| !a.is_empty() && (a.iter().all(text) || a.iter().all(tokens))))
    {
        return Err(fail(400, "`input` must contain nonempty text or token arrays"));
    }
    if body.get("encoding_format").is_some_and(|v| !matches!(v.as_str(), Some("float" | "base64"))) {
        return Err(fail(400, "`encoding_format` must be `float` or `base64`"));
    }
    if body.get("dimensions").is_some_and(|v| !v.as_u64().is_some_and(|n| (1..=u32::MAX as u64).contains(&n))) {
        return Err(fail(400, "`dimensions` must be a positive integer"));
    }
    Ok(())
}

struct Failure {
    error: (u16, Value),
    /// Repeating a batch that already did work would duplicate its earlier chunks.
    completed: bool,
}

fn failure(error: (u16, Value), completed: bool) -> Failure {
    Failure { error, completed }
}

enum EmbedReply {
    Value(Value),
    Bytes(Bytes),
}

/// Zero-copy HTTP response path for `/v1/embeddings`: cache hits return their
/// pre-serialized JSON `Bytes` directly without cloning or re-encoding vectors.
pub async fn embeddings_response(app: Arc<App>, headers: HeaderMap, body: Value) -> Response {
    match run(app, headers, body, true).await {
        Ok(EmbedReply::Bytes(b)) => ([(header::CONTENT_TYPE, "application/json")], b).into_response(),
        Ok(EmbedReply::Value(v)) => axum::Json(v).into_response(),
        Err((status, body)) => {
            (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY), axum::Json(body)).into_response()
        }
    }
}

async fn run(
    app: Arc<App>,
    headers: HeaderMap,
    mut body: Value,
    pre_serialized: bool,
) -> Result<EmbedReply, (u16, Value)> {
    if crate::upstream::residency_requirement(&headers).map_err(|message| fail(400, message))?.is_some() {
        return Err(fail(400, "Codex subscription residency is unavailable on the embeddings endpoint"));
    }
    let Some(requested) = body["model"].as_str().map(str::trim).filter(|m| !m.is_empty()).map(str::to_string) else {
        return Err(fail(400, "`model` is required"));
    };
    if body["input"].is_null() {
        return Err(fail(400, "`input` is required"));
    }
    validate(&body)?;
    let admitted = match crate::policy::admit_model(&app, &headers, &requested) {
        Ok(admitted) => admitted,
        Err(d) => return Err(fail(d.status, d.message)),
    };
    if admitted.mapped.is_some() {
        body["model"] = admitted.model.clone().into();
    }
    let (only, model) = app.pool.route(&admitted.model);
    let mut tracker = Tracker::new(&app, Format::Chat, false, "http", &model);
    tracker.client_app(&headers);
    let mut candidates: Vec<Arc<Account>> = app
        .pool
        .all()
        .into_iter()
        .filter(|a| match &only {
            Some(Only::Provider(p)) => *p == a.provider,
            Some(Only::Prefix(x)) => a.prefix.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(x)),
            None => true,
        })
        .filter(|a| serves(a, &model) && !a.state.lock().disabled && a.cooling_until(&model).is_none())
        .collect();
    // Higher priorities first; a stable order otherwise.
    candidates.sort_by_key(|a| std::cmp::Reverse(a.priority));
    if candidates.is_empty() {
        let message = format!("no account can embed with `{model}` (add an OpenAI, compatible, Gemini or Vertex key)");
        tracker.finish(404, &Usage::default(), Some(message.clone()));
        return Err(fail(404, message));
    }
    let attempts = (app.cfg().request_retry as usize).clamp(1, 10);
    let mut last = None;
    for acct in candidates.into_iter().take(attempts) {
        let upstream = acct.resolve(&model).unwrap_or_else(|| model.clone());
        let cache_cfg = app.cfg().embeddings.clone();
        let cache_key =
            (cache_cfg.cache_seconds > 0).then(|| Cache::key(&headers, &acct, &upstream, &requested, &body));
        let cached = cache_key.as_deref().and_then(|key| app.embedding_cache.lock().get(key, &cache_cfg));
        if let Some(payload) = cached {
            tracker.cached(&acct);
            tracker.finish(200, &Usage::default(), None);
            return Ok(EmbedReply::Bytes(payload));
        }
        let result = match acct.provider {
            Provider::Gemini => google(&app, &acct, &headers, &upstream, &body, &mut tracker, false).await,
            Provider::Vertex => google(&app, &acct, &headers, &upstream, &body, &mut tracker, true).await,
            _ => openai(&app, &acct, &headers, &upstream, &body, &mut tracker).await,
        };
        match result {
            Ok((mut v, usage)) => {
                v["model"] = requested.into();
                if let Some(key) = cache_key {
                    let (reply, hit_bytes) = if pre_serialized {
                        if let Ok(miss_bytes) = serde_json::to_vec(&v) {
                            let hint = miss_bytes.len();
                            v["usage"] = json!({"prompt_tokens": 0, "total_tokens": 0});
                            v["fusebox_cache_hit"] = true.into();
                            let hit_bytes = serialize_bounded(&v, cache_cfg.cache_bytes, Some(hint));
                            (EmbedReply::Bytes(Bytes::from(miss_bytes)), hit_bytes)
                        } else {
                            (EmbedReply::Value(v), None)
                        }
                    } else {
                        let hit_bytes = if let Some(obj) = v.as_object_mut() {
                            let prev_usage = obj.insert("usage".into(), json!({"prompt_tokens": 0, "total_tokens": 0}));
                            let prev_hit = obj.insert("fusebox_cache_hit".into(), true.into());
                            let encoded = serialize_bounded(&v, cache_cfg.cache_bytes, None);
                            if let Some(obj) = v.as_object_mut() {
                                match prev_usage {
                                    Some(u) => {
                                        obj.insert("usage".into(), u);
                                    }
                                    None => {
                                        obj.remove("usage");
                                    }
                                }
                                match prev_hit {
                                    Some(h) => {
                                        obj.insert("fusebox_cache_hit".into(), h);
                                    }
                                    None => {
                                        obj.remove("fusebox_cache_hit");
                                    }
                                }
                            }
                            encoded
                        } else {
                            serialize_bounded(&v, cache_cfg.cache_bytes, None)
                        };
                        (EmbedReply::Value(v), hit_bytes)
                    };
                    if let Some(hit_bytes) = hit_bytes {
                        let mut cache = app.embedding_cache.lock();
                        // A completed request must not repopulate a cache disabled
                        // or resized while that request was running.
                        if app.cfg().embeddings == cache_cfg {
                            cache.insert(key, hit_bytes, &cache_cfg);
                        }
                    }
                    tracker.finish(200, &usage, None);
                    return Ok(reply);
                }
                tracker.finish(200, &usage, None);
                return Ok(EmbedReply::Value(v));
            }
            Err(Failure { error: (status, err), completed: false })
                if !crate::proxy::ambiguous_upstream_status(status) && (status == 429 || status >= 500) =>
            {
                tracker.attempt_result(status, None);
                let (until, reason) = (Utc::now() + chrono::Duration::seconds(30), format!("{status}: embeddings"));
                if status == 429 {
                    acct.rate_limit_for(tracker.epoch, &model, until, &reason);
                } else {
                    acct.cool_for(tracker.epoch, &model, until, &reason);
                }
                last = Some((status, err));
            }
            Err(Failure { error: (status, err), .. }) => {
                let msg = crate::proxy::error_message(&err.to_string());
                if crate::proxy::ambiguous_upstream_status(status) {
                    let failure =
                        crate::diagnostics::Failure::classified(crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME);
                    tracker.diagnostic_failure(failure.clone());
                    tracing::warn!(
                        request_id = tracker.request_id(),
                        account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                        status,
                        failure_kind = failure.kind,
                        "upstream embeddings timed out with unknown outcome; answering without a retry"
                    );
                    acct.attempt_error(tracker.epoch, format!("{status}: {msg}"), None);
                }
                tracker.finish(status, &Usage::default(), Some(msg));
                return Err((status, err));
            }
        }
    }
    let (status, err) = last.unwrap_or_else(|| fail(502, "no account could embed"));
    tracker.finish(status, &Usage::default(), Some(crate::proxy::error_message(&err.to_string())));
    Err((status, err))
}

async fn openai(
    app: &App,
    acct: &Arc<Account>,
    headers: &HeaderMap,
    model: &str,
    body: &Value,
    tracker: &mut Tracker,
) -> Result<(Value, Usage), Failure> {
    let (base, auth) = openai_base(app, acct, headers, model, body);
    let mut req = body.clone();
    req["model"] = model.into();
    let v = request(app, acct, &format!("{base}/embeddings"), &auth, &req, model, tracker)
        .await
        .map_err(|e| failure(e, false))?;
    let tokens = v["usage"]["prompt_tokens"].as_u64();
    if let Some(c) = tracker.usage_tap() {
        c.wire(&v);
        c.embedding(tokens, false);
    }
    let usage = Usage { input: tokens.unwrap_or(0), ..Default::default() };
    Ok((v, usage))
}

/// The provider's URL for a Google model, as chat requests would use it.
fn google_url(app: &App, acct: &Account, headers: &HeaderMap, model: &str) -> (String, Vec<(String, String)>) {
    let cfg = app.cfg();
    let t = Target {
        acct,
        cfg: &cfg,
        client_headers: headers,
        model,
        wire: Format::Gemini,
        passthrough: true,
        stream: false,
        count_tokens: false,
        cache_key: None,
        provider_session: None,
        cache_defaults: true,
        siwc: None,
    };
    let p = upstream::prepare(&t, json!({}));
    (p.url, p.headers)
}

fn response(vectors: Vec<Value>, tokens: u64, encoding: &str) -> Result<(Value, Usage), (u16, Value)> {
    let mut data = Vec::with_capacity(vectors.len());
    for (i, e) in vectors.into_iter().enumerate() {
        let values = e
            .as_array()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| fail(502, "upstream returned an invalid embedding"))?;
        let mut bytes = (encoding == "base64").then(|| Vec::with_capacity(values.len() * 4));
        for value in values {
            let n = value.as_f64().ok_or_else(|| fail(502, "upstream returned a nonnumeric embedding"))? as f32;
            if !n.is_finite() {
                return Err(fail(502, "upstream returned an out-of-range embedding"));
            }
            if let Some(bytes) = &mut bytes {
                bytes.extend_from_slice(&n.to_le_bytes());
            }
        }
        let embedding = if let Some(bytes) = bytes {
            Value::String(base64::engine::general_purpose::STANDARD.encode(bytes))
        } else {
            e
        };
        data.push(json!({ "object": "embedding", "index": i, "embedding": embedding }));
    }
    let v = json!({ "object": "list", "data": data, "usage": { "prompt_tokens": tokens, "total_tokens": tokens } });
    Ok((v, Usage { input: tokens, ..Default::default() }))
}

async fn request(
    app: &App,
    acct: &Arc<Account>,
    url: &str,
    auth: &[(String, String)],
    body: &Value,
    model: &str,
    tracker: &mut Tracker,
) -> Result<Value, (u16, Value)> {
    tracker.attempt(acct);
    tracker.embedding_route(acct, model, url);
    if let Some(c) = tracker.usage_tap() {
        c.model(model);
    }
    let resp = match send(app, acct, url, auth, body).await {
        Ok(resp) => resp,
        Err(error) => {
            if let Some(c) = tracker.usage_tap() {
                c.headers(&HeaderMap::new(), error.0);
            }
            return Err(error);
        }
    };
    if let Some(c) = tracker.usage_tap() {
        c.headers(resp.headers(), resp.status().as_u16());
    }
    read_json(resp).await
}

struct ChunkUsage {
    analytics: crate::usage::capture::RequestUsage,
    app: Arc<App>,
    _load: crate::accounts::RequestLoad,
    finished: bool,
}
impl ChunkUsage {
    fn finish(&mut self, status: u16) {
        if let Some(o) = self.analytics.finish(Some(status), None, false) {
            self.app.stats.performance.lock().attempt(&o, "http");
        }
        self.finished = true;
    }
}
impl Drop for ChunkUsage {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(499);
        }
    }
}

async fn google(
    app: &Arc<App>,
    acct: &Arc<Account>,
    headers: &HeaderMap,
    model: &str,
    body: &Value,
    tracker: &mut Tracker,
    vertex: bool,
) -> Result<(Value, Usage), Failure> {
    let texts = texts(&body["input"]).ok_or_else(|| failure(fail(400, "Google embeddings take text input"), false))?;
    tracker.embedding_attempt(acct);
    let (url, auth) = google_url(app, acct, headers, model);
    let method = if vertex { ":predict" } else { ":batchEmbedContents" };
    let url = url.replace(":generateContent", method).replace(":streamGenerateContent", method);
    let limit = if !vertex {
        100
    } else if model.starts_with("gemini-embedding") {
        1
    } else {
        5
    };
    tracker.embedding_route(acct, model, &url);
    let mut jobs = texts.chunks(limit).enumerate().map(|(index, chunk)| {
        let mut req = if vertex {
            json!({"instances":chunk.iter().map(|t|json!({"content":t})).collect::<Vec<_>>(),"parameters":{"autoTruncate":false}})
        } else {
            json!({"requests":chunk.iter().map(|t|json!({"model":format!("models/{model}"),"content":{"parts":[{"text":t}]}})).collect::<Vec<_>>()})
        };
        if let Some(d) = body["dimensions"].as_u64() {
            if vertex { req["parameters"]["outputDimensionality"] = d.into(); }
            else { for r in req["requests"].as_array_mut().unwrap() { r["outputDimensionality"] = d.into(); } }
        }
        (index, req, chunk.len(), chunk.iter().map(|t|(t.len() as u64).div_ceil(4)).sum::<u64>())
    });
    let mut pending = FuturesUnordered::new();
    let concurrency = app.cfg().embeddings.concurrency.clamp(1, 16);
    let mut launched = 0usize;
    let mut results = Vec::new();
    let mut first_error = None;
    // A chunk that failed validation after a successful response was still executed.
    let mut executed_failure = false;
    let mut exhausted = false;
    let mut final_chunk = None;
    loop {
        while first_error.is_none() && !exhausted && pending.len() < concurrency {
            let Some((index, req, count, estimate)) = jobs.next() else {
                exhausted = true;
                break;
            };
            launched += 1;
            let child = ChunkUsage {
                analytics: tracker.embedding_child(acct, index, model),
                app: app.clone(),
                _load: crate::accounts::RequestLoad::new(acct),
                finished: false,
            };
            pending.push(google_chunk(app, acct, &url, &auth, req, index, count, estimate, vertex, child));
        }
        let Some((index, result, mut child)) = pending.next().await else {
            break;
        };
        let chunk_status = result.as_ref().err().map_or(200, |(e, _)| e.0);
        match result {
            Ok((vectors, tokens)) => {
                tracker.embedding_progress(tokens, !vertex);
                results.push((index, vectors, tokens));
            }
            Err((error, executed)) => {
                tracker.embedding_progress(None, false);
                executed_failure |= executed;
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if pending.is_empty() && (launched == texts.len().div_ceil(limit) || first_error.is_some()) {
            // Final response validation can still fail after successful chunks.
            final_chunk = Some((child, chunk_status));
        } else {
            child.finish(chunk_status);
        }
        // Drain in-flight work after failure so its usage survives, but schedule no new chunks.
    }
    let outcome = (|| {
        if let Some(error) = first_error {
            return Err(failure(error, launched > 1 || !results.is_empty() || executed_failure));
        }
        results.sort_by_key(|(index, _, _)| *index);
        let mut vectors = Vec::with_capacity(texts.len());
        let mut tokens = Some(0u64);
        for (_, values, count) in results {
            vectors.extend(values);
            tokens = tokens.zip(count).map(|(a, b)| a + b);
        }
        let (mut output, usage) =
            response(vectors, tokens.unwrap_or(0), body["encoding_format"].as_str().unwrap_or("float"))
                .map_err(|e| failure(e, true))?;
        if tokens.is_none() {
            output.as_object_mut().unwrap().remove("usage");
        }
        Ok((output, usage))
    })();
    if let Some((mut child, status)) = final_chunk {
        if let Some(c) = child.analytics.tap() {
            c.logical_result(outcome.is_ok());
        }
        child.finish(status);
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn google_chunk(
    app: &App,
    acct: &Arc<Account>,
    url: &str,
    auth: &[(String, String)],
    req: Value,
    index: usize,
    expected: usize,
    estimate: u64,
    vertex: bool,
    child: ChunkUsage,
) -> (usize, Result<(Vec<Value>, Option<u64>), ((u16, Value), bool)>, ChunkUsage) {
    let result = async {
        let resp = send(app, acct, url, auth, &req).await.map_err(|e| (e, false))?;
        if let Some(c) = child.analytics.tap() {
            c.headers(resp.headers(), resp.status().as_u16());
        }
        let v = read_json(resp).await.map_err(|e| (e, false))?;
        // The provider has done this chunk's work from here on; retrying elsewhere would repeat it.
        let executed = |e: (u16, Value)| (e, true);
        let (vectors, tokens) = if vertex {
            let predictions = v["predictions"]
                .as_array()
                .ok_or_else(|| executed(fail(502, "Vertex returned invalid predictions")))?;
            let counts: Option<Vec<u64>> = predictions
                .iter()
                .map(|p| {
                    p["embeddings"]["statistics"]["token_count"]
                        .as_f64()
                        .filter(|n| {
                            n.is_finite() && *n >= 0. && n.fract() == 0. && *n <= crate::usage::types::MAX_TOKENS as f64
                        })
                        .map(|n| n as u64)
                })
                .collect();
            let tokens = counts.map(|c| c.into_iter().sum());
            if let Some(c) = child.analytics.tap() {
                c.embedding(tokens, false);
            }
            if predictions.iter().any(|p| p["embeddings"]["statistics"]["truncated"] == true) {
                return Err(executed(fail(400, "Vertex truncated embedding input despite autoTruncate=false")));
            }
            (predictions.iter().map(|p| p["embeddings"]["values"].clone()).collect::<Vec<_>>(), tokens)
        } else {
            if let Some(c) = child.analytics.tap() {
                c.embedding(Some(estimate), true);
            }
            (v["embeddings"].as_array().into_iter().flatten().map(|p| p["values"].clone()).collect(), Some(estimate))
        };
        if vectors.len() != expected {
            return Err(executed(fail(502, "Google returned a different number of embeddings")));
        }
        Ok((vectors, tokens))
    }
    .await;
    (index, result, child)
}

#[cfg(test)]
mod optimization_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_and_models() {
        assert_eq!(texts(&json!("hi")), Some(vec!["hi".to_string()]));
        assert_eq!(texts(&json!(["a", "b"])), Some(vec!["a".to_string(), "b".to_string()]));
        assert_eq!(texts(&json!([[1, 2]])), None);
        assert!(google_model("gemini-embedding-001"));
        assert!(google_model("text-embedding-005"));
        assert!(!google_model("text-embedding-3-small"));
        let (v, usage) = response(vec![json!([0.1]), json!([0.2])], 7, "float").unwrap();
        assert_eq!(v["data"][1]["index"], 1);
        assert_eq!(v["usage"]["total_tokens"], 7);
        assert_eq!(usage.input, 7);
    }

    #[test]
    fn base64_contains_little_endian_float32_values() {
        let (v, _) = response(vec![json!([0.5, -0.25, 1.0])], 3, "base64").unwrap();
        let bytes =
            base64::engine::general_purpose::STANDARD.decode(v["data"][0]["embedding"].as_str().unwrap()).unwrap();
        assert_eq!(bytes, [0.5_f32, -0.25, 1.0].into_iter().flat_map(f32::to_le_bytes).collect::<Vec<_>>());
        assert!(response(vec![json!(["bad"])], 0, "float").is_err());
        assert!(response(vec![json!([1e300])], 0, "base64").is_err());
    }

    #[test]
    fn invalid_options_and_empty_inputs_are_rejected() {
        for input in [json!(""), json!([]), json!([""]), json!([[]]), json!([-1]), json!(["x", 1])] {
            assert_eq!(validate(&json!({"input":input})).unwrap_err().0, 400);
        }
        for options in [
            json!({"encoding_format":"hex"}),
            json!({"encoding_format":null}),
            json!({"dimensions":0}),
            json!({"dimensions":1.5}),
            json!({"dimensions":"3"}),
        ] {
            let mut body = options;
            body["input"] = "hi".into();
            assert_eq!(validate(&body).unwrap_err().0, 400);
        }
        for input in [json!("hi"), json!(["a", "b"]), json!([1, 2]), json!([[1], [2, 3]])] {
            assert!(validate(&json!({"input":input,"dimensions":3,"encoding_format":"base64"})).is_ok());
        }
    }

    #[tokio::test]
    async fn embeddings_do_not_replay_after_524_or_504_while_522_and_503_fail_over() {
        let calls: Arc<parking_lot::Mutex<Vec<&'static str>>> = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mode: Arc<parking_lot::Mutex<&'static str>> = Arc::new(parking_lot::Mutex::new("cf_524_html"));
        let cf_html = "<!DOCTYPE html><html><head><title>524: A timeout occurred</title></head></html>";
        let gw_html = "<html><head><title>504 Gateway Time-out</title></head></html>";

        let primary = {
            let (calls, mode) = (calls.clone(), mode.clone());
            move || {
                let (calls, mode) = (calls.clone(), mode.clone());
                async move {
                    calls.lock().push("primary");
                    match *mode.lock() {
                        "cf_524_html" => {
                            (StatusCode::from_u16(524).unwrap(), [(header::CONTENT_TYPE, "text/html")], cf_html)
                                .into_response()
                        }
                        "504_html" => (StatusCode::GATEWAY_TIMEOUT, [(header::CONTENT_TYPE, "text/html")], gw_html)
                            .into_response(),
                        "522" => (StatusCode::from_u16(522).unwrap(), "connection timed out").into_response(),
                        "503" => (StatusCode::SERVICE_UNAVAILABLE, "temporarily unavailable").into_response(),
                        other => panic!("unexpected embeddings mode {other}"),
                    }
                }
            }
        };
        let backup = {
            let calls = calls.clone();
            move || {
                let calls = calls.clone();
                async move {
                    calls.lock().push("backup");
                    axum::Json(json!({
                        "object": "list",
                        "data": [{"object": "embedding", "index": 0, "embedding": [0.25, 0.5]}],
                        "model": "text-embedding-3-small",
                        "usage": {"prompt_tokens": 2, "total_tokens": 2}
                    }))
                    .into_response()
                }
            }
        };

        let router = axum::Router::new()
            .route("/primary/v1/embeddings", axum::routing::post(primary))
            .route("/backup/v1/embeddings", axum::routing::post(backup));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let alias = crate::config::ModelAlias { name: "text-embedding-3-small".into(), alias: None };
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            request_retry: 3,
            openai_compatibility: vec![
                crate::config::CompatEntry {
                    name: "primary".into(),
                    base_url: format!("{origin}/primary/v1"),
                    priority: 10,
                    models: vec![alias.clone()],
                    ..Default::default()
                },
                crate::config::CompatEntry {
                    name: "backup".into(),
                    base_url: format!("{origin}/backup/v1"),
                    priority: 0,
                    models: vec![alias],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let req = || json!({"model": "text-embedding-3-small", "input": "hello"});

        for (case, want_status) in [("cf_524_html", 524), ("504_html", 504)] {
            calls.lock().clear();
            *mode.lock() = case;
            let Err((status, body)) = run(app.clone(), HeaderMap::new(), req(), false).await else {
                panic!("{case}: expected error reply");
            };
            assert_eq!(status, want_status, "{case}: {body}");
            assert_eq!(*calls.lock(), ["primary"], "{case} replayed embeddings");
            let msg = body["error"]["message"].as_str().unwrap_or_default();
            assert!(msg.contains("outcome unknown"), "{case}: {msg}");
            assert!(!msg.contains("<!DOCTYPE") && !msg.contains("<html"), "{case} leaked HTML: {msg}");
            let log = app.stats.recent.lock().back().cloned().unwrap();
            assert_eq!(log.status, want_status);
            assert_eq!(log.failure_kind, Some(crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME));
            for acct in app.pool.all() {
                assert!(acct.cooling_until("text-embedding-3-small").is_none(), "{case} cooled account");
            }
        }

        for case in ["522", "503"] {
            calls.lock().clear();
            *mode.lock() = case;
            if let Err((status, body)) = run(app.clone(), HeaderMap::new(), req(), false).await {
                panic!("embeddings control {case} failed: {status}: {body}");
            }
            assert_eq!(*calls.lock(), ["primary", "backup"], "embeddings control {case}");
            for acct in app.pool.all() {
                let mut st = acct.state.lock();
                st.cooldowns.clear();
                st.quota_cooldowns.clear();
            }
        }

        server.abort();
    }
}
