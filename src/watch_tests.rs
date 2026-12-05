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
        account_key: None,
        account_label: None,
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
        plan: None,
    }
}

fn failed(read_at_ms: i64, state: QuotaState) -> QuotaReport {
    QuotaReport {
        source: QuotaSource::Antigravity,
        account_key: None,
        account_label: None,
        state,
        read_at_ms,
        groups: vec![],
        credits: None,
        plan: None,
    }
}

/// Sends a reading the way a collector does, through the ingest endpoint.
async fn send(app: &Arc<App>, credential: &str, report: QuotaReport) -> StatusCode {
    let mut headers = HeaderMap::new();
    headers.insert(axum::http::header::AUTHORIZATION, format!("Bearer {credential}").parse().unwrap());
    let batch = json!({"version":1,"observations":[],"pending":0,"quota":[report]});
    let body = Bytes::from(serde_json::to_vec(&batch).unwrap());
    crate::usage::api::ingest(State(app.clone()), headers, body).await.status()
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
    assert!(snapshot["watch"].get("can_read").is_none());
    assert!(snapshot["watch"].get("requested_at").is_none());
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
async fn the_plan_a_collector_reads_shows_on_the_watch_account() {
    let temp = Temp::new();
    let pre = app(&temp);
    let (collector, credential) = enroll(&pre, "The Dragon").await;
    drop(pre);
    let mut watched = signed_in("watch@example.com");
    watched["quota_collector"] = collector.clone().into();
    write(&temp, "watch.json", watched);
    let app = app(&temp);
    let watch = app.pool.get("file:watch.json").unwrap();
    let plan = |a: &Account| {
        let q = a.snapshot()["quota"].clone();
        (q["plan"].as_str().map(String::from), q["plan_name"].as_str().map(String::from))
    };
    let ultra = Some(collector::QuotaPlan { id: "g1-ultra-tier".into(), name: Some("Google AI Ultra".into()) });
    let shown = (Some("g1-ultra-tier".to_string()), Some("Google AI Ultra".to_string()));

    // Readings from a collector that reads no plan show none.
    let now = Utc::now().timestamp_millis();
    assert_eq!(send(&app, &credential, reading(now - 60_000, 0.5)).await, StatusCode::OK);
    assert_eq!(plan(&watch), (None, None));
    // Google's own name for it, as `agy acp` gave it; the dashboard shortens it to "Ultra".
    assert_eq!(
        send(&app, &credential, QuotaReport { plan: ultra.clone(), ..reading(now - 50_000, 0.5) }).await,
        StatusCode::OK
    );
    assert_eq!(plan(&watch), shown);
    // A failed read keeps it.
    assert_eq!(send(&app, &credential, failed(now - 45_000, QuotaState::SignedOut)).await, StatusCode::OK);
    assert_eq!(plan(&watch), shown);
    // Another plan replaces it, name and all.
    let pro = Some(collector::QuotaPlan { id: "g1-pro-tier".into(), name: None });
    assert_eq!(send(&app, &credential, QuotaReport { plan: pro, ..reading(now - 40_000, 0.5) }).await, StatusCode::OK);
    assert_eq!(plan(&watch), (Some("g1-pro-tier".into()), None));
    // Its name too: a reading of the same plan without one has none.
    let unnamed = Some(collector::QuotaPlan { id: "g1-ultra-tier".into(), name: None });
    assert_eq!(
        send(&app, &credential, QuotaReport { plan: unnamed, ..reading(now - 35_000, 0.5) }).await,
        StatusCode::OK
    );
    assert_eq!(plan(&watch), (Some("g1-ultra-tier".into()), None));
    // A good reading without one (another Google account, not read yet) has none.
    assert_eq!(send(&app, &credential, reading(now - 30_000, 0.5)).await, StatusCode::OK);
    assert_eq!(plan(&watch), (None, None));
    // A failed read for another Google account than the last good one's shows none either.
    let as_alice = |r: QuotaReport| QuotaReport { account_label: Some("alice@example.com".into()), ..r };
    let alice_ultra = QuotaReport { plan: ultra.clone(), ..as_alice(reading(now - 29_000, 0.5)) };
    assert_eq!(send(&app, &credential, alice_ultra).await, StatusCode::OK);
    assert_eq!(send(&app, &credential, as_alice(failed(now - 28_000, QuotaState::SignedOut))).await, StatusCode::OK);
    assert_eq!(plan(&watch), shown);
    let as_bob =
        QuotaReport { account_label: Some("bob@example.com".into()), ..failed(now - 27_000, QuotaState::SignedOut) };
    assert_eq!(send(&app, &credential, as_bob).await, StatusCode::OK);
    assert_eq!(plan(&watch), (None, None));

    // After a restart it is what the last good reading said, also with a failed read since.
    drop(watch);
    drop(app);
    let app = self::app(&temp);
    refresh(&app, None).await.unwrap();
    assert_eq!(plan(&app.pool.get("file:watch.json").unwrap()), (None, None));
    assert_eq!(
        send(&app, &credential, QuotaReport { plan: ultra, ..reading(now - 20_000, 0.5) }).await,
        StatusCode::OK
    );
    assert_eq!(send(&app, &credential, failed(now - 10_000, QuotaState::Unavailable)).await, StatusCode::OK);
    drop(app);
    let app = self::app(&temp);
    refresh(&app, None).await.unwrap();
    assert_eq!(plan(&app.pool.get("file:watch.json").unwrap()), shown);

    // Moved to a collector with no reading yet, it shows none of the old one's.
    let (other, _) = enroll(&app, "Laptop").await;
    let moved = link(
        State(app.clone()),
        Path("file:watch.json".into()),
        Json(LinkBody { collector_id: Some(other), account_key: None }),
    )
    .await;
    assert_eq!(moved.status(), StatusCode::OK);
    assert_eq!(plan(&app.pool.get("file:watch.json").unwrap()), (None, None));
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
        let body = LinkBody { collector_id: collector.map(String::from), account_key: None };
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
    let created = create(State(app.clone()), Path(collector.clone()), Bytes::new()).await;
    assert_eq!(created.status(), StatusCode::OK);
    let name = format!("antigravity-watch-{}.json", &collector[..8]);
    let saved = file(&temp, &name);
    assert_eq!(saved["type"], "antigravity");
    assert_eq!(saved["user_name"], "Antigravity (The Dragon)");
    assert_eq!(saved["quota_collector"], collector.as_str());
    let acct = app.pool.get(&format!("file:{name}")).unwrap();
    assert_eq!(acct.label, "Antigravity (The Dragon)");
    assert!((used(&acct, WEEKLY).unwrap() - 75.0).abs() < 0.01);
    assert_eq!(create(State(app.clone()), Path(collector.clone()), Bytes::new()).await.status(), StatusCode::CONFLICT);
    collector::revoke(app.usage.as_ref().unwrap(), collector.clone()).await.unwrap();
    let (fresh, _) = enroll(&app, "Other").await;
    collector::revoke(app.usage.as_ref().unwrap(), fresh.clone()).await.unwrap();
    assert_eq!(create(State(app.clone()), Path(fresh), Bytes::new()).await.status(), StatusCode::CONFLICT, "revoked");
}

#[tokio::test]
async fn t3_live_telemetry_updates_active_load_requests_watch_account_and_expires() {
    use crate::usage::t3::{LiveActiveRun, LiveProviderSessions, LiveReport, LiveSource, LiveTurn};
    use crate::usage::types::Tokens;
    let temp = Temp::new();
    let app = app(&temp);
    let (collector, credential) = enroll(&app, "The Dragon").await;
    assert_eq!(create(State(app.clone()), Path(collector.clone()), Bytes::new()).await.status(), StatusCode::OK);
    let watch_id = format!("file:antigravity-watch-{}.json", &collector[..8]);

    let now = Utc::now().timestamp_millis();
    let sid = "1".repeat(64);
    let turn_id = format!("turn:{}", "2".repeat(64));
    let report = LiveReport {
        source: LiveSource::T3Code,
        reported_at_ms: now,
        active: vec![LiveActiveRun {
            provider: "antigravity".into(),
            account_key: None,
            model: Some("gemini-4-neon".into()),
            session_id: sid.clone(),
            started_at_ms: now - 3_000,
        }],
        sessions: vec![LiveProviderSessions {
            provider: "antigravity".into(),
            account_key: None,
            sessions_5m: 2,
            ongoing_30m: 3,
        }],
        turns: vec![LiveTurn {
            turn_id: turn_id.clone(),
            provider: "antigravity".into(),
            account_key: None,
            model: "gemini-4-neon-xhigh".into(),
            session_id: sid,
            completed_at_ms: now - 1_000,
            latency_ms: 14_000,
            ttft_ms: Some(2_000),
            stream_ms: Some(10_000),
            status: 200,
            speed: Some("standard".into()),
            tokens: Tokens {
                input: Some(2500),
                cache_read: Some(100_000),
                cache_write: Some(0),
                output: Some(1200),
                reasoning: Some(700),
                ..Tokens::default()
            },
            completeness: "complete".into(),
        }],
    };
    let send_live = |r: &LiveReport| {
        let mut headers = HeaderMap::new();
        headers.insert(axum::http::header::AUTHORIZATION, format!("Bearer {credential}").parse().unwrap());
        let batch = json!({"version":1,"observations":[],"pending":0,"live":r});
        let body = Bytes::from(serde_json::to_vec(&batch).unwrap());
        crate::usage::api::ingest(State(app.clone()), headers, body)
    };
    assert_eq!(send_live(&report).await.status(), StatusCode::OK);

    // Overview active count and account activity reflect the live run.
    assert_eq!(crate::mgmt::active_in_flight(&app), 1);
    assert_eq!(app.collector_live.account_activity(&collector, "antigravity", None), (1, 2, 3));

    // Recent request log, 60m series, and watch-only account counters record the completed turn.
    {
        let recent = app.stats.recent.lock();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].client, "t3_code");
        assert_eq!(recent[0].provider, "antigravity");
        assert_eq!(recent[0].account_id, watch_id);
        assert_eq!(recent[0].input_tokens, 2500);
        assert_eq!(recent[0].output_tokens, 1200);
        assert_eq!(recent[0].cache_tokens, 100_000);
        assert_eq!(recent[0].ttft_ms, Some(2_000));
        assert_eq!(recent[0].stream_ms, Some(10_000));
        assert_eq!(recent[0].routing_reason, Some("observed_via_collector"));
    }
    let acct = app.pool.get(&watch_id).unwrap();
    assert_eq!(acct.state.lock().counters.requests, 1);
    assert!(acct.state.lock().last_used.is_some());
    assert!(app.stats.account_series(&watch_id).iter().any(|b| b.requests == 1 && b.timed_output == 1200));

    // Re-sending the same turn_id must not duplicate RequestLog or double-increment counters.
    assert_eq!(send_live(&report).await.status(), StatusCode::OK);
    assert_eq!(app.stats.recent.lock().len(), 1);
    assert_eq!(acct.state.lock().counters.requests, 1);

    // Stale live state expires automatically after LIVE_TTL.
    app.collector_live.expire_for_test(&collector);
    assert_eq!(crate::mgmt::active_in_flight(&app), 0);
    assert_eq!(app.collector_live.account_activity(&collector, "antigravity", None), (0, 0, 0));

    // Fresh report brings it back, and revoking clears it immediately.
    assert_eq!(send_live(&report).await.status(), StatusCode::OK);
    assert_eq!(crate::mgmt::active_in_flight(&app), 1);
    app.collector_live.clear_collector(&collector);
    assert_eq!(crate::mgmt::active_in_flight(&app), 0);
}

