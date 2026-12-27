use chrono::{NaiveDate, TimeDelta};

use super::shape::Kind;
use super::spend::Outlook;
use super::*;
use crate::attribution::Attribution;
use crate::quota::Window;
use crate::usage::store::Spent;

const HOUR: i64 = 3_600_000;

fn date(s: &str) -> NaiveDate {
    s.parse().unwrap()
}

fn ms(s: &str) -> i64 {
    DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
}

fn time(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().to_utc()
}

fn place(zone: &str) -> Place {
    Place::Named(Zone::parse(zone).unwrap())
}

/// Use in every hour of the days from `first` up to `last`: `cost(date, hour)`.
fn habit(place: &Place, first: &str, last: &str, client: &str, cost: impl Fn(NaiveDate, usize) -> i64) -> Spent {
    let mut spent = Spent::default();
    add(&mut spent, place, first, last, client, cost);
    spent
}

fn add(
    spent: &mut Spent,
    place: &Place,
    first: &str,
    last: &str,
    client: &str,
    cost: impl Fn(NaiveDate, usize) -> i64,
) {
    for day in date(first).iter_days().take_while(|d| *d < date(last)) {
        for h in place.hours(day) {
            let nanos = cost(day, h.hour);
            if nanos != 0 {
                spent.push(h.at, Some("anthropic"), Some(client), nanos);
            }
        }
    }
}

fn past(place: &Place, today: &str, spent: &Spent) -> Past {
    let named = ["laptop", "agent"].map(String::from).into();
    Past::build(place, date(today), spent, &named)
}

fn weekend(d: NaiveDate) -> bool {
    Kind::of(d) == Kind::Weekend
}

/// What is usual at an hour of a work day and of a weekend day.
fn usual(series: &shape::Series, hour: usize) -> (f64, f64) {
    (series.usual.of(Kind::Work)[hour], series.usual.of(Kind::Weekend)[hour])
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1.0)
}

// ------------------------------------------------------------------------ shape

#[test]
fn local_days_have_23_24_or_25_hours() {
    let ams = place("Europe/Amsterdam");
    assert_eq!(ams.hours(date("2026-12-16")).len(), 24);
    let spring = ams.hours(date("2026-03-29"));
    assert_eq!(spring.len(), 23);
    assert_eq!(spring.iter().map(|h| h.hour).take(4).collect::<Vec<_>>(), [0, 1, 3, 4]);
    let autumn = ams.hours(date("2026-10-25"));
    assert_eq!(autumn.len(), 25);
    assert_eq!(autumn.iter().map(|h| h.hour).take(5).collect::<Vec<_>>(), [0, 1, 2, 2, 3]);
    assert_eq!(autumn[3].at - autumn[2].at, HOUR);
    // Havana's clocks skip midnight itself: the day starts at 01:00.
    let havana = place("America/Havana").hours(date("2026-03-08"));
    assert_eq!((havana.len(), havana[0].hour), (23, 1));
    // Lord Howe's go back half an hour, so one hour is shown one and a half times.
    let howe = place("Australia/Lord_Howe").hours(date("2026-04-05"));
    assert!(close(howe.iter().map(|h| h.length()).sum(), 24.5), "{howe:?}");
    for zone in ["Asia/Kathmandu", "America/St_Johns", "Pacific/Kiritimati"] {
        assert_eq!(place(zone).hours(date("2026-12-16")).len(), 24, "{zone}");
    }
    let server = Place::Server.hours(date("2026-12-16"));
    assert_eq!((server.len(), server[0].hour), (24, 0));
}

#[test]
fn an_even_habit_stays_even_across_a_clock_change() {
    // 1 to 28 October... 5 November looks back over the night with 25 hours.
    for (today, first) in [("2026-11-05", "2026-10-01"), ("2026-04-08", "2026-03-01")] {
        let ams = place("Europe/Amsterdam");
        let p = past(&ams, today, &habit(&ams, first, today, "laptop", |_, _| 100));
        assert_eq!(p.history_days(), 28);
        for kind in [Kind::Work, Kind::Weekend] {
            let hours = p.total.usual.of(kind);
            assert!(hours.iter().all(|h| close(*h, 100.0)), "{today}, {kind:?}: {hours:?}");
        }
    }
}

