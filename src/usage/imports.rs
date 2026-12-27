//! Explicitly consented, bounded native history imports. Raw records never enter SQLite.
use super::{
    store::{self, Store},
    types::{MAX_TOKENS, Observation, Tokens, anthropic_service_tier},
};
use anyhow::{Result, anyhow, bail};
use clap::Subcommand;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::OnceLock,
};

const PARSER: &str = "native-2026-10-30-v4";
const MAX_FILES: usize = 4096;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const MAX_FILE: u64 = 256 * 1024 * 1024;
const MAX_LINE: usize = 512 * 1024;
const MAX_ROWS: usize = 2000;
pub(crate) const OUTBOX_LIMIT: usize = 10000;
pub(crate) const OUTBOX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Subcommand)]
pub enum UsageCommand {
    /// Copy the usage database to a new file, safely while Fusebox runs. Without
    /// --database, the one the config file uses.
    Backup {
        /// The new file to write (it must not exist yet).
        to: PathBuf,
        #[arg(long)]
        database: Option<PathBuf>,
    },
    /// Compress every record and shrink the file now, with Fusebox stopped. A running
    /// Fusebox does this by itself; use this when it lacked the disk space to vacuum.
    Compact {
        #[arg(long)]
        database: Option<PathBuf>,
    },
    /// Rewrite the database in the layout releases before 0.6 read, with Fusebox stopped.
    /// Run this before going back to an older release.
    Downgrade {
        #[arg(long)]
        database: Option<PathBuf>,
    },
    /// Create a rollback copy for schema-4 releases, omitting OpenAI cache
    /// lifetime details only in the copy. Keeps the original. Stop Fusebox first.
    RollbackCopy {
        /// A new file for the older release (must not exist).
        to: PathBuf,
        #[arg(long)]
        database: Option<PathBuf>,
    },
    /// Report candidate homes; do not read history without enabled roots.
    Status {
        #[arg(long)]
        database: PathBuf,
    },
    Enable {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        source: String,
        #[arg(long)]
        root: PathBuf,
    },
    Disable {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        source: String,
        #[arg(long)]
        root: PathBuf,
    },
    Scan {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        source: Option<String>,
    },
    /// Reset opted-in checkpoints; stable observations remain idempotent.
    Backfill {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        source: Option<String>,
    },
    /// Apply current bundled prices to recoverable unpriced rows and documented corrections.
    /// Organization overrides are preserved; previous snapshots remain in the audit trail.
    Reprice {
        #[arg(long)]
        database: PathBuf,
        /// Recalculate established estimates too, preserving each previous snapshot.
        #[arg(long)]
        all: bool,
    },
    /// Import normalized CPA usage keeper events; read-only preview unless --apply is supplied.
    ImportKeeper {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        input_database: PathBuf,
        /// Stable identity of this keeper database, also used when importing its backups.
        #[arg(long)]
        origin: String,
        #[arg(long)]
        apply: bool,
    },
    /// Estimate imported keeper cache writes at the five-minute rate; preview unless --apply is supplied.
    EstimateKeeperCache {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        origin: String,
        #[arg(long)]
        apply: bool,
    },
}
pub async fn run_command(command: UsageCommand) -> Result<()> {
    if let UsageCommand::EstimateKeeperCache { database, origin, apply } = command {
        let result =
            tokio::task::spawn_blocking(move || super::keeper::estimate_cache(&database, &origin, apply)).await??;
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    if let UsageCommand::ImportKeeper { database, input_database, origin, apply } = command {
        let result =
            tokio::task::spawn_blocking(move || super::keeper::import(&database, &input_database, &origin, apply))
                .await??;
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    let database = match &command {
        UsageCommand::Status { database }
        | UsageCommand::Enable { database, .. }
        | UsageCommand::Disable { database, .. }
        | UsageCommand::Scan { database, .. }
        | UsageCommand::Backfill { database, .. }
        | UsageCommand::Reprice { database, .. } => database,
        UsageCommand::ImportKeeper { .. }
        | UsageCommand::EstimateKeeperCache { .. }
        | UsageCommand::Backup { .. }
        | UsageCommand::Compact { .. }
        | UsageCommand::RollbackCopy { .. }
        | UsageCommand::Downgrade { .. } => {
            unreachable!()
        }
    };
    let database = database.clone();
    let refresh_rates = matches!(command, UsageCommand::Reprice { .. });
    let store = tokio::task::spawn_blocking(move || {
        if refresh_rates { Store::open_for_reprice(&database, 128) } else { Store::open_existing(&database, 128) }
    })
    .await??;
    let result = match command {
        UsageCommand::Status { .. } => status(&store).await,
        UsageCommand::Enable { source, root, .. } => configure(&store, &source, &root.to_string_lossy(), true).await,
        UsageCommand::Disable { source, root, .. } => configure(&store, &source, &root.to_string_lossy(), false).await,
        UsageCommand::Scan { source, .. } => scan(&store, source).await,
        UsageCommand::Backfill { source, .. } => backfill(&store, source).await,
        UsageCommand::Reprice { all, .. } => {
            if all {
                let count = store.call(store::reprice_all).await?;
                Ok(json!({"repriced": store.startup_repriced() + count}))
            } else {
                reprice(&store).await
            }
        }
        UsageCommand::ImportKeeper { .. }
        | UsageCommand::EstimateKeeperCache { .. }
        | UsageCommand::Backup { .. }
        | UsageCommand::Compact { .. }
        | UsageCommand::RollbackCopy { .. }
        | UsageCommand::Downgrade { .. } => {
            unreachable!()
        }
    };
    let shutdown = store.shutdown().await;
    let result = result?;
    shutdown?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn source_ok(source: &str) -> Result<()> {
    if !matches!(source, "codex" | "claude_code" | "antigravity") {
        bail!("unsupported import source");
    }
    Ok(())
}
pub(crate) async fn init(store: &Store) -> Result<()> {
    store.call(|conn| {
        conn.execute_batch("CREATE TABLE IF NOT EXISTS usage_import_roots(id TEXT PRIMARY KEY,source TEXT NOT NULL,root TEXT NOT NULL,enabled INTEGER NOT NULL,last_scan_at_ms INTEGER,last_error TEXT,imported INTEGER NOT NULL DEFAULT 0,duplicate INTEGER NOT NULL DEFAULT 0,skipped INTEGER NOT NULL DEFAULT 0,unsupported INTEGER NOT NULL DEFAULT 0,failed INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS usage_import_checkpoints(root_id TEXT NOT NULL,file_id TEXT NOT NULL,offset INTEGER NOT NULL,prefix_len INTEGER NOT NULL,fingerprint TEXT NOT NULL,context TEXT NOT NULL,PRIMARY KEY(root_id,file_id));")?;
        Ok(())
    }).await
}
fn root_id(source: &str, root: &str) -> String {
    hash(format!("{source}\0{root}").as_bytes())
}
fn validate_root(root: &Path) -> Result<PathBuf> {
    if !root.is_absolute() {
        bail!("import root must be absolute");
    }
    let mut part = PathBuf::new();
    for component in root.components() {
        part.push(component);
        // A drive prefix alone (`\\?\C:`) has no metadata on Windows; only names can be links.
        if matches!(component, std::path::Component::Normal(_)) && fs::symlink_metadata(&part)?.file_type().is_symlink()
        {
            bail!("symlink import roots are unsupported");
        }
    }
    if !root.is_dir() {
        bail!("import root must be a directory");
    }
    let canonical = fs::canonicalize(root)?;
    // No provider/config reads: kernel mount metadata prevents traversing network filesystems.
    #[cfg(target_os = "linux")]
    if let Ok(mounts) = fs::read_to_string("/proc/self/mountinfo") {
        let mut selected: Option<(usize, bool)> = None;
        for line in mounts.lines() {
            let Some((left, right)) = line.split_once(" - ") else { continue };
            let Some(mount) = left.split_whitespace().nth(4) else { continue };
            let mount = mount.replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\");
            if canonical.starts_with(&mount) {
                let kind = right.split_whitespace().next().unwrap_or("");
                let network = matches!(
                    kind,
                    "nfs"
                        | "nfs4"
                        | "cifs"
                        | "smb3"
                        | "9p"
                        | "ceph"
                        | "afs"
                        | "fuse.sshfs"
                        | "fuse.rclone"
                        | "fuse.s3fs"
                );
                if selected.as_ref().is_none_or(|(length, _)| mount.len() > *length) {
                    selected = Some((mount.len(), network));
                }
            }
        }
        if selected.is_some_and(|(_, network)| network) {
            bail!("network import roots are unsupported");
        }
    }
    Ok(canonical)
}
pub async fn configure(store: &Store, source: &str, root: &str, enabled: bool) -> Result<Value> {
    source_ok(source)?;
    let raw = PathBuf::from(root);
    if root.len() > 4096 || root.chars().any(char::is_control) {
        bail!("invalid import root");
    }
    let canonical = if enabled {
        tokio::task::spawn_blocking(move || validate_root(&raw))
            .await?
            .map_err(|_| anyhow!("root unavailable or unsupported"))?
    } else {
        if !raw.is_absolute() {
            bail!("import root must be absolute")
        };
        tokio::task::spawn_blocking(move || fs::canonicalize(&raw).unwrap_or(raw)).await?
    };
    let path = canonical.to_string_lossy().into_owned();
    init(store).await?;
    let source = source.to_string();
    let id = root_id(&source, &path);
    store.call(move |conn| {
        conn.execute("INSERT INTO usage_import_roots(id,source,root,enabled) VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET enabled=excluded.enabled,last_error=NULL",params![id,source,path,enabled])?;
        Ok(())
    }).await?;
    status(store).await
}
pub async fn status(store: &Store) -> Result<Value> {
    init(store).await?;
    let imports=store.call(|conn| {
        let mut stmt=conn.prepare("SELECT source,root,enabled,last_scan_at_ms,last_error,imported,duplicate,skipped,unsupported,failed FROM usage_import_roots ORDER BY source,root")?;
        let rows=stmt.query_map([],|row| {
            let enabled:bool=row.get(2)?;let error:Option<String>=row.get(4)?;
            Ok(json!({"source":row.get::<_,String>(0)?,"root":row.get::<_,String>(1)?,"enabled":enabled,"state":if !enabled {"disabled"} else if error.is_some(){"attention"}else{"ready"},"last_scan_at_ms":row.get::<_,Option<i64>>(3)?,"last_error":error,"imported":row.get::<_,i64>(5)?,"duplicate":row.get::<_,i64>(6)?,"skipped":row.get::<_,i64>(7)?,"unsupported":row.get::<_,i64>(8)?,"failed":row.get::<_,i64>(9)?}))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }).await?;
    // Candidates are names only; no filesystem access/discovery or configuration reads.
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    let codex = std::env::var_os("CODEX_HOME").map(PathBuf::from).or_else(|| home.as_ref().map(|p| p.join(".codex")));
    let claude =
        std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).or_else(|| home.as_ref().map(|p| p.join(".claude")));
    let antigravity = std::env::var_os("ANTIGRAVITY_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|p| p.join(".gemini").join("antigravity-cli").join("brain")));
    Ok(json!({"imports":imports,"candidates":[
        {"source":"codex","kind":"sessions","root":codex.as_ref().map(|p| p.join("sessions")),"scanned":false},
        {"source":"codex","kind":"archived_sessions","root":codex.as_ref().map(|p| p.join("archived_sessions")),"scanned":false},
        {"source":"claude_code","root":claude,"scanned":false},
        {"source":"antigravity","root":antigravity,"scanned":false}
    ]}))
}
#[derive(Clone)]
struct Root {
    id: String,
    source: String,
    path: PathBuf,
}
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct Context {
    #[serde(default)]
    parser_version: String,
    session: Option<String>,
    #[serde(default)]
    thread: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    #[serde(default)]
    service_tier: Option<String>,
    #[serde(default)]
    meta_seen: bool,
    #[serde(default)]
    legacy_fork: bool,
    #[serde(default)]
    legacy_reset: bool,
    #[serde(default)]
    legacy_emitted: Vec<String>,
    #[serde(default)]
    legacy_totals: BTreeMap<String, String>,
    #[serde(skip)]
    superseded: Vec<String>,
    #[serde(skip)]
    antigravity_key: Option<String>,
    #[serde(default)]
    turns: BTreeMap<String, String>,
    #[serde(default)]
    turn_tiers: BTreeMap<String, Option<String>>,
    cumulative: Option<NativeTokens>,
    #[serde(default)]
    modern_totals: Vec<String>,
    #[serde(default)]
    watch_tag: Option<String>,
    /// The file's size, times and identity (see [`file_stat`]) when the scan that
    /// wrote this checkpoint read it to its end, if it had settled by then. While they
    /// stay the same the file has nothing new and isn't opened. Releases that don't
    /// know the field drop it, which only means the next scan reads the file again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stat: Option<String>,
}
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct NativeTokens {
    input: u64,
    read: u64,
    write: u64,
    output: u64,
    #[serde(default)]
    reasoning: Option<u64>,
}
impl NativeTokens {
    fn matches_key(&self, key: &str) -> bool {
        let fields: Vec<_> = key.split(':').collect();
        if fields.len() != 5 {
            return false;
        }
        let Some(values) = fields[..4].iter().map(|s| s.parse::<u64>().ok()).collect::<Option<Vec<_>>>() else {
            return false;
        };
        let reasoning = if fields[4] == "?" {
            None
        } else if let Ok(n) = fields[4].parse() {
            Some(n)
        } else {
            return false;
        };
        self.same_billed_usage(&Self {
            input: values[0],
            read: values[1],
            write: values[2],
            output: values[3],
            reasoning,
        })
    }
    fn same_billed_usage(&self, other: &Self) -> bool {
        self.input == other.input
            && self.read == other.read
            && self.write == other.write
            && self.output == other.output
            && self.reasoning.zip(other.reasoning).is_none_or(|(a, b)| a == b)
    }
    fn key(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.input,
            self.read,
            self.write,
            self.output,
            self.reasoning.map(|v| v.to_string()).unwrap_or_else(|| "?".into())
        )
    }
    fn diff(&self, previous: &Self) -> Option<Self> {
        Some(Self {
            input: self.input.checked_sub(previous.input)?,
            read: self.read.checked_sub(previous.read)?,
            write: self.write.checked_sub(previous.write)?,
            output: self.output.checked_sub(previous.output)?,
            reasoning: match (self.reasoning, previous.reasoning) {
                (Some(current), Some(previous)) => Some(current.checked_sub(previous)?),
                _ => None,
            },
        })
    }
    fn tokens(&self) -> Option<Tokens> {
        Some(Tokens {
            input: Some(self.input.checked_sub(self.read)?.checked_sub(self.write)?),
            cache_read: Some(self.read),
            cache_write: Some(self.write),
            output: Some(self.output),
            reasoning: self.reasoning,
            ..Tokens::default()
        })
    }
}
#[derive(Clone, Default)]
struct Checkpoint {
    offset: u64,
    prefix_len: u64,
    fingerprint: String,
    context: Context,
}
#[derive(Default, Serialize, Clone)]
pub(crate) struct Counts {
    pub imported: u64,
    pub duplicate: u64,
    pub skipped: u64,
    pub unsupported: u64,
    pub failed: u64,
    pub deferred: u64,
}
impl Counts {
    fn is_empty(&self) -> bool {
        self.imported == 0
            && self.duplicate == 0
            && self.skipped == 0
            && self.unsupported == 0
            && self.failed == 0
            && self.deferred == 0
    }
}
struct ParsedFile {
    id: String,
    expected: Option<u64>,
    checkpoint: Checkpoint,
    observations: Vec<Observation>,
    counts: Counts,
    /// The scan found nothing and would store the same checkpoint again, so
    /// committing it would only cost a WAL write and an fsync.
    unchanged: bool,
}
fn label(value: Option<&Value>) -> Option<String> {
    value?
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 200
                && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        })
        .map(str::to_string)
}
fn number(value: Option<&Value>) -> Option<u64> {
    value?.as_u64().filter(|v| *v <= MAX_TOKENS)
}
fn timestamp(v: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(v.get("timestamp")?.as_str()?).ok().map(|t| t.timestamp_millis())
}
fn codex_tokens(v: &Value) -> Tokens {
    let inclusive = number(v.get("input_tokens"));
    let read = number(v.get("cached_input_tokens"));
    let write =
        if v.get("cache_write_input_tokens").is_none() { Some(0) } else { number(v.get("cache_write_input_tokens")) };
    Tokens {
        input: inclusive.and_then(|i| i.checked_sub(read?).and_then(|i| i.checked_sub(write?))),
        cache_read: read,
        cache_write: write,
        output: number(v.get("output_tokens")),
        reasoning: number(v.get("reasoning_output_tokens")),
        ..Tokens::default()
    }
}
fn valid_numbers(v: &Value, names: &[&str]) -> Result<()> {
    for name in names {
        if let Some(value) = v.get(*name).filter(|v| !v.is_null())
            && number(Some(value)).is_none()
        {
            bail!("invalid numeric metadata")
        }
    }
    Ok(())
}
fn native(v: &Value) -> Option<NativeTokens> {
    Some(NativeTokens {
        input: number(v.get("input_tokens"))?,
        read: number(v.get("cached_input_tokens"))?,
        write: if v.get("cache_write_input_tokens").is_none() { 0 } else { number(v.get("cache_write_input_tokens"))? },
        output: number(v.get("output_tokens"))?,
        reasoning: number(v.get("reasoning_output_tokens")),
    })
}
fn validated_native(v: &Value) -> Result<NativeTokens> {
    valid_numbers(
        v,
        &[
            "input_tokens",
            "cached_input_tokens",
            "cache_write_input_tokens",
            "output_tokens",
            "reasoning_output_tokens",
        ],
    )?;
    let total = native(v).ok_or_else(|| anyhow!("estimated or invalid cumulative usage"))?;
    total
        .tokens()
        .ok_or_else(|| anyhow!("inconsistent cumulative categories"))?
        .validate()
        .map_err(|_| anyhow!("invalid cumulative metadata"))?;
    Ok(total)
}

/// Converts an allowlisted native row only. No transcript/path/credential fields survive.
pub(crate) fn parse_record(source: &str, v: &Value, context: &mut Context) -> Result<Option<Observation>> {
    if !mutates_context(source, v) {
        // Only Codex rows can change the context, and only these few kinds of them;
        // everything else reads it at most, so a failure has nothing to roll back.
        return parse_record_inner(source, v, context);
    }
    let mut candidate = context.clone();
    let result = parse_record_inner(source, v, &mut candidate);
    if result.is_ok() {
        *context = candidate;
    } else if candidate.legacy_reset {
        // A validated reset deliberately disables ambiguous legacy evidence. All
        // other failed rows leave checkpoints, supersession, and baselines intact.
        context.legacy_reset = true;
    }
    result
}

/// True for the rows whose `parse_record_inner` branch may write to the context.
fn mutates_context(source: &str, v: &Value) -> bool {
    if source != "codex" {
        return false;
    }
    let Some(payload) = v.get("payload") else { return false };
    match v.get("type").and_then(Value::as_str) {
        Some("session_meta" | "turn_context" | "token_usage_record") => true,
        Some("event_msg") => {
            matches!(payload.get("type").and_then(Value::as_str), Some("thread_settings_applied" | "token_count"))
        }
        _ => false,
    }
}

fn parse_record_inner(source: &str, v: &Value, context: &mut Context) -> Result<Option<Observation>> {
    if source == "claude_code" {
        if v.get("type").and_then(Value::as_str) != Some("assistant") {
            return Ok(None);
        }
        let Some(message) = v.get("message") else { return Ok(None) };
        let Some(usage) = message.get("usage") else { return Ok(None) };
        valid_numbers(
            usage,
            &["input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"],
        )?;
        if let Some(ttl) = usage.get("cache_creation") {
            valid_numbers(ttl, &["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"])?;
        }
        if let Some(details) = usage.get("output_tokens_details") {
            valid_numbers(details, &["reasoning_tokens", "thinking_tokens"])?;
        }
        let Some(at) = timestamp(v) else { bail!("missing timestamp") };
        let message_id = label(message.get("id"));
        let request_id = label(v.get("requestId"));
        let identity =
            message_id.clone().or_else(|| label(v.get("uuid"))).ok_or_else(|| anyhow!("missing event identity"))?;
        let mut o = Observation::new(source, format!("message:{identity}"), "anthropic", at);
        o.parser_version = PARSER.into();
        o.actual_model = label(message.get("model"));
        if let Some(cost) = v.get("costUSD").and_then(Value::as_f64) {
            let nanos = (cost * 1_000_000_000.0).round();
            if cost >= 0.0 && nanos.is_finite() && nanos < i64::MAX as f64 {
                o.numeric_metadata.insert("reported_cost_nanos".into(), nanos as u64);
            }
        }
        o.response_id = message_id;
        o.provider_request_id = request_id;
        o.session_id = label(v.get("sessionId"));
        o.service_tier = anthropic_service_tier(label(usage.get("service_tier")), usage["speed"].as_str());
        o.inference_geo = label(usage.get("inference_geo"));
        o.tokens = Tokens {
            input: number(usage.get("input_tokens")),
            cache_read: number(usage.get("cache_read_input_tokens")),
            cache_write: number(usage.get("cache_creation_input_tokens")),
            write_5m: number(usage.pointer("/cache_creation/ephemeral_5m_input_tokens")),
            write_1h: number(usage.pointer("/cache_creation/ephemeral_1h_input_tokens")),
            output: number(usage.get("output_tokens")),
            reasoning: number(usage.pointer("/output_tokens_details/thinking_tokens"))
                .or_else(|| number(usage.pointer("/output_tokens_details/reasoning_tokens"))),
            ..Tokens::default()
        };
        o.completeness = if o.tokens.total().is_some() { "complete" } else { "partial" }.into();
        o.validate().map_err(|_| anyhow!("invalid usage metadata"))?;
        return Ok(Some(o));
    }
    if source == "antigravity" {
        if v.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
            return Ok(None);
        }
        let status = v.get("status").and_then(Value::as_str);
        if !matches!(status, Some("DONE" | "ERROR")) {
            return Ok(None);
        }
        valid_numbers(
            v,
            &[
                "input_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
                "output_tokens",
                "thinking_tokens",
                "reasoning_tokens",
            ],
        )?;
        let step = v.get("step_index").and_then(Value::as_u64).ok_or_else(|| anyhow!("missing step index"))?;
        let at = v
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.timestamp_millis())
            .ok_or_else(|| anyhow!("missing timestamp"))?;
        let conv = context
            .antigravity_key
            .as_deref()
            .or(context.session.as_deref())
            .ok_or_else(|| anyhow!("missing conversation identity"))?;
        let input = number(v.get("input_tokens"));
        let cache_read =
            if v.get("cache_read_tokens").is_none() { input.map(|_| 0) } else { number(v.get("cache_read_tokens")) };
        let cache_write =
            if v.get("cache_write_tokens").is_none() { input.map(|_| 0) } else { number(v.get("cache_write_tokens")) };
        let output = number(v.get("output_tokens"));
        let reasoning = number(v.get("thinking_tokens")).or_else(|| number(v.get("reasoning_tokens")));
        if status == Some("ERROR")
            && input.unwrap_or(0) == 0
            && cache_read.unwrap_or(0) == 0
            && cache_write.unwrap_or(0) == 0
            && output.unwrap_or(0) == 0
        {
            return Ok(None);
        }
        let mut o = Observation::new(source, format!("step:{conv}:{step}"), "antigravity", at);
        o.parser_version = PARSER.into();
        o.actual_model = label(v.get("model"));
        o.session_id = context.session.clone();
        o.service_tier = Some("standard".into());
        o.set_requested_speed(Some("standard"));
        o.tokens = Tokens { input, cache_read, cache_write, output, reasoning, ..Tokens::default() };
        o.completeness =
            if status == Some("DONE") && o.tokens.total().is_some() { "complete" } else { "partial" }.into();
        o.validate().map_err(|_| anyhow!("invalid usage metadata"))?;
        return Ok(Some(o));
    }
    if source != "codex" {
        bail!("unsupported source")
    }
    let Some(payload) = v.get("payload") else { return Ok(None) };
    match v.get("type").and_then(Value::as_str) {
        Some("session_meta") => {
            if !context.meta_seen {
                context.meta_seen = true;
                context.session = label(payload.get("session_id")).or_else(|| label(payload.get("id")));
                context.thread = label(payload.get("id"));
                context.provider = label(payload.get("model_provider"));
                context.legacy_fork = payload.get("forked_from_id").is_some_and(|v| !v.is_null())
                    || payload.pointer("/source/subagent/thread_spawn/parent_thread_id").is_some_and(|v| !v.is_null());
            }
            Ok(None)
        }
        Some("turn_context") => {
            context.model = label(payload.get("model"));
            if payload.get("service_tier").is_some() {
                context.service_tier = label(payload.get("service_tier"));
            }
            if let (Some(turn), Some(model)) = (label(payload.get("turn_id")), context.model.clone()) {
                if context.turns.len() >= 64 {
                    context.turns.clear();
                    context.turn_tiers.clear();
                }
                context.turn_tiers.insert(turn.clone(), context.service_tier.clone());
                context.turns.insert(turn, model);
            }
            Ok(None)
        }
        Some("event_msg") if payload["type"] == "thread_settings_applied" => {
            if let Some(settings) = payload.get("thread_settings").filter(|v| v.is_object()) {
                // An applied settings snapshot with no requested tier resets
                // Codex to its standard speed; the old fast tier must not stick.
                context.service_tier = if settings.get("service_tier").is_none_or(Value::is_null) {
                    Some("standard".into())
                } else {
                    Some(label(settings.get("service_tier")).ok_or_else(|| anyhow!("invalid service tier"))?)
                };
            }
            Ok(None)
        }
        Some("token_usage_record") => {
            let usage = payload.get("usage").ok_or_else(|| anyhow!("missing response usage"))?;
            valid_numbers(
                usage,
                &[
                    "input_tokens",
                    "cached_input_tokens",
                    "cache_write_input_tokens",
                    "output_tokens",
                    "reasoning_output_tokens",
                ],
            )?;
            let id = label(payload.get("response_id")).ok_or_else(|| anyhow!("missing response identity"))?;
            let at = timestamp(v).ok_or_else(|| anyhow!("missing timestamp"))?;
            let mut o = Observation::new(
                source,
                format!("response:{id}"),
                context.provider.as_deref().unwrap_or("unknown"),
                at,
            );
            o.parser_version = PARSER.into();
            o.response_id = Some(id);
            o.session_id = label(payload.get("session_id")).or_else(|| context.session.clone());
            o.actual_model = match label(payload.get("turn_id")) {
                Some(id) => context.turns.get(&id).cloned(),
                None => context.model.clone(),
            };
            o.service_tier = label(payload.get("service_tier")).or_else(|| match label(payload.get("turn_id")) {
                Some(id) => context.turn_tiers.get(&id).cloned().flatten(),
                None => context.service_tier.clone(),
            });
            let requested_tier = match label(payload.get("turn_id")) {
                Some(id) => context.turn_tiers.get(&id).and_then(|tier| tier.as_deref()),
                None => context.service_tier.as_deref(),
            };
            if requested_tier.is_some() {
                o.set_requested_speed(requested_tier);
            }
            o.tokens = codex_tokens(usage);
            o.completeness = if o.tokens.total().is_some() { "complete" } else { "partial" }.into();
            if number(usage.get("input_tokens")).is_some()
                && o.tokens.cache_read.is_some()
                && o.tokens.cache_write.is_some()
                && o.tokens.input.is_none()
            {
                bail!("inconsistent input categories")
            }
            if let Some(total) = payload.get("thread_token_usage").and_then(|v| validated_native(v).ok()) {
                let key = total.key();
                if let Some(thread) = &context.thread {
                    let fallback = format!("counter:{}", hash(format!("thread:{thread}:{key}").as_bytes()));
                    // Older checkpoints kept only IDs; their latest cumulative total
                    // still lets an optional reasoning field reconcile safely.
                    if let Some(previous) = &context.cumulative {
                        let id = format!("counter:{}", hash(format!("thread:{thread}:{}", previous.key()).as_bytes()));
                        if context.legacy_emitted.contains(&id) {
                            context.legacy_totals.insert(id, previous.key());
                        }
                    }
                    let superseded: Vec<_> = context
                        .legacy_emitted
                        .iter()
                        .filter(|id| {
                            *id == &fallback || context.legacy_totals.get(*id).is_some_and(|k| total.matches_key(k))
                        })
                        .cloned()
                        .collect();
                    for id in superseded {
                        context.legacy_emitted.retain(|old| old != &id);
                        context.legacy_totals.remove(&id);
                        context.superseded.push(id);
                    }
                }
                if context.modern_totals.len() >= 64 {
                    context.modern_totals.remove(0);
                }
                context.modern_totals.push(key);
            }
            o.validate().map_err(|_| anyhow!("invalid usage metadata"))?;
            Ok(Some(o))
        }
        Some("event_msg") if payload.get("type").and_then(Value::as_str) == Some("token_count") => {
            if context.legacy_fork {
                bail!("unsupported ambiguous legacy fork usage")
            }
            if context.legacy_reset {
                bail!("unsupported ambiguous legacy usage after counter reset")
            }
            let Some(info) = payload.get("info").filter(|v| !v.is_null()) else { return Ok(None) };
            let total = validated_native(
                info.get("total_token_usage").ok_or_else(|| anyhow!("estimated or invalid cumulative usage"))?,
            )?;
            let session = context.session.clone().ok_or_else(|| anyhow!("missing session identity"))?;
            let thread =
                context.thread.as_deref().ok_or_else(|| anyhow!("unsupported missing legacy thread identity"))?;
            let at = timestamp(v).ok_or_else(|| anyhow!("missing timestamp"))?;
            let identity = hash(format!("thread:{thread}:{}", total.key()).as_bytes());
            let mut o = Observation::new(
                source,
                format!("counter:{identity}"),
                context.provider.as_deref().unwrap_or("unknown"),
                at,
            );
            o.parser_version = PARSER.into();
            o.session_id = Some(session);
            o.actual_model = context.model.clone();
            o.service_tier = context.service_tier.clone();
            if context.service_tier.is_some() {
                o.set_requested_speed(context.service_tier.as_deref());
            }
            o.tokens = total.tokens().ok_or_else(|| anyhow!("inconsistent cumulative categories"))?;
            // Legacy token_count can contain estimates/replay; explicitly partial evidence.
            o.completeness = "partial".into();
            // Validate timestamps and cumulative subsets before recording a reset.
            o.validate().map_err(|_| anyhow!("invalid usage metadata"))?;
            let first = context.cumulative.is_none();
            let previous = context
                .cumulative
                .clone()
                .unwrap_or_else(|| NativeTokens { reasoning: Some(0), ..NativeTokens::default() });
            if total == previous {
                return Ok(None);
            }
            let Some(delta) = total.diff(&previous) else {
                context.legacy_reset = true;
                bail!("unsupported ambiguous legacy usage after counter reset")
            };
            let last = info.get("last_token_usage").filter(|v| !v.is_null()).map(validated_native).transpose()?;
            if let Some(last) = &last
                && total.diff(last).is_none()
            {
                bail!("inconsistent last-response categories")
            }
            context.cumulative = Some(total.clone());
            if context.modern_totals.iter().any(|key| total.matches_key(key)) {
                // Also suppress an already stored fallback on a corrective rescan.
                context.superseded.push(o.source_event_id);
                return Ok(None);
            }
            if context.legacy_emitted.len() >= 64 {
                let removed = context.legacy_emitted.remove(0);
                context.legacy_totals.remove(&removed);
            }
            context.legacy_emitted.push(o.source_event_id.clone());
            context.legacy_totals.insert(o.source_event_id.clone(), total.key());
            // A first snapshot after resume can contain the thread's entire old
            // history. Its last response is the only per-request observation.
            // Later last values must reconcile with cumulative growth; a jump
            // can cover several requests and cannot select a context rate.
            let response = last.filter(|last| first || delta.same_billed_usage(last));
            let selected = response.as_ref().unwrap_or(&delta);
            o.tokens = selected.tokens().ok_or_else(|| anyhow!("inconsistent cumulative categories"))?;
            if response.is_some() {
                o.numeric_metadata.insert("per_request_usage".into(), 1);
                o.numeric_metadata.insert("input_total".into(), selected.input);
                o.completeness = "complete".into();
            }
            o.validate().map_err(|_| anyhow!("invalid usage metadata"))?;
            Ok(Some(o))
        }
        _ => Ok(None),
    }
}