#[tokio::test]
async fn multi_account_t3_antigravity_auto_creates_syncs_emails_routes_live_and_attributes_usage() {
    use crate::usage::t3::{LiveActiveRun, LiveProviderSessions, LiveReport, LiveSource, LiveTurn};
    use crate::usage::types::{Observation, Tokens};
    let temp = Temp::new();
    let app = app(&temp);
    let (collector, credential) = enroll(&app, "The Dragon").await;
    // Start with one existing watch account (legacy placeholder name).
    assert_eq!(create(State(app.clone()), Path(collector.clone()), Bytes::new()).await.status(), StatusCode::OK);
    let first_id = format!("file:antigravity-watch-{}.json", &collector[..8]);
    assert_eq!(app.pool.get(&first_id).unwrap().label, "Antigravity (The Dragon)");

    let now = Utc::now().timestamp_millis();
    let mut r1 = reading(now, 0.80);
    r1.account_key = Some("antigravity".into());
    r1.account_label = Some("alice@gmail.com".into());
    let mut r2 = reading(now, 0.30);
    r2.account_key = Some("antigravity_work".into());
    r2.account_label = Some("bob@company.com".into());

    let post_batch = |batch: Value| {
        let mut headers = HeaderMap::new();
        headers.insert(axum::http::header::AUTHORIZATION, format!("Bearer {credential}").parse().unwrap());
        let body = Bytes::from(serde_json::to_vec(&batch).unwrap());
        crate::usage::api::ingest(State(app.clone()), headers, body)
    };
    assert_eq!(
        post_batch(json!({"version":1,"observations":[],"pending":0,"quota":[r1.clone(), r2.clone()]})).await.status(),
        StatusCode::OK
    );

    // 1. Default watch account was automatically renamed to its Google email; 2nd account was auto-created.
    let a1 = app.pool.get(&first_id).unwrap();
    assert_eq!(a1.label, "alice@gmail.com");
    assert!((used(&a1, WEEKLY).unwrap() - 20.0).abs() < 0.01);

    let second_file = watch_file_name(&collector, "antigravity_work");
    let second_id = format!("file:{second_file}");
    let a2 = app.pool.get(&second_id).expect("second Antigravity account auto-created");
    assert_eq!(a2.label, "bob@company.com");
    assert_eq!(a2.watch_account.as_deref(), Some("antigravity_work"));
    assert!((used(&a2, WEEKLY).unwrap() - 70.0).abs() < 0.01);

    // 2. Live runs and completed turns route independently to each Antigravity account.
    let live = LiveReport {
        source: LiveSource::T3Code,
        reported_at_ms: now,
        active: vec![
            LiveActiveRun {
                provider: "antigravity".into(),
                account_key: Some("antigravity".into()),
                model: Some("gemini-4-neon".into()),
                session_id: "a".repeat(64),
                started_at_ms: now - 4_000,
            },
            LiveActiveRun {
                provider: "antigravity".into(),
                account_key: Some("antigravity_work".into()),
                model: Some("gemini-4-carbon".into()),
                session_id: "b".repeat(64),
                started_at_ms: now - 2_000,
            },
        ],
        sessions: vec![
            LiveProviderSessions {
                provider: "antigravity".into(),
                account_key: Some("antigravity".into()),
                sessions_5m: 1,
                ongoing_30m: 2,
            },
            LiveProviderSessions {
                provider: "antigravity".into(),
                account_key: Some("antigravity_work".into()),
                sessions_5m: 3,
                ongoing_30m: 4,
            },
        ],
        turns: vec![LiveTurn {
            turn_id: format!("turn:{}", "c".repeat(64)),
            provider: "antigravity".into(),
            account_key: Some("antigravity_work".into()),
            model: "gemini-4-carbon-high".into(),
            session_id: "b".repeat(64),
            completed_at_ms: now - 500,
            latency_ms: 5_000,
            ttft_ms: Some(800),
            stream_ms: Some(3_000),
            status: 200,
            speed: Some("standard".into()),
            tokens: Tokens {
                input: Some(100),
                cache_read: Some(0),
                cache_write: Some(0),
                output: Some(200),
                ..Tokens::default()
            },
            completeness: "complete".into(),
        }],
    };
    assert_eq!(
        post_batch(json!({"version":1,"observations":[],"pending":0,"live":live})).await.status(),
        StatusCode::OK
    );
    assert_eq!(app.collector_live.account_activity(&collector, "antigravity", None), (1, 1, 2));
    assert_eq!(app.collector_live.account_activity(&collector, "antigravity", Some("antigravity_work")), (1, 3, 4));
    assert_eq!(a1.state.lock().counters.requests, 0);
    assert_eq!(a2.state.lock().counters.requests, 1);
    assert_eq!(app.stats.recent.lock()[0].account_id, second_id);
    assert_eq!(app.stats.recent.lock()[0].account, "bob@company.com");

    // 3. Collector observations tagged with watch:<key> resolve ONLY to this collector's watch accounts.
    let mut o1 = Observation::new("antigravity", "step:1".into(), "antigravity", now - 2_000);
    o1.account_id = Some("watch:antigravity".into());
    o1.tokens.input = Some(10);
    o1.tokens.output = Some(5);
    let mut o2 = Observation::new("antigravity", "step:2".into(), "antigravity", now - 1_500);
    o2.account_id = Some("watch:antigravity_work".into());
    o2.tokens.input = Some(20);
    o2.tokens.output = Some(10);
    let mut spoof = Observation::new("antigravity", "step:3".into(), "antigravity", now - 1_000);
    spoof.account_id = Some("file:claude-other.json".into());
    spoof.tokens.input = Some(30);
    spoof.tokens.output = Some(15);
    assert_eq!(
        post_batch(json!({"version":1,"observations":[o1, o2, spoof],"pending":3})).await.status(),
        StatusCode::OK
    );
    let stored_accounts: Vec<(String, Option<String>)> = app
        .usage
        .as_ref()
        .unwrap()
        .call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT source_event_id, account_id FROM usage_observations WHERE source='antigravity' ORDER BY source_event_id",
            )?;
            Ok(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    assert_eq!(
        stored_accounts,
        vec![("step:1".into(), Some(first_id)), ("step:2".into(), Some(second_id.clone())), ("step:3".into(), None),]
    );

    // 4. Removing the 2nd account is NOT resurrected on later ticks, but manual create works.
    std::fs::remove_file(temp.0.join("auth").join(&second_file)).unwrap();
    app.reload_accounts();
    assert!(app.pool.get(&second_id).is_none());
    r2.read_at_ms = now + 5_000;
    assert_eq!(
        post_batch(json!({"version":1,"observations":[],"pending":0,"quota":[r2]})).await.status(),
        StatusCode::OK
    );
    assert!(app.pool.get(&second_id).is_none(), "deleted watch account stays removed");
    let recreated = create(
        State(app.clone()),
        Path(collector.clone()),
        Bytes::from(json!({"account_key": "antigravity_work"}).to_string()),
    )
    .await;
    assert_eq!(recreated.status(), StatusCode::OK);
    assert_eq!(app.pool.get(&second_id).unwrap().label, "bob@company.com");
}