#[test]
fn usual_is_the_average_of_the_last_seven_days_of_a_kind_with_unused_ones() {
    let utc = place("UTC");
    // Wednesday the 16th: the seven work days before it are the 7th to 11th, 14th and 15th.
    let cost = |d: NaiveDate, hour: usize| match (d.to_string().as_str(), hour) {
        ("2026-12-04", 9) => 90_000,
        ("2026-12-07", 9) => 300,
        ("2026-12-15", 9) => 400,
        // Seven weekend days go back to 22 November.
        ("2026-11-21", 9) => 90_000,
        ("2026-11-22", 9) => 70,
        _ => 0,
    };
    let mut spent = habit(&utc, "2026-11-01", "2026-12-16", "laptop", cost);
    spent.push(ms("2026-11-18T00:00:00Z"), Some("anthropic"), Some("laptop"), 1);
    let p = past(&utc, "2026-12-16", &spent);
    let (work, weekend) = usual(&p.total, 9);
    assert!(close(work, 100.0) && close(weekend, 10.0), "{work} {weekend}");
    assert_eq!(usual(&p.total, 10), (0.0, 0.0));
    // Today never counts toward its own usual.
    add(&mut spent, &utc, "2026-12-16", "2026-12-17", "laptop", |_, _| 50_000);
    assert!(close(usual(&past(&utc, "2026-12-16", &spent).total, 9).0, 100.0));
}

#[test]
fn a_kind_seen_less_than_three_times_uses_the_last_seven_days_of_any_kind() {
    let utc = place("UTC");
    let cost = |d: NaiveDate, _| if weekend(d) { 30 } else { 100 };
    // Ten days with one weekend: its own two days don't say enough.
    let p = past(&utc, "2026-12-16", &habit(&utc, "2026-12-06", "2026-12-16", "laptop", cost));
    assert_eq!(p.history_days(), 10);
    let (work, rest) = usual(&p.total, 9);
    assert!(close(work, 100.0) && close(rest, 30.0), "three weekend days: {work} {rest}");
    let p = past(&utc, "2026-12-16", &habit(&utc, "2026-12-07", "2026-12-16", "laptop", cost));
    let (work, rest) = usual(&p.total, 9);
    assert!(close(work, 100.0) && close(rest, 80.0), "five of the last seven were work days: {work} {rest}");
}

#[test]
fn history_starts_at_the_first_use_and_needs_three_whole_days() {
    let utc = place("UTC");
    let from_ten = |d: NaiveDate, hour: usize| if d == date("2026-12-12") && hour < 10 { 0 } else { 100 };
    let days = |today: &str| past(&utc, today, &habit(&utc, "2026-12-12", today, "laptop", from_ten));
    let early = days("2026-12-15");
    assert_eq!((early.history_days(), early.ready()), (2, false), "the first day began at ten");
    let p = days("2026-12-16");
    assert_eq!((p.history_days(), p.ready()), (3, true));
    // Its morning isn't counted as unused.
    assert_eq!(usual(&p.total, 9), (100.0, 100.0));
    let none = past(&utc, "2026-12-16", &Spent::default());
    assert_eq!((none.history_days(), none.ready()), (0, false));
}

#[test]
fn one_busy_day_is_not_a_habit() {
    let utc = place("UTC");
    let mut spent = habit(&utc, "2026-11-01", "2026-12-16", "laptop", |_, _| 100);
    add(&mut spent, &utc, "2026-12-15", "2026-12-16", "agent", |_, _| 900);
    let p = past(&utc, "2026-12-16", &spent);
    // Its last three days count, two of them without it.
    let (work, weekend) = usual(&p.clients["agent"], 9);
    assert!(close(work, 300.0) && close(weekend, 300.0), "{work} {weekend}");
}

// ------------------------------------------------------------------------ spend

fn ahead(place: &Place, today: &str, spent: &Spent, now: &str, budgets: &[Budget]) -> Outlook {
    outlook(&past(place, today, spent), place, spent, budgets, ms(now))
}

fn client(id: &str) -> Budget {
    Budget { client: id.into(), renews: i64::MAX, ..Default::default() }
}

#[test]
fn todays_pace_counts_for_more_as_the_day_passes() {
    let utc = place("UTC");
    let until = |hour: usize, per_hour: i64| {
        let mut spent = habit(&utc, "2026-11-01", "2026-12-16", "laptop", |_, _| 100);
        add(&mut spent, &utc, "2026-12-16", "2026-12-17", "laptop", |_, h| if h < hour { per_hour } else { 0 });
        ahead(&utc, "2026-12-16", &spent, &format!("2026-12-16T{hour:02}:00:00Z"), &[]).day
    };
    let usual = until(12, 100);
    assert_eq!((usual.so_far, usual.likely, usual.low, usual.high), (1200, 2400, 2400, 2400));
    // Twice as busy: half the day says so, so the rest goes at one and a half times.
    let busy = until(12, 200);
    assert_eq!((busy.so_far, busy.likely, busy.low, busy.high), (2400, 4200, 3600, 4200));
    // At six it says a quarter, at six in the evening three quarters.
    assert_eq!(until(6, 200).likely, 1200 + 18 * 125);
    assert_eq!(until(18, 200).likely, 3600 + 6 * 175);
    // Ten times counts as three; nothing at all as a third.
    assert_eq!(until(12, 1000).likely, 12_000 + 2400);
    let idle = until(18, 0);
    assert_eq!((idle.so_far, idle.likely, idle.high), (0, 6 * 50, 600));
}

