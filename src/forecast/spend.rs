//! Where today's and this month's cost are heading, and each named client's budget.

use std::collections::BTreeMap;

use chrono::NaiveDate;

use super::shape::{Hour, Kind, Past, Place, SLOT_MS, Table, month_end};
use crate::usage::store::Spent;

/// Today counts for or against the usual level between these.
const BUSY: (f64, f64) = (0.33, 3.0);

/// What a named client may spend, and has.
#[derive(Debug, Clone, Default)]
pub struct Budget {
    pub client: String,
    /// The monthly budget in nanodollars.
    pub limit: Option<f64>,
    /// What counts toward it so far: the budget's own count, which includes every attempt.
    pub counted: Option<f64>,
    /// Requests are refused for it now.
    pub blocked: bool,
    /// When the budget's month (the server's) ends, in ms.
    pub renews: i64,
}

#[derive(Debug, PartialEq)]
pub struct HourAhead {
    pub at: i64,
    pub hour: usize,
    pub used: i64,
    pub usual: i64,
    pub ahead: i64,
}

#[derive(Debug, Default, PartialEq)]
pub struct Range {
    pub so_far: i64,
    pub likely: i64,
    pub low: i64,
    pub high: i64,
}

#[derive(Debug, PartialEq)]
pub struct ClientAhead {
    pub so_far: i64,
    pub likely: i64,
    /// When the budget is likely reached (ms).
    pub out_at: Option<i64>,
    pub blocked: bool,
}

#[derive(Debug)]
pub struct Outlook {
    pub kind: Kind,
    pub day: Range,
    pub usual: i64,
    pub hours: Vec<HourAhead>,
    pub month: Range,
    pub days: Vec<(NaiveDate, i64)>,
    pub clients: BTreeMap<String, ClientAhead>,
}

/// An hour still to come, the rest of the current one, or a part of one that a budget
/// renews in.
struct Ahead {
    day: usize,
    /// Which of the day's hours.
    slot: usize,
    kind: Kind,
    hour: usize,
    from: i64,
    until: i64,
    /// In hours.
    length: f64,
}

/// From when until when a client's budget stops it.
struct Stop {
    from: i64,
    until: i64,
}

fn sum_usual(table: &Table, kind: Kind, hours: &[Hour], now: i64) -> f64 {
    let passed = |h: &Hour| (now.clamp(h.at, h.end) - h.at) as f64 / 3_600_000.0;
    hours.iter().map(|h| table.of(kind)[h.hour] * passed(h)).sum()
}

/// How the rest of today compares with usual. The more of a usual day has passed, the more
/// today's own pace says: nothing at midnight, everything at the end.
fn level(so_far: f64, usual_so_far: f64, usual_day: f64) -> f64 {
    if usual_so_far <= 0.0 || usual_day <= 0.0 {
        return 1.0;
    }
    let busy = (so_far / usual_so_far).clamp(BUSY.0, BUSY.1);
    1.0 + (busy - 1.0) * (usual_so_far / usual_day).min(1.0)
}

