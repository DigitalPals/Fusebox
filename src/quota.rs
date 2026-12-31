//! Subscription quota: how much of each usage window (Claude's, ChatGPT's and
//! Meta's 5-hour and weekly limits) an account has used. Read from response
//! headers and stream frames on every request, and from the providers' usage
//! endpoints — or, for Meta, a key mint — in the background, so routing can
//! prefer the account with most headroom.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::accounts::{Account, Credential, Provider};
use crate::state::App;

mod readings;
mod renewal;
mod saved;

pub use renewal::{Billing, Next as NextRenewal, Period as BillingPeriod, Renewal};

pub use readings::{FiveHour, claude_five_hour};
pub use saved::{FILE as SAVED_FILE, Saved};

const CLAUDE_USAGE: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_SUBSCRIPTION: &str = "https://chatgpt.com/backend-api/subscriptions";
/// The Google AI credit balance an Antigravity plan comes with (`loadCodeAssist`), shown
/// with the account's limits. Credits never route: they pay for nothing Fusebox sends.
const GOOGLE_CREDITS: &str = "antigravity:credits";

/// Accounts without quota data count as half used.
pub const UNKNOWN: f64 = 50.0;
/// Background usage polling cadence: 30 to 60 minutes, jittered per account and cycle
/// so a pool never polls in lockstep. Live response headers and stream frames keep
/// active accounts current in between; window renewals still refresh promptly.
const POLL_MIN: i64 = 30 * 60;
const POLL_MAX: i64 = 60 * 60;
/// Banked resets change rarely; opening the dashboard panel checks on demand.
const RESET_POLL_EVERY: i64 = 30 * 60;
/// Subscription plans change only with an upgrade or a downgrade.
const PLAN_EVERY: i64 = 6 * 3600;
const POLL_CONCURRENCY: usize = 4;
/// After a usage endpoint answers 429, every caller of it waits at least this long, or
/// what its Retry-After asks for, up to the longest wait.
const USAGE_WAIT_MIN: i64 = 60;
const USAGE_WAIT_MAX: i64 = 30 * 60;
/// After a banked reset, while the usage endpoint still shows the cleared windows as
/// they were: read again at every poll round (once a minute), for this long.
const RESET_RECHECK_FOR: i64 = 5 * 60;
const RESET_RECHECK_EVERY: i64 = 30;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Window {
    /// "5h", "week", ...
    pub name: String,
    /// 0-100.
    pub used: f64,
    pub resets_at: Option<DateTime<Utc>>,
    /// Only counts for models whose name contains this ("opus", "sonnet").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// A limit that is not an ordinary subscription window. Feature allowances and
/// optional paid overages are informative; only account/model limits route chat.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Scope {
    Account,
    Model(String),
    Models(Vec<String>),
    ModelFamilies(Vec<String>),
    Feature(String),
    Overage,
    Credits,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Limit {
    pub id: String,
    pub name: String,
    pub scope: Scope,
    pub used_percent: Option<f64>,
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub remaining: Option<f64>,
    /// Provider-reported units. Credits are never implicitly dollars.
    pub unit: Option<String>,
    pub unlimited: Option<bool>,
    pub enabled: Option<bool>,
    pub resets_at: Option<DateTime<Utc>>,
}

impl Limit {
    fn applies(&self, model: &str) -> bool {
        match &self.scope {
            Scope::Account => true,
            Scope::Model(m) => m.eq_ignore_ascii_case(model),
            Scope::Models(models) => models.iter().any(|m| m.eq_ignore_ascii_case(model)),
            Scope::ModelFamilies(patterns) => in_families(patterns, model),
            _ => false,
        }
    }

    fn live(&self) -> bool {
        self.enabled != Some(false) && self.unlimited != Some(true) && self.resets_at.is_none_or(|r| r > Utc::now())
    }
}

/// "Claude and GPT models" -> "Claude & GPT", as `groupLabel` in ui/app.js.
fn group_label(name: &str) -> String {
    let name = name.trim();
    let name = match name.len().checked_sub(" models".len()) {
        Some(at) if name.is_char_boundary(at) && name[at..].eq_ignore_ascii_case(" models") => &name[..at],
        _ => name,
    };
    name.split_whitespace().map(|w| if w.eq_ignore_ascii_case("and") { "&" } else { w }).collect::<Vec<_>>().join(" ")
}

/// Whether `model` is in a family list: a name prefix (`gemini-`), or a `*` pattern
/// (`gemini-*carbon*`), less any entry starting with `!` (`!gemini-*carbon*`), which
/// takes out a family that has a limit of its own. An entry starting with `=` is one
/// model exactly (how [`Quota::group_windows`] passes on a [`Scope::Models`] list).
pub fn in_families(patterns: &[String], model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    let matches = |p: &str| {
        if let Some(exact) = p.strip_prefix('=') {
            model.eq_ignore_ascii_case(exact)
        } else if p.contains('*') {
            crate::accounts::wildcard(&p.to_ascii_lowercase(), &model)
        } else {
            model.starts_with(&p.to_ascii_lowercase())
        }
    };
    patterns.iter().any(|p| !p.starts_with('!') && matches(p))
        && !patterns.iter().filter_map(|p| p.strip_prefix('!')).any(matches)
}

#[derive(Debug, Default)]
struct Reading {
    windows: Vec<Window>,
    limits: Vec<Limit>,
    plan: Option<String>,
    /// The plan's display name when the reading itself carries one (Claude profiles).
    plan_name: Option<String>,
    /// Meta's opaque subscription tier id, from a mint or a stream frame.
    tier: Option<String>,
    /// Whether Meta's mint says the subscription is active.
    subscription_active: Option<bool>,
    /// The provider confirms the account has no 5-hour limit.
    no_five_hour: bool,
    /// The reading lists every limit whose ID starts with this: earlier ones it no longer
    /// carries are gone, and one whose scope changed replaces its old self. (Antigravity's
    /// summary, whose buckets come and go; its credit balance comes from another read.)
    replaces_limits: Option<&'static str>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Quota {
    pub windows: Vec<Window>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<Limit>,
    pub updated_at: Option<DateTime<Utc>>,
    /// Last accepted usage-endpoint refresh; partial observations do not advance this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refreshed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The plan's name as the provider shows it ("Ultra"); `plan` keeps the stable identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_name: Option<String>,
    /// The provider confirmed this account has no 5-hour limit (verified Claude Ultra,
    /// ChatGPT Pro).
    /// Any later reading that carries a 5-hour window clears it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_five_hour_limit: bool,
    /// The active ChatGPT subscription SKU; `plan` alone does not distinguish Pro tiers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_plan: Option<String>,
    /// When a ChatGPT subscription next charges, or ends when cancelled. Claude gives no
    /// date (see `renewal`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renewal: Option<Renewal>,
    /// Usage-endpoint checks in a row that brought no data, and when the last one ran.
    #[serde(skip)]
    pub(crate) check_failures: u32,
    #[serde(skip)]
    pub(crate) checked_at: Option<DateTime<Utc>>,
    /// Plan detail reads in a row that failed, and when the last one ran.
    #[serde(skip)]
    pub(crate) plan_failures: u32,
    #[serde(skip)]
    pub(crate) plan_checked_at: Option<DateTime<Utc>>,
    /// Usage reads the provider refused with 401/403 in a row (with a freshly
    /// refreshed token), since when, and the latest status. A sustained run means the
    /// account is likely suspended while its sign-in still refreshes fine.
    #[serde(skip)]
    pub(crate) refused_checks: u32,
    #[serde(skip)]
    pub(crate) refused_since: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub(crate) refused_status: Option<u16>,
    /// The usage endpoint answered 429: the quota poll, banked resets and the window
    /// starter all leave it alone until then, so their retries don't keep it limited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_wait_until: Option<DateTime<Utc>>,
    /// The Meta tier id the last mint or stream frame named. It is an opaque number,
    /// so it only tells whether the tier name saved at sign-in still applies.
    #[serde(skip)]
    pub meta_tier: Option<String>,
    /// Meta's mint said the subscription is not active (lapsed or cancelled): the
    /// windows shown are the last ones reported and no new ones come until it renews.
    /// Only a mint sets or clears it; stream frames kept coming while it was lapsed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub subscription_inactive: bool,
    /// Windows a banked reset cleared, as they were before it, while the usage endpoint
    /// may not show the reset yet; and until when to keep reading it.
    #[serde(skip)]
    pub(crate) reset_recheck: Option<(DateTime<Utc>, Vec<Window>)>,
}

pub(crate) fn reset_recheck_for() -> chrono::Duration {
    chrono::Duration::seconds(RESET_RECHECK_FOR)
}

/// Whether a reading still shows any of the windows a banked reset cleared as it was
/// before: same window (resets at the same time) and no less used. The usage endpoint
/// can answer from before the reset for a little while.
pub(crate) fn shows_before_reset(before: &[Window], windows: &[Window]) -> bool {
    before.iter().filter(|old| old.used > 0.0).any(|old| {
        windows.iter().any(|new| {
            new.name == old.name
                && new.model == old.model
                && new.used >= old.used
                && match (new.resets_at, old.resets_at) {
                    (Some(a), Some(b)) => (a - b).num_seconds().abs() < 600,
                    (a, b) => a.is_none() && b.is_none(),
                }
        })
    })
}

/// A usage-endpoint call skipped because the provider asked to wait.
#[derive(Debug)]
pub struct UsageWait(pub DateTime<Utc>);

impl std::fmt::Display for UsageWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Provider usage is rate limited (HTTP 429); next check after {} UTC", self.0.format("%H:%M"))
    }
}

impl std::error::Error for UsageWait {}

/// Seconds a response's Retry-After asks for, as delta seconds or an HTTP date.
fn retry_after_seconds(headers: &reqwest::header::HeaderMap, now: DateTime<Utc>) -> Option<i64> {
    let v = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    v.parse::<i64>()
        .ok()
        .or_else(|| DateTime::parse_from_rfc2822(v).ok().map(|at| (at.with_timezone(&Utc) - now).num_seconds()))
}

/// Fails without a request while the account's usage endpoint asked to wait.
pub(crate) fn usage_gate(acct: &Account) -> anyhow::Result<()> {
    match acct.state.lock().quota.usage_wait(Utc::now()) {
        Some(until) => Err(UsageWait(until).into()),
        None => Ok(()),
    }
}

/// Notes a usage-endpoint answer: a 429 makes every caller wait.
pub(crate) fn usage_answered(acct: &Account, status: reqwest::StatusCode, headers: &reqwest::header::HeaderMap) {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let now = Utc::now();
        let until = acct.state.lock().quota.usage_limited(now, retry_after_seconds(headers, now));
        tracing::info!(account = %acct.label, until = %until, "usage endpoint rate limited; waiting");
    }
}

