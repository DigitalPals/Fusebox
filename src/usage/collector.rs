//! Standalone metadata-only collector and separately authenticated server ingestion.
use super::{
    imports,
    store::{self, Store},
    t3::{self, LiveReport, T3Reader},
    types::{Observation, valid_label},
};
use anyhow::{Result, anyhow, bail};
use axum::{
    Json,
    body::Bytes,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use clap::Subcommand;
use rand::RngCore;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

const MAX_BATCH: usize = 200;
const MAX_BODY: usize = 512 * 1024;
const REQUESTS_PER_MINUTE: u64 = 120;
const CREDENTIAL_PREFIX: &str = "fbxc_";
const MAX_PROGRESS_COUNT: u64 = 1_000_000_000_000;
const MAX_LOCAL_DATABASE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LOCAL_SQLITE_BYTES: u64 = 130 * 1024 * 1024;
#[derive(Debug, Subcommand)]
pub enum CollectorCommand {
    /// Install a server-issued collector credential; stdin is used without --credential-file.
    Enroll {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        destination: String,
        #[arg(long)]
        credential_file: Option<PathBuf>,
        /// One Codex history folder. Repeat for archived_sessions to include archived turns.
        #[arg(long)]
        codex_root: Vec<PathBuf>,
        #[arg(long)]
        claude_root: Vec<PathBuf>,
        #[arg(long)]
        antigravity_root: Vec<PathBuf>,
    },
    /// Scan consented roots and deliver metadata, without loading proxy configuration.
    Run {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        once: bool,
        #[command(flatten)]
        quota: QuotaArgs,
        #[command(flatten)]
        t3: T3Args,
    },
    Status {
        #[arg(long)]
        state_dir: PathBuf,
    },
    Sync {
        #[arg(long)]
        state_dir: PathBuf,
    },
}
/// Antigravity quota, read automatically with Google's own `agy usage --json` CLI on this
/// machine (see [`QuotaReport`]).
#[derive(Debug, Clone, clap::Args)]
pub struct QuotaArgs {
    /// Also read Antigravity quota with Google's own `agy` CLI (`agy acp` `/usage` 1.5.31+
    /// for T3 Code profiles, or `agy usage --json` 1.5.22+ otherwise; sends no prompt to a
    /// model) and send it with the usage metadata. The CLI uses its own Google sign-in; the
    /// collector never reads it.
    #[arg(long)]
    pub antigravity_quota: bool,
    /// The `agy` program.
    #[arg(long, default_value = "agy")]
    pub agy: PathBuf,
    /// The home folder `agy` keeps its sign-in under, when not this user's own.
    #[arg(long)]
    pub agy_home: Option<PathBuf>,
    /// Seconds between quota reads (60 at least).
    #[arg(long, default_value_t = 300)]
    pub quota_every: u64,
}

/// Live activity and optional token usage from T3 Code's local userdata directory or `statev2.sqlite`.
#[derive(Debug, Clone, clap::Args)]
pub struct T3Args {
    /// T3 Code's local userdata directory (e.g. `/data/agent-state/t3/userdata`).
    /// Automatically discovers `statev2.sqlite`, every enabled Antigravity instance's
    /// `antigravity-acp` profile (falling back to `usage-home`, when `--antigravity-quota`
    /// is set), and `providers/antigravity` history.
    #[arg(long)]
    pub t3_dir: Option<PathBuf>,
    /// Read live activity (and token usage when no native history root covers the provider,
    /// or when --t3-usage is set) from T3 Code's local `statev2.sqlite` (read-only; never
    /// reads prompts or secrets). Overrides `<t3-dir>/statev2.sqlite` when both are set.
    #[arg(long)]
    pub t3_db: Option<PathBuf>,
    /// Comma-separated T3 Code providers to watch (default: antigravity). Other providers
    /// usually route through Fusebox already; list them here only when they bypass Fusebox.
    #[arg(long, default_value = "antigravity", value_delimiter = ',')]
    pub t3_providers: Vec<String>,
    /// Also send T3 Code turn token usage to the Usage page ledger even when a native
    /// history root already covers the provider.
    #[arg(long)]
    pub t3_usage: bool,
    /// Seconds between T3 Code live polls (2 at least).
    #[arg(long, default_value_t = 3)]
    pub t3_every: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalState {
    version: u32,
    id: String,
    destination: String,
    credential: String,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Batch {
    pub version: u32,
    pub observations: Vec<Observation>,
    #[serde(default)]
    pub pending: u64,
    #[serde(default)]
    pub superseded: Vec<CounterSupersession>,
    #[serde(default)]
    pub progress: Vec<SourceProgress>,
    /// Quota readings, newest per source; left out when there are none, so a collector
    /// that reads no quota still talks to servers that predate them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota: Vec<QuotaReport>,
    /// Live activity snapshot (e.g. from T3 Code); omitted when absent so older servers
    /// keep accepting usage batches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<LiveReport>,
}

/// Where a quota reading comes from. Only Google's Antigravity CLI so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSource {
    Antigravity,
}
impl QuotaSource {
    pub fn name(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
        }
    }
}

/// How the last quota read went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaState {
    Ok,
    /// The CLI has no sign-in: someone must run it once and sign in.
    SignedOut,
    /// The CLI could not be run, timed out, or gave no quota.
    Unavailable,
}

/// One account's quota as the provider's own CLI reported it on the collector's machine.
/// The collector never holds the provider sign-in, and Fusebox never asks the provider
/// itself: a watch-only account shows this reading (see `crate::watch`).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaReport {
    pub source: QuotaSource,
    /// Stable account instance key within a collector (e.g. `"antigravity"` or
    /// `"antigravity_<uuid>"` from T3 Code). Omitted for legacy single-account reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
    /// Friendly account label (Google email from `agy`'s log, or T3 Code `displayName`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    pub state: QuotaState,
    pub read_at_ms: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<QuotaGroup>,
    /// Google AI credits left, when the CLI reported them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<f64>,
    /// The account's plan, as `agy acp` last named it (read about once a day, see
    /// [`PlanBook`]). Left out when unknown, so servers that predate it still take the reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<QuotaPlan>,
}

/// An Antigravity plan as Google's own `agy acp` names it when a session opens
/// (`_meta.antigravity.tier`): `{"id": "g1-ultra-tier", "name": "Google AI Ultra"}`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaPlan {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Models that share limits ("Gemini Models", "Claude and GPT models").
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaGroup {
    pub name: String,
    pub buckets: Vec<QuotaBucket>,
}

/// One limit of a group: its window ("5h", "weekly"), what is left (0 to 1) and when it
/// is full again.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaBucket {
    pub id: String,
    pub window: String,
    pub remaining: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
}

pub const MAX_QUOTA_REPORTS: usize = 16;
const MAX_QUOTA_GROUPS: usize = 8;
const MAX_QUOTA_BUCKETS: usize = 8;
const MAX_QUOTA_TEXT: usize = 64;
/// 2020-01-01, before which no reading or reset is real.
const EARLIEST_MS: i64 = 1_577_836_800_000;

fn quota_text_ok(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= MAX_QUOTA_TEXT && !s.chars().any(char::is_control)
}

fn quota_storage_key(source: QuotaSource, account_key: Option<&str>) -> String {
    let key = t3::canonical_watch_key(account_key);
    if source == QuotaSource::Antigravity && key == "antigravity" {
        source.name().to_string()
    } else {
        format!("{}:{key}", source.name())
    }
}

impl QuotaReport {
    /// Storage key in `usage_collector_quota`: keeps `"antigravity"` for legacy/default
    /// readings so existing rows update in place, and keys extra instances distinctly.
    pub fn storage_key(&self) -> String {
        quota_storage_key(self.source, self.account_key.as_deref())
    }

    /// Bounds a reading from another machine before it is stored or shown.
    pub fn valid(&self) -> bool {
        let now = chrono::Utc::now().timestamp_millis();
        let read = (EARLIEST_MS..=now + 86_400_000).contains(&self.read_at_ms);
        let key_ok = self.account_key.as_deref().is_none_or(t3::valid_account_key);
        let label_ok = self.account_label.as_deref().is_none_or(t3::valid_account_label);
        let groups = self.groups.len() <= MAX_QUOTA_GROUPS
            && self.groups.iter().all(|g| {
                quota_text_ok(&g.name)
                    && !g.buckets.is_empty()
                    && g.buckets.len() <= MAX_QUOTA_BUCKETS
                    && g.buckets.iter().all(|b| {
                        quota_text_ok(&b.id)
                            && quota_text_ok(&b.window)
                            && b.remaining.is_finite()
                            && (0.0..=1.0).contains(&b.remaining)
                            && b.resets_at_ms.is_none_or(|at| (EARLIEST_MS..=now + 400 * 86_400_000).contains(&at))
                    })
            });
        let credits = self.credits.is_none_or(|c| c.is_finite() && (0.0..=1e12).contains(&c));
        let plan =
            self.plan.as_ref().is_none_or(|p| quota_text_ok(&p.id) && p.name.as_deref().is_none_or(quota_text_ok));
        // Only a good read carries numbers and a plan, and a good read has some numbers.
        let shape = match self.state {
            QuotaState::Ok => !self.groups.is_empty(),
            QuotaState::SignedOut | QuotaState::Unavailable => {
                self.groups.is_empty() && self.credits.is_none() && self.plan.is_none()
            }
        };
        read && key_ok && label_ok && groups && credits && plan && shape
    }

