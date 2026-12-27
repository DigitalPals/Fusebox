//! Limits on named clients: which models and programs may use a key, how many requests
//! a minute, how many tokens a day, how much estimated spend a month, and until when.
//!
//! Request rates are counted here. Tokens and spend come from the usage database every
//! 30 seconds, plus what finished since, so a burst can't run far past a limit.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use chrono::{DateTime, Datelike, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc};
use parking_lot::Mutex;
use serde::Serialize;

use crate::accounts::wildcard;
use crate::config::NamedClient;
use crate::state::App;
use crate::usage::{store::Store, types::Observation};

const REFRESH_EVERY: Duration = Duration::from_secs(30);
const MAX_AGE: Duration = Duration::from_secs(90);
const NANOS_PER_USD: u128 = 1_000_000_000;

/// Whole UTC hours come from transactionally maintained raw-observation totals,
/// plus 15-minute buckets preserved across retention deletes. At fractional-hour
/// local midnights, scan only the two short boundary fragments of live records.
/// The day fragment excludes the month fragment so a month's first day counts once.
/// Naming the raw time index also avoids the historical source-index planner trap.
const RECONCILE_TOTALS: &str = "WITH bounds AS (
    SELECT (?1+3599999)/3600000*3600000 AS day_ceil,
           (?2+3599999)/3600000*3600000 AS month_ceil,
           (?1+899999)/900000 AS day_bucket,
           (?2+899999)/900000 AS month_bucket
  ), fragments AS (
    SELECT client_id,
       CASE WHEN bucket_ms >= day_ceil THEN tokens ELSE 0 END AS tokens_today,
       cost_nanos,
       CASE WHEN bucket_ms >= day_ceil THEN unknown_tokens ELSE 0 END AS unknown_tokens,
       unpriced,
       0 AS unpriced_summarized
    FROM usage_client_totals,bounds WHERE bucket_ms >= month_ceil
    UNION ALL
    SELECT client_id,
       CASE WHEN bucket >= day_bucket THEN tokens ELSE 0 END AS tokens_today,
       cost_nanos,
       CASE WHEN bucket >= day_bucket THEN unknown_tokens ELSE 0 END AS unknown_tokens,
       unpriced,
       unpriced AS unpriced_summarized
    FROM usage_history_client_totals,bounds WHERE bucket >= month_bucket
    UNION ALL
    SELECT client_id,
       CASE WHEN event_at_ms >= ?1 THEN COALESCE(input,0)+COALESCE(cache_write,0)+COALESCE(output,0) ELSE 0 END,
       COALESCE(cost_nanos,0),
       CASE WHEN event_at_ms >= ?1 AND (input IS NULL OR cache_write IS NULL OR output IS NULL)
           AND (COALESCE(input,0)+COALESCE(cache_read,0)+COALESCE(cache_write,0)+COALESCE(output,0)>0 OR json_extract(usage_document(payload),'$.status') < 400) THEN 1 ELSE 0 END,
       CASE WHEN cost_nanos IS NULL AND (COALESCE(input,0)+COALESCE(cache_read,0)+COALESCE(cache_write,0)+COALESCE(output,0)>0 OR json_extract(usage_document(payload),'$.status') < 400) THEN 1 ELSE 0 END,
       0
    FROM usage_observations INDEXED BY usage_event_time
    WHERE source='proxy' AND client_id IS NOT NULL AND event_at_ms >= ?2 AND event_at_ms < (SELECT month_ceil FROM bounds)
    UNION ALL
    SELECT client_id,COALESCE(input,0)+COALESCE(cache_write,0)+COALESCE(output,0),0,
       CASE WHEN (input IS NULL OR cache_write IS NULL OR output IS NULL)
           AND (COALESCE(input,0)+COALESCE(cache_read,0)+COALESCE(cache_write,0)+COALESCE(output,0)>0 OR json_extract(usage_document(payload),'$.status') < 400) THEN 1 ELSE 0 END,
       0,
       0
    FROM usage_observations INDEXED BY usage_event_time
    WHERE source='proxy' AND client_id IS NOT NULL
       AND event_at_ms >= MAX(?1,(SELECT month_ceil FROM bounds)) AND event_at_ms < (SELECT day_ceil FROM bounds)
  ) SELECT client_id,SUM(tokens_today),SUM(cost_nanos),SUM(unknown_tokens),SUM(unpriced),SUM(unpriced_summarized) FROM fragments GROUP BY client_id";

#[cfg(test)]
const RAW_RECONCILE_TOTALS: &str = "SELECT client_id,
       SUM(CASE WHEN event_at_ms >= ?1 THEN COALESCE(input,0)+COALESCE(cache_write,0)+COALESCE(output,0) ELSE 0 END),
       SUM(COALESCE(cost_nanos,0)),
       SUM(CASE WHEN event_at_ms >= ?1 AND (input IS NULL OR cache_write IS NULL OR output IS NULL)
           AND (COALESCE(input,0)+COALESCE(cache_read,0)+COALESCE(cache_write,0)+COALESCE(output,0)>0 OR json_extract(usage_document(payload),'$.status') < 400) THEN 1 ELSE 0 END),
       SUM(CASE WHEN cost_nanos IS NULL AND (COALESCE(input,0)+COALESCE(cache_read,0)+COALESCE(cache_write,0)+COALESCE(output,0)>0 OR json_extract(usage_document(payload),'$.status') < 400) THEN 1 ELSE 0 END)
     FROM usage_observations INDEXED BY usage_event_time
     WHERE source = 'proxy' AND client_id IS NOT NULL AND event_at_ms >= ?2
     GROUP BY client_id";

#[derive(Clone, Default)]
pub struct Clients {
    /// Requests in the current minute (UTC minute number, count).
    rate: Arc<Mutex<HashMap<String, (i64, u32)>>>,
    spend: Arc<Mutex<Spends>>,
    /// When each client key was last used since Fusebox started, by its usage id: a
    /// named client's id or a shared key's hash. Only accepted keys get here.
    seen: Arc<Mutex<HashMap<String, DateTime<Utc>>>>,
    store: Option<Store>,
}

#[derive(Default)]
struct Spends {
    /// The day and month the totals are for; a new one starts from zero.
    day: Option<NaiveDate>,
    by_client: HashMap<String, Totals>,
    /// Completions not yet acknowledged by a database snapshot.
    pending: HashMap<String, Pending>,
    refreshed: Option<Instant>,
    available: bool,
    /// True once usage tracking is known to be disabled (`usage.enabled: false`).
    disabled: bool,
    /// True when opening the usage database or refreshing totals failed.
    failed: bool,
    /// True when earlier records from the current month were purged by a version
    /// without `usage_history_client_totals`. Monthly USD budgets fail closed until
    /// next month, while daily token limits remain unaffected.
    monthly_history_incomplete: bool,
}

#[derive(Default, Clone, Copy)]
struct Totals {
    tokens_today: u64,
    cost_nanos: u64,
    unknown_tokens: u64,
    unpriced: u64,
    unpriced_summarized: u64,
}

impl Totals {
    fn add(&mut self, other: Self) {
        self.tokens_today = self.tokens_today.saturating_add(other.tokens_today);
        self.cost_nanos = self.cost_nanos.saturating_add(other.cost_nanos);
        self.unknown_tokens = self.unknown_tokens.saturating_add(other.unknown_tokens);
        self.unpriced = self.unpriced.saturating_add(other.unpriced);
        self.unpriced_summarized = self.unpriced_summarized.saturating_add(other.unpriced_summarized);
    }

