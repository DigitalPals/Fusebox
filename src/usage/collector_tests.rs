use super::*;
use axum::{Router, extract::State, routing::post};
use std::sync::Arc;
struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        // Resolved, since symlinked state and import paths are refused (macOS's /var is one).
        let p = std::env::temp_dir().join(format!("fusebox-collector-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&p).unwrap();
        Self(fs::canonicalize(&p).unwrap())
    }
    fn store(&self) -> Store {
        Store::open(&self.0.join("usage.sqlite3"), 128, 3650, None).unwrap()
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn observation(id: &str) -> Observation {
    let mut o = Observation::new("codex", format!("response:{id}"), "openai", chrono::Utc::now().timestamp_millis());
    o.actual_model = Some("gpt-6.1-sol".into());
    o.response_id = Some(id.into());
    o.tokens = super::super::types::Tokens {
        input: Some(10),
        cache_read: Some(0),
        cache_write: Some(0),
        output: Some(2),
        reasoning: Some(1),
        ..Default::default()
    };
    o.completeness = "complete".into();
    o
}
fn headers(token: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(axum::http::header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    h
}
fn batch(o: Vec<Observation>) -> Bytes {
    Bytes::from(
        serde_json::to_vec(&Batch {
            version: 1,
            observations: o,
            pending: 1,
            superseded: Vec::new(),
            progress: Vec::new(),
            quota: Vec::new(),
            live: None,
        })
        .unwrap(),
    )
}
async fn body(response: Response) -> Value {
    serde_json::from_slice(&axum::body::to_bytes(response.into_body(), MAX_BODY).await.unwrap()).unwrap()
}
async fn endpoint(State(store): State<Store>, headers: HeaderMap, body: Bytes) -> Response {
    ingest(&store, headers, body).await
}
// A server from before quota and live snapshots: its batch refuses unknown `quota`/`live` fields.
async fn older_endpoint(State(store): State<Store>, headers: HeaderMap, body: Bytes) -> Response {
    let batch: Value = serde_json::from_slice(&body).unwrap();
    if batch.get("quota").is_some() || batch.get("live").is_some() {
        return (axum::http::StatusCode::BAD_REQUEST, "invalid metadata batch").into_response();
    }
    ingest(&store, headers, body).await
}
async fn server(store: Store) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/usage-ingest", listener.local_addr().unwrap());
    let app = Router::new().route("/api/usage-ingest", post(endpoint)).with_state(store);
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, handle)
}

#[tokio::test]
#[cfg(unix)]
async fn rollback_journal_symlink_is_rejected_before_database_open() {
    let d = TestDir::new();
    let outside = d.0.join("protected-fixture");
    fs::write(&outside, b"untouched synthetic marker").unwrap();
    let state = d.0.join("collector");
    secure_dir(&state).unwrap();
    std::os::unix::fs::symlink(&outside, state.join("outbox.sqlite3-journal")).unwrap();
    assert!(local_store(state.clone()).await.is_err());
    assert!(!state.join("outbox.sqlite3").exists());
    assert_eq!(fs::read(&outside).unwrap(), b"untouched synthetic marker");
    fs::remove_file(&outside).unwrap();
    assert!(local_store(state.clone()).await.is_err(), "dangling sidecar links must also be rejected");
    assert!(!state.join("outbox.sqlite3").exists());
}
#[tokio::test]
#[cfg(unix)]
async fn rollback_journal_permissions_survive_commit_unlink() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TestDir::new();
    let store = local_store(dir.0.clone()).await.unwrap();
    let journal = dir.0.join("outbox.sqlite3-journal");
    store
        .call(move |conn| {
            conn.execute_batch("CREATE TABLE journal_permission_fixture(value INTEGER)")?;
            let tx = conn.transaction()?;
            tx.execute("INSERT INTO journal_permission_fixture VALUES(1)", [])?;
            let file = outbox_sidecar(&journal)?.expect("active DELETE transaction has a rollback journal");
            // Newly created journals inherit the protected database permissions.
            assert_eq!(file.metadata()?.permissions().mode() & 0o777, 0o600);
            tx.commit()?;
            assert!(!journal.exists());
            // This is the exact lifecycle that made path-based chmod fail with
            // ENOENT. The checked descriptor can still be protected after unlink.
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            assert!(outbox_sidecar(&journal)?.is_none());
            let rows: u64 = conn.query_row("SELECT COUNT(*) FROM journal_permission_fixture", [], |r| r.get(0))?;
            assert_eq!(rows, 1);
            Ok(())
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();
}
#[tokio::test]
async fn server_binds_identity_strips_claims_and_rotates() {
    let dir = TestDir::new();
    let store = dir.store();
    let enrollment = enroll(&store, "machine-a".into()).await.unwrap();
    let token = enrollment["credential"].as_str().unwrap();
    let id = enrollment["collector"]["id"].as_str().unwrap().to_string();
    let mut o = observation("resp-a");
    o.origin_id = "collector:impersonation".into();
    o.account_id = Some("account-spoof".into());
    o.auth_type = Some("api-key".into());
    o.logical_request_id = Some("trusted-logical-spoof".into());
    o.attempt_id = Some("attempt-spoof".into());
    o.client_id = Some("client-spoof".into());
    let response = ingest(&store, headers(token), batch(vec![o])).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await["durable"], true);
    let stored = store
        .call(|c| Ok(c.query_row("SELECT payload FROM usage_observations LIMIT 1", [], |r| r.get::<_, String>(0))?))
        .await
        .unwrap();
    let stored: Observation = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored.origin_id, format!("collector:{id}"));
    assert!(stored.account_id.is_none());
    assert!(stored.client_id.is_none());
    assert!(stored.attempt_id.is_none());
    let rotated = rotate(&store, id.clone()).await.unwrap();
    assert_eq!(ingest(&store, headers(token), batch(vec![])).await.status(), StatusCode::UNAUTHORIZED);
    let new_token = rotated["credential"].as_str().unwrap();
    assert_eq!(ingest(&store, headers(new_token), batch(vec![])).await.status(), StatusCode::OK);
    revoke(&store, id).await.unwrap();
    assert_eq!(ingest(&store, headers(new_token), batch(vec![])).await.status(), StatusCode::UNAUTHORIZED);
    let server_rows = store
        .call(|c| {
            Ok(c.query_row("SELECT GROUP_CONCAT(credential_hash) FROM usage_collectors", [], |r| {
                r.get::<_, String>(0)
            })?)
        })
        .await
        .unwrap();
    assert!(!server_rows.contains(token));
    assert!(!server_rows.contains(new_token));
}
#[tokio::test]
async fn strict_ingestion_bounds_privacy_and_custom_provider() {
    let dir = TestDir::new();
    let store = dir.store();
    let e = enroll(&store, "machine".into()).await.unwrap();
    let token = e["credential"].as_str().unwrap();
    let mut proxy = observation("spoof");
    proxy.source = "proxy".into();
    assert_eq!(ingest(&store, headers(token), batch(vec![proxy])).await.status(), StatusCode::BAD_REQUEST);
    let mut raw: Value = serde_json::from_slice(&batch(vec![observation("r")])).unwrap();
    raw["observations"][0]["prompt"] = json!("PRIVATE-PROMPT-MARKER");
    assert_eq!(
        ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&raw).unwrap())).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        ingest(&store, headers(token), Bytes::from(vec![0; MAX_BODY + 1])).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        ingest(&store, headers(token), batch((0..201).map(|i| observation(&format!("r{i}"))).collect())).await.status(),
        StatusCode::BAD_REQUEST
    );
    let mut o = observation("custom");
    o.provider = "fusebox".into();
    assert_eq!(ingest(&store, headers(token), batch(vec![o])).await.status(), StatusCode::OK);
    let payload = store
        .call(|c| Ok(c.query_row("SELECT payload FROM usage_observations LIMIT 1", [], |r| r.get::<_, String>(0))?))
        .await
        .unwrap();
    assert!(!payload.contains("PRIVATE-PROMPT-MARKER"));
    assert!(payload.contains("fusebox"));
}
#[tokio::test]
async fn two_collectors_durable_offline_restart_and_replay() {
    let server_dir = TestDir::new();
    let server_store = server_dir.store();
    let first = enroll(&server_store, "machine-a".into()).await.unwrap();
    let second = enroll(&server_store, "machine-b".into()).await.unwrap();
    let (url, handle) = server(server_store.clone()).await;
    let a = TestDir::new();
    let b = TestDir::new();
    let stores = [local_store(a.0.clone()).await.unwrap(), local_store(b.0.clone()).await.unwrap()];
    let enrollments = [first, second];
    for (i, store) in stores.iter().enumerate() {
        let o = observation(&format!("machine-{i}-response"));
        let payload = serde_json::to_string(&o).unwrap();
        store
            .call(move |c| {
                c.execute(
                    "INSERT INTO usage_collector_outbox(event_key,payload,created_at_ms) VALUES(?1,?2,?3)",
                    params![o.source_event_id, payload, o.event_at_ms],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }
    let states: Vec<_> = enrollments
        .iter()
        .map(|e| LocalState {
            version: 1,
            id: Uuid::new_v4().to_string(),
            destination: url.clone(),
            credential: e["credential"].as_str().unwrap().into(),
        })
        .collect();
    let mut offline = states[0].clone();
    offline.destination = "http://127.0.0.1:1/api/usage-ingest".into();
    assert!(synchronize(&stores[0], &offline, None, None).await.is_err());
    assert_eq!(local_status(&stores[0], &states[0]).await.unwrap()["collector"]["outbox"]["pending"], 1);
    let reopened = local_store(a.0.clone()).await.unwrap();
    synchronize(&reopened, &states[0], None, None).await.unwrap();
    synchronize(&stores[1], &states[1], None, None).await.unwrap();
    for state in &states {
        synchronize(&reopened, state, None, None).await.unwrap();
    }
    let rows = server_store
        .call(|c| {
            Ok(c.query_row("SELECT COUNT(DISTINCT origin_id) FROM usage_observations", [], |r| r.get::<_, u64>(0))?)
        })
        .await
        .unwrap();
    assert_eq!(rows, 2);
    assert_eq!(local_status(&reopened, &states[0]).await.unwrap()["collector"]["outbox"]["pending"], 0);
    let collectors = status(&server_store).await.unwrap();
    assert_eq!(collectors["collectors"].as_array().unwrap().len(), 2);
    for collector in collectors["collectors"].as_array().unwrap() {
        let progress = collector["progress"].as_array().unwrap();
        assert_eq!(progress.len(), 2);
        assert!(progress.iter().all(|p| p["state"] == "unknown" && p["last_scan_at_ms"].is_null()));
    }
    assert!(collectors["collectors"].as_array().unwrap().iter().all(|c| c["last_sync_at_ms"].is_number()));
    handle.abort();
}
#[tokio::test]
async fn acknowledgement_does_not_delete_new_unsent_revision() {
    #[derive(Clone)]
    struct BlockingAck {
        seen: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        id: String,
    }
    async fn ack(State(state): State<BlockingAck>, Json(batch): Json<Batch>) -> Json<Value> {
        state.seen.notify_one();
        state.release.notified().await;
        Json(json!({"version":1,"durable":true,"collector_id":state.id,"acknowledged":batch.observations.len()}))
    }
    let dir = TestDir::new();
    let store = local_store(dir.0.clone()).await.unwrap();
    let o = observation("revision");
    let payload = serde_json::to_string(&o).unwrap();
    store
        .call(move |c| {
            c.execute(
                "INSERT INTO usage_collector_outbox(event_key,payload,created_at_ms) VALUES('revision',?1,0)",
                [payload],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let blocking = BlockingAck {
        seen: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        id: Uuid::new_v4().to_string(),
    };
    let app = Router::new().route("/api/usage-ingest", post(ack)).with_state(blocking.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let state = LocalState {
        version: 1,
        id: Uuid::new_v4().to_string(),
        destination: format!("http://{address}/api/usage-ingest"),
        credential: credential(),
    };
    let cloned_store = store.clone();
    let task = tokio::spawn(async move { synchronize(&cloned_store, &state, None, None).await });
    blocking.seen.notified().await;
    let mut revised = observation("revision");
    revised.tokens.output = Some(5);
    let payload = serde_json::to_string(&revised).unwrap();
    store
        .call(move |c| {
            c.execute("UPDATE usage_collector_outbox SET payload=?1 WHERE event_key='revision'", [payload])?;
            Ok(())
        })
        .await
        .unwrap();
    blocking.release.notify_one();
    task.await.unwrap().unwrap();
    let queued = store
        .call(|c| {
            Ok(c.query_row("SELECT payload FROM usage_collector_outbox WHERE event_key='revision'", [], |r| {
                r.get::<_, String>(0)
            })?)
        })
        .await
        .unwrap();
    let queued: Observation = serde_json::from_str(&queued).unwrap();
    assert_eq!(queued.tokens.output, Some(5));
    server.abort();
}
#[tokio::test]
async fn collector_supersession_cannot_suppress_another_identity() {
    let dir = TestDir::new();
    let store = dir.store();
    let a = enroll(&store, "a".into()).await.unwrap();
    let b = enroll(&store, "b".into()).await.unwrap();
    let id = format!("counter:{}", "a".repeat(64));
    let mut o = observation("legacy");
    o.response_id = None;
    o.source_event_id = id.clone();
    assert_eq!(
        ingest(&store, headers(a["credential"].as_str().unwrap()), batch(vec![o.clone()])).await.status(),
        StatusCode::OK
    );
    let claim = Batch {
        version: 1,
        observations: vec![],
        pending: 1,
        superseded: vec![CounterSupersession { source_event_id: id.clone() }],
        progress: Vec::new(),
        quota: Vec::new(),
        live: None,
    };
    assert_eq!(
        ingest(&store, headers(b["credential"].as_str().unwrap()), Bytes::from(serde_json::to_vec(&claim).unwrap()))
            .await
            .status(),
        StatusCode::OK
    );
    let count = store
        .call(|c| Ok(c.query_row("SELECT COUNT(*) FROM usage_entries", [], |r| r.get::<_, u64>(0))?))
        .await
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        ingest(&store, headers(a["credential"].as_str().unwrap()), Bytes::from(serde_json::to_vec(&claim).unwrap()))
            .await
            .status(),
        StatusCode::OK
    );
    let count = store
        .call(|c| Ok(c.query_row("SELECT COUNT(*) FROM usage_entries", [], |r| r.get::<_, u64>(0))?))
        .await
        .unwrap();
    assert_eq!(count, 0);
}
#[test]
fn transport_and_protected_credentials() {
    assert!(validate_destination("http://example.com/api/usage-ingest").is_err());
    assert!(validate_destination("https://user:secret@example.com/api/usage-ingest").is_err());
    assert!(validate_destination("https://example.com/api/usage-ingest?key=secret").is_err());
    assert!(validate_destination("http://127.0.0.1/api/usage-ingest").is_ok());
    assert!(validate_destination("http://[::1]/api/usage-ingest").is_ok());
    let dir = TestDir::new();
    let state = LocalState {
        version: 1,
        id: Uuid::new_v4().to_string(),
        destination: "https://example.com/api/usage-ingest".into(),
        credential: credential(),
    };
    atomic_state(&dir.0.join("collector.json"), &state).unwrap();
    assert_eq!(local_state(&dir.0).unwrap().id, state.id);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(dir.0.join("collector.json")).unwrap().permissions().mode() & 0o777, 0o600);
        fs::set_permissions(dir.0.join("collector.json"), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(local_state(&dir.0).is_err());
    }
}

#[tokio::test]
async fn standalone_commands_close_writer_even_when_offline() {
    let dir = TestDir::new();
    secure_dir(&dir.0).unwrap();
    let state = LocalState {
        version: 1,
        id: Uuid::new_v4().to_string(),
        destination: "http://127.0.0.1:0/api/usage-ingest".into(),
        credential: credential(),
    };
    atomic_state(&dir.0.join("collector.json"), &state).unwrap();
    for command in [
        CollectorCommand::Status { state_dir: dir.0.clone() },
        CollectorCommand::Sync { state_dir: dir.0.clone() },
        CollectorCommand::Run {
            state_dir: dir.0.clone(),
            once: true,
            quota: QuotaArgs { antigravity_quota: false, agy: "agy".into(), agy_home: None, quota_every: 300 },
            t3: T3Args {
                t3_dir: None,
                t3_db: None,
                t3_providers: vec!["antigravity".into()],
                t3_usage: false,
                t3_every: 3,
            },
        },
    ] {
        let succeeds = matches!(&command, CollectorCommand::Status { .. });
        assert_eq!(run_command(command).await.is_ok(), succeeds);
        let reopened = local_store(dir.0.clone()).await.unwrap();
        assert_eq!(reopened.health()["prior_unclosed_sessions"], 0);
        reopened.shutdown().await.unwrap();
    }
}

fn progress() -> Value {
    json!({"source":"codex","state":"ready","imported":7,"duplicate":2,"skipped":3,"unsupported":4,"failed":1,"last_scan_at_ms":chrono::Utc::now().timestamp_millis()})
}

#[test]
fn progress_aggregation_is_allowlisted_and_never_invents_scan_evidence() {
    let now = chrono::Utc::now().timestamp_millis();
    let mut status = json!({"imports":[{"source":"codex","root":"PRIVATE-ROOT-PROJECT-MARKER","enabled":true,"last_error":null,"last_scan_at_ms":null,"imported":5,"duplicate":1,"skipped":2,"unsupported":3,"failed":0}],"candidates":[{"root":"PRIVATE-HOME-MARKER"}]});
    let report = source_progress(&status).unwrap();
    assert_eq!(report[0].state, ProgressState::Unknown);
    assert_eq!(report[1].state, ProgressState::Unknown);
    status["imports"][0]["last_scan_at_ms"] = json!(now);
    assert_eq!(source_progress(&status).unwrap()[0].state, ProgressState::Ready);
    status["imports"].as_array_mut().unwrap().push(json!({"source":"codex","root":"PRIVATE-SECOND-ROOT","enabled":false,"last_error":null,"last_scan_at_ms":now,"imported":7,"duplicate":2,"skipped":3,"unsupported":4,"failed":1}));
    let report = source_progress(&status).unwrap();
    assert_eq!(report[0].imported, 12);
    assert_eq!(report[0].duplicate, 3);
    let wire = serde_json::to_string(&Batch {
        version: 1,
        observations: vec![],
        pending: 0,
        superseded: vec![],
        progress: report,
        quota: vec![],
        live: None,
    })
    .unwrap();
    assert!(!wire.contains("PRIVATE"));
    assert!(!wire.contains("root"));
    assert!(!wire.contains("total"));
    status["imports"][0]["last_error"] = json!("scan unavailable");
    assert_eq!(source_progress(&status).unwrap()[0].state, ProgressState::Attention);
    status["imports"][0]["enabled"] = json!(false);
    assert_eq!(source_progress(&status).unwrap()[0].state, ProgressState::Disabled);
    let legacy: Batch = serde_json::from_value(json!({"version":1,"observations":[]})).unwrap();
    assert!(legacy.progress.is_empty());
}

#[tokio::test]
async fn progress_bounds_privacy_and_atomic_roundtrip() {
    let dir = TestDir::new();
    let store = dir.store();
    let enrolled = enroll(&store, "progress-test".into()).await.unwrap();
    let token = enrolled["credential"].as_str().unwrap();
    let mut good = json!({"version":1,"observations":[],"progress":[progress()]});
    assert_eq!(
        ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&good).unwrap())).await.status(),
        StatusCode::OK
    );
    let saved = status(&store).await.unwrap()["collectors"][0]["progress"].clone();
    assert_eq!(saved, good["progress"]);
    let three = json!({
        "version": 1,
        "observations": [],
        "progress": [
            progress(),
            {"source":"claude_code","state":"ready","imported":1,"duplicate":0,"skipped":0,"unsupported":0,"failed":0,"last_scan_at_ms":chrono::Utc::now().timestamp_millis()},
            {"source":"antigravity","state":"ready","imported":2,"duplicate":0,"skipped":0,"unsupported":0,"failed":0,"last_scan_at_ms":chrono::Utc::now().timestamp_millis()}
        ]
    });
    assert_eq!(
        ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&three).unwrap())).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&good).unwrap())).await.status(),
        StatusCode::OK
    );
    let saved = status(&store).await.unwrap()["collectors"][0]["progress"].clone();
    for (field, value) in [
        ("source", json!("proxy")),
        ("state", json!("complete")),
        ("imported", json!(MAX_PROGRESS_COUNT + 1)),
        ("duplicate", json!(-1)),
        ("last_scan_at_ms", json!(0)),
        ("last_scan_at_ms", json!(chrono::Utc::now().timestamp_millis() + 172_800_000)),
        ("last_scan_at_ms", Value::Null),
        ("root", json!("PRIVATE-ROOT-MARKER")),
    ] {
        let mut invalid = good.clone();
        invalid["progress"][0][field] = value;
        assert_eq!(
            ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&invalid).unwrap())).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    for reports in [json!([progress(), progress()]), json!([progress(), progress(), progress()])] {
        let mut invalid = good.clone();
        invalid["progress"] = reports;
        assert_eq!(
            ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&invalid).unwrap())).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(status(&store).await.unwrap()["collectors"][0]["progress"], saved);
    store.call(|c|{c.execute_batch("CREATE TRIGGER fail_progress BEFORE UPDATE ON usage_collector_progress BEGIN SELECT RAISE(FAIL,'test failure'); END;")?;Ok(())}).await.unwrap();
    good["observations"] = serde_json::to_value(vec![observation("progress-atomic")]).unwrap();
    good["progress"][0]["imported"] = json!(8);
    assert_eq!(
        ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&good).unwrap())).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(status(&store).await.unwrap()["collectors"][0]["progress"], saved);
    let count = store
        .call(|c| Ok(c.query_row("SELECT COUNT(*) FROM usage_entries", [], |r| r.get::<_, u64>(0))?))
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn local_database_limit_and_delete_journal_preserve_pending_on_full() {
    let dir = TestDir::new();
    let store = local_store(dir.0.clone()).await.unwrap();
    let pending = serde_json::to_string(&observation("preserved-at-full")).unwrap();
    let expected = pending.clone();
    store
        .call(move |c| {
            let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            let durability: u64 = c.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
            let size: u64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            let pages: u64 = c.query_row("PRAGMA max_page_count", [], |r| r.get(0))?;
            assert_eq!(mode, "delete");
            assert_eq!(durability, 2);
            assert!(size * pages <= MAX_LOCAL_DATABASE_BYTES);
            c.execute(
                "INSERT INTO usage_collector_outbox(event_key,payload,created_at_ms) VALUES('preserved',?1,0)",
                [pending],
            )?;
            c.execute_batch("CREATE TABLE synthetic_capacity_padding(payload BLOB);")?;
            let error = c
                .execute("INSERT INTO synthetic_capacity_padding VALUES(zeroblob(?1))", [MAX_LOCAL_DATABASE_BYTES])
                .unwrap_err();
            assert!(matches!(error,rusqlite::Error::SqliteFailure(e,_) if e.code==rusqlite::ErrorCode::DiskFull));
            Ok(())
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();
    assert!(fs::metadata(dir.0.join("outbox.sqlite3")).unwrap().len() <= MAX_LOCAL_DATABASE_BYTES);
    assert!(!dir.0.join("outbox.sqlite3-wal").exists());
    let reopened = local_store(dir.0.clone()).await.unwrap();
    let saved = reopened
        .call(|c| {
            Ok(c.query_row("SELECT payload FROM usage_collector_outbox WHERE event_key='preserved'", [], |r| {
                r.get::<_, String>(0)
            })?)
        })
        .await
        .unwrap();
    assert_eq!(saved, expected);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn full_outbox_preserves_checkpoint_and_restart_retries() {
    let dir = TestDir::new();
    let store = local_store(dir.0.clone()).await.unwrap();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let row = json!({"type":"assistant","uuid":"row-one","timestamp":chrono::Utc::now().to_rfc3339(),"message":{"id":"bounded-msg","model":"claude-sonnet-4-6","content":[{"text":"PRIVATE-PROMPT-MARKER"}],"usage":{"input_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1}}});
    fs::write(logs.join("session.jsonl"), format!("{row}\n")).unwrap();
    imports::configure(&store, "claude_code", logs.to_str().unwrap(), true).await.unwrap();
    store
        .call(|c| {
            let tx = c.transaction()?;
            for i in 0..imports::OUTBOX_LIMIT {
                tx.execute(
                    "INSERT INTO usage_collector_outbox(event_key,payload,created_at_ms) VALUES(?1,'{}',0)",
                    [i.to_string()],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
    imports::scan_outbox(&store).await.unwrap();
    let checkpoints = store
        .call(|c| Ok(c.query_row("SELECT COUNT(*) FROM usage_import_checkpoints", [], |r| r.get::<_, u64>(0))?))
        .await
        .unwrap();
    assert_eq!(checkpoints, 0);
    store
        .call(|c| {
            c.execute("DELETE FROM usage_collector_outbox", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let reopened = local_store(dir.0.clone()).await.unwrap();
    imports::scan_outbox(&reopened).await.unwrap();
    let pending = reopened
        .call(|c| Ok(c.query_row("SELECT COUNT(*) FROM usage_collector_outbox", [], |r| r.get::<_, u64>(0))?))
        .await
        .unwrap();
    assert_eq!(pending, 1);
    let payload = reopened
        .call(|c| Ok(c.query_row("SELECT payload FROM usage_collector_outbox", [], |r| r.get::<_, String>(0))?))
        .await
        .unwrap();
    assert!(!payload.contains("PRIVATE-PROMPT-MARKER"));
}

fn sizing_fixture(count: usize) -> (Batch, Vec<(u64, String)>) {
    let records = (0..count)
        .map(|i| {
            let mut o = observation(&format!("id-{i}"));
            o.requested_model = Some(format!("model-{i}-日本語-\"\\\n"));
            o.tokens.write_12h = (i % 2 == 0).then_some(0);
            // Whitespace in stored JSON must not be counted as wire bytes.
            (i as u64, serde_json::to_string_pretty(&o).unwrap())
        })
        .collect();
    let batch = Batch {
        version: 1,
        observations: Vec::new(),
        pending: count as u64,
        superseded: vec![CounterSupersession { source_event_id: "counter:escaped-\"\\日本語".into() }],
        progress: vec![SourceProgress {
            source: ProgressSource::Codex,
            state: ProgressState::Ready,
            imported: 1,
            duplicate: 2,
            skipped: 3,
            unsupported: 4,
            failed: 5,
            last_scan_at_ms: Some(1_800_000_000_000),
        }],
        quota: Vec::new(),
        live: None,
    };
    (batch, records)
}

fn fill_reference(batch: &mut Batch, records: Vec<(u64, String)>, limit: usize) -> Result<Vec<(u64, String)>> {
    let mut sequences = Vec::new();
    for (sequence, payload) in records {
        let o: Observation = serde_json::from_str(&payload)?;
        let tentative = Batch {
            version: batch.version,
            observations: batch.observations.iter().cloned().chain(std::iter::once(o.clone())).collect(),
            pending: batch.pending,
            superseded: batch.superseded.clone(),
            progress: batch.progress.clone(),
            quota: batch.quota.clone(),
            live: batch.live.clone(),
        };
        if serde_json::to_vec(&tentative)?.len() > limit {
            break;
        }
        batch.observations.push(o);
        sequences.push((sequence, payload));
    }
    Ok(sequences)
}

#[test]
fn collector_batch_sizing_preserves_exact_json_boundaries_and_acknowledgements() {
    let (mut full, records) = sizing_fixture(8);
    let mut boundaries = vec![0, serialized_size(&full).unwrap(), MAX_BODY];
    for (_, payload) in &records {
        full.observations.push(serde_json::from_str(payload).unwrap());
        let bytes = serde_json::to_vec(&full).unwrap().len();
        assert_eq!(serialized_size(&full).unwrap(), bytes);
        boundaries.extend([bytes - 1, bytes, bytes + 1]);
    }
    for limit in boundaries {
        let (mut expected, _) = sizing_fixture(0);
        expected.pending = 8;
        let mut actual: Batch = serde_json::from_value(serde_json::to_value(&expected).unwrap()).unwrap();
        let expected_sequences = fill_reference(&mut expected, records.clone(), limit).unwrap();
        let actual_sequences = fill_batch(&mut actual, records.clone(), limit).unwrap();
        assert_eq!(actual_sequences, expected_sequences, "limit={limit}");
        assert_eq!(serde_json::to_vec(&actual).unwrap(), serde_json::to_vec(&expected).unwrap(), "limit={limit}");
    }
    let (mut batch, records) = sizing_fixture(MAX_BATCH);
    let original = records.clone();
    assert_eq!(fill_batch(&mut batch, records, MAX_BODY).unwrap(), original);
    assert_eq!(batch.observations.len(), MAX_BATCH);
    assert!(serde_json::to_vec(&batch).unwrap().len() <= MAX_BODY);
}

#[test]
fn collector_batch_sizing_rejects_invalid_metadata_without_returning_acknowledgements() {
    let (mut batch, mut records) = sizing_fixture(2);
    records.push((2, "invalid metadata".into()));
    assert_eq!(fill_batch(&mut batch, records, MAX_BODY).unwrap_err().to_string(), "invalid outbox metadata");
}

#[test]
#[ignore = "manual CPU benchmark; run with --ignored --nocapture"]
fn usage_collector_batch_sizing_benchmark() {
    let (mut before_batch, records) = sizing_fixture(MAX_BATCH);
    let mut after_batch: Batch = serde_json::from_value(serde_json::to_value(&before_batch).unwrap()).unwrap();
    let after_records = records.clone();
    let started = std::time::Instant::now();
    let before_sequences = fill_reference(&mut before_batch, records, MAX_BODY).unwrap();
    let before = started.elapsed();
    let started = std::time::Instant::now();
    let after_sequences = fill_batch(&mut after_batch, after_records, MAX_BODY).unwrap();
    let after = started.elapsed();
    assert_eq!(before_sequences, after_sequences);
    assert_eq!(serde_json::to_vec(&before_batch).unwrap(), serde_json::to_vec(&after_batch).unwrap());
    println!(
        "{}",
        json!({"records":MAX_BATCH,"wire_bytes":serialized_size(&after_batch).unwrap(),
            "observation_serializations_before":MAX_BATCH*(MAX_BATCH+1)/2,"observation_serializations_after":MAX_BATCH,
            "repeated_batch_ms":before.as_secs_f64()*1000.0,"incremental_size_ms":after.as_secs_f64()*1000.0})
    );
}

#[tokio::test]
async fn antigravity_collector_ingest_validates_provider_and_emits_progress_only_when_configured() {
    let dir = TestDir::new();
    let store = dir.store();
    let enrolled = enroll(&store, "dragon".into()).await.unwrap();
    let token = enrolled["credential"].as_str().unwrap();

    let mut good_obs = Observation::new(
        "antigravity",
        "step:431d189b-1084-4dd9-a0e9-f0f108ab59b7:1".into(),
        "antigravity",
        chrono::Utc::now().timestamp_millis(),
    );
    good_obs.actual_model = Some("gemini-4-neon-xhigh".into());
    good_obs.service_tier = Some("standard".into());
    good_obs.set_requested_speed(Some("standard"));
    good_obs.tokens = crate::usage::types::Tokens {
        input: Some(1000),
        cache_read: Some(5000),
        cache_write: Some(0),
        output: Some(200),
        ..Default::default()
    };
    good_obs.completeness = "complete".into();

    let good_batch = json!({"version":1,"observations":[good_obs],"pending":0});
    assert_eq!(
        ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&good_batch).unwrap())).await.status(),
        StatusCode::OK
    );

    let mut wrong_provider = good_obs.clone();
    wrong_provider.provider = "google".into();
    let bad_batch = json!({"version":1,"observations":[wrong_provider],"pending":0});
    assert_eq!(
        ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&bad_batch).unwrap())).await.status(),
        StatusCode::BAD_REQUEST
    );

    // Without an antigravity root, source_progress keeps two entries for older server compatibility.
    let status_two = json!({"imports":[{"source":"codex","root":"/tmp/a","enabled":true,"last_error":null,"last_scan_at_ms":chrono::Utc::now().timestamp_millis(),"imported":1,"duplicate":0,"skipped":0,"unsupported":0,"failed":0}]});
    assert_eq!(source_progress(&status_two).unwrap().len(), 2);

    // With an antigravity root configured, source_progress includes antigravity.
    let status_three = json!({"imports":[{"source":"antigravity","root":"/tmp/b","enabled":true,"last_error":null,"last_scan_at_ms":chrono::Utc::now().timestamp_millis(),"imported":3,"duplicate":0,"skipped":0,"unsupported":0,"failed":0}]});
    let progress = source_progress(&status_three).unwrap();
    assert_eq!(progress.len(), 3);
    assert_eq!(progress[2].source, ProgressSource::Antigravity);
    assert_eq!(progress[2].state, ProgressState::Ready);
    assert_eq!(progress[2].imported, 3);
    store.shutdown().await.unwrap();
}

/// What `agy usage --json` (agy 1.5.22+) prints, less the group and bucket descriptions,
/// with reset times moved to the coming days.
fn agy_quota_answer() -> Value {
    let at = |hours: i64| (chrono::Utc::now() + chrono::Duration::hours(hours)).to_rfc3339();
    let (weekly, short) = (at(49), at(4));
    json!({"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t69%\t2026-12-03T07:38:58Z\n",
        "duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},
        "command":{"name":"usage","data":{"description":"Within each group, models share a weekly limit and a 5-hour limit.","groups":[
            {"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon","buckets":[
                {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.6851280927658081,"reset_time":weekly},
                {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.9962015151977539,"reset_time":short}]},
            {"name":"Claude and GPT models","description":"Models within this group: Claude Opus 5.5","buckets":[
                {"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
                {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}})
}

fn good_reading(read_at_ms: i64) -> QuotaReport {
    QuotaReport {
        source: QuotaSource::Antigravity,
        account_key: None,
        account_label: None,
        state: QuotaState::Ok,
        read_at_ms,
        groups: quota_groups(&agy_quota_answer()["command"]["data"]),
        credits: Some(0.0),
        plan: None,
    }
}

#[tokio::test]
async fn an_older_server_still_gets_the_usage_without_the_reading() {
    let d = TestDir::new();
    let store = d.store();
    let enrolled = enroll(&store, "fake".into()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/usage-ingest", listener.local_addr().unwrap());
    let app = Router::new().route("/api/usage-ingest", post(older_endpoint)).with_state(store.clone());
    let _server = AbortOnDrop(tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }));
    let local = local_store(d.0.join("collector")).await.unwrap();
    let state = LocalState {
        version: 1,
        id: Uuid::new_v4().to_string(),
        destination: url,
        credential: enrolled["credential"].as_str().unwrap().into(),
    };
    let slot = QuotaSlot::default();
    merge_quota_slot(&slot, vec![good_reading(chrono::Utc::now().timestamp_millis())]);
    synchronize(&local, &state, Some(&slot), None).await.expect("the usage still syncs");
    let status = local_status(&local, &state).await.unwrap();
    assert_eq!(status["collector"]["state"], "ready", "{status}");
    assert!(quota_reports(&store, None).await.unwrap().is_empty());
    assert!(!slot.lock().is_empty(), "kept for a server that takes it");
}

/// Like [`older_endpoint`], for a server that takes readings but predates plans.
async fn planless_endpoint(State(store): State<Store>, headers: HeaderMap, body: Bytes) -> Response {
    let batch: Value = serde_json::from_slice(&body).unwrap();
    if batch["quota"].as_array().is_some_and(|q| q.iter().any(|r| r.get("plan").is_some())) {
        // As a server's own refusal of a field it doesn't know reads.
        return response(axum::http::StatusCode::BAD_REQUEST, "invalid metadata batch");
    }
    ingest(&store, headers, body).await
}

/// A current server that takes one reading per batch, refusing more the way it refuses
/// too many accounts.
async fn one_reading_endpoint(State(store): State<Store>, headers: HeaderMap, body: Bytes) -> Response {
    let batch: Value = serde_json::from_slice(&body).unwrap();
    if batch["quota"].as_array().is_some_and(|q| q.len() > 1) {
        return response(axum::http::StatusCode::BAD_REQUEST, "collector quota instance limit exceeded");
    }
    ingest(&store, headers, body).await
}

fn ultra() -> QuotaPlan {
    QuotaPlan { id: "g1-ultra-tier".into(), name: Some("Google AI Ultra".into()) }
}

#[tokio::test]
async fn a_server_that_predates_plans_still_gets_the_reading_and_the_live_snapshot() {
    use super::t3::{LiveReport, LiveSource};
    let d = TestDir::new();
    let store = d.store();
    let enrolled = enroll(&store, "fake".into()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/usage-ingest", listener.local_addr().unwrap());
    let app = Router::new().route("/api/usage-ingest", post(planless_endpoint)).with_state(store.clone());
    let _server = AbortOnDrop(tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }));
    let local = local_store(d.0.join("collector")).await.unwrap();
    let state = LocalState {
        version: 1,
        id: Uuid::new_v4().to_string(),
        destination: url,
        credential: enrolled["credential"].as_str().unwrap().into(),
    };
    let now = chrono::Utc::now().timestamp_millis();
    let slot = QuotaSlot::default();
    let reading = QuotaReport { plan: Some(ultra()), ..good_reading(now) };
    merge_quota_slot(&slot, vec![reading.clone()]);
    let live_slot = LiveSlot::default();
    let live =
        LiveReport { source: LiveSource::T3Code, reported_at_ms: now, active: vec![], sessions: vec![], turns: vec![] };
    merge_live_slot(&live_slot, live);
    synchronize(&local, &state, Some(&slot), Some(&live_slot)).await.expect("syncs");
    let stored = quota_reports(&store, None).await.unwrap();
    assert_eq!(stored.len(), 1);
    // Compared after the same JSON round trip the stored copy took (floats parse lossily).
    let expected: QuotaReport =
        serde_json::from_str(&serde_json::to_string(&QuotaReport { plan: None, ..reading }).unwrap()).unwrap();
    assert_eq!(stored[0].report, expected, "the numbers arrive, without the plan");
    assert!(slot.lock().is_empty(), "delivered: not sent again with every sync");
    assert!(live_slot.lock().is_none(), "the live snapshot that server takes went too");
    assert_eq!(status(&store).await.unwrap()["collectors"][0]["live"][0]["source"], "t3_code");
}

#[tokio::test]
async fn another_refusal_keeps_the_plans() {
    let d = TestDir::new();
    let store = d.store();
    let enrolled = enroll(&store, "fake".into()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/usage-ingest", listener.local_addr().unwrap());
    let app = Router::new().route("/api/usage-ingest", post(one_reading_endpoint)).with_state(store.clone());
    let _server = AbortOnDrop(tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }));
    let local = local_store(d.0.join("collector")).await.unwrap();
    let state = LocalState {
        version: 1,
        id: Uuid::new_v4().to_string(),
        destination: url,
        credential: enrolled["credential"].as_str().unwrap().into(),
    };
    let now = chrono::Utc::now().timestamp_millis();
    let keyed = |key: &str| QuotaReport { account_key: Some(key.into()), plan: Some(ultra()), ..good_reading(now) };
    let slot = QuotaSlot::default();
    merge_quota_slot(&slot, vec![keyed("antigravity"), keyed("antigravity_2")]);
    synchronize(&local, &state, Some(&slot), None).await.expect("syncs");
    let stored = quota_reports(&store, None).await.unwrap();
    assert_eq!(stored.len(), 2);
    assert!(stored.iter().all(|q| q.report.plan == Some(ultra())), "split, plans and all");
    assert!(slot.lock().is_empty());
}

#[tokio::test]
async fn plans_are_kept_beside_the_readings_a_previous_server_reads() {
    let d = TestDir::new();
    let store = d.store();
    let enrolled = enroll(&store, "The Dragon".into()).await.unwrap();
    let token = enrolled["credential"].as_str().unwrap();
    let send = |reports: Vec<QuotaReport>| {
        let raw = json!({"version":1,"observations":[],"pending":0,"quota":reports});
        ingest_reporting(&store, headers(token), Bytes::from(serde_json::to_vec(&raw).unwrap()))
    };
    let now = chrono::Utc::now().timestamp_millis();
    assert_eq!(
        send(vec![QuotaReport { plan: Some(ultra()), ..good_reading(now - 30_000) }]).await.0.status(),
        StatusCode::OK
    );
    // A previous server parses the stored readings as they are: no `plan` in them.
    let (payload, good) = store
        .call(|conn| {
            Ok(conn.query_row("SELECT payload,good_payload FROM usage_collector_quota", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?)
        })
        .await
        .unwrap();
    assert!(!payload.contains("plan") && !good.contains("plan"), "{payload}");
    let stored = quota_reports(&store, None).await.unwrap();
    assert_eq!(
        (stored[0].report.plan.clone(), stored[0].last_good.as_ref().unwrap().plan.clone()),
        (Some(ultra()), Some(ultra()))
    );
    // A failed read keeps the last good reading's plan; it isn't its own.
    let signed_out =
        QuotaReport { state: QuotaState::SignedOut, groups: vec![], credits: None, ..good_reading(now - 20_000) };
    assert_eq!(send(vec![signed_out]).await.0.status(), StatusCode::OK);
    let stored = quota_reports(&store, None).await.unwrap();
    assert_eq!(
        (stored[0].report.plan.clone(), stored[0].last_good.as_ref().unwrap().plan.clone()),
        (None, Some(ultra()))
    );
    // An older reading changes neither; a newer good one without a plan has none.
    assert_eq!(send(vec![good_reading(now - 40_000)]).await.0.status(), StatusCode::OK);
    assert_eq!(quota_reports(&store, None).await.unwrap()[0].last_good.as_ref().unwrap().plan, Some(ultra()));
    assert_eq!(send(vec![good_reading(now - 10_000)]).await.0.status(), StatusCode::OK);
    let stored = quota_reports(&store, None).await.unwrap();
    assert_eq!((stored[0].report.plan.clone(), stored[0].last_good.as_ref().unwrap().plan.clone()), (None, None));

    // A server without plans, run for a while after a rollback, stores newer readings
    // beside an older plan: that plan is not theirs.
    assert_eq!(
        send(vec![QuotaReport { plan: Some(ultra()), ..good_reading(now - 5_000) }]).await.0.status(),
        StatusCode::OK
    );
    let newer = serde_json::to_string(&good_reading(now)).unwrap();
    store
        .call(move |conn| {
            conn.execute(
                "UPDATE usage_collector_quota SET payload=?1,good_payload=?1,read_at_ms=?2",
                params![newer, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let stored = quota_reports(&store, None).await.unwrap();
    assert_eq!(stored[0].report.read_at_ms, now);
    assert_eq!((stored[0].report.plan.clone(), stored[0].last_good.as_ref().unwrap().plan.clone()), (None, None));
}

#[test]
fn plans_are_bounded_and_only_ride_good_readings() {
    let ok = QuotaReport { plan: Some(ultra()), ..good_reading(chrono::Utc::now().timestamp_millis()) };
    assert!(ok.valid());
    let unnamed = QuotaReport { plan: Some(QuotaPlan { id: "standard-tier".into(), name: None }), ..ok.clone() };
    assert!(unnamed.valid());
    for odd in [
        QuotaPlan { id: "".into(), name: None },
        QuotaPlan { id: "x".repeat(65), name: None },
        QuotaPlan { id: "g1-ultra-tier".into(), name: Some("Ultra\n".into()) },
    ] {
        assert!(!QuotaReport { plan: Some(odd), ..ok.clone() }.valid());
    }
    let signed_out = QuotaReport { state: QuotaState::SignedOut, groups: vec![], credits: None, ..ok.clone() };
    assert!(!signed_out.valid(), "a failed read names no plan");
    let mut raw = serde_json::to_value(&ok).unwrap();
    assert_eq!(raw["plan"], json!({"id": "g1-ultra-tier", "name": "Google AI Ultra"}));
    raw["plan"]["upgrade_uri"] = "https://example.com".into();
    assert!(serde_json::from_value::<QuotaReport>(raw).is_err(), "unknown plan fields are refused");
    // What `agy acp` answers to `session/new`, read the same way.
    let session = json!({"sessionId": "x", "_meta": {"antigravity": {"tier": {"name": "Google AI Ultra", "id": "g1-ultra-tier", "upgradeUri": ""}}}});
    assert_eq!(acp_plan(&session), Some(ultra()));
    assert_eq!(acp_plan(&json!({"sessionId": "x"})), None);
    assert_eq!(acp_plan(&json!({"_meta": {"antigravity": {"tier": {"name": "Google AI Ultra", "id": 7}}}})), None);
}

#[test]
fn agy_quota_answers_become_bounded_groups() {
    let groups = quota_groups(&agy_quota_answer()["command"]["data"]);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].name, "Gemini Models");
    assert_eq!(groups[0].buckets[0].id, "gemini-weekly");
    assert_eq!(groups[0].buckets[0].window, "weekly");
    assert!((groups[0].buckets[0].remaining - 0.685_128).abs() < 1e-6);
    assert!(groups[0].buckets[0].resets_at_ms.is_some());
    assert_eq!(groups[1].buckets[0].resets_at_ms, None, "an epoch reset means untouched");
    let report = good_reading(chrono::Utc::now().timestamp_millis());
    assert!(report.valid());
    // The server reads the summary into the same limits as Google's own answer.
    let mut st = crate::accounts::AccountState::default();
    crate::quota::reported(&mut st, &report.summary(), report.credits, None);
    let weekly = st.quota.limits.iter().find(|l| l.id == "antigravity:Gemini Models:gemini-weekly").unwrap();
    assert!((weekly.used_percent.unwrap() - 31.487).abs() < 0.01);
    assert_eq!(weekly.scope, crate::quota::Scope::ModelFamilies(vec!["gemini-".into()]));
    assert!(st.quota.limits.iter().any(|l| l.id == "antigravity:Claude and GPT models:3p-5h"));

    // Odd entries are dropped, not passed on.
    let odd = json!({"groups":[{"name":"x".repeat(65),"buckets":[{"id":"a","window":"weekly","remaining_fraction":0.5}]},
        {"name":"Gemini Models","buckets":[{"id":"a","window":"weekly","remaining_fraction":"half"},{"id":"b\u{7}","window":"5h","remaining_fraction":0.5},
            {"id":"c","window":"5h","remaining_fraction":7}]}]});
    let groups = quota_groups(&odd);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].buckets.len(), 1);
    assert_eq!(groups[0].buckets[0].remaining, 1.0, "clamped");
}

#[test]
fn quota_readings_from_another_machine_are_bounded() {
    let now = chrono::Utc::now().timestamp_millis();
    let ok = good_reading(now);
    assert!(ok.valid());
    let bad = |change: &dyn Fn(&mut QuotaReport)| {
        let mut report = ok.clone();
        change(&mut report);
        !report.valid()
    };
    assert!(bad(&|r| r.read_at_ms = 1_000));
    assert!(bad(&|r| r.read_at_ms = now + 2 * 86_400_000));
    assert!(bad(&|r| r.groups.clear()), "a good read has numbers");
    assert!(bad(&|r| r.state = QuotaState::SignedOut), "a failed read has none");
    assert!(bad(&|r| r.groups[0].buckets[0].remaining = 1.5));
    assert!(bad(&|r| r.groups[0].buckets[0].remaining = f64::NAN));
    assert!(bad(&|r| r.groups[0].name = "n".repeat(65)));
    assert!(bad(&|r| r.groups[0].name = "line\nbreak".into()));
    assert!(bad(&|r| r.groups[0].buckets.clear()));
    assert!(bad(&|r| r.groups = vec![r.groups[0].clone(); 9]));
    assert!(bad(&|r| r.groups[0].buckets = vec![r.groups[0].buckets[0].clone(); 9]));
    assert!(bad(&|r| r.groups[0].buckets[0].resets_at_ms = Some(1)));
    assert!(bad(&|r| r.credits = Some(-1.0)));
    let signed_out = QuotaReport { state: QuotaState::SignedOut, groups: vec![], credits: None, ..ok.clone() };
    assert!(signed_out.valid());
    // Unknown fields are refused, like the rest of a batch.
    let mut raw = serde_json::to_value(&ok).unwrap();
    raw["token"] = "x".into();
    assert!(serde_json::from_value::<QuotaReport>(raw).is_err());
}

#[tokio::test]
async fn ingest_keeps_the_newest_reading_and_the_last_good_one() {
    let d = TestDir::new();
    let store = d.store();
    let enrolled = enroll(&store, "The Dragon".into()).await.unwrap();
    let token = enrolled["credential"].as_str().unwrap();
    let id = enrolled["collector"]["id"].as_str().unwrap().to_string();
    let send = |quota: Vec<QuotaReport>| {
        let raw = json!({"version":1,"observations":[],"pending":0,"quota":quota});
        ingest_reporting(&store, headers(token), Bytes::from(serde_json::to_vec(&raw).unwrap()))
    };
    let now = chrono::Utc::now().timestamp_millis();
    let (response, notice) = send(vec![good_reading(now - 10_000)]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await["acknowledged_quota"], 1);
    assert_eq!(notice.quota_from.as_deref(), Some(id.as_str()));
    // Two readings, or a bad one, are refused whole.
    let (response, notice) = send(vec![good_reading(now), good_reading(now)]).await;
    assert_eq!((response.status(), notice.quota_from), (StatusCode::BAD_REQUEST, None));
    let mut wild = good_reading(now);
    wild.groups[0].buckets[0].remaining = 2.0;
    assert_eq!(send(vec![wild]).await.0.status(), StatusCode::BAD_REQUEST);
    // No reading, no account update.
    let (response, notice) = send(vec![]).await;
    assert_eq!((response.status(), notice.quota_from), (StatusCode::OK, None));

    let signed_out = QuotaReport { state: QuotaState::SignedOut, groups: vec![], credits: None, ..good_reading(now) };
    assert_eq!(send(vec![signed_out]).await.0.status(), StatusCode::OK);
    // A delayed older reading is acknowledged but replaces nothing.
    assert_eq!(send(vec![good_reading(now - 20_000)]).await.0.status(), StatusCode::OK);
    let stored = quota_reports(&store, Some(id.clone())).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].report.state, QuotaState::SignedOut);
    assert_eq!(stored[0].report.read_at_ms, now);
    assert_eq!(stored[0].last_good.as_ref().unwrap().read_at_ms, now - 10_000);
    assert_eq!(stored[0].collector_label, "The Dragon");
    let listed = status(&store).await.unwrap();
    assert_eq!(listed["collectors"][0]["quota"][0]["state"], "signed_out");
    assert_eq!(listed["collectors"][0]["quota"][0]["source"], "antigravity");
    assert!(!listed.to_string().contains("gemini-weekly"), "the numbers belong to the account");
    assert_eq!(collector_label(&store, id.clone()).await.unwrap(), Some(("The Dragon".into(), false)));
    assert_eq!(collector_label(&store, Uuid::new_v4().to_string()).await.unwrap(), None);
}

/// A stand-in for `agy`: a script that answers like the real CLI.
#[cfg(unix)]
fn fake_agy(dir: &Path, script: &str) -> Agy {
    use std::os::unix::fs::PermissionsExt;
    let program = dir.join("agy");
    fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let work = dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let log_dir = dir.join("agy-logs");
    fs::create_dir_all(&log_dir).unwrap();
    Agy {
        program,
        home: Some(dir.join("home")),
        t3_dir: None,
        work,
        log_dir,
        every: Duration::from_secs(300),
        timeout: Duration::from_secs(3),
    }
}

#[tokio::test]
#[cfg(unix)]
async fn the_collector_reads_quota_with_agy_usage_and_sends_it_once() {
    let d = TestDir::new();
    let answer = agy_quota_answer().to_string();
    // Records its arguments and HOME, then answers `usage --json`.
    let agy = fake_agy(
        &d.0,
        &format!(
            "echo \"$@|$HOME|$AGY_CLI_DISABLE_AUTO_UPDATE|$(pwd)\" >> \"{}\"\n[ \"$1 $2\" = \"usage --json\" ] || exit 9\nprintf '%s\\n' '{answer}'",
            d.0.join("calls").display()
        ),
    );
    let report = read_quota(&agy).await;
    assert_eq!(report.state, QuotaState::Ok);
    assert_eq!(report.groups.len(), 2);
    assert_eq!(report.credits, None);
    assert!(report.valid());
    let calls = fs::read_to_string(d.0.join("calls")).unwrap();
    let lines: Vec<_> = calls.lines().collect();
    assert_eq!(lines.len(), 1);
    let expected = format!("usage --json|{}|true|{}", d.0.join("home").display(), d.0.join("work").display());
    assert_eq!(lines[0], expected);

    // Delivered with the next batch, then not again.
    let store = d.store();
    let enrolled = enroll(&store, "fake".into()).await.unwrap();
    let (url, server_task) = server(store.clone()).await;
    let state_dir = d.0.join("collector");
    let local = local_store(state_dir.clone()).await.unwrap();
    let state = LocalState {
        version: 1,
        id: Uuid::new_v4().to_string(),
        destination: url,
        credential: enrolled["credential"].as_str().unwrap().into(),
    };
    let slot = QuotaSlot::default();
    merge_quota_slot(&slot, vec![report.clone()]);
    synchronize(&local, &state, Some(&slot), None).await.unwrap();
    assert!(slot.lock().is_empty(), "delivered");
    let stored = quota_reports(&store, None).await.unwrap();
    assert_eq!(stored[0].report, report);
    synchronize(&local, &state, Some(&slot), None).await.unwrap();
    record_quota(&local, &report).await.unwrap();
    let shown = local_status(&local, &state).await.unwrap();
    assert_eq!(shown["collector"]["outbox"]["metadata"]["quota_state"], "ok");

    // `run_loop` with `once: true` reads automatically and delivers the reading before returning.
    // Its first good reading of a signed-in Google account also asks `agy acp` for the plan
    // (this stand-in has none to give).
    let cli = d.0.join("home/.gemini/antigravity-cli");
    fs::create_dir_all(&cli).unwrap();
    fs::write(
        cli.join("cli.log"),
        "I1205 11:54:59.268465 1 server_oauth.go:226] OAuth: authenticated successfully as alice@example.com\n",
    )
    .unwrap();
    run_loop(&local, &state, true, Some(agy), None, None).await.unwrap();
    let calls = fs::read_to_string(d.0.join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 3, "{calls}");
    assert!(calls.lines().nth(2).unwrap().starts_with("acp|"), "{calls}");
    let stored = quota_reports(&store, None).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].report.state, QuotaState::Ok);

    local.shutdown().await.unwrap();
    server_task.abort();
}

#[tokio::test]
#[cfg(unix)]
async fn agy_without_a_sign_in_or_answer_is_reported_not_retried_forever() {
    let d = TestDir::new();
    // Without a sign-in, `agy usage --json` exits 1 immediately with "Please sign in…".
    let signed_out = fake_agy(
        &d.0,
        "echo 'Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.' >&2; exit 1",
    );
    let report = read_quota(&signed_out).await;
    assert_eq!(report.state, QuotaState::SignedOut);
    assert!(report.valid() && report.groups.is_empty());
    // Older prints or hung sign-in links also end cleanly.
    let waiting = fake_agy(&d.0, "echo 'Authentication required. Please visit the URL to log in:' >&2\nsleep 30");
    let started = std::time::Instant::now();
    let report = read_quota(&waiting).await;
    assert_eq!(report.state, QuotaState::SignedOut);
    assert!(started.elapsed() < Duration::from_secs(10), "ended at the timeout");
    let gave_up = fake_agy(&d.0, r#"echo '{"status":"ERROR","error":"authentication failed or timed out"}'; exit 1"#);
    assert_eq!(read_quota(&gave_up).await.state, QuotaState::SignedOut);
    // An older CLI without `usage` is reported as unavailable.
    let old_cli = fake_agy(&d.0, r#"echo 'Error: unexpected argument "usage".' >&2; exit 1"#);
    assert_eq!(read_quota(&old_cli).await.state, QuotaState::Unavailable);
    // Anything else is unavailable: a crash, no groups, or no program at all.
    let crashed = fake_agy(&d.0, "echo boom >&2; exit 3");
    assert_eq!(read_quota(&crashed).await.state, QuotaState::Unavailable);
    let empty = fake_agy(&d.0, r#"echo '{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}'"#);
    assert_eq!(read_quota(&empty).await.state, QuotaState::Unavailable);
    let mut missing = fake_agy(&d.0, "true");
    missing.program = d.0.join("not-there");
    assert_eq!(read_quota(&missing).await.state, QuotaState::Unavailable);
}

/// A stand-in for `agy` 1.5.23: `usage --json` answers, `acp` answers `initialize`
/// (saying it names the plan, unless `no-tier` exists) and `session/new` (naming Google AI
/// Ultra) and saves an empty conversation the way agy does, and `conversations clean`
/// deletes it. Each call is logged to `calls`; `acp` fails while `acp-down` exists, and
/// signs in to the email in `switch-to` while it opens the session.
#[cfg(unix)]
fn fake_agy_with_acp(dir: &Path) -> Agy {
    let script = r#"echo "$*" >> "DIR/calls"
case "$1" in
usage) printf '%s\n' 'ANSWER' ;;
acp)
  [ -f "DIR/acp-down" ] && exit 1
  read -r hello || exit 0
  if [ -f "DIR/no-tier" ]; then
    printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
  else
    printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{}}' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"_meta":{"antigravity":{"tier":true}}}}}'
  fi
  read -r new || exit 0
  [ -f "DIR/switch-to" ] && echo "I1205 12:00:00.000000 1 server_oauth.go:226] OAuth: authenticated successfully as $(cat "DIR/switch-to")" > "$HOME/.gemini/antigravity-cli/cli.log"
  n=$(cat "DIR/sessions" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "DIR/sessions"
  sid="11111111-1111-4111-8111-00000000000$n"
  printf '%s\n' "$new" > "DIR/session-new"
  cli="$HOME/.gemini/antigravity-cli"
  mkdir -p "$cli/conversations" "$cli/brain/$sid/scratch" "$cli/brain/$sid/.user_uploaded"
  touch "$cli/conversations/$sid.db"
  printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"$sid\",\"_meta\":{\"antigravity\":{\"tier\":{\"name\":\"Google AI Ultra\",\"id\":\"g1-ultra-tier\",\"upgradeUri\":\"\"}}}}}"
  cat > /dev/null ;;
conversations) rm "$HOME/.gemini/antigravity-cli/conversations/$4.db" ;;
*) exit 9 ;;
esac"#
        .replace("DIR", &dir.display().to_string())
        .replace("ANSWER", &agy_quota_answer().to_string());
    let agy = fake_agy(dir, &script);
    fs::create_dir_all(dir.join("home/.gemini/antigravity-cli")).unwrap();
    agy
}

#[cfg(unix)]
fn acp_calls(dir: &Path) -> usize {
    fs::read_to_string(dir.join("calls")).unwrap_or_default().lines().filter(|l| *l == "acp").count()
}

#[cfg(unix)]
fn sessions(dir: &Path) -> usize {
    fs::read_to_string(dir.join("sessions")).map_or(0, |n| n.trim().parse().unwrap())
}

/// One round as `quota_loop` runs it: the readings it hands on, then the plans that are due.
#[cfg(unix)]
async fn round(agy: &Agy, book: &mut PlanBook, now: i64) -> Vec<QuotaReport> {
    let mut sessions = SessionBook::default();
    let mut reads = read_all_quotas(agy, &mut sessions).await;
    book.attach(&mut reads, now);
    book.refresh(agy, &reads, now).await;
    reads.into_iter().map(|r| r.report).collect()
}

#[tokio::test]
#[cfg(unix)]
async fn the_plan_comes_from_agy_acp_once_a_day_and_its_session_is_deleted() {
    let d = TestDir::new();
    let agy = fake_agy_with_acp(&d.0);
    let cli = d.0.join("home/.gemini/antigravity-cli");
    fs::write(
        cli.join("cli.log"),
        "I1205 11:54:59.268465 1 server_oauth.go:226] OAuth: authenticated successfully as alice@example.com\n",
    )
    .unwrap();
    let mut book = PlanBook::default();
    let now = chrono::Utc::now().timestamp_millis();
    // The plan is read once the first readings are out, and rides the next ones.
    let reports = round(&agy, &mut book, now).await;
    assert_eq!((reports[0].state, &reports[0].plan), (QuotaState::Ok, &None));
    let reports = round(&agy, &mut book, now + 300_000).await;
    assert_eq!(reports[0].plan, Some(ultra()));
    assert!(reports[0].valid());
    // The session opened in the collector's own empty folder, with no tools.
    let opened: Value = serde_json::from_str(&fs::read_to_string(d.0.join("session-new")).unwrap()).unwrap();
    assert_eq!(opened["method"], "session/new");
    assert_eq!(opened["params"], json!({"cwd": std::path::absolute(d.0.join("work")).unwrap(), "mcpServers": []}));
    // Its empty conversation is deleted with agy's own command; nothing else is touched.
    let first = "11111111-1111-4111-8111-000000000001";
    let calls = fs::read_to_string(d.0.join("calls")).unwrap();
    let clean = format!("conversations clean --yes {first}");
    assert_eq!(calls.lines().collect::<Vec<_>>(), ["usage --json", "acp", clean.as_str(), "usage --json"]);
    assert!(!cli.join(format!("conversations/{first}.db")).exists());
    assert!(cli.join("brain").join(first).join("scratch").is_dir(), "agy's own folders are left as agy leaves them");

    // A day on it is read again.
    round(&agy, &mut book, now + 23 * 3_600_000).await;
    assert_eq!(acp_calls(&d.0), 1);
    assert_eq!(round(&agy, &mut book, now + 25 * 3_600_000).await[0].plan, Some(ultra()));
    assert_eq!((acp_calls(&d.0), sessions(&d.0)), (2, 2));
    // An agy that doesn't say it names the plan opens no session for it.
    fs::write(d.0.join("no-tier"), "").unwrap();
    round(&agy, &mut book, now + 50 * 3_600_000).await;
    assert_eq!((acp_calls(&d.0), sessions(&d.0)), (3, 2));
    assert_eq!(round(&agy, &mut book, now + 51 * 3_600_000).await[0].plan, None);
    assert!(book.0["antigravity"].answered, "asked again in a day, not an hour");

    // The book outlives the collector.
    let local = local_store(d.0.join("collector")).await.unwrap();
    assert_eq!(load_plans(&local).await, PlanBook::default());
    save_plans(&local, &book).await.unwrap();
    assert_eq!(load_plans(&local).await, book);
    local.shutdown().await.unwrap();

    // A failed quota read asks for no plan and carries none.
    fs::write(d.0.join("calls"), "").unwrap();
    let signed_out = fake_agy(&d.0, "echo 'Error: Please sign in to view account usage.' >&2; exit 1");
    let reports = round(&signed_out, &mut book, now + 80 * 3_600_000).await;
    assert_eq!((reports[0].state, &reports[0].plan), (QuotaState::SignedOut, &None));
    assert_eq!(acp_calls(&d.0), 0);
}

#[tokio::test]
#[cfg(unix)]
async fn plans_follow_the_google_account_and_are_retried_hourly() {
    let d = TestDir::new();
    let agy = fake_agy_with_acp(&d.0);
    let signed_in_as = |email: &str| {
        let line =
            format!("I1205 11:54:59.268465 1 server_oauth.go:226] OAuth: authenticated successfully as {email}\n");
        fs::write(d.0.join("home/.gemini/antigravity-cli/cli.log"), line).unwrap();
    };
    let mut book = PlanBook::default();
    let t0 = chrono::Utc::now().timestamp_millis();
    let minutes = |m: i64| t0 + m * 60_000;

    // agy doesn't answer: asked again an hour later, not sooner.
    signed_in_as("alice@example.com");
    fs::write(d.0.join("acp-down"), "").unwrap();
    round(&agy, &mut book, t0).await;
    round(&agy, &mut book, minutes(30)).await;
    assert_eq!(acp_calls(&d.0), 1);
    fs::remove_file(d.0.join("acp-down")).unwrap();
    round(&agy, &mut book, minutes(61)).await;
    assert_eq!(acp_calls(&d.0), 2);
    let reports = round(&agy, &mut book, minutes(62)).await;
    assert_eq!((reports[0].account_label.as_deref(), &reports[0].plan), (Some("alice@example.com"), &Some(ultra())));

    // Another Google account in that home never shows Alice's plan: it is read for Bob
    // once 10 minutes have passed since the last read.
    signed_in_as("bob@example.com");
    assert_eq!(round(&agy, &mut book, minutes(65)).await[0].plan, None);
    assert_eq!(acp_calls(&d.0), 2);
    assert_eq!(round(&agy, &mut book, minutes(72)).await[0].plan, None);
    assert_eq!(acp_calls(&d.0), 3);
    let reports = round(&agy, &mut book, minutes(73)).await;
    assert_eq!((reports[0].account_label.as_deref(), &reports[0].plan), (Some("bob@example.com"), &Some(ultra())));
    assert_eq!(book.0["antigravity"].email.as_deref(), Some("bob@example.com"));
    // A reading whose email agy's log no longer names is not taken for Bob's either.
    fs::remove_file(d.0.join("home/.gemini/antigravity-cli/cli.log")).unwrap();
    assert_eq!(round(&agy, &mut book, minutes(74)).await[0].plan, None);
    signed_in_as("bob@example.com");

    // A failed read for the same account keeps its plan, and is retried within the hour.
    fs::write(d.0.join("acp-down"), "").unwrap();
    let day = 24 * 60;
    round(&agy, &mut book, minutes(day + 90)).await;
    assert!(!book.0["antigravity"].answered);
    assert_eq!(round(&agy, &mut book, minutes(day + 91)).await[0].plan, Some(ultra()));
    // A clock set back reads again rather than trusting a read from the future.
    let calls = acp_calls(&d.0);
    round(&agy, &mut book, minutes(-5)).await;
    assert_eq!(acp_calls(&d.0), calls + 1);

    // A plan read while the home signed in to another account counts for neither: it is
    // read again for that account 10 minutes on.
    fs::remove_file(d.0.join("acp-down")).unwrap();
    fs::write(d.0.join("switch-to"), "carol@example.com").unwrap();
    let calls = acp_calls(&d.0);
    round(&agy, &mut book, minutes(day + 200)).await;
    assert_eq!(acp_calls(&d.0), calls + 1);
    let kept = &book.0["antigravity"];
    assert_eq!((kept.email.as_deref(), kept.answered, &kept.plan), (Some("bob@example.com"), false, &Some(ultra())));
    fs::remove_file(d.0.join("switch-to")).unwrap();
    let reports = round(&agy, &mut book, minutes(day + 201)).await;
    assert_eq!((reports[0].account_label.as_deref(), &reports[0].plan), (Some("carol@example.com"), &None));
    round(&agy, &mut book, minutes(day + 211)).await;
    let reports = round(&agy, &mut book, minutes(day + 212)).await;
    assert_eq!((reports[0].account_label.as_deref(), &reports[0].plan), (Some("carol@example.com"), &Some(ultra())));
    signed_in_as("bob@example.com");
    assert_eq!(round(&agy, &mut book, minutes(day + 213)).await[0].plan, None, "never Carol's for Bob");

    // A plan agy hasn't answered for in three days isn't shown, also while it is asked
    // every hour and can't answer.
    signed_in_as("carol@example.com");
    fs::write(d.0.join("acp-down"), "").unwrap();
    let calls = acp_calls(&d.0);
    let read = day + 211;
    for (at, plan) in
        [(read + day + 1, Some(ultra())), (read + 2 * day + 1, Some(ultra())), (read + 3 * day - 1, Some(ultra()))]
    {
        assert_eq!(round(&agy, &mut book, minutes(at)).await[0].plan, plan);
    }
    assert_eq!(acp_calls(&d.0), calls + 3);
    assert_eq!(round(&agy, &mut book, minutes(read + 3 * day + 1)).await[0].plan, None);
    assert_eq!(acp_calls(&d.0), calls + 3, "the last try was within the hour");
    assert_eq!(round(&agy, &mut book, minutes(read + 3 * day + 70)).await[0].plan, None);
    assert_eq!(acp_calls(&d.0), calls + 4);
    fs::remove_file(d.0.join("acp-down")).unwrap();

    // An account not asked about for three days leaves the book; one missed for a while (a
    // T3 Code settings hiccup) keeps its plan.
    let later = minutes(5 * day);
    let entry = |at: i64| PlanEntry {
        plan: Some(ultra()),
        email: None,
        checked_at_ms: at,
        answered: true,
        read_at_ms: Some(at),
    };
    book.0.insert("antigravity:antigravity_gone".into(), entry(later - 3 * day * 60_000 - 1));
    book.0.insert("antigravity:antigravity_missed".into(), entry(later - 60 * 60_000));
    round(&agy, &mut book, later).await;
    assert_eq!(book.0.keys().collect::<Vec<_>>(), ["antigravity", "antigravity:antigravity_missed"]);
}

#[tokio::test]
#[cfg(unix)]
async fn one_plan_is_read_per_round_the_longest_waiting_first() {
    let d = TestDir::new();
    let t3_dir = d.0.join("t3-userdata");
    fs::create_dir_all(&t3_dir).unwrap();
    fs::write(
        t3_dir.join("settings.json"),
        json!({
            "providerInstances": {
                "antigravity": {"driver": "antigravity", "displayName": "Antigravity", "enabled": true},
                "antigravity_work": {"driver": "antigravity", "displayName": "Work AG", "enabled": true},
                "antigravity_new": {"driver": "antigravity", "displayName": "New AG", "enabled": true}
            }
        })
        .to_string(),
    )
    .unwrap();
    let home = |key: &str| t3_dir.join("providers/antigravity").join(imports::hash(key.as_bytes())).join("usage-home");
    let cli = |key: &str| home(key).join(".gemini/antigravity-cli");
    for (key, email) in [
        ("antigravity", Some("alice@example.com")),
        ("antigravity_work", Some("bob@example.com")),
        ("antigravity_new", None),
    ] {
        fs::create_dir_all(cli(key)).unwrap();
        if let Some(email) = email {
            let line =
                format!("I1205 11:54:59.268465 1 server_oauth.go:226] OAuth: authenticated successfully as {email}\n");
            fs::write(cli(key).join("cli.log"), line).unwrap();
        }
    }
    let probed = |key: &str| fs::read_dir(cli(key).join("brain")).map_or(0, |d| d.count());
    let mut agy = fake_agy_with_acp(&d.0);
    agy.t3_dir = Some(t3_dir.clone());
    let mut book = PlanBook::default();
    let t0 = chrono::Utc::now().timestamp_millis();

    // One account per round; one agy names no Google account for isn't asked.
    round(&agy, &mut book, t0).await;
    assert_eq!((probed("antigravity"), probed("antigravity_work"), probed("antigravity_new")), (1, 0, 0));
    let reports = round(&agy, &mut book, t0 + 300_000).await;
    assert_eq!((probed("antigravity"), probed("antigravity_work"), probed("antigravity_new")), (1, 1, 0));
    let plans = reports.iter().map(|r| r.plan.clone()).collect::<Vec<_>>();
    assert_eq!(plans, [Some(ultra()), None, None], "Alice, New AG, Bob");
    let reports = round(&agy, &mut book, t0 + 600_000).await;
    let plans = reports.iter().map(|r| r.plan.clone()).collect::<Vec<_>>();
    assert_eq!(plans, [Some(ultra()), None, Some(ultra())]);
    assert_eq!(acp_calls(&d.0), 2);
    // A day on, the one asked first is asked first again.
    round(&agy, &mut book, t0 + 25 * 3_600_000).await;
    assert_eq!((probed("antigravity"), probed("antigravity_work")), (2, 1));
    round(&agy, &mut book, t0 + 25 * 3_600_000 + 300_000).await;
    assert_eq!((probed("antigravity"), probed("antigravity_work")), (2, 2));
}

#[test]
fn quota_options_are_checked() {
    let d = TestDir::new();
    let args = |agy: &str, quota_every: u64| QuotaArgs {
        antigravity_quota: true,
        agy: agy.into(),
        agy_home: None,
        quota_every,
    };
    assert!(Agy::new(&d.0, args("", 300), None).is_err());
    assert!(Agy::new(&d.0, args("agy", 59), None).is_err());
    let agy = Agy::new(&d.0, args("agy", 300), None).unwrap();
    assert_eq!(agy.work, d.0.join("agy"));
    assert!(agy.work.is_dir());
    assert_eq!(agy.every, Duration::from_secs(300));
    assert_eq!(agy.timeout, AGY_TIMEOUT);
}

#[tokio::test]
async fn ingest_accepts_t3_live_report_and_t3_code_observations_and_rejects_bad_live() {
    use super::t3::{LiveActiveRun, LiveProviderSessions, LiveReport, LiveSource, LiveTurn};
    use crate::usage::types::Tokens;
    let d = TestDir::new();
    let store = d.store();
    let enrolled = enroll(&store, "The Dragon".into()).await.unwrap();
    let token = enrolled["credential"].as_str().unwrap();
    let id = enrolled["collector"]["id"].as_str().unwrap().to_string();
    let now = chrono::Utc::now().timestamp_millis();
    let sid = "a".repeat(64);
    let tid = format!("turn:{}", "b".repeat(64));
    let live_turn = LiveTurn {
        turn_id: tid.clone(),
        provider: "antigravity".into(),
        account_key: Some("antigravity".into()),
        model: "gemini-4-neon-xhigh".into(),
        session_id: sid.clone(),
        completed_at_ms: now - 1_000,
        latency_ms: 12_000,
        ttft_ms: Some(1_500),
        stream_ms: Some(9_000),
        status: 200,
        speed: Some("standard".into()),
        tokens: Tokens {
            input: Some(2500),
            cache_read: Some(100_000),
            cache_write: Some(0),
            output: Some(1000),
            reasoning: Some(600),
            ..Tokens::default()
        },
        completeness: "complete".into(),
    };
    let obs = live_turn.to_observation().unwrap();
    let live = LiveReport {
        source: LiveSource::T3Code,
        reported_at_ms: now,
        active: vec![LiveActiveRun {
            provider: "antigravity".into(),
            account_key: Some("antigravity".into()),
            model: Some("gemini-4-neon".into()),
            session_id: sid,
            started_at_ms: now - 3_000,
        }],
        sessions: vec![LiveProviderSessions {
            provider: "antigravity".into(),
            account_key: Some("antigravity".into()),
            sessions_5m: 2,
            ongoing_30m: 3,
        }],
        turns: vec![live_turn],
    };
    let payload = json!({
        "version": 1,
        "observations": [obs],
        "pending": 1,
        "live": live
    });
    let (resp, notice) =
        ingest_reporting(&store, headers(token), Bytes::from(serde_json::to_vec(&payload).unwrap())).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let ack = body(resp).await;
    assert_eq!(ack["acknowledged"], 1);
    assert_eq!(ack["acknowledged_live"], 1);
    let ingested_live = notice.live.expect("live notice");
    assert_eq!(ingested_live.collector_id, id);
    assert_eq!(ingested_live.collector_label, "The Dragon");
    assert_eq!(ingested_live.report.active.len(), 1);
    assert_eq!(ingested_live.report.turns.len(), 1);

    let listed = status(&store).await.unwrap();
    assert_eq!(listed["collectors"][0]["live"][0]["source"], "t3_code");
    assert_eq!(listed["collectors"][0]["live"][0]["active"], 1);
    assert_eq!(listed["collectors"][0]["live"][0]["turns"], 1);

    // Invalid live report (bad timestamp) is rejected.
    let bad = json!({"version":1,"observations":[],"live":{"source":"t3_code","reported_at_ms":1}});
    let (resp, notice) = ingest_reporting(&store, headers(token), Bytes::from(serde_json::to_vec(&bad).unwrap())).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(notice.live.is_none());
}

#[tokio::test]
async fn collector_retries_without_live_against_an_older_server() {
    use super::t3::{LiveReport, LiveSource};
    let d = TestDir::new();
    let store = d.store();
    let enrolled = enroll(&store, "old-server-live".into()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/usage-ingest", listener.local_addr().unwrap());
    let app = Router::new().route("/api/usage-ingest", post(older_endpoint)).with_state(store.clone());
    let _server = AbortOnDrop(tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }));
    let local = local_store(d.0.join("collector")).await.unwrap();
    let state = LocalState {
        version: 1,
        id: Uuid::new_v4().to_string(),
        destination: url,
        credential: enrolled["credential"].as_str().unwrap().into(),
    };
    let live_slot = LiveSlot::default();
    merge_live_slot(
        &live_slot,
        LiveReport {
            source: LiveSource::T3Code,
            reported_at_ms: chrono::Utc::now().timestamp_millis(),
            active: vec![],
            sessions: vec![],
            turns: vec![],
        },
    );
    synchronize(&local, &state, None, Some(&live_slot)).await.expect("usage still syncs without live");
    assert!(live_slot.lock().is_some(), "kept unsent for a newer server");
}

#[tokio::test]
#[cfg(unix)]
async fn t3_dir_reads_multiple_antigravity_instances_with_emails_and_rejects_duplicate_keys() {
    let d = TestDir::new();
    let t3_dir = d.0.join("t3-userdata");
    fs::create_dir_all(&t3_dir).unwrap();
    fs::write(
        t3_dir.join("settings.json"),
        json!({
            "providerInstances": {
                "antigravity": {"driver": "antigravity", "displayName": "Antigravity", "enabled": true},
                "antigravity_work": {"driver": "antigravity", "displayName": "Work AG", "enabled": true},
                "antigravity_off": {"driver": "antigravity", "displayName": "Disabled", "enabled": false},
                "claudeAgent": {"driver": "claudeAgent", "enabled": true}
            }
        })
        .to_string(),
    )
    .unwrap();
    let h1 = imports::hash(b"antigravity");
    let h2 = imports::hash(b"antigravity_work");
    let uh1 = t3_dir.join("providers/antigravity").join(&h1).join("usage-home");
    let uh2 = t3_dir.join("providers/antigravity").join(&h2).join("usage-home");
    fs::create_dir_all(uh1.join(".gemini/antigravity-cli")).unwrap();
    fs::create_dir_all(uh2.join(".gemini/antigravity-cli")).unwrap();
    fs::write(
        uh1.join(".gemini/antigravity-cli/cli.log"),
        "I1204 17:01:45.497563 1 server_oauth.go:226] OAuth: authenticated successfully as alice@gmail.com\n",
    )
    .unwrap();
    // Second instance has no cli.log email, so it falls back to displayName ("Work AG").
    let answer = agy_quota_answer().to_string();
    let mut agy =
        fake_agy(&d.0, &format!("echo \"$HOME\" >> \"{}\"\nprintf '%s\\n' '{answer}'", d.0.join("homes").display()));
    agy.t3_dir = Some(t3_dir);
    let mut sessions = SessionBook::default();
    let reports: Vec<QuotaReport> = read_all_quotas(&agy, &mut sessions).await.into_iter().map(|r| r.report).collect();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].account_key.as_deref(), Some("antigravity"));
    assert_eq!(reports[0].account_label.as_deref(), Some("alice@gmail.com"));
    assert_eq!(reports[1].account_key.as_deref(), Some("antigravity_work"));
    assert_eq!(reports[1].account_label.as_deref(), Some("Work AG"));

    let store = d.store();
    let enrolled = enroll(&store, "The Dragon".into()).await.unwrap();
    let token = enrolled["credential"].as_str().unwrap();
    let id = enrolled["collector"]["id"].as_str().unwrap().to_string();
    let raw = json!({"version":1,"observations":[],"pending":0,"quota":reports});
    let auth = authenticate_batch(&store, headers(token), Bytes::from(serde_json::to_vec(&raw).unwrap()))
        .await
        .expect("authenticated");
    let candidate_keys: Vec<String> =
        auth.provision_candidates.iter().map(|q| t3::canonical_watch_key(q.account_key.as_deref()).into()).collect();
    assert_eq!(candidate_keys, vec!["antigravity".to_string(), "antigravity_work".to_string()]);
    let (resp, _notice) = commit_authenticated_batch(&store, auth, &WatchAccountMap::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body(resp).await["acknowledged_quota"], 2);
    let stored = quota_reports(&store, Some(id)).await.unwrap();
    assert_eq!(stored.len(), 2);
    let listed = status(&store).await.unwrap();
    assert_eq!(listed["collectors"][0]["quota"].as_array().unwrap().len(), 2);

    // Duplicate account_key in the same batch is rejected.
    let dup = json!({"version":1,"observations":[],"pending":0,"quota":[reports[1].clone(), reports[1].clone()]});
    assert_eq!(
        ingest_reporting(&store, headers(token), Bytes::from(serde_json::to_vec(&dup).unwrap())).await.0.status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn per_collector_quota_instance_limit_is_enforced_across_batches() {
    let d = TestDir::new();
    let store = d.store();
    let enrolled = enroll(&store, "The Dragon".into()).await.unwrap();
    let token = enrolled["credential"].as_str().unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let make_report = |i: usize| QuotaReport {
        source: QuotaSource::Antigravity,
        account_key: Some(format!("antigravity_{i}")),
        account_label: Some(format!("user{i}@example.com")),
        state: QuotaState::Ok,
        read_at_ms: now,
        groups: vec![QuotaGroup {
            name: "Gemini Models".into(),
            buckets: vec![QuotaBucket {
                id: "gemini-weekly".into(),
                window: "weekly".into(),
                remaining: 0.9,
                resets_at_ms: None,
            }],
        }],
        credits: None,
        plan: None,
    };
    // Fill up to MAX_QUOTA_REPORTS across separate batches.
    for i in 0..MAX_QUOTA_REPORTS {
        let raw = json!({"version":1,"observations":[],"pending":0,"quota":[make_report(i)]});
        let resp = ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&raw).unwrap())).await;
        assert_eq!(resp.status(), StatusCode::OK, "instance {i} within cap");
    }
    // Updating an existing key still succeeds, while a 17th distinct key is rejected.
    let mut updated = make_report(0);
    updated.read_at_ms = now + 1000;
    let ok_update = json!({"version":1,"observations":[],"pending":0,"quota":[updated]});
    assert_eq!(
        ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&ok_update).unwrap())).await.status(),
        StatusCode::OK
    );
    let overflow = json!({"version":1,"observations":[],"pending":0,"quota":[make_report(MAX_QUOTA_REPORTS)]});
    assert_eq!(
        ingest(&store, headers(token), Bytes::from(serde_json::to_vec(&overflow).unwrap())).await.status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn pre_t3_server_delivers_supported_sources_and_legacy_quota_while_retaining_t3_code_rows() {
    // Simulates a Fusebox server that supports legacy single-account quota (no account_key/account_label),
    // rejects `live`, and rejects `t3_code` observations.
    async fn pre_t3_endpoint(State(store): State<Store>, headers: HeaderMap, body: Bytes) -> Response {
        let batch: Value = serde_json::from_slice(&body).unwrap();
        if batch.get("live").is_some() {
            return (StatusCode::BAD_REQUEST, "unknown field live").into_response();
        }
        if batch["observations"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|o| o["source"].as_str() == Some("t3_code")))
        {
            return (StatusCode::BAD_REQUEST, "collector source not allowed").into_response();
        }
        if let Some(quotas) = batch.get("quota").and_then(Value::as_array)
            && quotas.iter().any(|q| q.get("account_key").is_some() || q.get("account_label").is_some())
        {
            return (StatusCode::BAD_REQUEST, "unknown field account_key").into_response();
        }
        ingest(&store, headers, body).await
    }

    let d = TestDir::new();
    let server_store = d.store();
    let enrolled = enroll(&server_store, "The Dragon".into()).await.unwrap();
    let token = enrolled["credential"].as_str().unwrap().to_string();
    let collector_id = enrolled["collector"]["id"].as_str().unwrap().to_string();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/usage-ingest", listener.local_addr().unwrap());
    let app = Router::new().route("/api/usage-ingest", post(pre_t3_endpoint)).with_state(server_store.clone());
    let _handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let state_dir = d.0.join("collector");
    secure_dir(&state_dir).unwrap();
    let local = local_store(state_dir.clone()).await.unwrap();
    let state = LocalState { version: 1, id: collector_id.clone(), destination: url, credential: token };

    // Enqueue both a supported codex observation and a t3_code observation into the outbox.
    let now = chrono::Utc::now().timestamp_millis();
    let codex_obs = observation("resp-codex-1");
    let mut t3_obs = Observation::new("t3_code", "t3:turn-1".into(), "antigravity", now);
    t3_obs.actual_model = Some("gemini-4-neon".into());
    t3_obs.tokens.input = Some(100);
    t3_obs.tokens.output = Some(50);
    t3_obs.completeness = "complete".into();
    local
        .call(move |conn| {
            conn.execute(
                "INSERT INTO usage_collector_outbox(event_key,payload,created_at_ms) VALUES(?1,?2,?3)",
                params!["codex:response:resp-codex-1", serde_json::to_string(&codex_obs)?, now],
            )?;
            conn.execute(
                "INSERT INTO usage_collector_outbox(event_key,payload,created_at_ms) VALUES(?1,?2,?3)",
                params!["t3_code:t3:turn-1", serde_json::to_string(&t3_obs)?, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Queue multi-account quota (default + secondary) and a live snapshot.
    let make_quota = |key: &str, label: &str, rem: f64| QuotaReport {
        source: QuotaSource::Antigravity,
        account_key: Some(key.into()),
        account_label: Some(label.into()),
        state: QuotaState::Ok,
        read_at_ms: now,
        groups: vec![QuotaGroup {
            name: "Gemini Models".into(),
            buckets: vec![QuotaBucket {
                id: "gemini-weekly".into(),
                window: "weekly".into(),
                remaining: rem,
                resets_at_ms: None,
            }],
        }],
        credits: None,
        plan: None,
    };
    let quota_slot = QuotaSlot::default();
    merge_quota_slot(
        &quota_slot,
        vec![
            make_quota("antigravity", "alice@gmail.com", 0.75),
            make_quota("antigravity_work", "bob@company.com", 0.50),
        ],
    );
    let live_slot = LiveSlot::default();
    merge_live_slot(
        &live_slot,
        t3::LiveReport {
            source: t3::LiveSource::T3Code,
            reported_at_ms: now,
            active: vec![],
            sessions: vec![],
            turns: vec![],
        },
    );

    let synced = synchronize(&local, &state, Some(&quota_slot), Some(&live_slot))
        .await
        .expect("supported rows and legacy default quota deliver");
    assert_eq!(synced["sent"], 1, "codex observation delivered");

    // Codex row was removed from outbox; t3_code row remains safely queued for server upgrade.
    let remaining_keys: Vec<String> = local
        .call(|conn| {
            let mut s = conn.prepare("SELECT event_key FROM usage_collector_outbox ORDER BY sequence")?;
            Ok(s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    assert_eq!(remaining_keys, vec!["t3_code:t3:turn-1".to_string()]);

    // Legacy default quota reading landed on the pre-T3 server, and default reading was cleared from slot.
    let stored = quota_reports(&server_store, Some(collector_id)).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].report.account_key, None);
    assert_eq!(stored[0].report.groups[0].buckets[0].remaining, 0.75);
    assert_eq!(quota_slot.lock().len(), 1, "secondary report stayed in slot while default was cleared");
    assert_eq!(quota_slot.lock()[0].account_key.as_deref(), Some("antigravity_work"));
}

#[tokio::test]
#[cfg(unix)]
async fn symlinked_usage_home_returns_unavailable_without_launching_agy() {
    let d = TestDir::new();
    let t3_dir = d.0.join("t3-userdata");
    let outside = d.0.join("outside-home");
    fs::create_dir_all(&t3_dir).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        t3_dir.join("settings.json"),
        json!({
            "providerInstances": {
                "antigravity_evil": {"driver": "antigravity", "displayName": "Evil", "enabled": true}
            }
        })
        .to_string(),
    )
    .unwrap();
    let h = imports::hash(b"antigravity_evil");
    let inst_dir = t3_dir.join("providers/antigravity").join(&h);
    fs::create_dir_all(&inst_dir).unwrap();
    std::os::unix::fs::symlink(&outside, inst_dir.join("usage-home")).unwrap();

    let marker = d.0.join("agy-launched");
    let mut agy = fake_agy(&d.0, &format!("touch \"{}\"\nexit 0", marker.display()));
    agy.t3_dir = Some(t3_dir);
    let mut sessions = SessionBook::default();
    let reports: Vec<QuotaReport> = read_all_quotas(&agy, &mut sessions).await.into_iter().map(|r| r.report).collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].state, QuotaState::Unavailable);
    assert!(!marker.exists(), "agy must never be launched against a symlinked usage-home");
}

#[tokio::test]
#[cfg(unix)]
async fn symlinked_acp_dir_returns_unavailable_without_launching_agy() {
    let d = TestDir::new();
    let t3_dir = d.0.join("t3-userdata");
    let outside = d.0.join("outside-acp");
    fs::create_dir_all(&t3_dir).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        t3_dir.join("settings.json"),
        json!({
            "providerInstances": {
                "antigravity_evil": {"driver": "antigravity", "displayName": "Evil", "enabled": true}
            }
        })
        .to_string(),
    )
    .unwrap();
    let h = imports::hash(b"antigravity_evil");
    let inst_dir = t3_dir.join("providers/antigravity").join(&h);
    fs::create_dir_all(&inst_dir).unwrap();
    std::os::unix::fs::symlink(&outside, inst_dir.join("antigravity-acp")).unwrap();

    let marker = d.0.join("agy-launched");
    let mut agy = fake_agy(&d.0, &format!("touch \"{}\"\nexit 0", marker.display()));
    agy.t3_dir = Some(t3_dir);
    let mut sessions = SessionBook::default();
    let reports: Vec<QuotaReport> = read_all_quotas(&agy, &mut sessions).await.into_iter().map(|r| r.report).collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].state, QuotaState::Unavailable);
    assert!(!marker.exists(), "agy must never be launched against a symlinked antigravity-acp");
}

