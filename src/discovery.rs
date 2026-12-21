//! Model lists from the providers themselves, so a new Claude or Codex model is
//! listed (and its thinking rules known) without waiting for a Fusebox release. An
//! Antigravity account's list is the whole of what it serves (see
//! `Account::lists_own_models`): Google offers each account its own models.
//!
//! Checks are rare. Each signed-in account asks once every 6 hours, spread by up
//! to an hour so accounts don't ask together; failures retry after 15 minutes,
//! doubling up to that interval. Lists survive restarts in
//! `<auth-dir>/.model-lists.state`, so a deploy asks nothing. Codex marks a changed
//! list with `x-models-etag` on ordinary responses; that brings the next check
//! forward, but no check of one account follows another within 10 minutes.
//!
//! Models added from the dashboard (`extra-models`) are removed from config.yaml
//! once this release or a provider list has them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use futures::{StreamExt, stream};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::accounts::{Account, Credential, Provider};
use crate::state::App;

const STATE_FILE: &str = ".model-lists.state";
const CLAUDE_MODELS: &str = "https://api.anthropic.com/v1/models?limit=1000";
/// Between successful checks of one account.
const EVERY: i64 = 6 * 3600;
/// Added to `EVERY` at random so accounts drift apart.
const SPREAD: i64 = 3600;
const FIRST_RETRY: i64 = 15 * 60;
/// The least time between two checks of one account, whatever asked for them.
const MIN_GAP: i64 = 10 * 60;
/// Dashboard notes about removed `extra-models` entries are kept this long.
const REMOVED_KEEP_DAYS: i64 = 30;
/// Shared by automatic checks and overlapping dashboard checks.
const REFRESH_CONCURRENCY: usize = 4;

/// One model as a provider lists it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Listed {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Claude's `thinking.types.disabled` rule. Missing means the provider hasn't said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_always_on: Option<bool>,
    /// Effort levels the model takes, when the provider says.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "crate::model_catalog::Capabilities::is_empty")]
    pub capabilities: crate::model_catalog::Capabilities,
    /// Full provider template for Codex catalogs; never included in management lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<Value>,
}

mod arc_vec {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serializer, ser::SerializeSeq};

    use super::Listed;

    pub fn serialize<S: Serializer>(items: &[Arc<Listed>], serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(items.len()))?;
        for item in items {
            seq.serialize_element(item.as_ref())?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Arc<Listed>>, D::Error> {
        Ok(Vec::<Listed>::deserialize(deserializer)?.into_iter().map(Arc::new).collect())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Entry {
    #[serde(with = "arc_vec")]
    models: Vec<Arc<Listed>>,
    #[serde(default)]
    provider: Option<String>,
    /// Last attempt, successful or not.
    checked_at: Option<DateTime<Utc>>,
    /// Last successful fetch.
    fetched_at: Option<DateTime<Utc>>,
    next_at: Option<DateTime<Utc>>,
    failures: u32,
    /// Codex's list version, compared with the `x-models-etag` responses carry.
    etag: Option<String>,
    /// Codex `client_version` this list was fetched with; a newer release triggers a refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_version: Option<String>,
    /// The credential the list was read for: a file signed in as someone else starts afresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<String>,
}

/// Ordering key for preferring the freshest Codex discovery entry across accounts.
pub(crate) type Freshness = (Option<(u32, u32, u32)>, Option<DateTime<Utc>>);
pub(crate) type RouteEntry = (Provider, Option<(Arc<Listed>, Freshness)>);
pub(crate) type AccountSnapshot = Option<(Vec<Arc<Listed>>, Freshness)>;

impl Entry {
    /// Read for the credential the account has now (lists saved before this was kept count).
    fn belongs(&self, identity: &str) -> bool {
        self.identity.as_deref().is_none_or(|id| id == identity)
    }

    fn freshness(&self) -> Freshness {
        (self.client_version.as_deref().and_then(crate::clients::parse), self.fetched_at)
    }

    fn codex_version_stale(&self, acct: &Account) -> bool {
        acct.provider == Provider::Codex
            && self.client_version.as_deref().and_then(crate::clients::parse)
                < crate::clients::parse(&crate::clients::codex_version())
    }
}

fn identity(acct: &Account) -> String {
    acct.state.lock().credential_identity.clone()
}

/// An `extra-models` entry dropped because Fusebox came to know the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Removed {
    pub provider: String,
    pub model: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    accounts: BTreeMap<String, Entry>,
    #[serde(default)]
    removed: Vec<Removed>,
    /// Newest Claude Code and Codex releases seen from the user's clients (`clients`).
    #[serde(default)]
    clients: BTreeMap<String, String>,
}

pub struct Store {
    path: PathBuf,
    stored: Mutex<Stored>,
    /// The removals that last failed to save, so a read-only config.yaml warns once.
    unsaved: Mutex<Vec<(String, String)>>,
    refreshing: Mutex<HashSet<String>>,
    refresh_slots: tokio::sync::Semaphore,
}

/// Cancellation releases both the account claim and the shared concurrency slot.
struct RefreshPermit<'a> {
    store: &'a Store,
    account: &'a str,
    _slot: tokio::sync::SemaphorePermit<'a>,
}

impl Drop for RefreshPermit<'_> {
    fn drop(&mut self) {
        self.store.refreshing.lock().remove(self.account);
    }
}

/// What the provider lists say about Claude models, for request building.
static CAPS: LazyLock<RwLock<HashMap<String, Arc<Listed>>>> = LazyLock::new(Default::default);

/// Whether the provider lists thinking as mandatory. None until the provider reports this capability.
pub fn thinking_always_on(model: &str) -> Option<bool> {
    CAPS.read().get(&model.to_ascii_lowercase()).and_then(|m| m.thinking_always_on)
}

/// The provider lists `model`'s effort levels and `effort` isn't one of them.
pub fn lacks_effort(model: &str, effort: &str) -> bool {
    CAPS.read()
        .get(&model.to_ascii_lowercase())
        .is_some_and(|m| !m.efforts.is_empty() && !m.efforts.iter().any(|e| e == effort))
}

/// A name a client can send as a model: letters, digits and `.-_:`, no prefix slash.
pub fn valid_model_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