#[test]
fn the_range_is_the_quietest_and_busiest_of_the_days_like_it() {
    let utc = place("UTC");
    // Work days at 100 an hour but for two of the last seven; a busy weekend is another kind.
    let mut spent = habit(&utc, "2026-11-01", "2026-12-16", "laptop", |d, _| match d.to_string().as_str() {
        "2026-12-08" => 50,
        "2026-12-10" => 150,
        "2026-12-04" | "2026-12-12" => 900,
        _ => 100,
    });
    add(&mut spent, &utc, "2026-12-16", "2026-12-17", "laptop", |_, h| if h < 12 { 100 } else { 0 });
    let o = ahead(&utc, "2026-12-16", &spent, "2026-12-16T12:00:00Z", &[]);
    assert_eq!((o.day.low, o.day.likely, o.day.high), (1200 + 600, 2400, 1200 + 1800));
    assert_eq!(o.kind, Kind::Work);
}

#[test]
fn early_in_the_day_a_burst_says_nothing_about_the_day() {
    let utc = place("UTC");
    let mut spent = habit(&utc, "2026-11-01", "2026-12-16", "laptop", |_, h| if h >= 9 { 100 } else { 1 });
    spent.push(ms("2026-12-16T00:10:00Z"), Some("anthropic"), Some("laptop"), 5_000);
    let o = ahead(&utc, "2026-12-16", &spent, "2026-12-16T01:00:00Z", &[]);
    assert_eq!(o.day.likely, 5_000 + 8 + 1500);
}

#[test]
fn hours_add_up_also_when_the_clocks_change_and_mid_hour() {
    let ams = place("Europe/Amsterdam");
    for (today, first, now, hours) in [
        ("2026-10-25", "2026-09-20", "2026-10-25T00:30:00Z", 25),
        ("2026-03-29", "2026-02-20", "2026-03-29T00:30:00Z", 23),
        ("2026-12-16", "2026-11-01", "2026-12-16T11:20:00Z", 24),
    ] {
        let mut spent = habit(&ams, first, today, "laptop", |_, _| 1200);
        spent.push(ams.day_start(date(today)) + 1, Some("anthropic"), None, 777);
        let o = ahead(&ams, today, &spent, now, &[]);
        assert_eq!(o.hours.len(), hours, "{today}");
        assert_eq!(o.usual, 1200 * hours as i64);
        assert_eq!(o.day.likely, 777 + o.hours.iter().map(|h| h.ahead).sum::<i64>());
        assert_eq!(o.hours.iter().map(|h| h.used).sum::<i64>(), 777);
        assert!(o.hours.is_sorted_by(|a, b| a.at < b.at));
        let current = o.hours.iter().find(|h| h.at <= ms(now) && ms(now) < h.at + HOUR).unwrap();
        assert!(current.ahead > 0 && current.ahead < 1200, "{current:?}");
        assert!(o.hours.iter().filter(|h| h.at + HOUR <= ms(now)).all(|h| h.ahead == 0));
    }
}

