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
pub const MAX_LIVE_PROVIDERS: usize = 32;
pub const MAX_T3_INSTANCES: usize = 16;
pub const MAX_ACCOUNT_LABEL: usize = 128;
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
    /// Stable T3 Code provider instance ID (e.g. `"antigravity"` or `"antigravity_<uuid>"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub session_id: String,
    pub started_at_ms: i64,
}

/// Active (5-minute) and ongoing (30-minute) thread counts for one provider (and account instance).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveProviderSessions {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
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
    /// Stable T3 Code provider instance ID when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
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

/// Validates a stable T3 Code / watch account key (`antigravity`, `antigravity_<uuid>`, ...).
pub fn valid_account_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

/// Validates a bounded, printable account label (Google email or T3 Code `displayName`).
pub fn valid_account_label(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty() && trimmed.len() <= MAX_ACCOUNT_LABEL && valid_label(trimmed).is_ok()
}

/// Truncates a label to at most `MAX_ACCOUNT_LABEL` UTF-8 bytes without splitting characters.
pub fn clip_account_label(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut end = trimmed.len().min(MAX_ACCOUNT_LABEL);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let clipped = trimmed[..end].trim();
    valid_account_label(clipped).then(|| clipped.to_string())
}

/// Canonical watch-account key: legacy omitted (`None`) and default `"antigravity"` map together.
pub fn canonical_watch_key(key: Option<&str>) -> &str {
    key.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("antigravity")
}

fn is_link_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Rejects relative paths and symlinks/reparse points in any normal path component.
pub fn validate_no_symlinks(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("path must be absolute");
    }
    let mut part = PathBuf::new();
    for component in path.components() {
        part.push(component);
        if matches!(component, std::path::Component::Normal(_)) {
            let meta = fs::symlink_metadata(&part).map_err(|_| anyhow!("path unavailable"))?;
            if is_link_or_reparse(&meta) {
                bail!("symlink path is unsupported");
            }
        }
    }
    Ok(())
}

/// Outcome of validating a directory path and every ancestor component against symlinks/reparse points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirCheck {
    Ok,
    Missing,
    Invalid,
}

/// Checks `dir` and all of its existing ancestors without following symlinks or Windows reparse points.
pub fn check_no_symlink_dir(dir: &Path) -> DirCheck {
    if !dir.is_absolute() {
        return DirCheck::Invalid;
    }
    let mut part = PathBuf::new();
    for component in dir.components() {
        part.push(component.as_os_str());
        if matches!(component, std::path::Component::Normal(_)) {
            match fs::symlink_metadata(&part) {
                Ok(meta) => {
                    if is_link_or_reparse(&meta) || !meta.file_type().is_dir() {
                        return DirCheck::Invalid;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DirCheck::Missing,
                Err(_) => return DirCheck::Invalid,
            }
        }
    }
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() && !is_link_or_reparse(&meta) => DirCheck::Ok,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DirCheck::Missing,
        _ => DirCheck::Invalid,
    }
}

/// Validates that `dir` is an absolute, real directory with no symlink/reparse components.
pub fn validate_no_symlink_dir(dir: &Path) -> Result<()> {
    match check_no_symlink_dir(dir) {
        DirCheck::Ok => Ok(()),
        DirCheck::Missing => bail!("directory unavailable"),
        DirCheck::Invalid => bail!("path must name a real directory, not a symlink"),
    }
}

fn read_regular_file_bounded(path: &Path, max_bytes: u64, tail_only: bool) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    validate_no_symlinks(path).ok()?;
    let meta = fs::symlink_metadata(path).ok()?;
    if is_link_or_reparse(&meta) || !meta.file_type().is_file() {
        return None;
    }
    if !tail_only && meta.len() > max_bytes {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() {
        return None;
    }
    let len = opened.len();
    if tail_only && len > max_bytes {
        let _ = file.seek(SeekFrom::End(-(max_bytes as i64)));
    }
    let mut buf = Vec::with_capacity(len.min(max_bytes) as usize);
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// One enabled Antigravity provider instance discovered in T3 Code's `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct T3AntigravityInstance {
    pub instance_id: String,
    pub display_name: Option<String>,
    pub hash: String,
    /// `<t3_dir>/providers/antigravity/<sha256(instance_id)>` (passed as `agy acp --gemini-dir`).
    pub profile_dir: PathBuf,
    /// `<profile_dir>/antigravity-acp` (passed as `agy acp --app-data-dir antigravity-acp`).
    pub acp_dir: PathBuf,
    pub usage_home: PathBuf,
    pub brain_dir: PathBuf,
}

/// Discovers enabled Antigravity provider instances from `<t3_dir>/settings.json` (read-only;
/// never reads secrets or tokens). Returns instances ordered with `"antigravity"` first.
pub fn discover_antigravity_instances(t3_dir: &Path) -> Vec<T3AntigravityInstance> {
    if validate_no_symlink_dir(t3_dir).is_err() {
        return Vec::new();
    }
    let settings = t3_dir.join("settings.json");
    let Some(bytes) = read_regular_file_bounded(&settings, 16 * 1024 * 1024, false) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_slice::<Value>(&bytes) else { return Vec::new() };
    let Some(instances) = root.get("providerInstances").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (id, cfg) in instances {
        let Some(obj) = cfg.as_object() else { continue };
        let driver = obj.get("driver").and_then(Value::as_str).unwrap_or("");
        if !driver.eq_ignore_ascii_case("antigravity") {
            continue;
        }
        if obj.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let id = id.trim();
        if !valid_account_key(id) {
            continue;
        }
        let hash = imports::hash(id.as_bytes());
        let base = t3_dir.join("providers").join("antigravity").join(&hash);
        let display_name = obj
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("antigravity"))
            .and_then(clip_account_label);
        let acp_dir = base.join("antigravity-acp");
        out.push(T3AntigravityInstance {
            instance_id: id.to_string(),
            display_name,
            hash,
            usage_home: base.join("usage-home"),
            brain_dir: acp_dir.join("brain"),
            acp_dir,
            profile_dir: base,
        });
    }
    out.sort_by(|a, b| {
        let a_default = a.instance_id == "antigravity";
        let b_default = b.instance_id == "antigravity";
        b_default.cmp(&a_default).then_with(|| a.instance_id.cmp(&b.instance_id))
    });
    out.truncate(MAX_T3_INSTANCES);
    out
}