/// Antigravity stores transcripts at `<brain>/<uuid>/.system_generated/logs/transcript.jsonl`.
/// Only a validated UUID parent is kept as a session identity so directory names never leak.
fn antigravity_conversation_uuid(path: &Path) -> Option<String> {
    let logs = path.parent()?;
    if logs.file_name().and_then(|v| v.to_str()) != Some("logs") {
        return None;
    }
    let sysgen = logs.parent()?;
    if sysgen.file_name().and_then(|v| v.to_str()) != Some(".system_generated") {
        return None;
    }
    let conv = sysgen.parent()?.file_name()?.to_str()?;
    uuid::Uuid::parse_str(conv).ok().map(|u| u.to_string())
}

fn files(source: &str, root: &Path) -> Result<Vec<PathBuf>> {
    let mut stack = vec![root.to_path_buf()];
    let mut found = Vec::new();
    let mut dirs = 0;
    #[cfg(unix)]
    let device = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(root)?.dev()
    };
    let same_device = |path: &Path| -> Result<bool> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(fs::metadata(path)?.dev() == device)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(true)
        }
    };
    let record_file = |found: &mut Vec<PathBuf>, path: PathBuf| -> Result<()> {
        if path.extension().and_then(|v| v.to_str()) == Some("zst") && path.with_extension("").exists() {
            return Ok(());
        }
        if found.len() >= MAX_FILES {
            bail!("file scan bound exceeded");
        }
        found.push(path);
        Ok(())
    };
    while let Some(dir) = stack.pop() {
        dirs += 1;
        if dirs > MAX_FILES {
            bail!("directory scan bound exceeded")
        }
        if source == "antigravity" {
            // A conversation folder keeps its transcript under `.system_generated/logs/`;
            // check that path directly so sibling `scratch`, `.user_uploaded`, and
            // `.system_generated/steps/*` subtrees never eat the directory scan budget.
            let sysgen = dir.join(".system_generated");
            if let Ok(meta) = fs::symlink_metadata(&sysgen)
                && meta.file_type().is_dir()
                && same_device(&sysgen)?
            {
                let logs = sysgen.join("logs");
                if let Ok(meta) = fs::symlink_metadata(&logs)
                    && meta.file_type().is_dir()
                    && same_device(&logs)?
                {
                    for name in ["transcript.jsonl", "transcript.jsonl.zst"] {
                        let candidate = logs.join(name);
                        if let Ok(meta) = fs::symlink_metadata(&candidate)
                            && meta.file_type().is_file()
                            && same_device(&candidate)?
                        {
                            record_file(&mut found, candidate)?;
                        }
                    }
                }
                continue;
            }
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                continue;
            }
            if !same_device(&entry.path())? {
                continue;
            }
            if kind.is_dir() {
                if source == "antigravity"
                    && dir.file_name().and_then(|v| v.to_str()) == Some(".system_generated")
                    && entry.file_name().to_str() != Some("logs")
                {
                    continue;
                }
                stack.push(entry.path())
            } else if kind.is_file()
                && entry.path().file_name().and_then(|v| v.to_str()).is_some_and(|s| {
                    if source == "antigravity" {
                        s == "transcript.jsonl" || s == "transcript.jsonl.zst"
                    } else {
                        s.ends_with(".jsonl") || s.ends_with(".jsonl.zst")
                    }
                })
            {
                record_file(&mut found, entry.path())?;
            }
        }
    }
    found.sort();
    Ok(found)
}
enum HistoryReader {
    Plain(fs::File),
    Compressed(Box<dyn Read + Send>),
}
impl Read for HistoryReader {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(file) => file.read(bytes),
            Self::Compressed(reader) => reader.read(bytes),
        }
    }
}
fn reader(path: &Path) -> Result<HistoryReader> {
    let file = fs::File::open(path)?;
    if path.extension().and_then(|v| v.to_str()) == Some("zst") {
        Ok(HistoryReader::Compressed(Box::new(zstd::stream::read::Decoder::new(file)?)))
    } else {
        Ok(HistoryReader::Plain(file))
    }
}