#[test]
fn parse_acp_usage_extracts_groups_ids_windows_and_resets() {
    let latest = chrono::DateTime::parse_from_rfc3339("2028-01-01T00:00:00Z").unwrap().timestamp_millis();
    let text = "\
### Session
- Context: 0 / 1048576 tokens (0%)
- Total tokens: 0

### Quota
- **Gemini Models**
  - Weekly Limit Remaining: 81% (resets 2026-12-20 05:30 UTC)
  - Five Hour Limit Remaining: 92% (resets 2026-12-15 19:27 UTC)
  - Gemini Carbon Weekly Limit Remaining: 50% (resets 2026-12-21T00:00:00Z)
- **Claude and GPT models**
  - Weekly Limit Remaining: 100%
  - 5-hour Limit Used: 25% (resets 2026-12-15 21:00 +01:00)
- **Empty Group**
  - Disabled: not available
- **Custom Pool**
  - Burst Limit Remaining: 40%
  - Extra Limit Remaining: 60%
  - Extra Limit Remaining: 70%

### Notes
- **Ignored**
  - Weekly Limit Remaining: 10%
";
    let groups = parse_acp_usage_with_latest(text, latest);
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].name, "Gemini Models");
    assert_eq!(groups[0].buckets.len(), 3);
    assert_eq!(groups[0].buckets[0].id, "gemini-weekly");
    assert_eq!(groups[0].buckets[0].window, "weekly");
    assert!((groups[0].buckets[0].remaining - 0.81).abs() < 1e-9);
    assert_eq!(
        groups[0].buckets[0].resets_at_ms,
        Some(chrono::DateTime::parse_from_rfc3339("2026-12-20T05:30:00Z").unwrap().timestamp_millis())
    );
    assert_eq!(groups[0].buckets[1].id, "gemini-5h");
    assert_eq!(groups[0].buckets[1].window, "5h");
    assert!((groups[0].buckets[1].remaining - 0.92).abs() < 1e-9);
    assert_eq!(groups[0].buckets[2].id, "gemini-carbon-weekly");
    assert_eq!(
        groups[0].buckets[2].resets_at_ms,
        Some(chrono::DateTime::parse_from_rfc3339("2026-12-21T00:00:00Z").unwrap().timestamp_millis())
    );

    assert_eq!(groups[1].name, "Claude and GPT models");
    assert_eq!(groups[1].buckets[0].id, "3p-weekly");
    assert_eq!(groups[1].buckets[0].resets_at_ms, None);
    assert_eq!(groups[1].buckets[1].id, "3p-5h");
    assert!((groups[1].buckets[1].remaining - 0.75).abs() < 1e-9);
    assert_eq!(
        groups[1].buckets[1].resets_at_ms,
        Some(chrono::DateTime::parse_from_rfc3339("2026-12-15T20:00:00Z").unwrap().timestamp_millis())
    );

    assert_eq!(groups[2].name, "Custom Pool");
    assert_eq!(groups[2].buckets[1].id, "custom-pool-extra-limit-remaining");
    assert_eq!(groups[2].buckets[2].id, "custom-pool-extra-limit-remaining-2");

    // Epoch/out-of-range/ambiguous reset timestamps are dropped instead of guessed.
    let weird = "### Quota\n- **Gemini Models**\n  - 15h Limit Remaining: 10% (resets 1970-01-01 00:00 UTC)\n  - Daily Limit Remaining: 20% (resets 2026-12-16 00:00 CET)\n";
    let weird_groups = parse_acp_usage_with_latest(weird, latest);
    assert_eq!(weird_groups[0].buckets[0].window, "15h");
    assert_eq!(weird_groups[0].buckets[0].resets_at_ms, None);
    assert_eq!(weird_groups[0].buckets[1].window, "daily");
    assert_eq!(weird_groups[0].buckets[1].resets_at_ms, None);
}