/// Maps `sha256(provider_instance_id)` -> `provider_instance_id` for Antigravity instances
/// under `t3_dir` (always including the default `"antigravity"` instance hash).
pub fn t3_instance_hash_map(t3_dir: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    map.insert(imports::hash(b"antigravity"), "antigravity".to_string());
    for inst in discover_antigravity_instances(t3_dir) {
        map.insert(inst.hash, inst.instance_id);
    }
    map
}

fn parse_agy_email_from_bytes(buf: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(buf);
    for line in text.lines().rev() {
        let candidate = line.split_once("authenticated successfully as ").map(|(_, rest)| rest.trim()).or_else(|| {
            line.split_once("applyAuthResult: email=").map(|(_, rest)| rest.split(',').next().unwrap_or("").trim())
        });
        if let Some(email) = candidate
            && email.contains('@')
            && !email.chars().any(|c| c.is_whitespace() || c.is_control())
            && valid_account_label(email)
        {
            return Some(email.to_string());
        }
    }
    None
}

/// Extracts the authenticated Google account email from a single `agy` log file,
/// rejecting symlinks/reparse points and non-regular files (never reads token files).
pub fn read_agy_email_file(path: &Path) -> Option<String> {
    let buf = read_regular_file_bounded(path, 128 * 1024, true)?;
    parse_agy_email_from_bytes(&buf)
}

