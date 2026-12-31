//! Watch-only accounts.
//!
//! Google's terms forbid using an Antigravity sign-in outside Google's own programs, so
//! Fusebox can't ask Google for an Antigravity account's quota itself. A usage collector
//! can: it runs Google's own `agy usage --json` subcommand (Antigravity CLI 1.5.22+,
//! read-only, starts no conversation) automatically every few minutes and sends what the
//! CLI printed. An Antigravity credential file that names that collector
//! (`quota_collector`) shows those readings.
//!
//! Such an account has no sign-in in Fusebox: any tokens in its file are never loaded,
//! linking one removes them, it is out of rotation like a disabled account, and every
//! path that would reach Google for it (refreshes, quota and plan reads, model lists,
//! tests) refuses.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::accounts::{Account, Pool, Provider};
use crate::state::{App, RequestLog};
use crate::usage::collector::{self, IngestedLive, QuotaState, StoredQuota, WatchAccountMap};
use crate::usage::t3::{
    LiveActiveRun, LiveProviderSessions, LiveReport, LiveTurn, canonical_watch_key, valid_account_key,
};

/// How long a collector's live active/session counts stay valid without a fresh report.
pub const LIVE_TTL: Duration = Duration::from_secs(60);
const SEEN_TURN_LIMIT: usize = 512;

/// In-memory live telemetry reported by collectors (e.g. T3 Code active runs and turns).
#[derive(Default)]
pub struct CollectorLive {
    entries: Mutex<HashMap<String, CollectorLiveEntry>>,
}

/// Serializes watch-account credential file creation, relinking, identity refresh, and deletion.
/// Lock ordering invariant: always acquire `WATCH_FILE_LOCK` before any `acct.refresh_lock`.
static WATCH_FILE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) async fn lock_watch_files() -> tokio::sync::MutexGuard<'static, ()> {
    WATCH_FILE_LOCK.lock().await
}

struct CollectorLiveEntry {
    received_at: Instant,
    last_reported_at_ms: i64,
    active: Vec<LiveActiveRun>,
    sessions: Vec<LiveProviderSessions>,
    seen_turns: VecDeque<String>,
    seen_set: HashSet<String>,
}

impl CollectorLive {
    /// Total in-flight runs across all non-expired collectors.
    pub fn active_total(&self) -> u64 {
        self.entries
            .lock()
            .values()
            .filter(|e| e.received_at.elapsed() <= LIVE_TTL)
            .map(|e| e.active.len() as u64)
            .sum()
    }

    /// `(in_flight, sessions_5m, ongoing_30m)` for one collector, provider, and optional
    /// watch account key, or zeroes when expired.
    pub fn account_activity(
        &self,
        collector_id: &str,
        provider: &str,
        watch_account: Option<&str>,
    ) -> (usize, usize, usize) {
        let entries = self.entries.lock();
        let Some(entry) = entries.get(collector_id).filter(|e| e.received_at.elapsed() <= LIVE_TTL) else {
            return (0, 0, 0);
        };
        let want = canonical_watch_key(watch_account);
        let in_flight = entry
            .active
            .iter()
            .filter(|r| r.provider == provider && canonical_watch_key(r.account_key.as_deref()) == want)
            .count();
        let (mut s5, mut s30) = (0_usize, 0_usize);
        for s in entry
            .sessions
            .iter()
            .filter(|s| s.provider == provider && canonical_watch_key(s.account_key.as_deref()) == want)
        {
            s5 = s5.saturating_add(s.sessions_5m as usize);
            s30 = s30.saturating_add(s.ongoing_30m as usize);
        }
        (in_flight, s5, s30)
    }

    /// Currently active runs for one watch account (used by Account detail's sessions card).
    pub fn active_runs_for(
        &self,
        collector_id: &str,
        provider: &str,
        watch_account: Option<&str>,
    ) -> Vec<LiveActiveRun> {
        let entries = self.entries.lock();
        let Some(entry) = entries.get(collector_id).filter(|e| e.received_at.elapsed() <= LIVE_TTL) else {
            return Vec::new();
        };
        let want = canonical_watch_key(watch_account);
        entry
            .active
            .iter()
            .filter(|r| r.provider == provider && canonical_watch_key(r.account_key.as_deref()) == want)
            .cloned()
            .collect()
    }

