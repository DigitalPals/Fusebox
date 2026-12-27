//! What each subscription limit likely has left when it resets, or when it runs out.
//!
//! How much comes from the window itself, when comes from habit: `rate` is points of the
//! window per dollar of usual activity (see [`Curve`]), so use outside Fusebox and
//! routing that moves work between accounts are in it, and quiet nights and weekends are
//! too. Early in a window its own rate says little; the windows before it fill in.

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};

use super::shape::Curve;
use crate::attribution::{SAME_RESET_SECONDS, Share, length};
use crate::quota::Window;

/// The windows before count as much as this one once a quarter of its usual activity has passed.
const BEFORE: f64 = 0.25;
/// Without windows before it, this much of a window has to have passed.
const NEEDED: f64 = 0.1;
/// Finished windows that used less than this say nothing: never started, or not read.
const UNUSED: f64 = 0.5;

/// One account's limits, as far as a forecast needs them.
#[derive(Debug, Clone, Default)]
pub struct Subject {
    pub id: String,
    /// The provider's name in usage records.
    pub provider: &'static str,
    /// Enabled, signed in and not on hold.
    pub serving: bool,
    pub windows: Vec<Window>,
    pub current: Vec<Seen>,
    /// Finished windows, newest first.
    pub previous: Vec<Seen>,
}

/// What attribution kept of a window: its readings, or how a finished one ended.
#[derive(Debug, Clone)]
pub struct Seen {
    name: String,
    model: Option<String>,
    resets_at: Option<DateTime<Utc>>,
    used: f64,
    readings: Vec<(i64, f64)>,
}

impl From<&Share> for Seen {
    fn from(s: &Share) -> Self {
        Self {
            name: s.name.clone(),
            model: s.model.clone(),
            resets_at: s.resets_at,
            used: s.used,
            readings: s.readings.clone(),
        }
    }
}

