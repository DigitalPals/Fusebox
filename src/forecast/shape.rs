//! What is usual: the average cost of each local weekday and hour over the last four
//! weeks, for everything together, each provider and each named client. Built from the
//! usage totals at most every 15 minutes; a forecast only looks things up in it.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Datelike, Days, Local, NaiveDate, NaiveDateTime, Offset, TimeZone, Timelike, Utc};

use crate::usage::store::Spent;
use crate::zone::Zone;

pub const SLOT_MS: i64 = 900_000;
/// Slots in an hour.
const SLOTS: f64 = 4.0;
/// Days of history the averages come from.
pub const HISTORY_DAYS: usize = 28;
/// The latest days of one weekday an average uses.
const SAME_WEEKDAYS: usize = 4;
/// Full days of history a forecast needs.
pub const NEEDED_DAYS: usize = 3;
/// Part of a week's usual use that is spread evenly over it when use is measured between
/// two moments, so an hour that is usually quiet doesn't count as impossible.
const EVENLY: f64 = 0.1;
/// How far from today activity can be measured: four finished weeks and the current one
/// back, a week and a day ahead.
const BACK_DAYS: u64 = 37;
const AHEAD_DAYS: u64 = 9;

/// Whose clock and calendar: a named time zone, or the server's own.
#[derive(Clone)]
pub enum Place {
    Named(Zone),
    Server,
}

impl Place {
    fn offset_ms(&self, ms: i64) -> i64 {
        match self {
            Self::Named(zone) => zone.offset_ms(ms),
            Self::Server => {
                let at = DateTime::<Utc>::from_timestamp_millis(ms).unwrap_or_default().naive_utc();
                i64::from(Local.offset_from_utc_datetime(&at).fix().local_minus_utc()) * 1000
            }
        }
    }

    fn local(&self, ms: i64) -> NaiveDateTime {
        DateTime::<Utc>::from_timestamp_millis(ms + self.offset_ms(ms)).unwrap_or_default().naive_utc()
    }

    pub fn date(&self, ms: i64) -> NaiveDate {
        self.local(ms).date()
    }

    /// The first instant of a local day, also where the clocks skip or repeat midnight.
    pub fn day_start(&self, date: NaiveDate) -> i64 {
        let wall = date.and_time(chrono::NaiveTime::MIN).and_utc().timestamp_millis();
        let mut at = (wall - self.offset_ms(wall)).div_euclid(SLOT_MS) * SLOT_MS;
        while self.date(at) < date {
            at += SLOT_MS;
        }
        while self.date(at - SLOT_MS) >= date {
            at -= SLOT_MS;
        }
        at
    }

    /// The hours of a local day in order: 23 or 25 when the clocks change.
    pub fn hours(&self, date: NaiveDate) -> Vec<Hour> {
        let (mut at, end) = (self.day_start(date), self.day_start(date + Days::new(1)));
        let mut hours: Vec<Hour> = Vec::with_capacity(25);
        let mut offset = 0;
        while at < end {
            let (now, hour) = (self.offset_ms(at), self.local(at).hour() as usize);
            match hours.last_mut().filter(|h| h.hour == hour && now == offset) {
                Some(last) => last.end = at + SLOT_MS,
                None => hours.push(Hour { at, end: at + SLOT_MS, hour }),
            }
            offset = now;
            at += SLOT_MS;
        }
        hours
    }
}

/// An hour of a local day, by when it starts and ends and what the clock says.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hour {
    pub at: i64,
    pub end: i64,
    pub hour: usize,
}

impl Hour {
    /// How much of an hour it is (a clock can change by half an hour).
    pub fn length(&self) -> f64 {
        (self.end - self.at) as f64 / 3_600_000.0
    }
}

/// Usual cost by weekday (Monday first) and hour.
pub type Table = [[f64; 24]; 7];

pub fn weekday(date: NaiveDate) -> usize {
    date.weekday().num_days_from_monday() as usize
}

/// One past day: which hours of the clock it had, usually each one once.
pub struct Day {
    pub weekday: usize,
    hours: [f64; 24],
}