    /// Drops a collector's live state immediately (e.g. when revoked).
    pub fn clear_collector(&self, collector_id: &str) {
        self.entries.lock().remove(collector_id);
    }

    /// Records a fresh live snapshot, returning `(load_changed, new_unique_turns)`.
    pub fn apply(&self, collector_id: &str, report: &LiveReport) -> (bool, Vec<LiveTurn>) {
        let now = Instant::now();
        let mut entries = self.entries.lock();
        let entry = entries.entry(collector_id.to_string()).or_insert_with(|| CollectorLiveEntry {
            received_at: now - LIVE_TTL - Duration::from_secs(1),
            last_reported_at_ms: i64::MIN,
            active: Vec::new(),
            sessions: Vec::new(),
            seen_turns: VecDeque::new(),
            seen_set: HashSet::new(),
        });
        let was_expired = entry.received_at.elapsed() > LIVE_TTL;
        let mut load_changed = false;
        if report.reported_at_ms >= entry.last_reported_at_ms {
            load_changed = (was_expired && (!report.active.is_empty() || !report.sessions.is_empty()))
                || entry.active != report.active
                || entry.sessions != report.sessions;
            entry.received_at = now;
            entry.last_reported_at_ms = report.reported_at_ms;
            entry.active = report.active.clone();
            entry.sessions = report.sessions.clone();
        }
        let mut fresh = Vec::new();
        for turn in &report.turns {
            if entry.seen_set.insert(turn.turn_id.clone()) {
                entry.seen_turns.push_back(turn.turn_id.clone());
                while entry.seen_turns.len() > SEEN_TURN_LIMIT {
                    if let Some(old) = entry.seen_turns.pop_front() {
                        entry.seen_set.remove(&old);
                    }
                }
                fresh.push(turn.clone());
            }
        }
        (load_changed, fresh)
    }

    #[cfg(test)]
    pub(crate) fn expire_for_test(&self, collector_id: &str) {
        if let Some(entry) = self.entries.lock().get_mut(collector_id) {
            entry.received_at = Instant::now() - LIVE_TTL - Duration::from_secs(5);
        }
    }
}

/// Builds the `(collector_id, canonical_watch_key) -> watch_account_id` map for all
/// watch-only Antigravity accounts currently loaded in the pool.
pub fn account_map(pool: &Pool) -> WatchAccountMap {
    let mut map = WatchAccountMap::new();
    for acct in pool.all() {
        if acct.provider == Provider::Antigravity
            && let Some(cid) = &acct.watch
        {
            let key = canonical_watch_key(acct.watch_account.as_deref()).to_string();
            map.entry((cid.clone(), key)).or_insert_with(|| acct.id.clone());
        }
    }
    map
}