/// Seeking past EOF succeeds on ordinary files, so check length first: a
/// truncated history must reset its checkpoint just as a short sequential skip did.
fn seek_checkpoint(input: &mut impl Seek, offset: u64) -> Result<bool> {
    if offset > MAX_FILE + 1 || input.seek(SeekFrom::End(0))? < offset {
        return Ok(false);
    }
    input.seek(SeekFrom::Start(offset))?;
    Ok(true)
}
fn file_signature(metadata: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", metadata.dev(), metadata.ino())
    }
    #[cfg(not(unix))]
    {
        metadata
            .created()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|t| t.as_nanos().to_string())
            .unwrap_or_default()
    }
}
/// A file has settled once its newest time is this old: a write after a scan of a
/// settled file always gives it a newer time, however coarse the file system's clock.
const SETTLED_NS: i128 = 2_000_000_000;

#[cfg(test)]
thread_local! {
    /// Tests on this thread treat files as settled after this long instead.
    static SETTLED_FOR_TEST: std::cell::Cell<Option<i128>> = const { std::cell::Cell::new(None) };
    /// History files `read_file` opened on this thread.
    static OPENED_FOR_TEST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn settled_ns() -> i128 {
    #[cfg(test)]
    if let Some(ns) = SETTLED_FOR_TEST.with(std::cell::Cell::get) {
        return ns;
    }
    SETTLED_NS
}

fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(0))
}

