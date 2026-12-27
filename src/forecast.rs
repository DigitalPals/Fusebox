//! Where usage is heading: today's and this month's cost, each named client's budget, and
//! what every subscription limit likely has left when it resets.
//!
//! Two simple ideas, so a number can be explained. What is still to come is what is usual
//! at those hours of such days ([`shape`]), as busy as today has been so far ([`spend`]).
//! A limit keeps being used as fast as it has been, following the same habits
//! ([`limits`]). `GET /api/usage/forecast` and the "will likely run out" notification use
//! the same functions.
//!
//! The habits come from a month of 15-minute totals and are kept for 15 minutes; every
//! forecast reads only today's totals, on a reader's thread beside the dashboard's reads.

pub mod limits;
mod shape;
mod spend;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};
use serde_json::{Value, json};

use crate::policy::AccountingState;
use crate::state::App;
use crate::usage::store::Store;
use crate::zone::Zone;
use limits::{Limit, Subject};
pub use shape::Place;
use shape::{Past, past_range};
use spend::{Budget, Range, outlook};

const KEEP_FOR: Duration = Duration::from_secs(15 * 60);
/// Time zones kept at once; dashboards rarely disagree about more than two.
const KEEP_ZONES: usize = 4;

struct Kept {
    zone: String,
    named: BTreeSet<String>,
    built: Instant,
    past: Arc<Past>,
}

/// The past per time zone. Held while one is built, so dashboards asking at the same
/// moment build it once; nothing on the request path takes it.
#[derive(Default)]
pub struct Cache(tokio::sync::Mutex<Vec<Kept>>);

impl Cache {
    async fn past(&self, store: &Store, place: &Place, named: BTreeSet<String>, now: i64) -> Result<Arc<Past>> {
        let zone = match place {
            Place::Named(zone) => zone.to_string(),
            Place::Server => "server".into(),
        };
        let today = place.date(now);
        let mut kept = self.0.lock().await;
        if let Some(k) = kept
            .iter()
            .find(|k| k.zone == zone && k.past.today == today && k.named == named && k.built.elapsed() < KEEP_FOR)
        {
            return Ok(k.past.clone());
        }
        let (start, end) = past_range(place, today);
        let place = place.clone();
        let clients = named.clone();
        let past =
            store.spent(start, end, move |spent| Ok(Arc::new(Past::build(&place, today, &spent, &clients)))).await?;
        kept.retain(|k| k.zone != zone);
        if kept.len() >= KEEP_ZONES {
            kept.remove(0);
        }
        kept.push(Kept { zone, named, built: Instant::now(), past: past.clone() });
        Ok(past)
    }
}

fn named_clients(app: &App) -> BTreeSet<String> {
    app.cfg().named_clients.iter().map(|c| c.id.clone()).collect()
}

/// Each named client's monthly budget, as admission counts it.
fn budgets(app: &App) -> Vec<Budget> {
    let clients = &app.cfg().named_clients;
    let renews = crate::policy::local_month_bounds(Local::now().date_naive()).map_or(i64::MAX, |(_, end)| end * 1000);
    clients
        .iter()
        .zip(app.clients.usages(clients))
        .map(|(client, (_, usage))| {
            let ready = usage.accounting == AccountingState::Ready;
            // A request without a known price, or incomplete pre-upgrade monthly history,
            // also closes a monthly budget.
            let blocked = client.usd_per_month.is_some_and(|limit| {
                ready && (usage.monthly_history_incomplete || usage.unpriced_month > 0 || usage.usd_month >= limit)
            });
            Budget {
                client: client.id.clone(),
                limit: client.usd_per_month.map(|usd| usd * 1e9),
                counted: (ready && !usage.monthly_history_incomplete).then_some(usage.usd_month * 1e9),
                blocked,
                renews,
            }
        })
        .collect()
}

fn all_limits(subjects: &[Subject], past: &Past, now: DateTime<Utc>) -> BTreeMap<String, Vec<Limit>> {
    let of = |s: &Subject| if past.ready() { limits::limits(s, past.activity(s.provider), now) } else { Vec::new() };
    subjects.iter().map(|s| (s.id.clone(), of(s))).collect()
}

