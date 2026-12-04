//! Read-only T3 Code telemetry reader (`statev2.sqlite`).
//!
//! Reads only allowlisted operational metadata from T3 Code's local projection tables:
//! active runs, completed/failed/cancelled turn timestamps, turn-item generation spans,
//! models, provider names, and `turnTokenUsage` counters. Prompt text, message bodies,
//! tool payloads, titles, working directories, and secrets are never read or sent.
use super::{
    imports,
    types::{MAX_TOKENS, Observation, Speed, Tokens, stream_ms, valid_label},
};
use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, UNIX_EPOCH},
};

pub const PARSER: &str = "t3-sqlite-2026-12-04-v1";
pub const MAX_LIVE_ACTIVE: usize = 64;
pub const MAX_LIVE_TURNS: usize = 64;
pub const MAX_LIVE_PROVIDERS: usize = 8;
/// How far back live turn recovery looks (matches the Overview's 60-minute load chart).
const LIVE_WINDOW_MS: i64 = 60 * 60 * 1000;
const SESSION_ACTIVE_MS: i64 = 5 * 60 * 1000;
const SESSION_ONGOING_MS: i64 = 30 * 60 * 1000;
const MAX_USAGE_BACKFILL_PER_PASS: usize = 200;
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
/// 2020-01-01, before which no timestamp is real.
const EARLIEST_MS: i64 = 1_577_836_800_000;

/// Which external tool produced a live activity snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveSource {
    T3Code,
}
impl LiveSource {
    pub fn name(self) -> &'static str {
        match self {
            Self::T3Code => "t3_code",
        }
    }
}

/// One in-flight run observed in T3 Code right now.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveActiveRun {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub session_id: String,
    pub started_at_ms: i64,
}

/// Active (5-minute) and ongoing (30-minute) thread counts for one provider.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveProviderSessions {
    pub provider: String,
    pub sessions_5m: u32,
    pub ongoing_30m: u32,
}

/// One finished turn observed in T3 Code (completed, failed, cancelled, or interrupted).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveTurn {
    /// Stable opaque turn identity (`turn:<sha256>`), used for server-side deduplication.
    pub turn_id: String,
    /// Fusebox provider name (`antigravity`, `claude`, `codex`, `meta`).
    pub provider: String,
    pub model: String,
    /// Opaque SHA-256 fingerprint of the T3 Code thread ID.
    pub session_id: String,
    pub completed_at_ms: i64,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_ms: Option<u64>,
    /// HTTP-equivalent outcome: 200 completed, 499 cancelled/interrupted, 502 failed.
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    pub tokens: Tokens,
    pub completeness: String,
}

/// Live activity snapshot sent alongside collector usage batches.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveReport {
    pub source: LiveSource,
    pub reported_at_ms: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active: Vec<LiveActiveRun>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<LiveProviderSessions>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<LiveTurn>,
}

fn allowed_live_provider(provider: &str) -> bool {
    matches!(provider, "antigravity" | "claude" | "codex" | "meta")
}

/// Maps a Fusebox live provider name to the persistent Usage ledger provider name.
pub fn usage_provider(live_provider: &str) -> Option<&'static str> {
    match live_provider {
        "antigravity" => Some("antigravity"),
        "claude" => Some("anthropic"),
        "codex" => Some("openai"),
        "meta" => Some("meta"),
        _ => None,
    }
}

/// Maps a Fusebox live provider name to the native history import source that covers it.
pub fn native_history_source(live_provider: &str) -> Option<&'static str> {
    match live_provider {
        "antigravity" => Some("antigravity"),
        "claude" => Some("claude_code"),
        "codex" => Some("codex"),
        _ => None,
    }
}

/// Normalizes a T3 Code provider identifier (`antigravity`, `claudeAgent`, `codex_<uuid>`,
/// `muse`, …) into Fusebox's provider name.
pub fn normalize_provider(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "antigravity" || lower.starts_with("antigravity_") || lower.starts_with("antigravity-") {
        Some("antigravity")
    } else if lower == "claude"
        || lower == "claudeagent"
        || lower == "claude_agent"
        || lower == "anthropic"
        || lower.starts_with("claudeagent_")
        || lower.starts_with("claude_")
    {
        Some("claude")
    } else if lower == "codex" || lower == "openai" || lower.starts_with("codex_") {
        Some("codex")
    } else if lower == "muse" || lower == "meta" || lower.starts_with("muse_") {
        Some("meta")
    } else {
        None
    }
}

