//! Watch-only accounts.
//!
//! Google's terms forbid using an Antigravity sign-in outside Google's own programs, so
//! Fusebox can't ask Google for an Antigravity account's quota itself. A usage collector
//! can: it runs Google's own `agy` CLI on its machine (`agy -p /quota`, a read-only answer
//! that starts no agent turn) and sends what the CLI printed. An Antigravity credential
//! file that names that collector (`quota_collector`) shows those readings.
//!
//! Such an account has no sign-in in Fusebox: any tokens in its file are never loaded,
//! linking one removes them, it is out of rotation like a disabled account, and every
//! path that would reach Google for it (refreshes, quota and plan reads, model lists,
//! tests) refuses.
//!
//! The collector reads only when someone asks: pressing Refresh on the account (or
//! linking it) leaves a request here, the collector finds it in the answer to its next
//! batch, runs `agy` once and sends what it read. Nothing reads on a timer: Google asks
//! that `agy -p /quota` not be polled unattended, as each run refreshes the quota from its
//! servers.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::accounts::{Account, Pool, Provider};
use crate::state::App;
use crate::usage::collector::{self, QuotaState, StoredQuota};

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

/// The account's `watch` field in the dashboard JSON: the collector, how its last reading
/// went (`state` is null until one arrives), whether it can read now and the read asked
/// of it, if any.
pub fn snapshot(collector: &str, view: Option<&View>) -> Value {
    let view = view.filter(|v| v.collector_id == collector);
    let now = Utc::now().timestamp_millis();
    let (can_read, requested_at) = {
        let readers = READERS.lock();
        let reader = readers.get(collector);
        (
            reader.is_some_and(|r| r.reads_now(now)),
            reader.and_then(|r| r.pending(now)).and_then(DateTime::from_timestamp_millis),
        )
    };
    let revoked = view.is_some_and(|v| v.revoked) || REVOKED.lock().contains(collector);
    json!({
        "collector_id": collector,
        "collector_label": view.map(|v| v.collector_label.clone()),
        "revoked": revoked,
        "state": view.map(|v| v.state),
        "read_at": view.map(|v| v.read_at),
        "received_at": view.map(|v| v.received_at),
        "numbers_read_at": view.and_then(|v| v.numbers_read_at),
        "can_read": can_read && !revoked,
        "requested_at": if revoked { None } else { requested_at },
    })
}

/// How long a read request waits for its collector before it lapses.
pub const REQUEST_LAPSES_MS: i64 = 5 * 60_000;
/// A collector reads on request while it keeps in touch: it sends a batch every 30 seconds.
const READER_GONE_MS: i64 = 2 * 60_000;
/// No new read is asked for within this long of the last reading.
pub const READ_GAP_MS: i64 = 60_000;

/// What the server knows of a collector's reads. Kept in memory: after a restart a
/// collector is known again with its next batch, and a lost request is asked again.
#[derive(Debug, Default)]
struct Reader {
    /// When it last sent a batch saying it reads on request.
    seen_ms: Option<i64>,
    /// The read asked of it and not yet answered: when it was asked, which is also the
    /// token the collector answers (each new one is larger).
    requested_ms: Option<i64>,
    last_token_ms: i64,
}

impl Reader {
    fn reads_now(&self, now: i64) -> bool {
        self.seen_ms.is_some_and(|seen| now - seen < READER_GONE_MS)
    }
    fn pending(&self, now: i64) -> Option<i64> {
        self.requested_ms.filter(|at| now - at < REQUEST_LAPSES_MS)
    }
}

static READERS: LazyLock<parking_lot::Mutex<HashMap<String, Reader>>> = LazyLock::new(Default::default);
static REVOKED: LazyLock<parking_lot::Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Called immediately when a collector is revoked: drops it from live readers, marks every
/// watching account revoked (even those that never received a reading), and notifies dashboards.
pub fn revoke(app: &App, collector_id: &str) {
    let had_reader = READERS.lock().remove(collector_id).is_some();
    REVOKED.lock().insert(collector_id.to_string());
    let mut affected = had_reader;
    for acct in app.pool.all() {
        if acct.watch.as_deref() == Some(collector_id) {
            affected = true;
            if let Some(view) = acct.state.lock().watch.as_mut()
                && view.collector_id == collector_id
            {
                view.revoked = true;
            }
        }
    }
    if affected {
        app.broadcast("accounts", Value::Null);
    }
}