#[tokio::test]
#[cfg(unix)]
async fn t3_dir_reads_quota_and_plan_via_agy_acp_and_reuses_probe_session() {
    let d = TestDir::new();
    let t3_dir = d.0.join("t3-userdata");
    fs::create_dir_all(&t3_dir).unwrap();
    fs::write(
        t3_dir.join("settings.json"),
        json!({
            "providerInstances": {
                "antigravity": {"driver": "antigravity", "displayName": "Google1", "enabled": true},
                "antigravity_2": {"driver": "antigravity", "displayName": "Google2", "enabled": true}
            }
        })
        .to_string(),
    )
    .unwrap();
    let p1 = t3_dir.join("providers/antigravity").join(imports::hash(b"antigravity"));
    let p2 = t3_dir.join("providers/antigravity").join(imports::hash(b"antigravity_2"));
    fs::create_dir_all(p1.join("antigravity-acp")).unwrap();
    fs::create_dir_all(p2.join("antigravity-acp")).unwrap();
    fs::write(p1.join("email"), "one@example.com").unwrap();
    // Second instance writes no auth email to log so it falls back to displayName.

    let script = r####"
[ "$1" = "acp" ] || { echo "unexpected $1" >&2; exit 9; }
shift
gdir=""; adir=""; lfile=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --gemini-dir) gdir="$2"; shift 2 ;;
    --app-data-dir) adir="$2"; shift 2 ;;
    --log-file) lfile="$2"; shift 2 ;;
    *) shift ;;
  esac
