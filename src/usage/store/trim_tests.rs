use super::*;
use crate::usage::types::Tokens;

struct TempDb {
    dir: PathBuf,
    path: PathBuf,
}
impl std::ops::Deref for TempDb {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}
impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn temp(name: &str) -> TempDb {
    let dir = std::env::temp_dir().join(format!("fusebox-trim-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    TempDb { path: dir.join(format!("{name}.sqlite3")), dir }
}

fn call(source: &str, id: &str, provider: &str, at: i64) -> Observation {
    let mut o = Observation::new(source, id.into(), provider, at);
    o.actual_model = Some(if provider == "anthropic" { "claude-sonnet-4-6" } else { "gpt-6.1-sol" }.into());
    o.account_id = Some(format!("acct-{provider}"));
    o.client_id = Some("laptop".into());
    o.response_id = Some(format!("resp-{id}"));
    o.completeness = "complete".into();
    o.tokens = Tokens {
        input: Some(1_000),
        cache_read: Some(5_000),
        cache_write: Some(200),
        output: Some(500),
        reasoning: Some(100),
        ..Default::default()
    };
    if source == "proxy" && provider == "anthropic" {
        o.entrypoint = Some("cli".into());
    }
    o
}

fn spaced_records(count: i64, start_ms: i64, span_ms: i64) -> Vec<Observation> {
    (0..count)
        .map(|i| {
            let at = start_ms + (i * span_ms) / count.max(1);
            let provider = if i % 2 == 0 { "anthropic" } else { "openai" };
            let mut o = call("proxy", &format!("rec-{i}"), provider, at);
            // Add distinct random-looking metadata so rows occupy real B-tree pages.
            o.logical_request_id = Some(format!("req-{i:08x}-0000-4000-8000-{i:012x}"));
            o.attempt_id = Some(format!("att-{i:08x}-0000-4000-8000-{i:012x}"));
            o.session_id = Some(format!("ses-{i:08x}-0000-4000-8000-{i:012x}"));
            o
        })
        .collect()
}

/// Regression test for B1: `PRAGMA incremental_vacuum(N)` yields one row per freed page
/// and must be stepped to completion so the file on disk actually shrinks.
#[tokio::test]
async fn incremental_vacuum_actually_shrinks_file_on_disk() {
    let p = temp("inc-vacuum");
    let now = Utc::now().timestamp_millis();
    let store = Store::open(&p, 64, 3650, None).unwrap();
    let records = spaced_records(2_000, now - 40 * 86_400_000, 39 * 86_400_000);
    store.call(move |c| insert_batch(c, &records)).await.unwrap();
    store
        .call(|c| {
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(())
        })
        .await
        .unwrap();
    let before_size = std::fs::metadata(&*p).unwrap().len();

    // Delete 90% of rows into kept totals, then reclaim in bounded steps.
    let cutoff = now - 5 * 86_400_000;
    let (freed_total, remaining_free) = store
        .call(move |c| {
            purge_conn(c, cutoff, true)?;
            let free_after_purge: u64 = c.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
            assert!(free_after_purge > 50, "expected many free pages after purge, got {free_after_purge}");
            let mut freed = 0;
            for _ in 0..20 {
                let (n, _) = release_free_pages_step(c, 500)?;
                freed += n;
                if n == 0 {
                    break;
                }
            }
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            let left: u64 = c.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
            Ok((freed, left))
        })
        .await
        .unwrap();
    let after_size = std::fs::metadata(&*p).unwrap().len();
    assert!(freed_total > 50, "incremental_vacuum should free >50 pages, freed {freed_total}");
    assert_eq!(remaining_free, 0, "all free pages should be returned");
    assert!(after_size * 2 < before_size, "database file did not shrink: before={before_size} after={after_size}");
    store.shutdown().await.unwrap();
}

/// Many small `purge_chunk` steps produce the exact same dashboard totals, entrypoints,
/// and facets as a single monolithic retention purge.
#[tokio::test]
async fn many_small_trim_steps_match_one_large_purge() {
    let p_chunked = temp("chunked");
    let p_single = temp("single");
    let now = Utc::now().timestamp_millis();
    let start = now - 20 * 86_400_000;
    let cutoff = now - 5 * 86_400_000;

    let mut records = spaced_records(400, start, 19 * 86_400_000);
    // Include matched and unmatched imports straddling boundaries.
    for i in (0..400).step_by(5) {
        let mut import = call("claude_code", &format!("imp-{i}"), "anthropic", records[i].event_at_ms + 3_000);
        if i % 10 == 0 {
            import.response_id = records[i].response_id.clone();
        }
        records.push(import);
    }

    let s_chunked = Store::open(&p_chunked, 64, 3650, None).unwrap();
    let s_single = Store::open(&p_single, 64, 3650, None).unwrap();
    let copy = records.clone();
    s_chunked.call(move |c| insert_batch(c, &records)).await.unwrap();
    s_single.call(move |c| insert_batch(c, &copy)).await.unwrap();

    // Chunked: 30 rows per step across many transactions.
    let steps = s_chunked
        .call(move |c| {
            let mut steps = 0;
            while let Some(oldest) = oldest_observation(c)? {
                if oldest >= cutoff {
                    break;
                }
                let deleted = purge_chunk(c, oldest, cutoff, 30)?;
                assert!(deleted > 0, "chunk made no progress at oldest={oldest}");
                steps += 1;
                assert!(steps < 100, "too many chunks");
            }
            Ok(steps)
        })
        .await
        .unwrap();
    assert!(steps >= 5, "expected multiple chunked steps, ran {steps}");
    s_single.call(move |c| purge_conn(c, cutoff, true)).await.unwrap();

    let q = Query {
        start: Some((Utc::now() - chrono::Duration::days(25)).date_naive().to_string()),
        end: Some((Utc::now() + chrono::Duration::days(1)).date_naive().to_string()),
        timezone: Some("Europe/Amsterdam".into()),
        ..Default::default()
    };
    assert_eq!(s_chunked.dashboard(q.clone()).await.unwrap(), s_single.dashboard(q.clone()).await.unwrap());
    assert_eq!(s_chunked.entrypoints(q.clone()).await.unwrap(), s_single.entrypoints(q).await.unwrap());
    s_chunked.shutdown().await.unwrap();
    s_single.shutdown().await.unwrap();
}

/// End-to-end size cap: trims oldest records into kept totals, shrinks the file on disk,
/// preserves all dashboard totals, and stops at `min_retention_days` reporting `AtRetentionFloor`.
#[tokio::test]
async fn size_cap_trims_under_limit_and_stops_at_floor() {
    let p = temp("size-cap");
    let now = Utc::now().timestamp_millis();
    let store = Store::open(&p, 64, 3650, None).unwrap();
    let records = spaced_records(1_800, now - 30 * 86_400_000, 29 * 86_400_000);
    store.call(move |c| insert_batch(c, &records)).await.unwrap();

    // Let compression finish first so we know compressed live size.
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let text: i64 = store
            .call(|c| {
                Ok(c.query_row("SELECT COUNT(*) FROM usage_observations WHERE typeof(payload)='text'", [], |r| {
                    r.get(0)
                })?)
            })
            .await
            .unwrap();
        if text == 0 {
            break;
        }
    }
    let range = Query {
        start: Some((Utc::now() - chrono::Duration::days(35)).date_naive().to_string()),
        end: Some((Utc::now() + chrono::Duration::days(1)).date_naive().to_string()),
        timezone: Some("UTC".into()),
        ..Default::default()
    };
    let totals_before = store.dashboard(range.clone()).await.unwrap()["combined"]["totals"].clone();
    let initial_live = store.call(|c| Ok(storage_metrics(c)?.1)).await.unwrap();
    assert!(initial_live > 500_000, "expected >500 KB live DB, got {initial_live}");
    store.shutdown().await.unwrap();

    // Reopen with a cap at ~60% of initial live size and a 5-day floor.
    let cap = initial_live * 60 / 100;
    let store = Store::open_with_trim_grace(
        &p,
        64,
        RetentionPolicy { retention_days: 90, totals_retention_days: 0, max_bytes: cap, min_retention_days: 5 },
        Duration::ZERO,
    )
    .unwrap();
    let mut settled = None;
    for _ in 0..160 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Some(s) = store.database_stats()
            && !s.compressing
            && !s.trimming
            && s.live_bytes <= cap
            && s.free_bytes == 0
        {
            settled = Some(s);
            break;
        }
    }
    let stats = settled.expect("trimmer did not bring database under cap and reclaim free pages");
    assert!(stats.live_bytes <= cap, "live={} cap={cap}", stats.live_bytes);
    assert_eq!(stats.trim_blocked, None);
    assert!(stats.observations < 1_800, "expected older rows to be trimmed");
    assert_eq!(store.dashboard(range.clone()).await.unwrap()["combined"]["totals"], totals_before);
    assert!(store.accounting_available());
    store.shutdown().await.unwrap();

    // Now reopen with a cap smaller than 25 days of records and min_retention_days = 25:
    // it must stop at the floor and report AtRetentionFloor without deleting newer rows.
    let tiny_cap = stats.live_bytes / 3;
    let floor_ms = Utc::now().timestamp_millis() - 25 * 86_400_000;
    let store = Store::open_with_trim_grace(
        &p,
        64,
        RetentionPolicy { retention_days: 90, totals_retention_days: 0, max_bytes: tiny_cap, min_retention_days: 25 },
        Duration::ZERO,
    )
    .unwrap();
    let mut blocked = None;
    for _ in 0..160 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Some(s) = store.database_stats()
            && s.trim_blocked == Some(TrimBlocked::AtRetentionFloor)
        {
            blocked = Some(s);
            break;
        }
    }
    let blocked = blocked.expect("expected AtRetentionFloor when cap is below min_retention_days");
    assert!(!blocked.trimming);
    assert!(blocked.oldest_observation_at_ms.unwrap() >= floor_ms - 86_400_000);
    assert_eq!(store.dashboard(range).await.unwrap()["combined"]["totals"], totals_before);
    store.shutdown().await.unwrap();
}