/// Applies a live T3 Code snapshot from a collector to Fusebox's live dashboard state
/// (`active`, `account_load`, `Stats`, watch-only account counters, and WebSocket feeds).
pub fn apply_live(app: &App, ingested: IngestedLive) {
    let (load_changed, new_turns) = app.collector_live.apply(&ingested.collector_id, &ingested.report);
    let watchers: Vec<Arc<Account>> = app
        .pool
        .all()
        .into_iter()
        .filter(|a| a.provider == Provider::Antigravity && a.watch.as_deref() == Some(ingested.collector_id.as_str()))
        .collect();
    let routing_strategy = app.cfg().routing;
    let mut watcher_updated = false;
    for turn in &new_turns {
        let matched_watcher = if turn.provider == "antigravity" {
            let want = canonical_watch_key(turn.account_key.as_deref());
            watchers.iter().find(|a| canonical_watch_key(a.watch_account.as_deref()) == want)
        } else {
            None
        };
        let (account_id, account_label) = match matched_watcher {
            Some(acct) => (acct.id.clone(), acct.label.clone()),
            None => (String::new(), format!("{} (T3 Code)", ingested.collector_label.trim())),
        };
        let ts = DateTime::from_timestamp_millis(turn.completed_at_ms).unwrap_or_else(Utc::now);
        let speed: &'static str = match turn.speed.as_deref() {
            Some("fast") => "fast",
            Some("ultrafast") => "ultrafast",
            _ => "standard",
        };
        let usage_completeness: &'static str = match turn.completeness.as_str() {
            "complete" => "complete",
            "partial" => "partial",
            _ => "missing",
        };
        let log = RequestLog {
            id: app.stats.next_id(),
            ts,
            client: "t3_code",
            client_app: Some("T3 Code"),
            client_version: None,
            unavailable: None,
            source: None,
            key: Some(format!("collector:{}", ingested.collector_id)),
            key_label: Some(ingested.collector_label.clone()),
            provider: turn.provider.clone(),
            model: turn.model.clone(),
            account: account_label,
            account_id,
            session_id: Some(turn.session_id.clone()),
            session_source: Some("t3_code"),
            routing_strategy,
            routing_reason: Some("observed_via_collector"),
            routing_warning: None,
            routing_attempts: Vec::new(),
            cache_policy: None,
            cache_diagnostics: None,
            control_downgrades: Vec::new(),
            status: turn.status,
            latency_ms: turn.latency_ms,
            ttft_ms: turn.ttft_ms,
            speed,
            stream_ms: turn.stream_ms,
            input_tokens: turn.tokens.input.unwrap_or(0).saturating_add(turn.tokens.cache_write.unwrap_or(0)),
            output_tokens: turn.tokens.output.unwrap_or(0),
            cache_tokens: turn.tokens.cache_read.unwrap_or(0),
            usage_completeness,
            failure_kind: if turn.status == 499 { Some("downstream_disconnect") } else { None },
            stream: true,
            transport: "collector",
            attempts: 1,
            chunks: 0,
            error: if turn.status >= 500 { Some("Turn failed in T3 Code".into()) } else { None },
        };
        if let Some(acct) = matched_watcher {
            let mut st = acct.state.lock();
            st.counters.record(&log);
            if st.last_used.is_none_or(|prev| ts > prev) {
                st.last_used = Some(ts);
            }
            watcher_updated = true;
        }
        app.stats.record(&log);
        app.broadcast("request", &log);
    }
    if load_changed || !new_turns.is_empty() {
        crate::mgmt::broadcast_live_state(app);
    }
    if watcher_updated {
        app.broadcast("accounts", Value::Null);
    }
}

/// Why nothing that needs a sign-in can be done for a watch-only account.
pub const NO_SIGN_IN: &str =
    "This account only shows the quota its collector reads with Google's own agy CLI; Fusebox has no sign-in for it";

/// A watch-only account's latest reading, as the dashboard shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct View {
    #[serde(skip)]
    pub collector_id: String,
    #[serde(skip)]
    pub account_key: String,
    pub collector_label: String,
    pub revoked: bool,
    /// How the latest read went, and when it was taken.
    pub state: QuotaState,
    pub read_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    /// When the numbers shown were read: the latest good reading, which can be older than
    /// the latest read when the CLI has since lost its sign-in.
    pub numbers_read_at: Option<DateTime<Utc>>,
}

/// The account's `watch` field in the dashboard JSON: the collector, account key, and how
/// its last reading went (`state` is null until one arrives).
pub fn snapshot(collector: &str, account_key: Option<&str>, view: Option<&View>) -> Value {
    let canonical = canonical_watch_key(account_key);
    let view = view.filter(|v| v.collector_id == collector && v.account_key == canonical);
    json!({
        "collector_id": collector,
        "account_key": canonical,
        "collector_label": view.map(|v| v.collector_label.clone()),
        "revoked": view.is_some_and(|v| v.revoked),
        "state": view.map(|v| v.state),
        "read_at": view.map(|v| v.read_at),
        "received_at": view.map(|v| v.received_at),
        "numbers_read_at": view.and_then(|v| v.numbers_read_at),
    })
}