/// Extracts the authenticated Google account email from `agy`'s own CLI logs inside
/// `<home>/.gemini/antigravity-cli/log/cli-*.log` (or a plain regular `cli.log` file),
/// rejecting symlinks/reparse points and non-regular files (never reads token files).
pub fn read_agy_email(home: &Path) -> Option<String> {
    let cli_dir = home.join(".gemini").join("antigravity-cli");
    validate_no_symlink_dir(&cli_dir).ok()?;
    let log_dir = cli_dir.join("log");
    if validate_no_symlink_dir(&log_dir).is_ok()
        && let Ok(entries) = fs::read_dir(&log_dir)
    {
        let mut logs: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                if !name.starts_with("cli-") || !name.ends_with(".log") {
                    return None;
                }
                let p = e.path();
                let meta = fs::symlink_metadata(&p).ok()?;
                (!is_link_or_reparse(&meta) && meta.file_type().is_file()).then_some((name, p))
            })
            .collect();
        logs.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, path) in logs.into_iter().take(4) {
            if let Some(email) = read_agy_email_file(&path) {
                return Some(email);
            }
        }
    }
    read_agy_email_file(&cli_dir.join("cli.log"))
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
                && a.account_key.as_deref().is_none_or(valid_account_key)
                && valid_hex_hash(&a.session_id)
                && time_ok(a.started_at_ms)
                && a.model.as_deref().is_none_or(|m| !m.is_empty() && valid_label(m).is_ok())
        });
        let mut seen_providers = HashSet::new();
        let sessions_ok = self.sessions.iter().all(|s| {
            allowed_live_provider(&s.provider)
                && s.account_key.as_deref().is_none_or(valid_account_key)
                && seen_providers.insert((s.provider.as_str(), canonical_watch_key(s.account_key.as_deref())))
                && s.sessions_5m <= 10_000
                && s.ongoing_30m <= 10_000
        });
        let turns_ok = self.turns.iter().all(|t| {
            valid_turn_id(&t.turn_id)
                && allowed_live_provider(&t.provider)
                && t.account_key.as_deref().is_none_or(valid_account_key)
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
        if self.provider == "antigravity"
            && let Some(key) = self.account_key.as_deref().filter(|k| valid_account_key(k))
        {
            o.account_id = Some(format!("watch:{key}"));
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
    validate_no_symlinks(path)?;
    let meta = fs::symlink_metadata(path).map_err(|_| anyhow!("t3 database unavailable"))?;
    if is_link_or_reparse(&meta) || !meta.file_type().is_file() {
        bail!("--t3-db must name a regular file, not a symlink");
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar = PathBuf::from(sidecar);
        match fs::symlink_metadata(&sidecar) {
            Ok(m) if is_link_or_reparse(&m) || !m.file_type().is_file() => {
                bail!("symlink or invalid t3 database sidecar is unsupported");
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => bail!("t3 database sidecar unavailable"),
        }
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

/// Extracts the raw provider / instance identifier segment from `provider_turn_id`
/// (e.g. `"provider-turn:provider:antigravity_2:native-turn:..."` -> `"antigravity_2"`).
fn raw_provider_from_turn_id(turn_id: &str) -> Option<&str> {
    let rest = turn_id.strip_prefix("provider-turn:provider:")?;
    let name = rest.split(':').next()?.trim();
    (!name.is_empty()).then_some(name)
}

/// Extracts normalized provider name from `provider_turn_id` when the joined run row is absent.
fn provider_from_turn_id(turn_id: &str) -> Option<&'static str> {
    normalize_provider(raw_provider_from_turn_id(turn_id)?)
}

fn extract_account_key(
    raw_instance: Option<&str>,
    raw_provider: Option<&str>,
    turn_id: Option<&str>,
) -> Option<String> {
    let candidate = raw_instance
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| raw_provider.map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| turn_id.and_then(raw_provider_from_turn_id))?;
    valid_account_key(candidate).then(|| candidate.to_string())
}

fn has_column(conn: &Connection, table: &str, col: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else { return false };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else { return false };
    rows.flatten().any(|name| name == col)
}

fn extract_speed(model_selection: Option<&Value>) -> String {
    let Some(options) = model_selection.and_then(|v| v.get("options")).and_then(Value::as_array) else {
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

fn extract_model(turn_model: Option<&str>, turn_usage: Option<&Value>, model_selection: Option<&Value>) -> String {
    let from_turn = turn_model.map(str::trim).filter(|s| !s.is_empty());
    let from_usage = turn_usage
        .and_then(|v| v.pointer("/models/0"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let from_run =
        model_selection.and_then(|v| v.get("model")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let candidate = from_turn.or(from_usage).or(from_run).unwrap_or("unknown");
    if valid_label(candidate).is_ok() { candidate.to_string() } else { "unknown".into() }
}

fn u64_field(obj: &Value, key: &str) -> Option<u64> {
    obj.get(key).and_then(Value::as_u64).filter(|v| *v <= MAX_TOKENS)
}

/// Parses T3 Code's `turnTokenUsage` object into Fusebox's disjoint `Tokens` categories.
/// In T3 Code, `inputTokens` is inclusive of `cachedInputTokens + cacheCreationTokens`,
/// and `outputTokens` is inclusive of `reasoningTokens`.
fn parse_turn_tokens(turn_usage: Option<&Value>) -> (Tokens, String, bool) {
    let Some(u) = turn_usage.filter(|v| v.is_object()) else {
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
        "SELECT json_extract(payload_json, '$.startedAt'), json_extract(payload_json, '$.completedAt') \
         FROM orchestration_v2_projection_turn_items \
         WHERE provider_turn_id = ?1 AND parent_item_id IS NULL AND type IN ('reasoning', 'assistant_message')",
    ) else {
        return (None, None);
    };
    let Ok(rows) =
        stmt.query_map([provider_turn_id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)))
    else {
        return (None, None);
    };
    let mut first_gen_ms: Option<i64> = None;
    let mut intervals: Vec<(i64, i64)> = Vec::new();
    for row in rows.flatten() {
        let (started_at, completed_at) = row;
        let Some(start) = started_at.as_deref().and_then(parse_rfc3339_ms) else {
            continue;
        };
        if start >= turn_start_ms && start <= turn_end_ms {
            first_gen_ms = Some(first_gen_ms.map_or(start, |prev| prev.min(start)));
        }
        let end = completed_at.as_deref().and_then(parse_rfc3339_ms).unwrap_or(turn_end_ms).min(turn_end_ms);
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
        let heartbeat_due = (!self.last_active.is_empty() || !self.last_sessions.is_empty())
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
            let any_usage_enabled = self.providers.iter().any(|p| {
                self.usage_enabled_for(p, None, covered_native_sources)
                    || (p == "antigravity" && !covered_native_sources.contains("antigravity"))
            });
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
            let want_usage = !already_usage
                && self.usage_enabled_for(&raw.provider, raw.account_key.as_deref(), covered_native_sources);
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

    fn usage_enabled_for(
        &self,
        live_provider: &str,
        account_key: Option<&str>,
        covered_native_sources: &HashSet<String>,
    ) -> bool {
        if self.force_usage {
            return true;
        }
        match native_history_source(live_provider) {
            Some("antigravity") => {
                !covered_native_sources.contains("antigravity")
                    && !covered_native_sources.contains(&format!("antigravity:{}", canonical_watch_key(account_key)))
            }
            Some(native) => !covered_native_sources.contains(native),
            None => true,
        }
    }

    fn read_active_runs(&self, conn: &Connection, now_ms: i64) -> Result<(Vec<LiveActiveRun>, HashSet<String>)> {
        let has_inst = has_column(conn, "orchestration_v2_projection_runs", "provider_instance_id");
        let inst_col = if has_inst { "provider_instance_id" } else { "NULL" };
        let sql = format!(
            "SELECT thread_id, provider, {inst_col}, requested_at, \
                    json_extract(payload_json, '$.startedAt'), \
                    json_extract(payload_json, '$.modelSelection.model') \
             FROM orchestration_v2_projection_runs \
             WHERE status IN ('queued', 'preparing', 'starting', 'running', 'waiting')"
        );
        let mut stmt = conn.prepare(&sql).map_err(|_| anyhow!("t3 schema unsupported"))?;
        let mut active = Vec::new();
        let mut threads = HashSet::new();
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        for row in rows {
            let (thread_id, raw_provider, raw_instance, requested_at, started_at, sel_model) = row?;
            let Some(provider) = normalize_provider(&raw_provider) else { continue };
            if !self.providers.contains(provider) {
                continue;
            }
            threads.insert(thread_id.clone());
            if active.len() >= MAX_LIVE_ACTIVE {
                continue;
            }
            let started_at_ms = started_at
                .as_deref()
                .and_then(parse_rfc3339_ms)
                .or_else(|| parse_rfc3339_ms(&requested_at))
                .unwrap_or(now_ms);
            let model = sel_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && valid_label(s).is_ok())
                .map(String::from);
            let account_key = extract_account_key(raw_instance.as_deref(), Some(&raw_provider), None);
            active.push(LiveActiveRun {
                provider: provider.to_string(),
                account_key,
                model,
                session_id: hash_id(&thread_id),
                started_at_ms,
            });
        }
        active.sort_by(|a, b| {
            a.provider
                .cmp(&b.provider)
                .then_with(|| a.account_key.cmp(&b.account_key))
                .then_with(|| a.session_id.cmp(&b.session_id))
                .then_with(|| a.started_at_ms.cmp(&b.started_at_ms))
        });
        Ok((active, threads))
    }

    fn read_turns_for_thread(&self, conn: &Connection, thread_id: &str) -> Result<Vec<RawTurn>> {
        let has_inst = has_column(conn, "orchestration_v2_projection_runs", "provider_instance_id");
        let inst_col = if has_inst { "r.provider_instance_id" } else { "NULL" };
        let sql = format!(
            "SELECT t.provider_turn_id, t.thread_id, t.status, t.started_at, t.completed_at, \
                    json_extract(t.payload_json, '$.model'), \
                    json_extract(t.payload_json, '$.turnTokenUsage'), \
                    r.provider, {inst_col}, \
                    json_extract(r.payload_json, '$.modelSelection') \
             FROM orchestration_v2_projection_provider_turns t \
             LEFT JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id = t.run_attempt_id \
             LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = a.run_id \
             WHERE t.thread_id = ?1 AND t.completed_at IS NOT NULL"
        );
        let mut stmt = conn.prepare_cached(&sql).map_err(|_| anyhow!("t3 schema unsupported"))?;
        collect_raw_turns(stmt.query_map([thread_id], map_raw_turn)?, &self.providers, usize::MAX)
    }

    fn read_turns_since(&self, conn: &Connection, since_ms: Option<i64>, limit: usize) -> Result<Vec<RawTurn>> {
        let has_inst = has_column(conn, "orchestration_v2_projection_runs", "provider_instance_id");
        let inst_col = if has_inst { "r.provider_instance_id" } else { "NULL" };
        if let Some(since_ms) = since_ms {
            let since_iso = format_ms_rfc3339(since_ms);
            let sql = format!(
                "SELECT t.provider_turn_id, t.thread_id, t.status, t.started_at, t.completed_at, \
                        json_extract(t.payload_json, '$.model'), \
                        json_extract(t.payload_json, '$.turnTokenUsage'), \
                        r.provider, {inst_col}, \
                        json_extract(r.payload_json, '$.modelSelection') \
                 FROM orchestration_v2_projection_provider_turns t \
                 LEFT JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id = t.run_attempt_id \
                 LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = a.run_id \
                 WHERE t.completed_at IS NOT NULL AND t.completed_at >= ?1 \
                 ORDER BY t.completed_at DESC"
            );
            let mut stmt = conn.prepare_cached(&sql).map_err(|_| anyhow!("t3 schema unsupported"))?;
            collect_raw_turns(stmt.query_map([since_iso], map_raw_turn)?, &self.providers, limit)
        } else {
            let sql = format!(
                "SELECT t.provider_turn_id, t.thread_id, t.status, t.started_at, t.completed_at, \
                        json_extract(t.payload_json, '$.model'), \
                        json_extract(t.payload_json, '$.turnTokenUsage'), \
                        r.provider, {inst_col}, \
                        json_extract(r.payload_json, '$.modelSelection') \
                 FROM orchestration_v2_projection_provider_turns t \
                 LEFT JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id = t.run_attempt_id \
                 LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = a.run_id \
                 WHERE t.completed_at IS NOT NULL \
                 ORDER BY t.completed_at DESC"
            );
            let mut stmt = conn.prepare_cached(&sql).map_err(|_| anyhow!("t3 schema unsupported"))?;
            collect_raw_turns(stmt.query_map([], map_raw_turn)?, &self.providers, limit)
        }
    }

    fn compute_sessions(
        &self,
        conn: &Connection,
        active: &[LiveActiveRun],
        now_ms: i64,
    ) -> Result<Vec<LiveProviderSessions>> {
        type SessionBucket = (String, Option<String>);
        let mut active_5m: BTreeMap<SessionBucket, HashSet<String>> = BTreeMap::new();
        let mut ongoing_30m: BTreeMap<SessionBucket, HashSet<String>> = BTreeMap::new();
        for run in active {
            let bucket = (run.provider.clone(), run.account_key.clone());
            active_5m.entry(bucket.clone()).or_default().insert(run.session_id.clone());
            ongoing_30m.entry(bucket).or_default().insert(run.session_id.clone());
        }
        let cutoff_30m = format_ms_rfc3339(now_ms - SESSION_ONGOING_MS);
        let cutoff_5m_ms = now_ms - SESSION_ACTIVE_MS;
        let has_inst = has_column(conn, "orchestration_v2_projection_runs", "provider_instance_id");
        let sql = if has_inst {
            "SELECT thread_id, provider, provider_instance_id, completed_at \
             FROM orchestration_v2_projection_runs \
             WHERE completed_at IS NOT NULL AND completed_at >= ?1"
        } else {
            "SELECT thread_id, provider, NULL, completed_at \
             FROM orchestration_v2_projection_runs \
             WHERE completed_at IS NOT NULL AND completed_at >= ?1"
        };
        let mut stmt = conn.prepare_cached(sql).map_err(|_| anyhow!("t3 schema unsupported"))?;
        let rows = stmt.query_map([cutoff_30m], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?))
        })?;
        for row in rows {
            let (thread_id, raw_provider, raw_instance, completed_at) = row?;
            let Some(provider) = normalize_provider(&raw_provider) else { continue };
            if !self.providers.contains(provider) {
                continue;
            }
            let Some(at_ms) = parse_rfc3339_ms(&completed_at) else { continue };
            let account_key = extract_account_key(raw_instance.as_deref(), Some(&raw_provider), None);
            let bucket = (provider.to_string(), account_key);
            let sid = hash_id(&thread_id);
            ongoing_30m.entry(bucket.clone()).or_default().insert(sid.clone());
            if at_ms >= cutoff_5m_ms {
                active_5m.entry(bucket).or_default().insert(sid);
            }
        }
        let mut buckets: BTreeSet<SessionBucket> = BTreeSet::new();
        buckets.extend(active_5m.keys().cloned());
        buckets.extend(ongoing_30m.keys().cloned());
        let mut out = Vec::new();
        for bucket in buckets {
            if out.len() >= MAX_LIVE_PROVIDERS {
                break;
            }
            let s5 = active_5m.get(&bucket).map_or(0, HashSet::len) as u32;
            let s30 = ongoing_30m.get(&bucket).map_or(0, HashSet::len) as u32;
            if s5 > 0 || s30 > 0 {
                out.push(LiveProviderSessions {
                    provider: bucket.0,
                    account_key: bucket.1,
                    sessions_5m: s5,
                    ongoing_30m: s30,
                });
            }
        }
        Ok(out)
    }

    fn build_live_turn(&self, conn: &Connection, raw: &RawTurn, turn_id: &str) -> Option<LiveTurn> {
        let status = status_code(&raw.status)?;
        let turn_usage: Option<Value> = raw.turn_usage_json.as_deref().and_then(|s| serde_json::from_str(s).ok());
        let model_selection: Option<Value> =
            raw.model_selection_json.as_deref().and_then(|s| serde_json::from_str(s).ok());
        let model = extract_model(raw.turn_model.as_deref(), turn_usage.as_ref(), model_selection.as_ref());
        let speed = extract_speed(model_selection.as_ref());
        let (tokens, completeness, has_subagents) = parse_turn_tokens(turn_usage.as_ref());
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
            account_key: raw.account_key.clone(),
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
    turn_model: Option<String>,
    turn_usage_json: Option<String>,
    provider: String,
    account_key: Option<String>,
    model_selection_json: Option<String>,
}

type RawTurnTuple = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn map_raw_turn(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawTurnTuple> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?))
}

fn collect_raw_turns<I>(iter: I, providers: &BTreeSet<String>, limit: usize) -> Result<Vec<RawTurn>>
where
    I: Iterator<Item = rusqlite::Result<RawTurnTuple>>,
{
    let mut out = Vec::new();
    for row in iter {
        let (
            provider_turn_id,
            thread_id,
            status,
            started_at,
            completed_at,
            turn_model,
            turn_usage_json,
            run_provider,
            run_instance,
            model_selection_json,
        ) = row?;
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
        let account_key =
            extract_account_key(run_instance.as_deref(), run_provider.as_deref(), Some(&provider_turn_id));
        let started_at_ms = started_at.as_deref().and_then(parse_rfc3339_ms);
        out.push(RawTurn {
            provider_turn_id,
            thread_id,
            status,
            started_at_ms,
            completed_at_ms,
            turn_model,
            turn_usage_json,
            provider: provider.to_string(),
            account_key,
            model_selection_json,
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