/// Size trimming never runs while compression is busy, and CLI `open_existing` preserves
/// `max_database_mb` / `min_retention_days` without running background size trimming.
#[tokio::test]
async fn waits_for_compactor_and_cli_open_does_not_size_trim() {
    let p = temp("cli-and-compactor");
    let now = Utc::now().timestamp_millis();
    let store = Store::open_configured(
        &p,
        64,
        RetentionPolicy {
            retention_days: 90,
            totals_retention_days: 0,
            max_bytes: 2_000_000_000,
            min_retention_days: 14,
        },
        None,
    )
    .unwrap();
    let records = spaced_records(600, now - 40 * 86_400_000, 39 * 86_400_000);
    store.call(move |c| insert_batch(c, &records)).await.unwrap();

    // Direct unit check: Trimmer deletes nothing while compactor_busy = true.
    let count_after_busy = store
        .call(|c| {
            let mut trimmer = Trimmer::new(
                Path::new("unused"),
                true,
                true,
                RetentionPolicy {
                    retention_days: 90,
                    totals_retention_days: 0,
                    max_bytes: 1_000,
                    min_retention_days: 1,
                },
                Duration::ZERO,
                false,
            );
            let out = trimmer.tick(c, true);
            assert!(!out.changed_rows, "must not trim while compactor is busy");
            Ok(c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get::<_, i64>(0))?)
        })
        .await
        .unwrap();
    assert_eq!(count_after_busy, 600);
    store.shutdown().await.unwrap();

    // Set a tiny max_database_mb in usage_meta and open via CLI `open_existing`:
    // it must preserve the saved values and must NOT size-trim any records.
    {
        let c = Connection::open(&*p).unwrap();
        c.execute("UPDATE usage_meta SET value='1' WHERE key='max_database_mb'", []).unwrap();
    }
    let cli = Store::open_existing(&p, 64).unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    let (count, saved_max, saved_min): (i64, String, String) = cli
        .call(|c| {
            Ok((
                c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0))?,
                c.query_row("SELECT value FROM usage_meta WHERE key='max_database_mb'", [], |r| r.get(0))?,
                c.query_row("SELECT value FROM usage_meta WHERE key='min_retention_days'", [], |r| r.get(0))?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(count, 600, "CLI open_existing must not size-trim");
    assert_eq!(saved_max, "1");
    assert_eq!(saved_min, "14");
    cli.shutdown().await.unwrap();
}

/// Held reader pinning the WAL triggers backpressure instead of runaway deletes or
/// unbounded WAL growth, and non-incremental DBs stop deleting at `live_bytes <= max_bytes`.
#[tokio::test]
async fn held_reader_and_non_incremental_vacuum_behave_safely() {
    let p = temp("wal-and-non-inc");
    let now = Utc::now().timestamp_millis();
    let store = Store::open(&p, 64, 3650, None).unwrap();
    let records = spaced_records(1_000, now - 40 * 86_400_000, 39 * 86_400_000);
    store.call(move |c| insert_batch(c, &records)).await.unwrap();

    // Hold a read transaction on a second connection so WAL cannot be fully checkpointed.
    let reader = Connection::open_with_flags(&*p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    reader.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM usage_observations;").unwrap();

    // Generate WAL frames AFTER the reader began its snapshot so `checkpointed < log`.
    let extra = spaced_records(10, now - 86_400_000, 3_600_000)
        .into_iter()
        .map(|mut o| {
            o.source_event_id = format!("wal-pin-{}", o.source_event_id);
            o.response_id = Some(format!("wal-pin-{}", o.response_id.unwrap()));
            o
        })
        .collect::<Vec<_>>();
    store.call(move |c| insert_batch(c, &extra)).await.unwrap();

    let path_copy = p.to_path_buf();
    let policy =
        RetentionPolicy { retention_days: 90, totals_retention_days: 0, max_bytes: 1_000, min_retention_days: 1 };
    let (deleted_step1, deleted_step2, blocked, trimming_when_failed, fault_title) = store
        .call(move |c| {
            let mut trimmer = Trimmer::new(&path_copy, true, true, policy, Duration::ZERO, false);
            // Tiny WAL limit (1 byte) + immediate stuck threshold to test WAL backpressure.
            trimmer.set_limits_for_test(1, Duration::ZERO);
            let before: i64 = c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0))?;
            let _ = trimmer.tick(c, false);
            let mid: i64 = c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0))?;
            trimmer.next_step_at = Instant::now();
            let _ = trimmer.tick(c, false);
            let after: i64 = c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0))?;
            let stats = compact::stats(c, &path_copy, false, policy, trimmer.trimming(), trimmer.blocked())?;
            let fault = crate::push::storage_fault(Some(&stats), 2048).map(|f| f.title);
            Ok((before - mid, mid - after, trimmer.blocked(), trimmer.trimming(), fault))
        })
        .await
        .unwrap();
    assert_eq!(deleted_step1, 0, "WAL frames pinned by reader; must not delete");
    assert_eq!(deleted_step2, 0, "must stay paused while reader pins WAL");
    assert_eq!(blocked, Some(TrimBlocked::Failed));
    assert!(!trimming_when_failed, "trimming() must be false once Failed so stall fault surfaces");
    assert_eq!(fault_title.as_deref(), Some("Usage database trimming stalled"));
    assert!(store.accounting_available(), "trimmer backpressure must never mark accounting unavailable");

    // Once the reader exits, PASSIVE checkpoint drains all frames even though `-wal` stays
    // non-empty on disk until the next write; Trimmer must resume, delete rows, and clear Failed.
    drop(reader);
    let path_copy = p.to_path_buf();
    let (resumed_deleted, resumed_blocked) = store
        .call(move |c| {
            let mut trimmer = Trimmer::new(&path_copy, true, true, policy, Duration::ZERO, false);
            trimmer.set_limits_for_test(1, Duration::ZERO);
            trimmer.blocked = Some(TrimBlocked::Failed);
            trimmer.active_size_trim = true;
            let before: i64 = c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0))?;
            let out = trimmer.tick(c, false);
            let after: i64 = c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0))?;
            assert!(out.changed_rows, "Trimmer must resume once reader exits");
            Ok((before - after, trimmer.blocked()))
        })
        .await
        .unwrap();
    assert!(resumed_deleted > 0, "must delete rows after reader exits");
    assert_eq!(resumed_blocked, None, "progress must clear Failed");
    store.shutdown().await.unwrap();

    // Separate DB switched to auto_vacuum=NONE: verify NeedsVacuum triggers only when
    // main_file > max_bytes with free_pages > 0, never deletes live rows below cap,
    // and clears cleanly once Compactor::reclaim switches to INCREMENTAL.
    let p_none = temp("non-inc");
    let store = Store::open(&p_none, 64, 3650, None).unwrap();
    let records = spaced_records(1_000, now - 40 * 86_400_000, 39 * 86_400_000);
    store.call(move |c| insert_batch(c, &records)).await.unwrap();
    store.shutdown().await.unwrap();
    {
        let mut c = Connection::open(&*p_none).unwrap();
        configure_connection(&c).unwrap();
        c.execute_batch("PRAGMA auto_vacuum=NONE; VACUUM;").unwrap();
        // With 0 free pages, NeedsVacuum must NOT trigger even if cap is tiny (live_bytes > cap instead).
        let (_, live_full, free_full, inc) = storage_metrics(&c).unwrap();
        assert_eq!((inc, free_full), (0, 0));
        assert!(!needs_vacuum(inc, free_full, live_full + 100_000, live_full));

        let cutoff = now - 5 * 86_400_000;
        purge_conn(&mut c, cutoff, true).unwrap();
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        let (_, live, free, inc) = storage_metrics(&c).unwrap();
        assert_eq!(inc, 0);
        assert!(free > 0);
        let on_disk = main_file_bytes(&p_none);
        assert!(on_disk > live);
        let cap = (live + on_disk) / 2;
        let rows_before: i64 = c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0)).unwrap();
        let mut trimmer = Trimmer::new(
            &p_none,
            true,
            true,
            RetentionPolicy { retention_days: 90, totals_retention_days: 0, max_bytes: cap, min_retention_days: 1 },
            Duration::ZERO,
            false,
        );
        let out = trimmer.tick(&mut c, false);
        let rows_after: i64 = c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0)).unwrap();
        assert!(!out.changed_rows);
        assert_eq!(rows_after, rows_before, "must not delete live rows when live_bytes <= cap");
        assert_eq!(trimmer.blocked(), Some(TrimBlocked::NeedsVacuum));
        // Running Compactor::reclaim switches to INCREMENTAL and recheck_vacuum clears NeedsVacuum.
        let mut compactor = compact::Compactor::new(&p_none, false);
        compactor.reclaim(&mut c).unwrap();
        trimmer.recheck_vacuum(&c);
        assert_eq!(c.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        assert_eq!(trimmer.blocked(), None);
    }
}