#[test]
fn the_month_is_what_was_spent_and_the_usual_days_still_to_come() {
    let ams = place("Europe/Amsterdam");
    // 24 a day on weekdays, 240 at weekends; today, Wednesday the 16th, half gone as usual.
    let cost = |d: NaiveDate, _| if weekend(d) { 10 } else { 1 };
    let mut spent = habit(&ams, "2026-11-01", "2026-12-16", "laptop", cost);
    add(&mut spent, &ams, "2026-12-16", "2026-12-17", "laptop", |_, h| i64::from(h < 12));
    let o = ahead(&ams, "2026-12-16", &spent, "2026-12-16T11:00:00Z", &[client("laptop"), client("agent")]);
    // 1 to 15 December: 11 weekdays and 4 weekend days.
    assert_eq!(o.month.so_far, 11 * 24 + 4 * 240 + 12);
    // 17 to 31 December: 11 weekdays and 4 weekend days.
    assert_eq!(o.month.likely, o.month.so_far + 12 + 11 * 24 + 4 * 240);
    assert_eq!((o.month.low, o.month.high), (o.month.likely, o.month.likely), "every week was the same");
    assert_eq!((o.days.len(), o.days[0]), (16, (date("2026-12-16"), 12)));
    assert_eq!(o.days[3], (date("2026-12-19"), 240));
    let laptop = &o.clients["laptop"];
    assert_eq!((laptop.so_far, laptop.likely, laptop.out_at), (o.month.so_far, o.month.likely, None));
    assert_eq!((o.clients["agent"].so_far, o.clients["agent"].likely), (0, 0));
    // On the last day of the month only the rest of today is left.
    let mut spent = habit(&ams, "2026-11-20", "2026-12-31", "laptop", |_, _| 10);
    add(&mut spent, &ams, "2026-12-31", "2027-01-01", "laptop", |_, h| if h < 12 { 10 } else { 0 });
    let o = ahead(&ams, "2026-12-31", &spent, "2026-12-31T11:00:00Z", &[]);
    assert_eq!((o.month.so_far, o.month.likely, o.days.len()), (30 * 240 + 120, 31 * 240, 1));
}

#[test]
fn the_months_range_follows_quiet_and_busy_weeks() {
    let utc = place("UTC");
    // Four weeks at 50, 150, 100 and 100 an hour; the days of a week are alike.
    let cost = |d: NaiveDate, _| match (date("2026-12-15") - d).num_days() / 7 {
        3 => 50,
        2 => 150,
        _ => 100,
    };
    let mut spent = habit(&utc, "2026-11-18", "2026-12-16", "laptop", cost);
    add(&mut spent, &utc, "2026-12-16", "2026-12-17", "laptop", |_, _| 100);
    let o = ahead(&utc, "2026-12-16", &spent, "2026-12-16T23:59:59Z", &[]);
    let later = o.month.likely - o.month.so_far;
    assert!((15 * 2400..16 * 2400).contains(&later), "{:?}", o.month);
    assert!((o.month.low - o.month.so_far - later / 2).abs() <= 20, "{:?}", o.month);
    assert!((o.month.high - o.month.so_far - later * 3 / 2).abs() <= 20, "{:?}", o.month);
}

#[test]
fn a_budget_caps_its_client_and_what_everyone_spends() {
    let utc = place("UTC");
    let mut spent = habit(&utc, "2026-11-01", "2026-12-16", "laptop", |_, _| 100);
    add(&mut spent, &utc, "2026-11-01", "2026-12-16", "agent", |_, _| 50);
    for (id, cost) in [("laptop", 100), ("agent", 50)] {
        add(&mut spent, &utc, "2026-12-16", "2026-12-17", id, move |_, h| if h < 12 { cost } else { 0 });
    }
    let now = "2026-12-16T12:00:00Z";
    let see = |agent: Budget| ahead(&utc, "2026-12-16", &spent, now, &[client("laptop"), agent]);
    let free = see(client("agent"));
    let (so_far, rest) = (15 * 1200 + 600, 600 + 15 * 1200);
    assert_eq!((free.clients["agent"].so_far, free.clients["agent"].likely), (so_far, so_far + rest));

    // 1250 left: twelve hours of today, a whole day later it is gone at one in the morning.
    let limit = Some((so_far + 1250) as f64);
    let capped = see(Budget { limit, ..client("agent") });
    let agent = &capped.clients["agent"];
    assert_eq!((agent.likely, agent.blocked), (so_far + 1250, false));
    assert_eq!(agent.out_at, Some(ms("2026-12-17T13:00:00Z")));
    assert_eq!(free.month.likely - capped.month.likely, rest - 1250, "the month doesn't count what it can't use");
    assert_eq!(free.day, capped.day);
    assert_eq!(capped.days[2].1, 2400);

    // The budget's own count decides, not the dashboard's.
    let counted = see(Budget { limit, counted: Some((so_far + 1200) as f64), ..client("agent") });
    assert_eq!(counted.clients["agent"].out_at, Some(ms("2026-12-16T13:00:00Z")));
    assert_eq!(counted.clients["agent"].likely, so_far + 50);

    // Refused now: it adds nothing, and today's level is that of the others.
    let blocked = see(Budget { limit: Some(1.0), blocked: true, ..client("agent") });
    let agent = &blocked.clients["agent"];
    assert_eq!((agent.likely, agent.out_at, agent.blocked), (so_far, None, true));
    assert_eq!((blocked.day.likely, blocked.day.low, blocked.day.high), (1800 + 1200, 3000, 3000));
    assert_eq!(blocked.month.likely - blocked.month.so_far, 1200 + 15 * 2400);

    // A budget that lasts has no such moment.
    let lasts = see(Budget { limit: Some(1e9), ..client("agent") });
    assert_eq!((lasts.clients["agent"].out_at, lasts.month.likely), (None, free.month.likely));

    // A server whose month ends a day earlier: the budget starts over then.
    let renews = ms("2026-12-31T00:00:00Z");
    let again = see(Budget { limit: Some(100_000.0), blocked: true, renews, ..client("agent") });
    assert_eq!(again.clients["agent"].likely, so_far + 1200);
    assert_eq!(again.month.likely - blocked.month.likely, 1200);
}