/// Per-account, per-cycle background poll interval in `[POLL_MIN, POLL_MAX]` (30–60 minutes).
/// Keying on both the account id and the last refresh timestamp spreads accounts across the
/// window so a pool never polls in lockstep, and varies each account's cadence across cycles.
fn poll_interval_secs(account_id: &str, refreshed: DateTime<Utc>) -> i64 {
    use sha2::{Digest, Sha256};
    const SPAN: u64 = (POLL_MAX - POLL_MIN + 1) as u64;
    let mut hasher = Sha256::new();
    hasher.update(account_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(refreshed.timestamp().to_le_bytes());
    let digest = hasher.finalize();
    let raw = u64::from_le_bytes(digest[..8].try_into().expect("sha256 has 32 bytes"));
    POLL_MIN + (raw % SPAN) as i64
}

/// Whether two plan identifiers name the same plan: Claude's Ultra may one day be
/// `ultra` rather than its `max_20x` tier, and that is no change of plan.
pub fn same_plan(a: &str, b: &str) -> bool {
    fn canonical(p: &str) -> &str {
        if p == "ultra" { "max_20x" } else { p }
    }
    canonical(a) == canonical(b)
}

#[derive(Debug, Clone, PartialEq)]
enum PlanDetails {
    /// The plan identifier and the provider's display name (Claude's).
    Named(Option<String>, Option<String>),
    /// Antigravity's plan, Google AI credits and verification request.
    Google(crate::antigravity::Standing),
    /// The subscription SKU and the renewal.
    Codex(Option<String>, Option<Renewal>),
}

impl Quota {
    /// Antigravity's group limits as windows, the way the dashboard draws them: the Gemini
    /// group's as the account's own ("5h", "week"), every other group's under its name
    /// ("week" of "Claude & GPT"), each with the model families it limits. For combined
    /// limits, pace warnings and attribution only: routing keeps reading the limits, as a
    /// window without a model would limit every model.
    pub fn group_windows(&self) -> Vec<(Window, Vec<String>)> {
        let mut found: Vec<(String, Window, Vec<String>)> = Vec::new();
        for l in self.limits.iter().filter(|l| l.id.starts_with("antigravity:") && l.enabled != Some(false)) {
            let Some((group, window)) = l.name.rsplit_once(" · ") else { continue };
            let name = match window.to_ascii_lowercase().as_str() {
                "5h" => "5h",
                "weekly" | "week" => "week",
                "daily" | "day" => "day",
                _ => continue,
            };
            let covers = match &l.scope {
                Scope::ModelFamilies(patterns) => patterns.clone(),
                Scope::Models(models) => models.iter().map(|m| format!("={m}")).collect(),
                _ => continue,
            };
            let Some(used) = l.used_percent else { continue };
            let label = group_label(group);
            let window = Window { name: name.into(), used, resets_at: l.resets_at, model: None };
            found.push((label, window, covers));
        }
        let groups: Vec<String> = found.iter().fold(Vec::new(), |mut seen, (g, ..)| {
            if !seen.contains(g) {
                seen.push(g.clone());
            }
            seen
        });
        // Plain Gemini first; a family with a quota of its own (Gemini Carbon) is a group too.
        let main = groups
            .iter()
            .find(|g| g.eq_ignore_ascii_case("gemini"))
            .or_else(|| groups.iter().find(|g| g.to_ascii_lowercase().contains("gemini")))
            .or(groups.first())
            .cloned();
        let order = |g: &String| (Some(g) != main.as_ref(), groups.iter().position(|x| x == g));
        found.sort_by_key(|(g, w, _)| (order(g), crate::attribution::length(&w.name)));
        found
            .into_iter()
            .map(|(g, mut w, covers)| {
                if Some(&g) != main.as_ref() {
                    w.model = Some(g);
                }
                (w, covers)
            })
            .collect()
    }

    /// The windows as the dashboard draws them, each with the model families it counts (none:
    /// the account's, or its one model's). Antigravity's come from its group limits.
    pub fn scoped_windows(&self) -> Vec<(Window, Vec<String>)> {
        if self.windows.is_empty() {
            return self.group_windows();
        }
        self.windows.iter().map(|w| (w.clone(), Vec::new())).collect()
    }

    pub fn limit_remaining(&self, model: &str) -> Option<f64> {
        self.limit_pressure(model).map(|u| 100.0 - u.clamp(0.0, 100.0)).reduce(f64::min)
    }
    fn limit_pressure<'a>(&'a self, model: &'a str) -> impl Iterator<Item = f64> + 'a {
        self.limits.iter().filter(move |l| l.applies(model) && l.live()).filter_map(|l| l.used_percent)
    }

    fn live(&self, model: &str) -> impl Iterator<Item = &Window> {
        let now = Utc::now();
        let model = model.to_ascii_lowercase();
        self.windows
            .iter()
            .filter(move |w| w.model.as_ref().is_none_or(|m| model.contains(m.as_str())))
            .filter(move |w| w.resets_at.is_none_or(|r| r > now))
    }

    /// On Claude Ultra (formerly Max 20x) by its plan, or already confirmed to have no
    /// 5-hour limit: either way a bare null may mean there is no window, not an idle one.
    pub fn may_lack_five_hour(&self) -> bool {
        self.no_five_hour_limit
            || matches!(self.plan.as_deref(), Some("max_20x" | "ultra"))
            || self.plan_name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case("ultra"))
    }

    /// Use of the tightest window that applies to `model` (None = no data).
    pub fn pressure(&self, model: &str) -> Option<f64> {
        self.updated_at?;
        self.remaining(model).map(|remaining| 100.0 - remaining)
    }

    pub fn exhausted(&self, model: &str) -> bool {
        self.live(model).any(|w| w.used >= 100.0) || self.limit_pressure(model).any(|u| u >= 100.0)
    }

    /// A routing retry delay is not a provider-reported renewal time.
    pub fn reset_unknown(&self, model: &str) -> bool {
        self.live(model).any(|w| w.used >= 100.0 && w.resets_at.is_none())
            || self.limits.iter().any(|l| {
                l.applies(model) && l.live() && l.used_percent.is_some_and(|u| u >= 100.0) && l.resets_at.is_none()
            })
    }

    /// The general weekly renewal, ignoring expired, short and model-specific windows.
    pub fn weekly_reset(&self, model: &str) -> Option<DateTime<Utc>> {
        self.live(model).filter(|w| w.name == "week" && w.model.is_none()).filter_map(|w| w.resets_at).min()
    }

    /// Missing data is unknown; an elapsed window has its allowance available again.
    pub fn five_hour_remaining(&self, model: &str) -> Option<f64> {
        let lower = model.to_ascii_lowercase();
        if !self.windows.iter().any(|w| w.name == "5h" && w.model.as_ref().is_none_or(|m| lower.contains(m))) {
            return None;
        }
        let used = self.live(model).filter(|w| w.name == "5h").map(|w| w.used).fold(0.0, f64::max);
        Some(100.0 - used.clamp(0.0, 100.0))
    }

    /// Allowance left in the tightest weekly window that applies to `model` (None = no data).
    pub fn weekly_remaining(&self, model: &str) -> Option<f64> {
        self.live(model)
            .filter(|w| w.name.starts_with("week"))
            .map(|w| 100.0 - w.used.clamp(0.0, 100.0))
            .reduce(f64::min)
    }

    /// Headroom in the tightest known applicable window, for accounts without 5-hour data.
    pub fn remaining(&self, model: &str) -> Option<f64> {
        let lower = model.to_ascii_lowercase();
        if !self.windows.iter().any(|w| w.model.as_ref().is_none_or(|m| lower.contains(m)))
            && !self.limits.iter().any(|l| l.applies(model) && l.used_percent.is_some())
        {
            return None;
        }
        let used = self.live(model).map(|w| w.used).chain(self.limit_pressure(model)).fold(0.0, f64::max);
        Some(100.0 - used.clamp(0.0, 100.0))
    }

    /// When the usage endpoint's 429 wait ends, if it hasn't yet.
    pub fn usage_wait(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.usage_wait_until.filter(|t| *t > now)
    }

    /// A 429 from the usage endpoint; returns when callers may ask again.
    pub(crate) fn usage_limited(&mut self, now: DateTime<Utc>, retry_after: Option<i64>) -> DateTime<Utc> {
        let until = now + chrono::Duration::seconds(retry_after.unwrap_or(0).clamp(USAGE_WAIT_MIN, USAGE_WAIT_MAX));
        let until = self.usage_wait(now).map_or(until, |t| t.max(until));
        self.usage_wait_until = Some(until);
        until
    }

    /// `pauses`: when the account's quota pauses end.
    #[cfg(test)]
    pub(crate) fn needs_refresh(&self, now: DateTime<Utc>, pauses: impl IntoIterator<Item = DateTime<Utc>>) -> bool {
        self.needs_refresh_at("", now, pauses)
    }

    /// Background poll check for one account: applies per-account jitter so accounts
    /// in a pool never poll in lockstep, and avoids re-minting idle Meta accounts.
    pub(crate) fn needs_background_refresh(
        &self,
        provider: Provider,
        account_id: &str,
        now: DateTime<Utc>,
        pauses: impl IntoIterator<Item = DateTime<Utc>>,
    ) -> bool {
        if provider == Provider::Meta {
            return self.needs_meta_refresh(now, pauses);
        }
        self.needs_refresh_at(account_id, now, pauses)
    }

    fn needs_refresh_at(
        &self,
        account_id: &str,
        now: DateTime<Utc>,
        pauses: impl IntoIterator<Item = DateTime<Utc>>,
    ) -> bool {
        if self.usage_wait(now).is_some() {
            return false;
        }
        // A banked reset the usage endpoint did not show yet: read again soon.
        if self.reset_recheck.as_ref().is_some_and(|(until, _)| *until > now) {
            return self.checked_at.is_none_or(|at| (now - at).num_seconds() >= RESET_RECHECK_EVERY);
        }
        // A check that brought no data waits 2, 4, 8 ... up to 30 minutes before the next.
        if self.check_failures > 0
            && let Some(at) = self.checked_at
            && (now - at).num_seconds() < (60i64 << self.check_failures.min(5)).min(POLL_MIN)
        {
            return false;
        }
        let Some(refreshed) = self.refreshed_at else { return true };
        // A window renewed or a quota pause ended since the last reading: confirm it at
        // the next round rather than waiting for the slow background cadence.
        let ended = |t: DateTime<Utc>| t > refreshed && t <= now;
        if self
            .windows
            .iter()
            .filter_map(|w| w.resets_at)
            .chain(self.limits.iter().filter_map(|l| l.resets_at))
            .chain(pauses)
            .any(ended)
        {
            return true;
        }
        (now - refreshed).num_seconds() >= poll_interval_secs(account_id, refreshed)
    }

    /// Meta has no usage endpoint; polling it mints a key (`POST /muse-code/key`).
    /// Live `response.subscription_usage` stream frames update windows during traffic, so
    /// background polling only mints once on startup when no reading exists yet, or once
    /// after a previously-exhausted window or quota pause has reset. Explicit manual
    /// refreshes and post-sign-in checks call `poll` directly.
    fn needs_meta_refresh(&self, now: DateTime<Utc>, pauses: impl IntoIterator<Item = DateTime<Utc>>) -> bool {
        if self.usage_wait(now).is_some() {
            return false;
        }
        let has_reading = self.refreshed_at.is_some()
            || self.updated_at.is_some()
            || !self.windows.is_empty()
            || !self.limits.is_empty();
        if !has_reading && self.checked_at.is_none() {
            return true;
        }
        let last_seen = [self.refreshed_at, self.updated_at, self.checked_at].into_iter().flatten().max();
        let ended = |t: DateTime<Utc>| t <= now && last_seen.is_none_or(|seen| t > seen);
        self.windows
            .iter()
            .filter(|w| w.used >= 100.0)
            .filter_map(|w| w.resets_at)
            .chain(
                self.limits.iter().filter(|l| l.used_percent.is_some_and(|u| u >= 100.0)).filter_map(|l| l.resets_at),
            )
            .chain(pauses)
            .any(ended)
    }

    fn checked(&mut self, now: DateTime<Utc>, refreshed: bool) {
        self.checked_at = Some(now);
        self.check_failures = if refreshed { 0 } else { self.check_failures.saturating_add(1) };
        if refreshed {
            self.refused_checks = 0;
            self.refused_since = None;
            self.refused_status = None;
        }
    }

    /// A usage read the provider refused with 401/403 after a successful
    /// refresh. Other failures (429, 5xx, timeouts) neither count nor clear:
    /// they only mark the reading stale.
    pub(crate) fn usage_refused(&mut self, now: DateTime<Utc>, status: u16) {
        if self.refused_checks == 0 {
            self.refused_since = Some(now);
        }
        self.refused_checks = self.refused_checks.saturating_add(1);
        self.refused_status = Some(status);
    }

    /// The sustained refusal worth a fault: at least three refused reads
    /// spanning at least half an hour. Returns (status, since).
    pub fn refusal_fault(&self, now: DateTime<Utc>) -> Option<(u16, DateTime<Utc>)> {
        let since = self.refused_since?;
        (self.refused_checks >= 3 && now - since >= chrono::Duration::minutes(30))
            .then(|| (self.refused_status.unwrap_or(403), since))
    }

    /// The plan is read every 6 hours; after a failed read, again after 5, 10, 20 ...
    /// minutes, up to the same 6 hours.
    fn plan_due(&self, now: DateTime<Utc>) -> bool {
        self.plan_due_within(now, PLAN_EVERY)
    }

    fn plan_due_within(&self, now: DateTime<Utc>, every: i64) -> bool {
        let Some(at) = self.plan_checked_at else { return true };
        let wait = match self.plan_failures {
            0 => every,
            n => (300i64 << (n - 1).min(7)).min(every),
        };
        (now - at).num_seconds() >= wait
    }

    fn plan_read(&mut self, now: DateTime<Utc>, details: Option<PlanDetails>) {
        self.plan_checked_at = Some(now);
        match details {
            Some(details) => {
                match details {
                    PlanDetails::Named(plan, name) => {
                        self.plan = plan;
                        self.plan_name = name;
                    }
                    PlanDetails::Google(standing) => {
                        self.plan = standing.plan;
                        self.plan_name = standing.plan_name;
                        self.limits.retain(|l| l.id != GOOGLE_CREDITS);
                        if let Some((balance, _)) = standing.credits {
                            self.limits.push(google_credits(balance));
                        }
                    }
                    // Usage remains the source of the broad Codex plan. The web
                    // subscription API can use different names for the same tier.
                    PlanDetails::Codex(plan, renewal) => {
                        self.subscription_plan = plan;
                        self.renewal = renewal;
                    }
                }
                self.plan_failures = 0;
            }
            None => self.plan_failures = self.plan_failures.saturating_add(1),
        }
    }

    /// A window that is used up, and when it resets.
    pub fn exhausted_until(&self, model: &str) -> Option<DateTime<Utc>> {
        self.live(model)
            .filter(|w| w.used >= 100.0)
            .filter_map(|w| w.resets_at)
            .chain(
                self.limits
                    .iter()
                    .filter(|l| l.applies(model) && l.live() && l.used_percent.is_some_and(|u| u >= 100.0))
                    .filter_map(|l| l.resets_at),
            )
            .max()
    }

    /// Name only the exhausted window that actually determines this wait.
    pub(crate) fn blocking_window(&self, model: &str, until: DateTime<Utc>) -> Option<&'static str> {
        self.live(model).filter(|w| w.used >= 100.0 && w.resets_at == Some(until)).find_map(|w| match w.name.as_str() {
            "5h" => Some("five_hour"),
            "week" | "week overage" => Some("seven_day"),
            _ => None,
        })
    }

    /// The used-up window that renews last, the one keeping `model` away: Anthropic's name
    /// for it, as its `anthropic-ratelimit-unified-representative-claim` header gives it,
    /// and when it resets. None when that window's reset is unknown.
    pub fn spent_window(&self, model: &str) -> Option<(&'static str, DateTime<Utc>)> {
        let spent = self.live(model).filter(|w| w.used >= 100.0).max_by_key(|w| w.resets_at)?;
        let claim = match (spent.name.as_str(), spent.model.as_deref()) {
            ("5h", _) => "five_hour",
            (_, Some("opus")) => "seven_day_opus",
            (_, Some("sonnet")) => "seven_day_sonnet",
            // Claude Code calls this one the "Fable limit".
            (_, Some("fable")) | ("week overage", _) => "seven_day_overage_included",
            _ => "seven_day",
        };
        Some((claim, spent.resets_at?))
    }

    pub(crate) fn set(&mut self, windows: Vec<Window>, plan: Option<String>) {
        if plan.is_some() {
            if self.plan.as_deref().zip(plan.as_deref()).is_some_and(|(old, new)| !same_plan(old, new)) {
                // A usage response can reveal a downgrade before the next plan check.
                self.subscription_plan = None;
                self.plan_name = None;
                self.renewal = None;
                self.plan_checked_at = None;
                self.plan_failures = 0;
            }
            self.plan = plan;
        }
        if windows.is_empty() {
            return;
        }
        if windows.iter().any(|w| w.name == "5h" && w.model.is_none()) {
            self.no_five_hour_limit = false;
        }
        // Observations can omit any window. Only replace the same window and model scope;
        // missing data must not erase exhaustion or renewal dates learned earlier.
        let retained: Vec<Window> = self
            .windows
            .iter()
            .filter(|w| !windows.iter().any(|n| n.name == w.name && n.model == w.model))
            .cloned()
            .collect();
        self.windows = windows;
        self.windows.extend(retained);
        self.updated_at = Some(Utc::now());
    }
}