done
[ "$adir" = "antigravity-acp" ] || exit 8
[ "$AGY_ACP_FORCE_FILE_STORAGE" = "1" ] || exit 7
[ "$AGY_CLI_DISABLE_AUTO_UPDATE" = "true" ] || exit 6
[ "$GEMINI_HOME" = "$gdir" ] || exit 5
[ "$TZ" = "UTC" ] || exit 4
[ -n "$SSH_CONNECTION" ] || exit 3
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":{}},"_meta":{"antigravity":{"tier":true}}}}}'
      ;;
    *'"method":"session/resume"'*)
      echo "resume|$gdir" >> "DIR/events"
      if [ -f "DIR/fail-resume" ]; then
        printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"Failed to read session"}}'
      else
        sid=$(cat "$gdir/sid")
        [ -f "$gdir/email" ] && echo "I1215 19:00:00.000 1 server_oauth.go:340] OAuth: authenticated successfully as $(cat "$gdir/email")" >> "$lfile"
        printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"$sid\",\"_meta\":{\"antigravity\":{\"tier\":{\"id\":\"g1-ultra-tier\",\"name\":\"Google AI Ultra\"}}}}}"
        printf '%s\n' "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"$sid\",\"update\":{\"sessionUpdate\":\"available_commands_update\",\"availableCommands\":[{\"name\":\"compact\"},{\"name\":\"usage\"}]}}}"
      fi
      ;;
    *'"method":"session/new"'*)
      echo "new|$gdir" >> "DIR/events"
      n=$(cat "DIR/seq" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "DIR/seq"
      sid="11111111-1111-4111-8111-00000000000$n"
      echo "$sid" > "$gdir/sid"
      [ -f "$gdir/email" ] && echo "I1215 19:00:00.000 1 server_oauth.go:340] OAuth: authenticated successfully as $(cat "$gdir/email")" >> "$lfile"
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"sessionId\":\"$sid\",\"_meta\":{\"antigravity\":{\"tier\":{\"id\":\"g1-ultra-tier\",\"name\":\"Google AI Ultra\"}}}}}"
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"$sid\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"replay ignored\"}}}}"
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"$sid\",\"update\":{\"sessionUpdate\":\"available_commands_update\",\"availableCommands\":[{\"name\":\"usage\"}]}}}"
      ;;
    *'"method":"session/prompt"'*)
      echo "prompt|$gdir" >> "DIR/events"
      sid=$(cat "$gdir/sid")
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"$sid\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"### Session\\n- Total tokens: 0\\n\\n### Quota\\n- **Gemini Models**\\n  - Weekly Limit Remaining: 81% (resets 2027-01-10 05:30 UTC)\\n\"}}}}"
      printf '%s\n' "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"$sid\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"  - Five Hour Limit Remaining: 92%\\n- **Claude and GPT models**\\n  - Weekly Limit Remaining: 100%\\n\"}}}}"
      printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
      ;;
    *'"method":"session/close"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":5,"result":{}}'
      ;;
  esac
