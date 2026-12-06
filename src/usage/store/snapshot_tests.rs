//! The snapshot's own bookkeeping: which tables can hold the sealed past, how the
//! sentinel version and the epoch move, and that a store without a snapshot reads
//! SQLite directly. Parity with the SQLite reads is in `snapshot_parity_tests.rs`.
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
    let dir = std::env::temp_dir().join(format!("fusebox-snapshot-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    TempDb { path: dir.join(format!("{name}.sqlite")), dir }
}

#[test]
fn only_bookkeeping_tables_are_harmless() {
    for table in [
        "usage_meta",
        "usage_writer_sessions",
        "usage_import_checkpoints",
        "usage_collector_outbox",
        "usage_collector_progress",
        "usage_collector_live",
        "usage_collector_watch_state",
        "usage_collector_quota_plan",
        "usage_collector_supersessions",
        "usage_collector_t3_seen",
    ] {
        assert!(harmless(table), "{table}");
    }
    for table in [
        "usage_observations",
        "usage_entries",
        "usage_rollup",
        "usage_entrypoint_rollup",
        "usage_facets",
        "usage_speed_rollup",
        "usage_suppressed",
        "usage_price_revisions",
    ] {
        assert!(!harmless(table), "{table}");
    }
}

#[test]
fn a_store_without_a_snapshot_reads_sqlite() {
    let mut conn = Connection::open_in_memory().unwrap();
    let value = answer(
        &mut conn,
        None,
        "dashboard",
        &Query::default(),
        |_: &Connection, _: &Sealed| -> Result<Option<Value>> { panic!("no snapshot without state") },
        |_: &Connection| -> Result<Value> { Ok(json!({"plain": true})) },
    )
    .unwrap();
    assert_eq!(value, json!({"plain": true}));
    // Untracked writer calls run as they are.
    assert_eq!(tracked(&mut conn, None, |_| 7), 7);
}

#[test]
fn foreign_commits_move_the_sentinel_until_the_writer_explains_them() {
    let db = temp("sentinel");
    let writer = Connection::open(&db.path).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x INTEGER);").unwrap();
    let state = State::new(&db.path);
    // As if a snapshot sealed everything before time 0.
    state.guard.store(0, Ordering::SeqCst);
    state.explain(&writer, None);
    let epoch = state.epoch();
    let explained = state.explained_stamp().expect("explained stamp");
    assert_eq!(state.data_version(), Some(explained));

    // The writer's own commit: the sentinel moves, the epoch only for the sealed past.
    writer.execute("INSERT INTO t VALUES(1)", []).unwrap();
    assert_ne!(state.data_version(), Some(explained));
    state.explain(&writer, Some(i64::MAX));
    assert_eq!(state.epoch(), epoch, "a commit after the guard keeps the snapshot");
    let explained = state.explained_stamp().expect("explained stamp");
    assert_eq!(state.data_version(), Some(explained));
    state.explain(&writer, Some(i64::MIN));
    assert_eq!(state.epoch(), epoch + 1, "a commit before the guard invalidates it");

    // Another connection's commit is seen by the writer's own data version.
    let other = Connection::open(&db.path).unwrap();
    other.execute("INSERT INTO t VALUES(2)", []).unwrap();
    assert_ne!(state.data_version(), state.explained_stamp());
    state.explain(&writer, None);
    assert_eq!(state.epoch(), epoch + 2, "a foreign commit can change anything");
    assert_eq!(state.data_version(), state.explained_stamp());

    state.close();
    assert_eq!(state.data_version(), None);
    assert!(state.current().is_none());
}

#[test]
fn reopening_the_sentinel_invalidates_stale_snapshots_and_cached_answers() {
    let db = temp("sentinel-reopen");
    let mut writer = Connection::open(&db.path).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE usage_meta(key TEXT PRIMARY KEY,value TEXT);").unwrap();
    let state = State::new(&db.path);
    state.guard.store(0, Ordering::SeqCst);
    state.explain(&writer, None);
    let first_stamp = state.explained_stamp().expect("initial stamp");

    // Populate a cache entry at (epoch, generation=1, version=1).
    let q = Query { start: Some("2026-01-01".into()), end: Some("2026-01-02".into()), ..Query::default() };
    writer.execute_batch("BEGIN;").unwrap();
    let first =
        answer(&mut writer, Some(&state), "dashboard", &q, |_, _| Ok(None), |_| Ok(json!({"pass": 1}))).unwrap();
    writer.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(first, json!({"pass": 1}));

    // Simulate an external commit + transient sentinel drop that reopens at PRAGMA data_version == 1.
    let other = Connection::open(&db.path).unwrap();
    other.execute("INSERT INTO usage_meta VALUES('k','v')", []).unwrap();
    state.drop_sentinel();

    let reopened = state.data_version().expect("reopened sentinel");
    assert_eq!(reopened.version, first_stamp.version, "a reopened sentinel can report the same PRAGMA data_version");
    assert_ne!(reopened.generation, first_stamp.generation, "sentinel generation must advance on reopen");
    assert_ne!(Some(reopened), state.explained_stamp(), "stale explained stamp must not match reopened sentinel");

    // Cached entry from the old sentinel generation must NOT be served.
    writer.execute_batch("BEGIN;").unwrap();
    let second =
        answer(&mut writer, Some(&state), "dashboard", &q, |_, _| Ok(None), |_| Ok(json!({"pass": 2}))).unwrap();
    writer.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(second, json!({"pass": 2}));
}

