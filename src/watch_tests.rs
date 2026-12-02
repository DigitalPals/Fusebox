use super::*;
use crate::usage::collector::{QuotaBucket, QuotaGroup, QuotaReport, QuotaSource};
use axum::body::Bytes;
use axum::http::HeaderMap;
use std::path::PathBuf;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("fusebox-watch-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const MODEL: &str = "gemini-4-neon-high";

fn app(temp: &Temp) -> Arc<App> {
    let mut cfg =
        crate::config::Config { auth_dir: temp.0.join("auth").to_string_lossy().into(), ..Default::default() };
    cfg.usage.database = Some(temp.0.join("usage.db").to_string_lossy().into());
    App::new(cfg, temp.0.join("config.yaml"))
}

fn write(temp: &Temp, name: &str, value: Value) {
    std::fs::create_dir_all(temp.0.join("auth")).unwrap();
    std::fs::write(temp.0.join("auth").join(name), value.to_string()).unwrap();
}

fn file(temp: &Temp, name: &str) -> serde_json::Map<String, Value> {
    serde_json::from_str(&std::fs::read_to_string(temp.0.join("auth").join(name)).unwrap()).unwrap()
}

fn signed_in(email: &str) -> Value {
    json!({"type":"antigravity","email":email,"access_token":"secret-access","refresh_token":"secret-refresh",
        "expired":"2099-01-01T00:00:00Z","project_id":"p-1"})
}

async fn enroll(app: &App, label: &str) -> (String, String) {
    let store = app.usage.clone().unwrap();
    let enrolled = collector::enroll(&store, label.into()).await.unwrap();
    (enrolled["collector"]["id"].as_str().unwrap().into(), enrolled["credential"].as_str().unwrap().into())
}

fn reading(read_at_ms: i64, gemini_left: f64) -> QuotaReport {
    let resets = Utc::now().timestamp_millis() + 2 * 86_400_000;
    QuotaReport {
        source: QuotaSource::Antigravity,
        state: QuotaState::Ok,
        read_at_ms,
        groups: vec![
            QuotaGroup {
                name: "Gemini Models".into(),
                buckets: vec![
                    QuotaBucket {
                        id: "gemini-weekly".into(),
                        window: "weekly".into(),
                        remaining: gemini_left,
                        resets_at_ms: Some(resets),
                    },
                    QuotaBucket { id: "gemini-5h".into(), window: "5h".into(), remaining: 1.0, resets_at_ms: None },
                ],
            },
            QuotaGroup {
                name: "Claude and GPT models".into(),
                buckets: vec![QuotaBucket {
                    id: "3p-weekly".into(),
                    window: "weekly".into(),
                    remaining: 1.0,
                    resets_at_ms: None,
                }],
            },
        ],
        credits: Some(12.0),
    }
}

fn failed(read_at_ms: i64, state: QuotaState) -> QuotaReport {
    QuotaReport { source: QuotaSource::Antigravity, state, read_at_ms, groups: vec![], credits: None }
}

/// Sends a reading the way a collector does, through the ingest endpoint.
async fn send(app: &Arc<App>, credential: &str, report: QuotaReport) -> StatusCode {
    let mut headers = HeaderMap::new();
    headers.insert(axum::http::header::AUTHORIZATION, format!("Bearer {credential}").parse().unwrap());
    let batch = json!({"version":1,"observations":[],"pending":0,"quota":[report]});
    let body = Bytes::from(serde_json::to_vec(&batch).unwrap());
    crate::usage::api::ingest(State(app.clone()), headers, body).await.status()
}

/// Sends a batch the way a collector that reads on request does (`reads`), or one that
/// doesn't, and returns the server's answer.
async fn contact(app: &Arc<App>, credential: &str, reads: bool, report: Option<QuotaReport>) -> Value {
    let mut headers = HeaderMap::new();
    headers.insert(axum::http::header::AUTHORIZATION, format!("Bearer {credential}").parse().unwrap());
    if reads {
        headers.insert(collector::READS_HEADER, "on-request".parse().unwrap());
    }
    let batch = json!({"version":1,"observations":[],"pending":0,"quota":report.into_iter().collect::<Vec<_>>()});
    let body = Bytes::from(serde_json::to_vec(&batch).unwrap());
    let response = crate::usage::api::ingest(State(app.clone()), headers, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap()
}

async fn ask_read(app: &Arc<App>, id: &str) -> (StatusCode, Value) {
    let response = read(State(app.clone()), Path(id.into())).await;
    let status = response.status();
    (status, serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap())
}

fn used(acct: &Account, id: &str) -> Option<f64> {
    acct.state.lock().quota.limits.iter().find(|l| l.id == id).and_then(|l| l.used_percent)
}

const WEEKLY: &str = "antigravity:Gemini Models:gemini-weekly";

#[tokio::test]
async fn a_watch_only_file_loads_without_its_sign_in_and_never_routes() {
    let temp = Temp::new();
    let collector = uuid::Uuid::new_v4().to_string();
    let mut watched = signed_in("watch@example.com");
    watched["quota_collector"] = collector.clone().into();
    write(&temp, "watch.json", watched);
    let app = app(&temp);
    let acct = app.pool.all()[0].clone();
    assert_eq!(acct.watch.as_deref(), Some(collector.as_str()));
    match &*acct.cred.read() {
        crate::accounts::Credential::OAuth(o) => {
            assert!(o.access_token.is_empty() && o.refresh_token.is_empty() && o.expires_at.is_none());
            assert!(!o.raw.contains_key("access_token") && !o.raw.contains_key("refresh_token"));
            assert_eq!(o.email.as_deref(), Some("watch@example.com"));
        }
        _ => panic!("a sign-in file"),
    }
    assert!(acct.state.lock().disabled, "out of rotation");
    assert!(!app.pool.another_can_serve(MODEL, "", None), "a watch-only account serves nothing");
    let snapshot = acct.snapshot();
    assert_eq!(snapshot["disabled"], false, "shown like any account, not as switched off");
    assert_eq!(snapshot["watch"]["collector_id"], collector);
    assert!(snapshot["watch"]["state"].is_null(), "no reading yet");
    assert!(!snapshot.to_string().contains("secret-"));
    let refused = crate::oauth::ensure_fresh(&app, &acct, chrono::Duration::minutes(5), true).await.unwrap_err();
    assert_eq!(refused.to_string(), NO_SIGN_IN);
    crate::quota::poll(&app, &acct).await.unwrap();
    crate::quota::poll_plan(&app, &acct).await.unwrap();
    assert_eq!(file(&temp, "watch.json")["access_token"], "secret-access", "loading never rewrites the file");

    // A field that isn't a collector ID, or one on another provider, keeps the account off.
    write(&temp, "watch.json", json!({"type":"antigravity","email":"w@example.com","quota_collector":"nope"}));
    write(&temp, "claude.json", json!({"type":"claude","access_token":"t","quota_collector":collector}));
    app.reload_accounts();
    for acct in app.pool.all() {
        assert!(acct.watch.is_none());
        assert!(acct.state.lock().disabled, "{} stays off", acct.label);
        assert!(acct.snapshot()["last_error"].as_str().unwrap().contains("quota_collector"));
    }
}

#[tokio::test]
async fn a_collector_reading_shows_on_the_account_watching_it_and_survives_a_restart() {
    let temp = Temp::new();
    let pre = app(&temp);
    let (collector, credential) = enroll(&pre, "The Dragon").await;
    let (other, _) = enroll(&pre, "Laptop").await;
    drop(pre);
    let mut watched = signed_in("watch@example.com");
    watched["quota_collector"] = collector.clone().into();
    write(&temp, "watch.json", watched);
    write(&temp, "other.json", json!({"type":"antigravity","email":"o@example.com","quota_collector":other}));
    let app = app(&temp);
    let watch = app.pool.get("file:watch.json").unwrap();
    let unrelated = app.pool.get("file:other.json").unwrap();

    let now = Utc::now().timestamp_millis();
    assert_eq!(send(&app, &credential, reading(now - 60_000, 0.685)).await, StatusCode::OK);
    assert!((used(&watch, WEEKLY).unwrap() - 31.5).abs() < 0.01);
    assert_eq!(used(&watch, "antigravity:Gemini Models:gemini-5h"), Some(0.0));
    assert_eq!(used(&watch, "antigravity:Claude and GPT models:3p-weekly"), Some(0.0));
    let credits = watch.state.lock().quota.limits.iter().find(|l| l.id == "antigravity:credits").cloned().unwrap();
    assert_eq!(credits.remaining, Some(12.0));
    assert!(unrelated.state.lock().quota.limits.is_empty(), "another collector's account");
    let view = watch.snapshot()["watch"].clone();
    assert_eq!(view["collector_label"], "The Dragon");
    assert_eq!(view["state"], "ok");
    assert!(!app.pool.another_can_serve(MODEL, "", None), "numbers never put it in rotation");

    // A delayed, older reading changes nothing.
    assert_eq!(send(&app, &credential, reading(now - 120_000, 0.1)).await, StatusCode::OK);
    assert!((used(&watch, WEEKLY).unwrap() - 31.5).abs() < 0.01);

    // A newer failed read keeps the numbers and says why they are old.
    assert_eq!(send(&app, &credential, failed(now, QuotaState::SignedOut)).await, StatusCode::OK);
    assert!((used(&watch, WEEKLY).unwrap() - 31.5).abs() < 0.01);
    let view = watch.snapshot()["watch"].clone();
    assert_eq!(view["state"], "signed_out");
    assert_ne!(view["read_at"], view["numbers_read_at"]);

    // After a restart the last good numbers come back with the latest state.
    drop((watch, unrelated));
    drop(app);
    let app = self::app(&temp);
    refresh(&app, None).await.unwrap();
    let watch = app.pool.get("file:watch.json").unwrap();
    assert!((used(&watch, WEEKLY).unwrap() - 31.5).abs() < 0.01);
    assert_eq!(watch.snapshot()["watch"]["state"], "signed_out");

    // A revoked collector's readings are no longer taken.
    collector::revoke(app.usage.as_ref().unwrap(), collector.clone()).await.unwrap();
    assert_eq!(send(&app, &credential, reading(now + 1000, 0.2)).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn linking_removes_the_sign_in_and_blocks_everything_that_would_use_it() {
    let temp = Temp::new();
    write(
        &temp,
        "ag.json",
        json!({"type":"antigravity","email":"me@example.com","access_token":"secret-access",
        "refresh_token":"secret-refresh","expired":"2099-01-01T00:00:00Z","disabled":true,"priority":3}),
    );
    write(&temp, "claude.json", json!({"type":"claude","access_token":"t","expired":"2099-01-01T00:00:00Z"}));
    let app = app(&temp);
    let (collector, credential) = enroll(&app, "The Dragon").await;
    assert_eq!(send(&app, &credential, reading(Utc::now().timestamp_millis(), 0.5)).await, StatusCode::OK);
    let link_to = |id: &str, collector: Option<&str>| {
        let app = app.clone();
        let id = id.to_string();
        let body = LinkBody { collector_id: collector.map(String::from) };
        async move { link(State(app), Path(id), Json(body)).await }
    };

    assert_eq!(link_to("file:claude.json", Some(&collector)).await.status(), StatusCode::BAD_REQUEST);
    let unknown = uuid::Uuid::new_v4().to_string();
    assert_eq!(link_to("file:ag.json", Some(&unknown)).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(link_to("file:ag.json", Some("not-an-id")).await.status(), StatusCode::BAD_REQUEST);

    assert_eq!(link_to("file:ag.json", Some(&collector)).await.status(), StatusCode::OK);
    let saved = file(&temp, "ag.json");
    for gone in ["access_token", "refresh_token", "expired", "disabled"] {
        assert!(!saved.contains_key(gone), "{gone} removed");
    }
    assert_eq!(saved["quota_collector"], collector.as_str());
    assert_eq!(saved["priority"], 3, "other settings stay");
    let acct = app.pool.get("file:ag.json").unwrap();
    assert!(matches!(&*acct.cred.read(), crate::accounts::Credential::OAuth(o) if o.access_token.is_empty()));
    assert!((used(&acct, WEEKLY).unwrap() - 50.0).abs() < 0.01, "the stored reading shows at once");
    assert_eq!(acct.snapshot()["disabled"], false);

    use crate::mgmt::tests_support as api;
    let conflict = |r: Response| r.status() == StatusCode::CONFLICT;
    assert!(conflict(api::toggle(app.clone(), "file:ag.json", false).await), "it can't be switched on");
    assert!(conflict(api::refresh(app.clone(), "file:ag.json").await));
    assert!(conflict(api::refresh_quota(app.clone(), "file:ag.json").await));
    assert!(conflict(api::test(app.clone(), "file:ag.json").await));
    let listed = api::accounts(app.clone()).await;
    let listed = listed.as_array().unwrap().iter().find(|a| a["id"] == "file:ag.json").unwrap();
    assert!(listed["quota_attribution"].is_null(), "no requests, so no Used by split");
    assert_eq!(listed["window_starter_supported"], false);
    assert!(acct.state.lock().disabled, "still out of rotation");

    // Ending it leaves the account off, with no sign-in, until someone signs in again.
    assert_eq!(link_to("file:ag.json", None).await.status(), StatusCode::OK);
    let saved = file(&temp, "ag.json");
    assert!(!saved.contains_key("quota_collector"));
    assert_eq!(saved["disabled"], true);
    let acct = app.pool.get("file:ag.json").unwrap();
    assert!(acct.watch.is_none());
    assert_eq!(acct.snapshot()["disabled"], true);
    assert!(acct.snapshot()["watch"].is_null());
}

#[tokio::test]
async fn a_collector_gets_a_new_watch_only_account_once() {
    let temp = Temp::new();
    let app = app(&temp);
    let (collector, credential) = enroll(&app, "The Dragon").await;
    assert_eq!(send(&app, &credential, reading(Utc::now().timestamp_millis(), 0.25)).await, StatusCode::OK);
    let created = create(State(app.clone()), Path(collector.clone())).await;
    assert_eq!(created.status(), StatusCode::OK);
    let name = format!("antigravity-watch-{}.json", &collector[..8]);
    let saved = file(&temp, &name);
    assert_eq!(saved["type"], "antigravity");
    assert_eq!(saved["user_name"], "Antigravity (The Dragon)");
    assert_eq!(saved["quota_collector"], collector.as_str());
    let acct = app.pool.get(&format!("file:{name}")).unwrap();
    assert_eq!(acct.label, "Antigravity (The Dragon)");
    assert!((used(&acct, WEEKLY).unwrap() - 75.0).abs() < 0.01);
    assert_eq!(create(State(app.clone()), Path(collector.clone())).await.status(), StatusCode::CONFLICT);
    collector::revoke(app.usage.as_ref().unwrap(), collector.clone()).await.unwrap();
    let (fresh, _) = enroll(&app, "Other").await;
    collector::revoke(app.usage.as_ref().unwrap(), fresh.clone()).await.unwrap();
    assert_eq!(create(State(app.clone()), Path(fresh)).await.status(), StatusCode::CONFLICT, "revoked");
}

#[tokio::test]
async fn refresh_asks_the_collector_for_one_read_and_its_reading_answers_it() {
    let temp = Temp::new();
    let pre = app(&temp);
    let (collector, credential) = enroll(&pre, "The Dragon").await;
    drop(pre);
    write(&temp, "watch.json", json!({"type":"antigravity","user_name":"Antigravity","quota_collector":collector}));
    let app = app(&temp);
    let id = "file:watch.json";

    // A collector that doesn't read on request (or hasn't been heard from) can't be asked.
    let (status, body) = ask_read(&app, id).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().starts_with("The Dragon can't read the quota now"), "{body}");
    assert!(contact(&app, &credential, false, None).await.get("read_quota").is_none());
    assert_eq!(ask_read(&app, id).await.0, StatusCode::CONFLICT);
    assert_eq!(app.pool.get(id).unwrap().snapshot()["watch"]["can_read"], false);

    // Once it says it reads on request, Refresh leaves one request for it.
    assert!(contact(&app, &credential, true, None).await.get("read_quota").is_none(), "nothing asked yet");
    let (status, body) = ask_read(&app, id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["watch"]["can_read"], true);
    let asked_at = body["watch"]["requested_at"].as_str().expect("asked").to_string();
    let token = contact(&app, &credential, true, None).await["read_quota"].as_i64().expect("handed out");
    assert_eq!(
        ask_read(&app, id).await.1["watch"]["requested_at"],
        asked_at.as_str(),
        "pressing again asks nothing new"
    );
    assert_eq!(contact(&app, &credential, true, None).await["read_quota"], token, "the same request until answered");

    // Its reading answers it and shows at once.
    let reply = contact(&app, &credential, true, Some(reading(Utc::now().timestamp_millis(), 0.5))).await;
    assert!(reply.get("read_quota").is_none(), "{reply}");
    let acct = app.pool.get(id).unwrap();
    assert!(acct.snapshot()["watch"]["requested_at"].is_null());
    assert!((used(&acct, WEEKLY).unwrap() - 50.0).abs() < 0.01);

    // A reading that just arrived is as fresh as a new one: no request within the minute.
    let (status, body) = ask_read(&app, id).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["watch"]["requested_at"].is_null());
    assert!(contact(&app, &credential, true, None).await.get("read_quota").is_none());

    // A request that is never answered lapses.
    READERS.lock().get_mut(&collector).unwrap().requested_ms = Some(Utc::now().timestamp_millis() - REQUEST_LAPSES_MS);
    assert!(contact(&app, &credential, true, None).await.get("read_quota").is_none());

    // Accounts that don't watch a collector have nothing to ask.
    write(&temp, "plain.json", json!({"type":"antigravity","email":"p@example.com","disabled":true}));
    app.reload_accounts();
    assert_eq!(ask_read(&app, "file:plain.json").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(ask_read(&app, "file:none.json").await.0, StatusCode::NOT_FOUND);
    // Nor has a revoked collector.
    collector::revoke(app.usage.as_ref().unwrap(), collector.clone()).await.unwrap();
    assert_eq!(ask_read(&app, id).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn linking_or_creating_asks_for_a_first_read() {
    let temp = Temp::new();
    let app = app(&temp);
    let (collector, credential) = enroll(&app, "The Dragon").await;
    contact(&app, &credential, true, None).await;
    let created = create(State(app.clone()), Path(collector.clone())).await;
    assert_eq!(created.status(), StatusCode::OK);
    assert!(contact(&app, &credential, true, None).await["read_quota"].is_i64(), "a new account asks for its numbers");

    let (other, other_credential) = enroll(&app, "Laptop").await;
    contact(&app, &other_credential, true, None).await;
    write(&temp, "linked.json", signed_in("l@example.com"));
    app.reload_accounts();
    let linked =
        link(State(app.clone()), Path("file:linked.json".into()), Json(LinkBody { collector_id: Some(other) })).await;
    assert_eq!(linked.status(), StatusCode::OK);
    assert!(contact(&app, &other_credential, true, None).await["read_quota"].is_i64());
}

#[tokio::test]
async fn revoking_collector_immediately_marks_watching_accounts_revoked_and_clears_reader() {
    let temp = Temp::new();
    let app = app(&temp);
    let (collector, credential) = enroll(&app, "Laptop").await;
    contact(&app, &credential, true, None).await;
    let created = create(State(app.clone()), Path(collector.clone())).await;
    assert_eq!(created.status(), StatusCode::OK);
    let acct = app.pool.all().into_iter().find(|a| a.watch.as_deref() == Some(collector.as_str())).unwrap();
    // No reading has arrived yet, and collector is currently online as a reader.
    let before = acct.snapshot();
    assert_eq!(before["watch"]["can_read"], true);
    assert_eq!(before["watch"]["revoked"], false);
    let mut rx = app.live.subscribe();

    revoke(&app, &collector);
    let after = acct.snapshot();
    assert_eq!(after["watch"]["revoked"], true);
    assert_eq!(after["watch"]["can_read"], false);
    assert!(after["watch"]["requested_at"].is_null());
    let msg = rx.try_recv().expect("revoking a collector broadcasts an accounts update");
    assert!(msg.contains("\"accounts\""), "{msg}");

    // Persist revocation in the collector table and clear in-memory state to simulate a restart.
    collector::revoke(app.usage.as_ref().unwrap(), collector.clone()).await.unwrap();
    REVOKED.lock().remove(&collector);
    assert_eq!(acct.snapshot()["watch"]["revoked"], false, "sanity check: cleared in-memory cache");
    refresh(&app, None).await.unwrap();
    let restarted = acct.snapshot();
    assert_eq!(restarted["watch"]["revoked"], true, "revoked state must survive restart without readings");
    assert_eq!(restarted["watch"]["can_read"], false);
}