done
"####
    .replace("DIR", &d.0.display().to_string());

    let mut agy = fake_agy(&d.0, &script);
    agy.t3_dir = Some(t3_dir);
    let mut sessions = SessionBook::default();
    let mut book = PlanBook::default();
    let now = chrono::Utc::now().timestamp_millis();

    // Round 1: opens one session per account, gets quota + plan + email directly.
    let mut reads = read_all_quotas(&agy, &mut sessions).await;
    book.attach(&mut reads, now);
    book.refresh(&agy, &reads, now).await;
    assert_eq!(reads.len(), 2);
    assert!(reads[0].report.valid() && reads[1].report.valid());
    assert_eq!(reads[0].report.account_key.as_deref(), Some("antigravity"));
    assert_eq!(reads[0].report.account_label.as_deref(), Some("one@example.com"));
    assert_eq!(reads[0].report.plan, Some(ultra()));
    assert_eq!(reads[0].report.groups.len(), 2);
    assert_eq!(reads[0].report.groups[0].buckets[0].id, "gemini-weekly");
    assert_eq!(reads[0].report.groups[0].buckets[1].id, "gemini-5h");
    assert_eq!(reads[0].report.groups[1].buckets[0].id, "3p-weekly");
    assert_eq!(reads[1].report.account_key.as_deref(), Some("antigravity_2"));
    assert_eq!(reads[1].report.account_label.as_deref(), Some("Google2"));
    assert_eq!(reads[1].report.plan, Some(ultra()));
    assert_eq!(sessions.0.len(), 2);
    assert_eq!(fs::read_dir(&agy.log_dir).unwrap().count(), 0, "ephemeral log files are removed");

    // Persist and reload SessionBook through SQLite.
    let local = local_store(d.0.join("collector")).await.unwrap();
    save_sessions(&local, &sessions).await.unwrap();
    let mut reloaded = load_sessions(&local).await;
    assert_eq!(reloaded, sessions);

    // Round 2: resumes existing sessions without calling session/new again.
    let reads2 = read_all_quotas(&agy, &mut reloaded).await;
    assert!(reads2.iter().all(|r| r.report.state == QuotaState::Ok));
    let events = fs::read_to_string(d.0.join("events")).unwrap();
    assert_eq!(events.lines().filter(|l| l.starts_with("new|")).count(), 2, "{events}");
    assert_eq!(events.lines().filter(|l| l.starts_with("resume|")).count(), 2, "{events}");
    assert_eq!(events.lines().filter(|l| l.starts_with("prompt|")).count(), 4, "{events}");

    // Round 3: when resume fails with a missing session error, falls back to session/new.
    fs::write(d.0.join("fail-resume"), "").unwrap();
    let prev = reloaded.0.clone();
    let reads3 = read_all_quotas(&agy, &mut reloaded).await;
    assert!(reads3.iter().all(|r| r.report.state == QuotaState::Ok));
    assert_ne!(reloaded.0, prev);

    local.shutdown().await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn t3_dir_acp_reports_signed_out_and_never_prompts_without_usage_command() {
    let d = TestDir::new();
    let t3_dir = d.0.join("t3-userdata");
    fs::create_dir_all(&t3_dir).unwrap();
    fs::write(
        t3_dir.join("settings.json"),
        json!({
            "providerInstances": {
                "antigravity": {"driver": "antigravity", "displayName": "Google1", "enabled": true}
            }
        })
        .to_string(),
    )
    .unwrap();
    let profile = t3_dir.join("providers/antigravity").join(imports::hash(b"antigravity"));
    fs::create_dir_all(profile.join("antigravity-acp")).unwrap();

    // 1. Signed out in ACP (-32000 Authentication required) -> SignedOut.
    let signed_out_script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}' ;;
    *'"method":"session/new"'*) printf '%s\n' '{"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":"Authentication required"}}' ;;
  esac