/// What a checkpoint records of a file to know it unchanged without opening it: its
/// size, modification time and identity (on Unix also its change time, which every
/// write and permission change moves and no tool can set back), and the newest of
/// its times in nanoseconds.
fn file_stat(metadata: &fs::Metadata) -> Option<(String, i128)> {
    let modified = metadata.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    let modified = i128::try_from(modified).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let changed = i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec());
        Some((
            format!("{}:{modified}:{changed}:{}:{}", metadata.len(), metadata.dev(), metadata.ino()),
            modified.max(changed),
        ))
    }
    #[cfg(not(unix))]
    {
        Some((format!("{}:{modified}:{}", metadata.len(), file_signature(metadata)), modified))
    }
}

/// A claude_code row with only the fields `parse_record` reads for that source; the
/// message text and everything else is checked but never built. Every part still goes
/// through serde_json's `deserialize_any`, as parsing into a `Value` does: the same
/// syntax, nesting limit, string, escape and number rules, so a row fails here
/// exactly when it fails there. Anything this can't mirror (serde_json's private
/// raw-value key) fails here, and the caller parses the row into a `Value` instead.
struct ClaudeRow(Value);

const CLAUDE_ROW: &[&str] = &["type", "timestamp", "requestId", "uuid", "costUSD", "sessionId"];
const CLAUDE_MESSAGE: &[&str] = &["id", "model", "usage"];
/// The first key of an object that serde_json's `Value` reads as an embedded raw value.
const RAW_VALUE_KEY: &str = "$serde_json::private::RawValue";

