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
// A server from before quota readings: its batch refuses the unknown `quota` field.
async fn older_endpoint(State(store): State<Store>, headers: HeaderMap, body: Bytes) -> Response {
    let batch: Value = serde_json::from_slice(&body).unwrap();
    if batch.get("quota").is_some() {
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
    assert!(synchronize(&stores[0], &offline, None).await.is_err());
    assert_eq!(local_status(&stores[0], &states[0]).await.unwrap()["collector"]["outbox"]["pending"], 1);
    let reopened = local_store(a.0.clone()).await.unwrap();
    synchronize(&reopened, &states[0], None).await.unwrap();
    synchronize(&stores[1], &states[1], None).await.unwrap();
    for state in &states {
        synchronize(&reopened, state, None).await.unwrap();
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
    let task = tokio::spawn(async move { synchronize(&cloned_store, &state, None).await });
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
            quota: QuotaArgs { antigravity_quota: false, agy: "agy".into(), agy_home: None },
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

/// What `agy -p /quota --output-format json` printed on 1 December 2026 (agy 1.5.14), less
/// the group and bucket descriptions, with reset times moved to the coming days.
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
        state: QuotaState::Ok,
        read_at_ms,
        groups: quota_groups(&agy_quota_answer()["command"]["data"]),
        credits: Some(0.0),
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
    *slot.lock() = Some(good_reading(chrono::Utc::now().timestamp_millis()));
    synchronize(&local, &state, Some(&slot)).await.expect("the usage still syncs");
    let status = local_status(&local, &state).await.unwrap();
    assert_eq!(status["collector"]["state"], "ready", "{status}");
    assert!(quota_reports(&store, None).await.unwrap().is_empty());
    assert!(slot.lock().is_some(), "kept for a server that takes it");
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
    crate::quota::reported(&mut st, &report.summary(), report.credits);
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
        ingest_reporting(&store, headers(token), Bytes::from(serde_json::to_vec(&raw).unwrap()), |_, _| None)
    };
    let now = chrono::Utc::now().timestamp_millis();
    let (response, from) = send(vec![good_reading(now - 10_000)]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await["acknowledged_quota"], 1);
    assert_eq!(from.as_deref(), Some(id.as_str()));
    // Two readings, or a bad one, are refused whole.
    let (response, from) = send(vec![good_reading(now), good_reading(now)]).await;
    assert_eq!((response.status(), from), (StatusCode::BAD_REQUEST, None));
    let mut wild = good_reading(now);
    wild.groups[0].buckets[0].remaining = 2.0;
    assert_eq!(send(vec![wild]).await.0.status(), StatusCode::BAD_REQUEST);
    // No reading, no account update.
    let (response, from) = send(vec![]).await;
    assert_eq!((response.status(), from), (StatusCode::OK, None));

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
    Agy { program, home: Some(dir.join("home")), work, log: dir.join("agy.log"), timeout: Duration::from_secs(3) }
}

/// A server that asks for a read as `crate::watch` does: a request stands until a batch
/// brings a reading, and only a collector that says it reads on request is asked.
#[derive(Clone)]
struct Asking {
    store: Store,
    asked: Arc<parking_lot::Mutex<Option<i64>>>,
    told: Arc<std::sync::atomic::AtomicBool>,
}
async fn asking_endpoint(State(s): State<Asking>, headers: HeaderMap, body: Bytes) -> Response {
    let reads = headers.get(READS_HEADER).is_some_and(|v| v.as_bytes() == b"on-request");
    s.told.store(reads, std::sync::atomic::Ordering::SeqCst);
    let asked = s.asked.clone();
    ingest_reporting(&s.store, headers, body, move |_, brought_reading| {
        let mut asked = asked.lock();
        if brought_reading {
            *asked = None;
        }
        if reads { *asked } else { None }
    })
    .await
    .0
}

#[tokio::test]
#[cfg(unix)]
async fn the_collector_reads_only_when_the_server_asks_and_once_per_request() {
    let d = TestDir::new();
    let answer = agy_quota_answer().to_string();
    let calls = d.0.join("calls");
    let script = format!(
        "echo \"$2\" >> \"{}\"\ncase \"$2\" in /quota) printf '%s\\n' '{answer}';; /credits) echo '{{\"status\":\"SUCCESS\",\"command\":{{\"data\":{{\"remaining_credits\":3}}}}}}';; esac",
        calls.display()
    );
    let store = d.store();
    let enrolled = enroll(&store, "fake".into()).await.unwrap();
    let asking = Asking { store: store.clone(), asked: Default::default(), told: Default::default() };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/usage-ingest", listener.local_addr().unwrap());
    let app = Router::new().route("/api/usage-ingest", post(asking_endpoint)).with_state(asking.clone());
    let _server = AbortOnDrop(tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }));
    let local = local_store(d.0.join("collector")).await.unwrap();
    let state = LocalState {
        version: 1,
        id: Uuid::new_v4().to_string(),
        destination: url,
        credential: enrolled["credential"].as_str().unwrap().into(),
    };
    let told = || asking.told.load(std::sync::atomic::Ordering::SeqCst);
    let read_lines = || fs::read_to_string(&calls).unwrap_or_default().lines().count();

    // Nobody asked: agy never runs, though the server hears that it could.
    run_loop(&local, &state, true, Some(fake_agy(&d.0, &script))).await.unwrap();
    assert_eq!(read_lines(), 0, "no read without a request");
    assert!(told());
    assert!(quota_reports(&store, None).await.unwrap().is_empty());

    // Asked once: one read (quota and credits), delivered, and the request ends.
    *asking.asked.lock() = Some(7);
    run_loop(&local, &state, true, Some(fake_agy(&d.0, &script))).await.unwrap();
    assert_eq!(fs::read_to_string(&calls).unwrap(), "/quota\n/credits\n");
    let stored = quota_reports(&store, None).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].report.state, QuotaState::Ok);
    assert_eq!(stored[0].report.credits, Some(3.0));
    assert_eq!(*asking.asked.lock(), None, "the reading answered the request");
    run_loop(&local, &state, true, Some(fake_agy(&d.0, &script))).await.unwrap();
    assert_eq!(read_lines(), 2, "nothing more once answered");

    // A collector started without --antigravity-quota never says it reads, so it is never asked.
    *asking.asked.lock() = Some(8);
    run_loop(&local, &state, true, None).await.unwrap();
    assert!(!told());
    assert_eq!(read_lines(), 2);
    local.shutdown().await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn reads_run_one_at_a_time_and_a_minute_apart() {
    let d = TestDir::new();
    let local = local_store(d.0.join("collector")).await.unwrap();
    let mut reads = Reads::new(fake_agy(&d.0, "sleep 5"));
    assert!(reads.start(&local, 1));
    let first = reads.last_start.unwrap();
    assert!(!reads.start(&local, 1), "a request is read once");
    assert!(!reads.start(&local, 2), "one read at a time");
    reads.running = None;
    assert!(reads.start(&local, 2));
    assert_eq!(reads.last_start.unwrap(), first + READ_GAP, "the next read waits for the gap");
    reads.running = None;
    local.shutdown().await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn the_collector_reads_quota_with_agy_and_sends_it_once() {
    let d = TestDir::new();
    let answer = agy_quota_answer().to_string();
    let credits = json!({"status":"SUCCESS","command":{"name":"credits","data":{"remaining_credits":42}}}).to_string();
    // Records its arguments and HOME, then answers the command it was given.
    let agy = fake_agy(
        &d.0,
        &format!(
            "echo \"$@|$HOME|$AGY_CLI_DISABLE_AUTO_UPDATE|$(pwd)\" >> \"{}\"\ncase \"$2\" in /quota) printf '%s\\n' '{answer}';; /credits) printf '%s\\n' '{credits}';; esac",
            d.0.join("calls").display()
        ),
    );
    let report = read_quota(&agy).await;
    assert_eq!(report.state, QuotaState::Ok);
    assert_eq!(report.groups.len(), 2);
    assert_eq!(report.credits, Some(42.0));
    assert!(report.valid());
    let calls = fs::read_to_string(d.0.join("calls")).unwrap();
    let lines: Vec<_> = calls.lines().collect();
    assert_eq!(lines.len(), 2);
    let log = d.0.join("agy.log");
    let expected = format!(
        "-p /quota --output-format json --log-file {}|{}|true|{}",
        log.display(),
        d.0.join("home").display(),
        d.0.join("work").display()
    );
    assert_eq!(lines[0], expected);
    assert!(lines[1].starts_with("-p /credits "));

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
    *slot.lock() = Some(report.clone());
    synchronize(&local, &state, Some(&slot)).await.unwrap();
    assert!(slot.lock().is_none(), "delivered");
    let stored = quota_reports(&store, None).await.unwrap();
    assert_eq!(stored[0].report, report);
    synchronize(&local, &state, Some(&slot)).await.unwrap();
    record_quota(&local, &report).await.unwrap();
    let shown = local_status(&local, &state).await.unwrap();
    assert_eq!(shown["collector"]["outbox"]["metadata"]["quota_state"], "ok");
    local.shutdown().await.unwrap();
    server_task.abort();
}

#[tokio::test]
#[cfg(unix)]
async fn agy_without_a_sign_in_or_answer_is_reported_not_retried_forever() {
    let d = TestDir::new();
    // Without a sign-in the CLI prints a link and waits for one.
    let waiting = fake_agy(&d.0, "echo 'Authentication required. Please visit the URL to log in:' >&2\nsleep 30");
    let started = std::time::Instant::now();
    let report = read_quota(&waiting).await;
    assert_eq!(report.state, QuotaState::SignedOut);
    assert!(started.elapsed() < Duration::from_secs(10), "ended at the timeout");
    assert!(report.valid() && report.groups.is_empty());
    // Or gives up on its own.
    let gave_up = fake_agy(&d.0, r#"echo '{"status":"ERROR","error":"authentication failed or timed out"}'; exit 1"#);
    assert_eq!(read_quota(&gave_up).await.state, QuotaState::SignedOut);
    // Anything else is unavailable: a crash, no groups, or no program at all.
    let crashed = fake_agy(&d.0, "echo boom >&2; exit 3");
    assert_eq!(read_quota(&crashed).await.state, QuotaState::Unavailable);
    let empty = fake_agy(&d.0, r#"echo '{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}'"#);
    assert_eq!(read_quota(&empty).await.state, QuotaState::Unavailable);
    let mut missing = fake_agy(&d.0, "true");
    missing.program = d.0.join("not-there");
    assert_eq!(read_quota(&missing).await.state, QuotaState::Unavailable);
}

#[test]
fn quota_options_are_checked() {
    let d = TestDir::new();
    let args = |agy: &str| QuotaArgs { antigravity_quota: true, agy: agy.into(), agy_home: None };
    assert!(Agy::new(&d.0, args("")).is_err());
    let agy = Agy::new(&d.0, args("agy")).unwrap();
    assert_eq!(agy.work, d.0.join("agy"));
    assert!(agy.work.is_dir());
    assert_eq!(agy.timeout, AGY_TIMEOUT);
}