done
"#;
    let mut agy = fake_agy(&d.0, signed_out_script);
    agy.t3_dir = Some(t3_dir.clone());
    let mut sessions = SessionBook::default();
    let reports: Vec<QuotaReport> = read_all_quotas(&agy, &mut sessions).await.into_iter().map(|r| r.report).collect();
    assert_eq!(reports[0].state, QuotaState::SignedOut);
    assert!(sessions.0.is_empty());

    // 2. ACP does not advertise /usage -> must NOT call session/prompt; falls back to usage-home.
    fs::create_dir_all(profile.join("usage-home/.gemini/antigravity-cli")).unwrap();
    let answer = agy_quota_answer().to_string();
    let no_usage_script = format!(
        r#"
if [ "$1" = "usage" ]; then
  if [ -f "{dir}/usage-signed-out" ]; then
    echo 'Error: Please sign in to view account usage.' >&2
    exit 1
  fi
  printf '%s\n' '{answer}'
  exit 0
fi
if [ -f "{dir}/bad-flag" ]; then
  echo 'flag provided but not defined: -log-file' >&2
  exit 2
fi
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}' ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{"sessionId":"22222222-2222-4222-8222-000000000001"}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"22222222-2222-4222-8222-000000000001","update":{{"sessionUpdate":"available_commands_update","availableCommands":[{{"name":"compact"}}]}}}}}}'
      ;;
    *'"method":"session/prompt"'*) touch "{dir}/prompted" ;;
    *'"method":"session/close"'*) printf '%s\n' '{{"jsonrpc":"2.0","id":5,"result":{{}}}}' ;;
  esac