    fn spend(self) -> Spend {
        Spend { tokens_today: self.tokens_today, usd_month: self.cost_nanos as f64 / 1e9 }
    }

    fn usage(self, accounting: AccountingState, monthly_history_incomplete: bool) -> ClientUsage {
        ClientUsage {
            tokens_today: self.tokens_today,
            usd_month: self.cost_nanos as f64 / 1e9,
            unpriced_month: self.unpriced,
            unpriced_summarized_month: self.unpriced_summarized,
            unknown_tokens_today: self.unknown_tokens,
            monthly_history_incomplete,
            accounting,
        }
    }
}

struct Pending {
    origin: String,
    client: String,
    event_at_ms: i64,
    totals: Totals,
}

impl Spends {
    /// A period change requires a fresh database snapshot before budget admission.
    fn roll(&mut self) {
        self.roll_at(Local::now().date_naive());
    }

    fn roll_at(&mut self, today: NaiveDate) {
        match self.day {
            Some(day) if day == today => {}
            Some(day) => {
                let new_month = (day.year(), day.month()) != (today.year(), today.month());
                for v in self.by_client.values_mut() {
                    v.tokens_today = 0;
                    v.unknown_tokens = 0;
                    if new_month {
                        v.cost_nanos = 0;
                        v.unpriced = 0;
                        v.unpriced_summarized = 0;
                    }
                }
                if new_month {
                    self.monthly_history_incomplete = false;
                }
                self.day = Some(today);
                self.available = false;
            }
            None => self.day = Some(today),
        }
    }
}

/// Availability of the usage database totals backing client budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountingState {
    Ready,
    Refreshing,
    Stale,
    Disabled,
    Unavailable,
}

/// What a client used today (tokens) and this month (estimated USD), server time.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize)]
pub struct Spend {
    pub tokens_today: u64,
    pub usd_month: f64,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Client budget totals plus incomplete-attempt counts and accounting freshness,
/// shared by `/api/clients/usage` and budget admission.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ClientUsage {
    pub tokens_today: u64,
    pub usd_month: f64,
    pub unpriced_month: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub unpriced_summarized_month: u64,
    pub unknown_tokens_today: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub monthly_history_incomplete: bool,
    pub accounting: AccountingState,
}