    /// The reading in the shape of Google's `retrieveUserQuotaSummary`, which
    /// `crate::quota` already reads into limits.
    pub fn summary(&self) -> Value {
        let groups: Vec<Value> = self
            .groups
            .iter()
            .map(|g| {
                let buckets: Vec<Value> = g
                    .buckets
                    .iter()
                    .map(|b| {
                        let mut bucket =
                            json!({"bucketId": b.id, "window": b.window, "remainingFraction": b.remaining});
                        if let Some(at) = b.resets_at_ms.and_then(chrono::DateTime::from_timestamp_millis) {
                            bucket["resetTime"] = at.to_rfc3339().into();
                        }
                        bucket
                    })
                    .collect();
                json!({"displayName": g.name, "buckets": buckets})
            })
            .collect();
        json!({ "groups": groups })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressSource {
    Codex,
    ClaudeCode,
    Antigravity,
}
impl ProgressSource {
    fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::ClaudeCode => "claude_code",
            Self::Antigravity => "antigravity",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressState {
    Ready,
    Attention,
    Disabled,
    Unknown,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceProgress {
    pub source: ProgressSource,
    pub state: ProgressState,
    pub imported: u64,
    pub duplicate: u64,
    pub skipped: u64,
    pub unsupported: u64,
    pub failed: u64,
    pub last_scan_at_ms: Option<i64>,
}
impl SourceProgress {
    fn valid(&self) -> bool {
        [self.imported, self.duplicate, self.skipped, self.unsupported, self.failed]
            .into_iter()
            .all(|v| v <= MAX_PROGRESS_COUNT)
            && self
                .last_scan_at_ms
                .is_none_or(|at| (1_577_836_800_000..=chrono::Utc::now().timestamp_millis() + 86_400_000).contains(&at))
            && (self.state != ProgressState::Ready || self.last_scan_at_ms.is_some())
    }
}
fn source_progress(status: &Value) -> Result<Vec<SourceProgress>> {
    let roots = status["imports"].as_array().ok_or_else(|| anyhow!("import progress unavailable"))?;
    let mut sources = vec![ProgressSource::Codex, ProgressSource::ClaudeCode];
    if roots.iter().any(|root| root["source"].as_str() == Some("antigravity")) {
        sources.push(ProgressSource::Antigravity);
    }
    sources
        .into_iter()
        .map(|source| {
            let selected: Vec<_> = roots.iter().filter(|root| root["source"].as_str() == Some(source.name())).collect();
            let enabled: Vec<_> = selected.iter().filter(|root| root["enabled"].as_bool() == Some(true)).collect();
            let count = |name: &str| -> Result<u64> {
                selected.iter().try_fold(0_u64, |sum, root| {
                    sum.checked_add(root[name].as_u64().unwrap_or(0))
                        .filter(|sum| *sum <= MAX_PROGRESS_COUNT)
                        .ok_or_else(|| anyhow!("import progress exceeds bounds"))
                })
            };
            let progress = SourceProgress {
                source,
                state: if selected.is_empty() {
                    ProgressState::Unknown
                } else if enabled.is_empty() {
                    ProgressState::Disabled
                } else if enabled.iter().any(|root| root["last_error"].is_string()) {
                    ProgressState::Attention
                } else if enabled.iter().any(|root| root["last_scan_at_ms"].as_i64().is_none()) {
                    ProgressState::Unknown
                } else {
                    ProgressState::Ready
                },
                imported: count("imported")?,
                duplicate: count("duplicate")?,
                skipped: count("skipped")?,
                unsupported: count("unsupported")?,
                failed: count("failed")?,
                last_scan_at_ms: selected.iter().filter_map(|root| root["last_scan_at_ms"].as_i64()).max(),
            };
            if !progress.valid() {
                bail!("invalid import progress")
            }
            Ok(progress)
        })
        .collect()
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CounterSupersession {
    pub source_event_id: String,
}
fn valid_supersession(id: &str) -> bool {
    id.len() == 72 && id.starts_with("counter:") && id[8..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn credential() -> String {
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    format!("{CREDENTIAL_PREFIX}{}", hex::encode(bytes))
}
fn valid_credential(value: &str) -> bool {
    value.len() == 69 && value.starts_with(CREDENTIAL_PREFIX) && value[5..].bytes().all(|b| b.is_ascii_hexdigit())
}
fn credential_hash(value: &str) -> String {
    imports::hash(value.as_bytes())
}
fn id_ok(id: &str) -> Result<()> {
    Uuid::parse_str(id).map_err(|_| anyhow!("invalid collector identity"))?;
    Ok(())
}
async fn init(store: &Store) -> Result<()> {
    store.call(|conn| {conn.execute_batch("CREATE TABLE IF NOT EXISTS usage_collectors(id TEXT PRIMARY KEY,label TEXT NOT NULL,credential_hash TEXT NOT NULL UNIQUE,revoked INTEGER NOT NULL DEFAULT 0,last_contact_at_ms INTEGER,last_sync_at_ms INTEGER,pending INTEGER NOT NULL DEFAULT 0,covered_sources TEXT NOT NULL DEFAULT '[]',time_start_ms INTEGER,time_end_ms INTEGER,rate_minute INTEGER NOT NULL DEFAULT 0,rate_count INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS usage_collector_progress(collector_id TEXT NOT NULL,source TEXT NOT NULL,payload TEXT NOT NULL,PRIMARY KEY(collector_id,source));
    CREATE TABLE IF NOT EXISTS usage_collector_quota(collector_id TEXT NOT NULL,source TEXT NOT NULL,payload TEXT NOT NULL,read_at_ms INTEGER NOT NULL,received_at_ms INTEGER NOT NULL,good_payload TEXT,PRIMARY KEY(collector_id,source));
    CREATE TABLE IF NOT EXISTS usage_collector_live(collector_id TEXT NOT NULL,source TEXT NOT NULL,reported_at_ms INTEGER NOT NULL,received_at_ms INTEGER NOT NULL,active_count INTEGER NOT NULL DEFAULT 0,turns_total INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(collector_id,source));
    CREATE TABLE IF NOT EXISTS usage_collector_watch_state(collector_id TEXT NOT NULL,account_key TEXT NOT NULL,state TEXT NOT NULL,updated_at_ms INTEGER NOT NULL,PRIMARY KEY(collector_id,account_key));
    CREATE TABLE IF NOT EXISTS usage_collector_quota_plan(collector_id TEXT NOT NULL,source TEXT NOT NULL,plan TEXT,read_at_ms INTEGER NOT NULL,PRIMARY KEY(collector_id,source));")?;Ok(())}).await
}
pub async fn enroll(store: &Store, label: String) -> Result<Value> {
    valid_label(&label).map_err(|_| anyhow!("invalid collector label"))?;
    if label.trim().is_empty() {
        bail!("collector label required")
    }
    init(store).await?;
    let id = Uuid::new_v4().to_string();
    let token = credential();
    let digest = credential_hash(&token);
    let response = json!({"collector":{"id":id,"label":label},"credential":token});
    store
        .call(move |conn| {
            conn.execute(
                "INSERT INTO usage_collectors(id,label,credential_hash) VALUES(?1,?2,?3)",
                params![id, label, digest],
            )?;
            Ok(())
        })
        .await?;
    Ok(response)
}
pub async fn rotate(store: &Store, id: String) -> Result<Value> {
    id_ok(&id)?;
    init(store).await?;
    let token = credential();
    let digest = credential_hash(&token);
    let collector = store
        .call(move |conn| {
            let label: Option<String> = conn
                .query_row("SELECT label FROM usage_collectors WHERE id=?1 AND revoked=0", [&id], |r| r.get(0))
                .optional()?;
            let Some(label) = label else { bail!("active collector not found") };
            conn.execute("UPDATE usage_collectors SET credential_hash=?2 WHERE id=?1", params![id, digest])?;
            Ok(json!({"id":id,"label":label}))
        })
        .await?;
    Ok(json!({"collector":collector,"credential":token}))
}
pub async fn revoke(store: &Store, id: String) -> Result<Value> {
    id_ok(&id)?;
    init(store).await?;
    store
        .call(move |conn| {
            if conn.execute("UPDATE usage_collectors SET revoked=1 WHERE id=?1", [id])? == 0 {
                bail!("collector not found")
            };
            Ok(())
        })
        .await?;
    status(store).await
}
pub async fn status(store: &Store) -> Result<Value> {
    init(store).await?;
    let collectors=store.call(|conn|{
        let mut stmt=conn.prepare("SELECT id,label,revoked,last_contact_at_ms,last_sync_at_ms,pending,covered_sources,time_start_ms,time_end_ms FROM usage_collectors ORDER BY label,id")?;
        let rows=stmt.query_map([],|r|{let revoked:bool=r.get(2)?;let last:Option<i64>=r.get(3)?;let synced:Option<i64>=r.get(4)?;let now=chrono::Utc::now().timestamp_millis();Ok(json!({"id":r.get::<_,String>(0)?,"label":r.get::<_,String>(1)?,"revoked":revoked,"last_contact_at_ms":last,"last_sync_at_ms":synced,"pending":r.get::<_,u64>(5)?,"state":if revoked{"revoked"}else if last.is_none(){"enrolled"}else if last.is_some_and(|t|now-t>120000){"offline"}else if synced.is_none(){"contacted"}else{"synced"},"covered_sources":serde_json::from_str::<Value>(&r.get::<_,String>(6)?).unwrap_or(json!([])),"time_start_ms":r.get::<_,Option<i64>>(7)?,"time_end_ms":r.get::<_,Option<i64>>(8)?}))})?;
        let mut rows=rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut progress=conn.prepare("SELECT payload FROM usage_collector_progress WHERE collector_id=?1 ORDER BY source")?;
        for collector in &mut rows {
            let reports=progress.query_map([collector["id"].as_str().unwrap_or("")],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            collector["progress"]=serde_json::to_value(reports.into_iter().map(|v|serde_json::from_str::<SourceProgress>(&v)).collect::<serde_json::Result<Vec<_>>>()?)?;
        }
        // How each collector's last quota read went; the numbers belong to the account that shows them.
        let mut quota=conn.prepare("SELECT payload,received_at_ms FROM usage_collector_quota WHERE collector_id=?1 ORDER BY source")?;
        for collector in &mut rows {
            let reports=quota.query_map([collector["id"].as_str().unwrap_or("")],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            collector["quota"]=Value::Array(reports.into_iter().filter_map(|(payload,received)|{
                let report:QuotaReport=serde_json::from_str(&payload).ok()?;
                let mut item=json!({"source":report.source,"state":report.state,"read_at_ms":report.read_at_ms,"received_at_ms":received});
                if let Some(key)=&report.account_key {
                    item["account_key"]=key.clone().into();
                }
                if let Some(label)=&report.account_label {
                    item["account_label"]=label.clone().into();
                }
                Some(item)
            }).collect());
        }
        // Latest live telemetry (e.g. from T3 Code) seen from each collector.
        let mut live=conn.prepare("SELECT source,reported_at_ms,received_at_ms,active_count,turns_total FROM usage_collector_live WHERE collector_id=?1 ORDER BY source")?;
        for collector in &mut rows {
            let reports=live.query_map([collector["id"].as_str().unwrap_or("")],|r|Ok(json!({"source":r.get::<_,String>(0)?,"reported_at_ms":r.get::<_,i64>(1)?,"received_at_ms":r.get::<_,i64>(2)?,"active":r.get::<_,u64>(3)?,"turns":r.get::<_,u64>(4)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
            collector["live"]=Value::Array(reports);
        }
        Ok(rows)
    }).await?;
    Ok(json!({"collectors":collectors}))
}
fn response(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({"error":code}))).into_response()
}

/// A collector's latest quota reading, as stored when it arrived, and its latest good one
/// (the numbers to keep showing while the CLI can't read, also after a restart).
#[derive(Debug, Clone)]
pub struct StoredQuota {
    pub collector_id: String,
    pub collector_label: String,
    pub revoked: bool,
    pub report: QuotaReport,
    pub last_good: Option<QuotaReport>,
    pub received_at_ms: i64,
}

/// The latest quota readings, of every collector or of one.
pub async fn quota_reports(store: &Store, collector: Option<String>) -> Result<Vec<StoredQuota>> {
    init(store).await?;
    store
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT q.collector_id,c.label,c.revoked,q.payload,q.received_at_ms,q.good_payload,p.plan,p.read_at_ms FROM usage_collector_quota q \
                 JOIN usage_collectors c ON c.id=q.collector_id \
                 LEFT JOIN usage_collector_quota_plan p ON p.collector_id=q.collector_id AND p.source=q.source \
                 WHERE ?1 IS NULL OR q.collector_id=?1 ORDER BY q.collector_id,q.source",
            )?;
            type Row = (String, String, bool, String, i64, Option<String>, Option<String>, Option<i64>);
            let rows = stmt
                .query_map([collector], |r| -> rusqlite::Result<Row> {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows
                .into_iter()
                .filter_map(|(collector_id, collector_label, revoked, payload, received_at_ms, good, plan, plan_read_at)| {
                    let mut report: QuotaReport = serde_json::from_str(&payload).ok()?;
                    let mut last_good: Option<QuotaReport> = good.and_then(|good| serde_json::from_str(&good).ok());
                    // The plan belongs to the last good reading (the latest one, when good): only
                    // to the very one it came with, not to one a server without plans stored since.
                    if let Some(good) = &mut last_good
                        && plan_read_at == Some(good.read_at_ms)
                    {
                        good.plan = plan.and_then(|plan| serde_json::from_str(&plan).ok());
                        if report.state == QuotaState::Ok {
                            report.plan = good.plan.clone();
                        }
                    }
                    Some(StoredQuota { collector_id, collector_label, revoked, report, last_good, received_at_ms })
                })
                .collect())
        })
        .await
}

/// A collector's label, and whether it was revoked; `None` when there is no such collector.
pub async fn collector_label(store: &Store, id: String) -> Result<Option<(String, bool)>> {
    id_ok(&id)?;
    init(store).await?;
    store
        .call(move |conn| {
            Ok(conn
                .query_row("SELECT label,revoked FROM usage_collectors WHERE id=?1", [id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?)
        })
        .await
}

/// Records whether a collector's watch account instance was provisioned or explicitly removed,
/// so failed first reads or disk errors can retry provisioning without resurrecting removed accounts.
pub async fn mark_watch_state(
    store: &Store,
    collector_id: String,
    account_key: String,
    state: &'static str,
) -> Result<()> {
    id_ok(&collector_id)?;
    let key = t3::canonical_watch_key(Some(&account_key)).to_string();
    init(store).await?;
    let now = chrono::Utc::now().timestamp_millis();
    store
        .call(move |conn| {
            conn.execute(
                "INSERT INTO usage_collector_watch_state(collector_id,account_key,state,updated_at_ms) \
                 VALUES(?1,?2,?3,?4) \
                 ON CONFLICT(collector_id,account_key) DO UPDATE SET state=excluded.state,updated_at_ms=excluded.updated_at_ms",
                params![collector_id, key, state, now],
            )?;
            Ok(())
        })
        .await
}

/// Live telemetry committed with a collector batch, ready to update live dashboard state.
#[derive(Debug, Clone)]
pub struct IngestedLive {
    pub collector_id: String,
    pub collector_label: String,
    pub report: LiveReport,
}

/// Side-effects that `api::ingest` should apply after a collector batch commits.
#[derive(Debug, Default)]
pub struct IngestNotice {
    pub quota_from: Option<String>,
    pub live: Option<IngestedLive>,
}

/// Server-owned watch-only Antigravity accounts for collector observation attribution:
/// `(collector_id, canonical_watch_key) -> watch_account_id`.
pub type WatchAccountMap = std::collections::HashMap<(String, String), String>;

/// A collector batch that has been authenticated, rate-limited, and validated, ready for
/// optional watch-account auto-provisioning and atomic database commit.
pub struct AuthenticatedBatch {
    pub collector_id: String,
    pub collector_label: String,
    /// `Ok` quota reports whose canonical instance key has never been provisioned or removed.
    pub provision_candidates: Vec<QuotaReport>,
    digest: String,
    batch: Batch,
    /// Per-observation validated canonical watch key (when an Antigravity observation carried `watch:<key>`).
    watch_tags: Vec<Option<String>>,
}

#[cfg(test)]
pub async fn ingest(store: &Store, headers: HeaderMap, body: Bytes) -> Response {
    ingest_reporting(store, headers, body).await.0
}

/// [`ingest`], also reporting stored quota readings and live snapshots to the caller.
#[cfg(test)]
pub async fn ingest_reporting(store: &Store, headers: HeaderMap, body: Bytes) -> (Response, IngestNotice) {
    match authenticate_batch(store, headers, body).await {
        Ok(auth) => commit_authenticated_batch(store, auth, &WatchAccountMap::new()).await,
        Err(resp) => (*resp, IngestNotice::default()),
    }
}

/// Authenticates and validates an incoming collector batch, checks per-collector stored quota
/// bounds, and identifies any first-time `Ok` quota instances eligible for auto-provisioning.
pub async fn authenticate_batch(
    store: &Store,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<AuthenticatedBatch, Box<Response>> {
    let refuse = |status, code| Err(Box::new(response(status, code)));
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    if !valid_credential(bearer) {
        return refuse(StatusCode::UNAUTHORIZED, "collector credential required");
    }
    if body.len() > MAX_BODY {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "batch exceeds limit");
    }
    if init(store).await.is_err() {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "usage storage unavailable");
    }
    let digest = credential_hash(bearer);
    let lookup_digest = digest.clone();
    // Contact and request-rate counters are separate from a successfully committed sync.
    let identity = store
        .call(move |conn| {
            let row: Option<(String, String, u64, u64)> = conn
                .query_row(
                    "SELECT id,label,rate_minute,rate_count FROM usage_collectors WHERE credential_hash=?1 AND revoked=0",
                    [lookup_digest],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((id, label, minute, count)) = row else { return Ok(None) };
            let now = chrono::Utc::now().timestamp_millis();
            let current = (now / 60000) as u64;
            let count = if minute == current { count + 1 } else { 1 };
            conn.execute(
                "UPDATE usage_collectors SET last_contact_at_ms=?2,rate_minute=?3,rate_count=?4 WHERE id=?1",
                params![id, now, current, count],
            )?;
            Ok(Some((id, label, count <= REQUESTS_PER_MINUTE)))
        })
        .await;
    let (id, collector_label) = match identity {
        Ok(Some((id, label, true))) => (id, label),
        Ok(Some((_, _, false))) => return refuse(StatusCode::TOO_MANY_REQUESTS, "collector rate limit"),
        Ok(None) => return refuse(StatusCode::UNAUTHORIZED, "collector credential invalid"),
        Err(_) => return refuse(StatusCode::SERVICE_UNAVAILABLE, "usage storage unavailable"),
    };
    let mut batch: Batch = match serde_json::from_slice(&body) {
        Ok(batch) => batch,
        Err(_) => return refuse(StatusCode::BAD_REQUEST, "invalid metadata batch"),
    };
    let mut seen_quota = std::collections::HashSet::new();
    if batch.version != 1
        || batch.observations.len() > MAX_BATCH
        || batch.superseded.len() > MAX_BATCH
        || batch.superseded.iter().any(|s| !valid_supersession(&s.source_event_id))
        || batch.pending > (imports::OUTBOX_LIMIT * 2) as u64
        || batch.progress.len() > 3
        || batch.progress.iter().any(|p| !p.valid())
        || batch.progress.iter().enumerate().any(|(i, a)| batch.progress[i + 1..].iter().any(|b| a.source == b.source))
        || batch.quota.len() > MAX_QUOTA_REPORTS
        || batch.quota.iter().any(|q| !q.valid() || !seen_quota.insert(q.storage_key()))
        || batch.live.as_ref().is_some_and(|l| !l.valid())
    {
        return refuse(StatusCode::BAD_REQUEST, "unsupported batch or bounds");
    }
    let mut watch_tags = Vec::with_capacity(batch.observations.len());
    for o in &mut batch.observations {
        if !matches!(o.source.as_str(), "claude_code" | "codex" | "antigravity" | "t3_code") {
            return refuse(StatusCode::BAD_REQUEST, "collector source not allowed");
        }
        if o.source == "claude_code" && o.provider != "anthropic" {
            return refuse(StatusCode::BAD_REQUEST, "collector provider mismatch");
        }
        if o.source == "antigravity" && o.provider != "antigravity" {
            return refuse(StatusCode::BAD_REQUEST, "collector provider mismatch");
        }
        if o.source == "t3_code" && !matches!(o.provider.as_str(), "antigravity" | "anthropic" | "openai" | "meta") {
            return refuse(StatusCode::BAD_REQUEST, "collector provider mismatch");
        }
        if o.validate().is_err() {
            return refuse(StatusCode::BAD_REQUEST, "invalid usage metadata");
        }
        // Credentials bind origin. Imported identity cannot confer trusted proxy/client/account
        // claims; only a validated `watch:<key>` Antigravity tag is kept for server-side
        // resolution against this collector's own watch accounts.
        let watch_tag = if o.provider == "antigravity" {
            o.account_id
                .as_deref()
                .and_then(|s| s.strip_prefix("watch:"))
                .filter(|k| t3::valid_account_key(k))
                .map(|k| t3::canonical_watch_key(Some(k)).to_string())
        } else {
            None
        };
        watch_tags.push(watch_tag);
        o.origin_id = format!("collector:{id}");
        o.ingested_at_ms = chrono::Utc::now().timestamp_millis();
        o.account_id = None;
        o.auth_type = None;
        o.client_id = None;
        o.logical_request_id = None;
        o.attempt_id = None;
        o.status = None;
        o.logical_success = None;
        o.requested_model = None;
    }
    let check_id = id.clone();
    let incoming_keys: Vec<String> = batch.quota.iter().map(QuotaReport::storage_key).collect();
    let check = store
        .call(move |conn| -> Result<(bool, std::collections::HashSet<String>)> {
            let mut existing: std::collections::HashSet<String> = conn
                .prepare("SELECT source FROM usage_collector_quota WHERE collector_id=?1")?
                .query_map([&check_id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            for k in incoming_keys {
                existing.insert(k);
            }
            if existing.len() > MAX_QUOTA_REPORTS {
                return Ok((false, std::collections::HashSet::new()));
            }
            let tracked: std::collections::HashSet<String> = conn
                .prepare("SELECT account_key FROM usage_collector_watch_state WHERE collector_id=?1")?
                .query_map([&check_id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok((true, tracked))
        })
        .await;
    let tracked_watch = match check {
        Ok((true, tracked)) => tracked,
        Ok((false, _)) => return refuse(StatusCode::BAD_REQUEST, "collector quota instance limit exceeded"),
        Err(_) => return refuse(StatusCode::SERVICE_UNAVAILABLE, "usage storage unavailable"),
    };
    let provision_candidates = batch
        .quota
        .iter()
        .filter(|q| {
            q.state == QuotaState::Ok && !tracked_watch.contains(t3::canonical_watch_key(q.account_key.as_deref()))
        })
        .cloned()
        .collect();
    Ok(AuthenticatedBatch { collector_id: id, collector_label, provision_candidates, digest, batch, watch_tags })
}

/// Resolves validated `watch:<key>` Antigravity tags using `watch_accounts` and commits an
/// authenticated collector batch atomically.
pub async fn commit_authenticated_batch(
    store: &Store,
    mut auth: AuthenticatedBatch,
    watch_accounts: &WatchAccountMap,
) -> (Response, IngestNotice) {
    let mut notice = IngestNotice::default();
    let id = auth.collector_id;
    let digest = auth.digest;
    for (o, tag) in auth.batch.observations.iter_mut().zip(auth.watch_tags.iter()) {
        o.account_id = tag.as_deref().and_then(|key| watch_accounts.get(&(id.clone(), key.to_string())).cloned());
    }
    let count = auth.batch.observations.len();
    let superseded_count = auth.batch.superseded.len();
    let quota_count = auth.batch.quota.len();
    let live_report = auth.batch.live.clone();
    let live_count = usize::from(live_report.is_some());
    let collector_id = id.clone();
    let batch = auth.batch;
    enum CommitError {
        QuotaLimit,
        Other,
    }
    let result = store
        .call(move |conn| -> Result<std::result::Result<(Value, String), CommitError>> {
            // Recheck inside the serialized commit: rotate/revoke may have raced authentication.
            let label: Option<String> = conn
                .query_row(
                    "SELECT label FROM usage_collectors WHERE id=?1 AND credential_hash=?2 AND revoked=0",
                    params![collector_id, digest],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(label) = label else { return Ok(Err(CommitError::Other)) };
            conn.execute_batch("SAVEPOINT usage_collector_ingest")?;
            let inner = (|| -> Result<std::result::Result<(Value, String), CommitError>> {
                if !batch.quota.is_empty() {
                    let mut existing: std::collections::HashSet<String> = conn
                        .prepare("SELECT source FROM usage_collector_quota WHERE collector_id=?1")?
                        .query_map([&collector_id], |r| r.get::<_, String>(0))?
                        .collect::<rusqlite::Result<_>>()?;
                    for report in &batch.quota {
                        existing.insert(report.storage_key());
                    }
                    if existing.len() > MAX_QUOTA_REPORTS {
                        return Ok(Err(CommitError::QuotaLimit));
                    }
                }
                let result = store::insert_batch(conn, &batch.observations)?;
                for superseded in &batch.superseded {
                    store::suppress_origin_event(
                        conn,
                        "codex",
                        &superseded.source_event_id,
                        &format!("collector:{collector_id}"),
                        "superseded native response evidence",
                    )?;
                }
                for progress in &batch.progress {
                    conn.execute(
                        "INSERT INTO usage_collector_progress(collector_id,source,payload) VALUES(?1,?2,?3) ON CONFLICT(collector_id,source) DO UPDATE SET payload=excluded.payload",
                        params![collector_id, progress.source.name(), serde_json::to_string(progress)?],
                    )?;
                }
                // Only the newest reading counts: a delayed batch must not bring back an older one.
                let now_ms = chrono::Utc::now().timestamp_millis();
                for report in &batch.quota {
                    let storage_key = report.storage_key();
                    // The plan is kept beside the reading, so a server that predates plans
                    // still reads every stored reading after a rollback.
                    let payload = serde_json::to_string(&QuotaReport { plan: None, ..report.clone() })?;
                    let good = (report.state == QuotaState::Ok).then(|| payload.clone());
                    let stored = conn.execute(
                        "INSERT INTO usage_collector_quota(collector_id,source,payload,read_at_ms,received_at_ms,good_payload) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(collector_id,source) DO UPDATE SET payload=excluded.payload,read_at_ms=excluded.read_at_ms,received_at_ms=excluded.received_at_ms,good_payload=COALESCE(excluded.good_payload,usage_collector_quota.good_payload) WHERE excluded.read_at_ms>=usage_collector_quota.read_at_ms",
                        params![collector_id, storage_key, payload, report.read_at_ms, now_ms, good],
                    )?;
                    // The plan of the last good reading, or none when it carried none.
                    if stored > 0 && report.state == QuotaState::Ok {
                        let plan = report.plan.as_ref().map(serde_json::to_string).transpose()?;
                        conn.execute(
                            "INSERT INTO usage_collector_quota_plan(collector_id,source,plan,read_at_ms) VALUES(?1,?2,?3,?4) ON CONFLICT(collector_id,source) DO UPDATE SET plan=excluded.plan,read_at_ms=excluded.read_at_ms",
                            params![collector_id, storage_key, plan, report.read_at_ms],
                        )?;
                    }
                }
                if let Some(live) = &batch.live {
                    conn.execute(
                        "INSERT INTO usage_collector_live(collector_id,source,reported_at_ms,received_at_ms,active_count,turns_total) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(collector_id,source) DO UPDATE SET reported_at_ms=excluded.reported_at_ms,received_at_ms=excluded.received_at_ms,active_count=excluded.active_count,turns_total=usage_collector_live.turns_total+excluded.turns_total WHERE excluded.reported_at_ms>=usage_collector_live.reported_at_ms",
                        params![collector_id, live.source.name(), live.reported_at_ms, now_ms, live.active.len() as i64, live.turns.len() as i64],
                    )?;
                }
                let old_sources: String =
                    conn.query_row("SELECT covered_sources FROM usage_collectors WHERE id=?1", [&collector_id], |r| {
                        r.get(0)
                    })?;
                let mut sources: std::collections::BTreeSet<String> =
                    serde_json::from_str(&old_sources).unwrap_or_default();
                sources.extend(batch.observations.iter().map(|o| o.source.clone()));
                let start = batch.observations.iter().map(|o| o.event_at_ms).min();
                let end = batch.observations.iter().map(|o| o.event_at_ms).max();
                conn.execute(
                    "UPDATE usage_collectors SET last_sync_at_ms=?2,pending=?3,covered_sources=?4,time_start_ms=CASE WHEN ?5 IS NULL THEN time_start_ms WHEN time_start_ms IS NULL THEN ?5 ELSE MIN(time_start_ms,?5) END,time_end_ms=CASE WHEN ?6 IS NULL THEN time_end_ms WHEN time_end_ms IS NULL THEN ?6 ELSE MAX(time_end_ms,?6) END WHERE id=?1",
                    params![
                        collector_id,
                        now_ms,
                        batch.pending.saturating_sub((count + superseded_count) as u64),
                        serde_json::to_string(&sources)?,
                        start,
                        end
                    ],
                )?;
                Ok(Ok((result, label)))
            })();
            match inner {
                Ok(Ok(result)) => {
                    conn.execute_batch("RELEASE usage_collector_ingest")?;
                    Ok(Ok(result))
                }
                Ok(Err(err)) => {
                    conn.execute_batch("ROLLBACK TO usage_collector_ingest; RELEASE usage_collector_ingest")?;
                    Ok(Err(err))
                }
                Err(e) => {
                    conn.execute_batch("ROLLBACK TO usage_collector_ingest; RELEASE usage_collector_ingest")?;
                    Err(e)
                }
            }
        })
        .await;
    let resp = match result {
        Ok(Ok((result, label))) => {
            if quota_count > 0 {
                notice.quota_from = Some(id.clone());
            }
            if let Some(report) = live_report {
                notice.live = Some(IngestedLive { collector_id: id.clone(), collector_label: label, report });
            }
            Json(json!({"version":1,"durable":true,"collector_id":id,"acknowledged":count,"acknowledged_superseded":superseded_count,"acknowledged_quota":quota_count,"acknowledged_live":live_count,"result":result})).into_response()
        }
        Ok(Err(CommitError::QuotaLimit)) => {
            response(StatusCode::BAD_REQUEST, "collector quota instance limit exceeded")
        }
        Ok(Err(CommitError::Other)) | Err(_) => response(StatusCode::SERVICE_UNAVAILABLE, "batch not committed"),
    };
    (resp, notice)
}

fn validate_destination(destination: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(destination).map_err(|_| anyhow!("invalid collector destination"))?;
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        bail!("destination must not contain credentials, query, or fragment")
    }
    let host = url.host_str().ok_or_else(|| anyhow!("destination host required"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        bail!("non-loopback destination requires verified HTTPS")
    }
    if url.path() != "/api/usage-ingest" {
        bail!("destination must end in /api/usage-ingest")
    }
    Ok(url)
}
fn secure_dir(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("state directory must be absolute")
    }
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        if current.exists() && fs::symlink_metadata(&current)?.file_type().is_symlink() {
            bail!("symlink state directory is unsupported")
        }
    }
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        if meta.file_type().is_symlink() {
            bail!("invalid state directory")
        }
    }
    Ok(())
}
fn protected_read(path: &Path) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).map_err(|_| anyhow!("protected file unavailable"))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 8192 {
        bail!("invalid protected file")
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            bail!("protected file requires mode 0600 or stricter")
        }
    }
    fs::read(path).map_err(|_| anyhow!("protected file unavailable"))
}
fn atomic_state(path: &Path, state: &LocalState) -> Result<()> {
    let parent = path.parent().ok_or_else(|| anyhow!("state directory required"))?;
    let temporary = parent.join(format!(".state-{}.tmp", Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec(state)?)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        // Windows can't open a directory as a file; its rename is already durable.
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(|_| anyhow!("collector state write failed"))
}
fn local_state(directory: &Path) -> Result<LocalState> {
    let state: LocalState = serde_json::from_slice(&protected_read(&directory.join("collector.json"))?)
        .map_err(|_| anyhow!("invalid collector state"))?;
    if state.version != 1 || !valid_credential(&state.credential) {
        bail!("invalid collector state")
    }
    id_ok(&state.id)?;
    validate_destination(&state.destination)?;
    Ok(state)
}
fn outbox_sidecar(path: &Path) -> Result<Option<fs::File>> {
    // DELETE-mode journals may disappear on commit, including while the previous
    // writer finishes shutting down. Inspect the link itself (even if dangling).
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => bail!("symlink outbox sidecar unsupported"),
        Ok(metadata) if !metadata.is_file() => bail!("invalid outbox sidecar"),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    match fs::File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
async fn local_store(directory: PathBuf) -> Result<Store> {
    let store = tokio::task::spawn_blocking(move || -> Result<Store> {
        secure_dir(&directory)?;
        let database = directory.join("outbox.sqlite3");
        if database.exists() && fs::symlink_metadata(&database)?.file_type().is_symlink() {
            bail!("symlink outbox unsupported")
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = directory.join(format!("outbox.sqlite3{suffix}"));
            if let Some(file) = outbox_sidecar(&sidecar)? {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // A descriptor remains valid if SQLite unlinks the sidecar.
                    file.set_permissions(fs::Permissions::from_mode(0o600))?;
                }
                #[cfg(not(unix))]
                drop(file);
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            if !database.exists() {
                fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&database)?;
            }
            fs::set_permissions(&database, fs::Permissions::from_mode(0o600))?;
        }
        // SQLite inherits the database's 0600 mode for newly created sidecars.
        // Do not sweep paths after starting its worker: a commit can unlink a
        // rollback journal between an existence check and chmod.
        Store::open_collector(&database, MAX_LOCAL_DATABASE_BYTES)
    })
    .await??;
    imports::init(&store).await?;
    store.call(|conn|{conn.execute_batch("CREATE TABLE IF NOT EXISTS usage_collector_outbox(sequence INTEGER PRIMARY KEY AUTOINCREMENT,event_key TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,created_at_ms INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS usage_collector_local_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS usage_collector_supersessions(event_key TEXT PRIMARY KEY);")?;Ok(())}).await?;
    Ok(store)
}
async fn local_status(store: &Store, state: &LocalState) -> Result<Value> {
    let queue=store.call(|conn|{
        let (pending,bytes):(u64,u64)=conn.query_row("SELECT COUNT(*),COALESCE(SUM(length(payload)),0) FROM usage_collector_outbox",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
        let superseded:u64=conn.query_row("SELECT COUNT(*) FROM usage_collector_supersessions",[],|r|r.get(0))?;
        let mut stmt=conn.prepare("SELECT key,value FROM usage_collector_local_meta WHERE key IN ('last_contact_at_ms','last_sync_at_ms','last_error','server_id','quota_state','quota_read_at_ms','quota_accounts','t3_state','t3_read_at_ms','t3_active')")?;
        let meta=stmt.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<std::collections::BTreeMap<_,_>>>()?;
        let page_size:u64=conn.query_row("PRAGMA page_size",[],|r|r.get(0))?;
        let pages:u64=conn.query_row("PRAGMA page_count",[],|r|r.get(0))?;
        let free:u64=conn.query_row("PRAGMA freelist_count",[],|r|r.get(0))?;
        let max_pages:u64=conn.query_row("PRAGMA max_page_count",[],|r|r.get(0))?;
        let storage_full=pages>=max_pages && free==0;
        Ok(json!({"pending":pending+superseded,"pending_bytes":bytes+superseded*72,"superseded":superseded,"max_pending":imports::OUTBOX_LIMIT,"max_pending_bytes":imports::OUTBOX_BYTES,"metadata":meta,"storage":{"journal_mode":"delete","database_bytes":pages*page_size,"free_page_bytes":free*page_size,"database_limit_bytes":MAX_LOCAL_DATABASE_BYTES,"sqlite_files_budget_bytes":MAX_LOCAL_SQLITE_BYTES,"state":if storage_full{"full"}else{"ready"}},"paused":storage_full || pending+superseded>=imports::OUTBOX_LIMIT as u64 || bytes+superseded*72>=imports::OUTBOX_BYTES as u64}))
    }).await?;
    Ok(
        json!({"collector":{"id":state.id,"destination":state.destination,"state":if queue["paused"]==true{"paused"}else if queue["metadata"]["last_error"].is_string(){"offline"}else if queue["pending"].as_u64().unwrap_or(0)>0{"pending"}else{"ready"},"outbox":queue},"imports":imports::status(store).await?}),
    )
}
async fn record_failure(store: &Store, code: &str) -> Result<()> {
    let code = code.to_string();
    store.call(move|conn|{conn.execute("INSERT INTO usage_collector_local_meta(key,value) VALUES('last_error',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[code])?;Ok(())}).await
}

fn serialized_size(value: &impl Serialize) -> serde_json::Result<usize> {
    crate::json_size::serialized_size(value, usize::MAX)
}

/// JSON array elements contribute their own encoded bytes and a separating
/// comma. Count the envelope once and each observation once, without cloning or
/// serializing every earlier observation again for each candidate.
fn fill_batch(batch: &mut Batch, records: Vec<(u64, String)>, limit: usize) -> Result<Vec<(u64, String)>> {
    let mut bytes = serialized_size(batch)?;
    let mut sequences = Vec::new();
    for (sequence, payload) in records {
        let observation: Observation =
            serde_json::from_str(&payload).map_err(|_| anyhow!("invalid outbox metadata"))?;
        let candidate = bytes
            .saturating_add(serialized_size(&observation)?)
            .saturating_add(usize::from(!batch.observations.is_empty()));
        if candidate > limit {
            break;
        }
        bytes = candidate;
        batch.observations.push(observation);
        sequences.push((sequence, payload));
    }
    Ok(sequences)
}

/// Sends the outbox, with the newest quota reading and T3 Code live snapshot when held.
async fn synchronize(
    store: &Store,
    state: &LocalState,
    quota: Option<&QuotaSlot>,
    live: Option<&LiveSlot>,
) -> Result<Value> {
    let url = validate_destination(&state.destination)?;
    // Same roots as every other outbound client: the Mozilla set plus the system store,
    // so a destination behind a locally installed CA verifies too.
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(crate::tls::http(false))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut sent = 0_u64;
    // The newest quota readings and live snapshot ride with the first batch.
    // Filter out any locally invalid report before sending, and put the default instance first
    // so legacy single-account fallback probes cleanly.
    let mut readings: Vec<QuotaReport> =
        quota.map(|slot| slot.lock().iter().filter(|r| r.valid()).cloned().collect()).unwrap_or_default();
    readings.sort_by_key(|r| usize::from(t3::canonical_watch_key(r.account_key.as_deref()) != "antigravity"));
    let mut deferred_quota = std::collections::VecDeque::<QuotaReport>::new();
    let mut downgraded_quota: Option<(String, i64)> = None;
    let mut skip_t3_observations = false;
    let mut acknowledged_any = false;
    let mut live_snapshot = live.and_then(|slot| slot.lock().clone());
    for _ in 0..50 {
        let progress = source_progress(&imports::status(store).await?)?;
        let skip_t3 = i32::from(skip_t3_observations);
        let (records, pending, superseded) = store
            .call(move |conn| {
                let pending: u64 = conn.query_row("SELECT COUNT(*) FROM usage_collector_outbox", [], |r| r.get(0))?;
                let mut stmt = conn.prepare(
                    "SELECT sequence,payload FROM usage_collector_outbox \
                     WHERE (?1 = 0 OR event_key NOT LIKE 't3_code:%') \
                     ORDER BY sequence LIMIT 200",
                )?;
                let rows = stmt
                    .query_map([skip_t3], |r| Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut stmt =
                    conn.prepare("SELECT event_key FROM usage_collector_supersessions ORDER BY event_key LIMIT 200")?;
                let superseded = stmt
                    .query_map([], |r| Ok(CounterSupersession { source_event_id: r.get(0)? }))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let tombstones: u64 =
                    conn.query_row("SELECT COUNT(*) FROM usage_collector_supersessions", [], |r| r.get(0))?;
                Ok((rows, pending + tombstones, superseded))
            })
            .await?;
        let mut batch = Batch {
            version: 1,
            observations: Vec::new(),
            pending,
            superseded: superseded.clone(),
            progress,
            quota: readings.clone(),
            live: live_snapshot.clone(),
        };
        let quota_count = batch.quota.len();
        let live_count = usize::from(batch.live.is_some());
        let sequences = fill_batch(&mut batch, records, MAX_BODY)?;
        let count = batch.observations.len();
        let superseded_count = superseded.len();
        let reply = match client.post(url.clone()).bearer_auth(&state.credential).json(&batch).send().await {
            Ok(reply) => reply,
            Err(_) => {
                record_failure(store, "destination unavailable").await?;
                bail!("collector destination unavailable; outbox retained")
            }
        };
        // Keep contact distinct from durable acknowledgement.
        store.call(|conn|{conn.execute("INSERT INTO usage_collector_local_meta(key,value) VALUES('last_contact_at_ms',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[chrono::Utc::now().timestamp_millis().to_string()])?;Ok(())}).await?;
        let status = reply.status();
        // What a refusal says: every server answers a field it doesn't know with
        // "invalid metadata batch".
        let (reply, refusal) = if status == reqwest::StatusCode::BAD_REQUEST {
            let said = bounded_body(reply, 8192).await.and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            (None, said.and_then(|v| v["error"].as_str().map(String::from)))
        } else {
            (Some(reply), None)
        };
        // Negotiate compatibility with older servers or isolate an individual rejected quota report:
        // strip plans, then `live`, then hold back `t3_code` observations so older sources still
        // sync, then split multi-account quota and try a legacy single-account default reading
        // before dropping.
        // A server that predates plans refuses the whole batch for that one field: drop it
        // first, before anything that server does take.
        if status == reqwest::StatusCode::BAD_REQUEST
            && refusal.as_deref() == Some("invalid metadata batch")
            && batch.quota.iter().any(|r| r.plan.is_some())
        {
            tracing::warn!(
                "the server refused the Antigravity plan (is it older than this collector?); sending the readings without it"
            );
            readings.iter_mut().for_each(|r| r.plan = None);
            continue;
        }
        if status == reqwest::StatusCode::BAD_REQUEST && live_count > 0 {
            tracing::warn!(
                "the server refused the T3 Code live snapshot (is it older than this collector?); sending usage without it"
            );
            live_snapshot = None;
            continue;
        }
        if status == reqwest::StatusCode::BAD_REQUEST
            && !skip_t3_observations
            && batch.observations.iter().any(|o| o.source == "t3_code")
        {
            tracing::warn!(
                "the server refused t3_code usage observations (is it older than this collector?); sending other sources and retaining t3_code rows in the outbox"
            );
            skip_t3_observations = true;
            continue;
        }
        if status == reqwest::StatusCode::BAD_REQUEST && quota_count > 0 {
            if readings.len() > 1 {
                deferred_quota.extend(readings.drain(1..));
                continue;
            }
            let single = &mut readings[0];
            let is_default = t3::canonical_watch_key(single.account_key.as_deref()) == "antigravity";
            if downgraded_quota.is_none()
                && is_default
                && (single.account_key.is_some() || single.account_label.is_some())
            {
                downgraded_quota = Some((single.storage_key(), single.read_at_ms));
                single.account_key = None;
                single.account_label = None;
                continue;
            }
            tracing::warn!(
                account = single.account_key.as_deref().unwrap_or("antigravity"),
                "the server refused an Antigravity quota reading (is it older than this collector?); skipping it"
            );
            let legacy_refused = downgraded_quota.is_some()
                || (is_default && single.account_key.is_none() && single.account_label.is_none());
            downgraded_quota = None;
            readings.clear();
            if legacy_refused {
                deferred_quota.clear();
            } else if let Some(next) = deferred_quota.pop_front() {
                readings.push(next);
            }
            if acknowledged_any && readings.is_empty() && count == 0 && superseded_count == 0 {
                break;
            }
            continue;
        }
        let Some(reply) = reply.filter(|_| status.is_success()) else {
            record_failure(store, "destination rejected batch").await?;
            bail!("collector destination rejected batch; outbox retained")
        };
        let mut stream = reply.bytes_stream();
        let mut body = Vec::new();
        use futures::StreamExt;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| anyhow!("invalid acknowledgement"))?;
            if body.len() + chunk.len() > 8192 {
                bail!("acknowledgement exceeds limit")
            };
            body.extend_from_slice(&chunk);
        }
        let reply: Value = serde_json::from_slice(&body).map_err(|_| anyhow!("invalid acknowledgement"))?;
        if reply.get("version").and_then(Value::as_u64) != Some(1)
            || reply.get("durable").and_then(Value::as_bool) != Some(true)
            || reply.get("acknowledged").and_then(Value::as_u64) != Some(count as u64)
            || (superseded_count > 0
                && reply.get("acknowledged_superseded").and_then(Value::as_u64) != Some(superseded_count as u64))
            || (quota_count > 0 && reply.get("acknowledged_quota").and_then(Value::as_u64) != Some(quota_count as u64))
            || (live_count > 0 && reply.get("acknowledged_live").and_then(Value::as_u64) != Some(live_count as u64))
        {
            bail!("batch was not durably acknowledged; outbox retained")
        }
        let server_id = reply
            .get("collector_id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing server identity"))?
            .to_string();
        id_ok(&server_id)?;
        store.call(move|conn|{
            conn.execute_batch("SAVEPOINT collector_ack")?;
            let result=(||->Result<()>{for (sequence,payload) in sequences {conn.execute("DELETE FROM usage_collector_outbox WHERE sequence=?1 AND payload=?2",params![sequence,payload])?;}
                for item in superseded{conn.execute("DELETE FROM usage_collector_supersessions WHERE event_key=?1",[item.source_event_id])?;}
                for (key,value) in [("last_sync_at_ms",chrono::Utc::now().timestamp_millis().to_string()),("server_id",server_id)] {
                    conn.execute("INSERT INTO usage_collector_local_meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![key,value])?;
                }conn.execute("DELETE FROM usage_collector_local_meta WHERE key='last_error'",[])?;Ok(())})();
            match result{Ok(())=>{conn.execute_batch("RELEASE collector_ack")?;Ok(())},Err(e)=>{conn.execute_batch("ROLLBACK TO collector_ack; RELEASE collector_ack")?;Err(e)}}
        }).await?;
        acknowledged_any = true;
        sent += count as u64;
        // Delivered: unless a newer reading arrived meanwhile, remove each acknowledged report.
        let downgraded = downgraded_quota.take();
        if let Some(slot) = quota
            && !readings.is_empty()
        {
            let delivered = std::mem::take(&mut readings);
            let mut latest = slot.lock();
            if let Some((orig_key, orig_read_at)) = downgraded {
                latest.retain(|item| !(item.storage_key() == orig_key && item.read_at_ms == orig_read_at));
            } else {
                // By account and read time: a copy sent without its plan is still that reading.
                latest.retain(|item| {
                    !delivered.iter().any(|d| d.storage_key() == item.storage_key() && d.read_at_ms == item.read_at_ms)
                });
            }
        }
        if let Some(next) = deferred_quota.pop_front() {
            readings.push(next);
        }
        if let (Some(slot), Some(delivered)) = (live, live_snapshot.take()) {
            let mut latest = slot.lock();
            if let Some(current) = latest.as_mut() {
                let sent_ids: std::collections::HashSet<&str> =
                    delivered.turns.iter().map(|t| t.turn_id.as_str()).collect();
                current.turns.retain(|t| !sent_ids.contains(t.turn_id.as_str()));
                if current.reported_at_ms <= delivered.reported_at_ms && current.turns.is_empty() {
                    *latest = None;
                }
            }
        }
        if (pending <= (count + superseded_count) as u64 || (count == 0 && superseded_count == 0))
            && readings.is_empty()
        {
            break;
        }
    }
    Ok(json!({"sent":sent,"status":local_status(store,state).await?}))
}
/// A reply's body, when it is at most `limit` bytes.
async fn bounded_body(reply: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    use futures::StreamExt;
    let mut stream = reply.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if body.len() + chunk.len() > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

/// The newest quota readings (one per account key) not yet delivered.
type QuotaSlot = std::sync::Arc<parking_lot::Mutex<Vec<QuotaReport>>>;
/// The newest T3 Code live snapshot (plus any undelivered turns) not yet acknowledged.
type LiveSlot = std::sync::Arc<parking_lot::Mutex<Option<LiveReport>>>;

fn merge_quota_slot(slot: &QuotaSlot, incoming: Vec<QuotaReport>) {
    let mut guard = slot.lock();
    for report in incoming {
        if !report.valid() {
            continue;
        }
        let key = report.storage_key();
        if let Some(pos) = guard.iter().position(|r| r.storage_key() == key) {
            guard[pos] = report;
        } else {
            guard.push(report);
        }
    }
    if guard.len() > MAX_QUOTA_REPORTS {
        guard.truncate(MAX_QUOTA_REPORTS);
    }
}

fn merge_live_slot(slot: &LiveSlot, incoming: LiveReport) {
    let mut guard = slot.lock();
    if let Some(prev) = guard.take() {
        let mut turns = prev.turns;
        let existing: std::collections::HashSet<String> = turns.iter().map(|t| t.turn_id.clone()).collect();
        for t in incoming.turns {
            if !existing.contains(&t.turn_id) {
                turns.push(t);
            }
        }
        if turns.len() > t3::MAX_LIVE_TURNS {
            let drop_n = turns.len() - t3::MAX_LIVE_TURNS;
            turns.drain(..drop_n);
        }
        *guard = Some(LiveReport { turns, ..incoming });
    } else {
        *guard = Some(incoming);
    }
}

/// A spawned task that ends with whatever owns it.
struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How long one `agy usage --json` read may take.
const AGY_TIMEOUT: Duration = Duration::from_secs(45);
const AGY_STDOUT_MAX: usize = 256 * 1024;
const AGY_STDERR_MAX: usize = 16 * 1024;

/// Google's own Antigravity CLI, run via `agy acp` `/usage` (1.5.31+) against T3 Code's
/// `antigravity-acp` profiles, or `agy usage --json` (1.5.22+) for standalone homes and
/// legacy `usage-home` folders. Neither sends a prompt to a model, and the collector never
/// reads, copies, or holds any Google sign-in token.
pub struct Agy {
    program: PathBuf,
    home: Option<PathBuf>,
    /// Optional T3 Code userdata directory for multi-account Antigravity discovery.
    t3_dir: Option<PathBuf>,
    /// An empty folder of the collector's own to run in, so the CLI never sees a project.
    work: PathBuf,
    /// Private folder for ephemeral per-run `agy acp --log-file` logs (deleted right after).
    log_dir: PathBuf,
    every: Duration,
    timeout: Duration,
}

impl Agy {
    fn new(state_dir: &Path, args: QuotaArgs, t3_dir: Option<PathBuf>) -> Result<Self> {
        if args.quota_every < 60 {
            bail!("--quota-every must be 60 seconds or more")
        }
        if args.agy.as_os_str().is_empty() {
            bail!("--agy must name the agy program")
        }
        if let Some(home) = &args.agy_home {
            t3::validate_no_symlink_dir(home)?;
        }
        let work = state_dir.join("agy");
        secure_dir(&work)?;
        let log_dir = state_dir.join("agy-logs");
        secure_dir(&log_dir)?;
        Ok(Self {
            program: args.agy,
            home: args.agy_home,
            t3_dir,
            work,
            log_dir,
            every: Duration::from_secs(args.quota_every),
            timeout: AGY_TIMEOUT,
        })
    }

    /// `agy` in the collector's own empty folder, with automatic updates off, and `HOME`
    /// set to `effective_home` when given.
    fn command(&self, effective_home: Option<&Path>) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.current_dir(&self.work)
            // A background read must not update the person's CLI behind their back.
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .kill_on_drop(true);
        if let Some(home) = effective_home {
            cmd.env("HOME", home);
            #[cfg(windows)]
            cmd.env("USERPROFILE", home);
        }
        cmd
    }

    /// `agy acp` pointed at a T3 Code instance's own profile (`--gemini-dir` +
    /// `--app-data-dir antigravity-acp`), using the same sign-in T3 Code uses without the
    /// collector ever reading or copying token files.
    fn acp_profile_command(&self, profile_dir: &Path, log_file: &Path) -> tokio::process::Command {
        let mut cmd = self.command(None);
        cmd.arg("acp")
            .arg("--gemini-dir")
            .arg(profile_dir)
            .args(["--app-data-dir", "antigravity-acp", "--log-file"])
            .arg(log_file)
            .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
            .env("GEMINI_HOME", profile_dir)
            .env("TZ", "UTC");
        if std::env::var_os("SSH_CONNECTION").is_none() {
            cmd.env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0");
        }
        cmd
    }

    /// The plan Google's own `agy acp` names when a session opens
    /// (`_meta.antigravity.tier`), against `home_override` (or `self.home`). Opening a
    /// session sends no prompt and spends no quota, but agy saves it as an empty
    /// conversation, which is deleted again right after (see [`Agy::forget_session`]).
    /// `Ok(None)`: agy doesn't say it names plans, or opened a session without one;
    /// `Err`: no answer.
    async fn plan_for(&self, home_override: Option<&Path>) -> std::result::Result<Option<QuotaPlan>, ()> {
        let effective_home = home_override.or(self.home.as_deref());
        let cwd = std::path::absolute(&self.work).ok().and_then(|cwd| cwd.to_str().map(String::from)).ok_or(())?;
        let mut cmd = self.command(effective_home);
        cmd.arg("acp")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().map_err(|_| ())?;
        let (Some(mut input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill().await;
            return Err(());
        };
        let mut output = tokio::io::BufReader::new(output);
        let asked = std::sync::atomic::AtomicBool::new(false);
        let session = {
            // None: no answer; Some(None): agy doesn't name plans; Some(Some(_)): a session.
            let exchange = async {
                let hello = json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                    "clientInfo": {"name": "fusebox-collector", "version": env!("CARGO_PKG_VERSION")},
                });
                acp_send(&mut input, 1, "initialize", hello).await?;
                let hello = acp_wait(&mut output, 1).await?;
                // An agy that doesn't say it names the plan gets no session to open for nothing.
                if hello["agentCapabilities"]["_meta"]["antigravity"]["tier"] != true {
                    return Some(None);
                }
                asked.store(true, std::sync::atomic::Ordering::Relaxed);
                acp_send(&mut input, 2, "session/new", json!({"cwd": cwd, "mcpServers": []})).await?;
                acp_wait(&mut output, 2).await.map(Some)
            };
            tokio::pin!(exchange);
            match tokio::time::timeout(self.timeout, &mut exchange).await {
                Ok(answer) => answer,
                // A session may have opened just as time ran out: the same read goes on a
                // little longer, so its answer (and the session to delete) isn't lost.
                Err(_) if asked.load(std::sync::atomic::Ordering::Relaxed) => {
                    tokio::time::timeout(Duration::from_secs(5), &mut exchange).await.ok().flatten()
                }
                Err(_) => None,
            }
        };
        // `agy acp` ends when its input does.
        drop(input);
        let session = match session {
            Some(Some(session)) => Some(session),
            Some(None) => {
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                return Ok(None);
            }
            None => None,
        };
        // It must be gone before its session is deleted.
        if tokio::time::timeout(Duration::from_secs(5), child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
        let session = session.ok_or(())?;
        if let Some(id) = session["sessionId"].as_str().and_then(|id| Uuid::parse_str(id).ok()) {
            self.forget_session(effective_home, id).await;
        }
        Ok(acp_plan(&session))
    }

    /// Deletes the empty conversation a plan read leaves behind, with agy's own
    /// `conversations clean`. Like that command, it leaves the session's empty folders
    /// under `brain/` alone: the collector deletes nothing in agy's home itself.
    async fn forget_session(&self, effective_home: Option<&Path>, id: Uuid) {
        let id = id.hyphenated().to_string();
        let mut cmd = self.command(effective_home);
        cmd.args(["conversations", "clean", "--yes", &id])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let cleaned = match cmd.spawn() {
            Ok(mut child) => match tokio::time::timeout(self.timeout, child.wait()).await {
                Ok(Ok(status)) => status.success(),
                _ => {
                    let _ = child.kill().await;
                    false
                }
            },
            Err(_) => false,
        };
        if !cleaned {
            tracing::warn!(session = %id, "agy did not delete the empty conversation a plan read opened");
        }
    }

    /// Reads quota, plan, and authenticated email from `agy acp`'s built-in `/usage`
    /// command (Antigravity CLI 1.5.31+) against a T3 Code profile directory. Reuses
    /// `saved_session` via `session/resume` when possible, and refuses to send `/usage`
    /// unless the server advertises it in `available_commands_update`.
    /// Also returns the active session UUID (when one was opened or resumed) so callers can
    /// persist and reuse it instead of accumulating empty conversations.
    async fn acp_usage_for(&self, profile_dir: &Path, saved_session: Option<&str>) -> (AcpUsage, Option<String>) {
        let Some(cwd) = std::path::absolute(&self.work).ok().and_then(|cwd| cwd.to_str().map(String::from)) else {
            return (AcpUsage::Unavailable, None);
        };
        let Ok(log_dir) = std::path::absolute(&self.log_dir) else {
            return (AcpUsage::Unavailable, None);
        };
        let log_path = log_dir.join(format!("acp-{}.log", Uuid::new_v4()));
        let _log_guard = RemoveFileOnDrop(log_path.clone());
        let mut cmd = self.acp_profile_command(profile_dir, &log_path);
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let Ok(mut child) = cmd.spawn() else { return (AcpUsage::Unavailable, None) };
        let (Some(mut input), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill().await;
            return (AcpUsage::Unavailable, None);
        };
        let stderr_task = child.stderr.take().map(|mut stderr| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                read_bounded(Some(&mut stderr), &mut buf, AGY_STDERR_MAX).await;
                buf
            })
        });
        let mut output = tokio::io::BufReader::new(stdout);
        let mut active_session: Option<String> = None;
        let mut init_closed = false;
        let saved_valid = saved_session.filter(|s| Uuid::parse_str(s).is_ok());
        let cmd_wait = self.timeout.min(ACP_COMMANDS_WAIT);
        let close_wait = self.timeout.min(ACP_CLOSE_WAIT);
        let exchange = async {
            let mut state = AcpState::default();
            let hello = acp_client_hello();
            if acp_send(&mut input, 1, "initialize", hello).await.is_none() {
                init_closed = true;
                return AcpUsage::Unavailable;
            }
            let init = match acp_wait_reply(&mut output, 1, &mut state).await {
                AcpReply::Ok(res) => res,
                AcpReply::RpcErr(err) if is_auth_required(&err) => return AcpUsage::SignedOut,
                AcpReply::RpcErr(_) => return AcpUsage::Unavailable,
                AcpReply::Closed => {
                    init_closed = true;
                    return AcpUsage::Unavailable;
                }
            };
            let can_resume = init["agentCapabilities"]["sessionCapabilities"]["resume"].is_object()
                || init["agentCapabilities"]["session_capabilities"]["resume"].is_object();
            let mut session = None;
            if can_resume && let Some(sid) = saved_valid {
                state = AcpState { session_id: Some(sid.to_string()), ..AcpState::default() };
                if acp_send(&mut input, 2, "session/resume", json!({"sessionId": sid, "cwd": cwd, "mcpServers": []}))
                    .await
                    .is_some()
                {
                    match acp_wait_reply(&mut output, 2, &mut state).await {
                        AcpReply::Ok(res) => session = Some(res),
                        AcpReply::RpcErr(err) if is_auth_required(&err) => return AcpUsage::SignedOut,
                        AcpReply::RpcErr(_) => state = AcpState::default(),
                        AcpReply::Closed => return AcpUsage::Unavailable,
                    }
                }
            }
            let session = match session {
                Some(res) => res,
                None => {
                    if acp_send(&mut input, 3, "session/new", json!({"cwd": cwd, "mcpServers": []})).await.is_none() {
                        return AcpUsage::Unavailable;
                    }
                    match acp_wait_reply(&mut output, 3, &mut state).await {
                        AcpReply::Ok(res) => res,
                        AcpReply::RpcErr(err) if is_auth_required(&err) => return AcpUsage::SignedOut,
                        AcpReply::RpcErr(_) | AcpReply::Closed => return AcpUsage::Unavailable,
                    }
                }
            };
            let Some(sid) = session["sessionId"].as_str().and_then(|id| Uuid::parse_str(id).ok()) else {
                return AcpUsage::Unavailable;
            };
            let sid = sid.hyphenated().to_string();
            state.session_id = Some(sid.clone());
            active_session = Some(sid.clone());
            let plan = acp_plan(&session);
            if !acp_wait_for_usage_cmd(&mut output, &mut state, cmd_wait).await {
                acp_close_session(&mut input, &mut output, &sid, &mut state, close_wait).await;
                return AcpUsage::Unsupported;
            }
            state.collect_text = true;
            let prompt = json!({"sessionId": sid, "prompt": [{"type": "text", "text": "/usage"}]});
            if acp_send(&mut input, 4, "session/prompt", prompt).await.is_none() {
                return AcpUsage::Unavailable;
            }
            let prompt_reply = acp_wait_reply(&mut output, 4, &mut state).await;
            state.collect_text = false;
            acp_close_session(&mut input, &mut output, &sid, &mut state, close_wait).await;
            match prompt_reply {
                AcpReply::Ok(_) => {}
                AcpReply::RpcErr(err) if is_auth_required(&err) => return AcpUsage::SignedOut,
                AcpReply::RpcErr(_) | AcpReply::Closed => return AcpUsage::Unavailable,
            }
            let groups = parse_acp_usage(&state.text);
            if groups.is_empty() {
                let lower = state.text.to_ascii_lowercase();
                if lower.contains("please sign in")
                    || lower.contains("authentication required")
                    || lower.contains("not logged in")
                {
                    return AcpUsage::SignedOut;
                }
                return AcpUsage::Unavailable;
            }
            AcpUsage::Ok { groups, plan, email: None }
        };
        let mut outcome = tokio::time::timeout(self.timeout, exchange).await.unwrap_or(AcpUsage::Unavailable);
        drop(input);
        if tokio::time::timeout(Duration::from_secs(5), child.wait()).await.is_err() {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
        }
        let err_bytes = match stderr_task {
            Some(handle) => {
                let abort = handle.abort_handle();
                match tokio::time::timeout(Duration::from_secs(1), handle).await {
                    Ok(Ok(buf)) => buf,
                    _ => {
                        abort.abort();
                        Vec::new()
                    }
                }
            }
            None => Vec::new(),
        };
        if init_closed && matches!(outcome, AcpUsage::Unavailable) {
            let err_lower = String::from_utf8_lossy(&err_bytes).to_ascii_lowercase();
            if err_lower.contains("flag provided but not defined")
                || err_lower.contains("unknown flag")
                || err_lower.contains("unexpected argument")
            {
                outcome = AcpUsage::Unsupported;
            }
        }
        if let AcpUsage::Ok { email, .. } = &mut outcome {
            *email = t3::read_agy_email_file(&log_path);
        }
        (outcome, active_session)
    }

    /// The `data` (and optional authenticated Google email from `cli.log`) of one
    /// `agy usage --json` call against `home_override` (or `self.home`), or how it failed.
    async fn usage_for(
        &self,
        home_override: Option<&Path>,
    ) -> std::result::Result<(Value, Option<String>), QuotaState> {
        let effective_home = home_override.or(self.home.as_deref());
        let mut cmd = self.command(effective_home);
        cmd.args(["usage", "--json"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let Ok(mut child) = cmd.spawn() else { return Err(QuotaState::Unavailable) };
        let (mut stdout, mut stderr) = (child.stdout.take(), child.stderr.take());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let finished = tokio::time::timeout(self.timeout, async {
            tokio::join!(
                read_bounded(stdout.as_mut(), &mut out, AGY_STDOUT_MAX),
                read_bounded(stderr.as_mut(), &mut err, AGY_STDERR_MAX)
            );
            child.wait().await
        })
        .await;
        if finished.is_err() {
            let _ = child.kill().await;
        }
        let value: Option<Value> = serde_json::from_slice(&out).ok();
        if let Some(value) = &value
            && value["status"] == "SUCCESS"
            && value["command"]["data"].is_object()
        {
            let email = agy_home(effective_home).as_deref().and_then(t3::read_agy_email);
            return Ok((value["command"]["data"].clone(), email));
        }
        let stderr_text = String::from_utf8_lossy(&err);
        let stderr_lower = stderr_text.to_ascii_lowercase();
        // Without a sign-in, `agy usage` exits 1 with "Error: Please sign in to view account usage."
        let asks_sign_in = stderr_lower.contains("please sign in")
            || stderr_lower.contains("authentication required")
            || value
                .as_ref()
                .and_then(|v| v["error"].as_str())
                .is_some_and(|e| e.to_ascii_lowercase().contains("authentication"));
        if asks_sign_in {
            return Err(QuotaState::SignedOut);
        }
        if stderr_text.contains(r#"unexpected argument "usage""#) {
            tracing::warn!("agy does not support 'agy usage'; update Antigravity CLI to 1.5.22 or newer");
        }
        Err(QuotaState::Unavailable)
    }
}

/// Reads to the end, keeping at most `limit` bytes (the rest is drained, so the child
/// never blocks on a full pipe).
async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(reader: Option<&mut R>, into: &mut Vec<u8>, limit: usize) {
    use tokio::io::AsyncReadExt;
    let Some(reader) = reader else { return };
    let mut chunk = [0_u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let room = limit.saturating_sub(into.len()).min(n);
                into.extend_from_slice(&chunk[..room]);
            }
        }
    }
}

/// The home `agy` runs with: the given one, else this process's own.
fn agy_home(effective_home: Option<&Path>) -> Option<PathBuf> {
    effective_home.map(PathBuf::from).or_else(|| {
        #[cfg(windows)]
        {
            std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)
        }
        #[cfg(not(windows))]
        {
            std::env::var_os("HOME").map(PathBuf::from)
        }
    })
}

/// How much `agy acp` may print while answering one request.
const ACP_OUTPUT_MAX: usize = 1024 * 1024;
/// How long to wait for `available_commands_update` after opening or resuming an ACP session.
const ACP_COMMANDS_WAIT: Duration = Duration::from_secs(5);
/// Grace period after an `available_commands_update` without `usage` in case a second arrives.
const ACP_COMMANDS_SETTLE: Duration = Duration::from_millis(500);
/// Best-effort wait for `session/close` to acknowledge.
const ACP_CLOSE_WAIT: Duration = Duration::from_secs(2);

struct RemoveFileOnDrop(PathBuf);
impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

enum AcpUsage {
    Ok {
        groups: Vec<QuotaGroup>,
        plan: Option<QuotaPlan>,
        email: Option<String>,
    },
    SignedOut,
    /// `agy acp` did not advertise `/usage` or rejected the ACP invocation (e.g. older CLI).
    Unsupported,
    Unavailable,
}

struct AcpRpcError {
    code: i64,
    message: String,
}

enum AcpReply {
    Ok(Value),
    RpcErr(AcpRpcError),
    Closed,
}

#[derive(Default)]
struct AcpState {
    session_id: Option<String>,
    has_usage_cmd: bool,
    saw_commands: bool,
    collect_text: bool,
    text: String,
}

impl AcpState {
    fn handle_notification(&mut self, message: &Value) {
        if message["method"] != "session/update" {
            return;
        }
        let params = &message["params"];
        if let (Some(want), Some(got)) = (self.session_id.as_deref(), params["sessionId"].as_str())
            && got != want
        {
            return;
        }
        let update = &params["update"];
        match update["sessionUpdate"].as_str() {
            Some("available_commands_update") => {
                self.saw_commands = true;
                if update["availableCommands"].as_array().is_some_and(|cmds| {
                    cmds.iter().any(|c| c["name"].as_str().is_some_and(|n| n.trim_start_matches('/') == "usage"))
                }) {
                    self.has_usage_cmd = true;
                }
            }
            Some("agent_message_chunk") if self.collect_text => {
                if update["content"]["type"] == "text"
                    && let Some(chunk) = update["content"]["text"].as_str()
                {
                    let room = AGY_STDOUT_MAX.saturating_sub(self.text.len());
                    if room > 0 {
                        let mut end = room.min(chunk.len());
                        while !chunk.is_char_boundary(end) {
                            end -= 1;
                        }
                        self.text.push_str(&chunk[..end]);
                    }
                }
            }
            _ => {}
        }
    }
}

fn acp_client_hello() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
        "clientInfo": {"name": "fusebox-collector", "version": env!("CARGO_PKG_VERSION")},
    })
}

fn is_auth_required(err: &AcpRpcError) -> bool {
    let msg = err.message.to_ascii_lowercase();
    (err.code == -32000 && (msg.contains("auth") || msg.contains("sign in") || msg.contains("logged in")))
        || msg.contains("authentication required")
        || msg.contains("please sign in")
}

/// Sends one JSON-RPC request to `agy acp`.
async fn acp_send<W: tokio::io::AsyncWrite + Unpin>(input: &mut W, id: u64, method: &str, params: Value) -> Option<()> {
    use tokio::io::AsyncWriteExt;
    let mut line = serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).ok()?;
    line.push(b'\n');
    input.write_all(&line).await.ok()?;
    input.flush().await.ok()
}

/// Reads the next JSON line from `agy acp` within `budget` bytes, returning `None` on EOF,
/// read error, or budget exhaustion.
async fn acp_read_line<R: tokio::io::AsyncBufRead + Unpin>(output: &mut R, budget: &mut usize) -> Option<Vec<u8>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    if *budget == 0 {
        return None;
    }
    let mut buf = Vec::new();
    let n = (&mut *output).take(*budget as u64).read_until(b'\n', &mut buf).await.ok()?;
    if n == 0 || n >= *budget {
        return None;
    }
    *budget -= n;
    Some(buf)
}

/// Waits for `agy acp`'s answer to request `id`, feeding `session/update` notifications
/// into `state` along the way.
async fn acp_wait_reply<R: tokio::io::AsyncBufRead + Unpin>(output: &mut R, id: u64, state: &mut AcpState) -> AcpReply {
    let mut budget = ACP_OUTPUT_MAX;
    while let Some(buf) = acp_read_line(output, &mut budget).await {
        let Ok(message) = serde_json::from_slice::<Value>(&buf) else { continue };
        if message.get("method").is_some() {
            state.handle_notification(&message);
        } else if message["id"] == id {
            if let Some(result) = message.get("result").filter(|r| r.is_object()) {
                return AcpReply::Ok(result.clone());
            }
            if let Some(err) = message.get("error").filter(|e| e.is_object()) {
                return AcpReply::RpcErr(AcpRpcError {
                    code: err["code"].as_i64().unwrap_or(0),
                    message: err["message"].as_str().unwrap_or_default().to_string(),
                });
            }
            return AcpReply::Closed;
        }
    }
    AcpReply::Closed
}

/// Waits until `agy acp` advertises `/usage` in `available_commands_update`, returning
/// `false` if the wait expires without seeing it (so `/usage` is never sent to a model).
async fn acp_wait_for_usage_cmd<R: tokio::io::AsyncBufRead + Unpin>(
    output: &mut R,
    state: &mut AcpState,
    wait: Duration,
) -> bool {
    let mut budget = ACP_OUTPUT_MAX;
    let initial = tokio::time::Instant::now() + wait;
    let mut settled: Option<tokio::time::Instant> = None;
    loop {
        if state.has_usage_cmd {
            return true;
        }
        if state.saw_commands && settled.is_none() {
            settled = Some(initial.min(tokio::time::Instant::now() + ACP_COMMANDS_SETTLE));
        }
        let deadline = settled.unwrap_or(initial);
        let Ok(Some(buf)) = tokio::time::timeout_at(deadline, acp_read_line(output, &mut budget)).await else {
            return state.has_usage_cmd;
        };
        if let Ok(message) = serde_json::from_slice::<Value>(&buf)
            && message.get("method").is_some()
        {
            state.handle_notification(&message);
        }
    }
}

async fn acp_close_session<W, R>(input: &mut W, output: &mut R, sid: &str, state: &mut AcpState, wait: Duration)
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncBufRead + Unpin,
{
    if acp_send(input, 5, "session/close", json!({"sessionId": sid})).await.is_some() {
        let _ = tokio::time::timeout(wait, acp_wait_reply(output, 5, state)).await;
    }
}

/// Waits for the `result` of `agy acp`'s answer to request `id`: `None` for an error
/// answer, the end of its output, or more than [`ACP_OUTPUT_MAX`] bytes. Notifications and
/// the agent's own requests in between are skipped.
async fn acp_wait<R: tokio::io::AsyncBufRead + Unpin>(output: &mut R, id: u64) -> Option<Value> {
    let mut state = AcpState::default();
    match acp_wait_reply(output, id, &mut state).await {
        AcpReply::Ok(result) => Some(result),
        AcpReply::RpcErr(_) | AcpReply::Closed => None,
    }
}

/// `_meta.antigravity.tier` of a `session/new` or `session/resume` answer, held to a
/// reading's text bounds.
fn acp_plan(session: &Value) -> Option<QuotaPlan> {
    let tier = &session["_meta"]["antigravity"]["tier"];
    Some(QuotaPlan { id: quota_clip(&tier["id"])?, name: quota_clip(&tier["name"]) })
}

fn quota_clip_str(text: &str) -> Option<String> {
    let text = text.trim();
    quota_text_ok(text).then(|| text.to_string())
}

fn quota_clip(value: &Value) -> Option<String> {
    quota_clip_str(value.as_str()?)
}

/// Parses `agy acp`'s `/usage` markdown response (`### Quota` section) into [`QuotaGroup`]s.
fn parse_acp_usage(text: &str) -> Vec<QuotaGroup> {
    parse_acp_usage_with_latest(text, chrono::Utc::now().timestamp_millis() + 400 * 86_400_000)
}

fn parse_acp_usage_with_latest(text: &str, latest: i64) -> Vec<QuotaGroup> {
    let mut in_quota = false;
    let mut groups: Vec<QuotaGroup> = Vec::new();
    let mut current: Option<QuotaGroup> = None;
    let flush = |groups: &mut Vec<QuotaGroup>, current: &mut Option<QuotaGroup>| {
        if let Some(group) = current.take()
            && !group.buckets.is_empty()
            && groups.len() < MAX_QUOTA_GROUPS
        {
            groups.push(group);
        }
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let heading = trimmed.trim_start_matches('#').trim();
            if heading.eq_ignore_ascii_case("quota") {
                in_quota = true;
            } else if in_quota {
                break;
            }
            continue;
        }
        if !in_quota || trimmed.is_empty() {
            continue;
        }
        if let Some(bold) = trimmed.strip_prefix("- **").or_else(|| trimmed.strip_prefix("* **"))
            && let Some(name) = bold.strip_suffix("**")
        {
            flush(&mut groups, &mut current);
            current = quota_clip_str(name).map(|name| QuotaGroup { name, buckets: Vec::new() });
            continue;
        }
        let Some(group) = current.as_mut() else { continue };
        if group.buckets.len() >= MAX_QUOTA_BUCKETS {
            continue;
        }
        if let Some(bucket) = parse_acp_bucket(trimmed, &group.name, &group.buckets, latest) {
            group.buckets.push(bucket);
        }
    }
    flush(&mut groups, &mut current);
    groups
}

fn parse_acp_bucket(trimmed: &str, group_name: &str, existing: &[QuotaBucket], latest: i64) -> Option<QuotaBucket> {
    let item = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* "))?;
    let (label, rest) = item.split_once(':')?;
    let (pct_str, after_pct) = rest.trim().split_once('%')?;
    let pct: f64 = pct_str.trim().parse().ok()?;
    if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
        return None;
    }
    let lower = label.trim().to_ascii_lowercase();
    let mut remaining = (pct / 100.0).clamp(0.0, 1.0);
    if has_word(&lower, "used") && !has_word(&lower, "remaining") && !has_word(&lower, "left") {
        remaining = (1.0 - remaining).clamp(0.0, 1.0);
    }
    let resets_at_ms = extract_acp_reset(after_pct).and_then(|s| parse_acp_reset_time(s, latest));
    let window = parse_acp_window(label)?;
    let id = derive_acp_bucket_id(group_name, label, &window, existing)?;
    Some(QuotaBucket { id, window, remaining, resets_at_ms })
}

fn extract_acp_reset(after_pct: &str) -> Option<&str> {
    let open = after_pct.find('(')?;
    let inside = &after_pct[open + 1..];
    let close = inside.find(')')?;
    let inside = inside[..close].trim();
    let lower = inside.to_ascii_lowercase();
    let rest = if lower.starts_with("resets at ") {
        &inside["resets at ".len()..]
    } else if lower.starts_with("resets ") {
        &inside["resets ".len()..]
    } else {
        return None;
    };
    let rest = rest.trim();
    (!rest.is_empty()).then_some(rest)
}

fn parse_acp_reset_time(raw: &str, latest: i64) -> Option<i64> {
    let s = raw.trim();
    let ms = chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis())
        .or_else(|| {
            let utc = s.strip_suffix(" UTC").or_else(|| s.strip_suffix(" GMT")).or_else(|| s.strip_suffix('Z'))?.trim();
            chrono::NaiveDateTime::parse_from_str(utc, "%Y-%m-%d %H:%M")
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(utc, "%Y-%m-%d %H:%M:%S"))
                .ok()
                .map(|dt| dt.and_utc().timestamp_millis())
        })
        .or_else(|| {
            ["%Y-%m-%d %H:%M %z", "%Y-%m-%d %H:%M %:z", "%Y-%m-%d %H:%M:%S %z", "%Y-%m-%d %H:%M:%S %:z"]
                .into_iter()
                .find_map(|fmt| chrono::DateTime::parse_from_str(s, fmt).ok())
                .map(|dt| dt.timestamp_millis())
        })?;
    (EARLIEST_MS..=latest).contains(&ms).then_some(ms)
}

fn has_word(lower: &str, word: &str) -> bool {
    lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| part == word)
}

fn parse_acp_window(label: &str) -> Option<String> {
    let lower = label.trim().to_ascii_lowercase();
    if lower.contains("weekly") || has_word(&lower, "week") {
        return Some("weekly".into());
    }
    if lower.contains("daily") || has_word(&lower, "day") {
        return Some("daily".into());
    }
    if lower.contains("monthly") || has_word(&lower, "month") {
        return Some("monthly".into());
    }
    if lower.contains("five hour") || lower.contains("five-hour") {
        return Some("5h".into());
    }
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let digits = &lower[start..i];
            let mut j = i;
            if j < bytes.len() && matches!(bytes[j], b' ' | b'-') {
                j += 1;
            }
            let rest = &lower[j..];
            let unit_len = if rest.starts_with("hours") {
                Some(5)
            } else if rest.starts_with("hour") {
                Some(4)
            } else if rest.starts_with('h') {
                Some(1)
            } else {
                None
            };
            if let Some(len) = unit_len
                && rest.as_bytes().get(len).is_none_or(|b| !b.is_ascii_alphanumeric())
                && let Ok(n) = digits.parse::<u32>()
                && n > 0
            {
                return Some(format!("{n}h"));
            }
        } else {
            i += 1;
        }
    }
    quota_clip_str(label)
}

fn slugify_ascii(text: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            out.push(b.to_ascii_lowercase() as char);
            dash = false;
        } else {
            dash = true;
        }
    }
    out
}

fn derive_acp_bucket_id(group_name: &str, label: &str, window: &str, existing: &[QuotaBucket]) -> Option<String> {
    let g = group_name.to_ascii_lowercase();
    let l = label.to_ascii_lowercase();
    let prefix = if g.contains("gemini") || l.contains("gemini") {
        if g.contains("argon") || l.contains("argon") {
            "gemini-argon".to_string()
        } else if g.contains("carbon") || l.contains("carbon") {
            "gemini-carbon".to_string()
        } else {
            "gemini".to_string()
        }
    } else if g.contains("claude") || g.contains("gpt") || has_word(&g, "3p") {
        "3p".to_string()
    } else {
        slugify_ascii(&g)
    };
    let win = slugify_ascii(window);
    let mut base = if prefix.is_empty() {
        win
    } else if win.is_empty() {
        prefix
    } else {
        format!("{prefix}-{win}")
    };
    base.truncate(MAX_QUOTA_TEXT);
    if !quota_text_ok(&base) {
        return None;
    }
    if !existing.iter().any(|b| b.id == base) {
        return Some(base);
    }
    for n in 2..=MAX_QUOTA_BUCKETS + 1 {
        let suffix = format!("-{n}");
        let mut candidate = base.clone();
        candidate.truncate(MAX_QUOTA_TEXT.saturating_sub(suffix.len()));
        candidate.push_str(&suffix);
        if quota_text_ok(&candidate) && !existing.iter().any(|b| b.id == candidate) {
            return Some(candidate);
        }
    }
    None
}

/// The CLI's `usage --json` groups: `{groups: [{name, buckets: [{id, window,
/// remaining_fraction, reset_time}]}]}`. A reset time at the epoch means the window is
/// untouched (no reset).
pub fn quota_groups(data: &Value) -> Vec<QuotaGroup> {
    let latest = chrono::Utc::now().timestamp_millis() + 400 * 86_400_000;
    data["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_QUOTA_GROUPS)
        .filter_map(|group| {
            let name = quota_clip(&group["name"])?;
            let buckets: Vec<QuotaBucket> = group["buckets"]
                .as_array()?
                .iter()
                .take(MAX_QUOTA_BUCKETS)
                .filter_map(|bucket| {
                    let remaining = bucket["remaining_fraction"].as_f64().filter(|r| r.is_finite())?;
                    Some(QuotaBucket {
                        id: quota_clip(&bucket["id"])?,
                        window: quota_clip(&bucket["window"]).or_else(|| quota_clip(&bucket["name"]))?,
                        remaining: remaining.clamp(0.0, 1.0),
                        resets_at_ms: bucket["reset_time"]
                            .as_str()
                            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                            .map(|t| t.timestamp_millis())
                            .filter(|at| (EARLIEST_MS..=latest).contains(at)),
                    })
                })
                .collect();
            (!buckets.is_empty()).then_some(QuotaGroup { name, buckets })
        })
        .collect()
}

/// One reading from `agy usage --json` against an optional `home_override`, and the
/// Google email agy's own log names for it.
async fn read_quota_for(
    agy: &Agy,
    home_override: Option<&Path>,
    account_key: Option<String>,
    fallback_label: Option<String>,
) -> (QuotaReport, Option<String>) {
    let read_at_ms = chrono::Utc::now().timestamp_millis();
    let fallback_label = fallback_label.and_then(|s| t3::clip_account_label(&s));
    let failed = |state, account_label: Option<String>| QuotaReport {
        source: QuotaSource::Antigravity,
        account_key: account_key.clone(),
        account_label: account_label.and_then(|s| t3::clip_account_label(&s)),
        state,
        read_at_ms,
        groups: vec![],
        credits: None,
        plan: None,
    };
    let (data, email) = match agy.usage_for(home_override).await {
        Ok(pair) => pair,
        Err(state) => return (failed(state, fallback_label), None),
    };
    let email = email.and_then(|s| t3::clip_account_label(&s));
    let account_label = email.clone().or(fallback_label);
    let groups = quota_groups(&data);
    if groups.is_empty() {
        return (failed(QuotaState::Unavailable, account_label), email);
    }
    let credits = data["remaining_credits"].as_f64().filter(|c| c.is_finite() && (0.0..=1e12).contains(c));
    let report = QuotaReport {
        source: QuotaSource::Antigravity,
        account_key,
        account_label,
        state: QuotaState::Ok,
        read_at_ms,
        groups,
        credits,
        plan: None,
    };
    (report, email)
}

/// One default reading from `agy usage --json`.
#[cfg(test)]
async fn read_quota(agy: &Agy) -> QuotaReport {
    read_quota_for(agy, None, None, None).await.0
}

/// One account's reading, with what reading its plan needs.
struct AccountRead {
    report: QuotaReport,
    /// The `HOME` agy ran with (`None`: `--agy-home`, else the collector's own).
    home: Option<PathBuf>,
    /// The Google email agy's own log names: whose plan it is.
    email: Option<String>,
    /// True when `report` came from `agy acp`, which already returns the live plan.
    plan_from_acp: bool,
}

/// How long a plan read stays good: plans rarely change, and each read opens (and deletes)
/// a session in agy.
const PLAN_EVERY_MS: i64 = 24 * 3_600_000;
/// The wait after a plan read that got no answer.
const PLAN_RETRY_MS: i64 = 3_600_000;
/// The least wait before reading again for another Google account in the same home.
const PLAN_NEW_ACCOUNT_MS: i64 = 600_000;
/// A plan not read again for this long (its account gone or signed out) leaves the book.
const PLAN_FORGET_MS: i64 = 3 * 24 * 3_600_000;
/// Where the [`PlanBook`] is kept in `usage_collector_local_meta`.
const PLAN_BOOK_KEY: &str = "antigravity_plans";
/// Where the [`SessionBook`] is kept in `usage_collector_local_meta`.
const ACP_SESSION_BOOK_KEY: &str = "antigravity_acp_sessions";

/// Reusable empty `agy acp` probe session UUID per account (by [`QuotaReport::storage_key`]),
/// kept in the collector's own database so periodic `/usage` reads resume one session instead
/// of creating a new empty conversation every few minutes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
struct SessionBook(std::collections::BTreeMap<String, String>);

/// The plan last read for each account (by [`QuotaReport::storage_key`]), kept in the
/// collector's own database so a restart or a `--once` run doesn't read it again.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
struct PlanBook(std::collections::BTreeMap<String, PlanEntry>);

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
struct PlanEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<QuotaPlan>,
    /// The Google email agy named when the plan was read; only a reading with the same one
    /// carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    /// The last time agy was asked.
    checked_at_ms: i64,
    /// Whether agy answered then (one it didn't is tried again sooner).
    answered: bool,
    /// The last time agy answered: a plan that old is no longer shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_at_ms: Option<i64>,
}

impl PlanEntry {
    fn due(&self, email: Option<&str>, now: i64) -> bool {
        let since = now - self.checked_at_ms;
        let wait = if self.email.as_deref() != email {
            PLAN_NEW_ACCOUNT_MS
        } else if self.answered {
            PLAN_EVERY_MS
        } else {
            PLAN_RETRY_MS
        };
        since < 0 || since >= wait
    }
}

impl PlanBook {
    /// Forgets accounts not asked about for [`PLAN_FORGET_MS`] (gone or signed out), then
    /// puts on each good reading the plan agy last named for its Google account, unless
    /// that answer is as old.
    fn attach(&mut self, reads: &mut [AccountRead], now: i64) {
        self.0.retain(|_, e| now - e.checked_at_ms < PLAN_FORGET_MS);
        for read in reads.iter_mut().filter(|r| r.report.state == QuotaState::Ok && !r.plan_from_acp) {
            read.report.plan = self
                .0
                .get(&read.report.storage_key())
                .filter(|e| read.email.is_some() && e.email == read.email)
                .filter(|e| e.read_at_ms.is_some_and(|at| now - at < PLAN_FORGET_MS))
                .and_then(|e| e.plan.clone());
        }
    }

    /// Reads the plan with `agy acp` for one signed-in account whose entry is due (a day
    /// after the last read, an hour after one agy didn't answer, 10 minutes after the home
    /// signed in to another Google account), the longest-waiting first. Run after the
    /// readings went out; the plan rides the next ones. One per round, so a slow agy never
    /// holds the next quota read up by more than one read.
    async fn refresh(&mut self, agy: &Agy, reads: &[AccountRead], now: i64) {
        let due = reads
            .iter()
            .filter(|r| r.report.state == QuotaState::Ok && !r.plan_from_acp && r.email.is_some())
            .filter(|r| self.0.get(&r.report.storage_key()).is_none_or(|e| e.due(r.email.as_deref(), now)))
            .min_by_key(|r| self.0.get(&r.report.storage_key()).map_or(i64::MIN, |e| e.checked_at_ms));
        let Some(read) = due else { return };
        let key = read.report.storage_key();
        let answer = agy.plan_for(read.home.as_deref()).await;
        // Only an answer for the account the quota came from counts: when agy's log names
        // another one after the read, the home signed in to it meanwhile.
        let home = agy_home(read.home.as_deref().or(agy.home.as_deref()));
        let email = home.as_deref().and_then(t3::read_agy_email).and_then(|s| t3::clip_account_label(&s));
        let answer = answer.ok().filter(|_| email == read.email);
        let kept = self.0.get(&key).filter(|e| e.email == read.email);
        let entry = PlanEntry {
            answered: answer.is_some(),
            plan: answer.clone().unwrap_or_else(|| kept.and_then(|e| e.plan.clone())),
            read_at_ms: if answer.is_some() { Some(now) } else { kept.and_then(|e| e.read_at_ms) },
            email: read.email.clone(),
            checked_at_ms: now,
        };
        self.0.insert(key, entry);
    }
}

async fn load_meta_json<T: serde::de::DeserializeOwned + Default>(store: &Store, key: &'static str) -> T {
    let saved = store
        .call(move |conn| {
            Ok(conn
                .query_row("SELECT value FROM usage_collector_local_meta WHERE key=?1", [key], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?)
        })
        .await;
    saved.ok().flatten().and_then(|saved| serde_json::from_str(&saved).ok()).unwrap_or_default()
}

async fn save_meta_json<T: Serialize>(store: &Store, key: &'static str, value: &T) -> Result<()> {
    let value = serde_json::to_string(value)?;
    store
        .call(move |conn| {
            conn.execute(
                "INSERT INTO usage_collector_local_meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, value],
            )?;
            Ok(())
        })
        .await
}

async fn load_plans(store: &Store) -> PlanBook {
    load_meta_json(store, PLAN_BOOK_KEY).await
}

async fn save_plans(store: &Store, book: &PlanBook) -> Result<()> {
    save_meta_json(store, PLAN_BOOK_KEY, book).await
}

async fn load_sessions(store: &Store) -> SessionBook {
    load_meta_json(store, ACP_SESSION_BOOK_KEY).await
}

async fn save_sessions(store: &Store, sessions: &SessionBook) -> Result<()> {
    save_meta_json(store, ACP_SESSION_BOOK_KEY, sessions).await
}

/// Reads quota for every discovered T3 Code Antigravity instance (when `--t3-dir` is set),
/// or the single default `agy` home otherwise.
async fn read_all_quotas(agy: &Agy, sessions: &mut SessionBook) -> Vec<AccountRead> {
    let unread = |account_key: String, display_name: Option<String>, state| AccountRead {
        report: QuotaReport {
            source: QuotaSource::Antigravity,
            account_key: Some(account_key),
            account_label: display_name.and_then(|s| t3::clip_account_label(&s)),
            state,
            read_at_ms: chrono::Utc::now().timestamp_millis(),
            groups: vec![],
            credits: None,
            plan: None,
        },
        home: None,
        email: None,
        plan_from_acp: false,
    };
    if let Some(t3_dir) = &agy.t3_dir {
        let instances = t3::discover_antigravity_instances(t3_dir);
        if !instances.is_empty() {
            let active_keys: std::collections::HashSet<String> = instances
                .iter()
                .map(|inst| quota_storage_key(QuotaSource::Antigravity, Some(&inst.instance_id)))
                .collect();
            sessions.0.retain(|k, v| active_keys.contains(k) && Uuid::parse_str(v).is_ok());
            let mut out = Vec::with_capacity(instances.len());
            for inst in instances {
                let mut acp_unsupported = false;
                match t3::check_no_symlink_dir(&inst.acp_dir) {
                    t3::DirCheck::Ok => {
                        let key = quota_storage_key(QuotaSource::Antigravity, Some(&inst.instance_id));
                        let saved = sessions.0.get(&key).cloned();
                        let (outcome, next_session) = agy.acp_usage_for(&inst.profile_dir, saved.as_deref()).await;
                        if let Some(sid) = next_session {
                            sessions.0.insert(key, sid);
                        }
                        match outcome {
                            AcpUsage::Ok { groups, plan, email } => {
                                let email = email.and_then(|s| t3::clip_account_label(&s));
                                let account_label = email
                                    .clone()
                                    .or_else(|| inst.display_name.and_then(|s| t3::clip_account_label(&s)));
                                out.push(AccountRead {
                                    report: QuotaReport {
                                        source: QuotaSource::Antigravity,
                                        account_key: Some(inst.instance_id),
                                        account_label,
                                        state: QuotaState::Ok,
                                        read_at_ms: chrono::Utc::now().timestamp_millis(),
                                        groups,
                                        credits: None,
                                        plan,
                                    },
                                    home: None,
                                    email,
                                    plan_from_acp: true,
                                });
                                continue;
                            }
                            AcpUsage::SignedOut => {
                                out.push(unread(inst.instance_id, inst.display_name, QuotaState::SignedOut));
                                continue;
                            }
                            AcpUsage::Unavailable => {
                                out.push(unread(inst.instance_id, inst.display_name, QuotaState::Unavailable));
                                continue;
                            }
                            AcpUsage::Unsupported => {
                                tracing::warn!(
                                    account = %inst.instance_id,
                                    "agy acp does not advertise /usage; update Antigravity CLI to 1.5.31 or newer"
                                );
                                acp_unsupported = true;
                            }
                        }
                    }
                    t3::DirCheck::Invalid => {
                        // Symlink / reparse point / non-directory anywhere in chain: refuse to launch `agy`.
                        out.push(unread(inst.instance_id, inst.display_name, QuotaState::Unavailable));
                        continue;
                    }
                    t3::DirCheck::Missing => {}
                }
                let home = match t3::check_no_symlink_dir(&inst.usage_home) {
                    t3::DirCheck::Ok => Some(inst.usage_home.as_path()),
                    t3::DirCheck::Invalid => {
                        // Symlink / reparse point / non-directory anywhere in chain: refuse to launch `agy`.
                        out.push(unread(inst.instance_id, inst.display_name, QuotaState::Unavailable));
                        continue;
                    }
                    t3::DirCheck::Missing if inst.instance_id == "antigravity" => agy.home.as_deref(),
                    t3::DirCheck::Missing => {
                        let state = if acp_unsupported { QuotaState::Unavailable } else { QuotaState::SignedOut };
                        out.push(unread(inst.instance_id, inst.display_name, state));
                        continue;
                    }
                };
                let (mut report, email) = read_quota_for(agy, home, Some(inst.instance_id), inst.display_name).await;
                if acp_unsupported && report.state == QuotaState::SignedOut {
                    report.state = QuotaState::Unavailable;
                }
                out.push(AccountRead { report, home: home.map(PathBuf::from), email, plan_from_acp: false });
            }
            return out;
        }
    }
    let (report, email) = read_quota_for(agy, None, None, None).await;
    vec![AccountRead { report, home: None, email, plan_from_acp: false }]
}

/// The last read's outcome, for `collector status`.
async fn record_quotas(store: &Store, reports: &[QuotaReport]) -> Result<()> {
    let Some(first) = reports.first() else { return Ok(()) };
    let state = if reports.iter().any(|r| r.state == QuotaState::Ok) {
        "ok".to_string()
    } else {
        serde_json::to_value(first.state)?.as_str().unwrap_or("unavailable").to_string()
    };
    let read_at = reports.iter().map(|r| r.read_at_ms).max().unwrap_or(first.read_at_ms).to_string();
    let count = reports.len().to_string();
    store
        .call(move |conn| {
            for (key, value) in [("quota_state", state), ("quota_read_at_ms", read_at), ("quota_accounts", count)] {
                conn.execute("INSERT INTO usage_collector_local_meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key, value])?;
            }
            Ok(())
        })
        .await
}

#[cfg(test)]
async fn record_quota(store: &Store, report: &QuotaReport) -> Result<()> {
    record_quotas(store, std::slice::from_ref(report)).await
}

/// What a `--once` run still has to do once its readings went out: read the plans that
/// are due (they ride the next run's readings).
struct OncePlans {
    agy: Agy,
    reads: Vec<AccountRead>,
    book: PlanBook,
    before: PlanBook,
}

impl OncePlans {
    async fn read(mut self, store: &Store) {
        self.book.refresh(&self.agy, &self.reads, chrono::Utc::now().timestamp_millis()).await;
        if self.book != self.before
            && let Err(e) = save_plans(store, &self.book).await
        {
            // The run's own outcome is the sync's; this read is tried again next run.
            tracing::warn!("could not keep the Antigravity plans read: {e:#}");
        }
    }
}

/// Reads quota automatically on `agy.every` (5 minutes by default, as each `agy` launch
/// unpacks ~1 GB), waking the sync loop as soon as fresh readings land.
async fn quota_loop(store: Store, agy: Agy, slot: QuotaSlot, done: std::sync::Arc<tokio::sync::Notify>) {
    let mut book = load_plans(&store).await;
    let mut sessions = load_sessions(&store).await;
    loop {
        let next = tokio::time::Instant::now() + agy.every;
        let before = book.clone();
        let sessions_before = sessions.clone();
        let mut reads = read_all_quotas(&agy, &mut sessions).await;
        if sessions != sessions_before
            && let Err(e) = save_sessions(&store, &sessions).await
        {
            tracing::warn!("could not keep the Antigravity ACP probe sessions: {e:#}");
        }
        book.attach(&mut reads, chrono::Utc::now().timestamp_millis());
        let reports: Vec<QuotaReport> = reads.iter().map(|r| r.report.clone()).collect();
        for report in &reports {
            if report.state != QuotaState::Ok {
                tracing::warn!(
                    state = ?report.state,
                    account = report.account_key.as_deref().unwrap_or("antigravity"),
                    "agy gave no Antigravity quota"
                );
            }
        }
        let _ = record_quotas(&store, &reports).await;
        merge_quota_slot(&slot, reports);
        done.notify_one();
        // Plans that are due are read once the readings are out: they ride the next ones.
        // The next quota read keeps its time however long that takes.
        book.refresh(&agy, &reads, chrono::Utc::now().timestamp_millis()).await;
        if book != before {
            let _ = save_plans(&store, &book).await;
        }
        tokio::time::sleep_until(next).await;
    }
}

/// Runs one read-only poll of T3 Code's `statev2.sqlite`, atomically enqueuing any
/// persistent `t3_code` observations into `usage_collector_outbox` alongside seen markers.
async fn poll_t3_once(
    store: &Store,
    reader: std::sync::Arc<parking_lot::Mutex<T3Reader>>,
    force: bool,
) -> Result<Option<LiveReport>> {
    store
        .call(move |conn| {
            let mut covered = std::collections::HashSet::<String>::new();
            let mut stmt = conn.prepare(
                "SELECT id,source FROM usage_import_roots \
                 WHERE enabled=1 AND last_error IS NULL AND (imported>0 OR duplicate>0)",
            )?;
            let healthy_roots: Vec<(String, String)> = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let mut cp_stmt = conn.prepare(
                "SELECT json_extract(context,'$.watch_tag') FROM usage_import_checkpoints \
                 WHERE root_id=?1 AND offset>0",
            )?;
            for (root_id, source) in healthy_roots {
                if source != "antigravity" {
                    covered.insert(source);
                    continue;
                }
                let tags: Vec<Option<String>> = cp_stmt
                    .query_map([&root_id], |r| r.get::<_, Option<String>>(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for tag in tags {
                    if let Some(key) = tag.as_deref().and_then(|t| t.strip_prefix("watch:")) {
                        covered.insert(format!("antigravity:{}", t3::canonical_watch_key(Some(key))));
                    } else {
                        covered.insert("antigravity".to_string());
                    }
                }
            }
            let outcome = {
                let mut guard = reader.lock();
                guard.poll(conn, &covered, force)
            };
            let now_ms = chrono::Utc::now().timestamp_millis().to_string();
            match outcome {
                Ok(out) => {
                    conn.execute_batch("SAVEPOINT collector_t3_commit")?;
                    let commit = (|| -> Result<()> {
                        if !out.observations.is_empty() {
                            let (n, bytes): (usize, usize) = conn.query_row(
                                "SELECT COUNT(*),COALESCE(SUM(length(payload)),0) FROM usage_collector_outbox",
                                [],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )?;
                            let tombstones: usize =
                                conn.query_row("SELECT COUNT(*) FROM usage_collector_supersessions", [], |r| r.get(0))?;
                            let payloads = out
                                .observations
                                .iter()
                                .map(serde_json::to_string)
                                .collect::<serde_json::Result<Vec<_>>>()?;
                            let add_bytes: usize = payloads.iter().map(String::len).sum();
                            if n + tombstones + payloads.len() > imports::OUTBOX_LIMIT
                                || bytes + tombstones * 72 + add_bytes > imports::OUTBOX_BYTES
                            {
                                bail!("outbox bound reached");
                            }
                            let ts = chrono::Utc::now().timestamp_millis();
                            for (o, payload) in out.observations.iter().zip(payloads) {
                                conn.execute(
                                    "INSERT INTO usage_collector_outbox(event_key,payload,created_at_ms) \
                                     VALUES(?1,?2,?3) \
                                     ON CONFLICT(event_key) DO UPDATE SET payload=excluded.payload",
                                    params![format!("{}:{}", o.source, o.source_event_id), payload, ts],
                                )?;
                            }
                        }
                        T3Reader::record_seen(conn, &out.seen_updates)?;
                        for (key, value) in [
                            ("t3_state", "ok".to_string()),
                            ("t3_read_at_ms", now_ms),
                            ("t3_active", out.active_count.to_string()),
                        ] {
                            conn.execute(
                                "INSERT INTO usage_collector_local_meta(key,value) VALUES(?1,?2) \
                                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                                params![key, value],
                            )?;
                        }
                        Ok(())
                    })();
                    match commit {
                        Ok(()) => {
                            conn.execute_batch("RELEASE collector_t3_commit")?;
                            Ok(out.report)
                        }
                        Err(e) => {
                            conn.execute_batch("ROLLBACK TO collector_t3_commit; RELEASE collector_t3_commit")?;
                            Err(e)
                        }
                    }
                }
                Err(e) => {
                    for (key, value) in [("t3_state", "unavailable"), ("t3_read_at_ms", now_ms.as_str())] {
                        let _ = conn.execute(
                            "INSERT INTO usage_collector_local_meta(key,value) VALUES(?1,?2) \
                             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                            params![key, value],
                        );
                    }
                    Err(e)
                }
            }
        })
        .await
}

/// Polls T3 Code's `statev2.sqlite` on `reader.interval()` (3s by default) and wakes the
/// sync loop whenever active runs change, turns finish, or a keepalive heartbeat is due.
async fn t3_loop(store: Store, reader: T3Reader, slot: LiveSlot, done: std::sync::Arc<tokio::sync::Notify>) {
    let every = reader.interval();
    let reader = std::sync::Arc::new(parking_lot::Mutex::new(reader));
    loop {
        match poll_t3_once(&store, reader.clone(), false).await {
            Ok(Some(report)) => {
                merge_live_slot(&slot, report);
                done.notify_one();
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("T3 Code live read unavailable: {e:#}");
            }
        }
        tokio::time::sleep(every).await;
    }
}

async fn print_and_shutdown(store: &Store, result: Result<Value>) -> Result<()> {
    let shutdown = store.shutdown().await;
    let result = result?;
    shutdown?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

async fn stop_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {},
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

async fn run_loop(
    store: &Store,
    state: &LocalState,
    once: bool,
    quota: Option<Agy>,
    t3: Option<T3Reader>,
    t3_dir: Option<PathBuf>,
) -> Result<()> {
    let slot = QuotaSlot::default();
    let live_slot = LiveSlot::default();
    let done = std::sync::Arc::new(tokio::sync::Notify::new());
    let has_quota = quota.is_some();
    let has_t3 = t3.is_some();
    // A `--once` run reads the plans that are due after its readings went out.
    let mut plans_after_sync: Option<OncePlans> = None;
    // Reads run beside the sync loop so a slow CLI launch never holds up usage delivery.
    let _reader = match quota {
        Some(agy) if once => {
            let mut book = load_plans(store).await;
            let before = book.clone();
            let mut sessions = load_sessions(store).await;
            let sessions_before = sessions.clone();
            let mut reads = read_all_quotas(&agy, &mut sessions).await;
            if sessions != sessions_before
                && let Err(e) = save_sessions(store, &sessions).await
            {
                tracing::warn!("could not keep the Antigravity ACP probe sessions: {e:#}");
            }
            book.attach(&mut reads, chrono::Utc::now().timestamp_millis());
            let reports: Vec<QuotaReport> = reads.iter().map(|r| r.report.clone()).collect();
            record_quotas(store, &reports).await?;
            merge_quota_slot(&slot, reports);
            plans_after_sync = Some(OncePlans { agy, reads, book, before });
            None
        }
        Some(agy) => Some(AbortOnDrop(tokio::spawn(quota_loop(store.clone(), agy, slot.clone(), done.clone())))),
        None => None,
    };
    let _t3_reader = match t3 {
        Some(reader) if once => {
            let shared = std::sync::Arc::new(parking_lot::Mutex::new(reader));
            if let Some(report) = poll_t3_once(store, shared, true).await? {
                merge_live_slot(&live_slot, report);
            }
            None
        }
        Some(reader) => {
            Some(AbortOnDrop(tokio::spawn(t3_loop(store.clone(), reader, live_slot.clone(), done.clone()))))
        }
        None => None,
    };
    let mut delay = 1;
    let mut last_fs_scan: Option<std::time::Instant> = None;
    loop {
        // Keep filesystem history scans on the 30-second cadence even when fast T3 live
        // notifications wake the sync loop every few seconds.
        if once || last_fs_scan.is_none_or(|at| at.elapsed() >= Duration::from_secs(30)) {
            let scanned = if let Some(dir) = &t3_dir {
                let ag_base = dir.join("providers").join("antigravity");
                let hashes = t3::t3_instance_hash_map(dir);
                imports::scan_outbox_with_t3(store, &ag_base, &hashes).await
            } else {
                imports::scan_outbox(store).await
            };
            if scanned.is_err() {
                record_failure(store, "native scan unavailable").await?
            }
            last_fs_scan = Some(std::time::Instant::now());
        }
        let synced = synchronize(store, state, has_quota.then_some(&slot), has_t3.then_some(&live_slot)).await;
        if let Some(plans) = plans_after_sync.take() {
            plans.read(store).await;
        }
        match synced {
            Ok(result) => {
                delay = 1;
                if once {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                    return Ok(());
                }
            }
            Err(_) => {
                if once {
                    bail!("collector sync unavailable; durable outbox retained")
                };
                delay = (delay * 2).min(300);
            }
        }
        let wait = tokio::time::sleep(Duration::from_secs(if delay == 1 { 30 } else { delay }));
        if has_quota || has_t3 {
            tokio::select! {
                _ = wait => {},
                _ = done.notified() => {},
            }
        } else {
            wait.await;
        }
    }
}

pub async fn run_command(command: CollectorCommand) -> Result<()> {
    match command {
        CollectorCommand::Enroll {
            state_dir,
            destination,
            credential_file,
            codex_root,
            claude_root,
            antigravity_root,
        } => {
            validate_destination(&destination)?;
            let directory = state_dir.clone();
            let state = tokio::task::spawn_blocking(move || -> Result<LocalState> {
                secure_dir(&directory)?;
                let data = if let Some(file) = credential_file {
                    protected_read(&file)?
                } else {
                    let mut data = Vec::new();
                    std::io::stdin().take(8193).read_to_end(&mut data)?;
                    if data.len() > 8192 {
                        bail!("credential input exceeds limit")
                    };
                    data
                };
                let token = std::str::from_utf8(&data).map_err(|_| anyhow!("invalid credential"))?.trim().to_string();
                if !valid_credential(&token) {
                    bail!("invalid collector credential")
                }
                let state_path = directory.join("collector.json");
                let id = if state_path.exists() { local_state(&directory)?.id } else { Uuid::new_v4().to_string() };
                let state = LocalState { version: 1, id, destination, credential: token };
                atomic_state(&state_path, &state)?;
                Ok(state)
            })
            .await??;
            let store = local_store(state_dir).await?;
            let result = async {
                for root in codex_root {
                    imports::configure(&store, "codex", &root.to_string_lossy(), true).await?;
                }
                for root in claude_root {
                    imports::configure(&store, "claude_code", &root.to_string_lossy(), true).await?;
                }
                for root in antigravity_root {
                    imports::configure(&store, "antigravity", &root.to_string_lossy(), true).await?;
                }
                local_status(&store, &state).await
            }
            .await;
            print_and_shutdown(&store, result).await?;
        }
        CollectorCommand::Status { state_dir } => {
            let directory = state_dir.clone();
            let state = tokio::task::spawn_blocking(move || local_state(&directory)).await??;
            let store = local_store(state_dir).await?;
            print_and_shutdown(&store, local_status(&store, &state).await).await?;
        }
        CollectorCommand::Sync { state_dir } => {
            let directory = state_dir.clone();
            let state = tokio::task::spawn_blocking(move || local_state(&directory)).await??;
            let store = local_store(state_dir).await?;
            print_and_shutdown(&store, synchronize(&store, &state, None, None).await).await?;
        }
        CollectorCommand::Run { state_dir, once, quota, t3 } => {
            let directory = state_dir.clone();
            let state = tokio::task::spawn_blocking(move || local_state(&directory)).await??;
            let t3_dir = match t3.t3_dir {
                Some(dir) => {
                    t3::validate_no_symlink_dir(&dir)?;
                    Some(dir)
                }
                None => None,
            };
            let agy = match quota.antigravity_quota {
                true => Some(Agy::new(&state_dir, quota, t3_dir.clone())?),
                false => None,
            };
            let db_path = t3.t3_db.or_else(|| t3_dir.as_ref().map(|d| d.join("statev2.sqlite")));
            let t3_reader = match db_path {
                Some(path) => {
                    let providers = t3::parse_providers(&t3.t3_providers)?;
                    Some(T3Reader::new(path, providers, t3.t3_usage, t3.t3_every)?)
                }
                None => None,
            };
            let store = local_store(state_dir).await?;
            if let Some(dir) = &t3_dir {
                let ag_dir = dir.join("providers").join("antigravity");
                if t3::validate_no_symlink_dir(&ag_dir).is_ok() {
                    let already_configured: bool = store
                        .call({
                            let ag_dir = ag_dir.clone();
                            move |conn| {
                                // Respect explicit disablement: any configured antigravity root covering
                                // ag_dir (enabled or disabled) prevents re-enabling on restart.
                                let mut stmt =
                                    conn.prepare("SELECT root FROM usage_import_roots WHERE source='antigravity'")?;
                                let roots: Vec<PathBuf> = stmt
                                    .query_map([], |r| Ok(PathBuf::from(r.get::<_, String>(0)?)))?
                                    .collect::<rusqlite::Result<_>>()?;
                                Ok(roots.iter().any(|r| ag_dir.starts_with(r)))
                            }
                        })
                        .await?;
                    if !already_configured {
                        imports::configure(&store, "antigravity", &ag_dir.to_string_lossy(), true).await?;
                    }
                }
            }
            let result = tokio::select! {
                result = run_loop(&store, &state, once, agy, t3_reader, t3_dir) => result,
                result = stop_signal() => result,
            };
            let shutdown = store.shutdown().await;
            result?;
            shutdown?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "collector_tests.rs"]
mod tests;
