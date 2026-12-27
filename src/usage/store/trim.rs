//! Keeps the usage database within its age and size limits in small, paced steps.
//!
//! Age retention (`retention_days`) and size-capped rollover (`max_bytes`) share one
//! trimmer on the writer thread: each step moves at most [`TRIM_CHUNK_ROWS`] oldest
//! records into 15-minute kept totals (`history`) inside an `IMMEDIATE` transaction,
//! then returns freed pages in bounded [`VACUUM_STEP_PAGES`] slices so proxy writes
//! and client-budget refreshes are never stalled and the WAL stays bounded.
use super::compact::{
    TrimBlocked, VACUUM_STEP_PAGES, disk_free, file_bytes, main_file_bytes, release_free_pages_step, wal_bytes,
    wal_checkpoint_passive,
};
use super::rollup::BUCKET_MS;
use super::*;
use std::time::{Duration, Instant};

/// Rows moved into kept totals per background step (~250 ms target, ~50 MB WAL worst case).
pub(super) const TRIM_CHUNK_ROWS: i64 = 2_000;
/// Wait this long after server startup before size-based trimming deletes any record,
/// giving a deploy time to roll back cleanly.
pub(super) const DEFAULT_SIZE_GRACE: Duration = Duration::from_secs(600);
/// Re-check age retention, `totals_retention_days`, and floor-blocked trimming hourly.
const HOURLY_CHECK: Duration = Duration::from_secs(3600);
/// Lightweight O(1) pragma check for size/free-page growth while idle.
const IDLE_SIZE_CHECK: Duration = Duration::from_secs(60);
/// Refresh full `DatabaseStats` at most this often during catch-up trimming.
const STATS_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
/// Trigger background free-page reclamation once free pages reach ~16 MiB (at 4 KiB pages).
const RECLAIM_FREE_PAGES: u64 = 4_096;
/// Skip destructive/vacuum work while uncheckpointed frames sit in a WAL larger than 256 MiB.
const MAX_WAL_BYTES: u64 = 256 << 20;
/// Pause size-based deletions only below 256 MiB free disk so incremental vacuum and
/// age retention can still run below the 1 GiB low-disk warning threshold.
const MIN_TRIM_FREE_DISK_BYTES: u64 = 256 << 20;
/// Stop size-trimming once `live_bytes` drops to 95% of `max_bytes`.
const STOP_NUM: u64 = 95;
const STOP_DEN: u64 = 100;
/// Wait this long before retrying after a reader-pinned WAL checkpoint.
const WAL_BUSY_BACKOFF: Duration = Duration::from_secs(5);
/// Wait this long before retrying after a SQLite error or critical-disk pause.
const ERROR_BACKOFF: Duration = Duration::from_secs(60);
/// Report a warning if size-trimming fails or cannot make progress for this long.
const STUCK_FAULT_AFTER: Duration = Duration::from_secs(3600);

/// Retention and size-cap settings for one usage store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// Maximum age of raw request records, in days (`1..=36600`).
    pub retention_days: u32,
    /// Maximum age of kept 15-minute totals, in days (`0` keeps them for good).
    pub totals_retention_days: u32,
    /// Target maximum live database size in bytes (`0` disables size-based trimming).
    pub max_bytes: u64,
    /// Minimum days of raw records kept when trimming for size (clamped to `retention_days`).
    pub min_retention_days: u32,
}

impl RetentionPolicy {
    pub fn age_only(retention_days: u32, totals_retention_days: u32) -> Self {
        Self { retention_days, totals_retention_days, max_bytes: 0, min_retention_days: retention_days.clamp(1, 14) }
    }

    pub fn effective_min_days(self) -> u32 {
        self.min_retention_days.clamp(1, self.retention_days)
    }

    pub fn max_mb(self) -> u64 {
        self.max_bytes / 1_000_000
    }
}

