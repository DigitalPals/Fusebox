use super::super::types::Tokens;
use super::*;
fn event(source: &str, id: &str) -> Observation {
    let mut o = Observation::new(source, id.into(), "openai", Utc::now().timestamp_millis());
    o.actual_model = Some("gpt-6.1-sol".into());
    o.completeness = "complete".into();
    o.tokens = Tokens {
        input: Some(1000),
        cache_read: Some(100),
        cache_write: Some(0),
        output: Some(100),
        reasoning: Some(80),
        ..Default::default()
    };
    o
}
/// A database path inside its own temporary directory, removed with any SQLite sidecar files on drop.
struct TempDb {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
}
impl std::ops::Deref for TempDb {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.path
    }
}
impl AsRef<std::path::Path> for TempDb {
    fn as_ref(&self) -> &std::path::Path {
        &self.path
    }
}
impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn path(name: &str) -> TempDb {
    let dir = std::env::temp_dir().join(format!("fusebox-usage-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    TempDb { path: dir.join(format!("{name}.sqlite")), dir }
}
fn all() -> Query {
    Query {
        start: Some("2020-01-01".into()),
        end: Some((Utc::now() + chrono::Duration::days(1)).to_rfc3339()),
        ..Default::default()
    }
}
#[tokio::test]
async fn collector_limit_precedes_startup_and_concurrent_open_preserves_delete_mode() {
    let p = path("collector-startup-cap");
    let limit = 512 * 1024;
    let store = Store::open_collector(&p, limit).unwrap();
    let second = Store::open_collector(&p, limit).unwrap();
    for opened in [&store, &second] {
        opened
            .call(move |c| {
                assert_eq!(c.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?, "delete");
                let page: u64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
                let max: u64 = c.query_row("PRAGMA max_page_count", [], |r| r.get(0))?;
                assert_eq!(page * max, limit);
                Ok(())
            })
            .await
            .unwrap();
    }
    second.shutdown().await.unwrap();
    drop(second);
    store
        .call(|c| {
            c.execute_batch("CREATE TABLE cap_fixture(data BLOB)")?;
            loop {
                match c.execute("INSERT INTO cap_fixture VALUES(zeroblob(4096))", []) {
                    Ok(_) => {}
                    Err(e) => {
                        assert_eq!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::DiskFull));
                        break;
                    }
                }
            }
            Ok(())
        })
        .await
        .unwrap();
    let _ = store.shutdown().await;
    drop(store);
    let reopened = Store::open_collector(&p, limit);
    if let Ok(store) = reopened {
        assert_eq!(
            store.call(|c| Ok(c.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?)).await.unwrap(),
            "delete"
        );
        let _ = store.shutdown().await;
    }
    assert!(std::fs::metadata(&p).unwrap().len() <= limit);
    // A lower cap must reject before any catalogue/session/migration writes.
    // Every writer above has shut down, which closes its connection, so nothing
    // else can touch the file during this byte-for-byte nonmutation check.
    let before = Sha256::digest(std::fs::read(&p).unwrap());
    let error = Store::open_collector(&p, limit / 2).err().unwrap().to_string();
    assert!(error.contains("exceeds size limit"), "{error}");
    assert_eq!(Sha256::digest(std::fs::read(&p).unwrap()), before);
}
#[tokio::test]
async fn persists_more_than_ring_after_restart() {
    let p = path("restart");
    {
        let store = Store::open(&p, 1024, 90, None).unwrap();
        for i in 0..601 {
            assert!(store.enqueue(event("proxy", &i.to_string())));
        }
        store.flush().await.unwrap();
        assert_eq!(store.details(all()).await.unwrap()["total"], 601);
    }
    let store = Store::open(&p, 1024, 90, None).unwrap();
    let value = store.reference_summary(all()).await.unwrap();
    assert_eq!(value["proxy"]["observations"], 601);
}
#[tokio::test]
async fn reconcile_priority_order_and_equal_tokens_distinct() {
    for reverse in [false, true] {
        let p = path("reconcile");
        let store = Store::open(&p, 8, 90, None).unwrap();
        let mut trusted = event("proxy", "p");
        trusted.response_id = Some("r".into());
        trusted.account_id = Some("actual".into());
        let mut untrusted = event("codex", "i");
        untrusted.response_id = Some("r".into());
        untrusted.origin_id = "collector:bad".into();
        untrusted.account_id = Some("claimed".into());
        untrusted.tokens.output = Some(900);
        let distinct = event("proxy", "distinct");
        let v = if reverse { vec![untrusted, trusted, distinct] } else { vec![trusted, untrusted, distinct] };
        store.call(move |c| insert_batch(c, &v)).await.unwrap();
        let summary = store.reference_summary(all()).await.unwrap();
        assert_eq!(summary["proxy"]["observations"], 2);
        assert_eq!(summary["proxy"]["tokens"]["output"], 200);
        assert_eq!(summary["proxy"]["conflicts"], 1);
        assert_eq!(summary["sources"][2]["observations"], 1);
    }
}
#[tokio::test]
async fn copy_revision_purge_and_atomic_checkpoint() {
    let p = path("copy");
    let store = Store::open(&p, 8, 90, None).unwrap();
    let a = event("claude_code", "msg-stable");
    let mut b = a.clone();
    b.origin_id = "collector:copy".into();
    let mut revision = a.clone();
    revision.tokens.output = Some(200);
    let stamp = a.event_at_ms;
    store
        .call(move |c| {
            let tx = c.transaction()?;
            tx.execute_batch("CREATE TABLE checkpoint(n INTEGER);")?;
            tx.commit()?;
            c.execute_batch("BEGIN IMMEDIATE")?;
            let value = insert_batch(c, &[a.clone(), b, revision, a])?;
            c.execute("INSERT INTO checkpoint VALUES(1)", [])?;
            c.execute_batch("COMMIT")?;
            Ok(value)
        })
        .await
        .unwrap();
    let summary = store.reference_summary(all()).await.unwrap();
    assert_eq!(summary["sources"][1]["observations"], 1);
    assert_eq!(summary["sources"][1]["source_record_count"], 3);
    assert_eq!(summary["sources"][1]["tokens"]["output"], 200);
    store.purge(stamp + 1).await.unwrap();
    let mut replay = event("claude_code", "msg-stable");
    replay.event_at_ms = stamp;
    assert_eq!(store.call(move |c| insert_batch(c, &[replay])).await.unwrap()["purged"], 1);
    assert_eq!(store.details(all()).await.unwrap()["total"], 0);
}
#[test]
fn exact_price_cache_reasoning_thresholds_and_historical() {
    let c = Catalogue::provider_fixture();
    let mut a = event("proxy", "a");
    assert_eq!(c.price(&a).cost_nanos, Some(3_010_000));
    a.tokens.reasoning = Some(0);
    assert_eq!(c.price(&a).cost_nanos, Some(3_010_000));
    a.tokens.input = Some(271900);
    assert_eq!(c.price(&a).cost_nanos, Some(544_810_000));
    a.tokens.input = Some(271901);
    assert_eq!(c.price(&a).cost_nanos, Some(1_089_124_000));
    a.event_at_ms = 1_700_000_000_000;
    let old = c.price(&a);
    assert_eq!(
        (old.basis.as_str(), old.cost_nanos, old.backdated),
        ("current_rate_equivalent", Some(1_089_124_000), true)
    );
    a = event("proxy", "b");
    a.provider = "anthropic".into();
    a.actual_model = Some("claude-sonnet-4-6".into());
    a.tokens.cache_write = Some(300);
    a.tokens.write_5m = Some(200);
    a.tokens.write_1h = Some(100);
    assert_eq!(c.price(&a).cost_nanos, Some(5_880_000));
    a.tokens.write_1h = None;
    assert_eq!(c.price(&a).basis, "unknown_cache_write_ttl");
}
#[tokio::test]
async fn bounds_and_dst() {
    let p = path("bounds");
    let store = Store::open(&p, 8, 90, None).unwrap();
    let mut o = event("proxy", "invalid");
    o.tokens.output = Some(1);
    assert!(!store.enqueue(o));
    assert_eq!(store.health()["rejected"], 1);
    assert_eq!(store.health()["state"], "degraded");
    assert!(store.reference_summary(Query { timezone: Some("Nope".into()), ..Default::default() }).await.is_err());
    let q = Query {
        start: Some("2026-03-29".into()),
        end: Some("2026-03-30".into()),
        timezone: Some("Europe/Amsterdam".into()),
        ..Default::default()
    };
    let r = range(&q).unwrap();
    assert_eq!(r.end - r.start, 23 * 3600 * 1000);
    let q = Query {
        start: Some("2026-10-25".into()),
        end: Some("2026-10-26".into()),
        timezone: Some("Europe/Amsterdam".into()),
        ..Default::default()
    };
    let r = range(&q).unwrap();
    assert_eq!(r.end - r.start, 25 * 3600 * 1000);
}
#[tokio::test]
async fn disk_failure_visible_and_migration_fail_closed() {
    let p = path("failure");
    let store = Store::open(&p, 8, 90, None).unwrap();
    store
        .call(|c| {
            c.pragma_update(None, "query_only", true)?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(store.enqueue(event("proxy", "lost")));
    assert!(store.flush().await.is_err());
    assert!(store.health()["writer_errors"].as_u64().unwrap() >= 1);
    assert_eq!(store.health()["dropped"], 1);
    let p = path("version");
    let c = Connection::open(&p).unwrap();
    c.pragma_update(None, "user_version", 999).unwrap();
    assert!(Store::open(&p, 8, 90, None).is_err());
}

#[tokio::test]
async fn bounded_queue_nonblocking_and_durable_ordering() {
    let p = path("queue");
    let store = Store::open(&p, 2, 90, None).unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let task = tokio::spawn(async move {
        blocker
            .call(move |_| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .await
            .unwrap();
    });
    started_rx.await.unwrap();
    let start = std::time::Instant::now();
    assert!(store.enqueue(event("proxy", "one")));
    assert!(store.enqueue(event("proxy", "two")));
    assert!(!store.enqueue(event("proxy", "three")));
    assert!(start.elapsed() < std::time::Duration::from_millis(100));
    assert_eq!(store.health()["queue_depth"], 2);
    assert_eq!(store.health()["dropped"], 1);
    release_tx.send(()).unwrap();
    task.await.unwrap();
    store.flush().await.unwrap();
    assert_eq!(store.details(all()).await.unwrap()["total"], 2);
}
#[tokio::test]
async fn durable_transaction_rollback_and_request_id_namespace() {
    let p = path("atomic");
    let store = Store::open(&p, 8, 90, None).unwrap();
    let a = event("proxy", "rollback");
    assert!(
        store
            .call(move |c| -> Result<()> {
                c.execute_batch("BEGIN IMMEDIATE")?;
                insert_batch(c, &[a])?;
                bail!("checkpoint failed")
            })
            .await
            .is_err()
    );
    assert_eq!(store.details(all()).await.unwrap()["total"], 0);
    let mut proxy = event("proxy", "p");
    proxy.response_id = Some("same-text".into());
    let mut local = event("codex", "l");
    local.provider_request_id = Some("same-text".into());
    store.call(move |c| insert_batch(c, &[proxy, local])).await.unwrap();
    assert_eq!(store.reference_summary(all()).await.unwrap()["proxy"]["conflicts"], 0);
}
#[test]
fn overflow_missing_unsupported_regions_tools_and_catalogue_validation() {
    let c = Catalogue::provider_fixture();
    let mut a = event("proxy", "a");
    assert!(c.price(&a).partial);
    a.service_tier = Some("standard".into());
    a.inference_geo = Some("global".into());
    assert!(!c.price(&a).partial);
    a.inference_geo = Some("us-only".into());
    assert_eq!(c.price(&a).cost_nanos, Some(3_311_000));
    a.inference_geo = Some("unknown".into());
    assert_eq!(c.price(&a).basis, "unsupported_inference_region");
    a.inference_geo = None;
    a.service_tier = Some("unverified-contract-tier".into());
    assert_eq!(c.price(&a).basis, "unsupported_service_tier");
    a.service_tier = None;
    a.numeric_metadata.insert("image_tokens".into(), 1);
    assert_eq!(c.price(&a).basis, "unsupported_modality_or_tools");
    a.numeric_metadata.clear();
    a.tokens.input = None;
    assert_eq!(c.price(&a).basis, "missing_tokens");
    a.tokens.input = Some(super::super::types::MAX_TOKENS + 1);
    assert!(a.validate().is_err());
    a.tokens.input = Some(2);
    let mut huge = c.clone();
    for rate in &mut huge.rates {
        rate.input_nanos_per_token = i64::MAX;
    }
    assert_eq!(huge.price(&a).cost_nanos, None);
    let mut duplicate = c.clone();
    duplicate.rates.push(duplicate.rates[0].clone());
    let p = path("rates");
    std::fs::write(&p, serde_json::to_vec(&duplicate).unwrap()).unwrap();
    assert!(Catalogue::load(Some(&p)).is_err());
}
#[tokio::test]
async fn ingestion_metadata_only_and_price_snapshot_immutable() {
    let p = path("snapshot");
    let store = Store::open(&p, 8, 90, None).unwrap();
    let a = event("proxy", "a");
    store.call(move |c| insert_batch(c, &[a])).await.unwrap();
    let before = store.details(all()).await.unwrap();
    let override_file = path("override");
    let mut c = Catalogue::load(None).unwrap();
    c.version = "local-test-override".into();
    for rate in &mut c.rates {
        rate.input_nanos_per_token = 99;
    }
    std::fs::write(&override_file, serde_json::to_vec(&c).unwrap()).unwrap();
    let reopened = Store::open(&p, 8, 90, Some(&*override_file)).unwrap();
    let after = reopened.details(all()).await.unwrap();
    assert_eq!(before["items"][0]["pricing_snapshot"], after["items"][0]["pricing_snapshot"]);
    let mut invalid = serde_json::to_value(event("codex", "bad")).unwrap();
    invalid["prompt"] = json!("must never persist");
    assert!(serde_json::from_value::<Observation>(invalid).is_err());
}
/// SQLite 3.51+ prepares a cached statement again whenever a newly bound value could
/// change its plan, unless plans are fixed per statement. The rebuild of an entry runs
/// for every new record, so it must be prepared once, not once per run.
#[tokio::test]
async fn inserting_records_does_not_prepare_the_entry_rebuild_again() {
    let p = path("reprepare");
    let store = Store::open(&p, 1024, 90, None).unwrap();
    let events = (0..200)
        .map(|i| {
            let mut o = event("proxy", &i.to_string());
            o.logical_request_id = Some(format!("request-{i}"));
            o.response_id = Some(format!("resp-{i}"));
            o
        })
        .collect::<Vec<_>>();
    store.call(move |c| insert_batch(c, &events)).await.unwrap();
    // Second observation for each canonical key exercises the full winner-rebuild path too.
    let duplicates = (0..200)
        .map(|i| {
            let mut o = event("proxy", &format!("dup-{i}"));
            o.logical_request_id = Some(format!("request-{i}"));
            o.response_id = Some(format!("resp-{i}"));
            o
        })
        .collect::<Vec<_>>();
    store.call(move |c| insert_batch(c, &duplicates)).await.unwrap();
    let (first_counts, rebuild_counts) = store
        .call(|c| {
            let first = c.prepare_cached(&ENTRY_FIRST_SQL)?;
            let first_counts = (
                first.get_status(rusqlite::StatementStatus::Run),
                first.get_status(rusqlite::StatementStatus::RePrepare),
            );
            let rebuild = c.prepare_cached(&ENTRY_REBUILD_SQL)?;
            let rebuild_counts = (
                rebuild.get_status(rusqlite::StatementStatus::Run),
                rebuild.get_status(rusqlite::StatementStatus::RePrepare),
            );
            Ok((first_counts, rebuild_counts))
        })
        .await
        .unwrap();
    assert!(first_counts.0 >= 200, "the fast-path first-entry insert ran for each record: {first_counts:?}");
    assert_eq!(first_counts.1, 0, "first-entry insert prepared again on new values: {first_counts:?}");
    assert!(rebuild_counts.0 >= 200, "the cached rebuild ran for each duplicate record: {rebuild_counts:?}");
    assert_eq!(rebuild_counts.1, 0, "rebuild prepared again on new values: {rebuild_counts:?}");
}
#[tokio::test]
async fn generated_history_measurement() {
    let p = path("performance");
    let store = Store::open(&p, 1024, 90, None).unwrap();
    let start = std::time::Instant::now();
    let base_ms = Utc::now().timestamp_millis();
    for chunk in 0..50 {
        let events = (0..2000)
            .map(|i| {
                let id = chunk * 2000 + i;
                let mut o = event(if id % 3 == 0 { "codex" } else { "proxy" }, &id.to_string());
                o.event_at_ms = base_ms - i64::from(id) * 1000;
                o.logical_request_id = Some(format!("request-{}", id / 2));
                o.attempt_id = Some(format!("attempt-{id}"));
                o
            })
            .collect::<Vec<_>>();
        store.call(move |c| insert_batch(c, &events)).await.unwrap();
    }
    let ingest = start.elapsed();
    store.flush().await.unwrap();
    let start = std::time::Instant::now();
    let summary = store.reference_summary(Query::default()).await.unwrap();
    let query = start.elapsed();
    let start = std::time::Instant::now();
    let dashboard = store.dashboard(Query::default()).await.unwrap();
    let dashboard_query = start.elapsed();
    assert_eq!(dashboard["combined"]["totals"]["observations"], summary["combined"]["totals"]["observations"]);
    assert_eq!(dashboard["combined"]["totals"]["tokens"], summary["combined"]["totals"]["tokens"]);
    assert_eq!(
        dashboard["combined"]["totals"]["estimated_cost_nanos"],
        summary["combined"]["totals"]["estimated_cost_nanos"]
    );
    let start = std::time::Instant::now();
    let empty = store
        .reference_summary(Query {
            start: Some("2026-01-01".into()),
            end: Some("2026-01-02".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(empty["proxy"]["observations"], 0);
    let empty_query = start.elapsed();
    let start = std::time::Instant::now();
    let narrow = store
        .reference_summary(Query {
            start: Some(DateTime::from_timestamp_millis(base_ms - 1000).unwrap().to_rfc3339()),
            end: Some(DateTime::from_timestamp_millis(base_ms + 1).unwrap().to_rfc3339()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        narrow["sources"][0]["observations"].as_i64().unwrap() + narrow["sources"][2]["observations"].as_i64().unwrap(),
        2
    );
    let narrow_query = start.elapsed();
    let querying = store.clone();
    let active = tokio::spawn(async move { querying.dashboard(Query::default()).await.unwrap() });
    for i in 0..1000 {
        assert!(store.enqueue(event("proxy", &format!("concurrent-{i}"))));
        if i % 10 == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }
    active.await.unwrap();
    store.flush().await.unwrap();
    assert_eq!(store.health()["dropped"], 0);
    let start = std::time::Instant::now();
    assert_eq!(store.details(Query::default()).await.unwrap()["total"], 101000);
    let page = start.elapsed();
    println!(
        "SYNTHETIC 100000 records: insert={ingest:?}; summary={query:?}; dashboard={dashboard_query:?}; empty={empty_query:?}; narrow2={narrow_query:?}; concurrent1000_dropped=0; details100={page:?}; database_bytes={}; proxy_entries={}",
        std::fs::metadata(&p).unwrap().len(),
        summary["proxy"]["observations"]
    );
}
#[tokio::test]
async fn admin_preserves_settings_and_suppression_is_origin_scoped() {
    let p = path("admin");
    let store = Store::open(&p, 8, 365, None).unwrap();
    let mut a = event("codex", "counter:stable");
    a.origin_id = "collector:a".into();
    let mut b = a.clone();
    b.origin_id = "collector:b".into();
    store.call(move |c| insert_batch(c, &[a, b])).await.unwrap();
    store
        .call(|c| {
            suppress_origin_event(
                c,
                "codex",
                "counter:stable",
                "collector:a",
                "modern response supersedes cumulative fallback",
            )
        })
        .await
        .unwrap();
    assert_eq!(store.reference_summary(all()).await.unwrap()["sources"][2]["observations"], 1);
    store
        .call(|c| suppress_source_event(c, "codex", "counter:stable", "all native fallback superseded"))
        .await
        .unwrap();
    assert_eq!(store.reference_summary(all()).await.unwrap()["sources"][2]["observations"], 0);
    assert_eq!(store.details(all()).await.unwrap()["total"], 2);
    let admin = Store::open_existing(&p, 8).unwrap();
    assert_eq!(
        admin
            .call(|c| Ok(
                c.query_row("SELECT value FROM usage_meta WHERE key='retention_days'", [], |r| r.get::<_, String>(0))?
            ))
            .await
            .unwrap(),
        "365"
    );
}
#[tokio::test]
async fn bad_queries_and_reads_never_corrupt_writer_health() {
    let p = path("health");
    let store = Store::open(&p, 8, 90, None).unwrap();
    assert!(store.reference_summary(Query { timezone: Some("Invalid".into()), ..Default::default() }).await.is_err());
    assert!(
        store
            .call(|c| Ok(
                c.query_row("SELECT value FROM usage_meta WHERE key='unknown'", [], |r| r.get::<_, String>(0))?
            ))
            .await
            .is_err()
    );
    assert_eq!(store.health()["writer_errors"], 0);
    assert_eq!(store.health()["state"], "healthy");
    assert!(store.enqueue(event("proxy", "one")));
    store.flush().await.unwrap();
    let before = store.health()["last_commit_at_ms"].clone();
    tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    store.reference_summary(Query::default()).await.unwrap();
    store.call(|_| Ok(())).await.unwrap();
    assert_eq!(store.health()["last_commit_at_ms"], before);
}
#[tokio::test]
async fn distinct_known_accounts_never_collapse_shared_response_claim() {
    let p = path("accounts");
    let store = Store::open(&p, 8, 90, None).unwrap();
    let mut a = event("proxy", "a");
    a.response_id = Some("same".into());
    a.account_id = Some("account-a".into());
    let mut b = a.clone();
    b.source_event_id = "b".into();
    b.account_id = Some("account-b".into());
    store.call(move |c| insert_batch(c, &[a, b])).await.unwrap();
    let value = store.reference_summary(all()).await.unwrap();
    assert_eq!(value["proxy"]["observations"], 2);
    assert_eq!(value["proxy"]["conflicts"], 2);
}
#[tokio::test]
async fn logical_requests_and_attempts_are_independent_of_replayed_charges() {
    let p = path("lifecycle");
    let store = Store::open(&p, 8, 90, None).unwrap();
    let mut a = event("proxy", "first-client");
    a.response_id = Some("idempotent-response".into());
    a.account_id = Some("same-account".into());
    a.logical_request_id = Some("logical-one".into());
    a.attempt_id = Some("attempt-one".into());
    let mut b = a.clone();
    b.source_event_id = "second-client".into();
    b.logical_request_id = Some("logical-two".into());
    b.attempt_id = Some("attempt-two".into());
    store.call(move |c| insert_batch(c, &[a, b])).await.unwrap();
    let value = store.reference_summary(all()).await.unwrap();
    assert_eq!(value["proxy"]["observations"], 1);
    assert_eq!(value["proxy"]["tokens"]["input"], 1000);
    assert_eq!(value["proxy"]["logical_requests"], 2);
    assert_eq!(value["proxy"]["attempts"], 2);
    assert_eq!(value["sources"][0]["logical_requests"], 2);
    assert_eq!(value["trend"][0]["logical_requests"], 2);
    assert_eq!(value["trend"][0]["attempts"], 2);
    let mut a = event("proxy", "retry-one");
    a.response_id = Some("retry-response-one".into());
    a.logical_request_id = Some("logical-retry".into());
    a.attempt_id = Some("retry-attempt-one".into());
    let mut b = a.clone();
    b.source_event_id = "retry-two".into();
    b.response_id = Some("retry-response-two".into());
    b.attempt_id = Some("retry-attempt-two".into());
    store.call(move |c| insert_batch(c, &[a, b])).await.unwrap();
    let value = store.reference_summary(all()).await.unwrap();
    assert_eq!(value["proxy"]["observations"], 3);
    assert_eq!(value["proxy"]["logical_requests"], 3);
    assert_eq!(value["proxy"]["attempts"], 4);
    assert_eq!(value["proxy"]["tokens"]["input"], 3000);
}
#[tokio::test]
async fn replay_lifecycle_counts_respect_raw_date_and_client_filters() {
    let p = path("lifecycle-range");
    let store = Store::open(&p, 8, 3650, None).unwrap();
    let mut a = event("proxy", "first-day");
    a.response_id = Some("shared-response".into());
    a.account_id = Some("same-account".into());
    a.logical_request_id = Some("one".into());
    a.attempt_id = Some("one".into());
    a.client_id = Some("client-one".into());
    a.event_at_ms = boundary("2026-10-05T10:00:00Z", &crate::zone::Zone::utc()).unwrap();
    let mut b = a.clone();
    b.source_event_id = "second-day".into();
    b.logical_request_id = Some("two".into());
    b.attempt_id = Some("two".into());
    b.client_id = Some("client-two".into());
    b.event_at_ms = boundary("2026-10-06T10:00:00Z", &crate::zone::Zone::utc()).unwrap();
    store.call(move |c| insert_batch(c, &[a, b])).await.unwrap();
    let value = store.reference_summary(all()).await.unwrap();
    assert_eq!(value["trend"].as_array().unwrap().len(), 2);
    for day in value["trend"].as_array().unwrap() {
        assert_eq!(day["logical_requests"], 1);
        assert_eq!(day["attempts"], 1);
    }
    let value = store.reference_summary(Query { client: Some("client-two".into()), ..all() }).await.unwrap();
    assert_eq!(value["proxy"]["logical_requests"], 1);
    assert_eq!(value["proxy"]["attempts"], 1);
    let mut unknown = event("proxy", "unknown");
    unknown.logical_request_id = None;
    unknown.attempt_id = None;
    store.call(move |c| insert_batch(c, &[unknown.clone(), unknown])).await.unwrap();
    let value = store.reference_summary(all()).await.unwrap();
    assert_eq!(value["proxy"]["logical_requests_unknown"], 1);
    assert_eq!(value["proxy"]["attempts_unknown"], 1);
    assert_eq!(value["proxy"]["attempts"], 2);
}
#[tokio::test]
async fn durable_gaps_and_unclean_or_concurrent_sessions_survive_restart() {
    let p = path("durable-gaps");
    let store = Store::open(&p, 1, 90, None).unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let task = tokio::spawn(async move {
        blocker
            .call(move |_| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .await
            .unwrap();
    });
    started_rx.await.unwrap();
    assert!(store.enqueue(event("proxy", "accepted")));
    assert!(!store.enqueue(event("proxy", "dropped")));
    assert_eq!(store.health()["state"], "degraded");
    release_tx.send(()).unwrap();
    task.await.unwrap();
    store.flush().await.unwrap();
    let concurrent = Store::open_existing(&p, 8).unwrap();
    assert_eq!(concurrent.health()["historical_gap"]["dropped"], 1);
    assert_eq!(concurrent.health()["state"], "degraded");
    assert!(concurrent.health()["recovery_warning"].as_str().unwrap().contains("concurrent"));
    concurrent.shutdown().await.unwrap();
    store.shutdown().await.unwrap();
    assert!(!store.enqueue(event("proxy", "after-shutdown")));
    store.shutdown().await.unwrap();
    assert_eq!(store.health()["state"], "stopped");
    let reopened = Store::open_existing(&p, 8).unwrap();
    assert_eq!(reopened.health()["historical_gap"], json!({"dropped":1,"rejected":0,"writer_errors":0}));
    assert!(reopened.health()["last_gap_session_started_at_ms"].is_i64());
    assert!(reopened.health()["recovery_warning"].is_null());
    assert_eq!(reopened.health()["state"], "healthy");
    assert_eq!(reopened.health()["dropped"], 0);
    reopened.health.fail(&anyhow!("write failed"));
    assert_eq!(reopened.health()["state"], "degraded");
    assert_eq!(reopened.health()["writer_errors"], 1);
    reopened.shutdown().await.unwrap();
    let restored = Store::open_existing(&p, 8).unwrap();
    assert_eq!(restored.health()["state"], "healthy");
    assert_eq!(restored.health()["historical_gap"], json!({"dropped":1,"rejected":0,"writer_errors":1}));
    restored.shutdown().await.unwrap();
    let clean = path("clean-shutdown");
    let store = Store::open(&clean, 8, 90, None).unwrap();
    assert!(store.enqueue(event("proxy", "a")));
    store.shutdown().await.unwrap();
    let reopened = Store::open_existing(&clean, 8).unwrap();
    assert!(reopened.health()["recovery_warning"].is_null());
    assert!(reopened.health()["last_gap_session_started_at_ms"].is_null());
    assert_eq!(reopened.health()["state"], "healthy");
    reopened.shutdown().await.unwrap();
}
#[tokio::test]
async fn shutdown_closes_the_writer_before_returning() {
    let p = path("shutdown-closes");
    let mut wal = p.to_path_buf().into_os_string();
    wal.push("-wal");
    let store = Store::open(&p, 8, 90, None).unwrap();
    assert!(store.enqueue(event("proxy", "a")));
    store.flush().await.unwrap();
    assert!(std::path::Path::new(&wal).exists());
    store.shutdown().await.unwrap();
    // The handle is still alive, yet its connection has closed: the last close
    // checkpointed the WAL into the database file and removed it.
    assert!(!std::path::Path::new(&wal).exists());
    // Its lock is released too, so `usage compact` or `downgrade` can start at once.
    assert!(compact::lock(&p, true).is_ok());
    assert!(store.call(|_| Ok(())).await.is_err());
    assert_eq!(store.health()["state"], "stopped");
    store.shutdown().await.unwrap();
    let reopened = Store::open_existing(&p, 8).unwrap();
    assert_eq!(reopened.details(all()).await.unwrap()["total"], 1);
    assert_eq!(reopened.health()["state"], "healthy");
    reopened.shutdown().await.unwrap();
}
#[tokio::test]
async fn large_exact_integer_cost_overflow_returns_explicit_null() {
    let p = path("aggregate-overflow");
    let store = Store::open(&p, 8, 90, None).unwrap();
    let records = (0..200)
        .map(|i| {
            let mut o = event("codex", &i.to_string());
            o.actual_model = Some("gpt-6-astra".into());
            o.tokens.input = Some(0);
            o.tokens.cache_read = Some(0);
            o.tokens.output = Some(1_000_000_000_000);
            o.tokens.reasoning = Some(0);
            o
        })
        .collect::<Vec<_>>();
    store.call(move |c| insert_batch(c, &records)).await.unwrap();
    let value = store.reference_summary(all()).await.unwrap();
    let source = &value["sources"][2];
    assert_eq!(source["observations"], 200);
    assert_eq!(source["unpriced"], 0);
    assert_eq!(source["aggregation_overflow"], true);
    assert!(source["estimated_cost_nanos"].is_null());
    assert!(source["known_cost_nanos"].is_null());
    assert_eq!(source["tokens"]["output"], 200_000_000_000_000_u64);
    assert_dashboard_matches(&store, all()).await;
    assert_eq!(store.details(all()).await.unwrap()["total"], 200);
    assert_eq!(store.health()["writer_errors"], 0);
    store.shutdown().await.unwrap();
}

// Compare independent SQL and streaming implementations at their shared contract.
// The reference has no per-client models; rollups and a full scan must agree on them.
fn dashboard_metrics(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for key in [
                "logical_requests",
                "attempts",
                "logical_requests_unknown",
                "attempts_unknown",
                "trends",
                "models",
                "unpriced_reasons",
                "summarized_before_ms",
            ] {
                fields.remove(key);
            }
            for value in fields.values_mut() {
                dashboard_metrics(value);
            }
        }
        Value::Array(values) => {
            for value in values {
                dashboard_metrics(value);
            }
        }
        _ => {}
    }
}
async fn assert_dashboard_matches(store: &Store, q: Query) {
    let mut full = store.reference_summary(q.clone()).await.unwrap();
    let mut fast = store.dashboard(q).await.unwrap();
    dashboard_metrics(&mut full);
    dashboard_metrics(&mut fast);
    for field in ["range", "combined", "facets"] {
        assert_eq!(fast[field], full[field], "dashboard contract differs at {field}");
    }
    for field in ["version", "verified_at"] {
        assert_eq!(fast["pricing"][field], full["pricing"][field]);
    }
}

#[tokio::test]
async fn unpriced_reasons_separate_missing_evidence_from_rates_with_source_deduplication() {
    let p = path("unpriced-reasons");
    let store = Store::open(&p, 64, 3650, None).unwrap();
    let at = boundary("2026-10-01T12:00:00Z", &crate::zone::Zone::utc()).unwrap();
    let mut priced = event("proxy", "priced");
    priced.event_at_ms = at;
    priced.response_id = Some("shared-priced-response".into());
    priced.account_id = Some("test-account".into());
    let mut missing = event("proxy", "cancelled");
    missing.event_at_ms = at;
    missing.actual_model = Some("unknown-model-without-usage".into());
    missing.tokens = Tokens::default();
    missing.completeness = "missing".into();
    missing.status = Some(499);
    let mut incomplete = event("proxy", "incomplete");
    incomplete.event_at_ms = at;
    incomplete.tokens.cache_read = None;
    incomplete.completeness = "partial".into();
    let mut no_rate = event("proxy", "internal-model");
    no_rate.event_at_ms = at;
    no_rate.actual_model = Some("codex-auto-review".into());
    let mut reported = event("claude_code", "reported-cost-without-tokens");
    reported.event_at_ms = at;
    reported.provider = "anthropic".into();
    reported.tokens = Tokens::default();
    reported.completeness = "missing".into();
    reported.numeric_metadata.insert("reported_cost_nanos".into(), 42_000);
    let mut matched = event("codex", "imported-missing-copy");
    matched.event_at_ms = at;
    matched.response_id = priced.response_id.clone();
    matched.tokens = Tokens::default();
    matched.completeness = "missing".into();
    let mut outside = missing.clone();
    outside.source_event_id = "outside-window".into();
    outside.event_at_ms = at + 2 * 86_400_000;
    store
        .call(move |c| insert_batch(c, &[priced, missing, incomplete, no_rate, reported, matched, outside]))
        .await
        .unwrap();
    let q = Query {
        start: Some("2026-10-01".into()),
        end: Some("2026-10-02".into()),
        timezone: Some("UTC".into()),
        ..Default::default()
    };
    let value = store.dashboard(q.clone()).await.unwrap();
    let totals = &value["combined"]["totals"];
    assert_eq!(totals["observations"], 5);
    assert_eq!(totals["unpriced"], 3);
    assert_eq!(totals["matched"], 1);
    assert_eq!(totals["missing_usage"], 2, "a reported price may coexist with missing tokens");
    assert_eq!(totals["unpriced_reasons"], json!({"missing_usage":1,"incomplete_usage":1,"unknown_model":1}));
    for model in value["combined"]["breakdowns"]["model"].as_array().unwrap() {
        let sum: i64 = model["unpriced_reasons"].as_object().unwrap().values().map(|v| v.as_i64().unwrap()).sum();
        assert_eq!(sum, model["unpriced"].as_i64().unwrap());
    }
    assert_eq!(value, store.dashboard_scan(q.clone()).await.unwrap());
    let only_imported = Query { source: Some("codex".into()), ..q.clone() };
    let imported = store.dashboard(only_imported).await.unwrap();
    assert_eq!(imported["combined"]["totals"]["observations"], 0);
    assert_eq!(imported["combined"]["totals"]["unpriced_reasons"], json!({}));
    let only_unknown = Query { model: Some("codex-auto-review".into()), ..q };
    let filtered = store.dashboard(only_unknown).await.unwrap();
    assert_eq!(filtered["combined"]["totals"]["unpriced_reasons"], json!({"unknown_model":1}));
    store.call(|c| {
        let plan: String = c.query_row("EXPLAIN QUERY PLAN SELECT event_at_ms,pricing_basis FROM usage_entries WHERE cost_nanos IS NULL AND event_at_ms>=0 AND event_at_ms<2000000000000", [], |row|row.get(3))?;
        assert!(plan.contains("usage_entries_unpriced_time"), "{plan}");
        Ok(())
    }).await.unwrap();
    store.shutdown().await.unwrap();
}
#[tokio::test]
async fn dashboard_matches_full_summary_with_overlap_revisions_filters_and_fresh_writes() {
    let p = path("dashboard-equivalence");
    let store = Store::open(&p, 64, 3650, None).unwrap();
    let enrollment = super::super::collector::enroll(&store, "Test laptop".into()).await.unwrap();
    let origin = format!("collector:{}", enrollment["collector"]["id"].as_str().unwrap());
    let mut records = Vec::new();
    for i in 0..40 {
        let mut o = event(["proxy", "codex", "claude_code"][i % 3], &format!("dashboard-{i}"));
        o.event_at_ms = boundary("2026-10-01T22:00:00Z", &crate::zone::Zone::utc()).unwrap() + i as i64 * 3_600_000;
        o.provider = if i % 2 == 0 { "anthropic" } else { "openai" }.into();
        o.actual_model =
            if i % 5 == 0 { None } else { Some(if i % 2 == 0 { "claude-sonnet-4-6" } else { "gpt-6.1-sol" }.into()) };
        o.account_id = (i % 4 != 0).then(|| format!("account-{}", i % 3));
        o.client_id = (i % 7 == 0).then(|| "named-client".into());
        if i % 3 != 0 {
            o.origin_id = origin.clone();
        }
        if i % 11 == 0 {
            o.tokens = Tokens::default();
            o.completeness = "missing".into();
        } else if i % 5 == 0 {
            o.tokens.cache_write = None;
            o.completeness = "partial".into();
        }
        records.push(o);
    }
    let mut proxy = anthropic("proxy", "trusted", Some("shared"), "2026-10-01T21:59:00Z");
    proxy.account_id = Some("outside-filter".into());
    let mut history = anthropic("claude_code", "matched", Some("shared"), "2026-10-02T22:01:00Z");
    history.origin_id = origin.clone();
    records.extend([proxy, history]);
    let mut copy = records[1].clone();
    copy.origin_id = "local-copy".into();
    records.push(copy);
    store.call(move |c| insert_batch(c, &records)).await.unwrap();
    let base = Query {
        start: Some("2026-10-02".into()),
        end: Some("2026-10-04".into()),
        timezone: Some("Europe/Amsterdam".into()),
        ..Default::default()
    };
    let filters = [
        Query::default(),
        Query { stack: Some("model".into()), ..Default::default() },
        Query { provider: Some("anthropic".into()), ..Default::default() },
        Query { model: Some("gpt-6.1-sol".into()), ..Default::default() },
        Query { account: Some("account-1".into()), ..Default::default() },
        Query { client: Some(origin), ..Default::default() },
        Query { source: Some("claude_code".into()), ..Default::default() },
        Query { client: Some("does-not-exist".into()), ..Default::default() },
    ];
    for filter in filters {
        assert_dashboard_matches(
            &store,
            Query { start: base.start.clone(), end: base.end.clone(), timezone: base.timezone.clone(), ..filter },
        )
        .await;
    }
    let before = store.dashboard(base.clone()).await.unwrap();
    let mut fresh = anthropic("proxy", "fresh", None, "2026-10-02T10:00:00Z");
    fresh.client_id = Some("just-arrived".into());
    store.call(move |c| insert_batch(c, &[fresh])).await.unwrap();
    let after = store.dashboard(base.clone()).await.unwrap();
    assert_eq!(
        after["combined"]["totals"]["observations"].as_i64().unwrap(),
        before["combined"]["totals"]["observations"].as_i64().unwrap() + 1
    );
    assert_dashboard_matches(&store, base.clone()).await;
    store.purge(boundary("2026-10-03T00:00:00Z", &crate::zone::Zone::utc()).unwrap()).await.unwrap();
    assert_dashboard_matches(&store, base).await;
    assert!(store.dashboard(Query { timezone: Some("invalid".into()), ..all() }).await.is_err());
    store.shutdown().await.unwrap();
}
#[tokio::test]
async fn dashboard_groups_dst_days_and_bounds_facets_and_breakdowns() {
    let p = path("dashboard-bounds-dst");
    let store = Store::open(&p, 64, 3650, None).unwrap();
    let mut records = Vec::new();
    for i in 0..520 {
        let mut o = event("proxy", &format!("dst-{i}"));
        o.event_at_ms = boundary("2026-03-28T22:30:00Z", &crate::zone::Zone::utc()).unwrap() + i * 900_000;
        o.actual_model = Some(format!("unknown-{i:03}"));
        o.account_id = Some(format!("account-{i:03}"));
        o.client_id = Some(format!("client-{i:03}"));
        records.push(o);
    }
    store.call(move |c| insert_batch(c, &records)).await.unwrap();
    for tz in ["Europe/Amsterdam", "America/Los_Angeles", "Asia/Kathmandu"] {
        assert_dashboard_matches(
            &store,
            Query {
                start: Some("2026-03-27".into()),
                end: Some("2026-04-06".into()),
                timezone: Some(tz.into()),
                stack: Some("model".into()),
                ..Default::default()
            },
        )
        .await;
    }
    let q = Query { start: Some("2026-03-27".into()), end: Some("2026-04-06".into()), ..Default::default() };
    let fast = store.dashboard(q).await.unwrap();
    assert_eq!(fast["facets"]["models"].as_array().unwrap().len(), 500);
    assert_eq!(fast["combined"]["breakdowns"]["account"].as_array().unwrap().len(), 500);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn simultaneous_publishers_share_ingress_gate_without_artificial_drops() {
    const PRODUCERS: usize = 32;
    const EVENTS_PER_PRODUCER: usize = 8;
    let p = path("simultaneous-publishers");
    let store = Store::open(&p, 512, 90, None).unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let blocked = tokio::spawn(async move {
        blocker
            .call(move |_| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .await
            .unwrap();
    });
    started_rx.await.unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(PRODUCERS));
    let producers = (0..PRODUCERS)
        .map(|producer| {
            let store = store.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let observations = (0..EVENTS_PER_PRODUCER)
                    .map(|n| event("proxy", &format!("producer-{producer}-{n}")))
                    .collect::<Vec<_>>();
                observations
                    .into_iter()
                    .map(|observation| {
                        barrier.wait();
                        usize::from(store.enqueue(observation))
                    })
                    .sum::<usize>()
            })
        })
        .collect::<Vec<_>>();
    let accepted = producers.into_iter().map(|thread| thread.join().unwrap()).sum::<usize>();
    let health = store.health();
    // Release the worker before assertions so a failure cannot strand its task.
    release_tx.send(()).unwrap();
    blocked.await.unwrap();
    assert_eq!(accepted, PRODUCERS * EVENTS_PER_PRODUCER);
    assert_eq!(health["queue_depth"], PRODUCERS * EVENTS_PER_PRODUCER);
    assert_eq!(health["dropped"], 0);
    store.flush().await.unwrap();
    assert_eq!(store.details(all()).await.unwrap()["total"], PRODUCERS * EVENTS_PER_PRODUCER);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn sqlite_full_rolls_back_records_and_exposes_proxy_loss() {
    let p = path("sqlite-full");
    let store = Store::open(&p, 512, 90, None).unwrap();
    store
        .call(|conn| {
            let pages: i64 = conn.pragma_query_value(None, "page_count", |row| row.get(0))?;
            conn.pragma_update(None, "max_page_count", pages)?;
            Ok(())
        })
        .await
        .unwrap();
    let oversized = |id: &str| {
        let mut observation = event("proxy", id);
        let label = "x".repeat(256);
        observation.requested_model = Some(label.clone());
        observation.account_id = Some(label.clone());
        observation.auth_type = Some(label.clone());
        observation.client_id = Some(label.clone());
        observation.logical_request_id = Some(label.clone());
        observation.attempt_id = Some(label.clone());
        observation.provider_request_id = Some(label.clone());
        observation.response_id = Some(label.clone());
        observation.session_id = Some(label.clone());
        observation.service_tier = Some(label.clone());
        observation.inference_geo = Some(label);
        observation.validate().unwrap();
        observation
    };
    let records = (0..200).map(|i| oversized(&format!("atomic-{i}"))).collect::<Vec<_>>();
    let error = store.call(move |conn| insert_batch(conn, &records)).await.unwrap_err();
    let code = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error_code));
    assert_eq!(code, Some(rusqlite::ErrorCode::DiskFull));
    assert_eq!(store.details(all()).await.unwrap()["total"], 0);
    assert_eq!(store.reference_summary(all()).await.unwrap()["proxy"]["observations"], 0);
    assert!(store.enqueue(oversized("failed-proxy")));
    // A custom call is a queue barrier even though the earlier full-disk gap makes
    // flush return an error. All three accounting tables must remain unchanged.
    store
        .call(|conn| {
            for table in ["usage_observations", "usage_entries"] {
                let count: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))?;
                assert_eq!(count, 0);
            }
            Ok(())
        })
        .await
        .unwrap();
    assert!(store.flush().await.is_err());
    assert_eq!(store.health()["state"], "degraded");
    assert_eq!(store.health()["dropped"], 1);
    assert!(store.health()["writer_errors"].as_u64().unwrap() >= 2);
    assert!(store.health()["message"].as_str().unwrap().contains("full"));
    store
        .call(|conn| {
            conn.pragma_update(None, "max_page_count", 1_000_000_i64)?;
            Ok(())
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn collector_filter_retains_raw_evidence_when_local_copy_wins_accounting() {
    let p = path("collector-filter-evidence");
    let store = Store::open(&p, 8, 90, None).unwrap();
    let mut local = event("claude_code", "native-copied-message");
    local.provider = "anthropic".into();
    local.actual_model = Some("claude-sonnet-4-6".into());
    local.response_id = Some("native-copied-message".into());
    let mut collector_x = local.clone();
    collector_x.origin_id = "collector:X".into();
    let mut collector_y = local.clone();
    collector_y.origin_id = "collector:Y".into();
    store.call(move |conn| insert_batch(conn, &[collector_x, collector_y, local])).await.unwrap();
    let complete = store.reference_summary(all()).await.unwrap();
    let source = complete["sources"].as_array().unwrap().iter().find(|entry| entry["source"] == "claude_code").unwrap();
    assert_eq!(source["observations"], 1);
    assert_eq!(source["source_record_count"], 3);
    let query = Query { client: Some("collector:X".into()), ..all() };
    let summary = store.reference_summary(query.clone()).await.unwrap();
    let source = summary["sources"].as_array().unwrap().iter().find(|entry| entry["source"] == "claude_code").unwrap();
    assert_eq!(source["observations"], 0);
    assert_eq!(source["source_record_count"], 1);
    assert_eq!(store.details(query).await.unwrap()["total"], 1);
    assert!(summary["facets"]["clients"].as_array().unwrap().iter().any(|client| client["id"] == "collector:X"));
    store.shutdown().await.unwrap();
}

fn query(v: Value) -> Query {
    serde_json::from_value(v).unwrap()
}
fn anthropic(source: &str, id: &str, response: Option<&str>, at: &str) -> Observation {
    let mut o = event(source, id);
    o.provider = "anthropic".into();
    o.actual_model = Some("claude-sonnet-4-6".into());
    o.response_id = response.map(Into::into);
    o.event_at_ms = boundary(at, &crate::zone::Zone::utc()).unwrap();
    o
}
#[tokio::test]
async fn combined_set_counts_shared_response_once_and_proxy_wins() {
    let p = path("combined");
    let store = Store::open(&p, 8, 3650, None).unwrap();
    let mut p1 = anthropic("proxy", "p1", Some("r1"), "2026-10-01T10:00:00Z");
    p1.account_id = Some("acct".into());
    let mut c1 = anthropic("claude_code", "c1", Some("r1"), "2026-10-01T10:00:00Z");
    c1.tokens.output = Some(999);
    let c2 = anthropic("claude_code", "c2", Some("r2"), "2026-10-01T11:00:00Z");
    // A proxy entry and its imported copy on opposite sides of midnight.
    let mut p3 = anthropic("proxy", "p3", Some("r3"), "2026-10-01T23:59:30Z");
    p3.account_id = Some("acct".into());
    let c3 = anthropic("claude_code", "c3", Some("r3"), "2026-10-02T00:00:30Z");
    let mut weak = event("codex", "weak");
    weak.event_at_ms = boundary("2026-10-02T12:00:00Z", &crate::zone::Zone::utc()).unwrap();
    let key = association_key(&p1);
    store.call(move |c| insert_batch(c, &[p1, c1, c2, p3, c3, weak])).await.unwrap();
    // Root cause: the account-scoped proxy key and the imported key both survive.
    let copies: i64 = store
        .call(move |c| {
            Ok(c.query_row("SELECT COUNT(*) FROM usage_entries WHERE association_key=?1", [key], |r| r.get(0))?)
        })
        .await
        .unwrap();
    assert_eq!(copies, 2);
    let range = |start: &str, end: &str| query(json!({"start":start,"end":end,"timezone":"UTC"}));
    let summary = store.reference_summary(range("2026-10-01", "2026-10-03")).await.unwrap();
    let combined = &summary["combined"];
    assert_eq!(combined["totals"]["observations"], 4, "{combined}");
    assert_eq!(combined["totals"]["history_only"], 2);
    assert_eq!(combined["totals"]["matched"], 2);
    assert_eq!(combined["totals"]["weak_identity"], 1);
    assert_eq!(combined["totals"]["tokens"]["output"], 400);
    assert_eq!(combined["totals"]["unpriced"], 0);
    assert_eq!(combined["stack"], "provider");
    assert!(combined["basis"].as_str().unwrap().contains("share a response ID"));
    let account = combined["breakdowns"]["account"].as_array().unwrap();
    let acct = account.iter().find(|a| a["id"] == "acct").unwrap();
    assert_eq!((acct["observations"].as_i64(), acct["provider"].as_str()), (Some(2), Some("anthropic")));
    let first = combined["proxy_first_event_at_ms"].as_i64().unwrap();
    assert_eq!(first, boundary("2026-10-01T10:00:00Z", &crate::zone::Zone::utc()).unwrap());
    // The imported copy after midnight is still matched to the proxy row before it.
    let late = store.reference_summary(range("2026-10-02", "2026-10-03")).await.unwrap();
    assert_eq!(late["combined"]["totals"]["observations"], 1);
    assert_eq!(late["combined"]["totals"]["matched"], 1);
    assert_eq!(late["combined"]["totals"]["history_only"], 1);
    assert_eq!(late["combined"]["proxy_first_event_at_ms"], json!(first));
    let early = store.reference_summary(range("2026-10-01", "2026-10-02")).await.unwrap();
    assert_eq!(early["combined"]["totals"]["observations"], 3);
    assert_eq!(early["combined"]["totals"]["matched"], 1);
    // Existing per-source fields remain for older clients.
    assert_eq!(summary["proxy"]["observations"], 2);
    assert!(summary["reconciliation"]["cross_source_grand_total"].is_null());
    store.shutdown().await.unwrap();
}
#[tokio::test]
async fn combined_trend_groups_by_provider_and_model_across_dst() {
    let p = path("combined-dst");
    let store = Store::open(&p, 8, 3650, None).unwrap();
    // Amsterdam moves from CET (+1) to CEST (+2) at 2026-03-29T01:00Z.
    let a = anthropic("claude_code", "a", Some("ra"), "2026-03-28T22:30:00Z");
    let mut b = event("proxy", "b");
    b.event_at_ms = boundary("2026-03-28T23:30:00Z", &crate::zone::Zone::utc()).unwrap();
    let mut c = event("codex", "c");
    c.event_at_ms = boundary("2026-03-29T21:30:00Z", &crate::zone::Zone::utc()).unwrap();
    let d = anthropic("proxy", "d", Some("rd"), "2026-03-29T22:30:00Z");
    store.call(move |conn| insert_batch(conn, &[a, b, c, d])).await.unwrap();
    let base = json!({"start":"2026-03-27","end":"2026-04-01","timezone":"Europe/Amsterdam"});
    let rows = |v: &Value| {
        v["combined"]["trend"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                assert!(r["estimated_cost_nanos"].as_i64().unwrap() > 0, "{r}");
                assert_eq!(r["unpriced"], 0);
                (
                    r["date"].as_str().unwrap().to_owned(),
                    r["group"].as_str().unwrap().to_owned(),
                    r["observations"].as_i64().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let summary = store.reference_summary(query(base.clone())).await.unwrap();
    let expected = |a: &str, o: &str| {
        vec![
            ("2026-03-28".to_owned(), a.to_owned(), 1),
            ("2026-03-29".to_owned(), o.to_owned(), 2),
            ("2026-03-30".to_owned(), a.to_owned(), 1),
        ]
    };
    assert_eq!(rows(&summary), expected("anthropic", "openai"));
    let mut by_model = base.clone();
    by_model["stack"] = json!("model");
    let summary = store.reference_summary(query(by_model)).await.unwrap();
    assert_eq!(summary["combined"]["stack"], "model");
    assert_eq!(rows(&summary), expected("claude-sonnet-4-6", "gpt-6.1-sol"));
    let mut bad = base;
    bad["stack"] = json!("source");
    assert!(store.reference_summary(query(bad)).await.is_err());
    store.shutdown().await.unwrap();
}
#[tokio::test]
async fn combined_observations_report_matched_sources_and_origin_label() {
    let p = path("combined-records");
    let store = Store::open(&p, 8, 3650, None).unwrap();
    let enrolled = super::super::collector::enroll(&store, "Work laptop".into()).await.unwrap();
    let origin = format!("collector:{}", enrolled["collector"]["id"].as_str().unwrap());
    let mut p1 = anthropic("proxy", "p1", Some("r1"), "2026-10-01T10:00:00Z");
    p1.account_id = Some("acct".into());
    let c1 = anthropic("claude_code", "c1", Some("r1"), "2026-10-01T10:00:00Z");
    let mut copy = c1.clone();
    copy.origin_id = origin.clone();
    let mut c2 = anthropic("claude_code", "c2", Some("r2"), "2026-10-01T11:00:00Z");
    c2.origin_id = origin;
    let mut weak = event("codex", "weak");
    weak.event_at_ms = boundary("2026-10-01T12:00:00Z", &crate::zone::Zone::utc()).unwrap();
    store.call(move |c| insert_batch(c, &[p1, c1, copy, c2, weak])).await.unwrap();
    let base = json!({"start":"2026-10-01","end":"2026-10-02","timezone":"UTC"});
    assert_eq!(store.details(query(base.clone())).await.unwrap()["total"], 5);
    let mut raw = base.clone();
    raw["view"] = json!("raw");
    assert_eq!(store.details(query(raw)).await.unwrap()["total"], 5);
    let mut combined = base.clone();
    combined["view"] = json!("combined");
    let page = store.details(query(combined)).await.unwrap();
    assert_eq!(page["total"], 3, "{page}");
    let items = page["items"].as_array().unwrap();
    let ids = items.iter().map(|i| i["source_event_id"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(ids, ["weak", "c2", "p1"]);
    assert_eq!(items[0]["origin_label"], "This server");
    assert_eq!(items[0]["matched_sources"], json!([]));
    assert_eq!(items[1]["origin_label"], "Work laptop");
    assert_eq!(items[1]["collector_label"], "Work laptop");
    assert_eq!(items[2]["matched_sources"], json!(["claude_code"]));
    assert!(items[2]["origin_label"].is_null());
    assert!(items[2]["pricing_snapshot"]["cost_nanos"].is_i64());
    let mut bad = base;
    bad["view"] = json!("sources");
    assert!(store.details(query(bad)).await.is_err());
    store.shutdown().await.unwrap();
}
/// Insert observations as releases before current-rate backdating stored them: a rate
/// without a start date began on the catalogue's verification day.
fn insert_legacy(c: &mut Connection, observations: &[Observation]) -> Result<Value> {
    let raw: String = c.query_row("SELECT value FROM usage_meta WHERE key='catalogue'", [], |r| r.get(0))?;
    let mut legacy: Catalogue = serde_json::from_str(&raw)?;
    for rate in &mut legacy.rates {
        rate.effective_from = rate.effective_from.clone().or_else(|| Some(legacy.verified_at.clone()));
    }
    c.execute("UPDATE usage_meta SET value=?1 WHERE key='catalogue'", [serde_json::to_string(&legacy)?])?;
    let result = insert_batch(c, observations)?;
    c.execute("UPDATE usage_meta SET value=?1 WHERE key='catalogue'", [raw])?;
    Ok(result)
}
#[tokio::test]
async fn t3_repair_and_explicit_refresh_preserve_evidence_unknowns_and_audit() {
    let p = path("t3-reprice");
    let legacy = Catalogue::provider_fixture();
    let store = Store::start(&p, 16, (3650, 0), legacy, None).unwrap();
    let mut haiku = event("proxy", "dated-haiku");
    haiku.provider = "anthropic".into();
    haiku.actual_model = Some("claude-haiku-4-5-20251001".into());
    let mut fast = event("proxy", "requested-fast");
    fast.service_tier = Some("default".into());
    fast.set_requested_speed(Some("priority"));
    let mut missing = event("proxy", "disconnected");
    missing.tokens = Tokens::default();
    missing.completeness = "missing".into();
    missing.status = Some(499);
    let mut custom = event("proxy", "custom");
    custom.set_requested_speed(Some("priority"));
    store.call(move |c| insert_batch(c, &[haiku, fast, missing, custom])).await.unwrap();
    let before = store
        .call(|c| {
            let snapshot: String =
                c.query_row("SELECT snapshot_json FROM usage_observations WHERE source_event_id='custom'", [], |r| {
                    r.get(0)
                })?;
            let mut snapshot: Value = serde_json::from_str(&snapshot)?;
            snapshot["local_override"] = true.into();
            c.execute(
                "UPDATE usage_observations SET snapshot_json=?1 WHERE source_event_id='custom'",
                [serde_json::to_string(&snapshot)?],
            )?;
            let rows = c
                .prepare("SELECT source_event_id,payload,fingerprint FROM usage_observations ORDER BY id")?
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();
    drop(store);
    let store = Store::open(&p, 16, 3650, None).unwrap();
    assert_eq!(store.startup_repriced(), 1, "only the dated Haiku alias needs startup repair");
    store
        .call(|c| {
            let cost = |c: &Connection, id: &str| {
                c.query_row("SELECT cost_nanos FROM usage_observations WHERE source_event_id=?1", [id], |r| {
                    r.get::<_, Option<i64>>(0)
                })
            };
            assert_eq!(cost(c, "dated-haiku")?, Some(1_510_000));
            assert_eq!(cost(c, "requested-fast")?, Some(3_010_000), "startup retains established prices");
            assert_eq!(cost(c, "disconnected")?, None);
            assert_eq!(reprice_all(c)?, 1);
            assert_eq!(cost(c, "requested-fast")?, Some(6_020_000));
            assert_eq!(cost(c, "custom")?, Some(3_010_000));
            assert_eq!(cost(c, "disconnected")?, None);
            assert_eq!(reprice_all(c)?, 0);
            assert_eq!(reprice(c)?, 0);
            let revisions: i64 = c.query_row("SELECT count(*) FROM usage_price_revisions", [], |r| r.get(0))?;
            assert_eq!(revisions, 2);
            Ok(())
        })
        .await
        .unwrap();
    let after = store
        .call(|c| {
            let mut decoder = codec::Decoder::new(c);
            let rows = c
                .prepare("SELECT source_event_id,payload,fingerprint FROM usage_observations ORDER BY id")?
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, rusqlite::types::Value>(1)?, r.get::<_, String>(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .map(|(id, payload, fingerprint)| Ok((id, decoder.decode((&payload).into())?, fingerprint)))
                .collect::<anyhow::Result<Vec<_>>>()
        })
        .await
        .unwrap();
    assert_eq!(before, after, "repricing cannot rewrite returned tiers, tokens or request evidence");
    let range = all();
    assert_eq!(store.dashboard(range.clone()).await.unwrap(), store.dashboard_scan(range).await.unwrap());
    assert_eq!(store.reference_summary(all()).await.unwrap()["proxy"]["unpriced"], 1);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_repairs_previously_unknown_antigravity_aliases_once() {
    let path = path("alias-reprice");
    let store = Store::open(&path, 8, 3650, None).unwrap();
    store.call(|c| {
        let mut alias = event("antigravity", "agy");
        alias.provider = "antigravity".into();
        alias.actual_model = Some("gemini-4-neon-b".into());
        // Before the alias existed the catalogue had no usable price for it.
        let raw: String = c.query_row("SELECT value FROM usage_meta WHERE key='catalogue'", [], |r| r.get(0))?;
        let mut old: Catalogue = serde_json::from_str(&raw)?;
        old.rates.retain(|rate| !rate.models.iter().any(|m| m == "gemini-4-neon"));
        c.execute("UPDATE usage_meta SET value=?1 WHERE key='catalogue'", [serde_json::to_string(&old)?])?;
        insert_batch(c, &[alias])?;
        c.execute("UPDATE usage_meta SET value=?1 WHERE key='catalogue'", [&raw])?;
        // Simulate a database already checked through this row by the old rules.
        let old_rules = "1";
        let old_id = hex::encode(Sha256::digest(format!("{raw}\0{old_rules}\0{}", env!("FUSEBOX_VERSION")).as_bytes()));
        c.execute("UPDATE usage_meta SET value=?1 || ':' || (SELECT id FROM usage_writer_sessions ORDER BY rowid DESC LIMIT 1) || ':' || (SELECT MAX(id) FROM usage_observations) WHERE key='reprice_checked'", [old_id])?;
        Ok(())
    }).await.unwrap();
    assert_eq!(store.reference_summary(all()).await.unwrap()["combined"]["totals"]["unpriced"], 1);
    store.shutdown().await.unwrap();
    drop(store);
    for expected in [1, 0] {
        let store = Store::open(&path, 8, 3650, None).unwrap();
        assert_eq!(store.startup_repriced(), expected);
        let totals = &store.reference_summary(all()).await.unwrap()["combined"]["totals"];
        assert_eq!(totals["unpriced"], 0);
        assert!(totals["estimated_cost_nanos"].as_i64().unwrap() > 0);
        store.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn startup_reprice_prices_old_unpriced_rows_once_and_keeps_priced_rows() {
    let p = path("reprice");
    let store = Store::open(&p, 8, 3650, None).unwrap();
    let mut old = (0..2100)
        .map(|i| anthropic("claude_code", &format!("old-{i}"), Some(&format!("old-r{i}")), "2026-03-01T12:00:00Z"))
        .collect::<Vec<_>>();
    let mut proxy = anthropic("proxy", "old-proxy", Some("old-r0"), "2026-03-01T12:00:00Z");
    proxy.account_id = Some("acct".into());
    proxy.service_tier = Some("standard".into());
    proxy.inference_geo = Some("global".into());
    old.push(proxy);
    let mut counter = event("codex", "counter:old");
    counter.event_at_ms = boundary("2026-03-01T12:00:00Z", &crate::zone::Zone::utc()).unwrap();
    old.push(counter);
    let current = event("proxy", "current");
    store.call(move |c| insert_legacy(c, &old)).await.unwrap();
    store.call(move |c| insert_batch(c, &[current])).await.unwrap();
    let snapshot = |s: Store| async move {
        s.call(|c| {
            let unpriced: i64 = c.query_row(
                "SELECT COUNT(*) FROM usage_observations WHERE pricing_basis='outside_effective_period'",
                [],
                |r| r.get(0),
            )?;
            let current: rusqlite::types::Value =
                c.query_row("SELECT snapshot_json FROM usage_observations WHERE source_event_id='current'", [], |r| {
                    r.get(0)
                })?;
            let current = decode_document(c, (&current).into())?;
            let entries: i64 =
                c.query_row("SELECT COUNT(*) FROM usage_entries WHERE cost_nanos IS NULL", [], |r| r.get(0))?;
            Ok((unpriced, current, entries))
        })
        .await
        .unwrap()
    };
    let (unpriced, current_before, unpriced_entries) = snapshot(store.clone()).await;
    assert_eq!((unpriced, unpriced_entries), (2102, 2102));
    let q = || query(json!({"start":"2026-03-01","end":"2026-03-02","timezone":"UTC"}));
    assert_eq!(store.reference_summary(q()).await.unwrap()["combined"]["totals"]["unpriced"], 2101);
    store.shutdown().await.unwrap();
    drop(store);
    // The CLI path opens through the same startup step and reports its count.
    let admin = Store::open_existing(&p, 8).unwrap();
    assert_eq!(super::super::imports::reprice(&admin).await.unwrap(), json!({"repriced":2102}));
    admin.shutdown().await.unwrap();
    drop(admin);
    let store = Store::open(&p, 8, 3650, None).unwrap();
    assert_eq!(store.startup_repriced(), 0);
    assert_eq!(super::super::imports::reprice(&store).await.unwrap(), json!({"repriced":0}));
    let (unpriced, current_after, unpriced_entries) = snapshot(store.clone()).await;
    // Codex cumulative counters keep their own unpriced basis.
    assert_eq!((unpriced, unpriced_entries), (0, 1));
    assert_eq!(current_before, current_after);
    let summary = store.reference_summary(q()).await.unwrap();
    let totals = &summary["combined"]["totals"];
    assert_eq!((totals["observations"].as_i64(), totals["unpriced"].as_i64()), (Some(2101), Some(1)));
    assert_eq!(totals["matched"], 1);
    let page = store
        .details(query(
            json!({"start":"2026-03-01","end":"2026-03-02","timezone":"UTC","view":"combined","source":"proxy"}),
        ))
        .await
        .unwrap();
    let item = &page["items"][0];
    assert_eq!(item["pricing_basis"], "t3_current_rate_equivalent");
    assert_eq!(item["pricing_snapshot"]["backdated"], true);
    assert_eq!(item["pricing_snapshot"]["partial"], false);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_repairs_unpriced_claude_regions_and_preserves_priced_snapshots() {
    let p = path("region-reprice");
    let store = Store::start(&p, 8, (3650, 0), Catalogue::provider_fixture(), None).unwrap();
    let mut unavailable = anthropic("proxy", "unavailable", Some("msg-unavailable"), &Utc::now().to_rfc3339());
    unavailable.inference_geo = Some("not_available".into());
    let mut unknown = unavailable.clone();
    unknown.source_event_id = "unknown".into();
    unknown.response_id = Some("msg-unknown".into());
    unknown.inference_geo = Some("unknown_region".into());
    let priced = event("proxy", "priced");
    store.call(move |c| {
        insert_batch(c, &[unavailable, unknown, priced])?;
        // Recreate an old build's unpriced snapshot while retaining its native
        // metadata. The same startup path is used on the production database.
        c.execute("UPDATE usage_observations SET cost_nanos=NULL,pricing_basis='unsupported_inference_region',snapshot_json='{}' WHERE source_event_id='unavailable'", [])?;
        let key: String = c.query_row("SELECT canonical_key FROM usage_observations WHERE source_event_id='unavailable'", [], |r| r.get(0))?;
        rebuild_entries(c, &key)?;
        Ok(())
    }).await.unwrap();
    let before: String = store
        .call(|c| {
            Ok(c.query_row("SELECT snapshot_json FROM usage_observations WHERE source_event_id='priced'", [], |r| {
                r.get(0)
            })?)
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();
    let store = Store::open(&p, 8, 3650, None).unwrap();
    assert_eq!(store.startup_repriced(), 2);
    assert_eq!(store.reference_summary(all()).await.unwrap()["proxy"]["unpriced"], 0);
    store
        .call(move |c| {
            let (cost, raw): (i64, String) = c.query_row(
                "SELECT cost_nanos,snapshot_json FROM usage_observations WHERE source_event_id='unavailable'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert!(cost > 0);
            let snapshot: Value = serde_json::from_str(&raw)?;
            assert_eq!(snapshot["partial"], false);
            assert!(snapshot["assumptions"].as_array().unwrap().contains(&json!("t3_flat_category_rates")));
            let after: String =
                c.query_row("SELECT snapshot_json FROM usage_observations WHERE source_event_id='priced'", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(before, after);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(store.call(reprice).await.unwrap(), 0);
    store.shutdown().await.unwrap();
}
#[tokio::test]
async fn migrations_chain_to_the_current_schema_and_keep_existing_rows() {
    let indexed = |c: &Connection| -> rusqlite::Result<(i64, bool, bool)> {
        Ok((
            c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='usage_entries_association')",
                [],
                |r| r.get(0),
            )?,
            c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='usage_writer_sessions')", [], |r| {
                r.get(0)
            })?,
        ))
    };
    for from in [3, 2, 1] {
        let p = path(&format!("migrate-v{from}"));
        let store = Store::open(&p, 8, 3650, None).unwrap();
        assert_eq!(store.call(move |c| Ok(indexed(c)?)).await.unwrap(), (VERSION, true, true));
        let mut proxy = anthropic("proxy", "p", Some("r"), "2026-10-01T10:00:00Z");
        proxy.account_id = Some("acct".into());
        let copy = anthropic("claude_code", "c", Some("r"), "2026-10-01T10:00:00Z");
        store.call(move |c| insert_batch(c, &[proxy, copy])).await.unwrap();
        store.shutdown().await.unwrap();
        drop(store);
        // A genuine schema-3 database, then the older steps undone by hand.
        downgrade(&p).unwrap();
        let c = Connection::open(&p).unwrap();
        if from <= 2 {
            c.execute_batch("DROP INDEX usage_entries_association;").unwrap();
        }
        if from == 1 {
            c.execute_batch("DROP TABLE usage_writer_sessions;").unwrap();
        }
        c.pragma_update(None, "user_version", from).unwrap();
        assert_eq!(indexed(&c).unwrap(), (from, from == 3, from >= 2));
        drop(c);
        let store = Store::open(&p, 8, 3650, None).unwrap();
        assert_eq!(store.call(move |c| Ok(indexed(c)?)).await.unwrap(), (VERSION, true, true));
        let summary = store
            .reference_summary(query(json!({"start":"2026-10-01","end":"2026-10-02","timezone":"UTC"})))
            .await
            .unwrap();
        assert_eq!(summary["combined"]["totals"]["observations"], 1);
        assert_eq!(summary["combined"]["totals"]["matched"], 1);
        let dashboard =
            store.dashboard(query(json!({"start":"2026-10-01","end":"2026-10-02","timezone":"UTC"}))).await.unwrap();
        assert_eq!(dashboard["combined"]["totals"]["observations"], 1);
        assert_eq!(store.details(all()).await.unwrap()["total"], 2);
        store.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn refreshed_catalogue_repairs_known_prices_and_keeps_an_audit() {
    let p = path("rate-correction");
    let mut old = Catalogue::provider_fixture();
    old.version = "2026-10-07.3".into();
    old.rates.retain(|r| !r.models.iter().any(|m| m == "claude-haiku-5-5"));
    for r in &mut old.rates {
        if r.models.iter().any(|m| m == "claude-sonnet-5-5") {
            r.cache_read_nanos_per_token = Some(200);
        }
        if r.models.iter().any(|m| m == "gpt-6.1-sol") {
            r.tier_multipliers.remove("ultrafast");
        }
    }
    let store = Store::start(&p, 8, (3650, 0), old, None).unwrap();
    let mut sonnet = event("proxy", "sonnet");
    sonnet.provider = "anthropic".into();
    sonnet.actual_model = Some("claude-sonnet-5-5".into());
    sonnet.tokens.cache_read = Some(1_000_000);
    let mut haiku = event("proxy", "haiku");
    haiku.provider = "anthropic".into();
    haiku.actual_model = Some("claude-haiku-5-5".into());
    let mut ultra = event("proxy", "ultra");
    ultra.service_tier = Some("ultrafast".into());
    store.call(move |c| insert_batch(c, &[sonnet, haiku, ultra, event("proxy", "unchanged")])).await.unwrap();
    assert_eq!(store.reference_summary(all()).await.unwrap()["proxy"]["unpriced"], 2);
    store.shutdown().await.unwrap();
    drop(store);
    let store = Store::open_for_reprice(&p, 8).unwrap();
    assert_eq!(store.startup_repriced(), 3);
    store
        .call(|c| {
            let cost = |id| {
                c.query_row("SELECT cost_nanos FROM usage_observations WHERE source_event_id=?1", [id], |r| {
                    r.get::<_, i64>(0)
                })
            };
            assert_eq!(cost("sonnet")?, 103_000_000);
            assert_eq!(cost("haiku")?, 151_000);
            assert_eq!(cost("ultra")?, 18_060_000);
            assert_eq!(cost("unchanged")?, 3_010_000);
            assert_eq!(c.query_row("SELECT COUNT(*) FROM usage_price_revisions", [], |r| r.get::<_, i64>(0))?, 3);
            let previous: String = c.query_row(
                "SELECT previous_snapshot FROM usage_price_revisions WHERE reason='sonnet_5_5_cache_read_correction'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(serde_json::from_str::<Value>(&previous)?["cost_nanos"], 203_000_000);
            assert_eq!(reprice(c)?, 0);
            Ok(())
        })
        .await
        .unwrap();
    let range = all();
    let scanned = store.dashboard_scan(range.clone()).await.unwrap();
    let dashboard = store.dashboard(range).await.unwrap();
    assert_eq!(dashboard, scanned);
    let page = store.details(all()).await.unwrap();
    let item = page["items"].as_array().unwrap().iter().find(|o| o["source_event_id"] == "sonnet").unwrap();
    assert_eq!(item["pricing_revisions"][0]["previous_cost_nanos"], 203_000_000);
    store.shutdown().await.unwrap();
    drop(store);
    let store = Store::open_for_reprice(&p, 8).unwrap();
    assert_eq!(store.startup_repriced(), 0);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn repricing_preserves_organization_catalogue_and_established_prices() {
    let p = path("override-correction");
    let mut old = Catalogue::load(None).unwrap();
    old.version = "2026-10-07.3".into();
    old.local_override = true;
    for r in &mut old.rates {
        if r.models.iter().any(|m| m == "claude-sonnet-5-5") {
            r.cache_read_nanos_per_token = Some(200);
        }
    }
    let store = Store::start(&p, 8, (3650, 0), old, None).unwrap();
    let mut sonnet = event("proxy", "organization-sonnet");
    sonnet.provider = "anthropic".into();
    sonnet.actual_model = Some("claude-sonnet-5-5".into());
    sonnet.tokens.cache_read = Some(1_000_000);
    store.call(move |c| insert_batch(c, &[sonnet])).await.unwrap();
    store.shutdown().await.unwrap();
    drop(store);
    let store = Store::open_for_reprice(&p, 8).unwrap();
    assert_eq!(store.startup_repriced(), 0);
    store
        .call(|c| {
            let raw: String = c.query_row("SELECT value FROM usage_meta WHERE key='catalogue'", [], |r| r.get(0))?;
            let catalogue: Catalogue = serde_json::from_str(&raw)?;
            assert!(catalogue.local_override);
            assert_eq!(catalogue.version, "2026-10-07.3");
            assert_eq!(
                c.query_row("SELECT cost_nanos FROM usage_observations", [], |r| r.get::<_, i64>(0))?,
                203_000_000
            );
            assert_eq!(c.query_row("SELECT COUNT(*) FROM usage_price_revisions", [], |r| r.get::<_, i64>(0))?, 0);
            Ok(())
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();
}

/// One record the schema refuses must not take the rest of its batch with it, and a
/// loss is counted (and logged) per record.
#[tokio::test]
async fn a_failing_record_drops_only_itself() {
    let p = path("poison");
    let store = Store::open(&p, 64, 3650, None).unwrap();
    let health = std::sync::Arc::new(Health::default());
    let counters = health.clone();
    let (written, rows) = store
        .call(move |c| {
            c.execute_batch(
                "CREATE TEMP TRIGGER poison BEFORE INSERT ON usage_observations WHEN NEW.source_event_id='poison'
                 BEGIN SELECT RAISE(ABORT,'refused'); END;",
            )?;
            let batch: Vec<_> = ["a", "poison", "b", "c"].iter().map(|id| event("proxy", id)).collect();
            let mut checkpoint = HealthCheckpoint::default();
            write_batch(c, &batch, &counters, &mut checkpoint, "poison-test-session");
            let rows: i64 = c.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0))?;
            Ok((counters.written.load(Ordering::Relaxed), rows))
        })
        .await
        .unwrap();
    assert_eq!((written, rows), (3, 3));
    assert_eq!(health.dropped.load(Ordering::Relaxed), 1);
    assert_eq!(health.errors.load(Ordering::Relaxed), 1);
    assert!(health.error.lock().unwrap().as_deref().unwrap().contains("refused"));
    store.shutdown().await.unwrap();
}