/// Shows a stored reading on every account that watches its collector (and account key),
/// unless an account already shows a newer one. A failed read keeps the last good numbers
/// (shown again after a restart); a revoked collector's numbers are no longer taken.
/// Returns how many accounts changed.
pub fn show(pool: &Pool, stored: &StoredQuota) -> usize {
    let Some(read_at) = DateTime::from_timestamp_millis(stored.report.read_at_ms) else { return 0 };
    let received_at = DateTime::from_timestamp_millis(stored.received_at_ms).unwrap_or(read_at);
    let good = if stored.report.state == QuotaState::Ok { Some(&stored.report) } else { stored.last_good.as_ref() };
    let good = good.filter(|g| g.state == QuotaState::Ok && !stored.revoked);
    let want_key = canonical_watch_key(stored.report.account_key.as_deref());
    let mut shown = 0;
    let watching = pool.all().into_iter().filter(|a| {
        a.provider == Provider::Antigravity
            && a.watch.as_deref() == Some(stored.collector_id.as_str())
            && canonical_watch_key(a.watch_account.as_deref()) == want_key
    });
    for acct in watching {
        let mut st = acct.state.lock();
        let current = st.watch.as_ref().filter(|v| v.collector_id == stored.collector_id && v.account_key == want_key);
        if current.is_some_and(|v| v.read_at > read_at || (v.read_at == read_at && v.revoked == stored.revoked)) {
            continue;
        }
        let mut numbers_read_at = current.and_then(|v| v.numbers_read_at);
        if let Some(good) = good
            && let Some(at) = DateTime::from_timestamp_millis(good.read_at_ms)
            && numbers_read_at.is_none_or(|shown| at > shown)
        {
            crate::quota::reported(&mut st, &good.summary(), good.credits, good.plan.as_ref());
            numbers_read_at = Some(at);
        }
        // A failed read naming another Google account than the last good one's: the plan
        // would be that account's.
        if stored.report.state != QuotaState::Ok
            && let Some(good) = good
            && stored.report.account_label.is_some()
            && good.account_label.is_some()
            && stored.report.account_label != good.account_label
        {
            st.quota.plan = None;
            st.quota.plan_name = None;
        }
        st.watch = Some(View {
            collector_id: stored.collector_id.clone(),
            account_key: want_key.to_string(),
            collector_label: stored.collector_label.clone(),
            revoked: stored.revoked,
            state: stored.report.state,
            read_at,
            received_at,
            numbers_read_at,
        });
        shown += 1;
    }
    shown
}

fn watch_file_name(collector_id: &str, canonical_key: &str) -> String {
    if canonical_key == "antigravity" {
        format!("antigravity-watch-{}.json", &collector_id[..8])
    } else {
        let digest = crate::usage::imports::hash(canonical_key.as_bytes());
        format!("antigravity-watch-{collector_id}-{}.json", &digest[..16])
    }
}

/// Picks a collision-free filename in `auth_dir`, keeping the legacy short name for the
/// default `"antigravity"` instance unless another collector already owns that filename.
fn watch_file_name_for(auth_dir: &std::path::Path, collector_id: &str, canonical_key: &str) -> String {
    let preferred = watch_file_name(collector_id, canonical_key);
    if canonical_key == "antigravity" && std::fs::symlink_metadata(auth_dir.join(&preferred)).is_ok() {
        format!("antigravity-watch-{collector_id}.json")
    } else {
        preferred
    }
}