/// Parses `--t3-providers` CLI values into a deduplicated set of Fusebox provider names.
pub fn parse_providers(raw: &[String]) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for item in raw {
        for part in item.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(name) = normalize_provider(trimmed) else {
                bail!("unsupported --t3-providers value '{trimmed}'; expected antigravity, claude, codex, or meta");
            };
            out.insert(name.to_string());
        }
    }
    if out.is_empty() {
        bail!("--t3-providers must name at least one provider");
    }
    Ok(out)
}

fn valid_hex_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_turn_id(s: &str) -> bool {
    s.len() == 69 && s.starts_with("turn:") && s[5..].bytes().all(|b| b.is_ascii_hexdigit())
}

impl LiveReport {
    /// Bounds and validates a live activity snapshot from a collector before touching server state.
    pub fn valid(&self) -> bool {
        let now = Utc::now().timestamp_millis();
        let time_ok = |ms: i64| (EARLIEST_MS..=now + 86_400_000).contains(&ms);
        if !time_ok(self.reported_at_ms)
            || self.active.len() > MAX_LIVE_ACTIVE
            || self.sessions.len() > MAX_LIVE_PROVIDERS
            || self.turns.len() > MAX_LIVE_TURNS
        {
            return false;
        }
        let active_ok = self.active.iter().all(|a| {
            allowed_live_provider(&a.provider)
                && valid_hex_hash(&a.session_id)
                && time_ok(a.started_at_ms)
                && a.model.as_deref().is_none_or(|m| !m.is_empty() && valid_label(m).is_ok())
        });
        let mut seen_providers = HashSet::new();
        let sessions_ok = self.sessions.iter().all(|s| {
            allowed_live_provider(&s.provider)
                && seen_providers.insert(s.provider.as_str())
                && s.sessions_5m <= 10_000
                && s.ongoing_30m <= 10_000
        });
        let turns_ok = self.turns.iter().all(|t| {
            valid_turn_id(&t.turn_id)
                && allowed_live_provider(&t.provider)
                && !t.model.is_empty()
                && valid_label(&t.model).is_ok()
                && valid_hex_hash(&t.session_id)
                && time_ok(t.completed_at_ms)
                && t.latency_ms <= 86_400_000
                && t.ttft_ms.is_none_or(|v| v <= t.latency_ms)
                && t.stream_ms.is_none_or(|v| v <= t.latency_ms)
                && matches!(t.status, 200 | 499 | 502)
                && t.speed.as_deref().is_none_or(|s| matches!(s, "standard" | "fast" | "ultrafast"))
                && matches!(t.completeness.as_str(), "complete" | "partial" | "missing")
                && t.tokens.validate().is_ok()
        });
        active_ok && sessions_ok && turns_ok
    }
}

impl LiveTurn {
    /// Converts a finished T3 Code turn into a persistent `Observation` for the Usage ledger.
    /// Returns `None` when the turn reported no token counts (e.g. early failure/cancellation).
    pub fn to_observation(&self) -> Option<Observation> {
        let has_tokens = self.tokens.input.is_some()
            || self.tokens.cache_read.is_some()
            || self.tokens.cache_write.is_some()
            || self.tokens.output.is_some();
        if !has_tokens {
            return None;
        }
        let provider = usage_provider(&self.provider)?;
        let mut o = Observation::new("t3_code", self.turn_id.clone(), provider, self.completed_at_ms);
        o.parser_version = PARSER.into();
        if !self.model.is_empty() && self.model != "unknown" {
            o.actual_model = Some(self.model.clone());
        }
        o.session_id = Some(self.session_id.clone());
        let tier = self.speed.as_deref().unwrap_or("standard");
        o.service_tier = Some(tier.into());
        o.set_requested_speed(Some(tier));
        o.tokens = self.tokens.clone();
        o.completeness = self.completeness.clone();
        o.validate().ok()?;
        Some(o)
    }
}

/// Output of one poll of T3 Code's `statev2.sqlite`.
#[derive(Debug, Default)]
pub struct PollOutcome {
    pub report: Option<LiveReport>,
    pub observations: Vec<Observation>,
    /// Turn markers to persist into `usage_collector_t3_seen` atomically with outbox inserts.
    pub seen_updates: Vec<SeenUpdate>,
    pub active_count: usize,
}

#[derive(Debug, Clone)]
pub struct SeenUpdate {
    pub turn_id: String,
    pub live_sent: bool,
    pub usage_sent: bool,
    pub completed_at_ms: i64,
}

type FileStamp = (Option<(u64, u128)>, Option<(u64, u128)>);

fn stat_pair(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    Some((meta.len(), modified))
}

fn db_stamp(db: &Path) -> FileStamp {
    let mut wal = db.as_os_str().to_os_string();
    wal.push("-wal");
    (stat_pair(db), stat_pair(Path::new(&wal)))
}