#[test]
fn an_hour_the_budget_renews_in_counts_from_then() {
    // In Kathmandu the server's month (UTC) ends at a quarter to six on 1 January.
    let kathmandu = place("Asia/Kathmandu");
    let spent = habit(&kathmandu, "2026-12-01", "2027-01-01", "agent", |_, _| 100_000);
    let now = "2026-12-31T20:15:00Z";
    let renews = ms("2027-01-01T00:00:00Z");
    let agent = Budget { limit: Some(1e12), blocked: true, renews, ..client("agent") };
    let o = ahead(&kathmandu, "2027-01-01", &spent, now, &[agent]);
    let hours: Vec<i64> = o.hours.iter().map(|h| h.ahead).collect();
    assert_eq!((o.hours.len(), hours[4]), (24, 0), "refused until then");
    assert!(hours[6] > 0 && (hours[5] * 4 - hours[6]).abs() <= 4, "a quarter of the hour is left: {hours:?}");
    assert_eq!(o.day.likely, o.day.so_far + hours.iter().sum::<i64>());
    // Its own forecast has the same hours: a quarter, eighteen, and thirty days.
    let whole = o.clients["agent"].likely - 30 * 24 * 100_000;
    assert!((whole - hours.iter().sum::<i64>()).abs() <= 24, "{whole} {hours:?}");

    // Used up again within the hour it renewed in: a budget of a fifth of an hour's use.
    let small = Budget { limit: Some(1_000.0), blocked: true, renews, ..client("agent") };
    let o = ahead(&kathmandu, "2027-01-01", &spent, now, &[small]);
    assert_eq!(o.clients["agent"].likely, 1_000);
    let out = o.clients["agent"].out_at.unwrap();
    assert!(out > renews && out < renews + 15 * 60_000, "{out}");
    assert!((o.month.likely - 1_000).abs() <= 2, "{:?}", o.month);
}

#[test]
fn a_zero_or_odd_past_never_gives_odd_numbers() {
    let utc = place("UTC");
    let mut spent = habit(&utc, "2026-11-01", "2026-11-25", "laptop", |_, _| 100);
    spent.push(ms("2026-12-15T10:00:00Z"), None, None, -5);
    for now in ["2026-12-16T00:00:00Z", "2026-12-16T12:34:56Z", "2026-12-16T23:59:59Z"] {
        for b in [Some(0.0), Some(-1.0), Some(f64::NAN), None] {
            let o = ahead(&utc, "2026-12-16", &spent, now, &[Budget { limit: b, ..client("laptop") }]);
            for r in [&o.day, &o.month] {
                assert!(r.so_far <= r.likely && r.low <= r.likely && r.likely <= r.high, "{now} {b:?}: {r:?}");
            }
            assert!(o.hours.iter().all(|h| h.ahead >= 0 && h.usual >= 0));
            assert!(o.clients["laptop"].likely >= o.clients["laptop"].so_far);
        }
    }
}

// ----------------------------------------------------------------------- limits

/// Wednesday noon, with even use day and night unless said otherwise.
const NOW: &str = "2026-12-16T12:00:00Z";

fn window(name: &str, used: f64, hours: i64) -> Window {
    Window { name: name.into(), used, resets_at: Some(time(NOW) + TimeDelta::hours(hours)), model: None }
}

fn subject(windows: Vec<Window>) -> Subject {
    let windows = windows.into_iter().map(|w| (w, Vec::new())).collect();
    Subject { id: "a".into(), provider: "anthropic", serving: true, windows, ..Default::default() }
}

fn even() -> Past {
    let utc = place("UTC");
    past(&utc, "2026-12-16", &habit(&utc, "2026-11-01", "2026-12-16", "laptop", |_, _| 100))
}

