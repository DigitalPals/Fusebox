use std::collections::HashSet;

use chrono::{DateTime, LocalResult, NaiveDate, NaiveDateTime, Timelike, Utc};
use jiff::tz::{AmbiguousOffset, TimeZoneDatabase};
use serde_json::Value;

use super::*;
use crate::usage::pricing::Catalogue;
use crate::usage::store::reprice;

struct Db {
    dir: std::path::PathBuf,
    store: Store,
}

impl Db {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("fusebox-budget-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("usage.sqlite3"), 256, 90, None).unwrap();
        Self { dir, store }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn client(id: &str) -> NamedClient {
    NamedClient { id: id.into(), label: id.into(), key: format!("fbx_{id}"), ..Default::default() }
}

fn obs(id: &str, client_id: &str, model: &str, input: Option<u64>, output: Option<u64>) -> Observation {
    let mut o = Observation::new("proxy", id.to_string(), "openai", Utc::now().timestamp_millis());
    o.client_id = Some(client_id.into());
    o.actual_model = Some(model.into());
    o.status = Some(200);
    o.completeness = "complete".into();
    o.tokens =
        crate::usage::types::Tokens { input, cache_read: Some(0), cache_write: Some(0), output, ..Default::default() };
    o
}

fn resolve_iana(zone_name: &str) -> impl FnMut(NaiveDateTime) -> LocalResult<i64> {
    let tz = TimeZoneDatabase::bundled().get(zone_name).unwrap();
    move |dt: NaiveDateTime| {
        let wall = dt.and_utc().timestamp_millis();
        let civil = jiff::civil::DateTime::new(
            dt.year() as i16,
            dt.month() as i8,
            dt.day() as i8,
            dt.hour() as i8,
            dt.minute() as i8,
            dt.second() as i8,
            0,
        )
        .unwrap();
        let at = |offset: jiff::tz::Offset| wall - i64::from(offset.seconds()) * 1000;
        match tz.to_ambiguous_timestamp(civil).offset() {
            AmbiguousOffset::Unambiguous { offset } => LocalResult::Single(at(offset)),
            AmbiguousOffset::Gap { .. } => LocalResult::None,
            AmbiguousOffset::Fold { before, after } => {
                let (a, b) = (at(before), at(after));
                LocalResult::Ambiguous(a.min(b), a.max(b))
            }
        }
    }
}

/// Exact replica of Codex 0.179's `parse_usd_nanos` + `decode_usage` checks.
fn assert_codex_0179_valid(body: &Value) -> (String, String, bool, i64, i64) {
    let reached = body["reached"].as_bool().expect("reached bool");
    let periods = body["usage_periods"].as_array().expect("usage_periods array");
    assert_eq!(periods.len(), 1, "Codex expects exactly 1 period: {body}");
    let p = &periods[0];
    assert_eq!(p["period"].as_str(), Some("month"));
    let start = p["period_start"].as_i64().expect("period_start i64");
    let end = p["period_end"].as_i64().expect("period_end i64");
    assert!(end > start && end.checked_sub(start).is_some(), "invalid period bounds: {start}..{end}");
    let parse_amount = |field: &str| -> String {
        let obj = p[field].as_object().expect(field);
        assert_eq!(obj.get("unit").and_then(Value::as_str), Some("usd"), "{field}: {body}");
        let amount = obj.get("amount").and_then(Value::as_str).expect(field);
        let (whole, frac) = amount.split_once('.').expect("decimal dot");
        assert!(!whole.is_empty() && whole.bytes().all(|b| b.is_ascii_digit()), "{amount}");
        assert!((2..=9).contains(&frac.len()) && frac.bytes().all(|b| b.is_ascii_digit()), "{amount}");
        let _ = whole.parse::<u64>().expect("whole fits u64");
        let _ = frac.parse::<u128>().expect("frac digits");
        amount.to_string()
    };
    let used = parse_amount("current_usage_amount");
    let limit = parse_amount("effective_usage_limit");
    (used, limit, reached, start, end)
}

#[test]
fn distinct_actionable_503_errors_and_retry_after_contract() {
    let clients = Clients::default();
    let usd = NamedClient { usd_per_month: Some(100.0), ..client("alice") };
    let tok = NamedClient { tokens_per_day: Some(1000), ..client("alice") };
    let both = NamedClient { tokens_per_day: Some(1000), usd_per_month: Some(100.0), ..client("alice") };

    // 1. Initial startup refresh -> refreshing, Retry-After present.
    assert_eq!(clients.usage("alice").accounting, AccountingState::Refreshing);
    let refreshing = clients.admit(&usd, &HeaderMap::new(), true).unwrap_err();
    assert_eq!(refreshing.status, 503);
    assert_eq!(refreshing.retry_after, Some(REFRESH_EVERY.as_secs()));
    assert!(refreshing.message.contains("refreshing"), "{refreshing:?}");

    // 2. Stale totals -> stale, Retry-After present.
    clients.seed_client_for_test("alice", 0, 0, 0, 0);
    clients.set_stale_for_test();
    assert_eq!(clients.usage("alice").accounting, AccountingState::Stale);
    let stale = clients.admit(&usd, &HeaderMap::new(), true).unwrap_err();
    assert_eq!(stale.status, 503);
    assert_eq!(stale.retry_after, Some(REFRESH_EVERY.as_secs()));
    assert!(stale.message.contains("stale"), "{stale:?}");

    // 3. Midnight roll with recent refresh -> refreshing, Retry-After present.
    clients.seed_client_for_test("alice", 10, 100, 0, 0);
    clients.spend.lock().day = Some(Local::now().date_naive().pred_opt().unwrap());
    assert_eq!(clients.usage("alice").accounting, AccountingState::Refreshing);
    let rolled = clients.admit(&usd, &HeaderMap::new(), true).unwrap_err();
    assert_eq!(rolled.status, 503);
    assert_eq!(rolled.retry_after, Some(REFRESH_EVERY.as_secs()));

    // 4. Disabled usage tracking -> disabled, NO Retry-After.
    clients.set_disabled_for_test();
    assert_eq!(clients.usage("alice").accounting, AccountingState::Disabled);
    let disabled = clients.admit(&usd, &HeaderMap::new(), true).unwrap_err();
    assert_eq!(disabled.status, 503);
    assert_eq!(disabled.retry_after, None);
    assert!(disabled.message.contains("disabled"), "{disabled:?}");

    // 5. Unavailable database / failed refresh -> unavailable, NO Retry-After.
    clients.set_unavailable_for_test();
    assert_eq!(clients.usage("alice").accounting, AccountingState::Unavailable);
    let unavailable = clients.admit(&usd, &HeaderMap::new(), true).unwrap_err();
    assert_eq!(unavailable.status, 503);
    assert_eq!(unavailable.retry_after, None);
    assert!(unavailable.message.contains("unavailable"), "{unavailable:?}");

    // 6. Ready accounting with unpriced monthly requests -> 503, NO Retry-After.
    clients.seed_client_for_test("alice", 14, 0, 0, 1);
    let u = clients.usage("alice");
    assert_eq!(
        u,
        ClientUsage {
            tokens_today: 14,
            usd_month: 0.0,
            unpriced_month: 1,
            unpriced_summarized_month: 0,
            unknown_tokens_today: 0,
            monthly_history_incomplete: false,
            accounting: AccountingState::Ready,
        }
    );
    let unpriced = clients.admit(&usd, &HeaderMap::new(), true).unwrap_err();
    assert_eq!(unpriced.status, 503);
    assert_eq!(unpriced.retry_after, None);
    assert!(unpriced.message.contains("1 unpriced request"), "{unpriced:?}");
    // Token-only limit is unaffected by unpriced monthly spend when tokens are known.
    assert!(clients.admit(&tok, &HeaderMap::new(), true).is_ok());

    // 7. Ready accounting with unknown daily tokens -> 503, NO Retry-After.
    clients.seed_client_for_test("alice", 0, 1_000_000_000, 2, 0);
    let unknown_tok = clients.admit(&tok, &HeaderMap::new(), true).unwrap_err();
    assert_eq!(unknown_tok.status, 503);
    assert_eq!(unknown_tok.retry_after, None);
    assert!(unknown_tok.message.contains("2 requests today have incomplete token counts"), "{unknown_tok:?}");
    // USD-only limit is unaffected when all requests are priced.
    assert!(clients.admit(&usd, &HeaderMap::new(), true).is_ok());

    // 8. Both unknown tokens and unpriced spend on a client with both limits -> 503, NO Retry-After.
    clients.seed_client_for_test("alice", 14, 0, 1, 3);
    let combined = clients.admit(&both, &HeaderMap::new(), true).unwrap_err();
    assert_eq!(combined.status, 503);
    assert_eq!(combined.retry_after, None);
    assert!(
        combined.message.contains("1 request today has incomplete token counts")
            && combined.message.contains("3 unpriced requests"),
        "{combined:?}"
    );

    // Every failure category produces a distinct actionable message.
    let messages: HashSet<&str> = [
        refreshing.message.as_str(),
        stale.message.as_str(),
        disabled.message.as_str(),
        unavailable.message.as_str(),
        unpriced.message.as_str(),
        unknown_tok.message.as_str(),
        combined.message.as_str(),
    ]
    .into_iter()
    .collect();
    assert_eq!(messages.len(), 7, "all 503 reasons must be distinct");
}

#[tokio::test]
async fn reconcile_and_reprice_recovery_clears_block_and_preserves_per_key_isolation() {
    let db = Db::new();
    let clients = Clients::new(Some(db.store.clone()));
    let alice = NamedClient { usd_per_month: Some(100.0), codex_usage: true, ..client("alice") };
    let bob = NamedClient { usd_per_month: Some(100.0), codex_usage: true, ..client("bob") };

    let refresh = || {
        let clients = clients.clone();
        db.store.call(move |conn| clients.reconcile(conn))
    };
    refresh().await.unwrap();
    assert!(clients.admit(&alice, &HeaderMap::new(), true).is_ok());
    assert!(clients.admit(&bob, &HeaderMap::new(), true).is_ok());

    // Alice uses a model with no price (14 tokens, all fields present); Bob uses a priced model.
    let alice_obs = obs("alice-unpriced", "alice", "unpriced-custom-model", Some(10), Some(4));
    let bob_obs = obs("bob-priced", "bob", "gpt-6-astra", Some(1000), Some(500));
    clients.record(&alice_obs, Some(&db.store));
    clients.record(&bob_obs, Some(&db.store));
    assert!(db.store.enqueue(alice_obs));
    assert!(db.store.enqueue(bob_obs));

    // Both before and after flush + reconcile: Alice is blocked with 1 unpriced request, Bob is unaffected.
    for phase in ["before-reconcile", "after-reconcile"] {
        if phase == "after-reconcile" {
            db.store.flush().await.unwrap();
            refresh().await.unwrap();
        }
        let au = clients.usage("alice");
        assert_eq!(au.tokens_today, 14, "{phase}");
        assert_eq!(au.usd_month, 0.0, "{phase}");
        assert_eq!(au.unpriced_month, 1, "{phase}");
        assert_eq!(au.unknown_tokens_today, 0, "{phase}");
        assert_eq!(au.accounting, AccountingState::Ready, "{phase}");

        let err = clients.admit(&alice, &HeaderMap::new(), true).unwrap_err();
        assert_eq!(err.status, 503, "{phase}");
        assert_eq!(err.retry_after, None, "{phase}");
        assert!(err.message.contains("1 unpriced request"), "{phase}: {err:?}");

        let me_err = clients.monthly_usage(&alice, 100.0).unwrap_err();
        assert!(
            matches!(me_err, MonthlyUsageError::Accounting(ref d) if d.status == 503 && d.retry_after.is_none()),
            "{phase}: {me_err:?}"
        );

        // Bob stays completely isolated and operational.
        let bu = clients.usage("bob");
        assert_eq!(bu.unpriced_month, 0, "{phase}");
        assert!(bu.usd_month > 0.0, "{phase}");
        assert_eq!(bu.accounting, AccountingState::Ready, "{phase}");
        assert!(clients.admit(&bob, &HeaderMap::new(), true).is_ok(), "{phase}");
        let bob_me = clients.monthly_usage(&bob, 100.0).unwrap();
        let (used, limit, reached, _, _) = assert_codex_0179_valid(&serde_json::to_value(&bob_me).unwrap());
        assert_ne!(used, "0.00", "{phase}");
        assert_eq!(limit, "100.00", "{phase}");
        assert!(!reached, "{phase}");
    }

    // Add a rate for `unpriced-custom-model` to the database catalogue and run `reprice`.
    let repriced = db
        .store
        .call(|conn| {
            let raw: String = conn.query_row("SELECT value FROM usage_meta WHERE key='catalogue'", [], |r| r.get(0))?;
            let mut cat: Catalogue = serde_json::from_str(&raw)?;
            let mut rate = cat
                .rates
                .iter()
                .find(|r| r.provider == "openai" && r.models.iter().any(|m| m == "gpt-6-astra"))
                .cloned()
                .expect("gpt-6-astra rate");
            rate.models = vec!["unpriced-custom-model".into()];
            cat.rates.push(rate);
            conn.execute("UPDATE usage_meta SET value=?1 WHERE key='catalogue'", [serde_json::to_string(&cat)?])?;
            reprice(conn)
        })
        .await
        .unwrap();
    assert_eq!(repriced, 1, "reprice should repair Alice's unpriced row");

    // Reconcile clears Alice's block and exposes the true repriced spend.
    refresh().await.unwrap();
    let au = clients.usage("alice");
    assert_eq!(au.unpriced_month, 0);
    assert!(au.usd_month > 0.0, "alice spend should now be non-zero: {au:?}");
    assert_eq!(au.accounting, AccountingState::Ready);
    assert!(clients.admit(&alice, &HeaderMap::new(), true).is_ok());

    let alice_me = clients.monthly_usage(&alice, 100.0).unwrap();
    let (used, limit, reached, _, _) = assert_codex_0179_valid(&serde_json::to_value(&alice_me).unwrap());
    assert_ne!(used, "0.00");
    assert_eq!(limit, "100.00");
    assert!(!reached);

    // With a tighter cap below Alice's repriced spend, admission and /v1/usage/me agree on reached=true.
    let tight = NamedClient { usd_per_month: Some(0.000001), ..alice };
    assert_eq!(clients.admit(&tight, &HeaderMap::new(), true).unwrap_err().status, 429);
    let tight_me = clients.monthly_usage(&tight, 0.000001).unwrap();
    let (_, tight_limit, tight_reached, _, _) = assert_codex_0179_valid(&serde_json::to_value(&tight_me).unwrap());
    assert_eq!(tight_limit, "0.000001");
    assert!(tight_reached);

    db.store.shutdown().await.unwrap();
}

#[test]
fn usd_amount_formatting_and_unrepresentable_f64_limits() {
    for (nanos, expected) in [
        (0_u128, Some("0.00")),
        (1, Some("0.000000001")),
        (10, Some("0.00000001")),
        (1_000, Some("0.000001")),
        (500_000_000, Some("0.50")),
        (1_230_000_000, Some("1.23")),
        (1_234_500_000, Some("1.2345")),
        (99_999_999_999, Some("99.999999999")),
        (100_000_000_000, Some("100.00")),
        (u128::from(u64::MAX) * NANOS_PER_USD + 999_999_999, Some("18446744073709551615.999999999")),
        ((u128::from(u64::MAX) + 1) * NANOS_PER_USD, None),
    ] {
        assert_eq!(format_usd_nanos(nanos).as_deref(), expected, "nanos={nanos}");
    }

    for (limit, expected) in [
        (100.0, "100.00"),
        (0.01, "0.01"),
        (0.1, "0.10"),
        (19.99, "19.99"),
        (100.01, "100.01"),
        (0.000001, "0.000001"),
        (1e-9, "0.000000001"),
        (10_000_000.01, "10000000.01"),
        (9_007_199.25474099, "9007199.25474099"),
        (1e16, "10000000000000000.00"),
    ] {
        let nanos = usd_limit_to_nanos(limit).unwrap_or_else(|| panic!("expected representable: {limit}"));
        assert_eq!(format_usd_nanos(nanos).as_deref(), Some(expected), "limit={limit}");
    }

    let clients = Clients::default();
    clients.seed_client_for_test("alice", 0, 1_000_000_000, 0, 0);
    let alice = NamedClient { codex_usage: true, ..client("alice") };
    for bad in [
        0.0,
        -0.0,
        -1.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        1e-12,
        1e-10,
        5e-10,
        f64::MIN_POSITIVE,
        1.0000000005,
        100.0 / 3.0,
        u64::MAX as f64,
        18_446_744_073_709_551_616.0,
        1e20,
        f64::MAX,
    ] {
        assert_eq!(usd_limit_to_nanos(bad), None, "must reject unrepresentable limit: {bad:?}");
        assert_eq!(
            clients.monthly_usage(&alice, bad),
            Err(MonthlyUsageError::UnrepresentableLimit),
            "monthly_usage must refuse unrepresentable limit: {bad:?}"
        );
    }
}

#[test]
fn server_local_month_bounds_handle_non_utc_and_dst_transitions() {
    let ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().timestamp();

    // Europe/Amsterdam March 2026: springs forward on Mar 29 (31d - 1h).
    let (s, e) =
        month_bounds_with(NaiveDate::from_ymd_opt(2026, 3, 15).unwrap(), resolve_iana("Europe/Amsterdam")).unwrap();
    assert_eq!((s, e), (ts("2026-03-01T00:00:00+01:00"), ts("2026-04-01T00:00:00+02:00")));
    assert_eq!(e - s, 31 * 86_400 - 3_600);

    // Europe/Amsterdam October 2026: falls back on Oct 25 (31d + 1h).
    let (s, e) =
        month_bounds_with(NaiveDate::from_ymd_opt(2026, 10, 25).unwrap(), resolve_iana("Europe/Amsterdam")).unwrap();
    assert_eq!((s, e), (ts("2026-10-01T00:00:00+02:00"), ts("2026-11-01T00:00:00+01:00")));
    assert_eq!(e - s, 31 * 86_400 + 3_600);

    // America/New_York November 2026: falls back Nov 1 at 02:00, so midnight Nov 1 is still EDT (-04:00).
    let (s, e) =
        month_bounds_with(NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(), resolve_iana("America/New_York")).unwrap();
    assert_eq!((s, e), (ts("2026-11-01T00:00:00-04:00"), ts("2026-12-01T00:00:00-05:00")));
    assert_eq!(e - s, 30 * 86_400 + 3_600);

    // Non-UTC dates where the local month differs from UTC:
    // 2026-10-31T20:00:00Z is already 2026-11-01 in Asia/Tokyo (+09:00).
    let tokyo = crate::zone::Zone::parse("Asia/Tokyo").unwrap();
    let tokyo_date =
        tokyo.local(DateTime::parse_from_rfc3339("2026-10-31T20:00:00Z").unwrap().with_timezone(&Utc)).unwrap().date();
    assert_eq!(tokyo_date, NaiveDate::from_ymd_opt(2026, 11, 1).unwrap());
    let (s, e) = month_bounds_with(tokyo_date, resolve_iana("Asia/Tokyo")).unwrap();
    assert_eq!((s, e), (ts("2026-11-01T00:00:00+09:00"), ts("2026-12-01T00:00:00+09:00")));

    // 2026-11-01T03:00:00Z is still 2026-10-31 in America/Los_Angeles (-07:00).
    let la = crate::zone::Zone::parse("America/Los_Angeles").unwrap();
    let la_date =
        la.local(DateTime::parse_from_rfc3339("2026-11-01T03:00:00Z").unwrap().with_timezone(&Utc)).unwrap().date();
    assert_eq!(la_date, NaiveDate::from_ymd_opt(2026, 10, 31).unwrap());
    let (s, e) = month_bounds_with(la_date, resolve_iana("America/Los_Angeles")).unwrap();
    assert_eq!((s, e), (ts("2026-10-01T00:00:00-07:00"), ts("2026-11-01T00:00:00-07:00")));

    // Fractional-hour offsets: Asia/Kolkata (+05:30) and Asia/Kathmandu (+05:45).
    let (s, e) =
        month_bounds_with(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(), resolve_iana("Asia/Kolkata")).unwrap();
    assert_eq!((s, e), (ts("2026-12-01T00:00:00+05:30"), ts("2027-01-01T00:00:00+05:30")));
    let (s, e) =
        month_bounds_with(NaiveDate::from_ymd_opt(2028, 2, 15).unwrap(), resolve_iana("Asia/Kathmandu")).unwrap();
    assert_eq!((s, e), (ts("2028-02-01T00:00:00+05:45"), ts("2028-03-01T00:00:00+05:45")));
    assert_eq!(e - s, 29 * 86_400, "leap February has 29 days");

    // DST spring-forward gap right at 00:00 on the 1st of the month: America/Asuncion 2023-10-01.
    let (s, e) =
        month_bounds_with(NaiveDate::from_ymd_opt(2023, 10, 15).unwrap(), resolve_iana("America/Asuncion")).unwrap();
    assert_eq!((s, e), (ts("2023-10-01T01:00:00-03:00"), ts("2023-11-01T00:00:00-03:00")));

    // DST fall-back fold right at 00:00 on the 1st of the month: America/Havana 2026-11-01.
    let (s, e) =
        month_bounds_with(NaiveDate::from_ymd_opt(2026, 11, 15).unwrap(), resolve_iana("America/Havana")).unwrap();
    assert_eq!((s, e), (ts("2026-11-01T00:00:00-04:00"), ts("2026-12-01T00:00:00-05:00")));

    // Full Codex 0.179 payload validation with non-UTC DST month boundaries.
    let clients = Clients::default();
    {
        let mut s = clients.spend.lock();
        s.day = Some(NaiveDate::from_ymd_opt(2026, 3, 15).unwrap());
        s.refreshed = Some(Instant::now());
        s.available = true;
        s.by_client.insert("alice".into(), Totals { cost_nanos: 78_420_000_000, ..Default::default() });
    }
    let alice = NamedClient { usd_per_month: Some(100.0), codex_usage: true, ..client("alice") };
    let resp = clients
        .monthly_usage_with(&alice, 100.0, NaiveDate::from_ymd_opt(2026, 3, 15).unwrap(), |d| {
            month_bounds_with(d, resolve_iana("Europe/Amsterdam"))
        })
        .unwrap();
    let (used, limit, reached, start, end) = assert_codex_0179_valid(&serde_json::to_value(&resp).unwrap());
    assert_eq!((used.as_str(), limit.as_str(), reached), ("78.42", "100.00", false));
    assert_eq!((start, end), (ts("2026-03-01T00:00:00+01:00"), ts("2026-04-01T00:00:00+02:00")));
}