fn open_readonly(path: &Path) -> Result<Connection> {
    if !path.is_absolute() {
        bail!("--t3-db must be an absolute path");
    }
    let meta = fs::symlink_metadata(path).map_err(|_| anyhow!("t3 database unavailable"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("--t3-db must name a regular file, not a symlink");
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(|_| anyhow!("t3 database unavailable"))?;
    conn.busy_timeout(Duration::from_millis(500))?;
    conn.pragma_update(None, "query_only", "ON")?;
    Ok(conn)
}

fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s).ok().map(|dt| dt.timestamp_millis())
}

fn format_ms_rfc3339(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).unwrap_or_else(Utc::now).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn hash_id(raw: &str) -> String {
    imports::hash(raw.as_bytes())
}

fn turn_identity(provider_turn_id: &str) -> String {
    format!("turn:{}", hash_id(provider_turn_id))
}

/// Extracts provider name from `provider_turn_id` when the joined run row is absent
/// (e.g. `"provider-turn:provider:antigravity:native-turn:..."`).
fn provider_from_turn_id(turn_id: &str) -> Option<&'static str> {
    let rest = turn_id.strip_prefix("provider-turn:provider:")?;
    let name = rest.split(':').next()?;
    normalize_provider(name)
}

fn extract_speed(run_payload: Option<&Value>) -> String {
    let Some(options) = run_payload.and_then(|v| v.pointer("/modelSelection/options")).and_then(Value::as_array) else {
        return "standard".into();
    };
    for opt in options {
        let id = opt.get("id").and_then(Value::as_str).unwrap_or("");
        match id {
            "fastMode" | "fast_mode" if opt.get("value").and_then(Value::as_bool) == Some(true) => {
                return Speed::Fast.as_str().into();
            }
            "speed" | "serviceTier" | "service_tier" => {
                if let Some(s) = opt.get("value").and_then(Value::as_str) {
                    return Speed::from_tier(Some(s)).as_str().into();
                }
            }
            _ => {}
        }
    }
    "standard".into()
}