impl<'de> Deserialize<'de> for ClaudeRow {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let prune = Prune { keep: CLAUDE_ROW, nested: Some(("message", CLAUDE_MESSAGE)) };
        serde::de::DeserializeSeed::deserialize(prune, deserializer).map(Self)
    }
}

/// Parses a value, keeping only an object's `keep` fields (as `Value`s) and `nested`
/// (pruned the same way, one level down). Anything that isn't an object becomes null:
/// a field lookup on it finds nothing, as on any non-object `Value`.
#[derive(Clone, Copy)]
struct Prune {
    keep: &'static [&'static str],
    nested: Option<(&'static str, &'static [&'static str])>,
}

enum Field {
    Keep(String),
    Nested(String),
    Skip,
}

/// Reads one object key as `Value` does (as a string) and says what to do with its value.
struct FieldSeed {
    prune: Prune,
    first: bool,
}

impl<'de> serde::de::DeserializeSeed<'de> for FieldSeed {
    type Value = Field;
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Field, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> serde::de::Visitor<'de> for FieldSeed {
    type Value = Field;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a field name")
    }
    fn visit_str<E: serde::de::Error>(self, key: &str) -> std::result::Result<Field, E> {
        if self.first && key == RAW_VALUE_KEY {
            return Err(E::custom("raw value key"));
        }
        Ok(if self.prune.keep.contains(&key) {
            Field::Keep(key.to_owned())
        } else if self.prune.nested.is_some_and(|(name, _)| name == key) {
            Field::Nested(key.to_owned())
        } else {
            Field::Skip
        })
    }
}