done
"#,
        dir = d.0.display(),
        answer = answer,
    );
    let mut agy = fake_agy(&d.0, &no_usage_script);
    agy.t3_dir = Some(t3_dir.clone());
    let mut sessions = SessionBook::default();
    let reports: Vec<QuotaReport> = read_all_quotas(&agy, &mut sessions).await.into_iter().map(|r| r.report).collect();
    assert_eq!(reports[0].state, QuotaState::Ok, "falls back to legacy usage-home when ACP lacks /usage");
    assert!(!d.0.join("prompted").exists(), "must never send /usage as a model prompt when unadvertised");
    assert_eq!(sessions.0.get("antigravity").map(String::as_str), Some("22222222-2222-4222-8222-000000000001"));

    // When legacy usage-home is signed out AND ACP lacks /usage, report Unavailable (not false SignedOut).
    fs::write(d.0.join("usage-signed-out"), "").unwrap();
    let reports: Vec<QuotaReport> = read_all_quotas(&agy, &mut sessions).await.into_iter().map(|r| r.report).collect();
    assert_eq!(reports[0].state, QuotaState::Unavailable);

    // Unknown ACP flag also falls back cleanly to usage-home.
    fs::remove_file(d.0.join("usage-signed-out")).unwrap();
    fs::write(d.0.join("bad-flag"), "").unwrap();
    let reports: Vec<QuotaReport> = read_all_quotas(&agy, &mut sessions).await.into_iter().map(|r| r.report).collect();
    assert_eq!(reports[0].state, QuotaState::Ok);
}