/// Monthly USD usage response matching Codex's `GET /v1/usage/me` contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MonthlyUsageResponse {
    pub reached: bool,
    pub usage_periods: [MonthlyUsagePeriod; 1],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MonthlyUsagePeriod {
    pub period: &'static str,
    pub period_start: i64,
    pub period_end: i64,
    pub current_usage_amount: UsdAmount,
    pub effective_usage_limit: UsdAmount,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsdAmount {
    pub amount: String,
    pub unit: &'static str,
}

#[derive(Debug, PartialEq)]
pub enum MonthlyUsageError {
    Accounting(Denied),
    UnrepresentableLimit,
}

/// Why a request was refused, as the client should hear it.
#[derive(Debug, PartialEq)]
pub struct Denied {
    pub status: u16,
    pub message: String,
    pub retry_after: Option<u64>,
}

fn denied(status: u16, message: String) -> Denied {
    Denied { status, message, retry_after: None }
}

/// Distinct actionable 503 errors for unavailable/refreshing/stale/disabled accounting.
/// `Retry-After` is attached only for temporary refresh or staleness.
fn accounting_denied(state: AccountingState) -> Denied {
    match state {
        AccountingState::Disabled => Denied {
            status: 503,
            message: "usage tracking is disabled (usage.enabled is false); this key's budget cannot be checked; enable usage tracking and restart Fusebox".into(),
            retry_after: None,
        },
        AccountingState::Unavailable => Denied {
            status: 503,
            message: "usage accounting is unavailable; check the usage database and logs".into(),
            retry_after: None,
        },
        AccountingState::Refreshing => Denied {
            status: 503,
            message: "usage totals are refreshing; try again shortly".into(),
            retry_after: Some(REFRESH_EVERY.as_secs()),
        },
        AccountingState::Stale => Denied {
            status: 503,
            message: "usage totals are stale; waiting for the next usage database refresh".into(),
            retry_after: Some(REFRESH_EVERY.as_secs()),
        },
        AccountingState::Ready => unreachable!("ready accounting is not denied"),
    }
}

fn monthly_history_incomplete_denied() -> Denied {
    Denied {
        status: 503,
        message: "monthly budget is unavailable: records from earlier this month were summarized by an older version; this budget resumes next month".into(),
        retry_after: None,
    }
}

/// Distinct actionable 503 errors for incomplete token or pricing records.
/// Waiting will not repair missing prices or missing token counts, so no `Retry-After`.
fn incomplete_budget_denied(unknown_tokens: u64, unpriced: u64, unpriced_summarized: u64) -> Denied {
    let reprice_hint = if unpriced_summarized > 0 {
        "older unpriced records were already summarized and cannot be repriced; this budget resets next month"
    } else {
        "add a model price and reprice usage"
    };
    let message = match (unknown_tokens > 0, unpriced > 0) {
        (false, true) => {
            let req = if unpriced == 1 { "1 unpriced request".into() } else { format!("{unpriced} unpriced requests") };
            format!("monthly budget is blocked: {req} this month; {reprice_hint}")
        }
        (true, false) => {
            if unknown_tokens == 1 {
                "daily token budget is blocked: 1 request today has incomplete token counts".into()
            } else {
                format!("daily token budget is blocked: {unknown_tokens} requests today have incomplete token counts")
            }
        }
        (true, true) => {
            let tok = if unknown_tokens == 1 {
                "1 request today has incomplete token counts".into()
            } else {
                format!("{unknown_tokens} requests today have incomplete token counts")
            };
            let price =
                if unpriced == 1 { "1 unpriced request".into() } else { format!("{unpriced} unpriced requests") };
            format!("budgets are blocked: {tok} and {price} this month; {reprice_hint}")
        }
        (false, false) => unreachable!("complete budget is not denied"),
    };
    Denied { status: 503, message, retry_after: None }
}

/// Single shared monthly USD cap decision used by both admission and `/v1/usage/me`.
pub(crate) fn monthly_budget_reached(cost_nanos: u64, limit: f64) -> bool {
    cost_nanos as f64 / 1e9 >= limit
}

/// Formats integer USD nano-dollars as a decimal string with 2 to 9 fractional
/// digits and whole dollars bounded to `u64`, matching Codex's `parse_usd_nanos`.
pub fn format_usd_nanos(nanos: u128) -> Option<String> {
    let whole = u64::try_from(nanos / NANOS_PER_USD).ok()?;
    let frac = (nanos % NANOS_PER_USD) as u32;
    let padded = format!("{frac:09}");
    let trimmed = padded.trim_end_matches('0');
    let fraction = if trimmed.len() < 2 { &padded[..2] } else { trimmed };
    Some(format!("{whole}.{fraction}"))
}

/// Converts a positive finite `usd-per-month` limit into exact integer nano-dollars
/// representable in Codex's 2..=9 decimal USD format (`whole <= u64::MAX`, nonzero,
/// with no sub-nano precision loss or overflow).
pub fn usd_limit_to_nanos(limit: f64) -> Option<u128> {
    if !limit.is_finite() || limit <= 0.0 {
        return None;
    }
    let text = limit.to_string();
    let (whole_str, frac_str) = match text.split_once('.') {
        Some((w, f)) => (w, f),
        None => (text.as_str(), ""),
    };
    if whole_str.is_empty()
        || !whole_str.bytes().all(|b| b.is_ascii_digit())
        || frac_str.len() > 9
        || !frac_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole = whole_str.parse::<u64>().ok()?;
    let frac_nanos = if frac_str.is_empty() {
        0_u128
    } else {
        frac_str.parse::<u128>().ok()? * 10_u128.pow(9 - frac_str.len() as u32)
    };
    let nanos = u128::from(whole) * NANOS_PER_USD + frac_nanos;
    (nanos > 0).then_some(nanos)
}

/// First instant of `date` in a local time zone, as UTC milliseconds.
/// Picks the earliest instant on a fall-back midnight fold, and the first valid
/// local instant on `date` when clocks spring forward over 00:00.
fn day_start_ms_with(date: NaiveDate, mut resolve: impl FnMut(NaiveDateTime) -> LocalResult<i64>) -> Option<i64> {
    let midnight = date.and_hms_opt(0, 0, 0)?;
    if let Some(ms) = resolve(midnight).earliest() {
        return Some(ms);
    }
    for minute in 1..(24 * 60) {
        let dt = date.and_hms_opt(minute / 60, minute % 60, 0)?;
        if let Some(ms) = resolve(dt).earliest() {
            return Some(ms);
        }
    }
    None
}

fn local_day_start_ms(date: NaiveDate) -> Option<i64> {
    day_start_ms_with(date, |dt| Local.from_local_datetime(&dt).map(|t| t.timestamp_millis()))
}

fn next_month_first(date: NaiveDate) -> Option<NaiveDate> {
    if date.month() == 12 {
        NaiveDate::from_ymd_opt(date.year().checked_add(1)?, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(date.year(), date.month() + 1, 1)
    }
}

/// Server-local `[period_start, period_end)` Unix timestamps in seconds for the
/// calendar month containing `date`, honoring DST transitions.
pub(crate) fn month_bounds_with(
    date: NaiveDate,
    mut resolve: impl FnMut(NaiveDateTime) -> LocalResult<i64>,
) -> Option<(i64, i64)> {
    let first = date.with_day(1)?;
    let next = next_month_first(first)?;
    let start_ms = day_start_ms_with(first, &mut resolve)?;
    let end_ms = day_start_ms_with(next, &mut resolve)?;
    let start = start_ms.div_euclid(1000);
    let end = end_ms.div_euclid(1000);
    (end > start && end.checked_sub(start).is_some()).then_some((start, end))
}

pub fn local_month_bounds(date: NaiveDate) -> Option<(i64, i64)> {
    month_bounds_with(date, |dt| Local.from_local_datetime(&dt).map(|t| t.timestamp_millis()))
}

/// Starts of today and of this month in the server's time zone, as UTC milliseconds.
fn period_starts(now: DateTime<Local>) -> (i64, i64) {
    let today = now.date_naive();
    let month = today.with_day(1).unwrap_or(today);
    (local_day_start_ms(today).unwrap_or(0), local_day_start_ms(month).unwrap_or(0))
}

/// Tokens a limit counts: everything but cache reads, which cost a tenth or less.
pub fn counted_tokens(input_and_writes: u64, output: u64) -> u64 {
    input_and_writes.saturating_add(output)
}

/// Whether a named client's address list lets this request in; the source comes from
/// `source::layer`. A list refuses when there is no source to check, or only a proxy's
/// address standing in for a client it didn't name.
pub fn address_allowed(client: &NamedClient, headers: &HeaderMap) -> bool {
    let known = crate::source::Source::from_headers(headers).filter(|s| s.via != crate::source::Via::Unknown);
    crate::source::allowed(&client.addresses, known.map(|s| s.ip))
}

impl Clients {
    pub fn new(store: Option<Store>) -> Self {
        Self { store, ..Default::default() }
    }

    /// Synchronizes disabled/open-failure store status from `App` when no database
    /// store is attached.
    pub fn sync_app(&self, app: &App) {
        if app.usage.is_some() {
            return;
        }
        let mut s = self.spend.lock();
        if app.usage_error.is_some() {
            s.available = false;
            s.disabled = false;
            s.failed = true;
        } else if !app.startup_config.usage.enabled {
            s.available = false;
            s.disabled = true;
            s.failed = false;
        }
    }

    fn accounting_state_locked(&self, s: &Spends) -> AccountingState {
        if s.disabled {
            return AccountingState::Disabled;
        }
        if s.failed || self.store.as_ref().is_some_and(|store| !store.accounting_available()) {
            return AccountingState::Unavailable;
        }
        if s.refreshed.is_some_and(|at| at.elapsed() >= MAX_AGE) {
            return AccountingState::Stale;
        }
        if !s.available || s.refreshed.is_none() {
            return AccountingState::Refreshing;
        }
        AccountingState::Ready
    }

    /// For the read-only status endpoint: identity-level checks only (expiry
    /// and the address list). Programs, models, rate and budgets are about
    /// inference, and a status read is not a request.
    pub fn admit_status(&self, client: &NamedClient, headers: &HeaderMap) -> Result<(), Denied> {
        if let Some(last) = client.expires
            && Local::now().date_naive() > last
        {
            return Err(denied(401, format!("this key expired on {last}")));
        }
        if !address_allowed(client, headers) {
            return Err(denied(403, "this key doesn't work from here".into()));
        }
        Ok(())
    }
    /// Checks made before the request body is read: expiry, programs, rate and budgets.
    /// `count` is false for a WebSocket's opening request, whose turns count instead.
    pub fn admit(&self, client: &NamedClient, headers: &HeaderMap, count: bool) -> Result<(), Denied> {
        let now = Local::now();
        if let Some(last) = client.expires
            && now.date_naive() > last
        {
            return Err(denied(401, format!("this key expired on {last}")));
        }
        if !address_allowed(client, headers) {
            let from = match crate::source::Source::from_headers(headers) {
                Some(s) if s.via != crate::source::Via::Unknown => s.ip.to_string(),
                Some(_) => "an address the proxy in front didn't give".into(),
                None => "here".into(),
            };
            return Err(denied(403, format!("this key doesn't work from {from}")));
        }
        if !client.user_agents.is_empty() {
            let agent = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or_default();
            if !client.user_agents.iter().any(|p| wildcard(p, agent)) {
                return Err(denied(403, format!("this key only works from {}", client.user_agents.join(", "))));
            }
        }
        if client.tokens_per_day.is_some() || client.usd_per_month.is_some() {
            let (totals, accounting, monthly_incomplete) = {
                let mut s = self.spend.lock();
                s.roll();
                let accounting = self.accounting_state_locked(&s);
                let totals = s.by_client.get(&client.id).copied().unwrap_or_default();
                (totals, accounting, s.monthly_history_incomplete)
            };
            if accounting != AccountingState::Ready {
                return Err(accounting_denied(accounting));
            }
            if client.usd_per_month.is_some() && monthly_incomplete {
                return Err(monthly_history_incomplete_denied());
            }
            let unknown_tokens = if client.tokens_per_day.is_some() { totals.unknown_tokens } else { 0 };
            let unpriced = if client.usd_per_month.is_some() { totals.unpriced } else { 0 };
            let unpriced_summarized = if client.usd_per_month.is_some() { totals.unpriced_summarized } else { 0 };
            if unknown_tokens > 0 || unpriced > 0 {
                return Err(incomplete_budget_denied(unknown_tokens, unpriced, unpriced_summarized));
            }
            if let Some(limit) = client.tokens_per_day
                && totals.tokens_today >= limit
            {
                return Err(denied(429, format!("this key used its {limit} tokens for today; it resets at midnight")));
            }
            if let Some(limit) = client.usd_per_month
                && monthly_budget_reached(totals.cost_nanos, limit)
            {
                return Err(denied(429, format!("this key reached its ${limit} estimated budget for this month")));
            }
        }
        if let Some(limit) = client.requests_per_minute.filter(|_| count) {
            let minute = Utc::now().timestamp().div_euclid(60);
            let mut rate = self.rate.lock();
            rate.retain(|_, (m, _)| *m == minute);
            let (_, count) = rate.entry(client.id.clone()).or_insert((minute, 0));
            if *count >= limit {
                let wait = 60 - Utc::now().timestamp().rem_euclid(60) as u64;
                return Err(Denied {
                    status: 429,
                    message: format!("this key is limited to {limit} requests a minute"),
                    retry_after: Some(wait.max(1)),
                });
            }
            *count += 1;
        }
        Ok(())
    }

    pub fn spend(&self, id: &str) -> Spend {
        let mut s = self.spend.lock();
        s.roll();
        s.by_client.get(id).copied().unwrap_or_default().spend()
    }

    /// Snapshot of one client's usage totals, incomplete counts, and accounting state,
    /// using the exact same lock, period roll, and readiness check as admission.
    #[cfg(test)]
    pub fn usage(&self, id: &str) -> ClientUsage {
        let mut s = self.spend.lock();
        s.roll();
        let accounting = self.accounting_state_locked(&s);
        let monthly_incomplete = s.monthly_history_incomplete;
        s.by_client.get(id).copied().unwrap_or_default().usage(accounting, monthly_incomplete)
    }

    /// Atomic snapshot for every listed named client under one lock and period roll.
    pub fn usages(&self, clients: &[NamedClient]) -> Vec<(String, ClientUsage)> {
        let mut s = self.spend.lock();
        s.roll();
        let accounting = self.accounting_state_locked(&s);
        let monthly_incomplete = s.monthly_history_incomplete;
        clients
            .iter()
            .map(|c| {
                (
                    c.id.clone(),
                    s.by_client.get(&c.id).copied().unwrap_or_default().usage(accounting, monthly_incomplete),
                )
            })
            .collect()
    }

    /// Monthly USD budget snapshot for `GET /v1/usage/me`, using the same in-memory
    /// totals, freshness check, unpriced gate, and `reached` decision as admission.
    pub fn monthly_usage(&self, client: &NamedClient, limit: f64) -> Result<MonthlyUsageResponse, MonthlyUsageError> {
        self.monthly_usage_with(client, limit, Local::now().date_naive(), local_month_bounds)
    }

    pub(crate) fn monthly_usage_with(
        &self,
        client: &NamedClient,
        limit: f64,
        today: NaiveDate,
        bounds: impl FnOnce(NaiveDate) -> Option<(i64, i64)>,
    ) -> Result<MonthlyUsageResponse, MonthlyUsageError> {
        let limit_nanos = usd_limit_to_nanos(limit).ok_or(MonthlyUsageError::UnrepresentableLimit)?;
        let limit_amount = format_usd_nanos(limit_nanos).ok_or(MonthlyUsageError::UnrepresentableLimit)?;
        let (totals, accounting, monthly_incomplete) = {
            let mut s = self.spend.lock();
            s.roll_at(today);
            let accounting = self.accounting_state_locked(&s);
            let totals = s.by_client.get(&client.id).copied().unwrap_or_default();
            (totals, accounting, s.monthly_history_incomplete)
        };
        if accounting != AccountingState::Ready {
            return Err(MonthlyUsageError::Accounting(accounting_denied(accounting)));
        }
        if monthly_incomplete {
            return Err(MonthlyUsageError::Accounting(monthly_history_incomplete_denied()));
        }
        if totals.unpriced > 0 {
            return Err(MonthlyUsageError::Accounting(incomplete_budget_denied(
                0,
                totals.unpriced,
                totals.unpriced_summarized,
            )));
        }
        let current_amount =
            format_usd_nanos(u128::from(totals.cost_nanos)).ok_or(MonthlyUsageError::UnrepresentableLimit)?;
        let (period_start, period_end) = bounds(today)
            .ok_or_else(|| MonthlyUsageError::Accounting(accounting_denied(AccountingState::Unavailable)))?;
        Ok(MonthlyUsageResponse {
            reached: monthly_budget_reached(totals.cost_nanos, limit),
            usage_periods: [MonthlyUsagePeriod {
                period: "month",
                period_start,
                period_end,
                current_usage_amount: UsdAmount { amount: current_amount, unit: "usd" },
                effective_usage_limit: UsdAmount { amount: limit_amount, unit: "usd" },
            }],
        })
    }

    /// Notes that a client key was used just now.
    pub fn touch(&self, id: &str) {
        let now = Utc::now();
        let mut seen = self.seen.lock();
        match seen.get_mut(id) {
            Some(at) => *at = now,
            None => {
                seen.insert(id.to_string(), now);
            }
        }
    }

    pub fn last_used(&self, id: &str) -> Option<DateTime<Utc>> {
        self.seen.lock().get(id).copied()
    }

    /// Counts each provider attempt, including partial work before a retry.
    /// Called before its observation enters the writer queue.
    pub fn record(&self, o: &Observation, store: Option<&Store>) {
        let Some(id) = &o.client_id else { return };
        // A WebSocket is admitted once; each turn that finishes shows it is still in use.
        self.touch(id);
        let t = &o.tokens;
        let tokens =
            counted_tokens(t.input.unwrap_or(0).saturating_add(t.cache_write.unwrap_or(0)), t.output.unwrap_or(0));
        let chargeable = o.status.is_some_and(|s| s < 400) || tokens > 0 || t.cache_read.unwrap_or(0) > 0;
        let price = store.and_then(|s| s.price(o).cost_nanos).map(|n| n.max(0) as u64);
        // Read the period after acquiring the mutex: a completion can cross
        // midnight while waiting for another short publication/record.
        let mut s = self.spend.lock();
        let now = Local::now();
        let (day_ms, month_ms) = period_starts(now);
        if o.event_at_ms < month_ms {
            return;
        }
        let totals = Totals {
            tokens_today: if o.event_at_ms >= day_ms { tokens } else { 0 },
            cost_nanos: price.unwrap_or(0),
            unknown_tokens: u64::from(
                o.event_at_ms >= day_ms
                    && chargeable
                    && (t.input.is_none() || t.cache_write.is_none() || t.output.is_none()),
            ),
            unpriced: u64::from(chargeable && price.is_none()),
            unpriced_summarized: 0,
        };
        s.roll_at(now.date_naive());
        s.by_client.entry(id.clone()).or_default().add(totals);
        if store.is_some_and(Store::accounting_available) {
            s.pending.insert(
                o.source_event_id.clone(),
                Pending { origin: o.origin_id.clone(), client: id.clone(), event_at_ms: o.event_at_ms, totals },
            );
        }
    }

    fn unavailable(&self) {
        let mut s = self.spend.lock();
        s.available = false;
        s.disabled = false;
        s.failed = true;
    }

    fn disable(&self) {
        let mut s = self.spend.lock();
        s.available = false;
        s.disabled = true;
        s.failed = false;
    }

    #[cfg(test)]
    pub(crate) fn seed_client_for_test(
        &self,
        id: &str,
        tokens_today: u64,
        cost_nanos: u64,
        unknown_tokens: u64,
        unpriced: u64,
    ) {
        let mut s = self.spend.lock();
        s.day = Some(Local::now().date_naive());
        s.refreshed = Some(Instant::now());
        s.available = true;
        s.disabled = false;
        s.failed = false;
        s.by_client
            .insert(id.into(), Totals { tokens_today, cost_nanos, unknown_tokens, unpriced, unpriced_summarized: 0 });
    }

    #[cfg(test)]
    pub(crate) fn set_stale_for_test(&self) {
        self.spend.lock().refreshed = Some(Instant::now() - MAX_AGE);
    }

    #[cfg(test)]
    pub(crate) fn set_refreshing_for_test(&self) {
        let mut s = self.spend.lock();
        s.available = false;
        s.disabled = false;
        s.failed = false;
        s.refreshed = None;
    }

    #[cfg(test)]
    pub(crate) fn set_unavailable_for_test(&self) {
        self.unavailable();
    }

    #[cfg(test)]
    pub(crate) fn set_disabled_for_test(&self) {
        self.disable();
    }

    #[cfg(test)]
    pub(crate) fn rate_count_for_test(&self, id: &str) -> u32 {
        self.rate.lock().get(id).map_or(0, |(_, count)| *count)
    }

    /// Runs on the database worker. The snapshot query holds no request mutex.
    /// Record-before-enqueue means every row in the snapshot was registered first;
    /// merging *current* pending records while publishing also preserves completions
    /// registered during the query. Acknowledgments use that same SQLite snapshot;
    /// no SQL or transaction completion runs under the request mutex.
    #[cfg(test)]
    fn reconcile(&self, conn: &mut rusqlite::Connection) -> anyhow::Result<()> {
        self.reconcile_before(conn, Instant::now() + Duration::from_secs(10))
    }

    fn reconcile_before(&self, conn: &mut rusqlite::Connection, deadline: Instant) -> anyhow::Result<()> {
        self.reconcile_with_clock(conn, Local::now, deadline)
    }

    fn reconcile_with_clock(
        &self,
        conn: &mut rusqlite::Connection,
        mut clock: impl FnMut() -> DateTime<Local>,
        deadline: Instant,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(Instant::now() < deadline, "client usage refresh expired");
        let started = Instant::now();
        let now = clock();
        let (day_ms, month_ms) = period_starts(now);
        let tx = conn.transaction()?;
        // Whole-hour totals exist only from where the table starts; never read a
        // month before it as if it were empty.
        let from = crate::usage::store::client_totals_start(&tx)?;
        anyhow::ensure!(month_ms >= from, "client usage totals start after this month began");
        // Keep reconciliation working for daily-token budgets even if an older release
        // purged part of the current month without `usage_history_client_totals`; only
        // monthly USD budgets fail closed until next month.
        let history_from = crate::usage::store::client_totals_history_start(&tx)?;
        let monthly_incomplete = month_ms < history_from;
        let mut totals = {
            let mut stmt = tx.prepare(RECONCILE_TOTALS)?;
            let rows = stmt.query_map([day_ms, month_ms], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    Totals {
                        tokens_today: r.get::<_, i64>(1)?.max(0) as u64,
                        cost_nanos: r.get::<_, i64>(2)?.max(0) as u64,
                        unknown_tokens: r.get::<_, i64>(3)?.max(0) as u64,
                        unpriced: r.get::<_, i64>(4)?.max(0) as u64,
                        unpriced_summarized: r.get::<_, i64>(5)?.max(0) as u64,
                    },
                ))
            })?;
            rows.collect::<Result<HashMap<_, _>, _>>()?
        };
        // The SQL above has already established the snapshot. Any completion
        // registered after this copy cannot be in it: registration precedes
        // enqueue. The writer also cannot execute another queued job mid-call.
        let pending: Vec<_> = self
            .spend
            .lock()
            .pending
            .iter()
            .map(|(event, p)| (event.clone(), p.origin.clone(), p.event_at_ms))
            .collect();
        let mut acknowledged = HashSet::new();
        {
            let mut stmt = tx.prepare("SELECT EXISTS(SELECT 1 FROM usage_observations WHERE source='proxy' AND origin_id=?1 AND source_event_id=?2)")?;
            for (event, origin, at) in pending {
                if at < month_ms || stmt.query_row([&origin, &event], |r| r.get::<_, bool>(0))? {
                    acknowledged.insert(event);
                }
            }
        }
        tx.commit()?;
        let mut s = self.spend.lock();
        // Store::call does not cancel queued/running jobs when its caller times
        // out. Such a job must never re-enable budget admission afterward.
        anyhow::ensure!(Instant::now() < deadline, "client usage refresh expired");
        // Never publish an old period over records that rolled while SQL ran.
        anyhow::ensure!(clock().date_naive() == now.date_naive(), "client usage period changed during refresh");
        // Merge the live map, including records registered while acknowledgments
        // ran. Keep unacknowledged completions until a later durable snapshot.
        s.pending.retain(|event, p| {
            if p.event_at_ms < month_ms || acknowledged.contains(event) {
                return false;
            }
            let mut delta = p.totals;
            if p.event_at_ms < day_ms {
                delta.tokens_today = 0;
                delta.unknown_tokens = 0;
            }
            totals.entry(p.client.clone()).or_default().add(delta);
            true
        });
        s.day = Some(now.date_naive());
        s.by_client = totals;
        s.refreshed = Some(started);
        s.available = true;
        s.disabled = false;
        s.failed = false;
        s.monthly_history_incomplete = monthly_incomplete;
        Ok(())
    }
}