/// Side effects of one trimmer tick, for the writer loop to act on.
#[derive(Default)]
pub(super) struct TickOutcome {
    /// One or more observation/history rows were modified.
    pub changed_rows: bool,
    /// `PRAGMA incremental_vacuum` moved pages (bumps `data_version`, not `total_changes`).
    pub vacuumed: bool,
    /// Full `DatabaseStats` should be refreshed now.
    pub refresh_stats: bool,
    /// `live_bytes` shrank on a non-incremental DB; ask `Compactor` to retry one-time `VACUUM`.
    pub retry_compactor_reclaim: bool,
}

#[derive(Clone, Copy)]
struct SizeTrimCycle {
    before_live_bytes: u64,
    deleted_rows: usize,
}

pub(super) struct Trimmer {
    path: PathBuf,
    /// False for collector outboxes (which keep no totals and use `max_page_count`).
    enabled: bool,
    /// False for CLI `open_saved` handles so offline commands never race with size-trimming.
    size_enabled: bool,
    policy: RetentionPolicy,
    size_grace: Duration,
    max_wal_bytes: u64,
    stuck_after: Duration,
    hourly_interval: Duration,
    idle_size_interval: Duration,
    started_at: Instant,
    next_step_at: Instant,
    last_hourly: Instant,
    last_size_check: Option<Instant>,
    last_stats: Instant,
    pending_age: bool,
    active_size_trim: bool,
    pending_reclaim: bool,
    reclaiming_for_cap: bool,
    reclaim_suppressed_pages: Option<u64>,
    blocked: Option<TrimBlocked>,
    failing_since: Option<Instant>,
    wal_pause_logged: bool,
    disk_pause_logged: bool,
    cycle: Option<SizeTrimCycle>,
}

impl Trimmer {
    pub(super) fn new(
        path: &Path,
        enabled: bool,
        size_enabled: bool,
        policy: RetentionPolicy,
        size_grace: Duration,
        pending_age: bool,
    ) -> Self {
        let now = Instant::now();
        Self {
            path: path.to_path_buf(),
            enabled,
            size_enabled: enabled && size_enabled && policy.max_bytes > 0,
            policy,
            size_grace,
            max_wal_bytes: MAX_WAL_BYTES,
            stuck_after: STUCK_FAULT_AFTER,
            hourly_interval: HOURLY_CHECK,
            idle_size_interval: IDLE_SIZE_CHECK,
            started_at: now,
            next_step_at: now,
            last_hourly: now,
            last_size_check: None,
            last_stats: now,
            pending_age: enabled && pending_age,
            active_size_trim: false,
            pending_reclaim: false,
            reclaiming_for_cap: false,
            reclaim_suppressed_pages: None,
            blocked: None,
            failing_since: None,
            wal_pause_logged: false,
            disk_pause_logged: false,
            cycle: None,
        }
    }

    #[cfg(test)]
    pub(super) fn set_limits_for_test(&mut self, max_wal_bytes: u64, stuck_after: Duration) {
        self.max_wal_bytes = max_wal_bytes;
        self.stuck_after = stuck_after;
    }

    #[cfg(test)]
    pub(super) fn set_intervals_for_test(&mut self, hourly: Duration, idle_size: Duration) {
        self.hourly_interval = hourly;
        self.idle_size_interval = idle_size;
    }

    /// True while the trimmer has active chunked work (age catch-up, size trim, or reclaim).
    pub(super) fn busy(&self) -> bool {
        self.enabled && (self.pending_age || self.active_size_trim || self.pending_reclaim)
    }

    /// True while actively size-trimming or reclaiming freed pages toward the cap (never
    /// while blocked, so stalled/floor/vacuum faults always surface).
    pub(super) fn trimming(&self) -> bool {
        self.size_enabled
            && self.blocked.is_none()
            && (self.active_size_trim || (self.pending_reclaim && self.reclaiming_for_cap))
    }

    pub(super) fn blocked(&self) -> Option<TrimBlocked> {
        self.blocked
    }