fn label(secs: i64) -> String {
    match secs {
        604_800 => "week".into(),
        86_400 => "day".into(),
        s if s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

fn ts(secs: i64) -> Option<DateTime<Utc>> {
    (secs > 0).then(|| DateTime::from_timestamp(secs, 0)).flatten()
}

/// Reads the quota headers a Claude or ChatGPT response carries.
pub fn observe(acct: &Account, headers: &reqwest::header::HeaderMap, epoch: u64) {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty());
    let num = |n: &str| h(n).and_then(|v| v.parse::<f64>().ok());
    let mut windows = Vec::new();
    let mut plan = None;
    match acct.provider {
        Provider::Claude => {
            for (key, name) in [("5h", "5h"), ("7d", "week")] {
                let Some(u) = num(&format!("anthropic-ratelimit-unified-{key}-utilization")) else { continue };
                let rejected = h(&format!("anthropic-ratelimit-unified-{key}-status")) == Some("rejected");
                let reset = num(&format!("anthropic-ratelimit-unified-{key}-reset")).and_then(|t| ts(t as i64));
                let used = if rejected { 100.0 } else { (u * 100.0).clamp(0.0, 100.0) };
                windows.push(Window { name: name.into(), used, resets_at: reset, model: None });
            }
        }
        Provider::Codex => {
            for which in ["primary", "secondary"] {
                let minutes = num(&format!("x-codex-{which}-window-minutes")).unwrap_or(0.0) as i64;
                let Some(used) = num(&format!("x-codex-{which}-used-percent")).filter(|_| minutes > 0) else {
                    continue;
                };
                let reset = num(&format!("x-codex-{which}-reset-at")).and_then(|t| ts(t as i64)).or_else(|| {
                    num(&format!("x-codex-{which}-reset-after-seconds"))
                        .map(|s| Utc::now() + chrono::Duration::seconds(s as i64))
                });
                windows.push(Window {
                    name: label(minutes * 60),
                    used: used.clamp(0.0, 100.0),
                    resets_at: reset,
                    model: None,
                });
            }
            plan = h("x-codex-plan-type").map(String::from);
            if let Some(etag) = h("x-models-etag") {
                acct.state.lock().models_etag = Some(etag.to_string());
            }
        }
        _ => return,
    }
    let mut st = acct.state.lock();
    if st.quota_epoch == epoch && !st.quota_refreshing {
        st.set_quota(windows, plan);
    }
}

/// Codex websocket sessions report quota as a `codex.rate_limits` event.
pub fn observe_codex_event(acct: &Account, v: &Value, epoch: u64) {
    if v["type"] != "codex.rate_limits" {
        return;
    }
    let reading = readings::codex_event(v);
    let mut st = acct.state.lock();
    if st.quota_epoch == epoch && !st.quota_refreshing {
        let has_limits = !reading.limits.is_empty();
        st.set_quota(reading.windows, reading.plan);
        for limit in reading.limits {
            st.quota.limits.retain(|old| old.id != limit.id || old.scope != limit.scope);
            st.quota.limits.push(limit);
        }
        if has_limits {
            st.quota.updated_at = Some(Utc::now());
        }
    }
}

#[cfg(test)]
fn claude_windows(v: &Value) -> Vec<Window> {
    readings::claude(v).windows
}

#[cfg(test)]
fn codex_windows(v: &Value) -> Vec<Window> {
    readings::codex(v).windows
}

/// Meta has no usage endpoint. Its key mint is free, hands back the account's
/// same key, and may carry the subscription snapshot; stream frames are the
/// reliable source. Background polling skips idle Meta accounts and only runs
/// this once on startup without a reading or after an exhausted window resets;
/// manual refreshes and sign-in call `poll` directly.
async fn poll_meta(app: &App, acct: &Arc<Account>) -> anyhow::Result<()> {
    if !matches!(&*acct.cred.read(), Credential::OAuth(o) if o.field("dca_token").is_some()) {
        return Ok(());
    }
    // No epoch is captured before the mint: publishing the rotated key may bump
    // it (a changed base URL is a changed identity), and the reading belongs to
    // the credential just published either way.
    let minted = crate::oauth::meta_mint_refresh(app, acct).await?;
    let mut st = acct.state.lock();
    if !st.quota_refreshing {
        st.quota_epoch += 1;
        st.quota.checked_at = Some(Utc::now());
        apply_reading(&mut st, readings::meta(&minted));
    }
    Ok(())
}

async fn fetch_antigravity_quota(
    http: &reqwest::Client,
    acct: &Account,
    base: &str,
    token: &str,
    project: &str,
) -> anyhow::Result<Reading> {
    usage_gate(acct)?;
    let resp = http
        .post(format!("{base}/v1internal:retrieveUserQuotaSummary"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "project": project }))
        .header("user-agent", crate::antigravity::user_agent())
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    usage_answered(acct, resp.status(), resp.headers());
    let v: Value = resp.error_for_status()?.json().await?;
    Ok(readings::antigravity(&v))
}

/// Asks the provider's usage endpoint (free, no tokens) for current quota.
pub async fn poll(app: &App, acct: &Arc<Account>) -> anyhow::Result<()> {
    // Its collector reads a watch-only account's quota; Fusebox has no sign-in to ask with.
    if acct.watch.is_some() {
        return Ok(());
    }
    if acct.provider == Provider::Meta {
        return poll_meta(app, acct).await;
    }
    let epoch = acct.quota_epoch();
    let (token, account_id) = match &*acct.cred.read() {
        Credential::OAuth(o) if o.base_url.is_none() => (o.access_token.clone(), o.account_id.clone()),
        _ => return Ok(()),
    };
    let http = app.http.control_for_account(acct);
    if matches!(acct.provider, Provider::Claude | Provider::Codex | Provider::Antigravity) {
        usage_gate(acct)?;
    }
    let answered = |resp: reqwest::Response| {
        usage_answered(acct, resp.status(), resp.headers());
        resp.error_for_status()
    };
    let reading = match acct.provider {
        Provider::Claude => {
            let resp = http
                .get(CLAUDE_USAGE)
                .bearer_auth(&token)
                .header("anthropic-beta", "oauth-2025-04-20")
                .header("user-agent", crate::clients::claude_user_agent())
                .timeout(Duration::from_secs(15))
                .send()
                .await?;
            let v: Value = answered(resp)?.json().await?;
            readings::claude(&v)
        }
        Provider::Codex => {
            let mut rb = http
                .get(CODEX_USAGE)
                .bearer_auth(&token)
                .header("user-agent", crate::clients::codex_user_agent())
                .header("originator", crate::upstream::CODEX_ORIGINATOR)
                .timeout(Duration::from_secs(15));
            if let Some(id) = &account_id {
                rb = rb.header("chatgpt-account-id", id);
            }
            let v: Value = answered(rb.send().await?)?.json().await?;
            readings::codex(&v)
        }
        Provider::Antigravity => {
            let Some(project) = crate::antigravity::project(acct) else { return Ok(()) };
            fetch_antigravity_quota(&http, acct, &crate::antigravity::request_base(acct), &token, &project).await?
        }
        _ => return Ok(()),
    };
    let mut st = acct.state.lock();
    if st.quota_epoch == epoch && !st.quota_refreshing {
        st.quota_epoch += 1;
        apply_reading(&mut st, reading);
    }
    Ok(())
}

/// The subscription endpoint is scoped to the signed-in ChatGPT account, not its
/// default workspace. Only the active entitlement identifies the current paid tier;
/// past subscriptions and scheduled changes must not label the current account.
fn codex_plan(value: &Value) -> anyhow::Result<PlanDetails> {
    let plan = value["plan_type"].as_str().map(str::trim).filter(|s| !s.is_empty());
    if plan.is_none() {
        anyhow::bail!("ChatGPT subscription response is missing plan_type")
    }
    let entitlement = &value["entitlement"];
    let subscription_plan = (entitlement["has_active_subscription"] == true)
        .then(|| entitlement["subscription_plan"].as_str())
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    Ok(PlanDetails::Codex(subscription_plan, Renewal::from_codex(value)))
}

/// Reads Claude and Antigravity plan names and ChatGPT subscription SKUs without using
/// model tokens.
pub async fn poll_plan(app: &App, acct: &Arc<Account>) -> anyhow::Result<()> {
    if !matches!(acct.provider, Provider::Claude | Provider::Codex | Provider::Antigravity) || acct.watch.is_some() {
        return Ok(());
    }
    let (epoch, identity_epoch) = {
        let st = acct.state.lock();
        (st.quota_epoch, st.identity_epoch)
    };
    let (token, account_id) = match &*acct.cred.read() {
        Credential::OAuth(o) if o.base_url.is_none() => (o.access_token.clone(), o.account_id.clone()),
        _ => return Ok(()),
    };
    let http = app.http.control_for_account(acct);
    let details = match acct.provider {
        Provider::Claude => match crate::oauth::claude_profile(&http, &token).await {
            Ok(profile) => {
                // The profile names the account uuid a sign-in's file may lack.
                if account_id.is_none()
                    && let Some(uuid) = profile["account"]["uuid"].as_str()
                {
                    crate::oauth::adopt_claude_account_uuid(acct, uuid, identity_epoch).await;
                }
                Ok(PlanDetails::Named(crate::oauth::claude_plan(&profile), crate::oauth::claude_plan_name(&profile)))
            }
            Err(e) => Err(e),
        },
        Provider::Codex => {
            async {
                let Some(id) = account_id.as_deref().filter(|id| !id.is_empty()) else {
                    anyhow::bail!("ChatGPT subscription check requires an account ID")
                };
                let value: Value = http
                    .get(CODEX_SUBSCRIPTION)
                    .query(&[("account_id", id)])
                    .bearer_auth(&token)
                    .header("chatgpt-account-id", id)
                    .header("user-agent", crate::clients::codex_user_agent())
                    .header("originator", crate::upstream::CODEX_ORIGINATOR)
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                codex_plan(&value)
            }
            .await
        }
        Provider::Antigravity => crate::antigravity::load_standing(&http, acct, &token).await.map(PlanDetails::Google),
        _ => unreachable!(),
    };
    if let Ok(PlanDetails::Google(standing)) = &details
        && acct.quota_epoch() == epoch
    {
        verified(acct, standing);
    }
    let mut st = acct.state.lock();
    // A different account signed in to this file while the plan was read.
    if st.quota_epoch == epoch {
        st.quota.plan_read(Utc::now(), details.as_ref().ok().cloned());
    }
    details.map(drop)
}

/// Google no longer asks for verification: the account serves again. Only a refused
/// request starts a hold; this answer alone never takes a serving account out.
fn verified(acct: &Account, standing: &crate::antigravity::Standing) {
    if standing.verify.is_none() && acct.google_hold().is_some_and(|h| h.kind == crate::antigravity::HoldKind::Verify) {
        tracing::info!(account = %acct.label, "Google no longer asks to verify this Antigravity account");
        acct.release_google_hold();
    }
}

/// Provider usage is authoritative, but absent windows cannot prove a cooldown has ended.
#[cfg(test)]
pub fn authoritative(st: &mut crate::accounts::AccountState, windows: Vec<Window>, plan: Option<String>) {
    apply_reading(st, Reading { windows, plan, ..Default::default() });
}

fn apply_reading(st: &mut crate::accounts::AccountState, reading: Reading) {
    let Reading { windows, limits, plan, plan_name, tier, subscription_active, no_five_hour, replaces_limits } =
        reading;
    if tier.is_some() {
        st.quota.meta_tier = tier;
    }
    if let Some(active) = subscription_active {
        st.quota.subscription_inactive = !active;
    }
    // Only a provider-confirmed absence retires a retained 5-hour window; an omitted one stays.
    let retired = |w: &Window| no_five_hour && w.name == "5h" && w.model.is_none();
    if windows.is_empty() && limits.is_empty() {
        st.quota.set(windows, plan);
        if plan_name.is_some() {
            st.quota.plan_name = plan_name;
        }
        return;
    }
    let covered: Vec<String> = st
        .quota_cooldowns
        .keys()
        .filter(|model| {
            let model = if model.as_str() == "*" { "" } else { model.as_str() };
            st.quota
                .windows
                .iter()
                .filter(|old| old.model.as_ref().is_none_or(|m| model.contains(m)))
                .all(|old| retired(old) || windows.iter().any(|new| new.name == old.name && new.model == old.model))
                && st
                    .quota
                    .limits
                    .iter()
                    .filter(|old| old.applies(model))
                    .all(|old| limits.iter().any(|new| new.id == old.id && new.scope == old.scope))
        })
        .cloned()
        .collect();
    st.set_quota(windows, plan);
    // After `set`, so a plan change (which clears the old name) still ends named.
    if plan_name.is_some() {
        st.quota.plan_name = plan_name;
    }
    if no_five_hour {
        st.quota.windows.retain(|w| !retired(w));
        st.quota.no_five_hour_limit = true;
        st.attribution.retire("5h");
    }
    if let Some(prefix) = replaces_limits {
        st.quota.limits.retain(|old| !old.id.starts_with(prefix) || old.id == GOOGLE_CREDITS);
    }
    // An omitted scope cannot erase a spending cap learned on an earlier read.
    for limit in limits {
        st.quota.limits.retain(|old| old.id != limit.id || old.scope != limit.scope);
        st.quota.limits.push(limit);
    }
    // Antigravity's group limits are windows to attribution: each counts its own models.
    let groups = st.quota.group_windows();
    if !groups.is_empty() {
        st.attribution.reading_scoped(&groups, Utc::now());
    }
    st.quota.updated_at = Some(Utc::now());
    st.quota.refreshed_at = st.quota.updated_at;
    if st
        .quota
        .reset_recheck
        .as_ref()
        .is_some_and(|(until, before)| *until <= Utc::now() || !shows_before_reset(before, &st.quota.windows))
    {
        st.quota.reset_recheck = None;
    }
    let quota = &st.quota;
    st.quota_cooldowns.retain(|model, _| {
        !covered.contains(model) || quota.pressure(if model == "*" { "" } else { model }).is_none_or(|u| u >= 100.0)
    });
    st.settle_quota_error(Utc::now());
}

/// The Google AI credit balance as a limit: shown with the account's quota, never routed by.
fn google_credits(balance: f64) -> Limit {
    Limit {
        id: GOOGLE_CREDITS.into(),
        name: "Google AI credits".into(),
        scope: Scope::Credits,
        used_percent: None,
        used: None,
        limit: None,
        remaining: Some(balance),
        unit: None,
        unlimited: None,
        enabled: None,
        resets_at: None,
    }
}

/// A watch-only account's quota as Google's own CLI read it on a collector's machine (see
/// [`crate::watch`]): a summary in `retrieveUserQuotaSummary`'s shape, the credit
/// balance when the CLI gave one (otherwise the last one stays), and the plan.
pub fn reported(
    st: &mut crate::accounts::AccountState,
    summary: &Value,
    credits: Option<f64>,
    plan: Option<&crate::usage::collector::QuotaPlan>,
) {
    apply_reading(st, readings::antigravity(summary));
    // The plan as the collector's `agy acp` named it for this Google account, name and all.
    // The collector sends it with every good reading it knows it for, so one without it (a
    // new sign-in, or a collector that reads no plans) has none to show.
    st.quota.plan = plan.map(|p| p.id.clone());
    st.quota.plan_name = plan.and_then(|p| p.name.clone());
    if let Some(balance) = credits {
        st.quota.limits.retain(|l| l.id != GOOGLE_CREDITS);
        st.quota.limits.push(google_credits(balance));
    }
}

pub fn usage(st: &mut crate::accounts::AccountState, provider: Provider, value: &Value) {
    let reading = match provider {
        Provider::Claude => readings::claude(value),
        Provider::Codex => readings::codex(value),
        Provider::Antigravity => readings::antigravity(value),
        Provider::Meta => readings::meta(value),
        _ => return,
    };
    apply_reading(st, reading);
}