/// Signed-in Claude and Codex accounts on the official endpoints, and Antigravity sign-ins,
/// have a model list. An account Google holds out (suspended, or to be verified) is not asked.
fn eligible(acct: &Account) -> bool {
    if !matches!(acct.provider, Provider::Claude | Provider::Codex | Provider::Antigravity) {
        return false;
    }
    let official = match &*acct.cred.read() {
        Credential::OAuth(o) => o.base_url.is_none() || acct.provider == Provider::Antigravity,
        Credential::ApiKey { .. } => false,
    };
    official && !acct.state.lock().disabled && acct.google_hold().is_none()
}

fn next_after_success(now: DateTime<Utc>) -> DateTime<Utc> {
    now + chrono::Duration::seconds(EVERY + (rand::random::<u64>() % SPREAD as u64) as i64)
}

fn next_after_failure(now: DateTime<Utc>, failures: u32) -> DateTime<Utc> {
    let wait = FIRST_RETRY.saturating_mul(1 << failures.saturating_sub(1).min(8)).min(EVERY);
    now + chrono::Duration::seconds(wait)
}

impl Store {
    #[cfg(test)]
    pub fn listed(&self, account: &Account, model: &str) -> Option<Arc<Listed>> {
        if !eligible(account) {
            return None;
        }
        let stored = self.stored.lock();
        let entry = stored.accounts.get(&account.id)?;
        if entry.provider.as_deref().is_some_and(|p| Provider::parse(p) != Some(account.provider)) {
            return None;
        }
        entry.models.iter().find(|m| m.id.eq_ignore_ascii_case(model)).cloned()
    }

    /// Look up discovered entries for a batch of `(account, canonical_model)` pairs
    /// under a single store lock, returning `Arc<Listed>` without deep-cloning templates.
    pub(crate) fn listed_batch(&self, matched: &[(Arc<Account>, String)]) -> Vec<RouteEntry> {
        let eligible_flags: Vec<bool> = matched.iter().map(|(a, _)| eligible(a)).collect();
        let stored = self.stored.lock();
        matched
            .iter()
            .zip(eligible_flags)
            .map(|((account, canonical), ok)| {
                let found = if ok {
                    stored
                        .accounts
                        .get(&account.id)
                        .filter(|entry| {
                            entry.provider.as_deref().is_none_or(|p| Provider::parse(p) == Some(account.provider))
                        })
                        .and_then(|entry| {
                            let listed = entry.models.iter().find(|m| m.id.eq_ignore_ascii_case(canonical)).cloned()?;
                            Some((listed, entry.freshness()))
                        })
                } else {
                    None
                };
                (account.provider, found)
            })
            .collect()
    }

