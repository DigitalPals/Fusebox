//! Durable metadata-only usage journal and deterministic, conservative accounting.
use super::{pricing::Catalogue, types::Observation};
use crate::zone::{LocalDates, Zone};
use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, LocalResult, NaiveDate, Utc};
#[cfg(test)]
pub(crate) use client_totals::build as build_client_totals;
pub(crate) use client_totals::history_start as client_totals_history_start;
pub(crate) use client_totals::start as client_totals_start;
/// Sets up every connection to the usage database: its SQL functions, and query plans
/// that don't change with the values bound to a statement. Since SQLite 3.51, without
/// this, a cached statement whose plan might depend on a bound value is prepared again
/// each time the value changes. The rebuild of a usage entry was prepared afresh on
/// every run, which made inserting records 4.7 times slower. Fusebox has no
/// sqlite_stat tables and no `LIKE ?`, so the plans themselves stay the same.
pub(crate) fn configure_connection(conn: &Connection) -> rusqlite::Result<()> {
    conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)?;
    codec::register(conn)
}
pub(crate) use codec::{Documents, decode as decode_document};
use rusqlite::{Connection, OptionalExtension, params, types::Value as SqlValue};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
};
use tokio::sync::{OnceCell, Semaphore, mpsc, oneshot};
mod activity;
mod client_totals;
mod codec;
mod compact;
mod dashboard;
mod history;
mod read;
mod requests;
pub(crate) use requests::RequestQuery;
mod rollback;
mod rollup;
mod snapshot;
mod speed;
mod trim;
pub(crate) use activity::Spent;
pub use compact::{DatabaseStats, TrimBlocked, compact, downgrade};
pub(crate) use history::floor as record_floor;
pub(crate) use read::ReadError;
pub use rollback::rollback_copy;
pub use trim::RetentionPolicy;
#[cfg(test)]
mod reference;