/// Startup age retention deletes at most one chunk so lowering `retention-days` does not
/// block startup, and marks the background trimmer to finish the remaining rows.
#[tokio::test]
async fn startup_age_step_is_bounded_and_background_finishes() {
    let p = temp("startup-age");
    let now = Utc::now().timestamp_millis();
    let store = Store::open(&p, 64, 3650, None).unwrap();
    // 2,400 rows older than 10 days (exceeds TRIM_CHUNK_ROWS = 2,000) + 10 recent rows.
    let mut records = spaced_records(2_400, now - 40 * 86_400_000, 20 * 86_400_000);
    records.extend(spaced_records(10, now - 2 * 86_400_000, 86_400_000).into_iter().map(|mut o| {
        o.source_event_id = format!("recent-{}", o.source_event_id);
        o.response_id = Some(format!("recent-{}", o.response_id.unwrap()));
        o
    }));
    store.call(move |c| insert_batch(c, &records)).await.unwrap();
    store.shutdown().await.unwrap();

    // Reopen with retention_days = 10: startup does one chunk, background finishes the rest.
    let store = Store::open(&p, 64, 10, None).unwrap();
    let mut finished = false;
    for _ in 0..160 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let remaining: i64 = store
            .call(|c| Ok(c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0))?))
            .await
            .unwrap();
        if remaining == 10 {
            finished = true;
            break;
        }
    }
    assert!(finished, "background trimmer did not finish remaining expired rows");
    assert!(store.accounting_available());
    store.shutdown().await.unwrap();
}