    /// Snapshot each eligible account's `Arc<Listed>` vector under one lock for
    /// multi-model catalog construction without repeated locking or template clones.
    pub(crate) fn snapshot_for(&self, accounts: &[Arc<Account>]) -> Vec<AccountSnapshot> {
        let eligible_flags: Vec<bool> = accounts.iter().map(|a| eligible(a)).collect();
        let stored = self.stored.lock();
        accounts
            .iter()
            .zip(eligible_flags)
            .map(|(account, ok)| {
                if !ok {
                    return None;
                }
                let entry = stored.accounts.get(&account.id)?;
                if entry.provider.as_deref().is_some_and(|p| Provider::parse(p) != Some(account.provider)) {
                    return None;
                }
                Some((entry.models.clone(), entry.freshness()))
            })
            .collect()
    }
    pub fn load(auth_dir: &Path) -> Self {
        let path = auth_dir.join(STATE_FILE);
        let stored: Stored = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                tracing::warn!("{} is unreadable ({e}); model lists are fetched again", path.display());
                Stored::default()
            }),
            Err(_) => Stored::default(),
        };
        crate::clients::restore(&stored.clients);
        let store = Self {
            path,
            stored: Mutex::new(stored),
            unsaved: Mutex::default(),
            refreshing: Mutex::default(),
            refresh_slots: tokio::sync::Semaphore::new(REFRESH_CONCURRENCY),
        };
        store.publish_caps();
        store
    }

    fn save(&self, stored: &Stored) {
        let result = serde_json::to_vec(stored)
            .map_err(anyhow::Error::from)
            .and_then(|b| crate::files::write_private(&self.path, &b));
        if let Err(e) = result {
            tracing::warn!("could not save {}: {e}", self.path.display());
        }
    }

    /// Puts the stored lists on the accounts, e.g. after a restart or an account reload.
    pub fn apply(&self, pool: &crate::accounts::Pool) {
        for acct in pool.all() {
            if !matches!(acct.provider, Provider::Claude | Provider::Codex | Provider::Antigravity) {
                continue;
            }
            let identity = identity(&acct);
            let ids: Vec<String> = self
                .stored
                .lock()
                .accounts
                .get(&acct.id)
                .filter(|e| e.belongs(&identity))
                .map(|e| e.models.iter().map(|m| m.id.clone()).collect())
                .unwrap_or_default();
            let mut discovered = acct.discovered.write();
            if *discovered != ids {
                *discovered = ids;
            }
        }
    }

    /// Models only leave a list when they retire, so what was learned stays.
    fn publish_caps(&self) {
        let stored = self.stored.lock();
        let mut caps = CAPS.write();
        // Antigravity lists names only; its entries must not stand in for a vendor's rules.
        let vendor = |e: &&Entry| e.provider.as_deref() != Some(Provider::Antigravity.as_str());
        for m in stored.accounts.values().filter(vendor).flat_map(|e| &e.models) {
            caps.insert(m.id.to_ascii_lowercase(), m.clone());
        }
    }

    /// The account's list is due: never fetched, its time has come, or Codex reported
    /// a different list version. Never within `MIN_GAP` of the last attempt.
    pub fn due(&self, acct: &Account, now: DateTime<Utc>) -> bool {
        self.checkable(acct, now, false)
    }

    /// Read-only admission check; manual checks may advance the normal schedule.
    fn checkable(&self, acct: &Account, now: DateTime<Utc>, manual: bool) -> bool {
        if !eligible(acct) {
            return false;
        }
        let identity = identity(acct);
        let stored = self.stored.lock();
        let Some(e) = stored.accounts.get(&acct.id).filter(|e| e.belongs(&identity)) else { return true };
        // A bundled or learned Codex client upgrade needs a fresh catalog right away,
        // without waiting 6 hours (or MIN_GAP) for the old version's cache to expire.
        // Failed retries fall through to normal MIN_GAP and exponential backoff.
        if e.failures == 0 && e.codex_version_stale(acct) {
            return true;
        }
        if e.checked_at.is_some_and(|t| (now - t).num_seconds() < MIN_GAP) {
            return false;
        }
        let hinted = acct.provider == Provider::Codex
            && e.etag.is_some()
            && acct.state.lock().models_etag.as_ref().is_some_and(|seen| Some(seen) != e.etag.as_ref());
        manual || hinted || e.next_at.is_none_or(|t| now >= t)
    }

    /// Lets "Check for new models" ask now, still at most once per `MIN_GAP` per account.
    fn bring_forward(&self, acct: &Account, now: DateTime<Utc>) -> bool {
        if !eligible(acct) {
            return false;
        }
        let mut stored = self.stored.lock();
        match stored.accounts.get_mut(&acct.id) {
            Some(e) if e.failures == 0 && e.codex_version_stale(acct) => {
                e.next_at = Some(now);
                true
            }
            Some(e) if e.checked_at.is_some_and(|t| (now - t).num_seconds() < MIN_GAP) => false,
            Some(e) => {
                e.next_at = Some(now);
                true
            }
            None => true,
        }
    }

    async fn begin_refresh<'a>(&'a self, acct: &'a Account, manual: bool) -> Option<RefreshPermit<'a>> {
        {
            let refreshing = self.refreshing.lock();
            // Completed/redundant checks must not wait behind unrelated network I/O.
            if refreshing.contains(&acct.id) || !self.checkable(acct, Utc::now(), manual) {
                return None;
            }
        }
        let slot = self.refresh_slots.acquire().await.ok()?;
        let mut refreshing = self.refreshing.lock();
        // Recheck after waiting: another caller may have refreshed or disabled it.
        if refreshing.contains(&acct.id)
            || !(if manual { self.bring_forward(acct, Utc::now()) } else { self.due(acct, Utc::now()) })
        {
            return None;
        }
        refreshing.insert(acct.id.clone());
        Some(RefreshPermit { store: self, account: &acct.id, _slot: slot })
    }

    #[cfg(test)]
    pub(crate) fn record(
        &self,
        acct: &Account,
        now: DateTime<Utc>,
        result: Result<(Vec<Listed>, Option<String>)>,
    ) -> Result<bool> {
        let client_version = (acct.provider == Provider::Codex).then(crate::clients::codex_version);
        self.record_versioned(acct, now, result.map(|(models, etag)| (models, etag, client_version)))
    }

    pub(crate) fn record_versioned(
        &self,
        acct: &Account,
        now: DateTime<Utc>,
        result: Result<(Vec<Listed>, Option<String>, Option<String>)>,
    ) -> Result<bool> {
        let identity = identity(acct);
        let mut stored = self.stored.lock();
        let entry = stored.accounts.entry(acct.id.clone()).or_default();
        if !entry.belongs(&identity) {
            *entry = Entry::default();
        }
        entry.identity = Some(identity);
        entry.provider = Some(acct.provider.as_str().into());
        entry.checked_at = Some(now);
        let outcome = match result {
            Ok((models, etag, client_version)) => {
                let models: Vec<Arc<Listed>> = models.into_iter().map(Arc::new).collect();
                let changed = entry.models != models;
                entry.models = models;
                entry.fetched_at = Some(now);
                entry.failures = 0;
                entry.next_at = Some(next_after_success(now));
                // Without a header, keep the version the responses reported, so they stop hinting.
                entry.etag = etag.or_else(|| acct.state.lock().models_etag.clone());
                entry.client_version = client_version;
                Ok(changed)
            }
            Err(e) => {
                entry.failures = entry.failures.saturating_add(1);
                entry.next_at = Some(next_after_failure(now, entry.failures));
                Err(e)
            }
        };
        // Accounts not checked for a month are gone; failing ones keep their backoff.
        stored.accounts.retain(|id, e| id == &acct.id || e.checked_at.is_some_and(|t| (now - t).num_days() < 30));
        self.save(&stored);
        outcome
    }

    /// Antigravity refused `model` on this account as not found: it leaves the account's
    /// list until the next check brings it back. True when it was listed.
    pub fn forget(&self, acct: &Account, model: &str) -> bool {
        let same = |m: &str| m.eq_ignore_ascii_case(model);
        let identity = identity(acct);
        let mut stored = self.stored.lock();
        // Never down to nothing: an empty list would bring back the built-in one.
        let listed = stored.accounts.get_mut(&acct.id).filter(|e| e.belongs(&identity)).is_some_and(|e| {
            let before = e.models.len();
            if e.models.iter().any(|m| !same(&m.id)) {
                e.models.retain(|m| !same(&m.id));
            }
            e.models.len() != before
        });
        if listed {
            self.save(&stored);
        }
        let mut discovered = acct.discovered.write();
        if discovered.iter().any(|m| !same(m)) {
            discovered.retain(|m| !same(m));
        }
        listed
    }

    /// Keeps the client releases `clients` has seen for the next start.
    pub fn save_clients(&self) {
        let mut stored = self.stored.lock();
        stored.clients = crate::clients::seen();
        self.save(&stored);
    }

    pub fn removed(&self) -> Vec<Removed> {
        self.stored.lock().removed.clone()
    }

    fn note_removed(&self, list: &[(String, String)], now: DateTime<Utc>) {
        let mut stored = self.stored.lock();
        stored.removed.retain(|r| (now - r.at).num_days() < REMOVED_KEEP_DAYS);
        for (provider, model) in list {
            stored.removed.push(Removed { provider: provider.clone(), model: model.clone(), at: now });
        }
        let excess = stored.removed.len().saturating_sub(20);
        stored.removed.drain(..excess);
        self.save(&stored);
    }
}

/// Fetches an admitted account's model list. None if ineligible, too recent,
/// not due, or already being checked by another caller.
async fn refresh(app: &App, acct: &Arc<Account>, manual: bool) -> Option<bool> {
    if !manual
        && acct.provider == Provider::Antigravity
        && acct.watch.is_none()
        && app.antigravity_tos_paused_until().is_some()
    {
        return None;
    }
    let _permit = app.models.begin_refresh(acct, manual).await?;
    if !manual
        && acct.provider == Provider::Antigravity
        && acct.watch.is_none()
        && app.antigravity_tos_paused_until().is_some()
    {
        return None;
    }
    let now = Utc::now();
    let result = async {
        crate::oauth::ensure_fresh(app, acct, chrono::Duration::minutes(5), false).await?;
        let (token, account_id) = match &*acct.cred.read() {
            Credential::OAuth(o) => (o.access_token.clone(), o.account_id.clone()),
            Credential::ApiKey { .. } => bail!("not a sign-in"),
        };
        let http = app.http.control_for_account(acct);
        match acct.provider {
            Provider::Claude => fetch_claude(&http, &token).await.map(|m| (m, None, None)),
            Provider::Codex => fetch_codex(&http, &token, account_id.as_deref()).await,
            Provider::Antigravity => {
                crate::antigravity::ensure_ready(app, acct).await?;
                crate::antigravity::fetch_models(acct, &http).await.map(|m| (m, None, None))
            }
            _ => bail!("no model list"),
        }
    }
    .await;
    match app.models.record_versioned(acct, now, result) {
        Ok(changed) => {
            acct.offers_again();
            app.models.apply(&app.pool);
            app.models.publish_caps();
            if changed {
                tracing::info!(account = %acct.label, "model list updated");
            }
            Some(changed)
        }
        Err(e) => {
            tracing::debug!(account = %acct.label, "model list check failed: {e:#}");
            Some(false)
        }
    }
}