#[tokio::test]
async fn t3_antigravity_scan_is_scoped_to_t3_dir_and_retags_existing_checkpoints() {
    let d = TestDir::new();
    let state_dir = d.0.join("collector");
    secure_dir(&state_dir).unwrap();
    let local = local_store(state_dir).await.unwrap();

    let t3_dir = d.0.join("t3-userdata");
    let h_work = imports::hash(b"antigravity_work");
    let ag_base = t3_dir.join("providers/antigravity");
    let in_t3 =
        ag_base.join(&h_work).join("antigravity-acp/brain/11111111-1111-1111-1111-111111111111/.system_generated/logs");
    fs::create_dir_all(&in_t3).unwrap();
    let unrelated =
        d.0.join("other-root/providers/antigravity")
            .join(&h_work)
            .join("antigravity-acp/brain/22222222-2222-2222-2222-222222222222/.system_generated/logs");
    fs::create_dir_all(&unrelated).unwrap();

    let now_rfc = chrono::Utc::now().to_rfc3339();
    let step_line = |step: u64| {
        json!({
            "step_index": step,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": now_rfc,
            "model": "gemini-4-neon-xhigh",
            "input_tokens": 120,
            "cache_read_tokens": 0,
            "output_tokens": 40
        })
        .to_string()
    };
    fs::write(in_t3.join("transcript.jsonl"), format!("{}\n", step_line(1))).unwrap();
    fs::write(unrelated.join("transcript.jsonl"), format!("{}\n", step_line(1))).unwrap();

    imports::configure(&local, "antigravity", &ag_base.to_string_lossy(), true).await.unwrap();
    imports::configure(&local, "antigravity", &d.0.join("other-root").to_string_lossy(), true).await.unwrap();

    // First scan WITHOUT t3_dir scope creates untagged checkpoints and untagged outbox rows.
    imports::scan_outbox(&local).await.unwrap();
    let before: Vec<(String, Option<String>)> = local
        .call(|conn| {
            let mut s = conn.prepare("SELECT event_key, payload FROM usage_collector_outbox ORDER BY event_key")?;
            let rows = s.query_map([], |r| {
                let k: String = r.get(0)?;
                let o: Observation = serde_json::from_str(&r.get::<_, String>(1)?).unwrap();
                Ok((k, o.account_id))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    assert_eq!(before.len(), 2);
    assert!(before.iter().all(|(_, acct)| acct.is_none()));

    // Second scan WITH t3_dir scope re-reads ONLY the file inside ag_base and tags it with watch:antigravity_work;
    // the file under other-root stays untagged even though its directory name matches the same hash.
    let mut hashes = std::collections::HashMap::new();
    hashes.insert(h_work, "antigravity_work".to_string());
    imports::scan_outbox_with_t3(&local, &ag_base, &hashes).await.unwrap();
    let after: Vec<(String, Option<String>)> = local
        .call(|conn| {
            let mut s = conn.prepare("SELECT event_key, payload FROM usage_collector_outbox ORDER BY event_key")?;
            let rows = s.query_map([], |r| {
                let k: String = r.get(0)?;
                let o: Observation = serde_json::from_str(&r.get::<_, String>(1)?).unwrap();
                Ok((k, o.account_id))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    let in_row = after.iter().find(|(k, _)| k.contains("11111111")).unwrap();
    let out_row = after.iter().find(|(k, _)| k.contains("22222222")).unwrap();
    assert_eq!(in_row.1.as_deref(), Some("watch:antigravity_work"), "re-scanned with watch tag");
    assert_eq!(out_row.1, None, "file outside selected t3_dir must never be tagged");
}