fn see(s: &Subject, past: &Past) -> Vec<Limit> {
    let list = limits::limits(s, past.activity(s.provider), time(NOW));
    for l in &list {
        assert!((0.0..=100.0).contains(&l.left) && l.low <= l.left && l.left <= l.high, "{l:?}");
        assert!(l.high <= 100.0 && l.low >= 0.0);
        assert_eq!(l.ahead[0], (time(NOW).timestamp_millis(), l.used));
        assert!(l.ahead.is_sorted_by(|a, b| a.0 < b.0 && a.1 <= b.1), "{l:?}");
        assert!(l.ahead.iter().all(|(_, used)| used.is_finite() && *used <= 100.0));
    }
    list
}

#[test]
fn a_limit_that_lasts_says_how_much_is_left() {
    // Half the week gone and 30% used: 60% at the reset.
    let [l] = &see(&subject(vec![window("week", 30.0, 84)]), &even())[..] else { panic!("one limit") };
    assert!((l.left - 40.0).abs() < 1e-6, "{l:?}");
    assert_eq!(l.out_at, None);
    // 35% either way of the 30 still to come.
    assert!((l.low - 29.5).abs() < 1e-6 && (l.high - 50.5).abs() < 1e-6, "{l:?}");
    assert_eq!(l.ahead.len(), 85, "hourly, and the reset");
    assert!((l.ahead[84].1 - 60.0).abs() < 1e-6 && (l.ahead[42].1 - 45.0).abs() < 1e-6);
    // A 5-hour window goes by quarters of an hour.
    let [l] = &see(&subject(vec![window("5h", 30.0, 2)]), &even())[..] else { panic!("one limit") };
    assert!((l.left - 50.0).abs() < 1e-6 && l.ahead.len() == 9, "{l:?}");
}

#[test]
fn a_limit_that_runs_out_says_when() {
    let [l] = &see(&subject(vec![window("week", 80.0, 84)]), &even())[..] else { panic!("one limit") };
    // 80 in 84 hours: the last 20 in 21.
    let out = l.out_at.unwrap();
    assert!((out - (time(NOW) + TimeDelta::hours(21))).num_seconds().abs() <= 1, "{out}");
    assert_eq!((l.left, l.low), (0.0, 0.0));
    assert_eq!(l.ahead.last(), Some(&(out.timestamp_millis(), 100.0)));
}

#[test]
fn quiet_hours_dont_use_a_limit() {
    // Only used from nine to five on weekdays, but for a tenth spread evenly.
    let utc = place("UTC");
    let office = |d: NaiveDate, h: usize| if !weekend(d) && (9..17).contains(&h) { 100 } else { 0 };
    let p = past(&utc, "2026-12-16", &habit(&utc, "2026-11-01", "2026-12-16", "laptop", office));
    // The week resets Monday at midnight: of its forty hours, nineteen are gone.
    let [l] = &see(&subject(vec![window("week", 50.0, 108)]), &p)[..] else { panic!("one limit") };
    let out = l.out_at.unwrap();
    assert_eq!(out.date_naive(), date("2026-12-18"), "{out}");
    assert!((9..17).contains(&chrono::Timelike::hour(&out)), "in office hours: {out}");
    // At an even pace it would have been Saturday night.
    let [flat] = &see(&subject(vec![window("week", 50.0, 108)]), &even())[..] else { panic!("one limit") };
    assert!(flat.out_at.unwrap() > out);
}

#[test]
fn windows_that_cant_be_forecast_are_left_out() {
    let p = even();
    let none = |w: Window| assert!(see(&subject(vec![w.clone()]), &p).is_empty(), "{w:?}");
    none(Window { resets_at: None, ..window("week", 30.0, 0) });
    none(window("week", 100.0, 84));
    none(window("week", 30.0, -1));
    none(window("week", 0.0, 168));
    none(window("week", 5.0, 160)); // eight hours in, and no week before it
    none(window("month", 30.0, 84));
    none(window("week", f64::NAN, 84));
    none(window("999999h", 30.0, 84));
    let off = Subject { serving: false, ..subject(vec![window("week", 30.0, 84)]) };
    assert!(see(&off, &p).is_empty());
    // Opened and hardly used isn't the same as not started.
    assert_eq!(see(&subject(vec![window("week", 0.0, 84)]), &p)[0].left, 100.0);
}

/// Real attribution, so finished windows and readings come from what it keeps.
fn with_history(readings: &[(i64, f64, i64)], now: Window) -> Subject {
    let mut a = Attribution::default();
    for (hour, used, resets) in readings {
        a.reading(&[window("week", *used, *resets)], time(NOW) + TimeDelta::hours(*hour));
    }
    let seen = |list: &[crate::attribution::Share]| list.iter().map(limits::Seen::from).collect();
    Subject { current: seen(&a.current), previous: seen(&a.previous), ..subject(vec![now]) }
}