/// The past days' cost of one provider, client or everything.
pub struct Series {
    /// Its first day with any use, and the hour that day it began. Everything after
    /// counts, days without use too.
    first: usize,
    first_hour: usize,
    /// Cost per day and hour.
    pub days: Vec<[f64; 24]>,
    pub usual: Table,
}

impl Series {
    fn new(calendar: &[Day], days: Vec<[f64; 24]>) -> Self {
        let used = |d: &[f64; 24]| d.iter().position(|cost| *cost > 0.0);
        let (mut first, mut first_hour) =
            days.iter().enumerate().find_map(|(i, d)| Some((i, used(d)?))).unwrap_or((days.len(), 0));
        // Use before the days looked at: the first of them is a whole day.
        if first == 0 {
            first_hour = 0;
        }
        // One busy day doesn't make a habit: something newer than the needed days counts
        // the days before it as unused.
        let latest = days.len().saturating_sub(NEEDED_DAYS);
        if first > latest {
            (first, first_hour) = (latest, 0);
        }
        let mut series = Self { first, first_hour, days, usual: [[0.0; 24]; 7] };
        series.usual = series.usual_since(calendar, first, first_hour);
        series
    }

    fn usual_since(&self, calendar: &[Day], first: usize, first_hour: usize) -> Table {
        let mut table = [[0.0; 24]; 7];
        for (weekday, hours) in table.iter_mut().enumerate() {
            let same = same_days(calendar, first, weekday);
            let alike = alike_days(calendar, first, weekday);
            for (hour, usual) in hours.iter_mut().enumerate() {
                let average = |days: &[usize]| {
                    let counted = || days.iter().filter(|d| **d > first || hour >= first_hour);
                    let hours: f64 = counted().map(|d| calendar[*d].hours[hour]).sum();
                    let cost: f64 = counted().map(|d| self.days[*d][hour]).sum();
                    (
                        counted().filter(|d| calendar[**d].hours[hour] > 0.0).count(),
                        if hours > 0.0 { cost / hours } else { 0.0 },
                    )
                };
                let (n, own) = average(&same);
                *usual = match n {
                    0 => average(&alike).1,
                    1 => (own + average(&alike).1) / 2.0,
                    _ => own,
                };
            }
        }
        table
    }
}

/// The last days of this weekday.
fn same_days(calendar: &[Day], first: usize, weekday: usize) -> Vec<usize> {
    let same = (first..calendar.len()).rev().filter(|d| calendar[*d].weekday == weekday);
    same.take(SAME_WEEKDAYS).collect()
}

/// Every weekday for a weekday, every weekend day for one of those; every day without any.
fn alike_days(calendar: &[Day], first: usize, weekday: usize) -> Vec<usize> {
    let alike: Vec<usize> = (first..calendar.len()).filter(|d| (calendar[*d].weekday >= 5) == (weekday >= 5)).collect();
    if alike.is_empty() { (first..calendar.len()).collect() } else { alike }
}

/// Usual activity as a running total over time, so any two moments' difference is a lookup.
pub struct Curve {
    start: i64,
    /// Before each slot; one more than there are slots.
    total: Vec<f64>,
}

impl Curve {
    fn new(slots: &[(usize, usize)], start: i64, usual: &Table) -> Self {
        let even = EVENLY * usual.iter().flatten().sum::<f64>() / (7.0 * 24.0);
        let mut total = Vec::with_capacity(slots.len() + 1);
        let mut sum = 0.0;
        total.push(sum);
        for (weekday, hour) in slots {
            sum += ((1.0 - EVENLY) * usual[*weekday][*hour] + even) / SLOTS;
            total.push(sum);
        }
        Self { start, total }
    }

    fn at(&self, ms: i64) -> f64 {
        let slots = ((ms - self.start) as f64 / SLOT_MS as f64).clamp(0.0, (self.total.len() - 1) as f64);
        let i = (slots as usize).min(self.total.len().saturating_sub(2));
        self.total[i] + (self.total[i + 1] - self.total[i]) * (slots - i as f64)
    }