/// Whether a collector reads quota on request now.
pub fn reads_now(collector: &str) -> bool {
    READERS.lock().get(collector).is_some_and(|r| r.reads_now(Utc::now().timestamp_millis()))
}

/// A collector's batch was stored. Notes whether it reads on request, ends the read it
/// was asked for when the batch brought a reading, and returns the read still asked of
/// it (the token it answers), if it reads on request.
pub fn contact(collector: &str, reads_on_request: bool, brought_reading: bool) -> Option<i64> {
    let now = Utc::now().timestamp_millis();
    let mut readers = READERS.lock();
    let reader = readers.entry(collector.to_string()).or_default();
    if brought_reading {
        reader.requested_ms = None;
    }
    if !reads_on_request {
        reader.seen_ms = None;
        return None;
    }
    reader.seen_ms = Some(now);
    reader.pending(now)
}

/// Asks a collector for a read, unless one is already asked or it can't read now.
/// `Ok(true)` when a new request was made, `Ok(false)` when one was already waiting.
fn ask(collector: &str) -> Result<bool, ()> {
    let now = Utc::now().timestamp_millis();
    let mut readers = READERS.lock();
    let reader = readers.entry(collector.to_string()).or_default();
    if !reader.reads_now(now) {
        return Err(());
    }
    if reader.pending(now).is_some() {
        return Ok(false);
    }
    let token = now.max(reader.last_token_ms + 1);
    reader.requested_ms = Some(token);
    reader.last_token_ms = token;
    Ok(true)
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

/// Shows the stored readings of one collector, or of all of them (at start-up). Returns
/// how many accounts changed.
pub async fn refresh(app: &App, collector: Option<String>) -> anyhow::Result<usize> {
    let Some(store) = app.usage.clone() else { return Ok(0) };
    // Rebuild persistent revoked-collector state from storage so collectors revoked
    // before ever uploading a quota reading still show `revoked: true` after a restart.
    match &collector {
        None => {
            let revoked = collector::revoked_ids(&store).await?;
            REVOKED.lock().extend(revoked);
        }
        Some(id) => {
            if let Ok(Some((_, true))) = collector::collector_label(&store, id.clone()).await {
                REVOKED.lock().insert(id.clone());
            }
        }
    }
    let reports = collector::quota_reports(&store, collector).await?;
    let shown: usize = reports.iter().map(|stored| show(&app.pool, stored)).sum();
    if shown > 0 {
        app.broadcast("accounts", Value::Null);
    }
    Ok(shown)
}

/// `POST /api/accounts/{id}/watch/read`: asks the account's collector to read the quota
/// with `agy`, once. Answers with the account, whose `watch.requested_at` shows the
/// request until the reading arrives, usually within a minute. A reading that arrived in
/// the last minute is as good as a new one, so none is asked then.
pub async fn read(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    let Some(collector) = acct.watch.clone() else {
        return err(StatusCode::BAD_REQUEST, "This account doesn't show a collector's quota");
    };
    let label = match linkable(&app, &collector).await {
        Ok(label) => label,
        Err(response) => return *response,
    };
    let fresh =
        acct.state.lock().watch.as_ref().is_some_and(|v| {
            v.collector_id == collector && (Utc::now() - v.received_at).num_milliseconds() < READ_GAP_MS
        });
    if !fresh {
        match ask(&collector) {
            Ok(true) => app.broadcast("accounts", Value::Null),
            Ok(false) => {}
            Err(()) => {
                return err(
                    StatusCode::CONFLICT,
                    format!(
                        "{} can't read the quota now: its collector is offline, or runs without --antigravity-quota",
                        label.trim()
                    ),
                );
            }
        }
    }
    account_json(&app, &id)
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
    if let Some(cid) = collector {
        if let Err(e) = refresh(&app, Some(cid.clone())).await {
            tracing::warn!("showing a collector's quota failed: {e:#}");
        }
        // Linking is someone asking to see this quota: read it now if the collector can.
        let _ = ask(&cid);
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
    if let Err(e) = refresh(&app, Some(cid.clone())).await {
        tracing::warn!("showing a collector's quota failed: {e:#}");
    }
    if ask(&cid) == Ok(true) {
        app.broadcast("accounts", Value::Null);
    }
    account_json(&app, &format!("file:{name}"))
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