pub fn outlook(past: &Past, place: &Place, today: &Spent, budgets: &[Budget], now: i64) -> Outlook {
    let date = past.today;
    let hours = place.hours(date);
    let (start, end) = (hours.first().map_or(now, |h| h.at), hours.last().map_or(now, |h| h.end));
    let today_is = Kind::of(date);

    // Today so far, by hour and by client.
    let mut slots = vec![0_i64; ((end - start) / SLOT_MS) as usize];
    let mut spent_today: BTreeMap<&str, i64> = budgets.iter().map(|b| (b.client.as_str(), 0)).collect();
    for row in today.rows.iter().filter(|r| (start..end).contains(&r.at)) {
        let slot = &mut slots[((row.at - start) / SLOT_MS) as usize];
        *slot = slot.saturating_add(row.nanos);
        if let Some(sum) = today.name(row.client).and_then(|c| spent_today.get_mut(c)) {
            *sum = sum.saturating_add(row.nanos);
        }
    }
    let day_so_far = slots.iter().fold(0_i64, |a, b| a.saturating_add(*b));

    // Every hour from now to the end of the month.
    let mut ahead = Vec::new();
    let mut dates = Vec::new();
    for (day, d) in date.iter_days().take_while(|d| *d < month_end(date)).enumerate() {
        dates.push(d);
        let of_day = if day == 0 { hours.clone() } else { place.hours(d) };
        for (slot, h) in of_day.iter().enumerate().filter(|(_, h)| h.end > now) {
            // The server's month can end within an hour of another time zone.
            let mut ends: Vec<i64> = budgets.iter().map(|b| b.renews).filter(|r| h.at.max(now) < *r).collect();
            ends.retain(|r| *r < h.end);
            ends.push(h.end);
            ends.sort_unstable();
            ends.dedup();
            let mut from = h.at.max(now);
            for until in ends {
                let length = (until - from) as f64 / 3_600_000.0;
                ahead.push(Ahead { day, slot, kind: Kind::of(d), hour: h.hour, from, until, length });
                from = until;
            }
        }
    }

    // Each client by its own habits, up to its budget.
    let nothing = Table::default();
    let mut clients = BTreeMap::new();
    let mut stopped: Vec<(Stop, usize)> = Vec::new();
    for (i, b) in budgets.iter().enumerate() {
        let used_today = spent_today.get(b.client.as_str()).copied().unwrap_or(0);
        let so_far = past.month_clients.get(&b.client).copied().unwrap_or(0).saturating_add(used_today);
        let usual = past.clients.get(&b.client).map_or(&nothing, |s| &s.usual);
        let usual_day = sum_usual(usual, today_is, &hours, end);
        // A quiet day because it was refused says nothing about its pace once it isn't.
        let level = match b.blocked {
            true => 1.0,
            false => level(used_today as f64, sum_usual(usual, today_is, &hours, now), usual_day),
        };
        let limit = b.limit.filter(|l| l.is_finite() && *l > 0.0);
        let mut left = match (b.blocked, limit) {
            (true, _) => Some(0.0),
            (false, limit) => limit.map(|l| (l - b.counted.unwrap_or(so_far as f64)).max(0.0)),
        };
        let mut stop = b.blocked.then_some(now);
        let (mut more, mut out_at, mut renewed) = (0.0, None, false);
        for h in &ahead {
            if h.from >= b.renews && !renewed {
                // Its next month begins before the forecast's ends: another time zone.
                (left, renewed) = (limit, true);
                stopped.extend(stop.take().map(|from| (Stop { from, until: b.renews }, i)));
            }
            let amount = usual.of(h.kind)[h.hour] * h.length * if h.day == 0 { level } else { 1.0 };
            let take = left.map_or(amount, |l| amount.min(l));
            if take < amount && stop.is_none() {
                let at = h.from + ((h.until - h.from) as f64 * take / amount) as i64;
                stop = Some(at);
                out_at.get_or_insert(at);
            }
            more += take;
            left = left.map(|l| l - take);
        }
        if let Some(from) = stop {
            stopped.push((Stop { from, until: i64::MAX }, i));
        }
        let likely = so_far.saturating_add(more.round() as i64);
        clients.insert(b.client.clone(), ClientAhead { so_far, likely, out_at, blocked: b.blocked });
    }

    // What clients stopped by their budgets would have used doesn't come. Their habits are
    // counted over the same days as the total's, so they come out of it whole.
    let mut without: Vec<(Stop, &super::shape::Series, Table)> = Vec::new();
    for (stop, i) in stopped {
        if let Some(series) = past.clients.get(&budgets[i].client) {
            without.push((stop, series, past.usual_within_total(series)));
        }
    }
    let part_stopped = |stop: &Stop, h: &Ahead| {
        let overlap = (h.until.min(stop.until) - h.from.max(stop.from)).max(0);
        overlap as f64 / (h.until - h.from).max(1) as f64
    };
    let expected = |h: &Ahead| {
        let gone: f64 = without.iter().map(|(stop, _, usual)| part_stopped(stop, h) * usual.of(h.kind)[h.hour]).sum();
        (past.total.usual.of(h.kind)[h.hour] - gone).max(0.0) * h.length
    };

    // Today's level, among those who can still use anything.
    let blocked = |table: &dyn Fn(&Table) -> f64| -> f64 {
        without.iter().filter(|(stop, ..)| stop.from <= now).map(|(.., usual)| table(usual)).sum()
    };
    let blocked_today: i64 =
        budgets.iter().filter(|b| b.blocked).map(|b| spent_today.get(b.client.as_str()).copied().unwrap_or(0)).sum();
    let usual_between = |until: i64| {
        let of = |t: &Table| sum_usual(t, today_is, &hours, until);
        (of(&past.total.usual) - blocked(&of)).max(0.0)
    };
    let level = level((day_so_far - blocked_today).max(0) as f64, usual_between(now), usual_between(end));

    let mut hourly: Vec<HourAhead> = hours
        .iter()
        .map(|h| HourAhead {
            at: h.at,
            hour: h.hour,
            used: slots[((h.at - start) / SLOT_MS) as usize..((h.end - start) / SLOT_MS) as usize]
                .iter()
                .fold(0, |a, b| a.saturating_add(*b)),
            usual: (past.total.usual.of(today_is)[h.hour] * h.length()).round() as i64,
            ahead: 0,
        })
        .collect();
    let mut days: Vec<(NaiveDate, f64)> = dates.into_iter().map(|d| (d, 0.0)).collect();
    let mut rest_today = 0_i64;
    for h in &ahead {
        if h.day == 0 {
            let more = (expected(h) * level).round() as i64;
            hourly[h.slot].ahead += more;
            rest_today = rest_today.saturating_add(more);
        } else {
            days[h.day].1 += expected(h);
        }
    }

    // What the quietest and the busiest of the days like it used in the same hours. Of seven
    // days, those are the 10th and the 90th percentile.
    let rest_of = |day: usize, hours: &mut dyn Iterator<Item = &Ahead>| -> f64 {
        hours
            .map(|h| {
                let Some(used) = past.used(&past.total, day, h.hour) else { return expected(h) };
                let gone: f64 = without
                    .iter()
                    .map(|(stop, series, _)| part_stopped(stop, h) * past.used(series, day, h.hour).unwrap_or(0.0))
                    .sum();
                (used - gone).max(0.0) * h.length
            })
            .sum()
    };
    let spread = |kind: Kind, day: usize| {
        let of_day = || ahead.iter().filter(move |h| h.day == day);
        let rests = past.days_like(kind).into_iter().map(|d| rest_of(d, &mut of_day()));
        rests.fold(None, |r: Option<(f64, f64)>, x| Some(r.map_or((x, x), |(low, high)| (low.min(x), high.max(x)))))
    };
    let rest = rest_today as f64;
    let (low, high) = spread(today_is, 0).unwrap_or((rest, rest));
    let low = (low * level.min(1.0)).min(rest);
    let high = (high * level.max(1.0)).max(rest);
    let plus = |base: i64, more: f64| base.saturating_add(more.max(0.0).round() as i64);
    let day = Range {
        so_far: day_so_far,
        likely: day_so_far.saturating_add(rest_today),
        low: plus(day_so_far, low),
        high: plus(day_so_far, high),
    };

    // The month: single days even each other out, busy and quiet weeks don't.
    let mut later = 0.0;
    let (mut below, mut above, mut below2, mut above2) = (0.0, 0.0, 0.0, 0.0);
    for (i, (d, usual)) in days.iter().enumerate().skip(1) {
        later += usual;
        let (least, most) = spread(Kind::of(*d), i).unwrap_or((*usual, *usual));
        let (down, up) = ((usual - least).max(0.0), (most - usual).max(0.0));
        below += down;
        above += up;
        below2 += down * down;
        above2 += up * up;
    }
    let weeks = past.weeks();
    let average = weeks.iter().sum::<f64>() / weeks.len().max(1) as f64;
    let (down, up) = if weeks.len() >= 2 && average > 0.0 {
        let least = weeks.iter().copied().fold(f64::INFINITY, f64::min) / average;
        let most = weeks.iter().copied().fold(0.0, f64::max) / average;
        (f64::sqrt(below2).max(later * (1.0 - least)), f64::sqrt(above2).max(later * (most - 1.0)))
    } else {
        (below, above)
    };
    let month_so_far = past.month.saturating_add(day_so_far);
    days[0].1 = rest;
    let days: Vec<(NaiveDate, i64)> = days.into_iter().map(|(d, more)| (d, more.round() as i64)).collect();
    let month = Range {
        so_far: month_so_far,
        likely: days.iter().fold(month_so_far, |a, (_, more)| a.saturating_add(*more)),
        low: plus(month_so_far, low + (later - down).max(0.0)),
        high: plus(month_so_far, high + later + up),
    };
    let ordered = |r: Range| Range { low: r.low.min(r.likely), high: r.high.max(r.likely), ..r };
    Outlook {
        kind: today_is,
        day: ordered(day),
        usual: hourly.iter().map(|h| h.usual).sum(),
        hours: hourly,
        month: ordered(month),
        days,
        clients,
    }
}
