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
    for table in ["usage_meta", "usage_writer_sessions", "usage_import_checkpoints", "usage_collector_outbox"] {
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
    let explained = state.explained.load(Ordering::SeqCst);
    assert_ne!(explained, UNKNOWN);
    assert_eq!(state.data_version(), Some(explained));

    // The writer's own commit: the sentinel moves, the epoch only for the sealed past.
    writer.execute("INSERT INTO t VALUES(1)", []).unwrap();
    assert_ne!(state.data_version(), Some(explained));
    state.explain(&writer, Some(i64::MAX));
    assert_eq!(state.epoch(), epoch, "a commit after the guard keeps the snapshot");
    let explained = state.explained.load(Ordering::SeqCst);
    assert_eq!(state.data_version(), Some(explained));
    state.explain(&writer, Some(i64::MIN));
    assert_eq!(state.epoch(), epoch + 1, "a commit before the guard invalidates it");

    // Another connection's commit is seen by the writer's own data version.
    let other = Connection::open(&db.path).unwrap();
    other.execute("INSERT INTO t VALUES(2)", []).unwrap();
    assert_ne!(state.data_version(), Some(state.explained.load(Ordering::SeqCst)));
    state.explain(&writer, None);
    assert_eq!(state.epoch(), epoch + 2, "a foreign commit can change anything");
    assert_eq!(state.data_version(), Some(state.explained.load(Ordering::SeqCst)));

    state.close();
    assert_eq!(state.data_version(), None);
    assert!(state.current().is_none());
}
