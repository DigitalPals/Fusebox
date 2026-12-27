//! Days replayed: what the forecast said at ten, two and six, against what the day became.
//! The method was chosen this way, on real totals that aren't in the repository.
use super::*;
use chrono::Days;

/// Days before the first one replayed.
const BEFORE: usize = 14;

struct Score {
    /// The middle day's miss, as a part of what the day became.
    miss: f64,
    /// The part of the days that ended inside their range.
    inside: f64,
    days: usize,
}

/// Every full day after the first two weeks, forecast at each hour from what was known then.
fn replay(place: &Place, rows: &[(i64, i64)], least: i64) -> Vec<Score> {
    let spent_in = |from: i64, until: i64| {
        let mut spent = Spent::default();
        for (at, nanos) in rows.iter().filter(|(at, _)| (from..until).contains(at)) {
            spent.push(*at, Some("anthropic"), None, *nanos);
        }
        spent
    };
    let first = place.date(rows.iter().map(|r| r.0).min().unwrap()) + Days::new(1);
    let last = place.date(rows.iter().map(|r| r.0).max().unwrap());
    let mut results = vec![Vec::new(); 3];
    for day in first.iter_days().take_while(|d| *d < last).skip(BEFORE) {
        let (start, end) = (place.day_start(day), place.day_start(day + Days::new(1)));
        let became: i64 = rows.iter().filter(|(at, _)| (start..end).contains(at)).map(|r| r.1).sum();
        if became < least {
            continue;
        }
        let past = Past::build(place, day, &spent_in(i64::MIN, start), &Default::default());
        for (hour, results) in [10, 14, 18].into_iter().zip(&mut results) {
            let now = place.hours(day).iter().find(|h| h.hour == hour).unwrap().at;
            let said = outlook(&past, place, &spent_in(start, now), &[], now).day;
            let miss = (said.likely - became).abs() as f64 / became as f64;
            results.push((miss, (said.low..=said.high).contains(&became)));
        }
    }
    results
        .into_iter()
        .map(|mut days| {
            days.sort_by(|a, b| a.0.total_cmp(&b.0));
            Score {
                miss: (days[(days.len() - 1) / 2].0 + days[days.len() / 2].0) / 2.0,
                inside: days.iter().filter(|d| d.1).count() as f64 / days.len() as f64,
                days: days.len(),
            }
        })
        .collect()
}

/// Ten invented weeks: office hours with a long tail, quieter weekends, days up to about
/// twice as busy as others, and a habit that slowly grows.
fn invented(place: &Place) -> Vec<(i64, i64)> {
    let mut state = 11_u64;
    let mut random = || {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as f64 / (1_u64 << 31) as f64
    };
    let mut rows = Vec::new();
    for (i, day) in date("2026-09-07").iter_days().take(70).enumerate() {
        let busy = (0.65 + 0.7 * random()) * if weekend(day) { 0.5 } else { 1.0 } * (1.0 + i as f64 / 100.0);
        for h in place.hours(day) {
            let usual = match h.hour {
                0..7 => 0.5,
                7..9 => 3.0,
                9..18 => 10.0,
                _ => 5.0,
            };
            rows.push((h.at, (usual * busy * (0.5 + random()) * 1e9) as i64));
        }
    }
    rows
}

#[test]
fn replayed_days_end_near_what_was_forecast() {
    let ams = place("Europe/Amsterdam");
    let scores = replay(&ams, &invented(&ams), 0);
    for (score, most) in scores.iter().zip([0.25, 0.15, 0.10]) {
        assert_eq!(score.days, 54);
        assert!(score.miss < most, "missed by {:.0}%", score.miss * 100.0);
        assert!((0.7..=1.0).contains(&score.inside), "{:.0}% inside", score.inside * 100.0);
    }
    assert!(scores[2].miss < scores[1].miss && scores[1].miss < scores[0].miss, "the later the better");
}

/// The same on a file of `15-minute bucket,anything,nanodollars` rows:
/// `FORECAST_BUCKETS=buckets.csv cargo test replay_a_file -- --ignored --nocapture`
#[test]
#[ignore = "needs a file of real totals"]
fn replay_a_file() {
    let text = std::fs::read_to_string(std::env::var("FORECAST_BUCKETS").unwrap()).unwrap();
    let rows: Vec<(i64, i64)> = text
        .lines()
        .map(|line| {
            let mut cells = line.split(',');
            let bucket: i64 = cells.next().unwrap().parse().unwrap();
            (bucket * 900_000, cells.nth(1).unwrap().parse::<f64>().unwrap() as i64)
        })
        .collect();
    for (hour, s) in [10, 14, 18].iter().zip(replay(&place("Europe/Amsterdam"), &rows, 5_000_000_000)) {
        println!("{hour}:00  {} days, median miss {:.1}%, {:.0}% inside", s.days, s.miss * 100.0, s.inside * 100.0);
    }
}