#[test]
fn the_weeks_before_speak_first_and_this_one_more_and_more() {
    let p = even();
    // Last week used 50%; this one is an hour old with 1% used.
    let s = with_history(&[(-170, 50.0, -167), (-1, 1.0, 167)], window("week", 1.0, 167));
    let [l] = &see(&s, &p)[..] else { panic!("a forecast from last week") };
    assert!((45.0..55.0).contains(&l.left), "{l:?}");
    // By the end its own rate counts four times as much: 80% used an hour before the reset.
    let s = with_history(&[(-170, 50.0, -167), (-1, 80.0, 1)], window("week", 80.0, 1));
    assert!((19.0..20.0).contains(&see(&s, &p)[0].left));
    // A week that was used up halfway counts as twice that fast.
    let fast = with_history(&[(-300, 10.0, -167), (-251, 100.0, -167), (-1, 1.0, 167)], window("week", 1.0, 167));
    let l = &see(&fast, &p)[0];
    assert!(l.out_at.is_some_and(|out| out < time(NOW) + TimeDelta::hours(100)), "{l:?}");
    // Weeks far apart make the range wide; one never used is no evidence.
    let s = with_history(&[(-338, 20.0, -335), (-170, 90.0, -167), (-1, 0.0, 167)], window("week", 1.0, 167));
    let l = &see(&s, &p)[0];
    assert!(l.high > 70.0 && l.low < 15.0, "{l:?}");
    let s = with_history(&[(-170, 0.0, -167), (-1, 1.0, 167)], window("week", 1.0, 167));
    assert!(see(&s, &p).is_empty());
}

#[test]
fn models_have_their_own_weeks_and_readings_come_along() {
    let p = even();
    let fable = Window { model: Some("fable".into()), ..window("week", 60.0, 84) };
    let mut s = with_history(&[(-20, 20.0, 84), (-2, 28.0, 84), (0, 30.0, 84)], window("week", 30.0, 84));
    s.windows.push((fable, Vec::new()));
    let list = see(&s, &p);
    assert_eq!(list.iter().map(|l| l.model.as_deref()).collect::<Vec<_>>(), [None, Some("fable")]);
    assert_eq!(list[0].readings.iter().map(|r| r.1).collect::<Vec<_>>(), [20.0, 28.0, 30.0]);
    assert!(list[1].readings.is_empty() && list[1].out_at.is_some());
    let json = list[0].json();
    assert_eq!(json["left_at_reset"], 40.0);
    assert_eq!(json["readings"][0], json!([time(NOW).timestamp_millis() - 20 * HOUR, 20.0]));
    assert!(json["out_at"].is_null() && json["model"].is_null());
}

#[test]
fn nothing_uses_a_limit_while_the_accounts_other_one_is_used_up() {
    let p = even();
    // The week is out until after the 5-hour window resets.
    let list = see(&subject(vec![window("5h", 60.0, 2), window("week", 100.0, 40)]), &p);
    assert_eq!((list.len(), list[0].left, list[0].out_at), (1, 40.0, None));
    // The 5-hour window comes back in an hour; the week waits that long.
    let list = see(&subject(vec![window("5h", 100.0, 1), window("week", 80.0, 84)]), &p);
    let out = list[0].out_at.unwrap() - time(NOW);
    assert!((out - TimeDelta::hours(22)).num_seconds().abs() <= 1, "{out}");
}

/// An account's own state after these Antigravity readings: hour, then percent used of
/// Gemini's 5 hours and week, and of the Claude and GPT group's.
fn antigravity(used: [f64; 4]) -> Subject {
    let at = |hours: i64| (time(NOW) + TimeDelta::hours(hours)).to_rfc3339();
    let bucket = |id: &str, window: &str, used: f64, resets: i64| json!({ "bucketId": id, "window": window, "remainingFraction": 1.0 - used / 100.0, "resetTime": at(resets) });
    let mut st = crate::accounts::AccountState::default();
    let reading = json!({ "groups": [
        { "displayName": "Gemini Models", "buckets": [
            bucket("gemini-5h", "5h", used[0], 2), bucket("gemini-weekly", "weekly", used[1], 84)] },
        { "displayName": "Claude and GPT models", "buckets": [
            bucket("3p-5h", "5h", used[2], 2), bucket("3p-weekly", "weekly", used[3], 84)] }] });
    crate::quota::usage(&mut st, crate::accounts::Provider::Antigravity, &reading);
    Subject { id: "a".into(), provider: "antigravity", serving: true, ..Subject::of(&st, &[]) }
}