/// Meta streams report subscription use as a `response.subscription_usage`
/// frame: a partial observation like Claude's headers, so it updates the
/// windows without claiming a usage-endpoint refresh.
#[cfg(test)]
pub fn observe_meta_frame(acct: &Account, v: &Value) {
    observe_meta_frame_for(acct, v, acct.attempt_epoch());
}

pub fn observe_meta_frame_for(acct: &Account, v: &Value, epoch: crate::accounts::AttemptEpoch) {
    if v["type"] != "response.subscription_usage" {
        return;
    }
    let reading = readings::meta(v);
    let mut st = acct.state.lock();
    if st.quota_epoch != epoch.quota || st.quota_refreshing {
        return;
    }
    if reading.tier.is_some() {
        st.quota.meta_tier = reading.tier;
    }
    let windows = reading.windows;
    if windows.is_empty() {
        return;
    }
    st.set_quota(windows, None);
}

/// Keeps quota and model lists fresh for signed-in Claude, ChatGPT and Meta accounts.
pub async fn poller(app: Arc<App>) {
    tokio::time::sleep(Duration::from_secs(2)).await;
    loop {
        let checks = app.pool.all().into_iter().map(|acct| poll_account(&app, acct));
        let quota = poll_batch(checks).await;
        let lists = crate::discovery::refresh_due(&app).await;
        crate::discovery::prune(&app);
        if quota || lists {
            app.broadcast("accounts", Value::Null);
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

async fn poll_batch<F: std::future::Future<Output = bool>>(checks: impl IntoIterator<Item = F>) -> bool {
    futures::stream::iter(checks)
        .buffer_unordered(POLL_CONCURRENCY)
        .fold(false, |changed, refreshed| async move { changed || refreshed })
        .await
}

async fn poll_account(app: &Arc<App>, acct: Arc<Account>) -> bool {
    if acct.provider == Provider::Antigravity && acct.watch.is_none() && app.antigravity_tos_paused_until().is_some() {
        return false;
    }
    let mut changed = false;
    // Find an Antigravity account's project without waiting for a request; its model
    // list and quota need it.
    if acct.provider == Provider::Antigravity
        && acct.is_oauth()
        && crate::antigravity::project(&acct).is_none()
        && !acct.state.lock().disabled
        && !acct.held_out()
    {
        match crate::oauth::ensure_ready(app, &acct).await {
            Ok(()) => changed = true,
            Err(e) => tracing::debug!(account = %acct.label, "antigravity setup failed: {e:#}"),
        }
    }
    if !matches!(acct.provider, Provider::Claude | Provider::Codex | Provider::Antigravity | Provider::Meta)
        || !acct.is_oauth()
    {
        return changed;
    }
    // Banked resets and separate plan reads are Claude/Codex features; Meta's
    // tier comes with its mints and stream frames.
    let reset_stale = matches!(acct.provider, Provider::Claude | Provider::Codex) && app.cfg().banked_resets && {
        let st = acct.state.lock();
        !st.disabled
            && st.quota.usage_wait(Utc::now()).is_none()
            && st.banked_resets.as_ref().is_none_or(|v| {
                (Utc::now() - v.checked_at).num_seconds() >= RESET_POLL_EVERY
                    || crate::banked_resets::expiry_passed(v, Utc::now())
            })
    };
    if reset_stale {
        let _ = crate::banked_resets::refresh(app, &acct).await;
        changed = true;
    }
    if matches!(acct.provider, Provider::Claude | Provider::Codex) {
        changed |= crate::banked_resets::automatic_check(app, &acct).await;
    }
    let plan_due = matches!(acct.provider, Provider::Claude | Provider::Codex | Provider::Antigravity)
        && matches!(&*acct.cred.read(), Credential::OAuth(o) if o.base_url.is_none()
        && (acct.provider != Provider::Codex || o.account_id.as_ref().is_some_and(|id| !id.is_empty())))
        && {
            // A verification hold is checked again every ten minutes; a suspension is not.
            let hold = acct.google_hold().map(|h| h.kind);
            let st = acct.state.lock();
            !st.disabled
                && match hold {
                    None => st.quota.plan_due(Utc::now()),
                    Some(crate::antigravity::HoldKind::Verify) => {
                        st.quota.plan_due_within(Utc::now(), crate::antigravity::VERIFY_RECHECK.num_seconds())
                    }
                    Some(crate::antigravity::HoldKind::Suspended) => false,
                }
        };
    if plan_due && crate::oauth::ensure_fresh(app, &acct, chrono::Duration::minutes(5), false).await.is_ok() {
        // What the dashboard shows from it: the plan, Google's hold and the credit balance.
        let shown = |st: &crate::accounts::AccountState| {
            let credits = st.quota.limits.iter().find(|l| l.id == GOOGLE_CREDITS).cloned();
            (st.quota.plan.clone(), st.quota.subscription_plan.clone(), st.google_hold.is_some(), credits)
        };
        let before = shown(&acct.state.lock());
        if let Err(e) = poll_plan(app, &acct).await {
            tracing::debug!(account = %acct.label, "plan check failed: {e:#}");
        }
        changed |= shown(&acct.state.lock()) != before;
    }
    // Google holds the account out: its usage can wait until it serves again.
    let held = acct.google_hold().is_some();
    let stale = {
        let st = acct.state.lock();
        !held
            && !st.disabled
            && st.quota.needs_background_refresh(
                acct.provider,
                &acct.id,
                Utc::now(),
                st.quota_cooldowns.values().copied(),
            )
    };
    if !stale || crate::oauth::ensure_fresh(app, &acct, chrono::Duration::minutes(5), false).await.is_err() {
        return changed;
    }
    let before = acct.state.lock().quota.refreshed_at;
    let token_before_poll = match &*acct.cred.read() {
        crate::accounts::Credential::OAuth(o) => Some(o.access_token.clone()),
        _ => None,
    };
    let mut result = poll(app, &acct).await;
    // A refused read says little while the token may simply be stale: the token
    // above was refreshed only if it was near expiry. So the first refusal of a
    // run refreshes the token and reads again, and only a refused read with a
    // freshly refreshed token counts. A failed refresh counts nothing; its own
    // fault reports it.
    let mut countable = true;
    if refused(&result).is_some() && acct.state.lock().quota.refused_checks == 0 {
        match crate::oauth::ensure_fresh_for_token(
            app,
            &acct,
            chrono::Duration::minutes(5),
            true,
            token_before_poll.as_deref(),
        )
        .await
        {
            Ok(()) => result = poll(app, &acct).await,
            Err(e) => {
                countable = false;
                tracing::debug!(account = %acct.label, "refresh after a refused usage read failed: {e:#}");
            }
        }
    }
    {
        let mut st = acct.state.lock();
        let refreshed = st.quota.refreshed_at.is_some() && st.quota.refreshed_at != before;
        if countable && let Some(status) = refused(&result) {
            st.quota.usage_refused(Utc::now(), status);
        }
        st.quota.checked(Utc::now(), refreshed);
        // An answered read ends a refusal run, even one with nothing to report.
        if result.is_ok() {
            st.quota.refused_checks = 0;
            st.quota.refused_since = None;
            st.quota.refused_status = None;
        }
    }
    match result {
        Ok(()) => changed = true,
        Err(e) => tracing::debug!(account = %acct.label, "quota check failed: {e:#}"),
    }
    changed
}

/// The status of a usage read the provider refused with 401 or 403.
fn refused(result: &anyhow::Result<()>) -> Option<u16> {
    // Anywhere in the chain, so added context can't hide it.
    let status = result.as_ref().err()?.chain().find_map(|e| e.downcast_ref::<reqwest::Error>())?.status()?.as_u16();
    matches!(status, 401 | 403).then_some(status)
}

#[cfg(test)]
mod tests {

    #[test]
    fn antigravity_groups_are_windows_for_pools_and_attribution_but_never_for_routing() {
        let mut st = crate::accounts::AccountState::default();
        let use_of = |model: &str, client: &str| crate::attribution::Use {
            at: Utc::now(),
            cost: Some(1.0),
            tokens: 1.0,
            client: client.into(),
            session: None,
            model: Some(model.into()),
        };
        let reading = |gemini_week: f64, claude_week: f64| {
            json!({"groups": [
                {"displayName": "Claude and GPT models", "buckets": [
                    {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": claude_week, "resetTime": "2099-01-03T00:00:00Z"},
                    {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1}]},
                {"displayName": "Gemini Models", "buckets": [
                    {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": gemini_week, "resetTime": "2099-01-02T00:00:00Z"},
                    {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.5}]}]})
        };
        usage(&mut st, Provider::Antigravity, &reading(0.9, 0.9));
        assert!(st.quota.windows.is_empty(), "routing keeps reading the limits");
        let shown: Vec<(String, Option<String>, f64)> =
            st.quota.group_windows().into_iter().map(|(w, _)| (w.name, w.model, w.used.round())).collect();
        let row = |name: &str, model: Option<&str>, used: f64| (name.to_string(), model.map(String::from), used);
        assert_eq!(
            shown,
            [
                row("5h", None, 50.0),
                row("week", None, 10.0),
                row("5h", Some("Claude & GPT"), 0.0),
                row("week", Some("Claude & GPT"), 10.0)
            ]
        );
        let keys: Vec<String> = st.attribution.current.iter().map(crate::attribution::window_key).collect();
        assert_eq!(keys, ["5h", "week", "5h · Claude & GPT", "week · Claude & GPT"]);
        // Each group's rise goes to the clients of its own models.
        st.attribution.record(use_of("gemini-4-neon-high", "gemini-client"));
        st.attribution.record(use_of("claude-opus-5-5-high", "claude-client"));
        usage(&mut st, Provider::Antigravity, &reading(0.0, 0.8));
        let share = |key: &str| {
            let s = st.attribution.current.iter().find(|s| crate::attribution::window_key(s) == key).unwrap();
            s.clients.keys().cloned().collect::<Vec<_>>()
        };
        assert_eq!(share("week"), ["gemini-client"]);
        assert_eq!(share("week · Claude & GPT"), ["claude-client"]);
        // A spent Gemini group leaves Claude routable.
        assert!(st.quota.exhausted("gemini-4-neon-high"));
        assert!(!st.quota.exhausted("claude-opus-5-5-high"));
    }

    #[test]
    fn the_google_ai_credit_balance_is_shown_with_the_limits_and_kept_across_readings() {
        let mut q = Quota::default();
        let standing = |credits| crate::antigravity::Standing {
            plan: Some("g1-ultra-tier".into()),
            plan_name: Some("Google AI Ultra".into()),
            credits,
            verify: None,
        };
        q.plan_read(Utc::now(), Some(PlanDetails::Google(standing(Some((1250.0, Some(50.0)))))));
        assert_eq!(q.plan_name.as_deref(), Some("Google AI Ultra"));
        let credits = q.limits.iter().find(|l| l.id == GOOGLE_CREDITS).unwrap();
        assert_eq!((credits.scope.clone(), credits.remaining), (Scope::Credits, Some(1250.0)));
        assert!(!q.exhausted("claude-opus-5-5-high"), "credits route nothing");
        let mut st = crate::accounts::AccountState::default();
        st.quota = q;
        usage(
            &mut st,
            Provider::Antigravity,
            &json!({"groups": [{"displayName": "Gemini Models", "buckets": [{"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 1}]}]}),
        );
        assert!(st.quota.limits.iter().any(|l| l.id == GOOGLE_CREDITS), "a usage reading keeps the balance");
        st.quota.plan_read(Utc::now(), Some(PlanDetails::Google(standing(None))));
        assert!(!st.quota.limits.iter().any(|l| l.id == GOOGLE_CREDITS));
    }

    #[test]
    fn google_lifts_a_verification_hold_once_it_no_longer_asks() {
        let dir = std::env::temp_dir().join(format!("fusebox-verify-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = json!({"type": "antigravity", "access_token": "t", "email": "a@example.invalid", "project_id": "p"});
        std::fs::write(dir.join("antigravity-a.json"), file.to_string()).unwrap();
        let pool = crate::accounts::Pool::default();
        pool.reload(&crate::config::Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() });
        let _ = std::fs::remove_dir_all(&dir);
        let acct = pool.all()[0].clone();
        let hold = |kind| crate::antigravity::Hold {
            kind,
            message: "Verify your account to continue.".into(),
            link: None,
            link_text: None,
            since: Utc::now(),
            error_id: None,
        };
        let still = crate::antigravity::Standing {
            verify: Some(hold(crate::antigravity::HoldKind::Verify)),
            ..Default::default()
        };
        let cleared = crate::antigravity::Standing::default();
        acct.hold_for_google(hold(crate::antigravity::HoldKind::Verify));
        // The first check waits its ten minutes from the refusal, not from the last plan read.
        let every = crate::antigravity::VERIFY_RECHECK.num_seconds();
        assert!(!acct.state.lock().quota.plan_due_within(Utc::now(), every));
        assert!(acct.state.lock().quota.plan_due_within(Utc::now() + chrono::Duration::seconds(every), every));
        verified(&acct, &still);
        assert!(acct.held_out());
        verified(&acct, &cleared);
        assert!(!acct.held_out());
        assert!(acct.state.lock().last_error(Utc::now()).is_none(), "its error goes with it");
        // A suspension waits for its owner, whatever loadCodeAssist says.
        acct.hold_for_google(hold(crate::antigravity::HoldKind::Suspended));
        verified(&acct, &cleared);
        assert!(acct.held_out());
        // Nor does a request-free check ever start a hold.
        acct.release_google_hold();
        verified(&acct, &still);
        assert!(!acct.held_out());
    }
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_sustained_run_of_refused_usage_reads_is_a_fault() {
        let now = Utc::now();
        let mut q = Quota::default();
        // One or two refusals, and a brief run, stay quiet.
        q.usage_refused(now, 403);
        q.usage_refused(now + chrono::Duration::minutes(20), 403);
        assert_eq!(q.refusal_fault(now + chrono::Duration::hours(2)), None);
        q.usage_refused(now + chrono::Duration::minutes(25), 401);
        assert_eq!(q.refusal_fault(now + chrono::Duration::minutes(29)), None, "spans under half an hour stay quiet");
        assert_eq!(
            q.refusal_fault(now + chrono::Duration::minutes(31)),
            Some((401, now)),
            "three refusals over half an hour"
        );
        // The next good read clears the run.
        q.checked(now + chrono::Duration::minutes(32), true);
        assert_eq!(q.refusal_fault(now + chrono::Duration::hours(3)), None);
        assert_eq!(q.refused_checks, 0);
    }

    #[tokio::test]
    async fn a_bounded_tos_pause_skips_background_antigravity_checks() {
        let dir = std::env::temp_dir().join(format!("fusebox-ag-pause-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("ag.json"),
            json!({"type":"antigravity","access_token":"fake",
            "project_id":"test","expired":"2000-01-01T00:00:00Z"})
            .to_string(),
        )
        .unwrap();
        let app = App::new(
            crate::config::Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() },
            dir.join("config.yaml"),
        );
        std::fs::remove_dir_all(&dir).unwrap();
        let acct = app.pool.all().remove(0);
        let before = Utc::now();
        let until = app.arm_antigravity_tos_pause(u64::MAX).unwrap();
        assert!((before + chrono::Duration::days(30)..=Utc::now() + chrono::Duration::days(30)).contains(&until));
        assert!(!poll_account(&app, acct.clone()).await);
        assert!(acct.state.lock().last_error(Utc::now()).is_none());
        *app.antigravity_tos_pause_until.lock() = Some(before);
        poll_account(&app, acct.clone()).await;
        assert!(acct.state.lock().last_error(Utc::now()).is_some(), "refresh attempted after pause");
    }

    #[tokio::test]
    async fn quota_refreshes_are_bounded_and_a_stalled_account_does_not_stop_others() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let release_first = Arc::new(tokio::sync::Notify::new());
        let (entered, mut started) = tokio::sync::mpsc::unbounded_channel();
        let (completed, mut finished) = tokio::sync::mpsc::unbounded_channel();
        let count = POLL_CONCURRENCY + 5;
        let checks = (0..count)
            .map(|index| {
                let gate = gate.clone();
                let release_first = release_first.clone();
                let entered = entered.clone();
                let completed = completed.clone();
                async move {
                    entered.send(index).unwrap();
                    let _permit = gate.acquire().await.unwrap();
                    // Keep the first account stalled while other accounts reuse slots.
                    if index == 0 {
                        release_first.notified().await;
                    }
                    completed.send(index).unwrap();
                    index == count - 1
                }
            })
            .collect::<Vec<_>>();
        let batch = tokio::spawn(poll_batch(checks));
        for _ in 0..POLL_CONCURRENCY {
            tokio::time::timeout(Duration::from_secs(2), started.recv()).await.unwrap().unwrap();
        }
        assert!(started.try_recv().is_err(), "polling should admit at most four concurrent accounts");
        // Account 0 holds one permit; another lets all other accounts complete.
        gate.add_permits(2);
        for _ in 1..count {
            let index = tokio::time::timeout(Duration::from_secs(2), finished.recv()).await.unwrap().unwrap();
            assert_ne!(index, 0);
        }
        assert!(!batch.is_finished());
        release_first.notify_one();
        assert!(tokio::time::timeout(Duration::from_secs(2), batch).await.unwrap().unwrap());
    }

    #[test]
    fn partial_headers_preserve_known_five_hour_exhaustion() {
        let reset = Utc::now() + chrono::Duration::hours(4);
        let mut q = Quota::default();
        q.set(vec![Window { name: "5h".into(), used: 100.0, resets_at: Some(reset), model: None }], None);
        q.set(
            vec![Window {
                name: "week".into(),
                used: 20.0,
                resets_at: Some(reset + chrono::Duration::days(3)),
                model: None,
            }],
            None,
        );
        assert!(q.exhausted("gpt-6.1-sol"));
        assert_eq!(q.five_hour_remaining("gpt-6.1-sol"), Some(0.0));
    }

    #[test]
    fn partial_headers_preserve_weekly_priority() {
        let reset = Utc::now() + chrono::Duration::days(3);
        let mut q = Quota::default();
        q.set(vec![Window { name: "week".into(), used: 33.0, resets_at: Some(reset), model: None }], None);
        q.set(
            vec![Window {
                name: "5h".into(),
                used: 0.0,
                resets_at: Some(reset - chrono::Duration::days(2)),
                model: None,
            }],
            None,
        );
        assert_eq!(q.weekly_reset("claude-sonnet-5-5"), Some(reset));
    }

    #[test]
    fn meta_stream_frames_update_windows_without_claiming_a_refresh() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            meta_api_key: vec![crate::config::KeyEntry { api_key: "a".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = &pool.all()[0];
        assert_eq!(acct.provider, Provider::Meta);
        observe_meta_frame(
            acct,
            &json!({"type": "response.subscription_usage", "subscription": {
                "tier": "tier-9",
                "weekly": { "resets_at": 4102444800i64, "used_percent": 1 },
                "window": { "resets_at": 4102444800i64, "used_percent": 3, "window_duration_mins": 300 },
            }}),
        );
        {
            let st = acct.state.lock();
            assert_eq!(st.quota.five_hour_remaining("muse-wonder-1.0"), Some(97.0));
            assert_eq!(st.quota.weekly_remaining("muse-wonder-1.0"), Some(99.0));
            assert!(st.quota.updated_at.is_some());
            assert!(st.quota.refreshed_at.is_none(), "a frame is an observation, not a mint");
            assert!(
                !st.quota.needs_background_refresh(Provider::Meta, &acct.id, Utc::now(), []),
                "a live stream frame satisfies Meta quota without idle re-minting"
            );
        }
        // A mint completed after this request started. Do not let an old
        // subscription frame replace the newer reading, including its tier.
        let old = acct.attempt_epoch();
        acct.state.lock().quota_epoch += 1;
        observe_meta_frame_for(
            acct,
            &json!({"type": "response.subscription_usage", "subscription": {
                "tier": "tier-1", "window": { "resets_at": 4102444800i64, "used_percent": 100, "window_duration_mins": 300 },
            }}),
            old,
        );
        assert_eq!(acct.state.lock().quota.meta_tier.as_deref(), Some("tier-9"));
        // Other frames and payload-less usage frames change nothing.
        observe_meta_frame(acct, &json!({"type": "response.created", "response": {"id": "r1"}}));
        observe_meta_frame(acct, &json!({"type": "response.subscription_usage", "subscription": {}}));
        let st = acct.state.lock();
        assert_eq!(st.quota.five_hour_remaining("muse-wonder-1.0"), Some(97.0));
    }

    #[test]
    fn partial_observations_only_slow_the_usage_refresh() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "a".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = &pool.all()[0];
        let headers = reqwest::header::HeaderMap::from_iter([
            (reqwest::header::HeaderName::from_static("x-codex-primary-window-minutes"), "10080".parse().unwrap()),
            (reqwest::header::HeaderName::from_static("x-codex-primary-used-percent"), "20".parse().unwrap()),
        ]);
        observe(acct, &headers, acct.quota_epoch());
        assert!(acct.state.lock().quota.needs_refresh(Utc::now(), [])); // headers cannot replace the first poll
        let usage_value = json!({"rate_limit":{"primary_window":{"limit_window_seconds":604800,"used_percent":20}}});
        let refreshed;
        {
            let mut st = acct.state.lock();
            usage(&mut st, Provider::Codex, &usage_value);
            refreshed = st.quota.refreshed_at.unwrap();
            let interval = poll_interval_secs("", refreshed);
            assert!((POLL_MIN..=POLL_MAX).contains(&interval));
            assert!(!st.quota.needs_refresh(refreshed + chrono::Duration::seconds(POLL_MIN - 1), []));
            assert!(!st.quota.needs_refresh(refreshed + chrono::Duration::seconds(interval - 1), []));
            assert!(st.quota.needs_refresh(refreshed + chrono::Duration::seconds(interval), []));
        }
        observe(acct, &headers, acct.quota_epoch());
        let event = json!({"type":"codex.rate_limits","primary":{"window_minutes":300,"used_percent":95,"reset_after_seconds":3600}});
        observe_codex_event(acct, &event, acct.quota_epoch());
        {
            let st = acct.state.lock();
            assert_eq!(st.quota.refreshed_at, Some(refreshed));
            // Active accounts stay on the slow 30–60m cadence while live updates keep windows current.
            assert!(!st.quota.needs_refresh(refreshed + chrono::Duration::seconds(POLL_MIN - 1), []));
            assert!(st.quota.needs_refresh(refreshed + chrono::Duration::seconds(POLL_MAX), []));
            assert_eq!(st.quota.windows.len(), 2); // WebSocket update also retains the weekly window
            assert_eq!(st.quota.five_hour_remaining("gpt-6.1-sol"), Some(5.0));
        }
        let mut st = acct.state.lock();
        usage(&mut st, Provider::Codex, &json!({}));
        assert_eq!(st.quota.refreshed_at, Some(refreshed)); // empty data does not claim a refresh
        st.quota.refreshed_at = Some(refreshed - chrono::Duration::seconds(POLL_MAX));
        usage(&mut st, Provider::Codex, &usage_value);
        assert!(!st.quota.needs_refresh(Utc::now(), []));
        assert_eq!(st.quota.five_hour_remaining("gpt-6.1-sol"), Some(5.0));
    }

    #[test]
    fn a_usage_reading_with_headroom_ends_a_quota_error() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "a".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = &pool.all()[0];
        let model = "claude-sonnet-5-5";
        acct.exhaust(model, Utc::now() + chrono::Duration::hours(2), "subscription quota exhausted: x");
        let reading = |used: f64| json!({ "five_hour": { "utilization": used, "resets_at": "2099-01-01T00:00:00Z" } });
        let mut st = acct.state.lock();
        usage(&mut st, Provider::Claude, &reading(100.0));
        assert_eq!(st.last_error(Utc::now()), Some("subscription quota exhausted: x"), "still spent");
        usage(&mut st, Provider::Claude, &reading(0.0));
        assert!(st.quota_cooldowns.is_empty());
        assert_eq!(st.last_error(Utc::now()), None, "the allowance is back before the planned reset");
        // Other errors are not the usage reading's to clear.
        st.set_error("500: upstream exploded");
        usage(&mut st, Provider::Claude, &reading(0.0));
        assert_eq!(st.last_error(Utc::now()), Some("500: upstream exploded"));
    }

    /// Usage as a verified Ultra account reported it on 2026-10-31 (trimmed).
    fn ultra_usage() -> Value {
        json!({
            "five_hour": null,
            "seven_day": { "utilization": 58.0, "resets_at": "2099-11-02T13:00:00.176119+00:00" },
            "iguana_necktie": null,
            "limits": [
                { "kind": "weekly_all", "group": "weekly", "percent": 58, "resets_at": "2099-11-02T13:00:00.176119+00:00",
                  "scope": null, "is_active": true },
                { "kind": "weekly_scoped", "group": "weekly", "percent": 0, "resets_at": "2099-11-02T13:00:00+00:00",
                  "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null }, "is_active": false },
            ],
        })
    }

    #[test]
    fn only_a_typed_list_without_a_session_proves_there_is_no_five_hour_limit() {
        assert!(readings::claude_no_five_hour(&ultra_usage()));
        let reading = readings::claude(&ultra_usage());
        assert!(reading.no_five_hour);
        assert!(reading.windows.iter().all(|w| w.name != "5h"));
        assert!(reading.limits.iter().all(|l| !l.name.is_empty()), "account-wide entries make no nameless limits");
        // An idle window on a plan that has one, as Max reported it the same night.
        let mut idle = ultra_usage();
        idle["limits"].as_array_mut().unwrap().insert(
            0,
            json!({ "kind": "session", "group": "session", "percent": 0, "resets_at": null, "is_active": true }),
        );
        assert!(!readings::claude_no_five_hour(&idle));
        let reading = readings::claude(&idle);
        assert!(!reading.no_five_hour);
        let five = reading.windows.iter().find(|w| w.name == "5h").expect("the session entry stands in");
        assert_eq!((five.used, five.resets_at), (0.0, None));
        assert_eq!(reading.windows.iter().filter(|w| w.name == "week").count(), 1, "seven_day wins over weekly_all");
        // Without a typed list, a null is only an idle or unknown window.
        for v in [
            json!({ "five_hour": null, "seven_day": { "utilization": 1.0 } }),
            json!({ "five_hour": null, "limits": [] }),
            json!({ "limits": [{ "kind": "weekly_all", "percent": 1 }] }),
            json!({ "five_hour": { "utilization": 3.0 }, "limits": [{ "kind": "weekly_all", "percent": 1 }] }),
            // A malformed weekly entry proves nothing either, nor does a list with an entry
            // it can't classify, or one that names a session in any way.
            json!({ "five_hour": null, "limits": [{ "kind": "weekly_all" }] }),
            json!({ "five_hour": null, "limits": [{ "kind": "weekly_all", "percent": 140 }] }),
            json!({ "five_hour": null, "limits": [{ "kind": "weekly_all", "percent": 1 }, { "kind": null, "group": "session" }] }),
            json!({ "five_hour": null, "limits": [{ "kind": "weekly_all", "percent": 1 }, { "kind": " " }] }),
            json!({ "five_hour": null, "limits": [{ "kind": "weekly_all", "percent": 1 }, 5] }),
            json!({ "five_hour": null, "limits": [{ "kind": "weekly_all", "percent": 1 }, { "kind": "x", "group": "session" }] }),
        ] {
            assert!(!readings::claude_no_five_hour(&v), "{v}");
        }
    }

    #[test]
    fn a_malformed_session_entry_is_no_proof_of_absence() {
        let mut st = crate::accounts::AccountState::default();
        st.quota.plan = Some("max_20x".into());
        let reset = Utc::now() + chrono::Duration::hours(2);
        let week = json!({ "utilization": 20, "resets_at": Utc::now() + chrono::Duration::days(2) });
        usage(
            &mut st,
            Provider::Claude,
            &json!({ "five_hour": { "utilization": 100, "resets_at": reset }, "seven_day": week }),
        );
        usage(
            &mut st,
            Provider::Claude,
            &json!({ "five_hour": null, "seven_day": week, "limits": [
                { "kind": "weekly_all", "group": "weekly", "percent": 20, "resets_at": Utc::now() + chrono::Duration::days(2), "is_active": true },
                { "kind": null, "group": "session", "percent": 100, "resets_at": reset, "is_active": true },
            ] }),
        );
        assert!(!st.quota.no_five_hour_limit);
        assert!(st.quota.exhausted("claude-sonnet-5-5"));
    }

    #[test]
    fn ultra_and_max_20x_are_the_same_plan() {
        assert!(same_plan("ultra", "max_20x") && same_plan("max_20x", "ultra") && same_plan("pro", "pro"));
        assert!(!same_plan("max_5x", "max_20x") && !same_plan("max", "ultra"));
        let mut st = crate::accounts::AccountState::default();
        let week = |used| Window {
            name: "week".into(),
            used,
            resets_at: Some(Utc::now() + chrono::Duration::days(2)),
            model: None,
        };
        st.set_quota(vec![week(10.0)], Some("max_20x".into()));
        st.set_quota(vec![week(11.0)], Some("max_20x".into()));
        st.quota.plan_name = Some("Ultra".into());
        st.set_quota(vec![week(12.0)], Some("ultra".into()));
        assert_eq!(st.quota.plan_name.as_deref(), Some("Ultra"), "a new identifier for the same plan keeps the name");
        st.set_quota(vec![week(13.0)], Some("max_5x".into()));
        assert_eq!(st.quota.plan_name, None, "a real change of plan forgets it");
    }

    #[test]
    fn malformed_typed_limits_never_retire_a_spent_five_hour_window() {
        let mut st = crate::accounts::AccountState::default();
        let reset = Utc::now() + chrono::Duration::hours(2);
        let week = json!({ "utilization": 20, "resets_at": Utc::now() + chrono::Duration::days(2) });
        usage(
            &mut st,
            Provider::Claude,
            &json!({ "five_hour": { "utilization": 100, "resets_at": reset }, "seven_day": week }),
        );
        usage(
            &mut st,
            Provider::Claude,
            &json!({ "five_hour": null, "seven_day": week, "limits": [{ "kind": "weekly_all" }] }),
        );
        assert!(!st.quota.no_five_hour_limit);
        assert!(st.quota.exhausted("claude-sonnet-5-5"));
    }

    #[test]
    fn a_confirmed_missing_five_hour_limit_retires_the_window_and_its_cooldown() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "a".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = &pool.all()[0];
        let model = "claude-sonnet-5-5";
        let renews = Utc::now() + chrono::Duration::hours(2);
        acct.exhaust(model, renews, "subscription quota exhausted: x");
        let mut st = acct.state.lock();
        usage(
            &mut st,
            Provider::Claude,
            &json!({
                "five_hour": { "utilization": 100.0, "resets_at": renews },
                "seven_day": { "utilization": 50.0, "resets_at": "2099-11-02T13:00:00Z" },
            }),
        );
        assert!(st.quota.exhausted(model) && !st.quota_cooldowns.is_empty());
        // The 5-hour limit goes away: a weekly reading alone keeps it, the Ultra one retires it.
        usage(&mut st, Provider::Claude, &json!({ "seven_day": { "utilization": 51.0 } }));
        assert!(st.quota.exhausted(model), "an omitted window stays");
        usage(&mut st, Provider::Claude, &ultra_usage());
        assert!(st.quota.no_five_hour_limit);
        assert!(st.quota.windows.iter().all(|w| w.name != "5h"));
        assert_eq!(st.quota.five_hour_remaining(model), None);
        assert!(!st.quota.exhausted(model));
        assert!(st.quota_cooldowns.is_empty());
        assert_eq!(st.last_error(Utc::now()), None);
        assert!(st.attribution.current.iter().all(|s| s.name != "5h"));
        assert!(st.attribution.previous.iter().any(|s| s.name == "5h"), "its last instance is kept as finished");
        let shown = serde_json::to_value(&st.quota).unwrap();
        assert_eq!(shown["no_five_hour_limit"], true);
        // A spent week still blocks.
        let mut spent = ultra_usage();
        spent["seven_day"]["utilization"] = json!(100.0);
        usage(&mut st, Provider::Claude, &spent);
        assert!(st.quota.exhausted(model));
        // A limit that comes back, from usage or from headers, is followed again.
        drop(st);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("anthropic-ratelimit-unified-5h-utilization", "0.25".parse().unwrap());
        observe(acct, &headers, acct.quota_epoch());
        let st = acct.state.lock();
        assert!(!st.quota.no_five_hour_limit);
        assert_eq!(st.quota.five_hour_remaining(model), Some(75.0));
    }

    /// A ChatGPT Pro usage reading as production saw it on 31 October 2026: one weekly
    /// window and an explicit null where plans with a 5-hour limit report it.
    fn pro_usage() -> Value {
        json!({
            "plan_type": "pro",
            "rate_limit": { "allowed": true, "limit_reached": false,
                "primary_window": { "limit_window_seconds": 604800, "reset_after_seconds": 464551,
                    "reset_at": 4102444800i64, "used_percent": 17 },
                "secondary_window": null },
            "code_review_rate_limit": null,
            "additional_rate_limits": null,
            "credits": { "balance": "61840.9086050000", "has_credits": true, "unlimited": false },
        })
    }

    #[test]
    fn only_a_complete_codex_reading_without_a_short_window_proves_there_is_no_five_hour_limit() {
        assert!(readings::codex_no_five_hour(&pro_usage()));
        let reading = readings::codex(&pro_usage());
        assert!(reading.no_five_hour);
        assert_eq!(reading.windows.len(), 1);
        assert_eq!((reading.windows[0].name.as_str(), reading.windows[0].used), ("week", 17.0));
        let window = |secs: i64, used: i64| json!({ "limit_window_seconds": secs, "used_percent": used });
        let rate = |primary: Value, secondary: Value| {
            json!({ "rate_limit": { "allowed": true,
            "limit_reached": false, "primary_window": primary, "secondary_window": secondary } })
        };
        // Camel case and a week in the second slot count too.
        assert!(readings::codex_no_five_hour(
            &json!({ "rateLimit": { "primaryWindow": window(604800, 3), "secondaryWindow": null } })
        ));
        assert!(readings::codex_no_five_hour(&rate(Value::Null, window(604800, 3))));
        for v in [
            // Plus, used or idle: a 5-hour window of its own.
            rate(window(18000, 40), window(604800, 3)),
            rate(window(18000, 0), window(604800, 0)),
            // Any window shorter than a day.
            rate(window(43200, 0), Value::Null),
            rate(window(604800, 3), window(3600, 0)),
            // Incomplete or unclassifiable readings prove nothing.
            json!({ "rate_limit": { "primary_window": window(604800, 3) } }),
            rate(Value::Null, Value::Null),
            rate(json!({ "used_percent": 3 }), Value::Null),
            rate(json!({ "limit_window_seconds": "a week", "used_percent": 3 }), Value::Null),
            rate(window(604800, 3), json!(5)),
            json!({ "rate_limit": null }),
            json!({ "plan_type": "pro" }),
        ] {
            assert!(!readings::codex_no_five_hour(&v), "{v}");
            assert!(!readings::codex(&v).no_five_hour, "{v}");
        }
    }

    #[test]
    fn a_codex_account_without_a_five_hour_limit_retires_the_window_until_one_comes_back() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "a".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = &pool.all()[0];
        assert_eq!(acct.provider, Provider::Codex);
        let model = "gpt-6.1-sol";
        let renews = Utc::now() + chrono::Duration::hours(2);
        acct.exhaust(model, renews, "subscription quota exhausted: x");
        let mut st = acct.state.lock();
        let plus = json!({ "plan_type": "plus", "rate_limit": { "allowed": false, "limit_reached": true,
            "primary_window": { "limit_window_seconds": 18000, "used_percent": 100, "reset_at": renews.timestamp() },
            "secondary_window": { "limit_window_seconds": 604800, "used_percent": 40, "reset_at": 4102444800i64 } } });
        usage(&mut st, Provider::Codex, &plus);
        assert!(st.quota.exhausted(model) && !st.quota_cooldowns.is_empty());
        assert!(!st.quota.no_five_hour_limit);
        usage(&mut st, Provider::Codex, &pro_usage());
        assert!(st.quota.no_five_hour_limit);
        assert!(st.quota.windows.iter().all(|w| w.name != "5h"));
        assert_eq!(st.quota.five_hour_remaining(model), None);
        assert!(!st.quota.exhausted(model));
        assert!(st.quota_cooldowns.is_empty());
        assert_eq!(serde_json::to_value(&st.quota).unwrap()["no_five_hour_limit"], true);
        // Headers with only the week keep the flag; a 5-hour window from headers clears it.
        drop(st);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-codex-primary-window-minutes", "10080".parse().unwrap());
        headers.insert("x-codex-primary-used-percent", "18".parse().unwrap());
        observe(acct, &headers, acct.quota_epoch());
        assert!(acct.state.lock().quota.no_five_hour_limit);
        headers.insert("x-codex-primary-window-minutes", "300".parse().unwrap());
        headers.insert("x-codex-primary-used-percent", "25".parse().unwrap());
        headers.insert("x-codex-secondary-window-minutes", "10080".parse().unwrap());
        headers.insert("x-codex-secondary-used-percent", "18".parse().unwrap());
        observe(acct, &headers, acct.quota_epoch());
        let st = acct.state.lock();
        assert!(!st.quota.no_five_hour_limit);
        assert_eq!(st.quota.five_hour_remaining(model), Some(75.0));
    }

    #[test]
    fn a_renewed_window_or_an_ended_pause_is_read_at_the_next_round() {
        let now = Utc::now();
        let secs = chrono::Duration::seconds;
        let renews = now + secs(120);
        let mut q = Quota::default();
        q.set(vec![Window { name: "5h".into(), used: 100.0, resets_at: Some(renews), model: None }], None);
        q.refreshed_at = Some(now);
        assert!(!q.needs_refresh(renews - secs(1), []));
        assert!(q.needs_refresh(renews, []), "the window renewed after the last reading");
        q.refreshed_at = Some(renews + secs(1));
        assert!(!q.needs_refresh(renews + secs(60), []), "read once after the renewal");
        // A quota pause that ended since the last reading counts the same.
        let ended = renews + secs(30);
        assert!(!q.needs_refresh(ended - secs(1), [ended]));
        assert!(q.needs_refresh(ended, [ended]));
        // A check that brought no data still backs off.
        q.checked(ended, false);
        assert!(!q.needs_refresh(ended + secs(60), [ended]));
    }

    #[test]
    fn usage_checks_that_bring_no_data_back_off() {
        let now = Utc::now();
        let mut q = Quota::default();
        assert!(q.needs_refresh(now, []));
        q.checked(now, false);
        assert!(!q.needs_refresh(now + chrono::Duration::seconds(119), []));
        assert!(q.needs_refresh(now + chrono::Duration::seconds(120), []));
        for _ in 0..10 {
            q.checked(now, false);
        }
        assert!(!q.needs_refresh(now + chrono::Duration::seconds(POLL_MIN - 1), []));
        assert!(q.needs_refresh(now + chrono::Duration::seconds(POLL_MIN), []));
        // A successful check ends the backoff; normal polling waits 30–60 minutes.
        q.refreshed_at = Some(now);
        q.checked(now, true);
        assert!(!q.needs_refresh(now + chrono::Duration::seconds(POLL_MIN - 1), []));
        assert!(q.needs_refresh(now + chrono::Duration::seconds(POLL_MAX), []));
        q.refreshed_at = None;
        assert!(q.needs_refresh(now, []));
    }

    #[test]
    fn the_plan_is_read_every_six_hours_and_failed_reads_back_off() {
        let now = Utc::now();
        let secs = chrono::Duration::seconds;
        let mut q = Quota::default();
        assert!(q.plan_due(now));
        q.plan_read(now, None);
        assert!(!q.plan_due(now + secs(299)));
        assert!(q.plan_due(now + secs(300)));
        q.plan_read(now, None);
        assert!(!q.plan_due(now + secs(599)));
        assert!(q.plan_due(now + secs(600)));
        for _ in 0..20 {
            q.plan_read(now, None);
        }
        assert!(!q.plan_due(now + secs(PLAN_EVERY - 1)));
        assert!(q.plan_due(now + secs(PLAN_EVERY)));
        // A good read ends the backoff, and its plan replaces the last one, even with none.
        q.plan_read(now, Some(PlanDetails::Named(Some("max_20x".into()), Some("Ultra".into()))));
        assert_eq!((q.plan.as_deref(), q.plan_name.as_deref(), q.plan_failures), (Some("max_20x"), Some("Ultra"), 0));
        assert!(!q.plan_due(now + secs(PLAN_EVERY - 1)));
        q.plan_read(now, None);
        assert_eq!(q.plan.as_deref(), Some("max_20x"), "a failed read keeps the plan");
        q.plan_read(now, Some(PlanDetails::Named(None, None)));
        assert_eq!((q.plan.as_deref(), q.plan_name.as_deref()), (None, None));
        // Usage readings without a plan (Claude's) leave it alone.
        q.plan = Some("max_5x".into());
        q.set(vec![Window { name: "week".into(), used: 10.0, resets_at: None, model: None }], None);
        assert_eq!(q.plan.as_deref(), Some("max_5x"));
        let shown = serde_json::to_value(&q).unwrap();
        assert_eq!(shown["plan"], "max_5x");
        assert!(shown.get("plan_checked_at").is_none() && shown.get("plan_failures").is_none());
        assert!(shown.get("plan_name").is_none() && shown.get("no_five_hour_limit").is_none());
        q.plan_name = Some("Max".into());
        q.set(vec![], Some("pro".into()));
        assert_eq!((q.plan.as_deref(), q.plan_name), (Some("pro"), None), "a changed plan drops the old name");
    }

    #[test]
    fn codex_plan_uses_the_active_subscription_not_past_or_scheduled_tiers() {
        for sku in ["chatgptprolite", "chatgptpro", "chatgptpromax", "future-plan"] {
            let mut value = json!({
                "plan_type": "pro",
                "entitlement": {
                    "has_active_subscription": true,
                    "subscription_plan": sku,
                    "scheduled_plan_change": { "subscription_plan": "chatgptpromax" }
                },
                "last_active_subscription": { "subscription_plan": "chatgptprolite" }
            });
            assert_eq!(codex_plan(&value).unwrap(), PlanDetails::Codex(Some(sku.into()), None));
            value["entitlement"]["has_active_subscription"] = false.into();
            assert_eq!(codex_plan(&value).unwrap(), PlanDetails::Codex(None, None));
        }
        for value in [
            json!({ "plan_type": "free" }),
            json!({ "plan_type": "pro", "entitlement": { "subscription_plan": "chatgptpro" } }),
            json!({ "plan_type": "pro", "entitlement": { "has_active_subscription": true, "subscription_plan": " " } }),
        ] {
            assert_eq!(codex_plan(&value).unwrap(), PlanDetails::Codex(None, None));
        }
        assert!(codex_plan(&json!({})).is_err());
        assert!(codex_plan(&json!({ "plan_type": " " })).is_err());
    }

    #[test]
    fn codex_subscription_details_survive_usage_and_failed_reads_but_clear_on_plan_changes() {
        let now = Utc::now();
        let mut q = Quota::default();
        let details = codex_plan(&json!({
            "plan_type": "pro",
            "entitlement": { "has_active_subscription": true, "subscription_plan": "chatgptpro" }
        }))
        .unwrap();
        q.plan_read(now, Some(details));
        let window = Window { name: "week".into(), used: 10.0, resets_at: None, model: None };
        q.set(vec![window.clone()], Some("pro".into()));
        q.set(vec![window.clone()], None);
        assert_eq!(q.subscription_plan.as_deref(), Some("chatgptpro"));
        assert!(!q.plan_due(now));
        q.plan_read(now, None);
        assert_eq!(q.subscription_plan.as_deref(), Some("chatgptpro"));
        assert_eq!(q.plan.as_deref(), Some("pro"));
        assert_eq!(serde_json::to_value(&q).unwrap()["subscription_plan"], "chatgptpro");
        // A downgrade observed through usage must stop displaying the paid tier at once.
        q.set(vec![], Some("plus".into()));
        assert_eq!(q.subscription_plan, None);
        assert!(q.plan_due(now));
        // A successful subscription read without an active entitlement also clears it.
        q.subscription_plan = Some("chatgptpro".into());
        q.plan_read(now, Some(codex_plan(&json!({ "plan_type": "free" })).unwrap()));
        assert_eq!(q.subscription_plan, None);
        assert_eq!(q.windows, vec![window], "plan reads do not change quota windows");
        assert!(serde_json::to_value(&q).unwrap().get("subscription_plan").is_none());
    }

    #[test]
    fn plan_reads_keep_the_renewal_until_a_good_read_or_a_plan_change() {
        let now = Utc::now();
        let soon = now + chrono::Duration::days(4);
        let mut q = Quota::default();
        let details = codex_plan(&json!({
            "plan_type": "pro",
            "entitlement": {
                "has_active_subscription": true, "subscription_plan": "chatgptpro",
                "renews_at": soon.to_rfc3339(), "billing_period": "monthly"
            }
        }))
        .unwrap();
        q.plan_read(now, Some(details));
        let shown = serde_json::to_value(&q).unwrap()["renewal"].clone();
        assert_eq!(DateTime::parse_from_rfc3339(shown["at"].as_str().unwrap()).unwrap(), soon);
        assert_eq!((shown["estimated"].clone(), shown["ends"].clone()), (json!(false), json!(false)));
        q.plan_read(now, None);
        assert!(q.renewal.is_some(), "a failed read keeps the date");
        q.set(vec![], Some("pro".into()));
        q.set(vec![], Some("plus".into()));
        assert_eq!(q.renewal, None, "a changed plan drops the date until the next read");
        q.plan_read(now, Some(codex_plan(&json!({ "plan_type": "pro" })).unwrap()));
        assert_eq!(q.renewal, None, "a good read without an active subscription clears it");
        assert!(serde_json::to_value(&q).unwrap().get("renewal").is_none());
    }

    #[test]
    fn partial_updates_keep_model_scopes_and_expired_limits_stop_applying() {
        let now = Utc::now();
        let week =
            Window { name: "week".into(), used: 40.0, resets_at: Some(now + chrono::Duration::days(3)), model: None };
        let mut st = crate::accounts::AccountState::default();
        authoritative(
            &mut st,
            vec![
                week.clone(),
                Window { model: Some("opus".into()), used: 100.0, ..week.clone() },
                Window {
                    name: "5h".into(),
                    used: 100.0,
                    resets_at: Some(now - chrono::Duration::seconds(1)),
                    model: None,
                },
            ],
            None,
        );
        st.quota_cooldowns.insert("claude-opus-5-5".into(), now + chrono::Duration::hours(1));
        authoritative(&mut st, vec![Window { used: 20.0, ..week }], None);
        assert_eq!(st.quota.windows.len(), 3);
        assert!(st.quota_cooldowns.contains_key("claude-opus-5-5"));
        assert_eq!(st.quota.remaining("claude-opus-5-5"), Some(0.0));
        assert_eq!(st.quota.remaining("claude-sonnet-5-5"), Some(80.0));
        assert_eq!(st.quota.five_hour_remaining("claude-sonnet-5-5"), Some(100.0));
        assert!(!st.quota.exhausted("claude-sonnet-5-5"));
    }

    #[test]
    fn remaining_requires_applicable_data_and_recognizes_elapsed_windows() {
        let mut q = Quota::default();
        assert_eq!(q.remaining("claude-sonnet-5-5"), None);
        q.set(vec![Window { name: "week opus".into(), used: 80.0, resets_at: None, model: Some("opus".into()) }], None);
        assert_eq!(q.remaining("claude-sonnet-5-5"), None);
        assert_eq!(q.remaining("CLAUDE-OPUS-5-5"), Some(20.0));
        q.windows[0].resets_at = Some(Utc::now() - chrono::Duration::seconds(1));
        assert_eq!(q.remaining("claude-opus-5-5"), Some(100.0));
        assert_eq!(q.five_hour_remaining("claude-opus-5-5"), None);
    }

    #[test]
    fn weekly_reset_ignores_other_windows_and_expired_dates() {
        let now = Utc::now();
        let weekly = now + chrono::Duration::days(3);
        let mut q = Quota::default();
        assert_eq!(q.weekly_reset("claude-opus-5-5"), None);
        q.set(
            vec![
                Window { name: "5h".into(), used: 5.0, resets_at: Some(now + chrono::Duration::hours(1)), model: None },
                Window {
                    name: "week opus".into(),
                    used: 5.0,
                    resets_at: Some(now + chrono::Duration::days(1)),
                    model: Some("opus".into()),
                },
                Window { name: "week".into(), used: 33.0, resets_at: Some(weekly), model: None },
            ],
            None,
        );
        assert_eq!(q.weekly_reset("claude-opus-5-5"), Some(weekly));
        q.windows[2].resets_at = Some(now - chrono::Duration::seconds(1));
        assert_eq!(q.weekly_reset("claude-opus-5-5"), None);
        q.windows[2].resets_at = None;
        assert_eq!(q.weekly_reset("claude-opus-5-5"), None);
    }

    #[test]
    fn usage_endpoints_parse() {
        let claude = json!({
            "five_hour": { "utilization": 81.0, "resets_at": "2099-10-02T12:09:59.520850+00:00" },
            "seven_day": { "utilization": 56.0, "resets_at": "2099-10-05T18:59:59+00:00" },
            "seven_day_opus": null,
        });
        let w = claude_windows(&claude);
        assert_eq!(w.len(), 2);
        assert_eq!((w[0].name.as_str(), w[0].used), ("5h", 81.0));
        assert_eq!(w[1].name, "week");

        let codex = json!({ "rate_limit": { "limit_reached": false,
            "primary_window": { "used_percent": 31, "limit_window_seconds": 604800, "reset_at": 4102444800i64 },
            "secondary_window": null } });
        let w = codex_windows(&codex);
        assert_eq!((w[0].name.as_str(), w[0].used), ("week", 31.0));
    }

    #[test]
    fn pressure_uses_the_tightest_live_window() {
        let future = Utc::now() + chrono::Duration::hours(1);
        let past = Utc::now() - chrono::Duration::hours(1);
        let mut q = Quota::default();
        assert_eq!(q.pressure("claude-opus-5-5"), None);
        q.set(
            vec![
                Window { name: "5h".into(), used: 81.0, resets_at: Some(future), model: None },
                Window { name: "week".into(), used: 56.0, resets_at: Some(future), model: None },
                Window { name: "old".into(), used: 99.0, resets_at: Some(past), model: None },
                Window { name: "week opus".into(), used: 100.0, resets_at: Some(future), model: Some("opus".into()) },
            ],
            None,
        );
        assert_eq!(q.pressure("claude-sonnet-5-5"), Some(81.0));
        assert_eq!(q.pressure("claude-opus-5-5"), Some(100.0));
        assert_eq!(q.exhausted_until("claude-opus-5-5"), Some(future));
        assert_eq!(q.exhausted_until("claude-sonnet-5-5"), None);
    }

    #[test]
    fn a_rate_limited_usage_endpoint_waits_for_its_retry_after_within_bounds() {
        let now = Utc::now();
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(retry_after_seconds(&headers, now), None);
        headers.insert("retry-after", "318".parse().unwrap());
        assert_eq!(retry_after_seconds(&headers, now), Some(318));
        let date = (now + chrono::Duration::seconds(600)).to_rfc2822();
        headers.insert("retry-after", date.parse().unwrap());
        assert!(retry_after_seconds(&headers, now).is_some_and(|s| (599..=600).contains(&s)));

        let mut q = Quota { refreshed_at: Some(now - chrono::Duration::hours(1)), ..Default::default() };
        assert!(q.needs_refresh(now, []));
        let until = q.usage_limited(now, Some(318));
        assert_eq!(until, now + chrono::Duration::seconds(318));
        assert_eq!(q.usage_wait(now), Some(until));
        assert!(!q.needs_refresh(now, []), "no poll while the provider asked to wait");
        // A shorter answer does not cut a longer wait short; a missing one waits a minute.
        assert_eq!(q.usage_limited(now, None), until);
        assert_eq!(Quota::default().usage_limited(now, None), now + chrono::Duration::seconds(USAGE_WAIT_MIN));
        assert_eq!(Quota::default().usage_limited(now, Some(86_400)), now + chrono::Duration::seconds(USAGE_WAIT_MAX));
        let later = until + chrono::Duration::seconds(1);
        assert_eq!(q.usage_wait(later), None);
        assert!(q.needs_refresh(later, []));
        assert_eq!(serde_json::to_value(&q).unwrap()["usage_wait_until"], serde_json::json!(until));
        assert!(serde_json::to_value(Quota::default()).unwrap().get("usage_wait_until").is_none());
    }

    #[test]
    fn codex_rate_limit_event_for_metered_model_does_not_overwrite_account_windows() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "a".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = &pool.all()[0];
        let epoch = acct.quota_epoch();

        // Seed account-wide 5h and weekly windows.
        observe_codex_event(
            acct,
            &json!({
                "type": "codex.rate_limits",
                "limit_name": "CODEX",
                "rate_limits": {
                    "primary": { "window_minutes": 300, "used_percent": 10.0, "reset_at": 4102444800i64 },
                    "secondary": { "window_minutes": 10080, "used_percent": 20.0, "reset_at": 4102444800i64 }
                }
            }),
            epoch,
        );

        // A metered model event at 100% must leave account windows untouched and only mark that model.
        observe_codex_event(
            acct,
            &json!({
                "type": "codex.rate_limits",
                "metered_limit_name": "gpt-5.3-codex-spark",
                "rate_limits": {
                    "primary": { "window_minutes": 300, "used_percent": 100.0, "reset_at": 4102444800i64 }
                }
            }),
            epoch,
        );

        // Real metered feature names (including uppercase/hyphenated forms) normalize to feature scope
        // without touching account windows or blocking chat models.
        observe_codex_event(
            acct,
            &json!({
                "type": "codex.rate_limits",
                "metered_limit_name": "CODEX-BENGALFOX",
                "limit_name": "GPT-5.3-Codex-Spark",
                "rate_limits": {
                    "primary": { "window_minutes": 300, "used_percent": 100.0, "reset_at": 4102444800i64 }
                }
            }),
            epoch,
        );

        // Untimed WS account windows (missing or 0 window_minutes) must not create sticky account limits.
        for bad in [json!({ "used_percent": 100.0 }), json!({ "window_minutes": 0, "used_percent": 100.0 })] {
            observe_codex_event(
                acct,
                &json!({
                    "type": "codex.rate_limits",
                    "rate_limits": { "primary": bad }
                }),
                epoch,
            );
        }

        let st = acct.state.lock();
        assert_eq!(st.quota.five_hour_remaining("gpt-6-astra"), Some(90.0));
        assert_eq!(st.quota.weekly_remaining("gpt-6-astra"), Some(80.0));
        assert!(!st.quota.exhausted("gpt-6-astra"));
        assert!(st.quota.exhausted("gpt-5.3-codex-spark"));
        assert!(
            !st.quota.limits.iter().any(|l| l.id == "codex:primary_window" || l.id == "codex:secondary_window"),
            "untimed WS account windows must not create sticky account limits"
        );
        let bengalfox = st
            .quota
            .limits
            .iter()
            .find(|l| l.id == "additional:codex_bengalfox:primary_window")
            .expect("normalized feature limit");
        assert_eq!(bengalfox.scope, Scope::Feature("codex_bengalfox".into()));
        assert_eq!(bengalfox.used_percent, Some(100.0));
        drop(st);

        // Canonical IDs inside `rate_limits` take precedence over an outer display `limit_name`.
        observe_codex_event(
            acct,
            &json!({
                "type": "codex.rate_limits",
                "limit_name": "Codex",
                "rate_limits": {
                    "metered_limit_name": "CODEX-BENGALFOX",
                    "primary": { "window_minutes": 300, "used_percent": 55.0, "reset_at": 4102444800i64 }
                }
            }),
            epoch,
        );
        {
            let st = acct.state.lock();
            assert_eq!(st.quota.five_hour_remaining("gpt-6-astra"), Some(90.0));
            assert_eq!(
                st.quota
                    .limits
                    .iter()
                    .find(|l| l.id == "additional:codex_bengalfox:primary_window")
                    .unwrap()
                    .used_percent,
                Some(55.0)
            );
        }
        observe_codex_event(
            acct,
            &json!({
                "type": "codex.rate_limits",
                "limit_name": "ChatGPT Plus",
                "rate_limits": {
                    "limit_id": "codex",
                    "primary": { "window_minutes": 300, "used_percent": 15.0, "reset_at": 4102444800i64 }
                }
            }),
            epoch,
        );
        {
            let st = acct.state.lock();
            assert_eq!(st.quota.five_hour_remaining("gpt-6-astra"), Some(85.0));
            assert!(!st.quota.limits.iter().any(|l| l.id.starts_with("additional:codex:")));
        }

        // `allowed: false` alongside an untimed primary window must still exhaust `codex:gate`
        // with the window's reset time, without creating a sticky `codex:primary_window` limit,
        // and a subsequent `/wham/usage` with `allowed: true` clears it.
        observe_codex_event(
            acct,
            &json!({
                "type": "codex.rate_limits",
                "rate_limits": {
                    "allowed": false,
                    "primary": { "reset_at": 4102444800i64 }
                }
            }),
            epoch,
        );
        {
            let st = acct.state.lock();
            assert!(st.quota.exhausted("gpt-6-astra"));
            assert!(!st.quota.limits.iter().any(|l| l.id == "codex:primary_window"));
            let gate = st.quota.limits.iter().find(|l| l.id == "codex:gate").expect("codex gate");
            assert_eq!(gate.used_percent, Some(100.0));
            assert!(gate.resets_at.is_some());
        }
        {
            let mut st = acct.state.lock();
            usage(
                &mut st,
                Provider::Codex,
                &json!({
                    "rate_limit": {
                        "allowed": true,
                        "limit_reached": false,
                        "primary_window": { "limit_window_seconds": 18000, "used_percent": 15, "reset_at": 4102444800i64 }
                    }
                }),
            );
            assert!(!st.quota.exhausted("gpt-6-astra"));
        }
    }

    #[test]
    fn codex_rate_limit_event_merges_additional_limits_without_duplicates_or_refresh_drift() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "a".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = &pool.all()[0];
        let epoch = acct.quota_epoch();

        let wham = json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": { "limit_window_seconds": 18000, "used_percent": 15, "reset_at": 4102444800i64 },
                "secondary_window": { "limit_window_seconds": 604800, "used_percent": 25, "reset_at": 4102444800i64 }
            },
            "code_review_rate_limit": {
                "primary_window": { "limit_window_seconds": 604800, "used_percent": 10, "reset_at": 4102444800i64 }
            },
            "additional_rate_limits": [{
                "limit_name": "GPT-5.3-Codex-Spark",
                "metered_feature": "codex_bengalfox",
                "rate_limit": {
                    "primary_window": { "limit_window_seconds": 18000, "used_percent": 30, "reset_at": 4102444800i64 }
                }
            }],
            "spend_control": {
                "individual_limit": { "used": 12.0, "limit": 100.0 }
            },
            "credits": { "has_credits": true, "unlimited": false, "balance": "4.5" }
        });
        let refreshed = {
            let mut st = acct.state.lock();
            usage(&mut st, Provider::Codex, &wham);
            st.quota.refreshed_at.unwrap()
        };

        // Interleave a WS event carrying resets_in_seconds, updated code_review, additional map
        // (with no repeated inner metered_feature), and zero credits.
        observe_codex_event(
            acct,
            &json!({
                "type": "codex.rate_limits",
                "plan_type": "plus",
                "rate_limits": {
                    "primary": { "window_minutes": 300, "used_percent": 40, "resets_in_seconds": 1200 }
                },
                "code_review_rate_limits": {
                    "primary": { "window_minutes": 10080, "used_percent": 60, "resets_in_seconds": 3600 }
                },
                "additional_rate_limits": {
                    "codex_bengalfox": {
                        "limit_name": "GPT-5.3-Codex-Spark",
                        "rate_limits": {
                            "primary": { "window_minutes": 300, "used_percent": 75, "resets_in_seconds": 900 }
                        }
                    }
                },
                "credits": { "has_credits": false, "unlimited": false, "balance": "0" }
            }),
            epoch,
        );

        {
            let st = acct.state.lock();
            assert_eq!(st.quota.refreshed_at, Some(refreshed), "WS events must not advance refreshed_at");
            assert_eq!(st.quota.five_hour_remaining("gpt-6-astra"), Some(60.0));
            assert!(
                st.quota.windows.iter().find(|w| w.name == "5h").and_then(|w| w.resets_at).is_some(),
                "resets_in_seconds should populate resets_at"
            );
            assert!(
                st.quota.limits.iter().any(|l| l.id == "individual_spending"),
                "partial WS update must keep limits learned from /wham/usage"
            );
            assert_eq!(st.quota.limits.iter().filter(|l| l.id == "code_review:primary_window").count(), 1);
            assert_eq!(
                st.quota.limits.iter().find(|l| l.id == "code_review:primary_window").unwrap().used_percent,
                Some(60.0)
            );
            assert_eq!(
                st.quota.limits.iter().filter(|l| l.id == "additional:codex_bengalfox:primary_window").count(),
                1
            );
            assert_eq!(
                st.quota
                    .limits
                    .iter()
                    .find(|l| l.id == "additional:codex_bengalfox:primary_window")
                    .unwrap()
                    .used_percent,
                Some(75.0)
            );
            assert_eq!(st.quota.limits.iter().filter(|l| l.id == "credits").count(), 1);
            assert_eq!(st.quota.limits.iter().find(|l| l.id == "credits").unwrap().remaining, Some(0.0));
            assert!(!st.quota.exhausted("gpt-6-astra"), "zero credits must never block chat routing");
        }

        // A follow-up /wham/usage refresh still produces zero duplicate limit rows.
        let mut st = acct.state.lock();
        usage(&mut st, Provider::Codex, &wham);
        assert_eq!(st.quota.limits.iter().filter(|l| l.id == "code_review:primary_window").count(), 1);
        assert_eq!(st.quota.limits.iter().filter(|l| l.id == "additional:codex_bengalfox:primary_window").count(), 1);
        assert_eq!(st.quota.limits.iter().filter(|l| l.id == "credits").count(), 1);
    }

    #[test]
    fn idle_polling_waits_at_least_thirty_minutes_and_spreads_accounts_across_the_window() {
        let refreshed = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let secs = chrono::Duration::seconds;
        let q = Quota { refreshed_at: Some(refreshed), ..Default::default() };
        let mut minute_buckets = std::collections::HashSet::new();
        for i in 0..20 {
            let id = format!("acct-{i}");
            let interval = poll_interval_secs(&id, refreshed);
            assert!(
                (POLL_MIN..=POLL_MAX).contains(&interval),
                "{id}: interval {interval}s must stay within 30–60 minutes"
            );
            minute_buckets.insert(interval / 60);
            for provider in [Provider::Claude, Provider::Codex, Provider::Antigravity] {
                assert!(
                    !q.needs_background_refresh(provider, &id, refreshed + secs(300), []),
                    "idle accounts must not poll at 5 minutes"
                );
                assert!(!q.needs_background_refresh(provider, &id, refreshed + secs(POLL_MIN - 1), []));
                assert!(!q.needs_background_refresh(provider, &id, refreshed + secs(interval - 1), []));
                assert!(q.needs_background_refresh(provider, &id, refreshed + secs(interval), []));
                assert!(q.needs_background_refresh(provider, &id, refreshed + secs(POLL_MAX), []));
            }
        }
        assert!(
            minute_buckets.len() >= 5,
            "pool accounts refreshed together must spread across ticks, got {minute_buckets:?}"
        );
        // The same account varies its interval across consecutive cycles.
        let mut t = refreshed;
        let mut cycle_intervals = std::collections::HashSet::new();
        for _ in 0..6 {
            let interval = poll_interval_secs("acct-0", t);
            assert!((POLL_MIN..=POLL_MAX).contains(&interval));
            cycle_intervals.insert(interval);
            t += secs(interval);
        }
        assert!(cycle_intervals.len() > 1, "consecutive cycles should not stay metronomic");
    }

    #[test]
    fn post_reset_window_expiry_triggers_prompt_repoll_before_slow_cadence() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let secs = chrono::Duration::seconds;
        let renews = now + secs(120);

        // Claude/Codex window reset prompts an immediate re-poll well before 30 minutes.
        let mut q = Quota { refreshed_at: Some(now), ..Default::default() };
        q.set(vec![Window { name: "5h".into(), used: 100.0, resets_at: Some(renews), model: None }], None);
        assert!(!q.needs_background_refresh(Provider::Claude, "claude-1", renews - secs(1), []));
        assert!(q.needs_background_refresh(Provider::Claude, "claude-1", renews, []));
        q.refreshed_at = Some(renews + secs(1));
        assert!(!q.needs_background_refresh(Provider::Claude, "claude-1", renews + secs(600), []));

        // Antigravity limit reset prompts an immediate re-poll too.
        let mut ag = Quota {
            refreshed_at: Some(now),
            limits: vec![Limit {
                id: "antigravity:Gemini Models:gemini-5h".into(),
                name: "Gemini Models · 5h".into(),
                scope: Scope::ModelFamilies(vec!["gemini-".into()]),
                used_percent: Some(100.0),
                used: None,
                limit: None,
                remaining: None,
                unit: None,
                unlimited: None,
                enabled: None,
                resets_at: Some(renews),
            }],
            ..Default::default()
        };
        assert!(!ag.needs_background_refresh(Provider::Antigravity, "ag-1", renews - secs(1), []));
        assert!(ag.needs_background_refresh(Provider::Antigravity, "ag-1", renews, []));
        ag.refreshed_at = Some(renews + secs(1));
        assert!(!ag.needs_background_refresh(Provider::Antigravity, "ag-1", renews + secs(600), []));
    }

    #[tokio::test]
    async fn meta_background_polling_skips_idle_reminting_but_runs_initial_post_exhaustion_and_explicit_refresh() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let secs = chrono::Duration::seconds;

        // 1. Fresh account without any reading runs its initial startup check once.
        let mut q = Quota::default();
        assert!(q.needs_background_refresh(Provider::Meta, "meta-1", now, []));
        // Even if the startup mint returned no `subs_usage`, idle polling stops after that check.
        q.checked(now, false);
        assert!(!q.needs_background_refresh(Provider::Meta, "meta-1", now + secs(300), []));
        assert!(!q.needs_background_refresh(Provider::Meta, "meta-1", now + secs(4 * 3600), []));

        // 2. Idle account with a non-exhausted reading never re-mints, even past its window reset.
        let non_exhausted_reset = now + secs(5 * 3600);
        let mut idle = Quota { refreshed_at: Some(now), updated_at: Some(now), ..Default::default() };
        idle.windows.push(Window { name: "5h".into(), used: 20.0, resets_at: Some(non_exhausted_reset), model: None });
        assert!(!idle.needs_background_refresh(Provider::Meta, "meta-1", now + secs(300), []));
        assert!(!idle.needs_background_refresh(Provider::Meta, "meta-1", now + secs(3600), []));
        assert!(!idle.needs_background_refresh(Provider::Meta, "meta-1", non_exhausted_reset + secs(60), []));

        // 3. Previously-exhausted window reset triggers a single prompt refresh.
        let exhausted_reset = now + secs(600);
        let mut exhausted = Quota { updated_at: Some(now), ..Default::default() };
        exhausted.windows.push(Window {
            name: "5h".into(),
            used: 100.0,
            resets_at: Some(exhausted_reset),
            model: None,
        });
        assert!(!exhausted.needs_background_refresh(Provider::Meta, "meta-1", exhausted_reset - secs(1), []));
        assert!(exhausted.needs_background_refresh(Provider::Meta, "meta-1", exhausted_reset, []));
        exhausted.checked(exhausted_reset + secs(1), false);
        assert!(
            !exhausted.needs_background_refresh(Provider::Meta, "meta-1", exhausted_reset + secs(60), []),
            "must not spin-loop re-minting if the mint omitted subs_usage"
        );

        // 4. Quota pause ending also triggers a single check.
        let pause_end = now + secs(900);
        assert!(!q.needs_background_refresh(Provider::Meta, "meta-1", pause_end - secs(1), [pause_end]));
        assert!(q.needs_background_refresh(Provider::Meta, "meta-1", pause_end, [pause_end]));
        q.checked(pause_end + secs(1), false);
        assert!(!q.needs_background_refresh(Provider::Meta, "meta-1", pause_end + secs(60), [pause_end]));

        // 5. End-to-end `poll_account` vs explicit `poll`: idle background polling skips
        //    `meta_mint_refresh`, while explicit `poll` still invokes it and missing initial
        //    readings still run once on startup.
        let dir = std::env::temp_dir().join(format!("fusebox-meta-poll-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("meta-a.json"),
            json!({
                "type": "meta",
                "auth_kind": "oauth",
                "api_key": "test-only",
                "base_url": "https://api.meta.ai/v1",
                "dca_token": "test-dca",
                "email": "a@example.invalid"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("meta-nodca.json"),
            json!({
                "type": "meta",
                "auth_kind": "oauth",
                "api_key": "test-only",
                "base_url": "https://api.meta.ai/v1",
                "email": "b@example.invalid"
            })
            .to_string(),
        )
        .unwrap();
        let app = App::new(
            crate::config::Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() },
            dir.join("config.yaml"),
        );
        let _ = std::fs::remove_dir_all(&dir);

        let with_dca = app.pool.all().into_iter().find(|a| a.id == "file:meta-a.json").unwrap();
        observe_meta_frame(
            &with_dca,
            &json!({"type": "response.subscription_usage", "subscription": {
                "weekly": { "resets_at": 4102444800i64, "used_percent": 10 },
                "window": { "resets_at": 4102444800i64, "used_percent": 5, "window_duration_mins": 300 },
            }}),
        );
        assert!(!poll_account(&app, with_dca.clone()).await, "idle Meta account skips background polling");
        assert!(with_dca.state.lock().quota.checked_at.is_none(), "background poller never called poll_meta");

        // Explicit `poll` (manual refresh / post-sign-in) still enters `meta_mint_refresh`.
        with_dca.state.lock().credential_identity = "stale-for-test".into();
        let err = poll(&app, &with_dca).await.unwrap_err();
        assert!(
            err.to_string().contains("account identity changed"),
            "explicit poll must invoke meta_mint_refresh, got: {err:#}"
        );

        // Missing initial reading runs once on startup, then stays quiet on subsequent rounds.
        let startup = app.pool.all().into_iter().find(|a| a.id == "file:meta-nodca.json").unwrap();
        assert!(poll_account(&app, startup.clone()).await, "initial missing reading runs once on startup");
        let first_check = startup.state.lock().quota.checked_at.expect("startup check recorded");
        assert!(!poll_account(&app, startup.clone()).await, "subsequent idle rounds do not re-poll");
        assert_eq!(startup.state.lock().quota.checked_at, Some(first_check));
    }

    #[tokio::test]
    async fn antigravity_quota_checks_back_off_on_http_429() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server_hits = hits.clone();
        let router = axum::Router::new().fallback(axum::routing::post(move |uri: axum::http::Uri| {
            let server_hits = server_hits.clone();
            async move {
                assert_eq!(uri.path(), "/v1internal:retrieveUserQuotaSummary");
                server_hits.fetch_add(1, Ordering::SeqCst);
                (axum::http::StatusCode::TOO_MANY_REQUESTS, [("retry-after", "240")], axum::Json(json!({})))
            }
        }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let dir = std::env::temp_dir().join(format!("fusebox-ag-429-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("antigravity-a.json"),
            json!({
                "type": "antigravity",
                "access_token": "tok",
                "email": "a@example.invalid",
                "project_id": "proj-1"
            })
            .to_string(),
        )
        .unwrap();
        let app = App::new(
            crate::config::Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() },
            dir.join("config.yaml"),
        );
        let _ = std::fs::remove_dir_all(&dir);
        let acct = app.pool.all()[0].clone();
        let http = app.http.control_for_account(&acct);

        let before = Utc::now();
        let err = fetch_antigravity_quota(&http, &acct, &base, "tok", "proj-1").await.unwrap_err();
        assert!(err.downcast_ref::<UsageWait>().is_none(), "first 429 is the HTTP error: {err:#}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let until = acct.state.lock().quota.usage_wait(Utc::now()).expect("429 starts shared usage wait");
        assert!(
            until >= before + chrono::Duration::seconds(240) && until <= Utc::now() + chrono::Duration::seconds(240)
        );
        assert!(
            !acct.state.lock().quota.needs_background_refresh(Provider::Antigravity, &acct.id, Utc::now(), []),
            "background poller respects Antigravity 429 wait"
        );

        // Subsequent checks (helper and public `poll`) hit the shared gate without calling upstream.
        let err = fetch_antigravity_quota(&http, &acct, &base, "tok", "proj-1").await.unwrap_err();
        assert!(err.downcast_ref::<UsageWait>().is_some(), "{err:#}");
        let err = poll(&app, &acct).await.unwrap_err();
        assert!(err.downcast_ref::<UsageWait>().is_some(), "{err:#}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        server.abort();
    }
}