/// When a collector that already has at least one watch-only Antigravity account reports a
/// newly ready Antigravity instance, creates its watch account file before batch commit so
/// multi-account T3 Code setups appear automatically and attribute their very first batch.
pub async fn auto_create_from_reports(
    app: &App,
    collector_id: &str,
    collector_label: &str,
    candidates: &[collector::QuotaReport],
) {
    if candidates.is_empty() {
        return;
    }
    let Some(store) = app.usage.clone() else { return };
    let _guard = WATCH_FILE_LOCK.lock().await;
    // Recheck collector is active before touching the auth directory.
    if !matches!(collector::collector_label(&store, collector_id.to_string()).await, Ok(Some((_, false)))) {
        return;
    }
    let existing = app.pool.all();
    let mut collector_watches: Vec<String> = existing
        .iter()
        .filter(|a| a.provider == Provider::Antigravity && a.watch.as_deref() == Some(collector_id))
        .map(|a| canonical_watch_key(a.watch_account.as_deref()).to_string())
        .collect();
    if collector_watches.is_empty() {
        return;
    }
    let auth_dir = app.cfg().auth_dir();
    let default_name = format!("Antigravity ({})", collector_label.trim());
    let mut created = 0_usize;
    for report in candidates {
        if report.state != QuotaState::Ok {
            continue;
        }
        let canonical = canonical_watch_key(report.account_key.as_deref());
        if collector_watches.iter().any(|k| k == canonical) {
            let _ = collector::mark_watch_state(&store, collector_id.to_string(), canonical.to_string(), "provisioned")
                .await;
            continue;
        }
        if collector_watches.len() >= collector::MAX_QUOTA_REPORTS {
            break;
        }
        let file = watch_file_name_for(&auth_dir, collector_id, canonical);
        let path = auth_dir.join(&file);
        match crate::accounts::create_watch_file(
            &path,
            collector_id,
            Some(canonical),
            &default_name,
            report.account_label.as_deref(),
        ) {
            Ok(()) => {
                collector_watches.push(canonical.to_string());
                created += 1;
                let _ =
                    collector::mark_watch_state(&store, collector_id.to_string(), canonical.to_string(), "provisioned")
                        .await;
            }
            Err(e) => {
                tracing::warn!(
                    collector = collector_id,
                    account = canonical,
                    "auto-creating watch account failed (will retry): {e}"
                );
            }
        }
    }
    if created > 0 {
        app.reload_accounts();
    }
}

/// Shows the stored readings of one collector, or of all of them (at start-up), and syncs
/// reported Google email / display names onto matching watch-only credential files.
pub async fn refresh(app: &App, collector: Option<String>) -> anyhow::Result<()> {
    let Some(store) = app.usage.clone() else { return Ok(()) };
    let reports = collector::quota_reports(&store, collector).await?;
    let mut renamed = false;
    {
        let _guard = WATCH_FILE_LOCK.lock().await;
        let accounts = app.pool.all();
        for stored in &reports {
            if stored.revoked {
                continue;
            }
            let label = stored
                .report
                .account_label
                .as_deref()
                .or_else(|| stored.last_good.as_ref().and_then(|g| g.account_label.as_deref()));
            let Some(label) = label else { continue };
            let want_key = canonical_watch_key(stored.report.account_key.as_deref());
            for acct in accounts.iter().filter(|a| {
                a.provider == Provider::Antigravity
                    && a.watch.as_deref() == Some(stored.collector_id.as_str())
                    && canonical_watch_key(a.watch_account.as_deref()) == want_key
            }) {
                if let Some(path) = &acct.path {
                    let _refreshing = acct.refresh_lock.lock().await;
                    if matches!(
                        crate::accounts::update_watch_identity(path, &stored.collector_id, want_key, label),
                        Ok(true)
                    ) {
                        renamed = true;
                    }
                }
            }
        }
        if renamed {
            app.reload_accounts();
        }
    }
    let shown: usize = reports.iter().map(|stored| show(&app.pool, stored)).sum();
    if shown > 0 || renamed {
        app.broadcast("accounts", Value::Null);
    }
    Ok(())
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

/// The collector a link names, if it can be linked: it exists and isn't revoked.
async fn linkable(app: &App, id: &str) -> Result<String, Box<Response>> {
    let refuse = |status, msg: &str| Err(Box::new(err(status, msg)));
    let Some(store) = app.usage.clone() else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "Collectors need usage analytics, which are off");
    };
    let Ok(id) = uuid::Uuid::parse_str(id.trim()) else {
        return refuse(StatusCode::BAD_REQUEST, "A collector ID is required");
    };
    match collector::collector_label(&store, id.to_string()).await {
        Ok(Some((label, false))) => Ok(label),
        Ok(Some((_, true))) => refuse(StatusCode::CONFLICT, "That collector was revoked"),
        Ok(None) => refuse(StatusCode::NOT_FOUND, "There is no such collector"),
        Err(_) => refuse(StatusCode::SERVICE_UNAVAILABLE, "Usage storage unavailable"),
    }
}