impl<'de> serde::de::DeserializeSeed<'de> for Prune {
    type Value = Value;
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Prune {
    type Value = Value;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("any JSON value")
    }
    fn visit_bool<E>(self, _: bool) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_unit<E>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Value, A::Error> {
        while seq.next_element::<Skip>()?.is_some() {}
        Ok(Value::Null)
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<Value, A::Error> {
        let mut out = serde_json::Map::new();
        let mut first = true;
        while let Some(field) = map.next_key_seed(FieldSeed { prune: self, first })? {
            first = false;
            match field {
                Field::Keep(key) => {
                    out.insert(key, map.next_value::<Value>()?);
                }
                Field::Nested(key) => {
                    let keep = self.nested.map_or(&[][..], |(_, keep)| keep);
                    out.insert(key, map.next_value_seed(Prune { keep, nested: None })?);
                }
                Field::Skip => {
                    map.next_value::<Skip>()?;
                }
            }
        }
        Ok(Value::Object(out))
    }
}

/// Any JSON value, checked as `Value` checks it and dropped.
struct Skip;

impl<'de> Deserialize<'de> for Skip {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(SkipVisitor)
    }
}

struct SkipVisitor;

/// An object key, checked as `Value` reads one: as a string.
struct SkipKey {
    first: bool,
}

impl<'de> serde::de::DeserializeSeed<'de> for SkipKey {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> serde::de::Visitor<'de> for SkipKey {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a field name")
    }
    fn visit_str<E: serde::de::Error>(self, key: &str) -> std::result::Result<(), E> {
        if self.first && key == RAW_VALUE_KEY {
            return Err(E::custom("raw value key"));
        }
        Ok(())
    }
}