/// Every account's limits as the API gives them, with days and hours by the server's clock.
pub async fn current_limits(
    app: &App,
    subjects: &[Subject],
    now: DateTime<Utc>,
) -> Result<BTreeMap<String, Vec<Limit>>> {
    let store = app.usage.as_ref().context("usage analytics are off")?;
    let past = app.forecast.past(store, &Place::Server, named_clients(app), now.timestamp_millis()).await?;
    Ok(all_limits(subjects, &past, now))
}

/// `GET /api/usage/forecast`.
pub async fn read(app: &App, timezone: &str) -> Result<Value> {
    read_at(app, timezone, Utc::now()).await
}

async fn read_at(app: &App, timezone: &str, now: DateTime<Utc>) -> Result<Value> {
    let zone = Zone::parse(timezone).context("invalid IANA timezone")?;
    let name = zone.to_string();
    let subjects = crate::push::forecast_subjects(app);
    let Some(store) = &app.usage else {
        let reason = if app.usage_error.is_some() { "unavailable" } else { "disabled" };
        return Ok(unready(reason, 0, &name, &subjects, now));
    };
    let place = Place::Named(zone);
    let past = app.forecast.past(store, &place, named_clients(app), now.timestamp_millis()).await?;
    if !past.ready() {
        return Ok(unready("history", past.history_days(), &name, &subjects, now));
    }
    let budgets = budgets(app);
    let (start, end) = (place.day_start(past.today), place.day_start(past.today + chrono::Days::new(1)));
    store
        .spent(start, end, move |today| {
            let outlook = outlook(&past, &place, &today, &budgets, now.timestamp_millis());
            let limits = all_limits(&subjects, &past, now);
            Ok(ready(&past, &outlook, &limits, &name, now))
        })
        .await
}

fn unready(reason: &str, days: usize, zone: &str, subjects: &[Subject], now: DateTime<Utc>) -> Value {
    let limits: BTreeMap<&str, [Value; 0]> = subjects.iter().map(|s| (s.id.as_str(), [])).collect();
    json!({
        "ready": false,
        "reason": reason,
        "history_days": days,
        "generated_at_ms": now.timestamp_millis(),
        "timezone": zone,
        "day": null,
        "month": null,
        "clients": {},
        "limits": limits,
    })
}

fn ready(
    past: &Past,
    outlook: &spend::Outlook,
    limits: &BTreeMap<String, Vec<Limit>>,
    zone: &str,
    now: DateTime<Utc>,
) -> Value {
    let range = |r: &Range| json!({ "so_far": r.so_far, "likely": r.likely, "low": r.low, "high": r.high });
    let mut day = range(&outlook.day);
    day["date"] = json!(past.today);
    day["kind"] = json!(outlook.kind.name());
    day["usual"] = json!(outlook.usual);
    day["hours"] = outlook
        .hours
        .iter()
        .map(|h| json!({ "hour": h.hour, "at_ms": h.at, "used": h.used, "usual": h.usual, "ahead": h.ahead }))
        .collect();
    let mut month = range(&outlook.month);
    month["month"] = json!(past.today.format("%Y-%m").to_string());
    month["days"] = outlook.days.iter().map(|(date, ahead)| json!({ "date": date, "ahead": ahead })).collect();
    let time = |ms: i64| DateTime::<Utc>::from_timestamp_millis(ms).map(|t| t.to_rfc3339());
    let clients: serde_json::Map<String, Value> = outlook
        .clients
        .iter()
        .map(|(id, c)| {
            let out_at = c.out_at.and_then(time);
            let value = json!({ "so_far": c.so_far, "likely": c.likely, "out_at": out_at, "blocked": c.blocked });
            (id.clone(), value)
        })
        .collect();
    let limits: BTreeMap<&String, Vec<Value>> =
        limits.iter().map(|(id, list)| (id, list.iter().map(Limit::json).collect())).collect();
    json!({
        "ready": true,
        "reason": null,
        "history_days": past.history_days(),
        "generated_at_ms": now.timestamp_millis(),
        "timezone": zone,
        "day": day,
        "month": month,
        "clients": clients,
        "limits": limits,
    })
}