/// When a week likely runs out, in hours from now.
fn out(list: &[Limit], model: Option<&str>) -> i64 {
    let week = list.iter().find(|l| l.name == "week" && l.model.as_deref() == model).unwrap();
    ((week.out_at.unwrap() - time(NOW)).num_minutes() as f64 / 60.0).round() as i64
}

#[test]
fn a_used_up_limit_pauses_only_the_models_it_covers() {
    let p = even();
    let third = Some("Claude & GPT");
    // 80% in half a week: the last 20 take 21 hours, or 23 after a two-hour pause.
    let none = see(&antigravity([10.0, 80.0, 10.0, 80.0]), &p);
    assert_eq!((none.len(), out(&none, None), out(&none, third)), (4, 21, 21));
    let gemini = see(&antigravity([100.0, 80.0, 10.0, 80.0]), &p);
    assert_eq!((out(&gemini, None), out(&gemini, third)), (23, 21), "Gemini's 5 hours pause only Gemini");
    let claude = see(&antigravity([10.0, 80.0, 100.0, 80.0]), &p);
    assert_eq!((out(&claude, None), out(&claude, third)), (21, 23), "and the other way round");
}

#[test]
fn a_models_used_up_limit_leaves_the_accounts_week_going() {
    let p = even();
    let fable = Window { model: Some("fable".into()), ..window("week fable", 100.0, 40) };
    let list = see(&subject(vec![window("week", 80.0, 84), fable.clone()]), &p);
    assert_eq!((list.len(), out(&list, None)), (1, 21), "other models use the week");
    // Unless the account has no others.
    let only = Subject { models: vec!["claude-fable-5-2".into()], ..subject(vec![window("week", 80.0, 84), fable]) };
    assert_eq!(out(&see(&only, &p), None), 40 + 21);
}

#[test]
fn a_window_cleared_midway_counts_from_then() {
    let p = even();
    // A banked reset cleared the week two days ago; the provider still names the old reset.
    let s = with_history(&[(-60, 70.0, 60), (-48, 0.0, 60), (0, 24.0, 60)], window("week", 24.0, 60));
    let l = &see(&s, &p)[0];
    // 24 in the 48 hours since, not in the whole 108; before that, 70 in 60 hours.
    let rate = 0.64 * 24.0 / 48.0 + 0.36 * 70.0 / 60.0;
    assert!((l.left - (76.0 - 60.0 * rate)).abs() < 0.1, "{l:?}");
    assert_eq!(l.readings.iter().map(|r| r.1).collect::<Vec<_>>(), [0.0, 24.0]);
}

#[test]
fn a_reading_counts_at_once_however_far_it_is_from_the_last() {
    let p = even();
    // From 20% to 90% between two readings: everything goes by the 90.
    let s = with_history(&[(-10, 20.0, 84), (0, 90.0, 84)], window("week", 90.0, 84));
    let l = &see(&s, &p)[0];
    assert_eq!((l.used, l.ahead[0].1, l.readings.last().unwrap().1), (90.0, 90.0, 90.0));
    let hours = (l.out_at.unwrap() - time(NOW)).num_minutes() as f64 / 60.0;
    assert!((hours - 84.0 / 9.0).abs() < 0.1, "{hours}");
    // Past its reset and not read again yet: nothing is said.
    assert!(see(&with_history(&[(-2, 90.0, -1)], window("week", 90.0, -1)), &p).is_empty());
    // Read again: the new week by what the last one did, with only its own readings.
    let s = with_history(&[(-90, 40.0, -1), (-2, 90.0, -1), (0, 1.0, 167)], window("week", 1.0, 167));
    let l = &see(&s, &p)[0];
    assert!(l.left < 30.0 && l.readings == [(time(NOW).timestamp_millis(), 1.0)], "{l:?}");
}

#[test]
fn a_provider_with_little_history_follows_everyones_habits() {
    let utc = place("UTC");
    let mut spent = habit(&utc, "2026-11-01", "2026-12-16", "laptop", |_, _| 100);
    spent.push(ms("2026-12-15T03:00:00Z"), Some("openai"), None, 1_000_000);
    let p = past(&utc, "2026-12-16", &spent);
    let s = Subject { provider: "openai", ..subject(vec![window("week", 30.0, 84)]) };
    assert_eq!(see(&s, &p).len(), 1);
    assert_eq!(see(&Subject { provider: "meta", ..s }, &p).len(), 1);
}

// -------------------------------------------------------------------------- API

mod api;
mod replay;