/// A locked database during trimming logs and backs off without poisoning `accounting_available()`.
#[tokio::test]
async fn trimmer_lock_error_leaves_accounting_available() {
    let p = temp("trim-busy");
    let now = Utc::now().timestamp_millis();
    let store = Store::open(&p, 64, 3650, None).unwrap();
    let records = spaced_records(500, now - 40 * 86_400_000, 39 * 86_400_000);
    store.call(move |c| insert_batch(c, &records)).await.unwrap();

    let path_copy = p.to_path_buf();
    let policy =
        RetentionPolicy { retention_days: 90, totals_retention_days: 0, max_bytes: 1_000, min_retention_days: 1 };
    let (blocked, trimming, fault_title) = store
        .call(move |c| {
            // Take the competing write lock inside the writer callback so background
            // upkeep (`speed_backfill`, `health_checkpoint`) never collides with it.
            let locker = Connection::open(&path_copy)?;
            locker.execute_batch("BEGIN IMMEDIATE;")?;
            c.busy_timeout(Duration::from_millis(50))?;
            let mut trimmer = Trimmer::new(&path_copy, true, true, policy, Duration::ZERO, false);
            trimmer.set_limits_for_test(MAX_WAL_BYTES, Duration::ZERO);
            let out = trimmer.tick(c, false);
            assert!(!out.changed_rows);
            drop(locker);
            let stats = compact::stats(c, &path_copy, false, policy, trimmer.trimming(), trimmer.blocked())?;
            let fault = crate::push::storage_fault(Some(&stats), 2048).map(|f| f.title);
            // Restore the writer's normal busy timeout before releasing back to the worker loop.
            c.busy_timeout(Duration::from_secs(5))?;
            Ok((trimmer.blocked(), trimmer.trimming(), fault))
        })
        .await
        .unwrap();
    assert_eq!(blocked, Some(TrimBlocked::Failed));
    assert!(!trimming, "trimming() must be false once Failed");
    assert_eq!(fault_title.as_deref(), Some("Usage database trimming stalled"));
    assert!(store.accounting_available(), "trimmer error must never set health.error");
    store.shutdown().await.unwrap();
}