fn extract_model(turn_payload: &Value, run_payload: Option<&Value>) -> String {
    let from_turn = turn_payload.get("model").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let from_usage = turn_payload
        .pointer("/turnTokenUsage/models/0")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let from_run = run_payload
        .and_then(|v| v.pointer("/modelSelection/model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let candidate = from_turn.or(from_usage).or(from_run).unwrap_or("unknown");
    if valid_label(candidate).is_ok() { candidate.to_string() } else { "unknown".into() }
}

fn u64_field(obj: &Value, key: &str) -> Option<u64> {
    obj.get(key).and_then(Value::as_u64).filter(|v| *v <= MAX_TOKENS)
}

/// Parses T3 Code's `turnTokenUsage` object into Fusebox's disjoint `Tokens` categories.
/// In T3 Code, `inputTokens` is inclusive of `cachedInputTokens + cacheCreationTokens`,
/// and `outputTokens` is inclusive of `reasoningTokens`.
fn parse_turn_tokens(turn_payload: &Value) -> (Tokens, String, bool) {
    let Some(u) = turn_payload.get("turnTokenUsage").filter(|v| v.is_object()) else {
        return (Tokens::default(), "missing".into(), false);
    };
    let usage_status = u.get("usageStatus").and_then(Value::as_str).unwrap_or("");
    let has_subagents = u.get("hasSubagents").and_then(Value::as_bool).unwrap_or(false);
    if usage_status == "unavailable" {
        return (Tokens::default(), "missing".into(), has_subagents);
    }
    let inclusive_in = u64_field(u, "inputTokens");
    let cache_read = u64_field(u, "cachedInputTokens");
    let cache_write = u64_field(u, "cacheCreationTokens");
    let output = u64_field(u, "outputTokens");
    let reasoning = u64_field(u, "reasoningTokens");

    if inclusive_in.is_none() && output.is_none() && cache_read.is_none() && cache_write.is_none() {
        return (Tokens::default(), "missing".into(), has_subagents);
    }

    let cached_sum = cache_read.unwrap_or(0).saturating_add(cache_write.unwrap_or(0));
    let uncached_input = match inclusive_in {
        Some(total) => total.checked_sub(cached_sum),
        None => None,
    };
    let valid_reasoning = match (reasoning, output) {
        (Some(r), Some(o)) if r <= o => Some(r),
        (Some(_), Some(_)) => None,
        (r, None) => r,
        (None, _) => None,
    };
    let tokens = Tokens {
        input: uncached_input,
        cache_read: cache_read.or_else(|| uncached_input.map(|_| 0)),
        cache_write: cache_write.or_else(|| uncached_input.map(|_| 0)),
        output,
        reasoning: valid_reasoning,
        ..Tokens::default()
    };
    if tokens.validate().is_err() {
        return (Tokens::default(), "missing".into(), has_subagents);
    }
    let completeness = if usage_status == "complete" && !has_subagents && tokens.total().is_some() {
        "complete"
    } else if tokens.input.is_some() || tokens.output.is_some() {
        "partial"
    } else {
        "missing"
    };
    (tokens, completeness.into(), has_subagents)
}

/// Computes `(ttft_ms, stream_ms)` from a turn's `orchestration_v2_projection_turn_items`.
/// `ttft_ms` is the wait until the first `reasoning` or `assistant_message` item starts.
/// `stream_ms` is the merged duration of top-level `reasoning` and `assistant_message` spans
/// (excluding tool execution and inter-step TTFT waits), only returned for completed turns
/// without subagents that satisfy Fusebox's output-speed bounds.
fn compute_turn_timings(
    conn: &Connection,
    provider_turn_id: &str,
    span_ms: (i64, i64),
    completed: bool,
    has_subagents: bool,
    output_tokens: Option<u64>,
) -> (Option<u64>, Option<u64>) {
    let (turn_start_ms, turn_end_ms) = span_ms;
    let latency_ms = u64::try_from(turn_end_ms - turn_start_ms).unwrap_or(0).min(86_400_000);
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT type, parent_item_id, payload_json \
         FROM orchestration_v2_projection_turn_items \
         WHERE provider_turn_id = ?1",
    ) else {
        return (None, None);
    };
    let Ok(rows) = stmt.query_map([provider_turn_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?))
    }) else {
        return (None, None);
    };
    let mut first_gen_ms: Option<i64> = None;
    let mut intervals: Vec<(i64, i64)> = Vec::new();
    for row in rows.flatten() {
        let (kind, parent, payload_text) = row;
        if !matches!(kind.as_str(), "reasoning" | "assistant_message") || parent.is_some() {
            continue;
        }
        let Ok(payload) = serde_json::from_str::<Value>(&payload_text) else { continue };
        let Some(start) = payload.get("startedAt").and_then(Value::as_str).and_then(parse_rfc3339_ms) else {
            continue;
        };
        if start >= turn_start_ms && start <= turn_end_ms {
            first_gen_ms = Some(first_gen_ms.map_or(start, |prev| prev.min(start)));
        }
        let end = payload
            .get("completedAt")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_ms)
            .unwrap_or(turn_end_ms)
            .min(turn_end_ms);
        let clamped_start = start.max(turn_start_ms);
        if end > clamped_start {
            intervals.push((clamped_start, end));
        }
    }
    let ttft_ms = first_gen_ms.and_then(|first| u64::try_from(first - turn_start_ms).ok()).filter(|v| *v <= latency_ms);
    if !completed || has_subagents || intervals.is_empty() {
        return (ttft_ms, None);
    }
    let Some(out) = output_tokens.filter(|&n| n > 0) else {
        return (ttft_ms, None);
    };
    // Merge overlapping spans so concurrent chunks never double-count generation time.
    intervals.sort_unstable();
    let mut merged_ms: u64 = 0;
    let mut cur = intervals[0];
    for (s, e) in intervals.into_iter().skip(1) {
        if s <= cur.1 {
            cur.1 = cur.1.max(e);
        } else {
            merged_ms = merged_ms.saturating_add((cur.1 - cur.0) as u64);
            cur = (s, e);
        }
    }
    merged_ms = merged_ms.saturating_add((cur.1 - cur.0) as u64);
    let valid_stream = stream_ms(out, Some(0), merged_ms).filter(|&s| s <= latency_ms);
    (ttft_ms, valid_stream)
}

fn status_code(status: &str) -> Option<u16> {
    match status {
        "completed" => Some(200),
        "cancelled" | "interrupted" => Some(499),
        "failed" => Some(502),
        _ => None,
    }
}

/// Stateful incremental reader for T3 Code's `statev2.sqlite`.
pub struct T3Reader {
    db_path: PathBuf,
    providers: BTreeSet<String>,
    force_usage: bool,
    every: Duration,
    last_stamp: Option<FileStamp>,
    last_sweep: Option<Instant>,
    last_report_at: Option<Instant>,
    last_active: Vec<LiveActiveRun>,
    last_sessions: Vec<LiveProviderSessions>,
    tracked_threads: HashSet<String>,
    /// Turn IDs already emitted in the live stream during this process lifetime.
    emitted_live: HashSet<String>,
    /// Watermark (ms) of the latest turn completion seen in sweeps.
    sweep_watermark_ms: Option<i64>,
}