    /// How long the writer loop should wait before waking for the next trimmer step.
    pub(super) fn next_wait(&self) -> Duration {
        let now = Instant::now();
        if self.busy() {
            return self
                .next_step_at
                .saturating_duration_since(now)
                .clamp(Duration::from_millis(10), Duration::from_secs(1));
        }
        if self.size_enabled && self.started_at.elapsed() < self.size_grace {
            return self.size_grace.saturating_sub(self.started_at.elapsed()).min(Duration::from_secs(1));
        }
        Duration::from_secs(1)
    }

    /// Re-evaluates `NeedsVacuum` right after `Compactor::reclaim` ran.
    pub(super) fn recheck_vacuum(&mut self, conn: &Connection) {
        if !self.size_enabled {
            return;
        }
        if let Ok((_, live, free_pages, incremental)) = storage_metrics(conn) {
            if incremental == 2
                || !needs_vacuum(incremental, free_pages, main_file_bytes(&self.path), self.policy.max_bytes)
            {
                if self.blocked == Some(TrimBlocked::NeedsVacuum) {
                    self.blocked = None;
                }
            } else if live <= self.policy.max_bytes {
                self.blocked = Some(TrimBlocked::NeedsVacuum);
            }
        }
    }

    /// Runs at most one bounded unit of retention/reclaim work. Errors are logged and
    /// backed off rather than marking usage accounting permanently unhealthy.
    pub(super) fn tick(&mut self, conn: &mut Connection, compactor_busy: bool) -> TickOutcome {
        let mut out = TickOutcome::default();
        if !self.enabled {
            return out;
        }
        let now_inst = Instant::now();
        if now_inst < self.next_step_at {
            return out;
        }
        let was_trimming = self.trimming();
        let prev_blocked = self.blocked;

        let hourly_due = self.last_hourly.elapsed() >= self.hourly_interval;
        if hourly_due {
            self.last_hourly = now_inst;
            self.pending_age = true;
            self.reclaim_suppressed_pages = None;
            if self.policy.totals_retention_days > 0 {
                match history::trim(conn, self.policy.totals_retention_days) {
                    Ok(deleted) if deleted > 0 => {
                        out.changed_rows = true;
                        self.pending_reclaim = true;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("usage database: totals retention failed, retrying next hour: {e:#}");
                    }
                }
            }
            out.refresh_stats = true;
        }

        // At the retention floor, re-check hourly instead of every 60s so steady traffic
        // does not drop the dashboard snapshot or rescan stats every minute.
        let floor_blocked = self.blocked == Some(TrimBlocked::AtRetentionFloor);
        let size_due = self.size_enabled
            && !compactor_busy
            && self.started_at.elapsed() >= self.size_grace
            && (self.busy()
                || hourly_due
                || (!floor_blocked && self.last_size_check.is_none_or(|t| t.elapsed() >= self.idle_size_interval)));
        let reclaim_due = self.pending_reclaim
            || (!floor_blocked && self.last_size_check.is_none_or(|t| t.elapsed() >= self.idle_size_interval));

        if !self.pending_age && !size_due && !reclaim_due {
            return out;
        }

        let (live_bytes, free_pages, incremental) = match storage_metrics(conn) {
            Ok((_, live, free, inc)) => (live, free, inc),
            Err(e) => {
                self.note_failure(&e, now_inst);
                self.finish_transitions(was_trimming, prev_blocked, &mut out);
                return out;
            }
        };
        let main_bytes = main_file_bytes(&self.path);
        let bytes_on_disk = file_bytes(&self.path);
        let wal = wal_bytes(&self.path);
        if size_due || reclaim_due {
            self.last_size_check = Some(now_inst);
        }

        if self.reclaim_suppressed_pages.is_some_and(|p| p != free_pages) {
            self.reclaim_suppressed_pages = None;
        }
        let over_cap_reclaim =
            self.size_enabled && incremental == 2 && free_pages > 0 && bytes_on_disk > self.policy.max_bytes;

        // Update size-cap hysteresis state once compression and startup grace have finished.
        if self.size_enabled && !compactor_busy && self.started_at.elapsed() >= self.size_grace {
            let stop_bytes = self.policy.max_bytes.saturating_mul(STOP_NUM) / STOP_DEN;
            if live_bytes > self.policy.max_bytes {
                if !self.active_size_trim && (!floor_blocked || hourly_due) {
                    self.active_size_trim = true;
                }
            } else if self.active_size_trim && live_bytes <= stop_bytes {
                self.active_size_trim = false;
                self.failing_since = None;
                self.blocked = None;
                self.finish_cycle(conn, live_bytes);
                out.refresh_stats = true;
                if needs_vacuum(incremental, free_pages, main_bytes, self.policy.max_bytes) {
                    out.retry_compactor_reclaim = true;
                    self.blocked = Some(TrimBlocked::NeedsVacuum);
                }
            } else if !self.active_size_trim {
                if needs_vacuum(incremental, free_pages, main_bytes, self.policy.max_bytes) {
                    self.blocked = Some(TrimBlocked::NeedsVacuum);
                } else if over_cap_reclaim || (self.pending_reclaim && self.reclaiming_for_cap) {
                    // Still reclaiming freed pages to bring on-disk size under the cap:
                    // keep `Failed` and `failing_since` intact until reclamation progresses.
                    if matches!(self.blocked, Some(TrimBlocked::AtRetentionFloor | TrimBlocked::NeedsVacuum)) {
                        self.blocked = None;
                    }
                } else {
                    self.blocked = None;
                    self.failing_since = None;
                }
            }
        }

        if incremental == 2
            && free_pages > 0
            && self.reclaim_suppressed_pages != Some(free_pages)
            && (free_pages >= RECLAIM_FREE_PAGES || over_cap_reclaim)
        {
            self.pending_reclaim = true;
            if over_cap_reclaim {
                self.reclaiming_for_cap = true;
            }
        }
        if free_pages == 0 || incremental != 2 {
            self.pending_reclaim = false;
            self.reclaiming_for_cap = false;
            self.reclaim_suppressed_pages = None;
        }

        let wants_write = self.pending_reclaim || self.pending_age || self.active_size_trim;
        if !wants_write {
            self.finish_transitions(was_trimming, prev_blocked, &mut out);
            return out;
        }

        // Backpressure: when the WAL file is large, run a passive checkpoint and back off
        // ONLY while uncheckpointed frames remain (PASSIVE never shrinks `-wal` on disk;
        // once all frames are checkpointed, the next write resets and trims `-wal`).
        if wal > self.max_wal_bytes {
            let wal_held = wal_checkpoint_passive(conn).unwrap_or(true);
            if wal_held {
                if !self.wal_pause_logged {
                    tracing::warn!(
                        wal_mb = wal / 1_000_000,
                        "usage database trimming paused: concurrent reader holds WAL frames"
                    );
                    self.wal_pause_logged = true;
                }
                self.next_step_at = Instant::now() + WAL_BUSY_BACKOFF;
                if self.active_size_trim || self.reclaiming_for_cap {
                    self.record_stall(now_inst);
                }
                self.finish_transitions(was_trimming, prev_blocked, &mut out);
                return out;
            }
        }
        self.wal_pause_logged = false;

        // Priority 1: return free pages incrementally before deleting more records.
        // Never blocked by low disk space—reclaiming pages frees disk space.
        if self.pending_reclaim && incremental == 2 && free_pages > 0 {
            let step_start = Instant::now();
            match release_free_pages_step(conn, VACUUM_STEP_PAGES) {
                Ok((freed, wal_held)) => {
                    let elapsed = step_start.elapsed();
                    out.vacuumed = freed > 0;
                    let remaining = conn.query_row("PRAGMA freelist_count", [], |r| r.get::<_, u64>(0)).unwrap_or(0);
                    if freed > 0 {
                        self.failing_since = None;
                        if self.blocked == Some(TrimBlocked::Failed) {
                            self.blocked = None;
                        }
                        if remaining == 0 {
                            self.pending_reclaim = false;
                            self.reclaiming_for_cap = false;
                            if self.blocked != Some(TrimBlocked::AtRetentionFloor) {
                                out.refresh_stats = true;
                            }
                        }
                        self.next_step_at = Instant::now()
                            + if wal_held { WAL_BUSY_BACKOFF } else { compact::STEP_INTERVAL.max(elapsed) };
                    } else {
                        // Defensive guard: if incremental_vacuum freed 0 pages while free pages
                        // remain, suppress re-arming reclaim until `free_pages` changes or the
                        // next hourly check so Priority 2 isn't starved and logs don't spam.
                        let was_cap = self.reclaiming_for_cap;
                        self.pending_reclaim = false;
                        self.reclaiming_for_cap = false;
                        if remaining > 0 {
                            self.reclaim_suppressed_pages = Some(remaining);
                            tracing::warn!(
                                free_pages = remaining,
                                "usage database incremental vacuum freed no pages; deferring reclaim"
                            );
                            if was_cap {
                                self.record_stall(now_inst);
                            }
                            self.next_step_at = Instant::now() + ERROR_BACKOFF;
                        }
                    }
                }
                Err(e) => self.note_failure(&e, now_inst),
            }
            self.finish_transitions(was_trimming, prev_blocked, &mut out);
            return out;
        }

        // Priority 2: delete one bounded chunk (age retention first, then size cap).
        let now_ms = Utc::now().timestamp_millis();
        let age_cutoff = (now_ms - i64::from(self.policy.retention_days) * 86_400_000).max(0);
        let floor_cutoff = (now_ms - i64::from(self.policy.effective_min_days()) * 86_400_000).max(0);
        let oldest = match oldest_observation(conn) {
            Ok(oldest) => oldest,
            Err(e) => {
                self.note_failure(&e, now_inst);
                self.finish_transitions(was_trimming, prev_blocked, &mut out);
                return out;
            }
        };

        let mut for_size = false;
        let target_limit = if self.pending_age {
            if oldest.is_some_and(|o| o < age_cutoff) {
                age_cutoff
            } else {
                // No expired rows to delete, but still advance the retention watermark
                // and prune aged boundary lists (`usage_history_matches`, `responses`, `client_totals`).
                let step_start = Instant::now();
                let res = (|| -> Result<()> {
                    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    purge_tx(&tx, age_cutoff, true)?;
                    tx.commit()?;
                    Ok(())
                })();
                match res {
                    Ok(()) => {
                        self.pending_age = false;
                        self.next_step_at = Instant::now() + compact::STEP_INTERVAL.max(step_start.elapsed());
                    }
                    Err(e) => {
                        self.note_failure(&e, now_inst);
                        self.finish_transitions(was_trimming, prev_blocked, &mut out);
                        return out;
                    }
                }
                match self.size_target(
                    conn,
                    oldest,
                    floor_cutoff,
                    live_bytes,
                    free_pages,
                    incremental,
                    main_bytes,
                    &mut out,
                ) {
                    Some(limit) => {
                        for_size = true;
                        limit
                    }
                    None => {
                        self.finish_transitions(was_trimming, prev_blocked, &mut out);
                        return out;
                    }
                }
            }
        } else {
            match self.size_target(
                conn,
                oldest,
                floor_cutoff,
                live_bytes,
                free_pages,
                incremental,
                main_bytes,
                &mut out,
            ) {
                Some(limit) => {
                    for_size = true;
                    limit
                }
                None => {
                    self.finish_transitions(was_trimming, prev_blocked, &mut out);
                    return out;
                }
            }
        };

        // Low-disk guard applies only to size-based deletions and only below 256 MiB free,
        // so age retention and free-page reclamation still work when free disk is below 1 GiB.
        if for_size && let Some(free) = disk_free(&self.path).filter(|f| *f < MIN_TRIM_FREE_DISK_BYTES) {
            if !self.disk_pause_logged {
                tracing::warn!(
                    free_mb = free / 1_000_000,
                    "usage database size trimming paused: less than 256 MiB free disk space"
                );
                self.disk_pause_logged = true;
            }
            self.next_step_at = Instant::now() + ERROR_BACKOFF;
            self.record_stall(now_inst);
            self.finish_transitions(was_trimming, prev_blocked, &mut out);
            return out;
        }
        self.disk_pause_logged = false;

        if for_size && self.cycle.is_none() {
            tracing::info!(
                live_mb = live_bytes / 1_000_000,
                cap_mb = self.policy.max_mb(),
                min_retention_days = self.policy.effective_min_days(),
                "starting automatic usage database trimming"
            );
            self.cycle = Some(SizeTrimCycle { before_live_bytes: live_bytes, deleted_rows: 0 });
        }

        let step_start = Instant::now();
        match purge_chunk(conn, oldest.unwrap(), target_limit, TRIM_CHUNK_ROWS) {
            Ok(deleted) => {
                let elapsed = step_start.elapsed();
                if deleted > 0 {
                    out.changed_rows = true;
                    self.failing_since = None;
                    if let Some(cycle) = &mut self.cycle
                        && for_size
                    {
                        cycle.deleted_rows = cycle.deleted_rows.saturating_add(deleted);
                    }
                    // Clear `Failed` on progress, but keep `AtRetentionFloor` until live_bytes
                    // actually drops under the cap so steady traffic never flaps the fault.
                    if self.blocked == Some(TrimBlocked::Failed) {
                        self.blocked = None;
                    }
                    if incremental == 2 {
                        self.pending_reclaim = true;
                        if for_size {
                            self.reclaiming_for_cap = true;
                        }
                    }
                } else {
                    self.pending_age = false;
                    if for_size {
                        self.active_size_trim = false;
                        self.record_stall(now_inst);
                    }
                }
                self.next_step_at = Instant::now() + compact::STEP_INTERVAL.max(elapsed);
                if self.blocked != Some(TrimBlocked::AtRetentionFloor)
                    && self.last_stats.elapsed() >= STATS_REFRESH_INTERVAL
                {
                    out.refresh_stats = true;
                }
            }
            Err(e) => self.note_failure(&e, now_inst),
        }

        self.finish_transitions(was_trimming, prev_blocked, &mut out);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn size_target(
        &mut self,
        conn: &Connection,
        oldest: Option<i64>,
        floor_cutoff: i64,
        live_bytes: u64,
        free_pages: u64,
        incremental: i64,
        main_bytes: u64,
        out: &mut TickOutcome,
    ) -> Option<i64> {
        if !self.active_size_trim {
            return None;
        }
        if oldest.is_none_or(|o| o >= floor_cutoff) {
            self.active_size_trim = false;
            self.failing_since = None;
            self.finish_cycle(conn, live_bytes);
            if live_bytes > self.policy.max_bytes {
                self.blocked = Some(TrimBlocked::AtRetentionFloor);
            } else if needs_vacuum(incremental, free_pages, main_bytes, self.policy.max_bytes) {
                out.retry_compactor_reclaim = true;
                self.blocked = Some(TrimBlocked::NeedsVacuum);
            } else {
                self.blocked = None;
            }
            return None;
        }
        Some(floor_cutoff)
    }

    fn finish_cycle(&mut self, conn: &Connection, after_live_bytes: u64) {
        let Some(cycle) = self.cycle.take() else {
            return;
        };
        if cycle.deleted_rows == 0 {
            return;
        }
        let oldest = oldest_observation(conn)
            .ok()
            .flatten()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|dt| dt.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "none".into());
        tracing::info!(
            deleted_rows = cycle.deleted_rows,
            before_live_mb = cycle.before_live_bytes / 1_000_000,
            after_live_mb = after_live_bytes / 1_000_000,
            oldest_record_date = %oldest,
            "finished automatic usage database trimming"
        );
    }