/// Whether a client may ask for `model` (`*` wildcards; no patterns allows every model).
pub fn model_allowed(client: &NamedClient, model: &str) -> bool {
    client.models.is_empty() || client.models.iter().any(|p| wildcard(p, model))
}

/// The named client a request came from, as `client_auth` marked it.
pub fn named_client<'a>(cfg: &'a crate::config::Config, headers: &HeaderMap) -> Option<&'a NamedClient> {
    let id = crate::usage::capture::client_id(headers)?;
    cfg.named_clients.iter().find(|c| c.id == id)
}

/// Uses the authenticated named-client marker; user-agent text cannot grant trust.
pub fn trusted_identity_source<'a>(cfg: &'a crate::config::Config, headers: &HeaderMap) -> Option<&'a str> {
    named_client(cfg, headers).filter(|client| client.trust_client_identity).map(|client| client.id.as_str())
}

/// Literal (non-`*`) characters in a model-map pattern; more is more specific.
fn literal_len(pattern: &str) -> usize {
    pattern.chars().filter(|c| *c != '*').count()
}

/// Whether some model name matches both `*`-patterns (case-insensitively).
fn patterns_overlap(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.to_lowercase().chars().collect(), b.to_lowercase().chars().collect());
    // reach[i][j]: some prefix of a name matches a[..i] and b[..j].
    let mut reach = vec![vec![false; b.len() + 1]; a.len() + 1];
    reach[0][0] = true;
    for i in 0..=a.len() {
        for j in 0..=b.len() {
            if !reach[i][j] {
                continue;
            }
            // A star may match nothing, or take the other pattern's next symbol.
            if i < a.len() && a[i] == '*' {
                reach[i + 1][j] = true;
                if j < b.len() {
                    reach[i][j + 1] = true;
                }
            }
            if j < b.len() && b[j] == '*' {
                reach[i][j + 1] = true;
                if i < a.len() {
                    reach[i + 1][j] = true;
                }
            }
            if i < a.len() && j < b.len() && a[i] != '*' && b[j] != '*' && a[i] == b[j] {
                reach[i + 1][j + 1] = true;
            }
        }
    }
    reach[a.len()][b.len()]
}