impl T3Reader {
    pub fn new(db_path: PathBuf, providers: BTreeSet<String>, force_usage: bool, every_secs: u64) -> Result<Self> {
        if !db_path.is_absolute() {
            bail!("--t3-db must be an absolute path");
        }
        if every_secs < 2 {
            bail!("--t3-every must be 2 seconds or more");
        }
        if providers.is_empty() {
            bail!("--t3-providers must name at least one provider");
        }
        Ok(Self {
            db_path,
            providers,
            force_usage,
            every: Duration::from_secs(every_secs),
            last_stamp: None,
            last_sweep: None,
            last_report_at: None,
            last_active: Vec::new(),
            last_sessions: Vec::new(),
            tracked_threads: HashSet::new(),
            emitted_live: HashSet::new(),
            sweep_watermark_ms: None,
        })
    }

    pub fn interval(&self) -> Duration {
        self.every
    }

    /// Initializes the local `usage_collector_t3_seen` table in the collector's outbox DB.
    pub fn init_local(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS usage_collector_t3_seen(\
                turn_id TEXT PRIMARY KEY,\
                live_sent INTEGER NOT NULL DEFAULT 0,\
                usage_sent INTEGER NOT NULL DEFAULT 0,\
                completed_at_ms INTEGER NOT NULL\
             );\
             CREATE INDEX IF NOT EXISTS usage_collector_t3_seen_at \
                ON usage_collector_t3_seen(completed_at_ms);",
        )?;
        Ok(())
    }

    /// Polls T3 Code's database once. `covered_native_sources` names the native history
    /// sources currently enabled on this collector (`antigravity`, `claude_code`, `codex`);
    /// persistent `t3_code` usage observations are emitted automatically for watched providers
    /// not already covered by an enabled native root, or for all watched providers when
    /// `force_usage` (`--t3-usage`) is true.
    pub fn poll(
        &mut self,
        local_conn: &Connection,
        covered_native_sources: &HashSet<String>,
        force_send: bool,
    ) -> Result<PollOutcome> {
        Self::init_local(local_conn)?;
        let now_ms = Utc::now().timestamp_millis();
        let now_inst = Instant::now();
        let stamp = db_stamp(&self.db_path);
        let file_changed = self.last_stamp.as_ref() != Some(&stamp);
        let heartbeat_due = !self.last_active.is_empty()
            && self.last_report_at.is_none_or(|at| now_inst.duration_since(at) >= Duration::from_secs(20));
        let sweep_due = self.last_sweep.is_none_or(|at| now_inst.duration_since(at) >= SWEEP_INTERVAL);

        if !force_send && !file_changed && !heartbeat_due {
            return Ok(PollOutcome { active_count: self.last_active.len(), ..Default::default() });
        }

        let conn = open_readonly(&self.db_path)?;
        let (active, active_threads) = self.read_active_runs(&conn, now_ms)?;

        // Determine which threads had active runs previously or right now (fast indexed path).
        let mut interesting_threads: HashSet<String> = self.tracked_threads.clone();
        interesting_threads.extend(active_threads.iter().cloned());

        let mut candidate_turns = BTreeMap::<String, RawTurn>::new();
        for tid in &interesting_threads {
            for turn in self.read_turns_for_thread(&conn, tid)? {
                candidate_turns.insert(turn.provider_turn_id.clone(), turn);
            }
        }
        if sweep_due || self.last_sweep.is_none() || force_send {
            // Look back slightly past the watermark so turns starting earlier and completing
            // concurrently never slip past. On the very first pass, scan the live 60m window
            // (and if persistent usage is enabled for any watched provider, also backfill).
            let any_usage_enabled = self.providers.iter().any(|p| self.usage_enabled_for(p, covered_native_sources));
            let since_ms = if any_usage_enabled && self.sweep_watermark_ms.is_none() {
                None
            } else {
                let base = self.sweep_watermark_ms.unwrap_or(now_ms - LIVE_WINDOW_MS);
                Some(base.saturating_sub(30_000).max(EARLIEST_MS))
            };
            let limit = if since_ms.is_none() { MAX_USAGE_BACKFILL_PER_PASS } else { 512 };
            for turn in self.read_turns_since(&conn, since_ms, limit)? {
                candidate_turns.insert(turn.provider_turn_id.clone(), turn);
            }
            self.last_sweep = Some(now_inst);
        }

        // Compute 5m / 30m distinct session counts per provider from active + recent turns.
        let sessions = self.compute_sessions(&conn, &active, now_ms)?;

        // Process chronologically so live requests land in completion order (newest on top).
        let mut sorted_turns: Vec<RawTurn> = candidate_turns.into_values().collect();
        sorted_turns.sort_by(|a, b| {
            a.completed_at_ms.cmp(&b.completed_at_ms).then_with(|| a.provider_turn_id.cmp(&b.provider_turn_id))
        });

        let mut new_live_turns = Vec::new();
        let mut new_observations = Vec::new();
        let mut seen_updates = Vec::new();
        let mut max_completed_ms = self.sweep_watermark_ms.unwrap_or(now_ms - LIVE_WINDOW_MS);

        for raw in &sorted_turns {
            max_completed_ms = max_completed_ms.max(raw.completed_at_ms);
            let turn_id = turn_identity(&raw.provider_turn_id);
            let seen: Option<(bool, bool)> = local_conn
                .query_row(
                    "SELECT live_sent!=0, usage_sent!=0 FROM usage_collector_t3_seen WHERE turn_id=?1",
                    [&turn_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let (already_live, already_usage) = seen.unwrap_or((false, false));
            let want_live = !already_live
                && !self.emitted_live.contains(&turn_id)
                && raw.completed_at_ms >= now_ms - LIVE_WINDOW_MS;
            let want_usage = !already_usage && self.usage_enabled_for(&raw.provider, covered_native_sources);
            if !want_live && !want_usage {
                continue;
            }
            let Some(live_turn) = self.build_live_turn(&conn, raw, &turn_id) else {
                continue;
            };
            let mut mark_live = already_live;
            let mut mark_usage = already_usage;
            if want_live {
                self.emitted_live.insert(turn_id.clone());
                new_live_turns.push(live_turn.clone());
                mark_live = true;
            }
            if want_usage && new_observations.len() < MAX_USAGE_BACKFILL_PER_PASS {
                if let Some(obs) = live_turn.to_observation() {
                    new_observations.push(obs);
                }
                mark_usage = true;
            }
            if mark_live != already_live || mark_usage != already_usage {
                seen_updates.push(SeenUpdate {
                    turn_id,
                    live_sent: mark_live,
                    usage_sent: mark_usage,
                    completed_at_ms: raw.completed_at_ms,
                });
            }
        }
        // Keep the newest MAX_LIVE_TURNS if a busy hour had more than one batch's cap.
        if new_live_turns.len() > MAX_LIVE_TURNS {
            let drain = new_live_turns.len() - MAX_LIVE_TURNS;
            new_live_turns.drain(..drain);
        }
        // Keep the in-memory emitted set bounded; durable SQLite already prevents replays.
        if self.emitted_live.len() > 4096 {
            self.emitted_live.clear();
        }
        self.sweep_watermark_ms = Some(max_completed_ms);
        self.last_stamp = Some(stamp);
        self.tracked_threads = active_threads;

        let changed = active != self.last_active || sessions != self.last_sessions || !new_live_turns.is_empty();
        let should_report = force_send || changed || heartbeat_due || self.last_report_at.is_none();
        let active_count = active.len();

        let report = if should_report {
            self.last_active = active.clone();
            self.last_sessions = sessions.clone();
            self.last_report_at = Some(now_inst);
            Some(LiveReport {
                source: LiveSource::T3Code,
                reported_at_ms: now_ms,
                active,
                sessions,
                turns: new_live_turns,
            })
        } else {
            None
        };

        Ok(PollOutcome { report, observations: new_observations, seen_updates, active_count })
    }

    /// Commits seen turn markers into `usage_collector_t3_seen` (call inside the same
    /// transaction/savepoint that enqueues `outcome.observations` into `usage_collector_outbox`).
    pub fn record_seen(conn: &Connection, updates: &[SeenUpdate]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        Self::init_local(conn)?;
        let mut stmt = conn.prepare_cached(
            "INSERT INTO usage_collector_t3_seen(turn_id,live_sent,usage_sent,completed_at_ms) \
             VALUES(?1,?2,?3,?4) \
             ON CONFLICT(turn_id) DO UPDATE SET \
               live_sent=MAX(live_sent,excluded.live_sent),\
               usage_sent=MAX(usage_sent,excluded.usage_sent)",
        )?;
        for u in updates {
            stmt.execute(params![u.turn_id, i32::from(u.live_sent), i32::from(u.usage_sent), u.completed_at_ms])?;
        }
        Ok(())
    }

    fn usage_enabled_for(&self, live_provider: &str, covered_native_sources: &HashSet<String>) -> bool {
        if self.force_usage {
            return true;
        }
        match native_history_source(live_provider) {
            Some(native) => !covered_native_sources.contains(native),
            None => true,
        }
    }

    fn read_active_runs(&self, conn: &Connection, now_ms: i64) -> Result<(Vec<LiveActiveRun>, HashSet<String>)> {
        let mut stmt = conn
            .prepare(
                "SELECT thread_id, provider, requested_at, payload_json \
                 FROM orchestration_v2_projection_runs \
                 WHERE status IN ('queued', 'preparing', 'starting', 'running', 'waiting')",
            )
            .map_err(|_| anyhow!("t3 schema unsupported"))?;
        let mut active = Vec::new();
        let mut threads = HashSet::new();
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
        })?;
        for row in rows {
            let (thread_id, raw_provider, requested_at, payload_text) = row?;
            let Some(provider) = normalize_provider(&raw_provider) else { continue };
            if !self.providers.contains(provider) {
                continue;
            }
            threads.insert(thread_id.clone());
            if active.len() >= MAX_LIVE_ACTIVE {
                continue;
            }
            let payload: Option<Value> = serde_json::from_str(&payload_text).ok();
            let started_at_ms = payload
                .as_ref()
                .and_then(|v| v.get("startedAt").and_then(Value::as_str))
                .and_then(parse_rfc3339_ms)
                .or_else(|| parse_rfc3339_ms(&requested_at))
                .unwrap_or(now_ms);
            let model = payload
                .as_ref()
                .and_then(|v| v.pointer("/modelSelection/model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && valid_label(s).is_ok())
                .map(String::from);
            active.push(LiveActiveRun {
                provider: provider.to_string(),
                model,
                session_id: hash_id(&thread_id),
                started_at_ms,
            });
        }
        active.sort_by(|a, b| {
            a.provider
                .cmp(&b.provider)
                .then_with(|| a.session_id.cmp(&b.session_id))
                .then_with(|| a.started_at_ms.cmp(&b.started_at_ms))
        });
        Ok((active, threads))
    }

    fn read_turns_for_thread(&self, conn: &Connection, thread_id: &str) -> Result<Vec<RawTurn>> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT t.provider_turn_id, t.thread_id, t.status, t.started_at, t.completed_at, \
                        t.payload_json, r.provider, r.payload_json \
                 FROM orchestration_v2_projection_provider_turns t \
                 LEFT JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id = t.run_attempt_id \
                 LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = a.run_id \
                 WHERE t.thread_id = ?1 AND t.completed_at IS NOT NULL",
            )
            .map_err(|_| anyhow!("t3 schema unsupported"))?;
        collect_raw_turns(stmt.query_map([thread_id], map_raw_turn)?, &self.providers, usize::MAX)
    }

    fn read_turns_since(&self, conn: &Connection, since_ms: Option<i64>, limit: usize) -> Result<Vec<RawTurn>> {
        if let Some(since_ms) = since_ms {
            let since_iso = format_ms_rfc3339(since_ms);
            let mut stmt = conn
                .prepare_cached(
                    "SELECT t.provider_turn_id, t.thread_id, t.status, t.started_at, t.completed_at, \
                            t.payload_json, r.provider, r.payload_json \
                     FROM orchestration_v2_projection_provider_turns t \
                     LEFT JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id = t.run_attempt_id \
                     LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = a.run_id \
                     WHERE t.completed_at IS NOT NULL AND t.completed_at >= ?1 \
                     ORDER BY t.completed_at DESC",
                )
                .map_err(|_| anyhow!("t3 schema unsupported"))?;
            collect_raw_turns(stmt.query_map([since_iso], map_raw_turn)?, &self.providers, limit)
        } else {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT t.provider_turn_id, t.thread_id, t.status, t.started_at, t.completed_at, \
                            t.payload_json, r.provider, r.payload_json \
                     FROM orchestration_v2_projection_provider_turns t \
                     LEFT JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id = t.run_attempt_id \
                     LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = a.run_id \
                     WHERE t.completed_at IS NOT NULL \
                     ORDER BY t.completed_at DESC",
                )
                .map_err(|_| anyhow!("t3 schema unsupported"))?;
            collect_raw_turns(stmt.query_map([], map_raw_turn)?, &self.providers, limit)
        }
    }

    fn compute_sessions(
        &self,
        conn: &Connection,
        active: &[LiveActiveRun],
        now_ms: i64,
    ) -> Result<Vec<LiveProviderSessions>> {
        let mut active_5m: HashMap<String, HashSet<String>> = HashMap::new();
        let mut ongoing_30m: HashMap<String, HashSet<String>> = HashMap::new();
        for run in active {
            active_5m.entry(run.provider.clone()).or_default().insert(run.session_id.clone());
            ongoing_30m.entry(run.provider.clone()).or_default().insert(run.session_id.clone());
        }
        let cutoff_30m = format_ms_rfc3339(now_ms - SESSION_ONGOING_MS);
        let cutoff_5m_ms = now_ms - SESSION_ACTIVE_MS;
        let mut stmt = conn
            .prepare_cached(
                "SELECT thread_id, provider, completed_at \
                 FROM orchestration_v2_projection_runs \
                 WHERE completed_at IS NOT NULL AND completed_at >= ?1",
            )
            .map_err(|_| anyhow!("t3 schema unsupported"))?;
        let rows = stmt.query_map([cutoff_30m], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        for row in rows {
            let (thread_id, raw_provider, completed_at) = row?;
            let Some(provider) = normalize_provider(&raw_provider) else { continue };
            if !self.providers.contains(provider) {
                continue;
            }
            let Some(at_ms) = parse_rfc3339_ms(&completed_at) else { continue };
            let sid = hash_id(&thread_id);
            ongoing_30m.entry(provider.to_string()).or_default().insert(sid.clone());
            if at_ms >= cutoff_5m_ms {
                active_5m.entry(provider.to_string()).or_default().insert(sid);
            }
        }
        let mut out = Vec::new();
        for provider in &self.providers {
            let s5 = active_5m.get(provider).map_or(0, HashSet::len) as u32;
            let s30 = ongoing_30m.get(provider).map_or(0, HashSet::len) as u32;
            if s5 > 0 || s30 > 0 {
                out.push(LiveProviderSessions { provider: provider.clone(), sessions_5m: s5, ongoing_30m: s30 });
            }
        }
        Ok(out)
    }

    fn build_live_turn(&self, conn: &Connection, raw: &RawTurn, turn_id: &str) -> Option<LiveTurn> {
        let status = status_code(&raw.status)?;
        let turn_payload: Value = serde_json::from_str(&raw.turn_payload).ok()?;
        let run_payload: Option<Value> = raw.run_payload.as_deref().and_then(|s| serde_json::from_str(s).ok());
        let model = extract_model(&turn_payload, run_payload.as_ref());
        let speed = extract_speed(run_payload.as_ref());
        let (tokens, completeness, has_subagents) = parse_turn_tokens(&turn_payload);
        let started_at_ms = raw.started_at_ms.unwrap_or(raw.completed_at_ms).min(raw.completed_at_ms);
        let latency_ms = u64::try_from(raw.completed_at_ms - started_at_ms).unwrap_or(0).min(86_400_000);
        let (ttft_ms, stream_ms) = compute_turn_timings(
            conn,
            &raw.provider_turn_id,
            (started_at_ms, raw.completed_at_ms),
            status == 200,
            has_subagents,
            tokens.output,
        );
        Some(LiveTurn {
            turn_id: turn_id.to_string(),
            provider: raw.provider.clone(),
            model,
            session_id: hash_id(&raw.thread_id),
            completed_at_ms: raw.completed_at_ms,
            latency_ms,
            ttft_ms,
            stream_ms,
            status,
            speed: Some(speed),
            tokens,
            completeness,
        })
    }
}

