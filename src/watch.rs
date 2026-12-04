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
use crate::usage::collector::{self, IngestedLive, QuotaState, StoredQuota};
use crate::usage::t3::{LiveActiveRun, LiveProviderSessions, LiveReport, LiveTurn};

/// How long a collector's live active/session counts stay valid without a fresh report.
pub const LIVE_TTL: Duration = Duration::from_secs(60);
const SEEN_TURN_LIMIT: usize = 512;

/// In-memory live telemetry reported by collectors (e.g. T3 Code active runs and turns).
#[derive(Default)]
pub struct CollectorLive {
    entries: Mutex<HashMap<String, CollectorLiveEntry>>,
}

struct CollectorLiveEntry {
    received_at: Instant,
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

    /// `(in_flight, sessions_5m, ongoing_30m)` for one collector and provider, or zeroes when expired.
    pub fn account_activity(&self, collector_id: &str, provider: &str) -> (usize, usize, usize) {
        let entries = self.entries.lock();
        let Some(entry) = entries.get(collector_id).filter(|e| e.received_at.elapsed() <= LIVE_TTL) else {
            return (0, 0, 0);
        };
        let in_flight = entry.active.iter().filter(|r| r.provider == provider).count();
        let (s5, s30) = entry
            .sessions
            .iter()
            .find(|s| s.provider == provider)
            .map(|s| (s.sessions_5m as usize, s.ongoing_30m as usize))
            .unwrap_or((0, 0));
        (in_flight, s5, s30)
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
            active: Vec::new(),
            sessions: Vec::new(),
            seen_turns: VecDeque::new(),
            seen_set: HashSet::new(),
        });
        let was_expired = entry.received_at.elapsed() > LIVE_TTL;
        let load_changed = (was_expired && (!report.active.is_empty() || !report.sessions.is_empty()))
            || entry.active != report.active
            || entry.sessions != report.sessions;
        entry.received_at = now;
        entry.active = report.active.clone();
        entry.sessions = report.sessions.clone();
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