    /// Usual activity from `a` to `b`; none when `b` isn't later.
    pub fn between(&self, a: i64, b: i64) -> f64 {
        (self.at(b) - self.at(a)).max(0.0)
    }

    /// When `amount` of usual activity has passed after `from`.
    pub fn after(&self, from: i64, amount: f64) -> i64 {
        let target = self.at(from) + amount;
        let i = self.total.partition_point(|t| *t < target).clamp(1, self.total.len() - 1);
        let (low, high) = (self.total[i - 1], self.total[i]);
        let part = if high > low { ((target - low) / (high - low)).clamp(0.0, 1.0) } else { 0.0 };
        (self.start + ((i as i64 - 1) as f64 * SLOT_MS as f64 + part * SLOT_MS as f64) as i64).max(from)
    }

    pub fn covers(&self, a: i64, b: i64) -> bool {
        a >= self.start && b <= self.start + (self.total.len() as i64 - 1) * SLOT_MS
    }
}

/// The past as seen from one local day.
pub struct Past {
    pub today: NaiveDate,
    pub calendar: Vec<Day>,
    pub total: Series,
    pub clients: HashMap<String, Series>,
    /// Usual activity of everything, and of each provider with enough history of its own.
    everything: Curve,
    providers: HashMap<String, Curve>,
    /// Spent this month before today, by everyone and by each named client.
    pub month: i64,
    pub month_clients: HashMap<String, i64>,
}

pub fn month_start(today: NaiveDate) -> NaiveDate {
    today.with_day(1).unwrap_or(today)
}

pub fn month_end(today: NaiveDate) -> NaiveDate {
    month_start(today) + chrono::Months::new(1)
}

/// The usage a [`Past`] of this day needs, in ms: the days it averages and the month so far.
pub fn past_range(place: &Place, today: NaiveDate) -> (i64, i64) {
    let first = (today - Days::new(HISTORY_DAYS as u64)).min(month_start(today));
    (place.day_start(first), place.day_start(today))
}

impl Past {
    pub fn build(place: &Place, today: NaiveDate, spent: &Spent, named: &BTreeSet<String>) -> Self {
        let empty = || vec![[0.0; 24]; HISTORY_DAYS];
        let (from, until) = past_range(place, today);
        let month_from = place.day_start(month_start(today));
        // Which past day and hour each slot is, from the first day that is averaged.
        let first = today - Days::new(HISTORY_DAYS as u64);
        let start = place.day_start(first);
        let mut calendar = Vec::with_capacity(HISTORY_DAYS);
        let mut slots: Vec<(usize, usize)> = Vec::with_capacity(HISTORY_DAYS * 96);
        for (i, date) in first.iter_days().take(HISTORY_DAYS).enumerate() {
            let mut day = Day { weekday: weekday(date), hours: [0.0; 24] };
            for h in place.hours(date) {
                day.hours[h.hour] += h.length();
                slots.extend((h.at..h.end).step_by(SLOT_MS as usize).map(|_| (i, h.hour)));
            }
            calendar.push(day);
        }
        let (mut total, mut month) = (empty(), 0_i64);
        let mut providers: HashMap<String, Vec<[f64; 24]>> = HashMap::new();
        let mut clients: HashMap<String, Vec<[f64; 24]>> = HashMap::new();
        let mut month_clients: HashMap<String, i64> = HashMap::new();
        for row in spent.rows.iter().filter(|r| (from..until).contains(&r.at)) {
            let client = spent.name(row.client).filter(|c| named.contains(*c));
            if row.at >= month_from {
                month = month.saturating_add(row.nanos);
                if let Some(client) = client {
                    let sum = entry(&mut month_clients, client, || 0);
                    *sum = sum.saturating_add(row.nanos);
                }
            }
            if row.at < start {
                continue;
            }
            let Some((day, hour)) = slots.get(((row.at - start) / SLOT_MS) as usize).copied() else { continue };
            let cost = row.nanos.max(0) as f64;
            total[day][hour] += cost;
            if let Some(provider) = spent.name(row.provider) {
                entry(&mut providers, provider, empty)[day][hour] += cost;
            }
            if let Some(client) = client {
                entry(&mut clients, client, empty)[day][hour] += cost;
            }
        }
        // The days a quota window, or the finished ones before it, can lie in.
        let grid_from = today - Days::new(BACK_DAYS);
        let mut grid = Vec::with_capacity((BACK_DAYS + AHEAD_DAYS) as usize * 96);
        for date in grid_from.iter_days().take((BACK_DAYS + AHEAD_DAYS) as usize) {
            for h in place.hours(date) {
                grid.extend((h.at..h.end).step_by(SLOT_MS as usize).map(|_| (weekday(date), h.hour)));
            }
        }
        let grid_start = place.day_start(grid_from);
        let total = Series::new(&calendar, total);
        let everything = Curve::new(&grid, grid_start, &total.usual);
        let providers = providers
            .into_iter()
            .filter_map(|(name, days)| {
                let first = days.iter().position(|d| d.iter().any(|c| *c > 0.0))?;
                let series = Series::new(&calendar, days);
                let enough = calendar.len() - first >= NEEDED_DAYS;
                enough.then(|| (name, Curve::new(&grid, grid_start, &series.usual)))
            })
            .collect();
        let clients = clients.into_iter().map(|(name, days)| (name, Series::new(&calendar, days))).collect();
        Self { today, calendar, total, clients, everything, providers, month, month_clients }
    }