    fn note_failure(&mut self, error: &anyhow::Error, now: Instant) {
        tracing::warn!("usage database trimming paused: {error:#}");
        self.next_step_at = Instant::now() + ERROR_BACKOFF;
        if self.size_enabled && (self.active_size_trim || self.reclaiming_for_cap) {
            self.record_stall(now);
        }
    }

    fn record_stall(&mut self, now: Instant) {
        let since = *self.failing_since.get_or_insert(now);
        if now.duration_since(since) >= self.stuck_after {
            self.blocked = Some(TrimBlocked::Failed);
        }
    }

    fn finish_transitions(&mut self, was_trimming: bool, prev_blocked: Option<TrimBlocked>, out: &mut TickOutcome) {
        if was_trimming != self.trimming() || prev_blocked != self.blocked {
            out.refresh_stats = true;
        }
        if out.refresh_stats {
            self.last_stats = Instant::now();
        }
    }
}

fn needs_vacuum(incremental: i64, free_pages: u64, main_bytes: u64, max_bytes: u64) -> bool {
    incremental != 2 && free_pages > 0 && main_bytes > max_bytes
}

/// Runs at most one bounded step of age retention synchronously at startup so small
/// databases finish immediately without blocking startup on a large backlog.
/// Returns `true` when more expired rows remain for the background trimmer.
pub(super) fn startup_age_step(conn: &mut Connection, age_cutoff: i64) -> Result<bool> {
    let oldest = oldest_observation(conn)?;
    if oldest.is_none_or(|o| o >= age_cutoff) {
        // Zero rows to delete: still advance the retention watermark (e.g. for keeper imports).
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        purge_tx(&tx, age_cutoff, true)?;
        tx.commit()?;
        return Ok(false);
    }
    purge_chunk(conn, oldest.unwrap(), age_cutoff, TRIM_CHUNK_ROWS)?;
    Ok(oldest_observation(conn)?.is_some_and(|o| o < age_cutoff))
}