/// The model a client's `model-map` sends `requested` to, if any: matched
/// case-insensitively (through [`wildcard`]) on the suffix-stripped base
/// model. An exact pattern beats a wildcard; among wildcards the longest
/// literal wins. Two wildcards of equal length that can match the same model
/// are refused at load ([`validate_model_map`]), so no tie is left to break;
/// pattern text still orders them, so the result never depends on map order.
/// A target's own reasoning suffix replaces the request's; without one, the
/// request's suffix is kept. The result is never mapped again (no chaining).
pub fn mapped_model(client: &NamedClient, requested: &str) -> Option<String> {
    if client.model_map.is_empty() {
        return None;
    }
    let (base, _) = crate::ir::split_model_suffix(requested);
    // No model is no model: a catch-all `*` doesn't make one up.
    if base.trim().is_empty() {
        return None;
    }
    let suffix = requested.trim().strip_prefix(base.as_str()).unwrap_or_default();
    let mut best: Option<((bool, usize, &str), &str)> = None;
    for (pattern, target) in &client.model_map {
        if !wildcard(pattern, &base) {
            continue;
        }
        let rank = (!pattern.contains('*'), literal_len(pattern), pattern.as_str());
        if best.is_none_or(|(r, _)| rank > r) {
            best = Some((rank, target));
        }
    }
    let target = best?.1;
    let (_, own) = crate::ir::split_model_suffix(target);
    Some(if own.is_some() { target.to_string() } else { format!("{target}{suffix}") })
}