#[tokio::test]
async fn first_batch_observations_attribute_to_auto_created_watch_account_and_failed_first_read_recovers() {
    use crate::usage::types::Observation;
    let temp = Temp::new();
    let app = app(&temp);
    let (collector, credential) = enroll(&app, "The Dragon").await;
    assert_eq!(create(State(app.clone()), Path(collector.clone()), Bytes::new()).await.status(), StatusCode::OK);

    let post_batch = |batch: Value| {
        let mut headers = HeaderMap::new();
        headers.insert(axum::http::header::AUTHORIZATION, format!("Bearer {credential}").parse().unwrap());
        let body = Bytes::from(serde_json::to_vec(&batch).unwrap());
        crate::usage::api::ingest(State(app.clone()), headers, body)
    };

    let now = Utc::now().timestamp_millis();
    // 1. First read for antigravity_work fails as SignedOut: no watch account created yet.
    let mut bad = failed(now - 5_000, QuotaState::SignedOut);
    bad.account_key = Some("antigravity_work".into());
    assert_eq!(
        post_batch(json!({"version":1,"observations":[],"pending":0,"quota":[bad]})).await.status(),
        StatusCode::OK
    );
    let work_id = format!("file:{}", watch_file_name(&collector, "antigravity_work"));
    assert!(app.pool.get(&work_id).is_none(), "signed_out does not auto-create");

    // 2. First Ok read arrives IN THE SAME BATCH as usage observations tagged watch:antigravity_work.
    let mut ok_report = reading(now, 0.65);
    ok_report.account_key = Some("antigravity_work".into());
    ok_report.account_label = Some("work@company.com".into());
    let mut obs = Observation::new("t3_code", "t3:first-batch-turn".into(), "antigravity", now - 1_000);
    obs.actual_model = Some("gemini-4-neon".into());
    obs.account_id = Some("watch:antigravity_work".into());
    obs.tokens.input = Some(500);
    obs.tokens.output = Some(100);
    obs.completeness = "complete".into();
    assert_eq!(
        post_batch(json!({"version":1,"observations":[obs],"pending":1,"quota":[ok_report]})).await.status(),
        StatusCode::OK
    );
    // Watch account was auto-created after SignedOut -> Ok transition AND first-batch observation is attributed!
    assert_eq!(app.pool.get(&work_id).expect("auto-created on first Ok").label, "work@company.com");
    let stored_acct: Option<String> = app
        .usage
        .as_ref()
        .unwrap()
        .call(|conn| {
            Ok(conn.query_row(
                "SELECT account_id FROM usage_observations WHERE source_event_id='t3:first-batch-turn'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(stored_acct.as_deref(), Some(work_id.as_str()));

    // 3. Transient disk-write failure (obstacle dir at target filename) retries cleanly once cleared.
    let retry_file = watch_file_name(&collector, "antigravity_retry");
    let obstacle = temp.0.join("auth").join(&retry_file);
    std::fs::create_dir_all(&obstacle).unwrap();
    let mut retry_rep = reading(now + 1_000, 0.9);
    retry_rep.account_key = Some("antigravity_retry".into());
    retry_rep.account_label = Some("retry@company.com".into());
    assert_eq!(
        post_batch(json!({"version":1,"observations":[],"pending":0,"quota":[retry_rep.clone()]})).await.status(),
        StatusCode::OK
    );
    let retry_id = format!("file:{retry_file}");
    assert!(app.pool.get(&retry_id).is_none());
    std::fs::remove_dir(&obstacle).unwrap();
    retry_rep.read_at_ms = now + 2_000;
    assert_eq!(
        post_batch(json!({"version":1,"observations":[],"pending":0,"quota":[retry_rep]})).await.status(),
        StatusCode::OK
    );
    assert_eq!(app.pool.get(&retry_id).expect("retried after write error").label, "retry@company.com");
}

#[tokio::test]
async fn link_validates_instance_enforces_one_to_one_and_preserves_custom_name_and_quota_state() {
    let temp = Temp::new();
    write(&temp, "ag1.json", signed_in("one@example.com"));
    write(&temp, "ag2.json", signed_in("two@example.com"));
    write(&temp, "custom.json", json!({"type":"antigravity","user_name":"My Custom Name","access_token":"tok"}));
    let app = app(&temp);
    let (collector, credential) = enroll(&app, "The Dragon").await;

    let now = Utc::now().timestamp_millis();
    // Collector only reports non-default instance `antigravity_work`.
    let mut r_work = reading(now, 0.40);
    r_work.account_key = Some("antigravity_work".into());
    r_work.account_label = Some("bob@company.com".into());
    assert_eq!(send(&app, &credential, r_work.clone()).await, StatusCode::OK);

    // 1. Linking with omitted account_key (defaults to "antigravity") MUST fail 400 and keep sign-in tokens!
    let bad_link = link(
        State(app.clone()),
        Path("file:ag1.json".into()),
        Json(LinkBody { collector_id: Some(collector.clone()), account_key: None }),
    )
    .await;
    assert_eq!(bad_link.status(), StatusCode::BAD_REQUEST);
    assert_eq!(file(&temp, "ag1.json")["access_token"], "secret-access", "sign-in untouched on rejected link");

    // 2. Linking to the actual reported instance succeeds; a second account linking to the same instance gets 409.
    let ok_link = link(
        State(app.clone()),
        Path("file:custom.json".into()),
        Json(LinkBody { collector_id: Some(collector.clone()), account_key: Some("antigravity_work".into()) }),
    )
    .await;
    assert_eq!(ok_link.status(), StatusCode::OK);
    let dup_link = link(
        State(app.clone()),
        Path("file:ag2.json".into()),
        Json(LinkBody { collector_id: Some(collector.clone()), account_key: Some("antigravity_work".into()) }),
    )
    .await;
    assert_eq!(dup_link.status(), StatusCode::CONFLICT, "duplicate watch link rejected");

    // 3. Explicit custom user_name stays visible even after quota_label syncs, and email changes never reset quota.
    let custom = app.pool.get("file:custom.json").unwrap();
    assert_eq!(custom.label, "My Custom Name");
    assert!((used(&custom, WEEKLY).unwrap() - 60.0).abs() < 0.01);
    let epoch_before = custom.state.lock().identity_epoch;
    let mut r_renamed = r_work.clone();
    r_renamed.read_at_ms = now + 5_000;
    r_renamed.account_label = Some("bob-new@company.com".into());
    assert_eq!(send(&app, &credential, r_renamed).await, StatusCode::OK);
    let custom_after = app.pool.get("file:custom.json").unwrap();
    assert_eq!(custom_after.label, "My Custom Name", "explicit custom display name preserved");
    assert_eq!(custom_after.state.lock().identity_epoch, epoch_before, "reported label change keeps watch identity");
    assert!((used(&custom_after, WEEKLY).unwrap() - 60.0).abs() < 0.01);
}

#[tokio::test]
async fn watch_account_route_accepts_legacy_empty_json_body_and_keyed_body() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let temp = Temp::new();
    let app = app(&temp);
    let (collector, _) = enroll(&app, "The Dragon").await;
    let router = crate::mgmt::router(app.clone()).with_state(app.clone());

    let local_peer = axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345)));

    // Legacy UI sends empty body with Content-Type: application/json.
    let legacy = router
        .clone()
        .oneshot(
            Request::post(format!("/usage/collectors/{collector}/watch-account"))
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .extension(local_peer)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(legacy.status(), StatusCode::OK);

    // Keyed JSON body creates a second instance cleanly.
    let keyed = router
        .clone()
        .oneshot(
            Request::post(format!("/usage/collectors/{collector}/watch-account"))
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .extension(local_peer)
                .body(Body::from(r#"{"account_key":"antigravity_work"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(keyed.status(), StatusCode::OK);

    // Malformed JSON is rejected with 400.
    let bad = router
        .oneshot(
            Request::post(format!("/usage/collectors/{collector}/watch-account"))
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .extension(local_peer)
                .body(Body::from("{bad"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn stale_live_snapshot_does_not_overwrite_newer_counts() {
    use crate::usage::t3::{LiveActiveRun, LiveProviderSessions, LiveReport, LiveSource};
    let live = CollectorLive::default();
    let now = Utc::now().timestamp_millis();
    let newer = LiveReport {
        source: LiveSource::T3Code,
        reported_at_ms: now,
        active: vec![LiveActiveRun {
            provider: "antigravity".into(),
            account_key: None,
            model: Some("gemini-4-neon".into()),
            session_id: "a".repeat(64),
            started_at_ms: now - 1_000,
        }],
        sessions: vec![LiveProviderSessions {
            provider: "antigravity".into(),
            account_key: None,
            sessions_5m: 3,
            ongoing_30m: 5,
        }],
        turns: vec![],
    };
    let older = LiveReport {
        source: LiveSource::T3Code,
        reported_at_ms: now - 10_000,
        active: vec![],
        sessions: vec![],
        turns: vec![],
    };
    assert!(live.apply("c1", &newer).0);
    assert_eq!(live.account_activity("c1", "antigravity", None), (1, 3, 5));
    assert!(!live.apply("c1", &older).0, "stale live snapshot must not alter counts");
    assert_eq!(live.account_activity("c1", "antigravity", None), (1, 3, 5));
}