pub(super) const VERSION: i64 = 5;
/// The last layout releases before 0.6 can open; `usage downgrade` returns to it.
pub(super) const LEGACY_VERSION: i64 = 3;
pub(super) const APPLICATION_ID: i64 = 0x46555345;
const MAX_QUERY_DAYS: i64 = 3660;
const ENTRY_COLUMNS: &str = "id,source,origin_id,source_event_id,canonical_key,association_key,event_at_ms,provider,model,account_id,client_id,logical_request_id,attempt_id,response_id,completeness,input,cache_read,cache_write,write_5m,write_1h,output,reasoning,cost_nanos,pricing_basis,catalogue_version,COALESCE(pricing_partial,CASE WHEN typeof(snapshot_json)='text' THEN json_extract(snapshot_json,'$.partial') END) AS pricing_partial,write_30m,write_12h";
/// The schema-3 entry columns, for recreating that layout on downgrade.
const LEGACY_ENTRY_COLUMNS: &str = "id,source,origin_id,source_event_id,canonical_key,association_key,event_at_ms,provider,model,account_id,client_id,logical_request_id,attempt_id,response_id,completeness,input,cache_read,cache_write,write_5m,write_1h,output,reasoning,cost_nanos,pricing_basis,catalogue_version,json_extract(snapshot_json,'$.partial') AS pricing_partial";
const LEGACY_WINNER_ORDER: &str = "trust_rank,CASE completeness WHEN 'complete' THEN 0 WHEN 'partial' THEN 1 ELSE 2 END,known_fields DESC,COALESCE(output,-1) DESC,source,origin_id,source_event_id,fingerprint";
// Compare TTL evidence only after the primary categories. Schema-4 rows have no
// OpenAI lifetimes, so existing winners remain stable through migration.
const WINNER_ORDER: &str = "trust_rank,CASE completeness WHEN 'complete' THEN 0 WHEN 'partial' THEN 1 ELSE 2 END,known_fields DESC,((write_30m IS NOT NULL)+(write_12h IS NOT NULL)) DESC,COALESCE(output,-1) DESC,(account_id IS NOT NULL) DESC,source,origin_id,source_event_id,fingerprint";
type Job = Box<dyn FnOnce(&mut Connection) + Send>;
enum Command {
    Observe(Box<Observation>),
    Call(Job),
    /// Leave the worker loop, close the connection, then reply.
    Stop(oneshot::Sender<std::result::Result<(), String>>),
}
#[derive(Default)]
struct Health {
    accepted: AtomicU64,
    dropped: AtomicU64,
    written: AtomicU64,
    rejected: AtomicU64,
    errors: AtomicU64,
    last_commit: AtomicI64,
    error: Mutex<Option<String>>,
    historical_dropped: u64,
    historical_rejected: u64,
    historical_errors: u64,
    last_gap_session_started_at_ms: Option<i64>,
    prior_unclosed: u64,
    closed: AtomicBool,
    gate: RwLock<()>,
    /// Size and compaction progress, refreshed by the writer at startup, when
    /// compaction finishes and hourly.
    database: Mutex<Option<DatabaseStats>>,
}
#[derive(Clone)]
pub struct Store {
    tx: mpsc::Sender<Command>,
    requests: Arc<requests::Pending>,
    health: Arc<Health>,
    path: Arc<PathBuf>,
    read_slots: Arc<Semaphore>,
    /// Read-only connections kept between reads (none for collector outboxes).
    readers: Arc<read::Pool>,
    /// The sealed-past snapshot and result cache; None for collector outboxes.
    snapshot: Option<Arc<snapshot::State>>,
    shutdown_result: Arc<OnceCell<std::result::Result<(), String>>>,
    session_id: Arc<String>,
    startup_repriced: u64,
    catalogue: Arc<Catalogue>,
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Query {
    pub start: Option<String>,
    pub end: Option<String>,
    pub timezone: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub account: Option<String>,
    pub client: Option<String>,
    /// A Claude Code entrypoint (`sdk-ts`, `cli`, …): only proxy calls that reported it.
    pub entrypoint: Option<String>,
    pub source: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub group_by: Option<String>,
    /// Observation rows: `raw` (default, every stored record) or `combined` (one per response).
    pub view: Option<String>,
    /// Combined trend grouping: `provider` (default) or `model`.
    pub stack: Option<String>,
}
#[cfg(test)]
#[derive(Default)]
struct CheckedSum;
#[cfg(test)]
impl rusqlite::functions::Aggregate<(Option<i128>, bool), Option<i64>> for CheckedSum {
    fn init(&self, _: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<(Option<i128>, bool)> {
        Ok((None, false))
    }
    fn step(&self, ctx: &mut rusqlite::functions::Context<'_>, acc: &mut (Option<i128>, bool)) -> rusqlite::Result<()> {
        if let Some(value) = ctx.get::<Option<i64>>(0)?
            && !acc.1
        {
            match acc.0.unwrap_or(0).checked_add(i128::from(value)) {
                Some(sum) => acc.0 = Some(sum),
                None => acc.1 = true,
            }
        }
        Ok(())
    }
    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<(Option<i128>, bool)>,
    ) -> rusqlite::Result<Option<i64>> {
        Ok(acc.and_then(|(value, overflow)| if overflow { None } else { value.and_then(|n| i64::try_from(n).ok()) }))
    }
}
#[cfg(test)]
fn register_aggregates(conn: &Connection) -> Result<()> {
    conn.create_aggregate_function(
        "usage_sum",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8 | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        CheckedSum,
    )?;
    Ok(())
}
const WRITER_SESSIONS_SCHEMA: &str = "CREATE TABLE usage_writer_sessions(id TEXT PRIMARY KEY,started_at_ms INTEGER NOT NULL,ended_at_ms INTEGER,clean INTEGER NOT NULL DEFAULT 0,dropped INTEGER NOT NULL DEFAULT 0,rejected INTEGER NOT NULL DEFAULT 0,writer_errors INTEGER NOT NULL DEFAULT 0,written INTEGER NOT NULL DEFAULT 0,last_commit_at_ms INTEGER NOT NULL DEFAULT 0);";
static SESSION_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
struct HealthCounters {
    dropped: u64,
    rejected: u64,
    errors: u64,
    written: u64,
    last_commit: i64,
}

/// Idle writers still check for losses reported by producers, but an unchanged
/// checkpoint needs neither a SQL statement nor a WAL write/sync every second.
#[derive(Default)]
struct HealthCheckpoint(Option<HealthCounters>);
impl HealthCheckpoint {
    fn persist(&mut self, conn: &Connection, id: &str, health: &Health) -> Result<()> {
        let counters = health.counters();
        if self.0 == Some(counters) {
            return Ok(());
        }
        write_counters(conn, id, &counters)?;
        // A failed write must remain dirty so the next timer/barrier retries it.
        self.0 = Some(counters);
        Ok(())
    }
}
fn write_counters(conn: &Connection, id: &str, counters: &HealthCounters) -> Result<()> {
    conn.prepare_cached("UPDATE usage_writer_sessions SET dropped=?2,rejected=?3,writer_errors=?4,written=?5,last_commit_at_ms=?6 WHERE id=?1")?.execute(params![id,counters.dropped,counters.rejected,counters.errors,counters.written,counters.last_commit])?;
    Ok(())
}
fn database_failure(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|e| e.downcast_ref::<rusqlite::Error>())
        .filter_map(rusqlite::Error::sqlite_error_code)
        .any(|code| {
            matches!(
                code,
                rusqlite::ErrorCode::DatabaseBusy
                    | rusqlite::ErrorCode::DatabaseLocked
                    | rusqlite::ErrorCode::PermissionDenied
                    | rusqlite::ErrorCode::ReadOnly
                    | rusqlite::ErrorCode::SystemIoFailure
                    | rusqlite::ErrorCode::DiskFull
                    | rusqlite::ErrorCode::CannotOpen
                    | rusqlite::ErrorCode::DatabaseCorrupt
                    | rusqlite::ErrorCode::NotADatabase
                    | rusqlite::ErrorCode::OutOfMemory
            )
        })
}
/// Writes a batch of observations from the queue. When the batch fails for something
/// other than the database itself (one record the schema refuses), its records are
/// written one at a time, so only the records that fail are lost. Every loss is logged.
fn write_batch(
    conn: &mut Connection,
    batch: &[Observation],
    health: &Health,
    checkpoint: &mut HealthCheckpoint,
    session: &str,
) {
    let counted = |result: &Value| {
        health.written.fetch_add(result["inserted"].as_u64().unwrap_or(0), Ordering::Relaxed);
        health.rejected.fetch_add(result["purged"].as_u64().unwrap_or(0), Ordering::Relaxed);
        health.committed();
    };
    // The writer's health counters, as they will be once this batch commits, go in the
    // batch's own transaction: one durable commit per batch instead of two.
    let mut persisted = None;
    let mut fold = |conn: &Connection, inserted: u64, purged: u64| -> Result<()> {
        let counters = HealthCounters {
            dropped: health.dropped.load(Ordering::Relaxed),
            rejected: health.rejected.load(Ordering::Relaxed) + purged,
            errors: health.errors.load(Ordering::Relaxed),
            written: health.written.load(Ordering::Relaxed) + inserted,
            last_commit: Utc::now().timestamp_millis(),
        };
        write_counters(conn, session, &counters)?;
        persisted = Some(counters);
        Ok(())
    };
    let error = match insert_batch_with(conn, batch, Some(&mut fold)) {
        Ok(result) => {
            counted(&result);
            if let Some(counters) = persisted {
                health.last_commit.store(counters.last_commit, Ordering::Relaxed);
                // Marked only now that the batch committed; anything that moved since stays dirty.
                checkpoint.0 = Some(counters);
            }
            return;
        }
        Err(e) => e,
    };
    let failed: Vec<(&Observation, anyhow::Error)> = if batch.len() > 1 && !database_failure(&error) {
        tracing::warn!(
            records = batch.len(),
            "usage database: a write failed, writing its records one at a time: {error:#}"
        );
        // Once the database itself fails, the rest would each wait out the busy timeout;
        // they are lost with that error instead.
        let mut failed = Vec::new();
        let mut database: Option<String> = None;
        for o in batch {
            if let Some(e) = &database {
                failed.push((o, anyhow!("{e}")));
                continue;
            }
            match insert_batch(conn, std::slice::from_ref(o)) {
                Ok(result) => counted(&result),
                Err(e) => {
                    if database_failure(&e) {
                        database = Some(format!("{e:#}"));
                    }
                    failed.push((o, e));
                }
            }
        }
        failed
    } else {
        batch.iter().map(|o| (o, anyhow!("{error:#}"))).collect()
    };
    for (o, e) in &failed {
        tracing::error!(source = %o.source, provider = %o.provider, event_at_ms = o.event_at_ms,
            "usage database: dropped a usage record: {e:#}");
    }
    if let Some((_, e)) = failed.last() {
        health.dropped.fetch_add(failed.len() as u64, Ordering::Relaxed);
        health.fail(e);
    }
}
impl Health {
    fn counters(&self) -> HealthCounters {
        HealthCounters {
            dropped: self.dropped.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            written: self.written.load(Ordering::Relaxed),
            last_commit: self.last_commit.load(Ordering::Relaxed),
        }
    }
    fn fail(&self, e: &anyhow::Error) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        *self.error.lock().unwrap() = Some(e.to_string());
    }
    fn committed(&self) {
        self.last_commit.store(Utc::now().timestamp_millis(), Ordering::Relaxed);
    }
}
impl Store {
    /// Keeps the totals of deleted records for good.
    #[cfg(test)]
    pub fn open(path: &Path, queue_capacity: usize, retention_days: u32, overrides: Option<&Path>) -> Result<Self> {
        Self::open_keeping(path, queue_capacity, retention_days, 0, overrides)
    }
    /// `totals_days` bounds the totals kept after records are deleted; 0 keeps them.
    #[cfg(test)]
    pub fn open_keeping(
        path: &Path,
        queue_capacity: usize,
        retention_days: u32,
        totals_days: u32,
        overrides: Option<&Path>,
    ) -> Result<Self> {
        Self::open_configured(path, queue_capacity, RetentionPolicy::age_only(retention_days, totals_days), overrides)
    }
    /// Opens a server usage store with full retention and size-cap policy.
    pub fn open_configured(
        path: &Path,
        queue_capacity: usize,
        policy: RetentionPolicy,
        overrides: Option<&Path>,
    ) -> Result<Self> {
        if !(1..=65_536).contains(&queue_capacity) {
            bail!("usage queue capacity must be 1..65536");
        }
        if !(1..=36_600).contains(&policy.retention_days) {
            bail!("usage retention days must be 1..36600");
        }
        if !(1..=36_600).contains(&policy.min_retention_days) {
            bail!("usage min retention days must be 1..36600");
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        if policy.totals_retention_days > 36_600 {
            bail!("usage totals retention days must be 0..36600");
        }
        let catalogue = Catalogue::load(overrides)?;
        Self::start_with(path, queue_capacity, policy, catalogue, None, true, trim::DEFAULT_SIZE_GRACE)
    }
    #[cfg(test)]
    pub(crate) fn open_with_trim_grace(
        path: &Path,
        queue_capacity: usize,
        policy: RetentionPolicy,
        size_grace: std::time::Duration,
    ) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        Self::start_with(path, queue_capacity, policy, Catalogue::load(None)?, None, true, size_grace)
    }
    /// Standalone outboxes install their allocation bound before migrations or
    /// writer-session startup can allocate pages. They never switch through WAL.
    pub(crate) fn open_collector(path: &Path, byte_limit: u64) -> Result<Self> {
        Self::start_with(
            path,
            128,
            RetentionPolicy::age_only(3650, 0),
            Catalogue::load(None)?,
            Some(byte_limit),
            false,
            trim::DEFAULT_SIZE_GRACE,
        )
    }
    /// Admin/import access preserves the configured retention horizon and catalogue.
    pub fn open_existing(path: &Path, queue_capacity: usize) -> Result<Self> {
        Self::open_saved(path, queue_capacity, false)
    }
    /// Explicit repricing refreshes bundled rates while preserving organization overrides.
    pub fn open_for_reprice(path: &Path, queue_capacity: usize) -> Result<Self> {
        Self::open_saved(path, queue_capacity, true)
    }
    fn open_saved(path: &Path, queue_capacity: usize, refresh_rates: bool) -> Result<Self> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let retention: String =
            conn.query_row("SELECT value FROM usage_meta WHERE key='retention_days'", [], |r| r.get(0))?;
        // Databases written before totals were kept have no setting: keep them all.
        let totals: Option<String> = conn
            .query_row("SELECT value FROM usage_meta WHERE key='totals_retention_days'", [], |r| r.get(0))
            .optional()?;
        let max_mb: Option<String> =
            conn.query_row("SELECT value FROM usage_meta WHERE key='max_database_mb'", [], |r| r.get(0)).optional()?;
        let min_days: Option<String> = conn
            .query_row("SELECT value FROM usage_meta WHERE key='min_retention_days'", [], |r| r.get(0))
            .optional()?;
        let raw: String = conn.query_row("SELECT value FROM usage_meta WHERE key='catalogue'", [], |r| r.get(0))?;
        let saved: Catalogue = serde_json::from_str(&raw)?;
        let catalogue = if refresh_rates && !saved.local_override { Catalogue::load(None)? } else { saved };
        let retention_days: u32 = retention.parse().context("stored retention invalid")?;
        let totals_retention_days: u32 =
            totals.as_deref().unwrap_or("0").parse().context("stored totals retention invalid")?;
        let max_bytes = max_mb
            .as_deref()
            .unwrap_or("0")
            .parse::<u64>()
            .context("stored max database mb invalid")?
            .saturating_mul(1_000_000);
        let min_retention_days: u32 = min_days
            .as_deref()
            .map(|s| s.parse().context("stored min retention invalid"))
            .transpose()?
            .unwrap_or_else(|| retention_days.clamp(1, 14));
        let policy = RetentionPolicy { retention_days, totals_retention_days, max_bytes, min_retention_days };
        // CLI handles preserve saved settings in `usage_meta` without running background size-trimming.
        Self::start_with(path, queue_capacity, policy, catalogue, None, false, trim::DEFAULT_SIZE_GRACE)
    }
    #[cfg(test)]
    fn start(
        path: &Path,
        queue_capacity: usize,
        (retention_days, totals_days): (u32, u32),
        catalogue: Catalogue,
        byte_limit: Option<u64>,
    ) -> Result<Self> {
        Self::start_with(
            path,
            queue_capacity,
            RetentionPolicy::age_only(retention_days, totals_days),
            catalogue,
            byte_limit,
            false,
            trim::DEFAULT_SIZE_GRACE,
        )
    }
    fn start_with(
        path: &Path,
        queue_capacity: usize,
        policy: RetentionPolicy,
        catalogue: Catalogue,
        byte_limit: Option<u64>,
        size_trim_enabled: bool,
        size_grace: std::time::Duration,
    ) -> Result<Self> {
        let retention_days = policy.retention_days;
        let totals_days = policy.totals_retention_days;
        if !(1..=65_536).contains(&queue_capacity)
            || !(1..=36_600).contains(&retention_days)
            || !(1..=36_600).contains(&policy.min_retention_days)
            || totals_days > 36_600
        {
            bail!("invalid stored usage settings");
        }
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            bail!("usage requires a persistent database path");
        }
        let file_lock = compact::lock(path, false)?;
        let mut conn = Connection::open(path).context("open usage database")?;
        configure_connection(&conn)?;
        #[cfg(test)]
        register_aggregates(&conn)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
        if let Some(limit) = byte_limit {
            let page_size: u64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            let pages: u64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
            if limit < page_size || pages > limit / page_size {
                bail!("collector database exceeds size limit; pending outbox preserved");
            }
            conn.pragma_update(None, "max_page_count", limit / page_size)?;
            let effective: u64 = conn.query_row("PRAGMA max_page_count", [], |r| r.get(0))?;
            if effective > limit / page_size {
                bail!("collector database exceeds size limit; pending outbox preserved");
            }
            let mode: String = conn.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
            if mode != "delete" {
                bail!("collector journal mode unavailable");
            }
        }
        let version_before: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        migrate(&mut conn)?;
        if byte_limit.is_none() {
            // A vacuum writes the whole database through the WAL once; the limit trims
            // the WAL back after the next checkpoint instead of keeping it that large.
            conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA journal_size_limit=67108864;")?;
            // Bounded collector outboxes never serve dashboards. Keep their
            // compact timestamp index and allocation budget unchanged.
            upgrade_dashboard_index(&mut conn)?;
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS usage_entries_unpriced_time ON usage_entries(event_at_ms) WHERE cost_nanos IS NULL;",
            )?;
            // Outboxes forward records and keep no totals of their own.
            history::ensure(&conn)?;
            requests::ensure(&conn)?;
        }
        {
            // One durable commit for the persisted settings.
            let tx = conn.transaction()?;
            for (key, value) in [
                ("catalogue", serde_json::to_string(&catalogue)?),
                ("retention_days", retention_days.to_string()),
                ("totals_retention_days", totals_days.to_string()),
                ("max_database_mb", policy.max_mb().to_string()),
                ("min_retention_days", policy.min_retention_days.to_string()),
            ] {
                tx.execute(
                    "INSERT INTO usage_meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    params![key, value],
                )?;
            }
            tx.commit()?;
        }
        let cutoff = (Utc::now().timestamp_millis() - i64::from(retention_days) * 86_400_000).max(0);
        // At most one bounded age-retention step synchronously at startup so lowering
        // `retention-days` never blocks server startup; the background trimmer finishes any rest.
        let pending_age = trim::startup_age_step(&mut conn, cutoff)?;
        history::trim(&mut conn, totals_days)?;
        // Older binaries retain these additive tables but may advance the
        // purge watermark without knowing that requests need deleting too.
        if byte_limit.is_none() {
            requests::expire(&conn, retention_days)?;
        }
        let session_id = hex::encode(Sha256::digest(
            format!(
                "{}:{}:{}",
                Utc::now().timestamp_nanos_opt().unwrap_or_default(),
                std::process::id(),
                SESSION_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            )
            .as_bytes(),
        ));
        // Collector outboxes only forward evidence; the server prices it on ingestion.
        let startup_repriced =
            if byte_limit.is_none() { reprice_startup(&mut conn, version_before != VERSION, &session_id)? } else { 0 };
        if startup_repriced > 0 {
            tracing::info!(repriced = startup_repriced, "repaired usage price estimates; previous snapshots retained");
        }
        if byte_limit.is_none() {
            client_totals::ensure(&mut conn)?;
        }
        let (tx, mut rx) = mpsc::channel(queue_capacity);
        // Snapshot earlier sessions before registering this writer. Session times
        // tell us when recording started, not the exact time a write failed.
        let health = Arc::new(conn.query_row(
            "SELECT COALESCE(SUM(dropped),0), COALESCE(SUM(rejected),0), COALESCE(SUM(writer_errors),0),
                    COALESCE(SUM(clean=0),0),
                    MAX(started_at_ms) FILTER (WHERE dropped>0 OR rejected>0 OR writer_errors>0)
             FROM usage_writer_sessions",
            [],
            |row| {
                Ok(Health {
                    historical_dropped: row.get(0)?,
                    historical_rejected: row.get(1)?,
                    historical_errors: row.get(2)?,
                    prior_unclosed: row.get(3)?,
                    last_gap_session_started_at_ms: row.get(4)?,
                    ..Default::default()
                })
            },
        )?);
        conn.execute(
            "INSERT INTO usage_writer_sessions(id,started_at_ms) VALUES(?1,?2)",
            params![session_id, Utc::now().timestamp_millis()],
        )?;
        let mut compactor = compact::Compactor::new(path, byte_limit.is_some());
        let mut trimmer =
            trim::Trimmer::new(path, byte_limit.is_none(), size_trim_enabled, policy, size_grace, pending_age);
        let mut speed_backfill = speed::Backfill::new(byte_limit.is_some());
        let snapshot = byte_limit.is_none().then(|| Arc::new(snapshot::State::new(path)));
        if snapshot.is_some() {
            snapshot::install_hook(&mut conn)?;
        }
        let worker_snapshot = snapshot.clone();
        let stats_path = path.to_path_buf();
        let worker_health = health.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .context("initialize usage worker timer")?;
        let worker_session = session_id.clone();
        let requests = Arc::new(requests::Pending::default());
        let mut diagnostics = requests::Writer {
            pending: requests.clone(),
            retention_days,
            last_write: std::time::Instant::now(),
            last_trim: std::time::Instant::now(),
        };
        std::thread::Builder::new()
            .name("fusebox-usage-db".into())
            .spawn(move || {
                let refresh_stats = |conn: &Connection,
                                     compressing: bool,
                                     trimming: bool,
                                     trim_blocked: Option<TrimBlocked>| {
                    if let Ok(stats) = compact::stats(conn, &stats_path, compressing, policy, trimming, trim_blocked) {
                        *worker_health.database.lock().unwrap() = Some(stats);
                    }
                };
                let mut last_health = std::time::Instant::now();
                let mut health_checkpoint = HealthCheckpoint::default();
                let state = worker_snapshot.as_deref();
                if let Some(state) = state {
                    state.explain(&conn, None);
                }
                // Size and growth walk the whole database; the store is open before they're known.
                refresh_stats(&conn, true, trimmer.trimming(), trimmer.blocked());
                let stop = loop {
                    // Wake sooner while background upkeep has paced work.
                    let mut wait = std::time::Duration::from_secs(1);
                    if compactor.busy() || speed_backfill.busy() {
                        wait = wait.min(compact::STEP_INTERVAL);
                    }
                    if trimmer.busy() || size_trim_enabled {
                        wait = wait.min(trimmer.next_wait());
                    }
                    let received = runtime.block_on(async { tokio::time::timeout(wait, rx.recv()).await });
                    let command = match received {
                        Ok(Some(command)) => Some(command),
                        Ok(None) => {
                            diagnostics.tick(&mut conn, state, true);
                            let _ = health_checkpoint.persist(&conn, &worker_session, &worker_health);
                            break None;
                        }
                        Err(_) => None,
                    };
                    let changes = conn.total_changes();
                    // Upkeep that changes past rows: retention/size trimming and speed backfill.
                    let mut past_changes = 0;
                    let mut vacuumed = false;
                    // Compaction runs first so an uncompressed database never trims rows
                    // that compression alone would have made room for.
                    let was_busy = compactor.busy();
                    if let Err(e) = compactor.tick(&mut conn) {
                        tracing::warn!("usage database compaction paused for an hour: {e:#}");
                        compactor.pause();
                    }
                    if was_busy && !compactor.busy() {
                        refresh_stats(&conn, false, trimmer.trimming(), trimmer.blocked());
                    }
                    let before_trim = conn.total_changes();
                    let trim_outcome = trimmer.tick(&mut conn, compactor.busy());
                    if trim_outcome.changed_rows {
                        past_changes += conn.total_changes() - before_trim;
                    }
                    vacuumed |= trim_outcome.vacuumed;
                    if trim_outcome.retry_compactor_reclaim {
                        if let Err(e) = compactor.reclaim(&mut conn) {
                            tracing::warn!("usage database: could not reclaim after trimming: {e:#}");
                        }
                        trimmer.recheck_vacuum(&conn);
                        vacuumed = true;
                    }
                    if trim_outcome.refresh_stats || trim_outcome.retry_compactor_reclaim {
                        refresh_stats(&conn, compactor.busy(), trimmer.trimming(), trimmer.blocked());
                    }
                    let before_backfill = conn.total_changes();
                    if let Err(e) = speed_backfill.tick(&mut conn) {
                        tracing::warn!("usage database: stopped adding timings to older calls until restart: {e:#}");
                    }
                    past_changes += conn.total_changes() - before_backfill;
                    if last_health.elapsed() >= std::time::Duration::from_secs(1) {
                        last_health = std::time::Instant::now();
                        if let Err(e) = health_checkpoint.persist(&conn, &worker_session, &worker_health) {
                            worker_health.fail(&e);
                        }
                    }
                    // Account for the upkeep's commits, vacuum page moves (which bump data_version
                    // without changing total_changes), and on an idle tick commits by any other
                    // connection; compaction and health only rewrite documents and bookkeeping.
                    if let Some(state) = state
                        && (command.is_none() || conn.total_changes() != changes || vacuumed)
                    {
                        state.explain(&conn, (past_changes > 0).then_some(i64::MIN));
                    }
                    diagnostics.tick(&mut conn, state, !matches!(command, Some(Command::Observe(_))));
                    let Some(command) = command else {
                        continue;
                    };
                    match command {
                        Command::Call(f) => f(&mut conn),
                        Command::Stop(reply) => break Some(reply),
                        Command::Observe(o) => {
                            let mut batch = vec![*o];
                            // Do not cross a queued durable barrier or custom transaction.
                            let mut pending = None;
                            while batch.len() < 200 {
                                match rx.try_recv() {
                                    Ok(Command::Observe(o)) => batch.push(*o),
                                    Ok(c) => {
                                        pending = Some(c);
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                            snapshot::tracked(&mut conn, state, |conn| {
                                write_batch(conn, &batch, &worker_health, &mut health_checkpoint, &worker_session);
                                if let Err(e) = health_checkpoint.persist(conn, &worker_session, &worker_health) {
                                    worker_health.fail(&e);
                                }
                            });
                            if pending.is_some() {
                                diagnostics.tick(&mut conn, state, true);
                            }
                            match pending {
                                Some(Command::Call(f)) => f(&mut conn),
                                Some(Command::Stop(reply)) => break Some(reply),
                                _ => {}
                            }
                        }
                    }
                };
                // Refuse later commands, then close before replying. The last connection to
                // close checkpoints the WAL into the database file, so a shut down store must
                // not still be writing it when the caller reads, copies or reopens the file.
                // The lock goes before the reply too: an offline command started as soon as
                // shutdown returns must find the database free.
                drop(rx);
                let closed = conn.close().map_err(|(_, e)| format!("close usage database: {e}"));
                drop(file_lock);
                if let Some(reply) = stop {
                    let _ = reply.send(closed);
                }
            })
            .context("start usage database worker")?;
        Ok(Self {
            tx,
            requests,
            health,
            path: Arc::new(path.to_path_buf()),
            read_slots: Arc::new(Semaphore::new(read::Pool::SIZE)),
            readers: Arc::new(read::Pool::new(byte_limit.is_none())),
            snapshot,
            shutdown_result: Arc::new(OnceCell::new()),
            session_id: Arc::new(session_id),
            startup_repriced,
            catalogue: Arc::new(catalogue),
        })
    }
    /// Rows the startup reprice step updated when this handle opened the database.
    pub fn startup_repriced(&self) -> u64 {
        self.startup_repriced
    }

    /// Database size and compaction progress, as of the writer's last refresh.
    pub fn database_stats(&self) -> Option<DatabaseStats> {
        self.health.database.lock().unwrap().clone()
    }

    pub fn price(&self, observation: &Observation) -> super::pricing::Snapshot {
        self.catalogue.price(observation)
    }
    /// `price(observation).cost_nanos`, without building the whole snapshot's rate copy.
    pub fn price_cost(&self, observation: &Observation) -> Option<i64> {
        self.catalogue.price_cost_only(observation)
    }

    /// A limit cannot rely on totals if this writer has lost observations.
    pub fn accounting_available(&self) -> bool {
        !self.tx.is_closed()
            && !self.health.closed.load(Ordering::Acquire)
            && self.health.error.lock().unwrap().is_none()
            && self.health.dropped.load(Ordering::Relaxed) == 0
            && self.health.rejected.load(Ordering::Relaxed) == 0
    }
    pub fn enqueue(&self, observation: Observation) -> bool {
        if self.health.closed.load(Ordering::Acquire) {
            return false;
        }
        let Ok(_guard) = self.health.gate.try_read() else {
            self.health.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        if self.health.closed.load(Ordering::Acquire) {
            return false;
        }
        if observation.validate().is_err() {
            self.health.rejected.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        match self.tx.try_send(Command::Observe(Box::new(observation))) {
            Ok(()) => {
                self.health.accepted.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(_) => {
                self.health.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }
    pub async fn call<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut Connection) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        if self.health.closed.load(Ordering::Acquire) {
            bail!("usage writer has shut down");
        }
        self.call_internal(f).await
    }
    async fn call_internal<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut Connection) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let health = self.health.clone();
        let state = self.snapshot.clone();
        self.tx
            .send(Command::Call(Box::new(move |conn| {
                let changes_before = conn.total_changes();
                let result = snapshot::tracked(conn, state.as_deref(), |conn| {
                    let mut result = f(conn);
                    if !conn.is_autocommit() {
                        let rollback = conn.execute_batch("ROLLBACK");
                        if result.is_ok() {
                            result = Err(anyhow!("usage call returned with an uncommitted transaction"));
                        }
                        if let Err(e) = rollback {
                            health.fail(&anyhow!(e));
                        }
                    }
                    result
                });
                if let Err(e) = &result {
                    if database_failure(e) {
                        health.fail(e);
                    }
                } else {
                    if conn.total_changes() > changes_before {
                        health.committed();
                    }
                }
                let _ = tx.send(result);
            })))
            .await
            .map_err(|_| anyhow!("usage writer stopped"))?;
        rx.await.context("usage writer dropped transaction reply")?
    }
    /// Close observation ingress, drain prior commands durably, mark this writer clean,
    /// then stop the writer and close its connection. Once this returns the store no longer
    /// touches the database file. Concurrent shutdown callers share the same acknowledged result.
    pub async fn shutdown(&self) -> Result<()> {
        let result = self
            .shutdown_result
            .get_or_init(|| async {
                {
                    let _gate = self.health.gate.write().unwrap();
                    self.health.closed.store(true, Ordering::Release);
                }
                let id = self.session_id.clone();
                let health = self.health.clone();
                let clean = self
                    .call_internal(move |conn| {
                        HealthCheckpoint::default().persist(conn, &id, &health)?;
                        conn.execute(
                            "UPDATE usage_writer_sessions SET clean=1,ended_at_ms=?2 WHERE id=?1",
                            params![id.as_str(), Utc::now().timestamp_millis()],
                        )?;
                        Ok(())
                    })
                    .await
                    .map_err(|e| e.to_string());
                // Close every kept reader and the sentinel before the writer closes, so
                // the writer's connection is the last one and checkpoints the WAL. Taking
                // every read slot first waits for reads in progress.
                {
                    let slots = self.read_slots.acquire_many(read::Pool::SIZE as u32).await;
                    self.readers.close();
                    if let Some(state) = &self.snapshot {
                        state.close();
                    }
                    drop(slots);
                }
                // Stop even when the clean mark failed: the connection must close either way.
                let (tx, rx) = oneshot::channel();
                let closed = match self.tx.send(Command::Stop(tx)).await {
                    Ok(()) => rx.await.unwrap_or_else(|_| Err("usage writer stopped before closing".into())),
                    Err(_) => Err("usage writer stopped".into()),
                };
                clean.and(closed)
            })
            .await;
        result.clone().map_err(|e| anyhow!(e))
    }
    #[cfg(test)]
    pub async fn flush(&self) -> Result<()> {
        self.call(|conn| {
            conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)")?;
            Ok(())
        })
        .await?;
        if let Some(e) = self.health.error.lock().unwrap().clone() {
            bail!("usage writer has reported data gaps: {e}");
        }
        Ok(())
    }
    pub fn health(&self) -> Value {
        let error = self.health.error.lock().unwrap().clone();
        let counters = self.health.counters();
        // Closed sessions describe past coverage. An unclosed one may still
        // have a concurrent writer, so keep its recovery warning active.
        let recovery = self.health.prior_unclosed > 0;
        let state = if self.tx.is_closed() || self.health.closed.load(Ordering::Acquire) {
            "stopped"
        } else if error.is_some() || counters.dropped > 0 || counters.rejected > 0 || counters.errors > 0 || recovery {
            "degraded"
        } else {
            "healthy"
        };
        json!({
            "state": state,
            "message": error,
            "session_id": self.session_id.as_str(),
            "historical_gap": {
                "dropped": self.health.historical_dropped,
                "rejected": self.health.historical_rejected,
                "writer_errors": self.health.historical_errors,
            },
            "last_gap_session_started_at_ms": self.health.last_gap_session_started_at_ms,
            "prior_unclosed_sessions": self.health.prior_unclosed,
            "recovery_warning": recovery.then_some("Previous unclosed writer sessions may represent concurrent writers or an unclean shutdown; queued observations may be missing."),
            "counter_scope": "dropped/rejected/writer_errors describe this writer; historical_gap describes earlier sessions; counters persist best effort between commands and on a one-second idle timer; busy transactions or disk failure can delay persistence",
            "queue_depth": self.tx.max_capacity() - self.tx.capacity(),
            "queue_capacity": self.tx.max_capacity(),
            "dropped": counters.dropped,
            "rejected": counters.rejected,
            "accepted": self.health.accepted.load(Ordering::Relaxed),
            "written": counters.written,
            "writer_errors": counters.errors,
            "last_commit_at_ms": counters.last_commit,
            "durability": "enqueued observations become durable at committed transaction; queued plus current batch are crash-loss bound",
        })
    }
    async fn read<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut Connection) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        read::run(self, f).await
    }
    /// Independent SQL reference and lifecycle diagnostics; never part of a production build.
    #[cfg(test)]
    pub async fn reference_summary(&self, q: Query) -> Result<Value> {
        self.read(move |conn| reference::summary(conn, &q)).await
    }
    /// Dashboard metrics share one exact WAL snapshot without the legacy source/lifecycle scans.
    pub async fn dashboard(&self, q: Query) -> Result<Value> {
        let state = self.snapshot.clone();
        self.read(move |conn| {
            snapshot::answer(
                conn,
                state.as_deref(),
                "dashboard",
                &q,
                |conn, sealed| dashboard::summary_sealed(conn, &q, sealed),
                |conn| dashboard::summary(conn, &q),
            )
        })
        .await
    }
    /// What was spent in [start, end) (ms, on 15-minute boundaries), counted as the
    /// dashboard counts it, handed to `f` on the reader's thread.
    pub(crate) async fn spent<F, R>(&self, start: i64, end: i64, f: F) -> Result<R>
    where
        F: FnOnce(Spent) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.read(move |conn| f(activity::spent(conn, start, end)?)).await
    }
    /// Optional cost comparisons read the saved rate cards only on demand.
    pub async fn cost_details(&self, q: Query) -> Result<Value> {
        self.read(move |conn| dashboard::cost_details(conn, &q)).await
    }
    /// Output speed per model and tier for the Usage page, read beside the dashboard.
    pub async fn speed(&self, q: Query) -> Result<Value> {
        let state = self.snapshot.clone();
        self.read(move |conn| {
            snapshot::answer(
                conn,
                state.as_deref(),
                "speed",
                &q,
                |conn, sealed| speed::read_sealed(conn, &q, sealed),
                |conn| speed::read(conn, &q),
            )
        })
        .await
    }
    #[cfg(test)]
    pub async fn speed_scan(&self, q: Query) -> Result<Value> {
        self.read(move |conn| speed::read_scan(conn, &q)).await
    }
    /// Claude Code entrypoints for the Usage page, read beside the dashboard.
    pub async fn entrypoints(&self, q: Query) -> Result<Value> {
        let state = self.snapshot.clone();
        self.read(move |conn| {
            snapshot::answer(
                conn,
                state.as_deref(),
                "entrypoints",
                &q,
                |conn, sealed| dashboard::entrypoints_sealed(conn, &q, sealed),
                |conn| dashboard::entrypoints(conn, &q),
            )
        })
        .await
    }
    #[cfg(test)]
    pub async fn entrypoints_scan(&self, q: Query) -> Result<Value> {
        self.read(move |conn| dashboard::entrypoints_scan(conn, &q)).await
    }
    #[cfg(test)]
    pub async fn dashboard_scan(&self, q: Query) -> Result<Value> {
        self.read(move |conn| dashboard::summary_scan(conn, &q)).await
    }
    pub async fn details(&self, q: Query) -> Result<Value> {
        let state = self.snapshot.clone();
        self.read(move |conn| details(conn, state.as_deref(), &q, false).map(|page| page.value)).await
    }
    /// The observations page ready to serialize: the same JSON as `details`, with
    /// each record's pricing snapshot written as stored instead of parsed per row.
    pub async fn details_page(&self, q: Query) -> Result<DetailsPage> {
        let state = self.snapshot.clone();
        self.read(move |conn| details(conn, state.as_deref(), &q, true)).await
    }
    /// The observations page as CSV: the export's 19 columns straight from SQLite,
    /// the same rows, order and text as the CSV made from `details`.
    pub async fn export_csv(&self, q: Query) -> Result<String> {
        self.read(move |conn| export_csv(conn, &q)).await
    }
    /// Deletes everything before `before_ms`, kept totals included: an explicit
    /// deletion, unlike retention, which keeps the totals of the records it deletes.
    pub async fn purge(&self, before_ms: i64) -> Result<Value> {
        self.call(move |conn| purge_conn(conn, before_ms, false)).await
    }
}
fn migrate(conn: &mut Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let application_id: i64 = conn.pragma_query_value(None, "application_id", |r| r.get(0))?;
    if application_id != 0 && application_id != APPLICATION_ID {
        bail!("database belongs to another application");
    }
    if version > 0 && application_id != APPLICATION_ID {
        bail!("versioned usage database has an invalid application identity");
    }
    if version > VERSION {
        bail!("usage database schema {version} is newer than supported {VERSION}");
    }
    if version == VERSION {
        rollup::ensure_entrypoints(conn)?;
        return speed::ensure(conn);
    }
    if version < 0 {
        bail!("unsupported usage database migration");
    }
    if version == 0 {
        let tables: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )?;
        if tables > 0 {
            bail!("refusing to initialize usage schema in a nonempty unversioned database");
        }
    }
    if version == 0 {
        // Only an empty database can choose incremental vacuum without rewriting itself;
        // existing ones switch when the compactor first vacuums them.
        conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
    }
    // Every step runs inside one transaction: 0→1→2→3→4→5.
    let tx = conn.transaction()?;
    if version < 1 {
        tx.execute_batch(&format!("CREATE TABLE usage_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
    INSERT INTO usage_meta VALUES('purge_before_ms','0');
    CREATE TABLE usage_observations(
      id INTEGER PRIMARY KEY,source TEXT NOT NULL,origin_id TEXT NOT NULL,source_event_id TEXT NOT NULL,
      fingerprint TEXT NOT NULL,canonical_key TEXT NOT NULL,association_key TEXT NOT NULL,trust_rank INTEGER NOT NULL,
      event_at_ms INTEGER NOT NULL,ingested_at_ms INTEGER NOT NULL,provider TEXT NOT NULL,model TEXT,account_id TEXT,client_id TEXT,
      logical_request_id TEXT,attempt_id TEXT,response_id TEXT,completeness TEXT NOT NULL,known_fields INTEGER NOT NULL,
      input INTEGER,cache_read INTEGER,cache_write INTEGER,write_5m INTEGER,write_1h INTEGER,output INTEGER,reasoning INTEGER,
      cost_nanos INTEGER,pricing_basis TEXT NOT NULL,catalogue_version TEXT NOT NULL,snapshot_json TEXT NOT NULL,payload TEXT NOT NULL,
      UNIQUE(source,origin_id,source_event_id,fingerprint));
    CREATE TABLE usage_suppressed(source TEXT NOT NULL,source_event_id TEXT NOT NULL,origin_id TEXT NOT NULL DEFAULT '',reason TEXT NOT NULL,PRIMARY KEY(source,source_event_id,origin_id));
    CREATE INDEX usage_event_time ON usage_observations(event_at_ms);
    CREATE INDEX usage_canonical ON usage_observations(canonical_key,trust_rank);
    CREATE INDEX usage_association ON usage_observations(association_key);
    CREATE INDEX usage_source_event ON usage_observations(source,source_event_id);
    CREATE INDEX usage_source_canonical ON usage_observations(source,canonical_key,trust_rank);
    CREATE INDEX usage_filters ON usage_observations(provider,model,account_id,client_id,event_at_ms);
    CREATE TABLE usage_entries AS SELECT {LEGACY_ENTRY_COLUMNS} FROM usage_observations WHERE 0;
    CREATE UNIQUE INDEX usage_entries_key ON usage_entries(canonical_key);
    CREATE INDEX usage_entries_event_time ON usage_entries(event_at_ms);
    CREATE INDEX usage_entries_filters ON usage_entries(provider,model,account_id,client_id,event_at_ms);
    CREATE TABLE usage_source_entries AS SELECT {LEGACY_ENTRY_COLUMNS} FROM usage_observations WHERE 0;
    CREATE UNIQUE INDEX usage_source_entries_key ON usage_source_entries(source,canonical_key);
    CREATE INDEX usage_source_entries_event_time ON usage_source_entries(event_at_ms);
    CREATE INDEX usage_source_entries_filters ON usage_source_entries(provider,model,account_id,client_id,event_at_ms);
    PRAGMA user_version=1; PRAGMA application_id=1179996997;"))?;
    }
    if version < 2 {
        tx.execute_batch(WRITER_SESSIONS_SCHEMA)?;
    }
    if version < 3 {
        // Combined accounting drops imported copies of proxy responses by association key.
        tx.execute_batch("CREATE INDEX usage_entries_association ON usage_entries(association_key,source);")?;
    }
    if version < 5 {
        upgrade_cache_lifetimes(&tx, version >= 4)?;
    }
    if version < 4 {
        upgrade_to_4(&tx)?;
    }
    tx.pragma_update(None, "user_version", VERSION)?;
    tx.commit()?;
    rollup::ensure_entrypoints(conn)?;
    speed::ensure(conn)
}

/// Schema 4: compressed documents (see `codec`), the pricing flag lifted out of the
/// snapshot so SQL never parses it, rollups that keep the Usage page's reads
/// independent of row count (see `rollup`), and a partial index for imported entries.
/// The per-source winner copy is dropped: only the retired summary endpoint read it.
/// So are three indexes no query uses (every range query names the timestamp index).
/// `usage downgrade` reverses all of this for releases before 0.6.
fn upgrade_to_4(tx: &Connection) -> Result<()> {
    tx.execute_batch(
        "ALTER TABLE usage_observations ADD COLUMN pricing_partial INTEGER;
         CREATE TABLE usage_dictionaries(id INTEGER PRIMARY KEY,created_at_ms INTEGER NOT NULL,trained_through_id INTEGER NOT NULL,samples INTEGER NOT NULL,dictionary BLOB NOT NULL);
         DROP TABLE usage_source_entries;
         DROP INDEX usage_source_canonical;
         DROP INDEX usage_filters;
         DROP INDEX usage_entries_filters;
         CREATE INDEX usage_entries_imported ON usage_entries(event_at_ms) WHERE source<>'proxy';",
    )?;
    rollup::create(tx)?;
    codec::ensure_database_id(tx)?;
    Ok(())
}

/// Schema 5 adds independent OpenAI lifetime subsets. Existing observations and
/// snapshots stay untouched: older captures contain no trustworthy TTL evidence.
fn upgrade_cache_lifetimes(tx: &Connection, rebuild_rollups: bool) -> Result<()> {
    tx.execute_batch(
        "ALTER TABLE usage_observations ADD COLUMN write_30m INTEGER;
         ALTER TABLE usage_observations ADD COLUMN write_12h INTEGER;
         ALTER TABLE usage_entries ADD COLUMN write_30m INTEGER;
         ALTER TABLE usage_entries ADD COLUMN write_12h INTEGER;",
    )?;
    if rebuild_rollups {
        for trigger in rollup::TRIGGERS {
            tx.execute_batch(&format!("DROP TRIGGER IF EXISTS {trigger};"))?;
        }
        tx.execute_batch("DROP TABLE usage_rollup; DROP TABLE usage_facets;")?;
        rollup::create(tx)?;
    }
    Ok(())
}

/// Keep the existing index name and schema version: older binaries can still
/// read this layout, including queries that explicitly name the timestamp index.
/// The extra scalar columns let facets filter and deduplicate without fetching
/// every observation's much larger payload/pricing pages.
fn upgrade_dashboard_index(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let partial: Option<bool> = tx
        .query_row(
            "SELECT partial FROM pragma_index_list('usage_observations') WHERE name='usage_event_time'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let columns = tx
        .prepare("PRAGMA index_info(usage_event_time)")?
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if partial != Some(false) {
        bail!("usage timestamp index is missing or has an unexpected shape");
    }
    if columns == ["event_at_ms", "provider", "model", "account_id", "client_id", "origin_id", "source"] {
        tx.commit()?;
        return Ok(());
    }
    if columns != ["event_at_ms"] {
        bail!("usage timestamp index has an unexpected shape");
    }
    // Both statements run in one transaction. A failed build restores
    // the previous index, preserving the journal and rollback compatibility.
    tx.execute_batch(
        "DROP INDEX usage_event_time;
         CREATE INDEX usage_event_time ON usage_observations(event_at_ms,provider,model,account_id,client_id,origin_id,source);",
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
#[path = "store/compact_tests.rs"]
mod compact_tests;
#[cfg(test)]
#[path = "store/index_tests.rs"]
mod index_tests;
#[cfg(test)]
#[path = "store/optimization_tests.rs"]
mod optimization_tests;

#[cfg(test)]
#[path = "store/snapshot_parity_tests.rs"]
mod snapshot_parity_tests;

fn association_key(o: &Observation) -> String {
    if let Some(id) = o.response_id.as_ref().filter(|s| !s.is_empty()) {
        return serde_json::to_string(&("response", &o.provider, id)).unwrap();
    }
    // Stable native event identities are scoped to their source namespace. Parser must
    // incorporate session/response identity into source_event_id for weaker formats.
    serde_json::to_string(&("event", &o.provider, &o.source, &o.source_event_id)).unwrap()
}
fn canonical_key(o: &Observation) -> String {
    canonical_key_of(o, association_key(o))
}
/// The canonical key built on an already computed association key.
fn canonical_key_of(o: &Observation, base: String) -> String {
    if o.source == "proxy"
        && o.response_id.is_some()
        && let Some(account) = &o.account_id
    {
        return serde_json::to_string(&("account_response", base, account)).unwrap();
    }
    base
}
/// Reselect the accounting entry for one canonical group. Delete-then-insert (not
/// REPLACE, which skips delete triggers) keeps the rollups exact, and a group whose
/// every observation is gone or suppressed is left without an entry.
pub(super) fn rebuild_entries(conn: &Connection, key: &str) -> Result<()> {
    conn.prepare_cached("DELETE FROM usage_entries WHERE canonical_key=?1")?.execute([key])?;
    conn.prepare_cached(&ENTRY_REBUILD_SQL)?.execute([key])?;
    Ok(())
}
/// Chooses the winning record of one canonical key as its entry.
static ENTRY_REBUILD_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "INSERT INTO usage_entries SELECT {ENTRY_COLUMNS} FROM usage_observations INDEXED BY usage_canonical WHERE canonical_key=?1 AND NOT EXISTS(SELECT 1 FROM usage_suppressed s WHERE s.source=usage_observations.source AND s.source_event_id=usage_observations.source_event_id AND (s.origin_id='' OR s.origin_id=usage_observations.origin_id)) ORDER BY {WINNER_ORDER} LIMIT 1"
    )
});
/// A new group's only record as its entry: with no entry yet and nothing suppressed,
/// the record just stored is the group's only candidate, which the rebuild would pick.
static ENTRY_FIRST_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!("INSERT INTO usage_entries SELECT {ENTRY_COLUMNS} FROM usage_observations WHERE id=?1")
});
/// A group's entry, if it has one: its time, whether it is a proxy entry, and its response.
fn entry_of(conn: &Connection, key: &str) -> Result<Option<(i64, bool, String)>> {
    Ok(conn
        .prepare_cached("SELECT event_at_ms,source='proxy',association_key FROM usage_entries WHERE canonical_key=?1")?
        .query_row([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?)
}
/// The earliest time a change to this entry can show in the sealed past: its own time,
/// and for a proxy entry the earliest import whose match it decides.
fn entry_reach(conn: &Connection, entry: &(i64, bool, String)) -> Result<i64> {
    let (at, proxy, association) = entry;
    if !proxy {
        return Ok(*at);
    }
    let import: Option<i64> = conn
        .prepare_cached(
            "SELECT MIN(event_at_ms) FROM usage_entries INDEXED BY usage_entries_association WHERE association_key=?1 AND source<>'proxy'",
        )?
        .query_row([association], |r| r.get(0))?;
    Ok(import.map_or(*at, |import| import.min(*at)))
}
/// The stored payload with `ingested_at_ms` zeroed: the text the fingerprint hashes,
/// identical to serializing a copy with that field zeroed. None if it can't be found.
fn fingerprint_text(payload: &str) -> Option<String> {
    // Keys follow a comma and an unescaped quote; inside a string a quote is escaped.
    const KEY: &str = ",\"ingested_at_ms\":";
    let at = payload.find(KEY)? + KEY.len();
    let digits = payload[at..].find(|c: char| !(c.is_ascii_digit() || c == '-'))?;
    Some(format!("{}0{}", &payload[..at], &payload[at + digits..]))
}
/// Copies the usage database to `to`, a new private file, with SQLite's online backup:
/// safe while Fusebox is writing, and checked before it is called done.
pub fn backup(database: &Path, to: &Path) -> Result<()> {
    let rows = backup_file(database, to)?;
    println!("Backed up {} ({rows} observations) to {}", database.display(), to.display());
    Ok(())
}

fn backup_file(database: &Path, to: &Path) -> Result<u64> {
    ensure!(database.is_file(), "there is no usage database at {}", database.display());
    {
        // Created first and private, so the copy is never readable by others.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(to).with_context(|| format!("{} exists or can't be created; choose a new file", to.display()))?;
    }
    let result = (|| -> Result<u64> {
        let source = Connection::open(database)?;
        source.busy_timeout(std::time::Duration::from_secs(10))?;
        let mut copy = Connection::open(to)?;
        rusqlite::backup::Backup::new(&source, &mut copy)?.run_to_completion(
            256,
            std::time::Duration::from_millis(20),
            None,
        )?;
        let check: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        ensure!(check == "ok", "the copy failed its integrity check: {check}");
        Ok(copy.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0))?)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(to);
    }
    result
}

/// Retry recoverable unpriced estimates and identified bundled pricing errors.
/// Cache writes are corrected only when the stored observation proves its TTL.
/// Every revision preserves its previous snapshot in the same transaction as rollups.
pub fn reprice(conn: &mut Connection) -> Result<u64> {
    reprice_mode(conn, false, 0)
}

/// Explicitly refresh saved estimates; ordinary startup preserves established prices.
pub fn reprice_all(conn: &mut Connection) -> Result<u64> {
    reprice_mode(conn, true, 0)
}

/// Raise when `reprice_mode`'s choice of records or `Catalogue::price` changes.
const REPRICE_RULES: &str = "2";

/// `reprice` at startup, without rereading records it already checked. A record
/// checked once only changes its answer when the catalogue, the repair rules or the
/// pricing code change, or when another writer touched the database: the mark in
/// `reprice_checked` names all four (the last by this writer's session, which must
/// still be the newest one), and anything else rereads every record. Records this
/// writer stores later are priced with the same catalogue and code.
fn reprice_startup(conn: &mut Connection, migrated: bool, session: &str) -> Result<u64> {
    let raw: String = conn.query_row("SELECT value FROM usage_meta WHERE key='catalogue'", [], |r| r.get(0))?;
    let identity =
        hex::encode(Sha256::digest(format!("{raw}\0{REPRICE_RULES}\0{}", env!("FUSEBOX_VERSION")).as_bytes()));
    // Every writer adds its session before it writes; ours comes right after this
    // mark. A start that stops before adding it leaves the mark naming nobody.
    let newest: Option<String> = conn
        .query_row("SELECT id FROM usage_writer_sessions ORDER BY rowid DESC LIMIT 1", [], |r| r.get(0))
        .optional()?;
    let saved: Option<String> =
        conn.query_row("SELECT value FROM usage_meta WHERE key='reprice_checked'", [], |r| r.get(0)).optional()?;
    let from = saved
        .as_deref()
        .and_then(|mark| {
            let mut parts = mark.split(':');
            let (id, marked, checked) = (parts.next()?, parts.next()?, parts.next()?);
            // Only the writer that saved the mark has run since.
            (id == identity && parts.next().is_none() && newest.as_deref() == Some(marked))
                .then(|| checked.parse::<i64>().ok())
                .flatten()
        })
        .filter(|_| !migrated)
        .unwrap_or(0);
    let through: i64 = conn.query_row("SELECT COALESCE(MAX(id),0) FROM usage_observations", [], |r| r.get(0))?;
    let repriced = reprice_mode(conn, false, from)?;
    conn.execute(
        "INSERT INTO usage_meta(key,value) VALUES('reprice_checked',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [format!("{identity}:{session}:{through}")],
    )?;
    Ok(repriced)
}

fn reprice_mode(conn: &mut Connection, all: bool, from: i64) -> Result<u64> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS usage_price_revisions(
        id INTEGER PRIMARY KEY,observation_id INTEGER NOT NULL REFERENCES usage_observations(id) ON DELETE CASCADE,
        changed_at_ms INTEGER NOT NULL,reason TEXT NOT NULL,previous_cost_nanos INTEGER,
        previous_catalogue_version TEXT NOT NULL,previous_snapshot TEXT NOT NULL,
        catalogue_version TEXT NOT NULL,cost_nanos INTEGER);
        CREATE INDEX IF NOT EXISTS usage_price_revisions_observation ON usage_price_revisions(observation_id,id);",
    )?;
    let raw: String = conn.query_row("SELECT value FROM usage_meta WHERE key='catalogue'", [], |r| r.get(0))?;
    let catalogue: Catalogue = serde_json::from_str(&raw)?;
    let (mut cursor, mut repriced) = (from, 0_u64);
    loop {
        // Take the write lock first: a read that later upgrades fails at once (SQLITE_BUSY_SNAPSHOT)
        // when another connection wrote in between, where waiting for the lock just works.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.prepare("SELECT id,payload,canonical_key,pricing_basis,cost_nanos,snapshot_json,catalogue_version
            FROM usage_observations WHERE id>?1 AND (
              (cost_nanos IS NULL AND REPLACE(pricing_basis,'local_override:','') IN
                ('outside_effective_period','unsupported_inference_region','unknown_model','unsupported_service_tier',
                 'unsupported_service_tier_context','unsupported_regional_model','unsupported_rate_or_overflow',
                 'unknown_cache_write_ttl'))
              OR (model='claude-sonnet-5-5' AND catalogue_version='2026-10-07.3' AND cache_read>0 AND cost_nanos IS NOT NULL)
              OR (provider='openai' AND cache_write>0 AND (write_30m IS NOT NULL OR write_12h IS NOT NULL)
                AND (cost_nanos IS NULL OR catalogue_version='2026-10-18.1'))
              OR (?2 AND catalogue_version<>?3))
            ORDER BY id LIMIT 2000")?.query_map(params![cursor, all, catalogue.version], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, rusqlite::types::Value>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,r.get::<_,Option<i64>>(4)?,r.get::<_,rusqlite::types::Value>(5)?,r.get::<_,String>(6)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let Some(last) = rows.last() else { break };
        cursor = last.0;
        let mut documents = Documents::new(&tx)?;
        let mut decoder = codec::Decoder::new(&tx);
        let mut groups = BTreeSet::new();
        for (id, payload, key, basis, old_cost, old_snapshot, old_catalogue) in rows {
            // Payloads written by an incompatible build stay as stored rather than guessed.
            let Ok(payload) = decoder.decode((&payload).into()) else { continue };
            let Ok(o) = serde_json::from_str::<Observation>(&payload) else { continue };
            let old_snapshot = decoder.decode((&old_snapshot).into())?;
            let mut correction = "recoverable_unpriced_estimate";
            if old_cost.is_some() {
                let old: super::pricing::Snapshot = serde_json::from_str(&old_snapshot)?;
                if catalogue.local_override || old.local_override {
                    continue;
                }
                if all && old_catalogue != catalogue.version {
                    correction = "catalogue_refresh";
                } else if o.provider == "openai" {
                    let Some(rate) = old.rate else { continue };
                    // Old observations without TTL counts are not repairable.
                    if old_catalogue != "2026-10-18.1"
                        || rate.cache_write_nanos_per_token.is_none()
                        || rate.cache_write_30m_nanos_per_token.is_some()
                        || rate.cache_write_12h_nanos_per_token.is_some()
                        || o.tokens.write_30m.unwrap_or(0).checked_add(o.tokens.write_12h.unwrap_or(0))
                            != o.tokens.cache_write
                    {
                        continue;
                    }
                    correction = "openai_cache_write_lifetime_correction";
                } else {
                    let Some(rate) = old.rate else { continue };
                    if rate.cache_read_nanos_per_token != Some(200) {
                        continue;
                    }
                    correction = "sonnet_5_5_cache_read_correction";
                }
            }
            let snapshot = catalogue.price(&o);
            if snapshot.cost_nanos == old_cost
                && (old_cost.is_some() || snapshot.basis == basis)
                && !(all && old_cost.is_some() && old_catalogue != catalogue.version)
            {
                continue;
            }
            // A catalogue change must never remove an established price.
            if old_cost.is_some() && snapshot.cost_nanos.is_none() {
                continue;
            }
            tx.execute("INSERT INTO usage_price_revisions(observation_id,changed_at_ms,reason,previous_cost_nanos,previous_catalogue_version,previous_snapshot,catalogue_version,cost_nanos)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8)", params![id,Utc::now().timestamp_millis(),correction,old_cost,old_catalogue,old_snapshot,snapshot.catalogue_version,snapshot.cost_nanos])?;
            tx.execute("UPDATE usage_observations SET cost_nanos=?2,pricing_basis=?3,catalogue_version=?4,snapshot_json=?5,pricing_partial=?6 WHERE id=?1",params![id,snapshot.cost_nanos,snapshot.basis,snapshot.catalogue_version,documents.store(&serde_json::to_string(&snapshot)?)?,i64::from(snapshot.partial)])?;
            groups.insert(key);
            repriced += 1;
        }
        drop(decoder);
        for key in groups {
            rebuild_entries(&tx, &key)?;
        }
        tx.commit()?;
    }
    Ok(repriced)
}
/// Savepoint makes records + caller-owned checkpoint/outbox transactions atomic.
pub fn insert_batch(conn: &mut Connection, observations: &[Observation]) -> Result<Value> {
    insert_batch_with(conn, observations, None)
}
/// Bookkeeping written in a batch's transaction, given what it inserted and purged.
type BeforeCommit<'a> = Option<&'a mut dyn FnMut(&Connection, u64, u64) -> Result<()>>;
fn insert_batch_with(
    conn: &mut Connection,
    observations: &[Observation],
    before_commit: BeforeCommit<'_>,
) -> Result<Value> {
    snapshot::excused(conn, |conn| insert_observations(conn, observations, before_commit))
}
/// Also returns the earliest time the batch touched (see `snapshot`).
fn insert_observations(
    conn: &mut Connection,
    observations: &[Observation],
    before_commit: BeforeCommit<'_>,
) -> Result<(Value, Option<i64>)> {
    if observations.len() > 10_000 {
        bail!("usage insertion batch exceeds 10000");
    }
    for o in observations {
        o.validate().map_err(|e| anyhow!(e))?;
    }
    if observations.is_empty() {
        return Ok((json!({"inserted":0,"duplicates":0,"purged":0}), None));
    }
    let raw: String = conn.query_row("SELECT value FROM usage_meta WHERE key='catalogue'", [], |r| r.get(0))?;
    let catalogue: Catalogue = serde_json::from_str(&raw)?;
    let watermark = history::floor(conn)?;
    // Records of responses already kept as totals are purged too; see `history`.
    let kept = history::kept_responses(conn, watermark, observations)?;
    // A new group's first record becomes its entry directly unless suppression could
    // exclude it: proxy records are never suppressed.
    let suppressing: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM usage_suppressed)", [], |r| r.get(0))?;
    // Read before the savepoint: its first statement must be the write, or a commit
    // by another connection in between turns the upgrade into SQLITE_BUSY_SNAPSHOT.
    let mut documents = Documents::new(conn)?;
    let tx = conn.savepoint()?;
    let mut changed_groups = BTreeSet::new();
    let mut inserted = 0;
    let mut duplicates = 0;
    let mut purged = 0;
    let mut earliest: Option<i64> = None;
    let mut reach = |at: i64| earliest = Some(earliest.map_or(at, |e: i64| e.min(at)));
    for (i, o) in observations.iter().enumerate() {
        if o.event_at_ms < watermark || kept.contains(&i) {
            purged += 1;
            continue;
        }
        let payload = serde_json::to_string(o)?;
        let normalized_payload = match fingerprint_text(&payload) {
            Some(text) => text,
            None => {
                let mut normalized = o.clone();
                normalized.ingested_at_ms = 0;
                serde_json::to_string(&normalized)?
            }
        };
        let fingerprint = hex::encode(Sha256::digest(normalized_payload.as_bytes()));
        let snapshot = catalogue.price(o);
        let tokens = &o.tokens;
        let known =
            [tokens.input, tokens.cache_read, tokens.cache_write, tokens.output].iter().filter(|v| v.is_some()).count();
        let rank = if o.source == "proxy" {
            0
        } else if o.origin_id == "local" {
            1
        } else {
            2
        };
        let association = association_key(o);
        let canonical = canonical_key_of(o, association.clone());
        let changed=tx.prepare_cached("INSERT OR IGNORE INTO usage_observations(source,origin_id,source_event_id,fingerprint,canonical_key,association_key,trust_rank,event_at_ms,ingested_at_ms,provider,model,account_id,client_id,logical_request_id,attempt_id,response_id,completeness,known_fields,input,cache_read,cache_write,write_5m,write_1h,output,reasoning,cost_nanos,pricing_basis,catalogue_version,snapshot_json,payload,pricing_partial,write_30m,write_12h) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33)")?.execute(params![o.source,o.origin_id,o.source_event_id,fingerprint,canonical,association,rank,o.event_at_ms,Utc::now().timestamp_millis(),o.provider,o.actual_model.as_ref(),o.account_id,o.client_id,o.logical_request_id,o.attempt_id,o.response_id,o.completeness,known as i64,tokens.input,tokens.cache_read,tokens.cache_write,tokens.write_5m,tokens.write_1h,tokens.output,tokens.reasoning,snapshot.cost_nanos,snapshot.basis,snapshot.catalogue_version,documents.store(&serde_json::to_string(&snapshot)?)?,documents.store(&payload)?,i64::from(snapshot.partial),tokens.write_30m,tokens.write_12h])?;
        if changed > 0 {
            let id = tx.last_insert_rowid();
            reach(o.event_at_ms);
            // Before the entry is chosen: its triggers read the label and timing to roll them up.
            if let Some(entrypoint) = &o.entrypoint {
                tx.prepare_cached("INSERT INTO usage_entrypoints(id,entrypoint) VALUES(?1,?2)")?
                    .execute(params![id, entrypoint])?;
            }
            speed::record(&tx, id, o)?;
            if !changed_groups.contains(&canonical)
                && (o.source == "proxy" || !suppressing)
                && entry_of(&tx, &canonical)?.is_none()
            {
                tx.prepare_cached(&ENTRY_FIRST_SQL)?.execute([id])?;
                let entry = (o.event_at_ms, o.source == "proxy", association);
                reach(entry_reach(&tx, &entry)?);
            } else {
                changed_groups.insert(canonical);
            }
            inserted += 1;
        } else {
            duplicates += 1;
        }
    }
    for key in changed_groups {
        for entry in [entry_of(&tx, &key)?, {
            rebuild_entries(&tx, &key)?;
            entry_of(&tx, &key)?
        }]
        .into_iter()
        .flatten()
        {
            reach(entry_reach(&tx, &entry)?);
        }
    }
    drop(documents);
    if let Some(before_commit) = before_commit {
        before_commit(&tx, inserted, purged)?;
    }
    tx.commit()?;
    Ok((json!({"inserted":inserted,"duplicates":duplicates,"purged":purged}), earliest))
}
/// Preserve parser fallback audit records while excluding superseded usage from spend.
/// Native response records can supersede weaker cumulative fallback evidence atomically.
pub fn suppress_source_event(
    conn: &mut Connection,
    source: &str,
    source_event_id: &str,
    reason: &str,
) -> Result<Value> {
    if !matches!(source, "codex" | "claude_code" | "antigravity" | "t3_code") {
        bail!("only native fallback observations may be suppressed");
    }
    super::types::valid_label(source_event_id).map_err(|e| anyhow!(e))?;
    super::types::valid_label(reason).map_err(|e| anyhow!(e))?;
    suppress_origin_event(conn, source, source_event_id, "", reason)
}
pub fn suppress_origin_event(
    conn: &mut Connection,
    source: &str,
    source_event_id: &str,
    origin: &str,
    reason: &str,
) -> Result<Value> {
    if !matches!(source, "codex" | "claude_code" | "antigravity" | "t3_code") {
        bail!("only native fallback observations may be suppressed");
    }
    for label in [source_event_id, origin, reason] {
        super::types::valid_label(label).map_err(|e| anyhow!(e))?;
    }
    let tx = conn.savepoint()?;
    tx.execute("INSERT INTO usage_suppressed(source,source_event_id,origin_id,reason) VALUES(?1,?2,?3,?4) ON CONFLICT(source,source_event_id,origin_id) DO UPDATE SET reason=excluded.reason",params![source,source_event_id,origin,reason])?;
    let keys = {
        let mut statement =
            tx.prepare("SELECT DISTINCT canonical_key FROM usage_observations WHERE source=?1 AND source_event_id=?2")?;
        statement
            .query_map(params![source, source_event_id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for key in &keys {
        rebuild_entries(&tx, key)?;
    }
    tx.commit()?;
    Ok(json!({"suppressed_groups":keys.len()}))
}
pub(super) struct PurgeResult {
    pub deleted: usize,
    pub purge_before_ms: i64,
}

/// Deletes the records before `before_ms`. Retention keeps their totals
/// (`keep_totals`); an explicit purge deletes the kept totals before then too.
fn purge_conn(conn: &mut Connection, before_ms: i64, keep_totals: bool) -> Result<Value> {
    let tx = conn.savepoint()?;
    let result = purge_tx(&tx, before_ms, keep_totals)?;
    tx.commit()?;
    Ok(json!({"deleted": result.deleted, "purge_before_ms": result.purge_before_ms}))
}

#[cfg(test)]
pub(crate) fn retain_before(conn: &mut Connection, before_ms: i64) -> Result<Value> {
    purge_conn(conn, before_ms, true)
}

pub(super) fn purge_tx(tx: &Connection, before_ms: i64, keep_totals: bool) -> Result<PurgeResult> {
    if before_ms < 0 || before_ms > Utc::now().timestamp_millis() + 86_400_000 {
        bail!("purge timestamp out of bounds");
    }
    requests::purge(tx, before_ms)?;
    let keeping = if keep_totals { history::stage(tx, before_ms)? } else { history::forget(tx, before_ms)? };
    let mut affected = Vec::new();
    {
        let mut statement = tx.prepare("SELECT canonical_key FROM usage_entries WHERE event_at_ms<?1")?;
        let rows = statement.query_map([before_ms], |r| r.get::<_, String>(0))?;
        for row in rows {
            affected.push(row?);
        }
    }
    // Entries go first, while their entrypoints and timings are still there for the rollup triggers.
    tx.execute("DELETE FROM usage_entries WHERE event_at_ms<?1", [before_ms])?;
    for table in ["usage_entrypoints", "usage_timings"] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE id IN (SELECT id FROM usage_observations INDEXED BY usage_event_time WHERE event_at_ms<?1)"),
            [before_ms],
        )?;
    }
    let deleted = tx.execute("DELETE FROM usage_observations WHERE event_at_ms<?1", [before_ms])?;
    if tx.query_row("SELECT EXISTS(SELECT 1 FROM usage_suppressed)", [], |r| r.get::<_, bool>(0))? {
        tx.execute("DELETE FROM usage_suppressed WHERE NOT EXISTS(SELECT 1 FROM usage_observations o WHERE o.source=usage_suppressed.source AND o.source_event_id=usage_suppressed.source_event_id)",[])?;
    }
    for key in affected {
        rebuild_entries(tx, &key)?;
    }
    if keeping {
        history::seal(tx, before_ms)?;
    }
    tx.execute(
        "UPDATE usage_meta SET value=CAST(MAX(CAST(value AS INTEGER),?1) AS TEXT) WHERE key='purge_before_ms'",
        [before_ms],
    )?;
    let watermark: i64 =
        tx.query_row("SELECT CAST(value AS INTEGER) FROM usage_meta WHERE key='purge_before_ms'", [], |r| r.get(0))?;
    Ok(PurgeResult { deleted, purge_before_ms: watermark })
}

struct Range {
    start: i64,
    end: i64,
    tz: Zone,
}
fn boundary(value: &str, tz: &Zone) -> Result<i64> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Ok(dt.timestamp_millis());
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").context("range must be RFC3339 or local YYYY-MM-DD")?;
    match tz.midnight(date) {
        LocalResult::Single(v) => Ok(v),
        LocalResult::Ambiguous(a, b) => Ok(a.min(b)),
        LocalResult::None => bail!("local midnight does not exist in selected timezone; use RFC3339"),
    }
}
fn range(q: &Query) -> Result<Range> {
    let tz = Zone::parse(q.timezone.as_deref().unwrap_or("UTC")).context("invalid IANA timezone")?;
    let today = tz.local(Utc::now()).context("invalid IANA timezone")?.date();
    let start = q
        .start
        .as_deref()
        .map(|v| boundary(v, &tz))
        .transpose()?
        .unwrap_or(boundary(&(today - chrono::Duration::days(29)).to_string(), &tz)?);
    let end = q
        .end
        .as_deref()
        .map(|v| boundary(v, &tz))
        .transpose()?
        .unwrap_or(boundary(&(today + chrono::Duration::days(1)).to_string(), &tz)?);
    if end <= start || end.saturating_sub(start) > MAX_QUERY_DAYS * 86_400_000 {
        bail!("range must be positive and no longer than 3660 days");
    }
    if q.group_by
        .as_deref()
        .is_some_and(|s| !matches!(s, "day" | "source" | "provider" | "model" | "account" | "client"))
    {
        bail!("unsupported group_by");
    }
    if q.view.as_deref().is_some_and(|s| !matches!(s, "combined" | "raw")) {
        bail!("unsupported view");
    }
    if q.stack.as_deref().is_some_and(|s| !matches!(s, "provider" | "model")) {
        bail!("unsupported stack");
    }
    for s in [&q.provider, &q.model, &q.account, &q.client, &q.entrypoint, &q.source].into_iter().flatten() {
        super::types::valid_label(s).map_err(|e| anyhow!(e))?;
    }
    Ok(Range { start, end, tz })
}
fn dimension(column: &str, alias: &str) -> String {
    if column == "client_id" {
        format!("COALESCE({alias}.client_id,CASE WHEN {alias}.origin_id LIKE 'collector:%' THEN {alias}.origin_id END)")
    } else {
        format!("{alias}.{column}")
    }
}
/// Combined accounting: one entry per provider response. An imported entry is dropped when
/// any proxy entry shares its association key, even outside the range, so the trusted
/// proxy evidence wins and a pair split across local midnight still counts once.
fn combined(conn: &Connection, where_sql: &str) -> Result<String> {
    Ok(format!("{where_sql} AND (o.source='proxy' OR NOT {})", history::proxy_matched(conn, "o")?))
}
/// Labels belong to one reader's SQLite snapshot. Cache missing collectors too,
/// but retain nothing between requests so enrollment and renames stay visible.
#[derive(Default)]
struct CollectorLabels {
    table_exists: Option<bool>,
    labels: HashMap<String, Option<String>>,
}
impl CollectorLabels {
    fn get(&mut self, conn: &Connection, origin: &str) -> Result<Option<&str>> {
        let Some(id) = origin.strip_prefix("collector:") else { return Ok(None) };
        let exists = match self.table_exists {
            Some(exists) => exists,
            None => {
                let exists = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='usage_collectors')",
                    [],
                    |r| r.get(0),
                )?;
                self.table_exists = Some(exists);
                exists
            }
        };
        if !exists {
            return Ok(None);
        }
        if !self.labels.contains_key(id) {
            let label =
                conn.query_row("SELECT label FROM usage_collectors WHERE id=?1", [id], |r| r.get(0)).optional()?;
            self.labels.insert(id.into(), label);
        }
        Ok(self.labels.get(id).and_then(Option::as_deref))
    }
}