/// Steady-state traffic at `AtRetentionFloor` must not flap `trimming()` or `blocked()`,
/// and re-checks hourly instead of dropping the snapshot / rescanning stats every minute.
#[tokio::test]
async fn at_retention_floor_does_not_flap_when_rows_age_past_floor() {
    let p = temp("floor-no-flap");
    let now = Utc::now().timestamp_millis();
    let store = Store::open(&p, 64, 3650, None).unwrap();
    // 400 rows inside the last 5 days + 20 rows just older than 10 days.
    let mut records = spaced_records(400, now - 5 * 86_400_000, 4 * 86_400_000);
    records.extend(spaced_records(20, now - 11 * 86_400_000, 3_600_000).into_iter().map(|mut o| {
        o.source_event_id = format!("old-{}", o.source_event_id);
        o.response_id = Some(format!("old-{}", o.response_id.unwrap()));
        o
    }));
    store.call(move |c| insert_batch(c, &records)).await.unwrap();

    let path_copy = p.to_path_buf();
    let policy =
        RetentionPolicy { retention_days: 90, totals_retention_days: 0, max_bytes: 1_000, min_retention_days: 10 };
    store
        .call(move |c| {
            let mut trimmer = Trimmer::new(&path_copy, true, true, policy, Duration::ZERO, false);
            // Already blocked at floor; make hourly interval immediate (avoid subtracting
            // `HOURLY_CHECK` from `Instant::now()`, which can panic on freshly booted Windows).
            trimmer.blocked = Some(TrimBlocked::AtRetentionFloor);
            trimmer.set_intervals_for_test(Duration::ZERO, Duration::from_secs(60));
            let out1 = trimmer.tick(c, false);
            assert!(out1.changed_rows, "hourly tick trims rows past floor");
            assert_eq!(trimmer.blocked(), Some(TrimBlocked::AtRetentionFloor), "blocked stays AtRetentionFloor");
            assert!(!trimmer.trimming(), "trimming() stays false while AtRetentionFloor");
            // Restore real hourly interval so follow-up ticks don't re-trigger hourly_due.
            trimmer.set_intervals_for_test(HOURLY_CHECK, Duration::ZERO);
            // Reclaim step + next tick returning to floor must also keep blocked steady.
            trimmer.next_step_at = Instant::now();
            let _ = trimmer.tick(c, false);
            assert_eq!(trimmer.blocked(), Some(TrimBlocked::AtRetentionFloor));
            assert!(!trimmer.trimming());
            trimmer.next_step_at = Instant::now();
            let out3 = trimmer.tick(c, false);
            assert_eq!(trimmer.blocked(), Some(TrimBlocked::AtRetentionFloor));
            assert!(!trimmer.trimming());
            assert!(!out3.refresh_stats, "no redundant stats scan when staying AtRetentionFloor");
            // Even with idle_size_interval == ZERO, AtRetentionFloor must not re-scan between hourly ticks.
            trimmer.next_step_at = Instant::now();
            let out4 = trimmer.tick(c, false);
            assert!(!out4.changed_rows && !out4.refresh_stats);
            Ok(())
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();
}

/// A stall during cap-driven page reclamation (`live_bytes <= max_bytes < bytes_on_disk`)
/// must NOT reset `failing_since` across ticks, so `TrimBlocked::Failed` and the stalled
/// fault fire once `stuck_after` elapses.
#[tokio::test]
async fn reclaiming_for_cap_stall_raises_failed_fault_with_nonzero_timer() {
    let p = temp("reclaim-stall");
    let now = Utc::now().timestamp_millis();
    let store = Store::open(&p, 64, 3650, None).unwrap();
    let records = spaced_records(1_200, now - 40 * 86_400_000, 39 * 86_400_000);
    store.call(move |c| insert_batch(c, &records)).await.unwrap();
    // Shut down the background writer so Compactor::reclaim does not race to free pages.
    store.shutdown().await.unwrap();

    let mut c = Connection::open(&*p).unwrap();
    configure_connection(&c).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;").unwrap();
    // Delete most rows so `live_bytes < cap < bytes_on_disk` with `free_pages > 0` and `auto_vacuum = 2`.
    let cutoff = now - 5 * 86_400_000;
    purge_conn(&mut c, cutoff, true).unwrap();
    c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    let (_, live, free, inc) = storage_metrics(&c).unwrap();
    assert_eq!(inc, 2);
    assert!(free > 0, "expected free pages after purge");
    let on_disk = file_bytes(&p);
    assert!(on_disk > live, "expected free pages to make file larger than live: live={live} disk={on_disk}");
    let cap = (live + on_disk) / 2;

    // Hold a reader and add WAL frames so WAL checkpoint reports uncheckpointed frames.
    let reader = Connection::open_with_flags(&*p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    reader.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM usage_observations;").unwrap();
    let extra = spaced_records(5, now - 3_600_000, 600_000)
        .into_iter()
        .map(|mut o| {
            o.source_event_id = format!("reclaim-pin-{}", o.source_event_id);
            o.response_id = Some(format!("reclaim-pin-{}", o.response_id.unwrap()));
            o
        })
        .collect::<Vec<_>>();
    insert_batch(&mut c, &extra).unwrap();

    let policy =
        RetentionPolicy { retention_days: 90, totals_retention_days: 0, max_bytes: cap, min_retention_days: 1 };
    let mut trimmer = Trimmer::new(&p, true, true, policy, Duration::ZERO, false);
    // Non-zero stuck timer (30ms) across multiple ticks proves `failing_since` is preserved.
    trimmer.set_limits_for_test(1, Duration::from_millis(30));
    let _ = trimmer.tick(&mut c, false);
    assert_eq!(trimmer.blocked(), None, "not yet past stuck_after");
    assert!(trimmer.failing_since.is_some(), "stall timer must start during reclaim");
    std::thread::sleep(Duration::from_millis(40));
    trimmer.next_step_at = Instant::now();
    let _ = trimmer.tick(&mut c, false);
    let stats = compact::stats(&c, &p, false, policy, trimmer.trimming(), trimmer.blocked()).unwrap();
    let fault_title = crate::push::storage_fault(Some(&stats), 2048).map(|f| f.title);
    assert_eq!(trimmer.blocked(), Some(TrimBlocked::Failed));
    assert!(!trimmer.trimming(), "trimming() must flip false once reclaim stalls");
    assert_eq!(fault_title.as_deref(), Some("Usage database trimming stalled"));
    drop(reader);
}