/// Whether a named client's `model-map` is usable. Checked at config load.
pub fn validate_model_map(client: &NamedClient) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for (pattern, target) in &client.model_map {
        if pattern.trim().is_empty() || target.trim().is_empty() {
            return Err("model-map needs a pattern and a target model".into());
        }
        if target.contains('*') {
            return Err(format!("model-map target \"{target}\" must name one model or group, without `*`"));
        }
        if !seen.insert(pattern.trim().to_ascii_lowercase()) {
            return Err(format!("model-map pattern \"{pattern}\" is used twice"));
        }
        if let Some(other) = client.model_map.keys().find(|other| {
            *other < pattern
                && pattern.contains('*')
                && other.contains('*')
                && literal_len(other) == literal_len(pattern)
                && patterns_overlap(other, pattern)
        }) {
            return Err(format!(
                "model-map patterns \"{other}\" and \"{pattern}\" are equally specific and can match the same model; make one more specific"
            ));
        }
        let (target_base, _) = crate::ir::split_model_suffix(target);
        // Matching its own pattern is a narrowing (`claude-*` to one Claude
        // model) and safe because mapping runs once; matching another
        // pattern would chain.
        if client.model_map.keys().any(|p| p != pattern && wildcard(p, &target_base)) {
            return Err(format!(
                "model-map target \"{target}\" matches another pattern; mapped models are not mapped again"
            ));
        }
    }
    Ok(())
}

/// The outcome of admitting a requested model for a client.
pub struct Admitted {
    /// The model to serve: the requested one, or the `model-map` target.
    pub model: String,
    /// `(client id, requested model)` when a `model-map` rewrote the request.
    pub mapped: Option<(String, String)>,
}

/// The one place a requested model is checked for a client, so no path can
/// check a model without also mapping it: applies the client's `model-map`
/// first, then checks its `models` allowlist against the mapped model.
/// Returns the requested model untouched when no client has a map.
pub fn admit_model(app: &App, headers: &HeaderMap, model: &str) -> Result<Admitted, Denied> {
    let cfg = app.cfg();
    let Some(client) = named_client(&cfg, headers) else {
        return Ok(Admitted { model: model.to_string(), mapped: None });
    };
    let mapped = mapped_model(client, model);
    let effective = mapped.clone().unwrap_or_else(|| model.to_string());
    let (base, _) = crate::ir::split_model_suffix(&effective);
    if !model_allowed(client, &base) {
        return Err(denied(403, format!("this key can't use {base}; it may use {}", client.models.join(", "))));
    }
    Ok(Admitted { model: effective, mapped: mapped.map(|_| (client.id.clone(), model.to_string())) })
}

/// Keeps token and spend totals current for clients that have such limits.
pub async fn refresh(app: &App) {
    app.clients.sync_app(app);
    if app.cfg().named_clients.is_empty() {
        return;
    }
    let Some(store) = app.usage.as_ref().filter(|s| s.accounting_available()) else {
        if !app.startup_config.usage.enabled {
            app.clients.disable();
        } else {
            app.clients.unavailable();
        }
        return;
    };
    let clients = app.clients.clone();
    let deadline = Instant::now() + Duration::from_secs(10);
    let result =
        tokio::time::timeout(Duration::from_secs(10), store.call(move |conn| clients.reconcile_before(conn, deadline)))
            .await;
    if !matches!(result, Ok(Ok(()))) || !store.accounting_available() {
        let period_changed =
            matches!(&result, Ok(Err(e)) if e.to_string().contains("period changed")) && store.accounting_available();
        if period_changed {
            app.clients.spend.lock().roll();
        } else {
            app.clients.unavailable();
        }
        tracing::warn!("could not establish client usage totals; budget-limited keys are unavailable");
    }
}

pub async fn refresher(app: Arc<App>) {
    let mut tick = tokio::time::interval(REFRESH_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        refresh(&app).await;
    }
}

#[cfg(test)]
#[path = "policy/reconcile_tests.rs"]
mod reconcile_tests;