// The previous implementation remains an independent test/reference oracle.
#[cfg(test)]
fn collector_label(conn: &Connection, origin: &str) -> Result<Option<String>> {
    let Some(id) = origin.strip_prefix("collector:") else { return Ok(None) };
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='usage_collectors')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    Ok(conn.query_row("SELECT label FROM usage_collectors WHERE id=?1", [id], |r| r.get(0)).optional()?)
}
fn filter(q: &Query, r: &Range, alias: &str) -> (String, Vec<SqlValue>) {
    let mut sql = format!("{alias}.event_at_ms>=? AND {alias}.event_at_ms<?");
    let mut values = vec![r.start.into(), r.end.into()];
    for (column, value) in [
        ("provider", &q.provider),
        ("model", &q.model),
        ("account_id", &q.account),
        ("client_id", &q.client),
        ("source", &q.source),
    ] {
        if let Some(value) = value {
            sql.push_str(&format!(" AND {}=?", dimension(column, alias)));
            values.push(value.clone().into());
        }
    }
    // Entries and observations share the observation id the label is kept under.
    if let Some(entrypoint) = &q.entrypoint {
        sql.push_str(&format!(
            " AND EXISTS(SELECT 1 FROM usage_entrypoints x WHERE x.id={alias}.id AND x.entrypoint=?)"
        ));
        values.push(entrypoint.clone().into());
    }
    (sql, values)
}
/// The rows one observations page selects: raw records, or entries joined back to
/// their record (`x`) for the combined view.
struct Page {
    table: &'static str,
    join: &'static str,
    x: &'static str,
    where_sql: String,
    values: Vec<SqlValue>,
    limit: u32,
    offset: u32,
    combined: bool,
}
fn page(conn: &Connection, q: &Query) -> Result<Page> {
    let r = range(q)?;
    let (where_sql, values) = filter(q, &r, "o");
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let offset = q.offset.unwrap_or(0);
    if offset > 1_000_000 {
        bail!("offset exceeds pagination bound");
    }
    // Combined rows are accounting entries joined back to their stored observation.
    Ok(if q.view.as_deref() == Some("combined") {
        Page {
            table: "usage_entries o INDEXED BY usage_entries_event_time",
            join: " JOIN usage_observations x ON x.id=o.id",
            x: "x",
            where_sql: combined(conn, &where_sql)?,
            values,
            limit,
            offset,
            combined: true,
        }
    } else {
        Page {
            table: "usage_observations o INDEXED BY usage_event_time",
            join: "",
            x: "o",
            where_sql,
            values,
            limit,
            offset,
            combined: false,
        }
    })
}
/// `?,?,…` for `n` values.
fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}
type DetailRow = (i64, SqlValue, Option<i64>, String, SqlValue, String, i64, bool, String);
/// An observations page: `value` is what `details` returns, except that with
/// `snapshots` each item's `pricing_snapshot` is a placeholder for the JSON text there.
pub struct DetailsPage {
    pub value: Value,
    /// Per item, its pricing snapshot as serde_json writes it; empty when `value` holds them.
    snapshots: Vec<Arc<str>>,
}
impl DetailsPage {
    /// The page as JSON: exactly `serde_json::to_vec` of the page `details` returns
    /// (after the same changes to `value`), without parsing each pricing snapshot.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        let items = self.value.get("items").and_then(Value::as_array);
        let (Value::Object(top), Some(items)) = (&self.value, items) else {
            return Ok(serde_json::to_vec(&self.value)?);
        };
        if items.len() != self.snapshots.len() || items.iter().any(|item| !item.is_object()) {
            return Ok(serde_json::to_vec(&self.value)?);
        }
        let mut out = Vec::with_capacity(4096 + items.len() * 2048);
        out.push(b'{');
        for (i, (key, value)) in top.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            serde_json::to_writer(&mut out, key)?;
            out.push(b':');
            if key != "items" {
                serde_json::to_writer(&mut out, value)?;
                continue;
            }
            out.push(b'[');
            for (j, (item, snapshot)) in items.iter().zip(&self.snapshots).enumerate() {
                if j > 0 {
                    out.push(b',');
                }
                let Value::Object(fields) = item else { unreachable!("checked above") };
                out.push(b'{');
                for (k, (name, field)) in fields.iter().enumerate() {
                    if k > 0 {
                        out.push(b',');
                    }
                    serde_json::to_writer(&mut out, name)?;
                    out.push(b':');
                    if name == "pricing_snapshot" {
                        out.extend_from_slice(snapshot.as_bytes());
                    } else {
                        serde_json::to_writer(&mut out, field)?;
                    }
                }
                out.push(b'}');
            }
            out.push(b']');
        }
        out.push(b'}');
        Ok(out)
    }
}
/// The page's `total`: `SELECT COUNT(*)` of its rows. Whole buckets of the sealed past
/// are counted from the snapshot (the facets rollup counts every stored record, the
/// rollups every proxy entry, and the snapshot knows which imports a proxy entry
/// matched); only the partial bucket at the start and everything after the sealed
/// past are counted in SQLite. A raw page filtered by entrypoint is counted in SQLite.
fn details_total(conn: &Connection, sealed: Option<&snapshot::Sealed>, q: &Query, p: &Page) -> Result<i64> {
    let count = |where_sql: &str, values: &[SqlValue]| -> Result<i64> {
        Ok(conn.query_row(
            &format!("SELECT COUNT(*) FROM {} WHERE {where_sql}", p.table),
            rusqlite::params_from_iter(values),
            |row| row.get(0),
        )?)
    };
    let r = range(q)?;
    let split = sealed.filter(|_| p.combined || q.entrypoint.is_none()).and_then(|sealed| {
        let (first, last) = rollup::whole_buckets(r.start, r.end)?;
        let end = last.min(sealed.cutoff);
        (first < end).then_some((sealed, first, end))
    });
    let Some((sealed, first, end)) = split else { return count(&p.where_sql, &p.values) };
    let want = sealed.filters(q);
    let mut total = if p.combined {
        sealed.count_combined(&want, q.entrypoint.is_some(), first, end)?
    } else {
        sealed.count_raw(&want, first, end)?
    };
    for (low, high) in [(r.start, first * rollup::BUCKET_MS), (end * rollup::BUCKET_MS, r.end)] {
        if low < high {
            let (sql, values) = filter(q, &Range { start: low, end: high, tz: r.tz.clone() }, "o");
            let sql = if p.combined { combined(conn, &sql)? } else { sql };
            total += count(&sql, &values)?;
        }
    }
    Ok(total)
}
fn details(conn: &mut Connection, state: Option<&snapshot::State>, q: &Query, raw: bool) -> Result<DetailsPage> {
    // The snapshot first: building one restarts this read's transaction.
    let sealed = match state {
        Some(state) if range(q).is_ok() => state.usable(conn)?,
        _ => None,
    };
    let p = page(conn, q)?;
    let total = details_total(conn, sealed.as_deref(), q, &p)?;
    drop(sealed);
    let Page { table, join, x, where_sql, mut values, limit, offset, combined: combined_view } = p;
    values.push(i64::from(limit).into());
    values.push(i64::from(offset).into());
    // Without any suppression no record is superseded: skip the lookup per row.
    let suppressing: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM usage_suppressed)", [], |r| r.get(0))?;
    let superseded = if suppressing {
        format!(
            "EXISTS(SELECT 1 FROM usage_suppressed s WHERE s.source={x}.source AND s.source_event_id={x}.source_event_id AND (s.origin_id='' OR s.origin_id={x}.origin_id))"
        )
    } else {
        "0".to_string()
    };
    let mut rows: Vec<DetailRow> = Vec::new();
    {
        let mut statement=conn.prepare(&format!("SELECT {x}.id,{x}.payload,{x}.cost_nanos,{x}.pricing_basis,{x}.snapshot_json,{x}.canonical_key,{x}.ingested_at_ms,{superseded},{x}.association_key FROM {table}{join} WHERE {where_sql} ORDER BY o.event_at_ms DESC,o.id DESC LIMIT ? OFFSET ?"))?;
        let selected = statement.query_map(rusqlite::params_from_iter(&values), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, SqlValue>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, SqlValue>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, bool>(7)?,
                row.get::<_, String>(8)?,
            ))
        })?;
        for row in selected {
            read::check()?;
            rows.push(row?);
        }
    }
    // Every revision of the page's records in one read, in their original order.
    let has_revisions: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='usage_price_revisions')",
        [],
        |r| r.get(0),
    )?;
    let mut revisions: HashMap<i64, Vec<Value>> = HashMap::new();
    if has_revisions
        && !rows.is_empty()
        && conn.query_row("SELECT EXISTS(SELECT 1 FROM usage_price_revisions)", [], |r| r.get::<_, bool>(0))?
    {
        let ids: Vec<i64> = rows.iter().map(|row| row.0).collect();
        let mut statement = conn.prepare(&format!(
            "SELECT observation_id,changed_at_ms,reason,previous_cost_nanos,previous_catalogue_version,previous_snapshot,catalogue_version,cost_nanos
             FROM usage_price_revisions WHERE observation_id IN ({}) ORDER BY observation_id,id",
            placeholders(ids.len())
        ))?;
        let mut records = statement.query(rusqlite::params_from_iter(&ids))?;
        while let Some(r) = records.next()? {
            read::check()?;
            let previous_snapshot: String = r.get(5)?;
            let revision = json!({"changed_at_ms":r.get::<_, i64>(1)?,"reason":r.get::<_, String>(2)?,
                "previous_cost_nanos":r.get::<_, Option<i64>>(3)?,"previous_catalogue_version":r.get::<_, String>(4)?,
                "previous_snapshot":serde_json::from_str::<Value>(&previous_snapshot)?,
                "catalogue_version":r.get::<_, String>(6)?,"cost_nanos":r.get::<_, Option<i64>>(7)?});
            revisions.entry(r.get(0)?).or_default().push(revision);
        }
    }
    // The imported sources matched to each response on the page, in one read.
    let mut matched: HashMap<String, Vec<String>> = HashMap::new();
    if combined_view && !rows.is_empty() {
        let keys: BTreeSet<&str> = rows.iter().map(|row| row.8.as_str()).collect();
        let mut statement = conn.prepare(&format!(
            "SELECT DISTINCT association_key,source FROM usage_entries INDEXED BY usage_entries_association
             WHERE association_key IN ({}) AND source<>'proxy' ORDER BY association_key,source",
            placeholders(keys.len())
        ))?;
        let mut found = statement.query(rusqlite::params_from_iter(&keys))?;
        while let Some(r) = found.next()? {
            read::check()?;
            matched.entry(r.get(0)?).or_default().push(r.get(1)?);
        }
    }
    let mut items = Vec::with_capacity(rows.len());
    let mut decoder = codec::Decoder::new(conn);
    let mut collector_labels = CollectorLabels::default();
    // Records priced alike share their snapshot text: parse each distinct one once.
    let mut parsed: HashMap<String, (Value, Arc<str>)> = HashMap::new();
    let mut snapshots: Vec<Arc<str>> = Vec::new();
    for (id, payload, cost, basis, snapshot, key, ingested, suppressed, association) in rows {
        read::check()?;
        let mut value: Value = serde_json::from_str(&decoder.decode((&payload).into())?)?;
        value["id"] = json!(id);
        value["ingested_at_ms"] = json!(ingested);
        value["estimated_cost_nanos"] = json!(cost);
        value["pricing_basis"] = json!(basis);
        let text = decoder.decode((&snapshot).into())?;
        if !parsed.contains_key(&text) {
            let pricing: Value = serde_json::from_str(&text)?;
            let written: Arc<str> = serde_json::to_string(&pricing)?.into();
            parsed.insert(text.clone(), (pricing, written));
        }
        let (pricing, written) = &parsed[&text];
        if raw {
            // A placeholder in the same place; `DetailsPage::to_json` writes the text.
            value["pricing_snapshot"] = Value::Null;
            snapshots.push(written.clone());
        } else {
            value["pricing_snapshot"] = pricing.clone();
        }
        if let Some(records) = revisions.remove(&id) {
            value["pricing_revisions"] = json!(records);
        }
        value["canonical_key"] = json!(key);
        value["superseded"] = json!(suppressed);
        if let Some(origin) = value["origin_id"].as_str()
            && let Some(label) = collector_labels.get(conn, origin)?
        {
            value["collector_label"] = json!(label);
        }
        if combined_view {
            let source = value["source"].as_str().unwrap_or("").to_owned();
            let origin = value["origin_id"].as_str().unwrap_or("").to_owned();
            value["matched_sources"] = if source == "proxy" {
                json!(matched.get(&association).cloned().unwrap_or_default())
            } else {
                json!([])
            };
            value["origin_label"] = match (source.as_str(), origin.as_str()) {
                ("proxy", _) => Value::Null,
                (_, "local") => json!("This server"),
                _ => json!(value["collector_label"].as_str()),
            };
        }
        items.push(value);
    }
    read::check()?;
    Ok(DetailsPage { value: json!({"items":items,"total":total,"limit":limit,"offset":offset}), snapshots })
}
/// The export's CSV columns, in order: the record's own fields, then its tokens.
pub(crate) const CSV_HEADER: &str = "id,event_at_ms,source,provider,actual_model,account_id,client_id,origin_id,completeness,estimated_cost_nanos,input,cache_read,cache_write,write_5m,write_1h,output,reasoning,write_30m,write_12h\r\n";
/// One quoted CSV cell. Text a spreadsheet would run as a formula gets a leading quote.
pub(crate) fn csv_cell_text(text: &str, out: &mut String) {
    out.push('"');
    if text.trim_start_matches(char::is_whitespace).starts_with(['=', '+', '-', '@']) {
        out.push('\'');
    }
    out.push_str(&text.replace('"', "\"\""));
    out.push('"');
}
/// The page `details` returns, as the export's CSV, read from the scalar columns the
/// record was stored with: no documents are decompressed or parsed.
fn export_csv(conn: &mut Connection, q: &Query) -> Result<String> {
    let Page { table, join, x, where_sql, mut values, limit, offset, .. } = page(conn, q)?;
    values.push(i64::from(limit).into());
    values.push(i64::from(offset).into());
    let mut statement = conn.prepare(&format!(
        "SELECT {x}.id,{x}.event_at_ms,{x}.source,{x}.provider,{x}.model,{x}.account_id,{x}.client_id,{x}.origin_id,
           {x}.completeness,{x}.cost_nanos,{x}.input,{x}.cache_read,{x}.cache_write,{x}.write_5m,{x}.write_1h,{x}.output,
           {x}.reasoning,{x}.write_30m,{x}.write_12h
         FROM {table}{join} WHERE {where_sql} ORDER BY o.event_at_ms DESC,o.id DESC LIMIT ? OFFSET ?"
    ))?;
    let mut csv = String::from(CSV_HEADER);
    let mut rows = statement.query(rusqlite::params_from_iter(&values))?;
    let mut number = String::new();
    while let Some(row) = rows.next()? {
        read::check()?;
        for i in 0..19 {
            if i > 0 {
                csv.push(',');
            }
            match row.get_ref(i)? {
                rusqlite::types::ValueRef::Null => csv_cell_text("", &mut csv),
                rusqlite::types::ValueRef::Integer(n) => {
                    use std::fmt::Write;
                    number.clear();
                    write!(number, "{n}")?;
                    csv_cell_text(&number, &mut csv);
                }
                rusqlite::types::ValueRef::Real(n) => csv_cell_text(&Value::from(n).to_string(), &mut csv),
                rusqlite::types::ValueRef::Text(t) => {
                    csv_cell_text(std::str::from_utf8(t).context("stored usage text is not UTF-8")?, &mut csv)
                }
                rusqlite::types::ValueRef::Blob(_) => bail!("unexpected usage column type"),
            }
        }
        csv.push_str("\r\n");
    }
    read::check()?;
    Ok(csv)
}
#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "store/lifetime_tests.rs"]
mod lifetime_tests;

#[cfg(test)]
#[path = "store/labels_tests.rs"]
mod labels_tests;

#[cfg(test)]
#[path = "store/entrypoint_tests.rs"]
mod entrypoint_tests;
#[cfg(test)]
#[path = "store/speed_bench.rs"]
mod speed_bench;
#[cfg(test)]
#[path = "store/speed_tests.rs"]
mod speed_tests;

#[cfg(test)]
#[path = "store/entrypoint_bench.rs"]
mod entrypoint_bench;

#[cfg(test)]
#[path = "store/history_tests.rs"]
mod history_tests;