fn storage_metrics(conn: &Connection) -> Result<(u64, u64, u64, i64)> {
    let (page_size, pages, free, incremental): (u64, u64, u64, i64) = conn.query_row(
        "SELECT page_size,page_count,freelist_count,auto_vacuum FROM pragma_page_size(),pragma_page_count(),pragma_freelist_count(),pragma_auto_vacuum()",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok((page_size, pages.saturating_sub(free).saturating_mul(page_size), free, incremental))
}

pub(super) fn oldest_observation(conn: &Connection) -> Result<Option<i64>> {
    Ok(conn
        .query_row("SELECT MIN(event_at_ms) FROM usage_observations INDEXED BY usage_event_time", [], |r| r.get(0))?)
}

/// Computes the next chunk cutoff strictly greater than `oldest`, bounded to about
/// `max_rows` rows (snapped to a 15-minute bucket boundary whenever `max_rows` spans
/// more than one bucket) and clamped to `target_limit`, then rolls those records into
/// kept totals inside an `IMMEDIATE` transaction.
pub(super) fn purge_chunk(conn: &mut Connection, oldest: i64, target_limit: i64, max_rows: i64) -> Result<usize> {
    if oldest >= target_limit || max_rows <= 0 {
        return Ok(0);
    }
    let nth: Option<i64> = conn
        .prepare_cached(
            "SELECT event_at_ms FROM usage_observations INDEXED BY usage_event_time
             WHERE event_at_ms<?1 ORDER BY event_at_ms LIMIT 1 OFFSET ?2",
        )?
        .query_row(params![target_limit, max_rows - 1], |r| r.get(0))
        .optional()?;
    let chunk_cutoff = match nth {
        // Fewer than `max_rows` rows remain before `target_limit`: finish in one step.
        None => target_limit,
        Some(at) => {
            let bucket_start = at.div_euclid(BUCKET_MS) * BUCKET_MS;
            if bucket_start > oldest {
                // Clean 15-minute boundary with <= `max_rows` rows deleted.
                bucket_start.min(target_limit)
            } else {
                // Dense burst (> `max_rows` rows inside one 15-minute bucket): advance past `at`.
                at.saturating_add(1).min(target_limit)
            }
        }
    };
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let deleted = purge_tx(&tx, chunk_cutoff, true)?.deleted;
    tx.commit()?;
    Ok(deleted)
}

#[cfg(test)]
#[path = "trim_tests.rs"]
mod tests;