struct RawTurn {
    provider_turn_id: String,
    thread_id: String,
    status: String,
    started_at_ms: Option<i64>,
    completed_at_ms: i64,
    turn_payload: String,
    provider: String,
    run_payload: Option<String>,
}

type RawTurnTuple = (String, String, String, Option<String>, Option<String>, String, Option<String>, Option<String>);

fn map_raw_turn(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawTurnTuple> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
}

fn collect_raw_turns<I>(iter: I, providers: &BTreeSet<String>, limit: usize) -> Result<Vec<RawTurn>>
where
    I: Iterator<Item = rusqlite::Result<RawTurnTuple>>,
{
    let mut out = Vec::new();
    for row in iter {
        let (provider_turn_id, thread_id, status, started_at, completed_at, turn_payload, run_provider, run_payload) =
            row?;
        let Some(completed_at_ms) = completed_at.as_deref().and_then(parse_rfc3339_ms) else {
            continue;
        };
        let Some(provider) =
            run_provider.as_deref().and_then(normalize_provider).or_else(|| provider_from_turn_id(&provider_turn_id))
        else {
            continue;
        };
        if !providers.contains(provider) {
            continue;
        }
        let started_at_ms = started_at.as_deref().and_then(parse_rfc3339_ms);
        out.push(RawTurn {
            provider_turn_id,
            thread_id,
            status,
            started_at_ms,
            completed_at_ms,
            turn_payload,
            provider: provider.to_string(),
            run_payload,
        });
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "t3_tests.rs"]
mod tests;