#[cfg(test)]
#[path = "policy/budget_tests.rs"]
mod budget_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(clients: &Clients, tokens: u64, nanos: u64) {
        let mut s = clients.spend.lock();
        s.day = Some(Local::now().date_naive());
        s.refreshed = Some(Instant::now());
        s.available = true;
        s.disabled = false;
        s.failed = false;
        s.by_client.insert("laptop".into(), Totals { tokens_today: tokens, cost_nanos: nanos, ..Default::default() });
    }

    fn observation(input: u64) -> Observation {
        let mut o =
            Observation::new("proxy", uuid::Uuid::new_v4().to_string(), "openai", Utc::now().timestamp_millis());
        o.client_id = Some("laptop".into());
        o.actual_model = Some("gpt-6-astra".into());
        o.status = Some(200);
        o.completeness = "complete".into();
        o.tokens = crate::usage::types::Tokens {
            input: Some(input),
            cache_read: Some(0),
            cache_write: Some(0),
            output: Some(0),
            ..Default::default()
        };
        o
    }

    fn client() -> NamedClient {
        NamedClient { id: "laptop".into(), label: "Laptop".into(), key: "fbx_k".into(), ..Default::default() }
    }

    fn agent(ua: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("user-agent", ua.parse().unwrap());
        h
    }

    #[test]
    fn a_client_without_limits_is_always_admitted() {
        let clients = Clients::default();
        for _ in 0..100 {
            assert_eq!(clients.admit(&client(), &HeaderMap::new(), true), Ok(()));
        }
        assert!(model_allowed(&client(), "anything"));
    }

    #[test]
    fn requests_per_minute_refuse_the_one_over_the_limit() {
        let clients = Clients::default();
        let c = NamedClient { requests_per_minute: Some(2), ..client() };
        assert!(clients.admit(&c, &HeaderMap::new(), true).is_ok());
        assert!(clients.admit(&c, &HeaderMap::new(), true).is_ok());
        let refused = clients.admit(&c, &HeaderMap::new(), true).unwrap_err();
        assert_eq!(refused.status, 429);
        assert!(refused.retry_after.is_some_and(|s| (1..=60).contains(&s)));
        // Another client has its own count.
        assert!(clients.admit(&NamedClient { id: "other".into(), ..c.clone() }, &HeaderMap::new(), true).is_ok());
    }

    #[test]
    fn expired_keys_and_other_programs_are_refused() {
        let clients = Clients::default();
        let yesterday = Local::now().date_naive().pred_opt().unwrap();
        let expired = NamedClient { expires: Some(yesterday), ..client() };
        assert_eq!(clients.admit(&expired, &HeaderMap::new(), true).unwrap_err().status, 401);
        let today = NamedClient { expires: Some(Local::now().date_naive()), ..client() };
        assert!(clients.admit(&today, &HeaderMap::new(), true).is_ok());

        let cli = NamedClient { user_agents: vec!["claude-cli/*".into()], ..client() };
        assert!(clients.admit(&cli, &agent("claude-cli/2.1.296 (external, cli)"), true).is_ok());
        assert_eq!(clients.admit(&cli, &agent("curl/8.9"), true).unwrap_err().status, 403);
        assert_eq!(clients.admit(&cli, &HeaderMap::new(), true).unwrap_err().status, 403);
    }

    #[test]
    fn token_and_spend_limits_use_the_counted_totals() {
        let clients = Clients::default();
        let c = NamedClient { tokens_per_day: Some(1000), ..client() };
        seed(&clients, 0, 0);
        clients.record(&observation(999), None);
        assert!(clients.admit(&c, &HeaderMap::new(), true).is_ok());
        clients.record(&observation(1), None);
        let refused = clients.admit(&c, &HeaderMap::new(), true).unwrap_err();
        assert_eq!(refused.status, 429);
        assert!(refused.message.contains("1000 tokens"));

        let budget = NamedClient { usd_per_month: Some(5.0), ..client() };
        seed(&clients, 0, 4_990_000_000);
        assert!(clients.admit(&budget, &HeaderMap::new(), true).is_ok());
        seed(&clients, 0, 5_000_000_000);
        assert_eq!(clients.admit(&budget, &HeaderMap::new(), true).unwrap_err().status, 429);
    }

    #[test]
    fn budgets_require_initialized_fresh_accounting() {
        let clients = Clients::default();
        for c in [
            NamedClient { tokens_per_day: Some(1000), ..client() },
            NamedClient { usd_per_month: Some(5.0), ..client() },
        ] {
            assert_eq!(clients.admit(&c, &HeaderMap::new(), true).unwrap_err().status, 503);
        }
        seed(&clients, 0, 0);
        let c = NamedClient { usd_per_month: Some(5.0), ..client() };
        assert!(clients.admit(&c, &HeaderMap::new(), true).is_ok());
        clients.spend.lock().refreshed = Some(Instant::now() - MAX_AGE);
        assert_eq!(clients.admit(&c, &HeaderMap::new(), true).unwrap_err().status, 503);
        seed(&clients, 0, 0);
        clients.unavailable();
        assert_eq!(clients.admit(&c, &HeaderMap::new(), true).unwrap_err().status, 503);
        assert!(clients.admit(&client(), &HeaderMap::new(), true).is_ok());
    }

    #[test]
    fn a_new_period_requires_a_snapshot_and_resets_skipped_months() {
        let clients = Clients::default();
        seed(&clients, 999, 5_000_000_000);
        clients.spend.lock().day = Some(Local::now().date_naive().with_day(1).unwrap().pred_opt().unwrap());
        assert_eq!(clients.spend("laptop"), Spend::default());
        let c = NamedClient { usd_per_month: Some(5.0), ..client() };
        assert_eq!(clients.admit(&c, &HeaderMap::new(), true).unwrap_err().status, 503);
    }

    #[tokio::test]
    async fn reconciliation_preserves_completions_before_and_after_enqueue() {
        let dir = std::env::temp_dir().join(format!("fusebox-policy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("usage.sqlite3"), 64, 90, None).unwrap();
        let clients = Clients::new(Some(store.clone()));
        let a = observation(100);
        let b = observation(200);
        let refresh = || {
            let clients = clients.clone();
            store.call(move |conn| clients.reconcile(conn))
        };
        refresh().await.unwrap();
        clients.record(&a, Some(&store));
        let first = clients.spend("laptop");
        assert_eq!(first.tokens_today, 100);
        assert!(first.usd_month > 0.0);
        refresh().await.unwrap(); // The completion has not entered SQLite yet.
        assert_eq!(clients.spend("laptop"), first);
        assert!(store.enqueue(a));
        clients.record(&b, Some(&store));
        let both = clients.spend("laptop");
        refresh().await.unwrap(); // One committed row and one pending completion.
        assert_eq!(clients.spend("laptop"), both);
        assert!(store.enqueue(b));
        for _ in 0..3 {
            refresh().await.unwrap();
            assert_eq!(clients.spend("laptop"), both);
        }
        assert!(clients.spend.lock().pending.is_empty());
        store.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn reconciliation_reads_hourly_totals_and_only_time_indexed_edges() {
        let dir = std::env::temp_dir().join(format!("fusebox-policy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("usage.sqlite3"), 64, 90, None).unwrap();
        let plan = store
            .call(|conn| {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {RECONCILE_TOTALS}"))?;
                let rows = stmt.query_map([0i64, 0], |r| r.get::<_, String>(3))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.join("; "))
            })
            .await
            .unwrap();
        assert!(plan.contains("USING PRIMARY KEY (bucket_ms>?)"), "{plan}");
        assert!(plan.contains("USING PRIMARY KEY (bucket>?)"), "{plan}");
        assert!(plan.contains("USING INDEX usage_event_time (event_at_ms>? AND event_at_ms<?)"), "{plan}");
        store.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn budget_totals_read_compressed_records() {
        let dir = std::env::temp_dir().join(format!("fusebox-policy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("usage.sqlite3"), 64, 90, None).unwrap();
        // Enough records to train a dictionary, with failed and incomplete ones whose
        // status only the stored document holds.
        let records: Vec<Observation> = (0..1200)
            .map(|i| {
                let mut o = observation(if i % 3 == 0 { 0 } else { 100 });
                if i % 3 == 0 {
                    o.tokens.output = None;
                    o.status = Some(if i % 2 == 0 { 500 } else { 200 });
                }
                o
            })
            .collect();
        store.call(move |c| crate::usage::store::insert_batch(c, &records).map(|_| ())).await.unwrap();
        let clients = Clients::new(Some(store.clone()));
        let totals = || {
            let (clients, store) = (clients.clone(), store.clone());
            async move {
                let writer = clients.clone();
                store.call(move |conn| writer.reconcile(conn)).await.unwrap();
                let t = clients.spend.lock().by_client["laptop"];
                (t.tokens_today, t.cost_nanos, t.unknown_tokens, t.unpriced)
            }
        };
        let before = totals().await;
        assert_eq!(before.0, 800 * 100);
        assert_eq!(before.2, 200, "only the incomplete records that succeeded");
        let mut compressed = false;
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let text: i64 = store
                .call(|c| {
                    Ok(c.query_row("SELECT COUNT(*) FROM usage_observations WHERE typeof(payload)='text'", [], |r| {
                        r.get(0)
                    })?)
                })
                .await
                .unwrap();
            if text == 0 {
                compressed = true;
                break;
            }
        }
        assert!(compressed, "the writer did not compress the records");
        assert_eq!(totals().await, before);
        store.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn model_patterns_allow_matching_models_only() {
        let c = NamedClient { models: vec!["claude-*".into(), "gpt-6-astra".into()], ..client() };
        assert!(model_allowed(&c, "claude-sonnet-5-5"));
        assert!(model_allowed(&c, "GPT-6-ASTRA"));
        assert!(!model_allowed(&c, "gpt-6.1-sol"));
    }

    fn mapped_client(pairs: &[(&str, &str)]) -> NamedClient {
        NamedClient { model_map: pairs.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect(), ..client() }
    }

    #[test]
    fn model_map_matches_the_base_model_and_keeps_the_request_suffix() {
        let c = mapped_client(&[("claude-opus-*", "claude-sonnet-5-5")]);
        assert_eq!(mapped_model(&c, "claude-opus-5-5").as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(mapped_model(&c, "Claude-Opus-5-5(max)").as_deref(), Some("claude-sonnet-5-5(max)"));
        assert_eq!(mapped_model(&c, "gpt-6-astra"), None);
        assert_eq!(mapped_model(&client(), "claude-opus-5-5"), None, "no map, no rewrite");
    }

    #[test]
    fn model_map_target_suffix_replaces_the_request_suffix() {
        let c = mapped_client(&[("gpt-6-astra", "gpt-6-astra-mini(low)")]);
        assert_eq!(mapped_model(&c, "gpt-6-astra(high)").as_deref(), Some("gpt-6-astra-mini(low)"));
        assert_eq!(mapped_model(&c, "gpt-6-astra").as_deref(), Some("gpt-6-astra-mini(low)"));
    }

    #[test]
    fn model_map_prefers_exact_then_the_longest_literal_whatever_the_order() {
        let forward = mapped_client(&[("claude-*", "any"), ("claude-opus-*", "opus"), ("claude-opus-5-5", "exact")]);
        let mut reversed = mapped_client(&[]);
        reversed.model_map = forward.model_map.iter().rev().map(|(k, v)| (k.clone(), v.clone())).collect();
        for c in [&forward, &reversed] {
            assert_eq!(mapped_model(c, "claude-opus-5-5").as_deref(), Some("exact"));
            assert_eq!(mapped_model(c, "claude-opus-4").as_deref(), Some("opus"));
            assert_eq!(mapped_model(c, "claude-haiku-4").as_deref(), Some("any"));
        }
        let catchall = mapped_client(&[("*", "cheap"), ("gpt-*", "gpt")]);
        assert_eq!(mapped_model(&catchall, "anything-else").as_deref(), Some("cheap"));
        assert_eq!(mapped_model(&catchall, "gpt-6").as_deref(), Some("gpt"));
    }

    #[test]
    fn model_map_validation_refuses_chains_wildcard_targets_and_duplicates() {
        assert!(validate_model_map(&mapped_client(&[("claude-*", "claude-sonnet-5-5")])).is_ok(), "narrowing is fine");
        assert!(
            validate_model_map(&mapped_client(&[("gpt-*", "claude-sonnet-5-5"), ("claude-*", "gemini-3")])).is_err(),
            "chains"
        );
        assert!(validate_model_map(&mapped_client(&[("gpt-*", "gpt-*-mini")])).is_err(), "wildcard target");
        assert!(
            validate_model_map(&mapped_client(&[("GPT-*", "a"), ("gpt-*", "b")])).is_err(),
            "case-insensitive duplicate"
        );
        let tie = validate_model_map(&mapped_client(&[("a*", "cheap"), ("*a", "costly")])).unwrap_err();
        assert!(tie.contains("equally specific"), "{tie}");
        assert!(
            validate_model_map(&mapped_client(&[("Claude-*-mini", "x"), ("claude-*", "y")])).is_ok(),
            "different lengths rank, no tie"
        );
        assert!(
            validate_model_map(&mapped_client(&[("Claude-*-mini", "x"), ("claude-opus-*", "y")])).is_err(),
            "claude-opus-mini matches both, 12 literal characters each"
        );
        assert!(validate_model_map(&mapped_client(&[("gpt-*", "x"), ("glm-*", "y")])).is_ok(), "can't both match");
        assert!(validate_model_map(&mapped_client(&[("x-*z", "p"), ("x*-z", "q")])).is_err(), "x-z matches both");
        assert!(validate_model_map(&mapped_client(&[("x-*-z", "p"), ("x-*z", "q")])).is_ok(), "the longer one wins");
        for (a, b, overlap) in [
            ("a*", "*a", true),
            ("gpt-*", "glm-*", false),
            ("*-mini", "*-nano", false),
            ("ab*cd", "a*bcd", true),
            ("claude-*", "CLAUDE-*", true),
            ("x*", "y*", false),
        ] {
            assert_eq!(patterns_overlap(a, b), overlap, "{a} vs {b}");
            assert_eq!(patterns_overlap(b, a), overlap, "{b} vs {a}");
        }
        assert!(validate_model_map(&mapped_client(&[("", "b")])).is_err(), "empty pattern");
        assert!(validate_model_map(&mapped_client(&[("a-*", "")])).is_err(), "empty target");
        assert!(validate_model_map(&client()).is_ok(), "no map");
    }

    #[test]
    fn periods_start_at_local_midnight() {
        let now = Local.with_ymd_and_hms(2026, 10, 13, 15, 30, 0).unwrap();
        let (day, month) = period_starts(now);
        assert_eq!(Local.timestamp_millis_opt(day).unwrap().naive_local().to_string(), "2026-10-13 00:00:00");
        assert_eq!(Local.timestamp_millis_opt(month).unwrap().naive_local().to_string(), "2026-10-01 00:00:00");
    }
}