    /// Whole days of history, up to 28. The day use began counts when it began at midnight.
    pub fn history_days(&self) -> usize {
        let hours = |d: &[f64; 24]| d.iter().position(|cost| *cost > 0.0);
        match self.total.days.iter().enumerate().find_map(|(i, d)| Some((i, hours(d)?))) {
            None => 0,
            Some((0, _)) => self.total.days.len(),
            Some((first, hour)) => self.total.days.len() - first - usize::from(hour > 0),
        }
    }

    pub fn ready(&self) -> bool {
        self.history_days() >= NEEDED_DAYS
    }

    /// When the provider is usually used, whichever account serves it; everything's use
    /// when it has too little history.
    pub fn activity(&self, provider: &str) -> &Curve {
        self.providers.get(provider).unwrap_or(&self.everything)
    }

    /// A client's usual use counted over the same days as everyone's, to take it out of them.
    pub fn usual_within_total(&self, client: &Series) -> Table {
        client.usual_since(&self.calendar, self.total.first, self.total.first_hour)
    }

    /// The past days a forecast of this weekday is compared with.
    pub fn days_like(&self, weekday: usize) -> Vec<usize> {
        let mut days = same_days(&self.calendar, self.total.first, weekday);
        if days.len() < 2 {
            days.extend(alike_days(&self.calendar, self.total.first, weekday));
        }
        days
    }

    /// What a past day used in one hour of the clock; None when it had no such hour, or
    /// use had yet to begin.
    pub fn used(&self, series: &Series, day: usize, hour: usize) -> Option<f64> {
        let began = day > self.total.first || hour >= self.total.first_hour;
        let length = self.calendar[day].hours[hour];
        (began && length > 0.0).then(|| series.days[day][hour] / length)
    }

    /// The last whole weeks' totals, up to four.
    pub fn weeks(&self) -> Vec<f64> {
        let first = self.total.first + usize::from(self.total.first_hour > 0);
        let days = self.total.days.get(first..).unwrap_or_default();
        days.rchunks_exact(7).map(|week| week.iter().flatten().sum()).collect()
    }
}

/// `entry` that makes an owned key only for a name it hasn't seen.
fn entry<'a, T>(map: &'a mut HashMap<String, T>, key: &str, new: impl FnOnce() -> T) -> &'a mut T {
    if !map.contains_key(key) {
        map.insert(key.to_string(), new());
    }
    map.get_mut(key).expect("just added")
}