/// What a watch-only account shows comes from one collector: a new source starts empty.
fn forget_reading(acct: &Account) {
    let mut st = acct.state.lock();
    st.watch = None;
    st.quota.limits.retain(|l| !l.id.starts_with("antigravity:"));
    st.quota.windows.clear();
    st.quota.plan = None;
    st.quota.plan_name = None;
}

fn account_json(app: &App, id: &str) -> Response {
    match app.pool.get(id) {
        Some(acct) => Json(acct.snapshot()).into_response(),
        None => err(StatusCode::INTERNAL_SERVER_ERROR, "The account could not be loaded again"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkBody {
    /// The collector whose readings the account shows from now on; null ends that.
    collector_id: Option<String>,
    /// Optional per-instance account key within the collector (default: `"antigravity"`).
    #[serde(default)]
    account_key: Option<String>,
}

/// `POST /api/accounts/{id}/watch`: makes an Antigravity account watch-only for a collector
/// (removing its sign-in from its file), or ends that, leaving it switched off until
/// someone signs in to it again.
pub async fn link(State(app): State<Arc<App>>, Path(id): Path<String>, Json(body): Json<LinkBody>) -> Response {
    let account_key = match body.account_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(k) if !valid_account_key(k) => return err(StatusCode::BAD_REQUEST, "Invalid watch account key"),
        Some("antigravity") | None => None,
        Some(k) => Some(k.to_string()),
    };
    let canonical_key = canonical_watch_key(account_key.as_deref());
    let collector = {
        let _watch_guard = WATCH_FILE_LOCK.lock().await;
        let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
        if acct.provider != Provider::Antigravity {
            return err(StatusCode::BAD_REQUEST, "Only Antigravity accounts can show a collector's quota");
        }
        let Some(path) = acct.path.clone() else {
            return err(StatusCode::BAD_REQUEST, "Only accounts kept in the auth folder can show a collector's quota");
        };
        let collector = match &body.collector_id {
            Some(cid) => {
                if let Err(response) = linkable(&app, cid).await {
                    return *response;
                }
                let parsed = uuid::Uuid::parse_str(cid.trim()).map(|u| u.to_string()).unwrap_or_default();
                if let Some(store) = app.usage.clone() {
                    match collector::quota_reports(&store, Some(parsed.clone())).await {
                        Ok(reports)
                            if !reports.is_empty()
                                && !reports
                                    .iter()
                                    .any(|r| canonical_watch_key(r.report.account_key.as_deref()) == canonical_key) =>
                        {
                            return err(
                                StatusCode::BAD_REQUEST,
                                "That collector has no reading for that account instance",
                            );
                        }
                        Err(_) => return err(StatusCode::SERVICE_UNAVAILABLE, "Usage storage unavailable"),
                        _ => {}
                    }
                }
                if app.pool.all().iter().any(|other| {
                    other.id != id
                        && other.provider == Provider::Antigravity
                        && other.watch.as_deref() == Some(parsed.as_str())
                        && canonical_watch_key(other.watch_account.as_deref()) == canonical_key
                }) {
                    return err(StatusCode::CONFLICT, "Another account already shows this collector's quota");
                }
                Some(parsed)
            }
            None if acct.watch.is_none() => return account_json(&app, &id),
            None => None,
        };
        if collector.is_some() && collector == acct.watch && account_key == acct.watch_account {
            return account_json(&app, &id);
        }
        // A refresh already running could save its tokens after the file loses them: let it
        // finish first, as deleting an account does, and drop any save it left pending.
        let refreshing = acct.refresh_lock.lock().await;
        let written = {
            let mut pending = acct.pending_oauth_save.lock();
            *pending = None;
            crate::accounts::set_file_watch(&path, collector.as_deref(), account_key.as_deref())
        };
        drop(refreshing);
        if let Err(e) = written {
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save the account: {e}"));
        }
        if let (Some(cid), Some(store)) = (&collector, app.usage.clone()) {
            let _ = collector::mark_watch_state(&store, cid.clone(), canonical_key.to_string(), "provisioned").await;
        }
        forget_reading(&acct);
        app.reload_accounts();
        collector
    };
    if let Some(cid) = collector
        && let Err(e) = refresh(&app, Some(cid)).await
    {
        tracing::warn!("showing a collector's quota failed: {e:#}");
    }
    app.broadcast("accounts", Value::Null);
    account_json(&app, &id)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    #[serde(default)]
    account_key: Option<String>,
}

/// `POST /api/usage/collectors/{id}/watch-account`: a new watch-only Antigravity account
/// for a collector (and optional per-instance `account_key`), for when Fusebox has no
/// account for that Google sign-in yet. Accepts either `{}` / `{"account_key": ...}` or an
/// empty body (for legacy clients).
pub async fn create(State(app): State<Arc<App>>, Path(collector_id): Path<String>, body: Bytes) -> Response {
    let parsed: CreateBody = if body.iter().all(u8::is_ascii_whitespace) {
        CreateBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(b) => b,
            Err(_) => return err(StatusCode::BAD_REQUEST, "Invalid watch account request body"),
        }
    };
    let canonical = match parsed.account_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(k) if !valid_account_key(k) => return err(StatusCode::BAD_REQUEST, "Invalid watch account key"),
        Some(k) => k.to_string(),
        None => "antigravity".to_string(),
    };
    let (cid, name) = {
        let _watch_guard = WATCH_FILE_LOCK.lock().await;
        let label = match linkable(&app, &collector_id).await {
            Ok(label) => label,
            Err(response) => return *response,
        };
        let cid = uuid::Uuid::parse_str(collector_id.trim()).map(|u| u.to_string()).unwrap_or_default();
        if app.pool.all().iter().any(|a| {
            a.provider == Provider::Antigravity
                && a.watch.as_deref() == Some(cid.as_str())
                && canonical_watch_key(a.watch_account.as_deref()) == canonical
        }) {
            return err(StatusCode::CONFLICT, "An account already shows this collector's quota");
        }
        let stored_label = if let Some(store) = app.usage.clone() {
            collector::quota_reports(&store, Some(cid.clone())).await.ok().and_then(|reports| {
                reports
                    .into_iter()
                    .find(|r| canonical_watch_key(r.report.account_key.as_deref()) == canonical)
                    .and_then(|r| r.report.account_label.or_else(|| r.last_good.and_then(|g| g.account_label)))
            })
        } else {
            None
        };
        let default_name = format!("Antigravity ({})", label.trim());
        let auth_dir = app.cfg().auth_dir();
        let name = watch_file_name_for(&auth_dir, &cid, &canonical);
        let path = auth_dir.join(&name);
        if let Err(e) =
            crate::accounts::create_watch_file(&path, &cid, Some(&canonical), &default_name, stored_label.as_deref())
        {
            let status = if e.kind() == std::io::ErrorKind::AlreadyExists {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            return err(status, format!("Could not create the account: {e}"));
        }
        if let Some(store) = app.usage.clone() {
            let _ = collector::mark_watch_state(&store, cid.clone(), canonical.clone(), "provisioned").await;
        }
        app.reload_accounts();
        (cid, name)
    };
    if let Err(e) = refresh(&app, Some(cid)).await {
        tracing::warn!("showing a collector's quota failed: {e:#}");
    }
    account_json(&app, &format!("file:{name}"))
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