#[test]
fn a_reader_with_an_older_transaction_rejects_a_newer_snapshot() {
    let db = temp("version-skew");
    let writer = Connection::open(&db.path).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE usage_meta(key TEXT PRIMARY KEY,value TEXT);").unwrap();
    let state = State::new(&db.path);
    state.guard.store(0, Ordering::SeqCst);
    state.explain(&writer, None);

    // Reader 1 samples reader_floor at version 1.
    let floor_v1 = state.data_version().expect("v1");
    // A live write commits (version 2) without bumping epoch, and Reader 2 publishes a snapshot built at version 2.
    writer.execute("INSERT INTO usage_meta VALUES('a','1')", []).unwrap();
    state.explain(&writer, Some(i64::MAX));
    let stamp_v2 = state.explained_stamp().expect("v2");
    assert!(stamp_v2.version > floor_v1.version);

    let now_bucket = Utc::now().timestamp_millis().div_euclid(rollup::BUCKET_MS) - LIVE_BUCKETS;
    let newer_sealed = Arc::new(Sealed {
        epoch: state.epoch(),
        built_at: stamp_v2,
        cutoff: now_bucket,
        names: Vec::new(),
        ids: HashMap::new(),
        rollup: Vec::new(),
        entrypoint_rollup: Vec::new(),
        facets: Vec::new(),
        speed: Vec::new(),
        imports: Vec::new(),
        unpriced: Vec::new(),
        inexact: Vec::new(),
        inexact_entrypoint: Vec::new(),
    });
    *state.current.lock() = Some(newer_sealed);

    // Exercise the actual production `usable_with_floor` guard.
    let mut reader = Connection::open(&db.path).unwrap();
    reader.execute_batch("BEGIN;").unwrap();
    assert!(
        state.usable_with_floor(&mut reader, Some(floor_v1)).unwrap().is_none(),
        "a reader whose pre-transaction floor is older than the snapshot must fall back to SQLite"
    );
    reader.execute_batch("ROLLBACK;").unwrap();

    reader.execute_batch("BEGIN;").unwrap();
    assert!(
        state.usable_with_floor(&mut reader, Some(stamp_v2)).unwrap().is_some(),
        "a reader whose pre-transaction floor is at or past the snapshot accepts it"
    );
    reader.execute_batch("ROLLBACK;").unwrap();
}

#[tokio::test]
async fn an_oversized_snapshot_budget_is_remembered_until_epoch_changes() {
    let db = temp("oversized");
    let store = Store::open(&db.path, 32, 3650, None).unwrap();
    let old_bucket =
        (Utc::now().timestamp_millis().div_euclid(rollup::BUCKET_MS) - LIVE_BUCKETS - 10) * rollup::BUCKET_MS;
    let mut obs = Observation::new("proxy", "oversized-test-1".into(), "openai", old_bucket);
    obs.actual_model = Some("gpt-5".into());
    obs.completeness = "complete".into();
    obs.tokens.input = Some(100);
    obs.tokens.output = Some(50);
    store.call(move |c| insert_batch(c, &[obs])).await.unwrap();
    store.shutdown().await.unwrap();

    let writer = Connection::open(&db.path).unwrap();
    // Budget of 1 byte guarantees the very first row triggers Build::TooLarge.
    let state = State::with_max_bytes(&db.path, 1);
    state.explain(&writer, None);
    state.settle();

    let mut reader = Connection::open(&db.path).unwrap();
    reader.execute_batch("BEGIN;").unwrap();
    assert!(state.usable(&mut reader).unwrap().is_none());
    assert!(state.is_oversized(), "oversized build must be remembered to prevent repeated rebuild scans");
    reader.execute_batch("ROLLBACK;").unwrap();

    // Moving the epoch (e.g. after retention purge) clears the cooldown for the new epoch.
    state.bump();
    state.settle();
    let epoch_after = state.epoch();
    reader.execute_batch("BEGIN;").unwrap();
    assert!(state.usable(&mut reader).unwrap().is_none());
    assert_eq!(state.oversized.lock().map(|(e, _)| e), Some(epoch_after));
    reader.execute_batch("ROLLBACK;").unwrap();

    // A disabled budget (0 bytes) skips both the snapshot and the result cache.
    let disabled = State::with_max_bytes(&db.path, 0);
    disabled.explain(&writer, None);
    let q = Query { start: Some("2026-01-01".into()), end: Some("2026-01-02".into()), ..Query::default() };
    reader.execute_batch("BEGIN;").unwrap();
    assert!(disabled.usable(&mut reader).unwrap().is_none());
    assert!(!disabled.is_oversized());
    let a = answer(&mut reader, Some(&disabled), "dashboard", &q, |_, _| Ok(None), |_| Ok(json!({"n": 1}))).unwrap();
    let b = answer(&mut reader, Some(&disabled), "dashboard", &q, |_, _| Ok(None), |_| Ok(json!({"n": 2}))).unwrap();
    assert_eq!((a, b), (json!({"n": 1}), json!({"n": 2})));
    reader.execute_batch("ROLLBACK;").unwrap();
}