/// Checks every account whose list is due. True when a list changed.
pub async fn refresh_due(app: &Arc<App>) -> bool {
    refresh_accounts(app, false).await.1
}

async fn refresh_accounts(app: &App, manual: bool) -> (usize, bool) {
    let now = Utc::now();
    let tos_paused = !manual && app.antigravity_tos_paused_until().is_some();
    // Mark the whole manual batch due before waiting for slots, so cancellation
    // leaves its queued accounts available to the next automatic poll.
    let accounts: Vec<_> = app
        .pool
        .all()
        .into_iter()
        .filter(|a| !(tos_paused && a.provider == Provider::Antigravity && a.watch.is_none()))
        .filter(|a| if manual { app.models.bring_forward(a, now) } else { app.models.due(a, now) })
        .collect();
    stream::iter(accounts)
        .map(|acct| async move { refresh(app, &acct, manual).await })
        .buffer_unordered(REFRESH_CONCURRENCY)
        .fold((0, false), |(asked, changed), result| async move {
            (asked + usize::from(result.is_some()), changed | result.unwrap_or(false))
        })
        .await
}

#[derive(Debug, Serialize)]
pub struct CheckResult {
    pub asked: usize,
    /// Checks still running for eligible accounts when this response was built.
    pub in_progress: usize,
    pub new: Vec<String>,
}

/// Schedule eligible Claude/Codex checks, sharing four slots with the poller.
/// Recently checked accounts are skipped; overlapping checks are reported separately.
pub async fn check_now(app: &Arc<App>) -> CheckResult {
    let before: HashSet<String> = app.pool.models().into_iter().map(|(m, _)| m).collect();
    let (asked, _) = refresh_accounts(app, true).await;
    prune(app);
    let new = app.pool.models().into_iter().map(|(m, _)| m).filter(|m| !before.contains(m)).collect();
    let accounts = app.pool.all();
    let refreshing = app.models.refreshing.lock();
    let in_progress = accounts.iter().filter(|a| eligible(a) && refreshing.contains(&a.id)).count();
    CheckResult { asked, in_progress, new }
}

async fn fetch_claude(http: &reqwest::Client, token: &str) -> Result<Vec<Listed>> {
    let mut models = Vec::new();
    let mut url = CLAUDE_MODELS.to_string();
    for _ in 0..5 {
        let page: Value = http
            .get(&url)
            .bearer_auth(token)
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("user-agent", crate::clients::claude_user_agent())
            .timeout(Duration::from_secs(15))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        models.extend(parse_claude(&page, Utc::now()));
        match page["last_id"].as_str() {
            Some(last) if page["has_more"] == true => url = format!("{CLAUDE_MODELS}&after_id={last}"),
            _ => break,
        }
    }
    if models.is_empty() {
        bail!("empty model list");
    }
    Ok(models)
}

async fn fetch_codex(
    http: &reqwest::Client,
    token: &str,
    account_id: Option<&str>,
) -> Result<(Vec<Listed>, Option<String>, Option<String>)> {
    use crate::upstream::{CODEX_BACKEND, CODEX_ORIGINATOR};
    // The list depends on the client version, so ask as the newest Codex the user runs.
    let version = crate::clients::codex_version();
    let mut rb = http
        .get(format!("{CODEX_BACKEND}/models?client_version={version}"))
        .bearer_auth(token)
        .header("user-agent", crate::clients::codex_user_agent())
        .header("originator", CODEX_ORIGINATOR)
        .header("version", &version)
        .timeout(Duration::from_secs(15));
    if let Some(id) = account_id {
        rb = rb.header("chatgpt-account-id", id);
    }
    let resp = rb.send().await?.error_for_status()?;
    let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok()).map(String::from);
    let models = parse_codex(&resp.json().await.context("model list")?);
    if models.is_empty() {
        bail!("empty model list");
    }
    Ok((models, etag, Some(version)))
}

