//! The Usage page's reads through the sealed snapshot answer exactly as the same
//! reads straight from SQLite, whatever changed in between: live traffic, writes
//! into the sealed past, a proxy entry that matches an old import, suppression, and
//! another writer's commits. The CSV export matches the CSV made from the page.
use super::super::types::Tokens;
use super::*;

struct TempDb {
    dir: PathBuf,
    path: PathBuf,
}
impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn temp(name: &str) -> TempDb {
    let dir = std::env::temp_dir().join(format!("fusebox-snapshot-parity-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    TempDb { path: dir.join(format!("{name}.sqlite")), dir }
}

const MINUTE: i64 = 60_000;

fn record(source: &str, id: &str, provider: &str, model: &str, at: i64) -> Observation {
    let mut o = Observation::new(source, id.into(), provider, at);
    o.actual_model = Some(model.into());
    o.completeness = "complete".into();
    o.tokens = Tokens {
        input: Some(1000 + id.len() as u64 * 37),
        cache_read: Some(100),
        cache_write: Some(0),
        output: Some(200 + id.len() as u64),
        reasoning: Some(0),
        ..Default::default()
    };
    if provider == "anthropic" {
        o.service_tier = Some("standard".into());
        o.inference_geo = Some("global".into());
    }
    if source == "proxy" {
        o.account_id = Some(if id.len().is_multiple_of(2) { "acct-1" } else { "acct-2" }.into());
        o.client_id = Some("client-a".into());
        o.numeric_metadata.insert("request_latency_ms".into(), 4000 + id.len() as u64);
        o.numeric_metadata.insert("request_ttft_ms".into(), 500);
        if provider == "openai" {
            o.set_requested_speed(Some(if id.len().is_multiple_of(3) { "priority" } else { "default" }));
        }
    }
    o
}

/// About four days of proxy traffic, imported twins, unmatched imports and a few
/// live calls; some unpriced, some missing, two entrypoints.
fn history(now: i64) -> Vec<Observation> {
    let mut rows = Vec::new();
    for i in 0..120_i64 {
        let at = now - (i * 47 + 90) * MINUTE;
        let (provider, model) = match i % 4 {
            0 | 1 => ("anthropic", "claude-opus-5-5"),
            2 => ("openai", "gpt-6.1-sol"),
            _ => ("anthropic", "mystery-model"),
        };
        let mut o = record("proxy", &format!("p{i}"), provider, model, at);
        o.response_id = Some(format!("r{i}"));
        if provider == "anthropic" {
            o.entrypoint = Some(if i % 3 == 0 { "cli" } else { "sdk-ts" }.into());
        }
        if i % 9 == 0 {
            o.tokens = Tokens::default();
            o.completeness = "missing".into();
            o.status = Some(499);
        }
        rows.push(o);
        if i % 5 == 0 && provider == "anthropic" {
            let mut twin = record("claude_code", &format!("c{i}"), "anthropic", "claude-opus-5-5", at + 3 * MINUTE);
            twin.response_id = Some(format!("r{i}"));
            rows.push(twin);
        }
    }
    for i in 0..30_i64 {
        let at = now - (i * 131 + 75) * MINUTE;
        let mut import = record("claude_code", &format!("u{i}"), "anthropic", "claude-opus-5-5", at);
        import.response_id = Some(if i == 1 { "r-old-import".into() } else { format!("u-r{i}") });
        rows.push(import);
        rows.push(record("codex", &format!("x{i}"), "openai", "gpt-6.1-sol", at + 11 * MINUTE));
    }
    for i in 0..3_i64 {
        let mut o = record("proxy", &format!("now{i}"), "openai", "gpt-6.1-sol", now - i * 9 * MINUTE);
        o.response_id = Some(format!("now-r{i}"));
        rows.push(o);
    }
    rows
}

fn rfc(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339()
}

fn queries(now: i64) -> Vec<Query> {
    let today = Utc::now().date_naive();
    let base = |tz: &str| Query {
        start: Some((today - chrono::Duration::days(6)).to_string()),
        end: Some((today + chrono::Duration::days(2)).to_string()),
        timezone: Some(tz.into()),
        ..Default::default()
    };
    let utc = base("UTC");
    let mut out = vec![Query::default()];
    for tz in ["UTC", "Europe/Amsterdam", "Asia/Kolkata", "America/St_Johns"] {
        out.push(base(tz));
    }
    out.extend([
        Query { provider: Some("anthropic".into()), ..utc.clone() },
        Query { model: Some("claude-opus-5-5".into()), ..utc.clone() },
        Query { account: Some("acct-1".into()), ..utc.clone() },
        Query { client: Some("client-a".into()), ..utc.clone() },
        Query { entrypoint: Some("cli".into()), ..utc.clone() },
        Query { source: Some("proxy".into()), ..utc.clone() },
        Query { source: Some("claude_code".into()), ..utc.clone() },
        Query { source: Some("codex".into()), ..utc.clone() },
        Query { model: Some("no-such-model".into()), ..utc.clone() },
        Query { view: Some("combined".into()), ..utc.clone() },
        Query { group_by: Some("model".into()), stack: Some("model".into()), ..utc.clone() },
        Query { group_by: Some("source".into()), ..base("Asia/Kolkata") },
        // Ends inside buckets, one of them inside the live tail.
        Query {
            start: Some(rfc(now - 30 * 60 * MINUTE - 7 * MINUTE)),
            end: Some(rfc(now - 20 * MINUTE)),
            timezone: Some("UTC".into()),
            ..Default::default()
        },
        Query {
            start: Some(rfc(now - 3 * 24 * 60 * MINUTE + 11 * MINUTE)),
            end: Some(rfc(now - 26 * 60 * MINUTE)),
            timezone: Some("Europe/Amsterdam".into()),
            ..Default::default()
        },
        // Invalid queries fail the same way.
        Query { group_by: Some("weekday".into()), ..utc.clone() },
    ]);
    out
}

type Answers = [std::result::Result<Value, String>; 3];

/// Dashboard, speed and entrypoints as the Usage page reads them.
async fn answered(store: &Store, q: &Query) -> Answers {
    [
        store.dashboard(q.clone()).await.map_err(|e| format!("{e:#}")),
        store.speed(q.clone()).await.map_err(|e| format!("{e:#}")),
        store.entrypoints(q.clone()).await.map_err(|e| format!("{e:#}")),
    ]
}

/// The same reads straight from SQLite.
async fn plain(store: &Store, q: &Query) -> Answers {
    let (a, b, c) = (q.clone(), q.clone(), q.clone());
    [
        store.read(move |conn| dashboard::summary(conn, &a)).await.map_err(|e| format!("{e:#}")),
        store.read(move |conn| speed::read(conn, &b)).await.map_err(|e| format!("{e:#}")),
        store.read(move |conn| dashboard::entrypoints(conn, &c)).await.map_err(|e| format!("{e:#}")),
    ]
}

async fn check(store: &Store, now: i64, when: &str) {
    let state = store.snapshot.clone().expect("a server store keeps a snapshot");
    for q in queries(now) {
        state.settle();
        let want = plain(store, &q).await;
        assert_eq!(answered(store, &q).await, want, "{when}: {q:?}");
        assert_eq!(answered(store, &q).await, want, "{when}, cached: {q:?}");
    }
    assert!(state.current().is_some(), "{when}: a snapshot was built");
}

#[tokio::test]
async fn the_snapshot_answers_like_sqlite_through_every_kind_of_change() {
    let db = temp("parity");
    let store = Store::open(&db.path, 64, 3650, None).unwrap();
    let now = Utc::now().timestamp_millis();
    let rows = history(now);
    store.call(move |c| insert_batch(c, &rows)).await.unwrap();
    check(&store, now, "initial").await;
    let state = store.snapshot.clone().unwrap();

    // The independent scans agree too.
    let utc = queries(now)[1].clone();
    let scans = [
        store.dashboard_scan(utc.clone()).await.map_err(|e| format!("{e:#}")),
        store.speed_scan(utc.clone()).await.map_err(|e| format!("{e:#}")),
        store.entrypoints_scan(utc.clone()).await.map_err(|e| format!("{e:#}")),
    ];
    state.settle();
    assert_eq!(answered(&store, &utc).await, scans);

    // Live traffic stays in the live tail: the same snapshot keeps serving.
    let (epoch, built) = (state.epoch(), state.current().unwrap());
    let live = (0..4_i64)
        .map(|i| {
            let mut o = record("proxy", &format!("live{i}"), "anthropic", "claude-opus-5-5", now - i * 5 * MINUTE);
            o.response_id = Some(format!("live-r{i}"));
            o.entrypoint = Some("cli".into());
            o
        })
        .collect::<Vec<_>>();
    store.call(move |c| insert_batch(c, &live)).await.unwrap();
    assert_eq!(state.epoch(), epoch, "live writes keep the sealed past");
    check(&store, now, "live tail").await;
    assert!(Arc::ptr_eq(&built, &state.current().unwrap()), "the snapshot was kept");

    // A write into the sealed past invalidates it; reads meanwhile use SQLite.
    let epoch = state.epoch();
    let late = record("proxy", "late", "openai", "gpt-6.1-sol", now - 50 * 60 * MINUTE);
    store.call(move |c| insert_batch(c, &[late])).await.unwrap();
    assert!(state.epoch() > epoch, "a backdated write invalidates");
    assert_eq!(answered(&store, &utc).await, plain(&store, &utc).await);
    check(&store, now, "backdated").await;

    // A live proxy entry that matches an old import changes how that import counts.
    let epoch = state.epoch();
    let mut pair = record("proxy", "pair", "anthropic", "claude-opus-5-5", now - 2 * MINUTE);
    pair.response_id = Some("r-old-import".into());
    store.call(move |c| insert_batch(c, &[pair])).await.unwrap();
    assert!(state.epoch() > epoch, "a match with the sealed past invalidates");
    check(&store, now, "matched import").await;

    // Suppressing an old import.
    let epoch = state.epoch();
    store.call(|c| suppress_source_event(c, "claude_code", "u3", "parity test")).await.unwrap();
    assert!(state.epoch() > epoch, "suppression invalidates");
    check(&store, now, "suppressed").await;

    // Another writer's commits are invisible to the writer's accounting until it
    // explains them; until then the sentinel keeps reads on SQLite.
    let epoch = state.epoch();
    let other = Store::open_existing(&db.path, 8).unwrap();
    let foreign = record("claude_code", "foreign", "anthropic", "claude-opus-5-5", now - 40 * 60 * MINUTE);
    other.call(move |c| insert_batch(c, &[foreign])).await.unwrap();
    state.settle();
    assert_eq!(answered(&store, &utc).await, plain(&store, &utc).await);
    store.call(|_| Ok(())).await.unwrap();
    assert!(state.epoch() > epoch, "a foreign commit invalidates");
    other.shutdown().await.unwrap();
    check(&store, now, "foreign writer").await;

    // Pooled readers stay read-only, and a failed read leaves the pool usable.
    assert!(store.read(|c| Ok(c.execute("UPDATE usage_meta SET value=value", [])?)).await.is_err());
    assert!(store.read(|c| Ok(c.query_row("SELECT x FROM no_such_table", [], |r| r.get::<_, i64>(0))?)).await.is_err());
    for _ in 0..8 {
        let only: i64 = store.read(|c| Ok(c.query_row("PRAGMA query_only", [], |r| r.get(0))?)).await.unwrap();
        assert_eq!(only, 1);
    }
    check(&store, now, "after failed reads").await;

    store.shutdown().await.unwrap();
    assert!(state.current().is_none(), "shutdown drops the snapshot");
}

#[tokio::test]
async fn the_csv_export_matches_the_csv_made_from_the_page() {
    let db = temp("csv");
    let store = Store::open(&db.path, 64, 3650, None).unwrap();
    let now = Utc::now().timestamp_millis();
    let rows = history(now);
    store.call(move |c| insert_batch(c, &rows)).await.unwrap();
    store.call(|c| suppress_source_event(c, "claude_code", "u3", "parity test")).await.unwrap();
    let mut cases = queries(now);
    let utc = cases[1].clone();
    cases.extend([
        Query { view: Some("raw".into()), ..utc.clone() },
        Query { view: Some("combined".into()), source: Some("claude_code".into()), ..utc.clone() },
        Query { limit: Some(7), offset: Some(3), ..utc.clone() },
        Query { limit: Some(500), ..utc.clone() },
        Query { offset: Some(10_000), ..utc.clone() },
        Query { offset: Some(2_000_000), ..utc.clone() },
    ]);
    for q in cases {
        let page = store.details(q.clone()).await;
        let csv = store.export_csv(q.clone()).await;
        match page {
            Ok(page) => assert_eq!(csv.unwrap(), crate::usage::api::csv_from_details(&page), "{q:?}"),
            Err(e) => assert_eq!(csv.unwrap_err().to_string(), e.to_string(), "{q:?}"),
        }
    }
    store.shutdown().await.unwrap();
}

/// `SELECT COUNT(*)` of the page's rows, straight from SQLite.
async fn counted(store: &Store, q: &Query) -> std::result::Result<i64, String> {
    let q = q.clone();
    store
        .read(move |conn| {
            let p = page(conn, &q)?;
            Ok(conn.query_row(
                &format!("SELECT COUNT(*) FROM {} WHERE {}", p.table, p.where_sql),
                rusqlite::params_from_iter(&p.values),
                |r| r.get::<_, i64>(0),
            )?)
        })
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Observations pages in both views, with every filter, timezone and edge.
fn pages(now: i64) -> Vec<Query> {
    let mut out = Vec::new();
    for q in queries(now) {
        out.push(Query { view: Some("combined".into()), ..q.clone() });
        out.push(Query { view: Some("raw".into()), ..q.clone() });
        out.push(q);
    }
    let utc = queries(now)[1].clone();
    for view in ["raw", "combined"] {
        let base = Query { view: Some(view.into()), ..utc.clone() };
        out.extend([
            Query { entrypoint: Some("sdk-ts".into()), source: Some("proxy".into()), ..base.clone() },
            Query { entrypoint: Some("cli".into()), provider: Some("anthropic".into()), ..base.clone() },
            Query { entrypoint: Some("no-such-entrypoint".into()), ..base.clone() },
            Query { source: Some("claude_code".into()), model: Some("claude-opus-5-5".into()), ..base.clone() },
            Query { client: Some("client-a".into()), account: Some("acct-2".into()), ..base.clone() },
            Query { provider: Some("openai".into()), limit: Some(3), offset: Some(2), ..base.clone() },
            // Starting inside a bucket, ending in the live tail.
            Query {
                start: Some(rfc(now - 50 * 60 * MINUTE - 7 * MINUTE)),
                end: Some(rfc(now - 4 * MINUTE)),
                timezone: Some("Asia/Kolkata".into()),
                view: Some(view.into()),
                ..Default::default()
            },
            // Entirely in the sealed past, ending inside a bucket.
            Query {
                start: Some(rfc(now - 70 * 60 * MINUTE)),
                end: Some(rfc(now - 30 * 60 * MINUTE + 5 * MINUTE)),
                view: Some(view.into()),
                ..Default::default()
            },
            // Shorter than a bucket.
            Query {
                start: Some(rfc(now - 20 * 60 * MINUTE + MINUTE)),
                end: Some(rfc(now - 20 * 60 * MINUTE + 9 * MINUTE)),
                view: Some(view.into()),
                ..Default::default()
            },
        ]);
    }
    out
}

async fn check_pages(store: &Store, now: i64, when: &str) {
    let state = store.snapshot.clone().expect("a server store keeps a snapshot");
    for q in pages(now) {
        state.settle();
        let want = counted(store, &q).await;
        let page = store.details(q.clone()).await.map_err(|e| format!("{e:#}"));
        match (&want, &page) {
            (Ok(total), Ok(page)) => assert_eq!(page["total"], json!(total), "{when}: {q:?}"),
            (Err(a), Err(b)) => assert_eq!(a, b, "{when}: {q:?}"),
            _ => panic!("{when}: {q:?}: {want:?} vs {page:?}"),
        }
        // The written page is the page's own JSON, byte for byte.
        let written = store.details_page(q.clone()).await.map_err(|e| format!("{e:#}"));
        match (written, page) {
            (Ok(written), Ok(page)) => {
                assert_eq!(written.to_json().unwrap(), serde_json::to_vec(&page).unwrap(), "{when}: {q:?}");
            }
            (Err(a), Err(b)) => assert_eq!(a, b, "{when}: {q:?}"),
            (a, b) => panic!("{when}: {q:?}: {:?} vs {b:?}", a.map(|p| p.value)),
        }
    }
    // The snapshot's own count agrees for every page it can answer.
    let sealed = state.current().expect("a snapshot was built");
    for q in pages(now) {
        let Ok(want) = counted(store, &q).await else { continue };
        let sealed = sealed.clone();
        let got = store
            .read(move |conn| {
                let p = page(conn, &q)?;
                details_total(conn, Some(&*sealed), &q, &p)
            })
            .await
            .unwrap();
        assert_eq!(got, want, "{when}, the snapshot's count");
    }
}

#[tokio::test]
async fn the_observations_page_counts_and_writes_like_sqlite() {
    let db = temp("details");
    let store = Store::open(&db.path, 64, 3650, None).unwrap();
    let now = Utc::now().timestamp_millis();
    let rows = history(now);
    store.call(move |c| insert_batch(c, &rows)).await.unwrap();
    check_pages(&store, now, "initial").await;
    let state = store.snapshot.clone().unwrap();

    // Live traffic, some with an entrypoint, keeps the snapshot.
    let built = state.current().unwrap();
    let live = (0..4_i64)
        .map(|i| {
            let mut o = record("proxy", &format!("live{i}"), "anthropic", "claude-opus-5-5", now - i * 5 * MINUTE);
            o.response_id = Some(format!("live-r{i}"));
            o.entrypoint = Some("cli".into());
            o
        })
        .collect::<Vec<_>>();
    store.call(move |c| insert_batch(c, &live)).await.unwrap();
    check_pages(&store, now, "live tail").await;
    assert!(Arc::ptr_eq(&built, &state.current().unwrap()), "the snapshot was kept");

    // A live proxy entry that matches an old import, a suppressed import, a
    // backdated write: each changes what the combined page counts.
    let mut pair = record("proxy", "pair", "anthropic", "claude-opus-5-5", now - 2 * MINUTE);
    pair.response_id = Some("r-old-import".into());
    store.call(move |c| insert_batch(c, &[pair])).await.unwrap();
    check_pages(&store, now, "matched import").await;
    store.call(|c| suppress_source_event(c, "claude_code", "u3", "parity test")).await.unwrap();
    check_pages(&store, now, "suppressed").await;
    let late = record("proxy", "late", "openai", "gpt-6.1-sol", now - 50 * 60 * MINUTE);
    store.call(move |c| insert_batch(c, &[late])).await.unwrap();
    check_pages(&store, now, "backdated").await;

    store.shutdown().await.unwrap();
}