impl Seen {
    fn same(&self, w: &Window) -> bool {
        self.name == w.name && self.model == w.model
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub name: String,
    pub model: Option<String>,
    pub resets_at: DateTime<Utc>,
    pub used: f64,
    pub left: f64,
    pub low: f64,
    pub high: f64,
    pub out_at: Option<DateTime<Utc>>,
    /// Use from now to the reset, or to when it runs out: (ms, percent).
    pub ahead: Vec<(i64, f64)>,
    pub readings: Vec<(i64, f64)>,
}

fn short(points: f64) -> f64 {
    (points.clamp(0.0, 100.0) * 100.0).round() / 100.0
}

impl Limit {
    pub fn json(&self) -> Value {
        json!({
            "name": self.name,
            "model": self.model,
            "resets_at": self.resets_at.to_rfc3339(),
            "used": short(self.used),
            "left_at_reset": short(self.left),
            "low": short(self.low),
            "high": short(self.high),
            "out_at": self.out_at.map(|t| t.to_rfc3339()),
            "ahead": self.ahead.iter().map(|(at, used)| json!([at, short(*used)])).collect::<Vec<_>>(),
            "readings": self.readings.iter().map(|(at, used)| json!([at, short(*used)])).collect::<Vec<_>>(),
        })
    }
}

/// The forecast of every window of an account that can have one.
pub fn limits(subject: &Subject, curve: &Curve, now: DateTime<Utc>) -> Vec<Limit> {
    if !subject.serving {
        return Vec::new();
    }
    subject.windows.iter().filter_map(|w| limit(subject, w, curve, now)).collect()
}

fn limit(subject: &Subject, w: &Window, curve: &Curve, now: DateTime<Utc>) -> Option<Limit> {
    let resets_at = w.resets_at.filter(|r| *r > now)?;
    let length = length(&w.name)?;
    if !w.used.is_finite() || w.used >= 100.0 {
        return None;
    }
    let used = w.used.max(0.0);
    let start = resets_at - length;
    // Codex gives an unused window a reset one whole window ahead, at every reading.
    if used <= 0.0 && start > now - Duration::seconds(SAME_RESET_SECONDS) {
        return None;
    }
    let (from, at, reset) = (start.min(now).timestamp_millis(), now.timestamp_millis(), resets_at.timestamp_millis());
    if !curve.covers(from, reset) {
        return None;
    }
    let (passed, whole) = (curve.between(from, at), curve.between(from, reset));
    if whole <= 0.0 {
        return None;
    }
    let before = before(subject, w, curve, length, whole);
    if before.is_empty() && passed < NEEDED * whole {
        return None;
    }
    let own = if passed > 0.0 { used / passed } else { 0.0 };
    let weight = if before.is_empty() { 1.0 } else { passed / (passed + BEFORE * whole) };
    let mix = |other: f64| weight * own + (1.0 - weight) * other;
    let (points, activity) = before.iter().fold((0.0, 0.0), |(p, a), (used, passed)| (p + used, a + passed));
    let rate = if activity > 0.0 { mix(points / activity) } else { own };
    // How far off it may be: at least half early in a window and a fifth at its end, or as
    // far as the windows before it were apart.
    let band = 0.5 - 0.3 * passed / whole;
    let rates = || before.iter().map(|(used, passed)| used / passed);
    let slow = (rate * (1.0 - band)).min(rates().map(mix).fold(f64::INFINITY, f64::min));
    let fast = (rate * (1.0 + band)).max(rates().map(mix).fold(0.0, f64::max));

    // While another limit of the whole account is used up, nothing uses this one.
    let resumes = subject
        .windows
        .iter()
        .filter(|o| o.model.is_none() && o.used >= 100.0)
        .filter_map(|o| o.resets_at)
        .map(|r| r.timestamp_millis())
        .fold(at, i64::max)
        .min(reset);
    let rest = curve.between(resumes, reset);
    let left = |rate: f64| (100.0 - used - rate * rest).clamp(0.0, 100.0);
    let out = (rate > 0.0 && used + rate * rest >= 100.0)
        .then(|| curve.after(resumes, (100.0 - used) / rate))
        .filter(|out| *out < reset);

    let step = if length <= Duration::days(1) { 15 * 60_000 } else { 3_600_000 };
    let end = out.unwrap_or(reset);
    let mut ahead: Vec<(i64, f64)> =
        (at..end).step_by(step).map(|t| (t, (used + rate * curve.between(resumes, t)).min(100.0))).collect();
    ahead.push((end, if out.is_some() { 100.0 } else { 100.0 - left(rate) }));
    let same_reset =
        |s: &&Seen| s.same(w) && s.resets_at.is_none_or(|r| (r - resets_at).num_seconds().abs() < SAME_RESET_SECONDS);
    Some(Limit {
        name: w.name.clone(),
        model: w.model.clone(),
        resets_at,
        used,
        left: if out.is_some() { 0.0 } else { left(rate) },
        low: left(fast),
        high: left(slow),
        out_at: out.and_then(DateTime::from_timestamp_millis),
        ahead,
        readings: subject.current.iter().find(same_reset).map(|s| s.readings.clone()).unwrap_or_default(),
    })
}

/// How much each earlier window used, and the usual activity until then: to its end, or
/// to when it was used up.
fn before(subject: &Subject, w: &Window, curve: &Curve, length: Duration, whole: f64) -> Vec<(f64, f64)> {
    let ended = subject.previous.iter().filter(|s| s.same(w) && s.used.is_finite() && s.used >= UNUSED);
    ended
        .filter_map(|s| {
            let resets = s.resets_at?;
            let start = (resets - length).timestamp_millis();
            let end = s.readings.last().map_or(resets.timestamp_millis(), |(at, _)| *at);
            let passed = curve.covers(start, end).then(|| curve.between(start, end))?;
            // One a banked reset cleared at its start says as little as one just begun.
            (passed >= NEEDED * whole).then_some((s.used.min(100.0), passed))
        })
        .collect()
}