/// Anthropic's `/v1/models` page: every model not yet retired.
fn parse_claude(page: &Value, now: DateTime<Utc>) -> Vec<Listed> {
    let retired = |m: &Value| {
        m["lifecycle"] == "retired"
            || m["retires_at"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).is_some_and(|t| t <= now)
    };
    let supported = |v: &Value| v["supported"].as_bool();
    page["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| !retired(m))
        .filter_map(|m| {
            let id = m["id"].as_str().filter(|id| valid_model_id(id))?;
            let caps = &m["capabilities"];
            let effort = &caps["effort"];
            let efforts = match effort.as_object() {
                Some(levels) if supported(effort) == Some(true) => {
                    levels.iter().filter(|(_, v)| supported(v) == Some(true)).map(|(k, _)| k.clone()).collect()
                }
                _ => vec![],
            };
            Some(Listed {
                id: id.to_string(),
                name: m["display_name"].as_str().map(String::from),
                thinking_always_on: supported(&caps["thinking"]["types"]["disabled"]).map(|disabled| !disabled),
                efforts,
                capabilities: crate::model_catalog::claude(m),
                codex: None,
            })
        })
        .collect()
}

/// The Codex backend's `/models`: models its picker shows (hidden ones are internal).
fn parse_codex(v: &Value) -> Vec<Listed> {
    v["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["visibility"].as_str().is_none_or(|v| v == "list"))
        .filter_map(|m| {
            let id = m["slug"].as_str().filter(|id| valid_model_id(id))?;
            let efforts = m["supported_reasoning_levels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| l["effort"].as_str().map(String::from))
                .collect();
            Some(Listed {
                id: id.to_string(),
                name: m["display_name"].as_str().map(String::from),
                thinking_always_on: None,
                efforts,
                capabilities: crate::model_catalog::codex(m),
                codex: (m["context_window"].is_number()
                    && m["input_modalities"].is_array()
                    && (m["base_instructions"].is_string() || m["model_messages"].is_object())
                    && m["supported_reasoning_levels"].is_array())
                .then(|| m.clone()),
            })
        })
        .collect()
}

/// `extra-models` entries Fusebox now knows, by config key and model.
fn redundant(app: &App) -> Vec<(String, String)> {
    let cfg = app.cfg();
    cfg.extra_models
        .iter()
        .filter_map(|(key, models)| Some((key, Provider::parse(key)?, models)))
        .flat_map(|(key, provider, models)| {
            models.iter().filter(move |m| app.pool.knows(provider, m)).map(move |m| (key.clone(), m.clone()))
        })
        .collect()
}

/// True when `model` was added from the dashboard and Fusebox doesn't know it yet.
pub(crate) fn added_in(app: &App, cfg: &crate::config::Config, provider: Provider, model: &str) -> bool {
    cfg.extra_models
        .iter()
        .any(|(k, ms)| Provider::parse(k) == Some(provider) && ms.iter().any(|m| m.eq_ignore_ascii_case(model)))
        && !app.pool.knows(provider, model)
}

/// Removes `extra-models` entries that this release or a provider list now has.
pub fn prune(app: &App) {
    let stale = redundant(app);
    if stale.is_empty() {
        app.models.unsaved.lock().clear();
        return;
    }
    let mut next = app.cfg().extra_models.clone();
    for (key, model) in &stale {
        if let Some(list) = next.get_mut(key) {
            list.retain(|m| m != model);
        }
    }
    next.retain(|_, list| !list.is_empty());
    let names = stale.iter().map(|(_, m)| m.as_str()).collect::<Vec<_>>().join(", ");
    match save_extra_models(app, next) {
        Ok(()) => {
            tracing::info!("Fusebox now knows {names}; removed from the added models");
            app.models.note_removed(&stale, Utc::now());
            app.models.unsaved.lock().clear();
            app.broadcast("accounts", Value::Null);
        }
        Err(e) => {
            let mut unsaved = app.models.unsaved.lock();
            if *unsaved != stale {
                tracing::warn!("Fusebox now knows {names}, but config.yaml could not be updated: {e:#}");
                *unsaved = stale;
            }
        }
    }
}

/// Writes `extra-models` through the config editor, keeping the file's comments.
pub fn save_extra_models(app: &App, models: BTreeMap<String, Vec<String>>) -> Result<()> {
    let _guard = app.config_write.lock();
    let text = std::fs::read_to_string(&app.cfg_path).context("read config")?;
    let (out, cfg, rewritten) = with_extra_models(&text, models)?;
    if out != text {
        if rewritten {
            crate::mgmt::keep_original(app, &text);
        }
        std::fs::write(&app.cfg_path, &out).context("save config")?;
        app.set_config(cfg);
    }
    Ok(())
}

/// `text` with `extra-models` set to `models`. A new section is appended in block
/// style (the editor writes new values inline); the last entry gone, so is the section.
fn with_extra_models(
    text: &str,
    models: BTreeMap<String, Vec<String>>,
) -> Result<(String, crate::config::Config, bool)> {
    let empty = models.is_empty();
    let changes = json!({ "extra-models": &models });
    // Validates as any settings change does, whichever way the result is written.
    let (out, cfg, rewritten) = crate::config_editor::apply(text, changes.as_object().unwrap())?;
    let before = crate::yaml::from_str(text)?;
    if !empty && before.get("extra-models").is_none() {
        let mut out = text.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&crate::yaml::to_string(&BTreeMap::from([("extra-models", models)]))?);
        let parsed = crate::config::Config::parse(&out)?;
        anyhow::ensure!(parsed.extra_models == cfg.extra_models, "Could not write the added models");
        return Ok((out, parsed, false));
    }
    if !empty {
        return Ok((out, cfg, rewritten));
    }
    let mut after = crate::yaml::from_str(&out)?;
    if let Some(root) = after.as_object_mut() {
        root.remove("extra-models");
    }
    let (out, also) = crate::config_editor::render(text, &before, &after)?;
    Ok((out.clone(), crate::config::Config::parse(&out)?, rewritten || also))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RefreshFixture {
        dir: PathBuf,
        cfg: crate::config::Config,
        store: Store,
        accounts: Vec<Arc<Account>>,
    }

    impl RefreshFixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("fusebox-model-scheduler-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = crate::config::Config {
                auth_dir: dir.display().to_string(),
                management_key: "synthetic-model-check".into(),
                claude_api_key: (0..REFRESH_CONCURRENCY + 1)
                    .map(|i| crate::config::KeyEntry { api_key: format!("synthetic-{i}"), ..Default::default() })
                    .collect(),
                ..Default::default()
            };
            let pool = crate::accounts::Pool::default();
            pool.reload(&cfg);
            let accounts = pool.all();
            for acct in &accounts {
                *acct.cred.write() = Credential::OAuth(crate::accounts::OAuth::default());
            }
            Self { store: Store::load(&dir), dir, cfg, accounts }
        }

        fn app(&self) -> Arc<App> {
            let app = App::new(self.cfg.clone(), self.dir.join("config.yaml"));
            for acct in app.pool.all() {
                *acct.cred.write() = Credential::OAuth(crate::accounts::OAuth::default());
            }
            app
        }
    }

    impl Drop for RefreshFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[tokio::test]
    async fn model_refreshes_share_a_bound_and_recheck_queued_accounts() {
        let f = RefreshFixture::new();
        let mut active = Vec::new();
        for (i, acct) in f.accounts[..REFRESH_CONCURRENCY].iter().enumerate() {
            active.push(f.store.begin_refresh(acct, i % 2 == 0).await.unwrap());
        }
        assert_eq!(f.store.refresh_slots.available_permits(), 0);
        let acct = &f.accounts[REFRESH_CONCURRENCY];
        let pending = f.store.begin_refresh(acct, true);
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        acct.state.lock().disabled = true;
        active.pop();
        assert!(pending.await.is_none(), "disabled while queued must not fetch");
        acct.state.lock().disabled = false;
        let permit = f.store.begin_refresh(acct, false).await.unwrap();
        assert_eq!(f.store.refreshing.lock().len(), REFRESH_CONCURRENCY);
        drop(permit);
        drop(active);
        assert!(f.store.refreshing.lock().is_empty());
        assert_eq!(f.store.refresh_slots.available_permits(), REFRESH_CONCURRENCY);
    }

    #[tokio::test]
    async fn overlapping_model_checks_deduplicate_and_cancelled_checks_can_retry() {
        let f = RefreshFixture::new();
        let acct = &f.accounts[0];
        let permit = f.store.begin_refresh(acct, false).await.unwrap();
        assert!(f.store.begin_refresh(acct, true).await.is_none());
        assert!(f.store.begin_refresh(acct, false).await.is_none());
        // A dropped fetch future releases its claim even without a completed record.
        drop(permit);
        let permit = f.store.begin_refresh(acct, true).await.unwrap();
        assert!(f.store.record(acct, Utc::now(), Err(anyhow::anyhow!("synthetic failure"))).is_err());
        drop(permit);
        assert!(f.store.begin_refresh(acct, true).await.is_none(), "manual checks retain the minimum gap");
        assert!(f.store.begin_refresh(acct, false).await.is_none(), "automatic checks retain backoff");

        // A freshly queued manual call must also respect a completion that raced it.
        let mut active = Vec::new();
        for other in &f.accounts[1..] {
            active.push(f.store.begin_refresh(other, true).await.unwrap());
        }
        let recent = f.store.begin_refresh(acct, true);
        tokio::pin!(recent);
        assert!(matches!(futures::poll!(&mut recent), std::task::Poll::Ready(None)), "recent checks must not queue");
        let duplicate = f.store.begin_refresh(&f.accounts[1], true);
        tokio::pin!(duplicate);
        assert!(matches!(futures::poll!(&mut duplicate), std::task::Poll::Ready(None)), "active checks must not queue");
        f.store.stored.lock().accounts.get_mut(&acct.id).unwrap().checked_at =
            Some(Utc::now() - chrono::Duration::minutes(11));
        let queued = f.store.begin_refresh(acct, true);
        tokio::pin!(queued);
        assert!(futures::poll!(&mut queued).is_pending());
        assert!(f.store.record(acct, Utc::now(), Err(anyhow::anyhow!("concurrent completion"))).is_err());
        active.pop();
        assert!(queued.await.is_none());
    }

    #[tokio::test]
    async fn manual_model_endpoint_distinguishes_in_progress_from_recent_checks_without_waiting() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;

        let f = RefreshFixture::new();
        let app = f.app();
        let accounts = app.pool.all();
        let mut active = Vec::new();
        for acct in &accounts[..REFRESH_CONCURRENCY] {
            active.push(app.models.begin_refresh(acct, false).await.unwrap());
        }
        assert!(app.models.record(&accounts[REFRESH_CONCURRENCY], Utc::now(), Err(anyhow::anyhow!("recent"))).is_err());
        let request = || {
            let mut request = Request::post("/api/models/check")
                .header("authorization", "Bearer synthetic-model-check")
                .body(Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo("127.0.0.1:1234".parse::<std::net::SocketAddr>().unwrap()));
            request
        };
        let router = crate::server::router(app.clone());
        let response =
            tokio::time::timeout(Duration::from_secs(2), router.clone().oneshot(request())).await.unwrap().unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body, json!({"asked":0,"in_progress":REFRESH_CONCURRENCY,"new":[]}));

        for acct in &accounts[..REFRESH_CONCURRENCY] {
            assert!(app.models.record(acct, Utc::now(), Err(anyhow::anyhow!("finished"))).is_err());
        }
        drop(active);
        let _slots = app.models.refresh_slots.acquire_many(REFRESH_CONCURRENCY as u32).await.unwrap();
        let response = tokio::time::timeout(Duration::from_secs(2), router.oneshot(request())).await.unwrap().unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body, json!({"asked":0,"in_progress":0,"new":[]}));
    }

    #[tokio::test]
    async fn cancelling_a_queued_manual_check_keeps_all_accounts_due_for_the_poller() {
        let f = RefreshFixture::new();
        let app = f.app();
        let accounts = app.pool.all();
        for acct in &accounts {
            app.models.record(acct, Utc::now() - chrono::Duration::minutes(11), Ok((Vec::new(), None))).unwrap();
            assert!(!app.models.due(acct, Utc::now()));
        }
        let _slots = app.models.refresh_slots.acquire_many(REFRESH_CONCURRENCY as u32).await.unwrap();
        {
            let check = check_now(&app);
            tokio::pin!(check);
            assert!(futures::poll!(&mut check).is_pending());
        }
        assert!(accounts.iter().all(|acct| app.models.due(acct, Utc::now())));
        assert!(app.models.refreshing.lock().is_empty());
    }

    #[test]
    fn claude_lists_skip_retired_models_and_keep_thinking_rules() {
        let now = Utc::now();
        let page = json!({ "data": [
            { "id": "claude-haiku-5-5", "display_name": "Claude Haiku 5.5", "lifecycle": "active",
              "capabilities": { "thinking": { "supported": true, "types": { "adaptive": { "supported": true }, "disabled": { "supported": true } } },
                                "effort": { "supported": true, "low": { "supported": true }, "xhigh": { "supported": true } } } },
            { "id": "claude-opus-5-5", "capabilities": { "thinking": { "types": { "disabled": { "supported": false } } },
                                "effort": { "supported": true, "high": { "supported": true }, "xhigh": { "supported": false } } } },
            { "id": "claude-haiku-4-5-20251001", "capabilities": { "effort": { "supported": false, "low": { "supported": false } } } },
            { "id": "claude-3-old", "lifecycle": "retired" },
            { "id": "claude-sonnet-4-5", "retires_at": (now - chrono::Duration::days(1)).to_rfc3339() },
            { "id": "has spaces" }
        ], "has_more": false });
        let models = parse_claude(&page, now);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["claude-haiku-5-5", "claude-opus-5-5", "claude-haiku-4-5-20251001"]);
        assert_eq!(models[0].name.as_deref(), Some("Claude Haiku 5.5"));
        assert_eq!(models[0].thinking_always_on, Some(false));
        assert_eq!(models[0].efforts, ["low", "xhigh"]);
        assert_eq!(models[1].thinking_always_on, Some(true));
        assert_eq!(models[2].thinking_always_on, None);
        assert_eq!(models[1].efforts, ["high"]);
        assert!(models[2].efforts.is_empty());
    }

    #[test]
    fn codex_lists_keep_picker_models_only() {
        let v = json!({ "models": [
            { "slug": "gpt-6.2-sol", "display_name": "GPT-6.2 Sol", "visibility": "list",
              "supported_reasoning_levels": [{ "effort": "low" }, { "effort": "high" }] },
            { "slug": "codex-auto-review", "visibility": "hide" },
            { "slug": "gpt-6-luna" }
        ]});
        let models = parse_codex(&v);
        assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["gpt-6.2-sol", "gpt-6-luna"]);
        assert_eq!(models[0].efforts, ["low", "high"]);
    }

    #[test]
    fn a_list_belongs_to_the_credential_it_was_read_for_and_never_runs_empty() {
        let f = RefreshFixture::new();
        let pool = crate::accounts::Pool::default();
        pool.reload(&f.cfg);
        let acct = pool.all()[0].clone();
        *acct.cred.write() = Credential::OAuth(crate::accounts::OAuth::default());
        let listed = |ids: &[&str]| {
            Ok((ids.iter().map(|id| Listed { id: id.to_string(), ..Default::default() }).collect(), None))
        };
        f.store.record(&acct, Utc::now(), listed(&["m-1", "m-2"])).unwrap();
        f.store.apply(&pool);
        assert_eq!(*acct.discovered.read(), ["m-1", "m-2"]);
        // A 404 takes a model off, but never the last one.
        assert!(f.store.forget(&acct, "M-1"));
        assert!(!f.store.forget(&acct, "m-2"));
        assert_eq!(*acct.discovered.read(), ["m-2"]);
        // The file now holds someone else: their list is not this one's, and it is due.
        acct.state.lock().credential_identity = "someone-else".into();
        f.store.apply(&pool);
        assert!(acct.discovered.read().is_empty());
        assert!(f.store.due(&acct, Utc::now()));
        assert!(!f.store.forget(&acct, "m-2"));
        f.store.record(&acct, Utc::now(), Err(anyhow::anyhow!("offline"))).unwrap_err();
        f.store.apply(&pool);
        assert!(acct.discovered.read().is_empty(), "a failed read starts afresh too");
    }

    #[test]
    fn checks_are_spread_out_and_failures_back_off() {
        let now = Utc::now();
        for _ in 0..50 {
            let wait = (next_after_success(now) - now).num_seconds();
            assert!((EVERY..EVERY + SPREAD).contains(&wait), "{wait}");
        }
        let waits: Vec<i64> = (1..=8).map(|n| (next_after_failure(now, n) - now).num_seconds()).collect();
        assert_eq!(waits[..4], [900, 1800, 3600, 7200]);
        assert!(waits.iter().all(|w| *w <= EVERY));
        assert_eq!(*waits.last().unwrap(), EVERY);
    }

    #[test]
    fn a_new_section_is_written_in_block_style_and_edits_stay_clean() {
        let source = "# Keep me\nport: 8317";
        let one = |p: &str, m: &[&str]| (p.to_string(), m.iter().map(|m| m.to_string()).collect::<Vec<_>>());
        let (out, cfg, _) = with_extra_models(source, BTreeMap::from([one("claude", &["claude-opus-6"])])).unwrap();
        assert_eq!(out, "# Keep me\nport: 8317\nextra-models:\n  claude:\n  - claude-opus-6\n");
        assert_eq!(cfg.extra_models["claude"], ["claude-opus-6"]);
        let two = BTreeMap::from([one("claude", &["claude-opus-6", "claude-sonnet-6"]), one("codex", &["gpt-7"])]);
        let (out, _, _) = with_extra_models(&out, two).unwrap();
        let (out, cfg, _) = with_extra_models(&out, BTreeMap::from([one("claude", &["claude-opus-6"])])).unwrap();
        assert_eq!(cfg.extra_models.len(), 1);
        assert!(!out.contains(", ]") && !out.contains('{'), "{out}");
        assert!(with_extra_models(source, BTreeMap::from([one("claude", &["bad id"])])).is_err());
    }

    #[test]
    fn the_last_added_model_takes_its_section_along() {
        let source = "# Keep me\nport: 8317\nextra-models:\n  claude: [claude-opus-6]  # until 0.4\n  codex: [gpt-7]\n";
        let one = BTreeMap::from([("codex".to_string(), vec!["gpt-7".to_string()])]);
        let (out, cfg, _) = with_extra_models(source, one).unwrap();
        assert_eq!(cfg.extra_models.len(), 1);
        assert!(out.contains("# Keep me") && !out.contains("claude-opus-6"), "{out}");
        let (out, cfg, _) = with_extra_models(&out, BTreeMap::new()).unwrap();
        assert!(cfg.extra_models.is_empty());
        assert_eq!(out, "# Keep me\nport: 8317\n");
        let (out, _, _) = with_extra_models(&out, BTreeMap::new()).unwrap();
        assert_eq!(out, "# Keep me\nport: 8317\n");
    }

    #[test]
    fn each_account_is_asked_rarely_and_codex_hints_bring_it_forward() {
        let dir = std::env::temp_dir().join(format!("fusebox-models-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for (file, kind) in [("claude-a@x.json", "claude"), ("codex-b@x.json", "codex")] {
            std::fs::write(dir.join(file), json!({ "type": kind, "access_token": "t", "email": file }).to_string())
                .unwrap();
        }
        let cfg = crate::config::Config { auth_dir: dir.display().to_string(), ..Default::default() };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let by = |p| pool.all().into_iter().find(|a| a.provider == p).unwrap();
        let (claude, codex) = (by(Provider::Claude), by(Provider::Codex));
        let store = Store::load(&dir);
        let now = Utc::now();
        let at = |s: i64| now + chrono::Duration::seconds(s);
        let list = |id: &str| vec![Listed { id: id.into(), ..Default::default() }];

        assert!(store.due(&claude, now), "never fetched");
        assert!(store.record(&claude, now, Ok((list("claude-haiku-9"), None))).unwrap());
        assert!(!store.due(&claude, at(MIN_GAP + 1)));
        assert!(!store.due(&claude, at(EVERY - 1)));
        assert!(store.due(&claude, at(EVERY + SPREAD)));
        assert!(!store.bring_forward(&claude, at(60)), "asked a minute ago");
        assert!(store.bring_forward(&claude, at(MIN_GAP + 1)) && store.due(&claude, at(MIN_GAP + 1)));

        assert!(store.record(&codex, now, Err(anyhow::anyhow!("503"))).is_err());
        store.record(&claude, at(1), Ok((list("claude-haiku-9"), None))).unwrap();
        assert!(!store.due(&codex, at(FIRST_RETRY - 1)), "another account's check keeps this backoff");
        assert!(store.due(&codex, at(FIRST_RETRY)));
        store.record(&codex, now, Ok((list("gpt-9"), Some("v1".into())))).unwrap();
        codex.state.lock().models_etag = Some("v1".into());
        assert!(!store.due(&codex, at(MIN_GAP + 1)), "same list version");
        codex.state.lock().models_etag = Some("v2".into());
        assert!(!store.due(&codex, at(60)), "too soon after the last check");
        assert!(store.due(&codex, at(MIN_GAP + 1)), "the list changed");

        // What the list says about thinking reaches request building.
        let rules = |id: &str, always_on, efforts: &[&str]| Listed {
            id: id.into(),
            name: None,
            thinking_always_on: Some(always_on),
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            ..Default::default()
        };
        // Use a distinct snapshot so the published test caps don't affect other requests.
        let snapshot = "claude-opus-5-6-20990101";
        let mut body = json!({ "thinking": { "type": "disabled" } });
        crate::formats::claude::normalize_disabled_thinking(&mut body, snapshot);
        assert_eq!(body["thinking"]["type"], "adaptive");
        let caps = vec![
            rules("claude-test-thinks", true, &["low", "high", "max"]),
            rules("claude-test-plain", false, &[]),
            rules(snapshot, false, &[]),
        ];
        store.record(&claude, at(EVERY * 2), Ok((caps, None))).unwrap();
        store.publish_caps();
        let mut body = json!({ "thinking": { "type": "disabled" } });
        crate::formats::claude::normalize_disabled_thinking(&mut body, "claude-test-thinks");
        assert_eq!(body, json!({ "thinking": { "type": "adaptive" }, "output_config": { "effort": "low" } }));
        let mut body = json!({ "thinking": { "type": "disabled" } });
        crate::formats::claude::normalize_disabled_thinking(&mut body, "claude-test-plain");
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(lacks_effort("CLAUDE-TEST-THINKS", "xhigh") && !lacks_effort("claude-test-thinks", "max"));
        assert!(!lacks_effort("claude-test-plain", "xhigh"), "no levels listed: no opinion");
        let mut body = json!({ "thinking": { "type": "disabled" } });
        crate::formats::claude::normalize_disabled_thinking(&mut body, snapshot);
        assert_eq!(body["thinking"]["type"], "disabled", "explicit discovery beats provisional rules");

        // Lists come back after a restart and reach the accounts.
        let reloaded = Store::load(&dir);
        reloaded.apply(&pool);
        assert_eq!(*claude.discovered.read(), ["claude-test-thinks", "claude-test-plain", snapshot]);
        assert!(pool.knows(Provider::Codex, "gpt-9"));
        claude.state.lock().disabled = true;
        assert!(!reloaded.due(&claude, at(EVERY * 2)), "disabled accounts are left alone");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn codex_discovery_refreshes_immediately_when_client_version_advances_and_backs_off_on_failure() {
        let dir = std::env::temp_dir().join(format!("fusebox-models-ver-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("codex-a@x.json"),
            json!({ "type": "codex", "access_token": "t", "email": "a@x" }).to_string(),
        )
        .unwrap();
        let cfg = crate::config::Config { auth_dir: dir.display().to_string(), ..Default::default() };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let codex = pool.all().into_iter().find(|a| a.provider == Provider::Codex).unwrap();
        let store = Store::load(&dir);
        let now = Utc::now();
        let at = |s: i64| now + chrono::Duration::seconds(s);
        let list = vec![Listed { id: "gpt-6.2-sol".into(), ..Default::default() }];

        // Legacy entry with no client_version (or an older one) is due immediately even inside MIN_GAP.
        store.record_versioned(&codex, now, Ok((list.clone(), Some("e1".into()), None))).unwrap();
        assert!(store.due(&codex, at(30)), "legacy entry without client_version must refresh immediately");
        store.record_versioned(&codex, now, Ok((list.clone(), Some("e1".into()), Some("0.166.0".into())))).unwrap();
        assert!(store.due(&codex, at(30)), "older client_version must refresh immediately");

        // A failed upgrade attempt falls back to exponential backoff rather than tight looping.
        assert!(store.record_versioned(&codex, at(30), Err(anyhow::anyhow!("503"))).is_err());
        assert!(!store.due(&codex, at(60)), "failed upgrade retry obeys backoff");
        assert!(store.due(&codex, at(30 + FIRST_RETRY)));

        // Once fetched at the current codex_version, it stays fresh across restarts.
        let current = crate::clients::codex_version();
        store.record_versioned(&codex, at(30 + FIRST_RETRY), Ok((list, Some("e2".into()), Some(current)))).unwrap();
        assert!(!store.due(&codex, at(30 + FIRST_RETRY + 60)));
        let reloaded = Store::load(&dir);
        assert!(!reloaded.due(&codex, at(30 + FIRST_RETRY + MIN_GAP + 1)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn active_antigravity_tos_pause_skips_background_discovery_for_direct_accounts() {
        let dir = std::env::temp_dir().join(format!("fusebox-disc-tos-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("antigravity-a@x.json"),
            json!({
                "type": "antigravity",
                "access_token": "tok",
                "email": "a@x",
                "project_id": "proj-a",
                "expired": (Utc::now() + chrono::Duration::hours(2)).to_rfc3339()
            })
            .to_string(),
        )
        .unwrap();
        let cfg = crate::config::Config {
            auth_dir: dir.display().to_string(),
            antigravity_tos_pause_seconds: 600,
            ..Default::default()
        };
        let app = App::new(cfg, dir.join("config.yaml"));
        let acct = app.pool.all().into_iter().find(|a| a.provider == Provider::Antigravity).unwrap();
        assert!(app.models.due(&acct, Utc::now()));
        app.arm_antigravity_tos_pause(600);
        assert!(app.antigravity_tos_paused_until().is_some());
        let (asked, changed) = refresh_accounts(&app, false).await;
        assert_eq!((asked, changed), (0, false), "TOS pause must suppress background Antigravity discovery");
        assert!(app.models.due(&acct, Utc::now()), "skipped account was not recorded as attempted");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn model_ids_are_plain_names() {
        for ok in ["claude-haiku-5-5", "gpt-6.2-sol", "gemini-4-pro:preview", "k3"] {
            assert!(valid_model_id(ok), "{ok}");
        }
        for bad in ["", "team/claude", "-x", "has space", "émoji", &"a".repeat(129)] {
            assert!(!valid_model_id(bad), "{bad}");
        }
    }
}