impl<'de> serde::de::Visitor<'de> for SkipVisitor {
    type Value = Skip;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("any JSON value")
    }
    fn visit_bool<E>(self, _: bool) -> std::result::Result<Skip, E> {
        Ok(Skip)
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<Skip, E> {
        Ok(Skip)
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<Skip, E> {
        Ok(Skip)
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<Skip, E> {
        Ok(Skip)
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<Skip, E> {
        Ok(Skip)
    }
    fn visit_unit<E>(self) -> std::result::Result<Skip, E> {
        Ok(Skip)
    }
    fn visit_none<E>(self) -> std::result::Result<Skip, E> {
        Ok(Skip)
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Skip, A::Error> {
        while seq.next_element::<Skip>()?.is_some() {}
        Ok(Skip)
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<Skip, A::Error> {
        let mut first = true;
        while map.next_key_seed(SkipKey { first })?.is_some() {
            first = false;
            map.next_value::<Skip>()?;
        }
        Ok(Skip)
    }
}

/// One history line as a `Value`, or the error parsing it into one gives. Claude Code
/// rows skip building their message text; any row that parse refuses is parsed again
/// in full, so the outcome is always that of the full parse.
fn parse_line(source: &str, line: &[u8]) -> serde_json::Result<Value> {
    if source == "claude_code"
        && let Ok(ClaudeRow(value)) = serde_json::from_slice::<ClaudeRow>(line)
    {
        return Ok(value);
    }
    serde_json::from_slice::<Value>(line)
}
fn file_fingerprint(prefix: &[u8], signature: &str) -> String {
    let mut bytes = prefix.to_vec();
    bytes.extend_from_slice(signature.as_bytes());
    hash(&bytes)
}
fn read_file(
    path: &Path,
    root: &Root,
    checkpoint: Option<&Checkpoint>,
    watch_tag: Option<&str>,
    remaining: &mut u64,
) -> Result<ParsedFile> {
    let link = fs::symlink_metadata(path)?;
    if link.file_type().is_symlink() {
        bail!("symlink skipped")
    }
    let logical = if path.extension().and_then(|v| v.to_str()) == Some("zst") {
        path.with_extension("")
    } else {
        path.to_path_buf()
    };
    let id = hash(logical.as_os_str().as_encoded_bytes());
    // A file read to its end, settled, and unchanged since: the scan below would find
    // nothing and keep the same checkpoint, so it isn't opened at all.
    if let Some(old) = checkpoint
        && let Some(stat) = old.context.stat.as_deref()
        && old.context.parser_version == PARSER
        && old.context.watch_tag.as_deref() == watch_tag
        && (root.source != "antigravity" || old.context.session == antigravity_conversation_uuid(path))
        && file_stat(&link).is_some_and(|(now, _)| now == stat)
    {
        return Ok(ParsedFile {
            id,
            expected: Some(old.offset),
            checkpoint: old.clone(),
            observations: Vec::new(),
            counts: Counts::default(),
            unchanged: true,
        });
    }
    #[cfg(test)]
    OPENED_FOR_TEST.with(|n| n.set(n.get() + 1));
    let started_ns = now_ns();
    let before = fs::metadata(path)?;
    let signature = file_signature(&before);
    let mut cp = checkpoint.cloned().unwrap_or_default();
    let expected = checkpoint.map(|c| c.offset);
    if cp.context.parser_version != PARSER || (watch_tag.is_some() && cp.context.watch_tag.as_deref() != watch_tag) {
        cp = Checkpoint::default();
    }
    let mut input = BufReader::new(reader(path)?.take(MAX_FILE + 1));
    let mut prefix = vec![0; cp.prefix_len.min(4096) as usize];
    let n = input.read(&mut prefix)?;
    prefix.truncate(n);
    if cp.offset > 0 && (n as u64 != cp.prefix_len || file_fingerprint(&prefix, &signature) != cp.fingerprint) {
        cp = Checkpoint::default();
        input = BufReader::new(reader(path)?.take(MAX_FILE + 1));
        prefix.clear();
    } else {
        let skip = cp.offset.saturating_sub(n as u64);
        let resumed = if matches!(input.get_ref().get_ref(), HistoryReader::Plain(_)) {
            // Discard BufReader's lookahead before the absolute seek, then reset
            // Take's budget to preserve the bound on the entire logical file.
            let mut source = input.into_inner().into_inner();
            let HistoryReader::Plain(file) = &mut source else { unreachable!() };
            let offset = n as u64 + skip;
            let resumed = seek_checkpoint(file, offset)?;
            input = BufReader::new(source.take((MAX_FILE + 1).saturating_sub(offset)));
            resumed
        } else {
            // Compressed streams keep their existing bounded sequential resume.
            std::io::copy(&mut input.by_ref().take(skip), &mut std::io::sink())? == skip
        };
        if !resumed {
            cp = Checkpoint::default();
            input = BufReader::new(reader(path)?.take(MAX_FILE + 1));
            prefix.clear();
        }
    }
    cp.context.parser_version = PARSER.into();
    cp.context.watch_tag = watch_tag.map(str::to_string);
    if root.source == "antigravity" {
        let uuid = antigravity_conversation_uuid(path);
        cp.context.session = uuid.clone();
        cp.context.antigravity_key = Some(uuid.unwrap_or_else(|| id.clone()));
    }
    let mut observations = BTreeMap::<String, Observation>::new();
    let mut counts = Counts::default();
    let start = cp.offset;
    let mut line = Vec::new();
    // Whether the loop stopped at the end of the file, not at a bound or a fragment.
    let mut at_end = false;
    loop {
        if *remaining == 0 || observations.len() >= MAX_ROWS || cp.offset.saturating_sub(start) >= 8 * 1024 * 1024 {
            break;
        }
        line.clear();
        let mut complete = false;
        let mut overflow = false;
        let mut consumed = 0_u64;
        loop {
            let available = input.fill_buf()?;
            if available.is_empty() {
                break;
            }
            let take = available.iter().position(|b| *b == b'\n').map_or(available.len(), |i| i + 1);
            if prefix.len() < 4096 {
                prefix.extend_from_slice(&available[..take.min(4096 - prefix.len())]);
            }
            if !overflow {
                if line.len() + take > MAX_LINE {
                    overflow = true;
                    line.clear()
                } else {
                    line.extend_from_slice(&available[..take]);
                }
            }
            consumed += take as u64;
            complete = available[take - 1] == b'\n';
            input.consume(take);
            if complete || consumed > *remaining || consumed > MAX_FILE {
                break;
            }
        }
        if consumed == 0 {
            at_end = true;
            break;
        }
        if !complete {
            if overflow || cp.offset + consumed >= MAX_FILE {
                counts.unsupported += 1;
            }
            counts.deferred += 1;
            break;
        } // trailing fragment is retried from its start.
        if consumed > *remaining {
            counts.deferred += 1;
            break;
        }
        *remaining -= consumed;
        cp.offset += consumed;
        if cp.offset > MAX_FILE {
            counts.unsupported += 1;
            break;
        }
        if overflow {
            counts.unsupported += 1;
            continue;
        }
        match parse_line(&root.source, &line) {
            Ok(v) => match parse_record(&root.source, &v, &mut cp.context) {
                Ok(Some(o)) => {
                    for superseded in &cp.context.superseded {
                        observations.remove(superseded);
                    }
                    if observations.insert(o.source_event_id.clone(), o).is_some() {
                        counts.duplicate += 1;
                    }
                }
                Ok(None) => counts.skipped += 1,
                Err(e) => {
                    if e.to_string().starts_with("unsupported") {
                        counts.unsupported += 1
                    } else {
                        counts.failed += 1
                    }
                }
            },
            Err(_) => counts.failed += 1,
        }
    }
    // Fingerprint only committed bytes, never the partially written suffix.
    cp.prefix_len = cp.offset.min(4096);
    let mut input = reader(path)?;
    let mut current_prefix = vec![0; cp.prefix_len as usize];
    input.read_exact(&mut current_prefix)?;
    let after = fs::metadata(path)?;
    if file_signature(&after) != signature || prefix.get(..cp.prefix_len as usize) != Some(current_prefix.as_slice()) {
        bail!("history changed during scan")
    }
    cp.fingerprint = file_fingerprint(&current_prefix, &signature);
    // Recorded only when this scan read the whole file as it still is, nothing was
    // left over, and the file had settled before the scan began; else cleared.
    let plain = path.extension().and_then(|v| v.to_str()) != Some("zst");
    cp.context.stat = match (file_stat(&before), file_stat(&after)) {
        (Some((stat, newest)), Some((now, _)))
            if at_end
                && stat == now
                && counts.deferred == 0
                && counts.unsupported == 0
                && cp.offset <= MAX_FILE
                && (!plain || cp.offset == before.len())
                && started_ns.saturating_sub(newest) >= settled_ns() =>
        {
            Some(stat)
        }
        _ => None,
    };
    let unchanged = checkpoint.is_some_and(|old| {
        observations.is_empty()
            && cp.context.superseded.is_empty()
            && counts.is_empty()
            && cp.offset == old.offset
            && cp.prefix_len == old.prefix_len
            && cp.fingerprint == old.fingerprint
            && matches!(
                (serde_json::to_string(&cp.context), serde_json::to_string(&old.context)),
                (Ok(now), Ok(before)) if now == before
            )
    });
    Ok(ParsedFile {
        id,
        expected,
        checkpoint: cp,
        observations: observations.into_values().collect(),
        counts,
        unchanged,
    })
}

pub async fn scan(store: &Store, source: Option<String>) -> Result<Value> {
    scan_mode(store, source, false, false, None).await
}
pub(crate) async fn scan_outbox(store: &Store) -> Result<Value> {
    scan_mode(store, None, true, false, None).await
}
pub(crate) async fn scan_outbox_with_t3(
    store: &Store,
    t3_ag_base: &Path,
    t3_antigravity_hashes: &std::collections::HashMap<String, String>,
) -> Result<Value> {
    scan_mode(store, None, true, false, Some((t3_ag_base.to_path_buf(), t3_antigravity_hashes.clone()))).await
}
/// Matches `<t3_ag_base>/<sha256(instance_id)>/antigravity-acp/...` to a T3 Code Antigravity instance ID.
fn t3_antigravity_watch_key(
    path: &Path,
    t3_scope: Option<&(PathBuf, std::collections::HashMap<String, String>)>,
) -> Option<String> {
    let (base, hashes) = t3_scope?;
    if hashes.is_empty() {
        return None;
    }
    let rel = path.strip_prefix(base).ok()?;
    let mut parts = rel.components().filter_map(|c| c.as_os_str().to_str());
    let hash_dir = parts.next()?;
    let acp_dir = parts.next()?;
    if acp_dir != "antigravity-acp" {
        return None;
    }
    hashes.get(hash_dir).map(|instance_id| format!("watch:{instance_id}"))
}
async fn scan_mode(
    store: &Store,
    source: Option<String>,
    outbox: bool,
    reimport: bool,
    t3_scope: Option<(PathBuf, std::collections::HashMap<String, String>)>,
) -> Result<Value> {
    if let Some(source) = &source {
        source_ok(source)?
    }
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    init(store).await?;
    let roots=store.call(move |conn| {
        let mut stmt=conn.prepare("SELECT id,source,root FROM usage_import_roots WHERE enabled=1 AND (?1 IS NULL OR source=?1) ORDER BY id")?;
        Ok(stmt.query_map([source],|row|Ok(Root{id:row.get(0)?,source:row.get(1)?,path:PathBuf::from(row.get::<_,String>(2)?)}))?.collect::<rusqlite::Result<Vec<_>>>()?)
    }).await?;
    let mut all = Vec::new();
    for root in roots {
        let root_id = root.id.clone();
        let checkpoints=store.call(move |conn| {
            let mut stmt=conn.prepare("SELECT file_id,offset,prefix_len,fingerprint,context FROM usage_import_checkpoints WHERE root_id=?1")?;
            let rows=stmt.query_map([root_id],|r|Ok((r.get::<_,String>(0)?,Checkpoint{offset:r.get::<_,u64>(1)?,prefix_len:r.get::<_,u64>(2)?,fingerprint:r.get(3)?,context:serde_json::from_str(&r.get::<_,String>(4)?).unwrap_or_default()})))?;
            Ok(rows.collect::<rusqlite::Result<BTreeMap<_,_>>>()?)
        }).await?;
        let parse_root = root.clone();
        let scope = t3_scope.clone();
        let parsed = tokio::task::spawn_blocking(move || -> Result<Vec<ParsedFile>> {
            validate_root(&parse_root.path)?;
            let paths = files(&parse_root.source, &parse_root.path)?;
            let mut remaining = MAX_BYTES;
            let mut results = Vec::new();
            for path in paths {
                if remaining == 0 {
                    break;
                }
                let logical = if path.extension().and_then(|v| v.to_str()) == Some("zst") {
                    path.with_extension("")
                } else {
                    path.clone()
                };
                let id = hash(logical.as_os_str().as_encoded_bytes());
                let watch_tag = if parse_root.source == "antigravity" {
                    t3_antigravity_watch_key(&path, scope.as_ref())
                } else {
                    None
                };
                match read_file(&path, &parse_root, checkpoints.get(&id), watch_tag.as_deref(), &mut remaining) {
                    Ok(mut file) => {
                        if let Some(tag) = &watch_tag {
                            for o in &mut file.observations {
                                if o.account_id.is_none() {
                                    o.account_id = Some(tag.clone());
                                }
                            }
                        }
                        results.push(file);
                    }
                    Err(_) => results.push(ParsedFile {
                        id,
                        expected: None,
                        checkpoint: Checkpoint::default(),
                        observations: Vec::new(),
                        counts: Counts { failed: 1, ..Counts::default() },
                        unchanged: false,
                    }),
                }
            }
            Ok(results)
        })
        .await?;
        let root_id = root.id.clone();
        let result=store.call(move |conn| {
            // One durable commit for the whole root: each file still commits or rolls
            // back on its own savepoint inside it. Taking the write lock first keeps a
            // later write from failing on another connection's commit in between.
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let mut counts=Counts::default();let mut error=None;
            match parsed {
                Err(_)=>{counts.failed=1;error=Some("root unavailable or scan bound exceeded")},
                Ok(files)=>for file in files {
                    if file.counts.failed>0 && file.checkpoint.offset==0 && file.observations.is_empty() {counts.failed+=file.counts.failed;continue}
                    let enabled:bool=conn.prepare_cached("SELECT enabled FROM usage_import_roots WHERE id=?1")?.query_row([&root_id],|r|r.get(0))?;if !enabled{break}
                    let offset:Option<u64>=conn.prepare_cached("SELECT offset FROM usage_import_checkpoints WHERE root_id=?1 AND file_id=?2")?.query_row(params![root_id,file.id],|r|r.get(0)).optional()?;
                    if offset!=file.expected {counts.deferred+=1;continue}
                    // An idle history adds nothing and would rewrite its own checkpoint.
                    // The outbox path still runs, because its bound check can fail.
                    if file.unchanged && !outbox && !reimport {continue}
                    conn.execute_batch("SAVEPOINT usage_import_commit")?;
                    let commit=(||->Result<Value>{
                        if outbox {
                            let (n,bytes):(usize,usize)=conn.query_row("SELECT COUNT(*),COALESCE(SUM(length(payload)),0) FROM usage_collector_outbox",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
                            let tombstones:usize=conn.query_row("SELECT COUNT(*) FROM usage_collector_supersessions",[],|r|r.get(0))?;
                            if n+tombstones+file.observations.len()+file.checkpoint.context.superseded.len()>OUTBOX_LIMIT{bail!("outbox bound reached")}
                            for id in &file.checkpoint.context.superseded{conn.execute("INSERT OR IGNORE INTO usage_collector_supersessions(event_key) VALUES(?1)",[id])?;conn.execute("DELETE FROM usage_collector_outbox WHERE event_key=?1",[format!("codex:{id}")])?;}
                            let pending=file.observations.iter().map(serde_json::to_string).collect::<serde_json::Result<Vec<_>>>()?;
                            if n+pending.len()>OUTBOX_LIMIT || bytes+tombstones*72+pending.iter().map(String::len).sum::<usize>()+file.checkpoint.context.superseded.len()*72>OUTBOX_BYTES {bail!("outbox bound reached")}
                            let mut inserted=0;
                            for (o,payload) in file.observations.iter().zip(pending) {
                                inserted+=conn.execute("INSERT INTO usage_collector_outbox(event_key,payload,created_at_ms) VALUES(?1,?2,?3) ON CONFLICT(event_key) DO UPDATE SET payload=excluded.payload",params![format!("{}:{}",o.source,o.source_event_id),payload,chrono::Utc::now().timestamp_millis()])?;
                            }
                            conn.execute("INSERT INTO usage_import_checkpoints(root_id,file_id,offset,prefix_len,fingerprint,context) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(root_id,file_id) DO UPDATE SET offset=excluded.offset,prefix_len=excluded.prefix_len,fingerprint=excluded.fingerprint,context=excluded.context",params![root_id,file.id,file.checkpoint.offset,file.checkpoint.prefix_len,file.checkpoint.fingerprint,serde_json::to_string(&file.checkpoint.context)?])?;
                            Ok(json!({"inserted":inserted,"duplicates":0}))
                        } else {
                            let watermark:String=conn.query_row("SELECT value FROM usage_meta WHERE key='purge_before_ms'",[],|r|r.get(0))?;
                            if reimport{conn.execute("UPDATE usage_meta SET value='0' WHERE key='purge_before_ms'",[])?;}
                            let result=store::insert_batch(conn,&file.observations)?;
                            for id in &file.checkpoint.context.superseded{store::suppress_source_event(conn,"codex",id,"superseded native response evidence")?;}
                            if reimport{conn.execute("UPDATE usage_meta SET value=?1 WHERE key='purge_before_ms'",[watermark])?;}
                            conn.execute("INSERT INTO usage_import_checkpoints(root_id,file_id,offset,prefix_len,fingerprint,context) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(root_id,file_id) DO UPDATE SET offset=excluded.offset,prefix_len=excluded.prefix_len,fingerprint=excluded.fingerprint,context=excluded.context",params![root_id,file.id,file.checkpoint.offset,file.checkpoint.prefix_len,file.checkpoint.fingerprint,serde_json::to_string(&file.checkpoint.context)?])?;Ok(result)
                        }
                    })();
                    match commit {
                        Ok(result)=>{conn.execute_batch("RELEASE usage_import_commit")?;counts.imported+=result.get("inserted").and_then(Value::as_u64).or_else(||result.get("imported").and_then(Value::as_u64)).unwrap_or(file.observations.len() as u64);counts.duplicate+=result.get("duplicates").and_then(Value::as_u64).or_else(||result.get("duplicate").and_then(Value::as_u64)).unwrap_or(0);counts.duplicate+=file.counts.duplicate;counts.skipped+=file.counts.skipped+result.get("purged").and_then(Value::as_u64).unwrap_or(0);counts.failed+=file.counts.failed;counts.unsupported+=file.counts.unsupported;counts.deferred+=file.counts.deferred;},
                        Err(_)=>{conn.execute_batch("ROLLBACK TO usage_import_commit; RELEASE usage_import_commit")?;counts.deferred+=1;error=Some(if outbox{"outbox full or storage unavailable"}else{"storage unavailable"});break},
                    }
                }
            }
            if counts.failed>0 && error.is_none(){error=Some("one or more records unavailable or invalid")}
            conn.execute("UPDATE usage_import_roots SET last_scan_at_ms=?2,last_error=?3,imported=imported+?4,duplicate=duplicate+?5,skipped=skipped+?6,unsupported=unsupported+?7,failed=failed+?8 WHERE id=?1",params![root_id,chrono::Utc::now().timestamp_millis(),error,counts.imported,counts.duplicate,counts.skipped,counts.unsupported,counts.failed])?;
            conn.execute_batch("COMMIT")?;
            Ok(json!({"counts":counts,"last_error":error}))
        }).await?;
        all.push(json!({"source":root.source,"report":result}));
    }
    Ok(json!({"scans":all,"status":status(store).await?}))
}
pub async fn backfill(store: &Store, source: Option<String>) -> Result<Value> {
    if let Some(source) = &source {
        source_ok(source)?
    }
    init(store).await?;
    let filter = source.clone();
    store.call(move |conn|{conn.execute("DELETE FROM usage_import_checkpoints WHERE root_id IN (SELECT id FROM usage_import_roots WHERE enabled=1 AND (?1 IS NULL OR source=?1))",[filter])?;Ok(())}).await?;
    scan_mode(store, source, false, true, None).await
}
/// Opening the database already runs the startup step; report both passes together.
pub async fn reprice(s: &Store) -> Result<Value> {
    let now = s.call(store::reprice).await?;
    Ok(json!({"repriced": s.startup_repriced() + now}))
}
pub async fn poller(store: Store) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
    loop {
        interval.tick().await;
        if scan(&store, None).await.is_err() {
            tracing::warn!("native usage scan unavailable");
        }
    }
}

#[cfg(test)]
#[path = "import_tests.rs"]
mod tests;