/// Applies a live T3 Code snapshot from a collector to Fusebox's live dashboard state
/// (`active`, `account_load`, `Stats`, watch-only account counters, and WebSocket feeds).
pub fn apply_live(app: &App, ingested: IngestedLive) {
    let (load_changed, new_turns) = app.collector_live.apply(&ingested.collector_id, &ingested.report);
    let watcher =
        app.pool.all().into_iter().find(|a| {
            a.provider == Provider::Antigravity && a.watch.as_deref() == Some(ingested.collector_id.as_str())
        });
    let routing_strategy = app.cfg().routing;
    let mut watcher_updated = false;
    for turn in &new_turns {
        let matched_watcher = watcher.as_ref().filter(|_| turn.provider == "antigravity");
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

/// The account's `watch` field in the dashboard JSON: the collector, and how its last
/// reading went (`state` is null until one arrives).
pub fn snapshot(collector: &str, view: Option<&View>) -> Value {
    let view = view.filter(|v| v.collector_id == collector);
    json!({
        "collector_id": collector,
        "collector_label": view.map(|v| v.collector_label.clone()),
        "revoked": view.is_some_and(|v| v.revoked),
        "state": view.map(|v| v.state),
        "read_at": view.map(|v| v.read_at),
        "received_at": view.map(|v| v.received_at),
        "numbers_read_at": view.and_then(|v| v.numbers_read_at),
    })
}

/// Shows a stored reading on every account that watches its collector, unless an account
/// already shows a newer one. A failed read keeps the last good numbers (shown again after
/// a restart); a revoked collector's numbers are no longer taken. Returns how many
/// accounts changed.
pub fn show(pool: &Pool, stored: &StoredQuota) -> usize {
    let Some(read_at) = DateTime::from_timestamp_millis(stored.report.read_at_ms) else { return 0 };
    let received_at = DateTime::from_timestamp_millis(stored.received_at_ms).unwrap_or(read_at);
    let good = if stored.report.state == QuotaState::Ok { Some(&stored.report) } else { stored.last_good.as_ref() };
    let good = good.filter(|g| g.state == QuotaState::Ok && !stored.revoked);
    let mut shown = 0;
    let watching = pool
        .all()
        .into_iter()
        .filter(|a| a.provider == Provider::Antigravity && a.watch.as_deref() == Some(stored.collector_id.as_str()));
    for acct in watching {
        let mut st = acct.state.lock();
        let current = st.watch.as_ref().filter(|v| v.collector_id == stored.collector_id);
        if current.is_some_and(|v| v.read_at > read_at || (v.read_at == read_at && v.revoked == stored.revoked)) {
            continue;
        }
        let mut numbers_read_at = current.and_then(|v| v.numbers_read_at);
        if let Some(good) = good
            && let Some(at) = DateTime::from_timestamp_millis(good.read_at_ms)
            && numbers_read_at.is_none_or(|shown| at > shown)
        {
            crate::quota::reported(&mut st, &good.summary(), good.credits);
            numbers_read_at = Some(at);
        }
        st.watch = Some(View {
            collector_id: stored.collector_id.clone(),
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

/// Shows the stored readings of one collector, or of all of them (at start-up).
pub async fn refresh(app: &App, collector: Option<String>) -> anyhow::Result<()> {
    let Some(store) = app.usage.clone() else { return Ok(()) };
    let reports = collector::quota_reports(&store, collector).await?;
    let shown: usize = reports.iter().map(|stored| show(&app.pool, stored)).sum();
    if shown > 0 {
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
}

/// `POST /api/accounts/{id}/watch`: makes an Antigravity account watch-only for a collector
/// (removing its sign-in from its file), or ends that, leaving it switched off until
/// someone signs in to it again.
pub async fn link(State(app): State<Arc<App>>, Path(id): Path<String>, Json(body): Json<LinkBody>) -> Response {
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
            Some(uuid::Uuid::parse_str(cid.trim()).map(|u| u.to_string()).unwrap_or_default())
        }
        None if acct.watch.is_none() => return account_json(&app, &id),
        None => None,
    };
    if collector.is_some() && collector == acct.watch {
        return account_json(&app, &id);
    }
    // A refresh already running could save its tokens after the file loses them: let it
    // finish first, as deleting an account does, and drop any save it left pending.
    let refreshing = acct.refresh_lock.lock().await;
    let written = {
        let mut pending = acct.pending_oauth_save.lock();
        *pending = None;
        crate::accounts::set_file_watch(&path, collector.as_deref())
    };
    drop(refreshing);
    if let Err(e) = written {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save the account: {e}"));
    }
    forget_reading(&acct);
    app.reload_accounts();
    if let Some(cid) = collector
        && let Err(e) = refresh(&app, Some(cid)).await
    {
        tracing::warn!("showing a collector's quota failed: {e:#}");
    }
    app.broadcast("accounts", Value::Null);
    account_json(&app, &id)
}

/// `POST /api/usage/collectors/{id}/watch-account`: a new watch-only Antigravity account
/// for a collector, for when Fusebox has no account for that Google sign-in yet.
pub async fn create(State(app): State<Arc<App>>, Path(collector_id): Path<String>) -> Response {
    let label = match linkable(&app, &collector_id).await {
        Ok(label) => label,
        Err(response) => return *response,
    };
    let cid = uuid::Uuid::parse_str(collector_id.trim()).map(|u| u.to_string()).unwrap_or_default();
    if app.pool.all().iter().any(|a| a.watch.as_deref() == Some(cid.as_str())) {
        return err(StatusCode::CONFLICT, "An account already shows this collector's quota");
    }
    let name = format!("antigravity-watch-{}.json", &cid[..8]);
    let path = app.cfg().auth_dir().join(&name);
    if let Err(e) = crate::accounts::create_watch_file(&path, &cid, &format!("Antigravity ({})", label.trim())) {
        let status = if e.kind() == std::io::ErrorKind::AlreadyExists {
            StatusCode::CONFLICT
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        return err(status, format!("Could not create the account: {e}"));
    }
    app.reload_accounts();
    if let Err(e) = refresh(&app, Some(cid)).await {
        tracing::warn!("showing a collector's quota failed: {e:#}");
    }
    account_json(&app, &format!("file:{name}"))
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
