use std::net::SocketAddr;

use axum::body::Bytes;
use axum::http::HeaderMap;
use chrono::Duration as Span;
use ring::agreement;
use tokio::sync::mpsc;

use super::*;
use crate::config::Config;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("push-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn account(id: &str) -> AccountView {
    AccountView {
        id: id.into(),
        provider: "claude".into(),
        provider_name: "Claude".into(),
        group_name: "Claude".into(),
        label: format!("{id}@example.com"),
        ..Default::default()
    }
}

fn signed_out(id: &str) -> AccountView {
    AccountView { last_error: Some("token refresh failed: invalid_grant".into()), ..account(id) }
}

fn used_up(id: &str) -> AccountView {
    let mut a = account(id);
    a.pauses.insert("*".into(), (Utc::now() + Span::hours(2), "quota"));
    a
}

fn run(push: &Push, accounts: &[AccountView], settings: &Notifications) -> Vec<String> {
    let current = faults::faults(accounts, Utc::now());
    push.track(&current, accounts, settings).into_iter().map(|f| f.title).collect()
}

#[test]
fn a_fault_is_sent_once_after_two_checks_and_survives_a_restart() {
    let temp = Temp::new();
    let push = Push::load(&temp.0);
    let on = Notifications::default();
    let broken = [signed_out("a"), account("b")];
    assert!(run(&push, &broken, &on).is_empty(), "one sighting is not enough");
    assert_eq!(run(&push, &broken, &on), ["Claude sign-in expired"]);
    assert!(run(&push, &broken, &on).is_empty(), "already sent");

    let push = Push::load(&temp.0);
    assert!(run(&push, &broken, &on).is_empty());
    assert!(run(&push, &broken, &on).is_empty(), "a restart doesn't send it again");

    let fixed = [account("a"), account("b")];
    assert!(run(&push, &fixed, &on).is_empty());
    assert!(run(&push, &fixed, &on).is_empty());
    assert!(push.stored.lock().notified.is_empty(), "cleared after two checks without it");
    assert!(run(&push, &broken, &on).is_empty());
    assert_eq!(run(&push, &broken, &on), ["Claude sign-in expired"], "it can trip again");
}

#[test]
fn a_dismissed_fault_stays_hidden_until_it_clears_or_becomes_an_error() {
    let temp = Temp::new();
    let push = Push::load(&temp.0);
    let t0 = Instant::now();
    let warn = |key: &str| Fault { key: key.into(), level: "warn", ..Default::default() };
    let err = |key: &str| Fault { key: key.into(), level: "err", ..Default::default() };
    let keys = |list: Vec<Fault>| list.into_iter().map(|f| f.key).collect::<Vec<_>>();
    let split = |push: &Push, faults: Vec<Fault>, secs: u64| {
        let (shown, dismissed) = push.split(faults, t0 + Duration::from_secs(secs));
        (keys(shown), keys(dismissed))
    };

    push.dismiss(&warn("rate:a"));
    push.dismiss(&warn("quota:b"));
    assert_eq!(
        split(&push, vec![warn("rate:a"), warn("quota:b"), err("signin:c")], 0),
        (vec!["signin:c".to_string()], vec!["rate:a".to_string(), "quota:b".to_string()])
    );
    // Dismissals are kept across a restart.
    let push = Push::load(&temp.0);
    // A warning that turns into an error shows again.
    assert_eq!(split(&push, vec![err("rate:a"), warn("quota:b")], 1).0, ["rate:a"]);
    assert_eq!(split(&push, vec![warn("rate:a"), warn("quota:b")], 2).0, ["rate:a"], "not dismissed any more");
    // Gone briefly (flapping), it stays dismissed; gone a minute, it has cleared and shows when it trips again.
    assert!(split(&push, vec![], 10).0.is_empty());
    assert_eq!(split(&push, vec![warn("quota:b")], 30).1, ["quota:b"]);
    assert!(split(&push, vec![], 40).0.is_empty());
    assert!(split(&push, vec![], 99).0.is_empty());
    assert!(push.has_dismissed(), "gone for 59 seconds");
    assert!(split(&push, vec![], 100).0.is_empty());
    assert_eq!(split(&push, vec![warn("quota:b")], 101).0, ["quota:b"]);
    assert!(!push.has_dismissed());

    push.dismiss(&warn("quota:b"));
    assert!(push.restore(Some("quota:b")));
    assert!(!push.restore(None), "nothing left to restore");
}

#[test]
fn settings_choose_what_is_sent() {
    let temp = Temp::new();
    let push = Push::load(&temp.0);
    let off = Notifications { sign_in_expired: false, ..Default::default() };
    let broken = [signed_out("a"), account("b")];
    run(&push, &broken, &off);
    assert!(run(&push, &broken, &off).is_empty());
    // Turning it on later doesn't send a fault from before.
    assert!(run(&push, &broken, &Notifications::default()).is_empty());
}

#[test]
fn a_provider_running_out_stands_in_for_its_accounts_and_says_when_it_is_back() {
    let temp = Temp::new();
    let push = Push::load(&temp.0);
    let all = Notifications { account_used_up: true, ..Default::default() };
    let out = [used_up("a"), used_up("b")];
    run(&push, &out, &all);
    assert_eq!(run(&push, &out, &all), ["Every Claude account is used up"]);

    let one_back = [used_up("a"), account("b")];
    assert!(run(&push, &one_back, &all).is_empty());
    assert_eq!(run(&push, &one_back, &all), ["Claude is back"]);

    // One account running out is its own notification when others still work.
    let temp = Temp::new();
    let push = Push::load(&temp.0);
    run(&push, &one_back, &all);
    assert_eq!(run(&push, &one_back, &all), ["a@example.com: usage limit used up"]);
}

#[test]
fn faults_present_when_notifications_are_turned_on_are_not_sent() {
    let temp = Temp::new();
    let push = Push::load(&temp.0);
    let broken = [signed_out("a"), account("b")];
    push.seed(&faults::faults(&broken, Utc::now()));
    run(&push, &broken, &Notifications::default());
    assert!(run(&push, &broken, &Notifications::default()).is_empty());
}

struct Received {
    headers: HeaderMap,
    body: Bytes,
}

#[tokio::test]
async fn devices_subscribe_and_receive_encrypted_notifications() {
    let temp = Temp::new();
    let cfg = Config { auth_dir: temp.0.to_string_lossy().into(), management_key: "k".into(), ..Default::default() };
    let app = App::new(cfg, temp.0.join("config.yaml"));

    // A push service that records what it gets: the first push is accepted, the next one
    // finds the subscription gone.
    let (tx, mut rx) = mpsc::unbounded_channel::<Received>();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let service = Router::new().route(
        "/push/{token}",
        post(move |headers: HeaderMap, body: Bytes| {
            let tx = tx.clone();
            let calls = calls.clone();
            async move {
                let _ = tx.send(Received { headers, body });
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    StatusCode::CREATED
                } else {
                    StatusCode::GONE
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service_url = format!("http://{}", listener.local_addr().unwrap());
    let service = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = crate::mgmt::router(app.clone()).with_state(app.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap()
    });
    let client = reqwest::Client::new();

    let status: Value =
        client.get(format!("{origin}/push")).bearer_auth("k").send().await.unwrap().json().await.unwrap();
    let public_key = status["public_key"].as_str().unwrap().to_string();
    assert_eq!(crypto::decode(&public_key).unwrap().len(), 65);
    assert_eq!(status["subscriptions"], json!([]));
    assert!(client.get(format!("{origin}/push")).send().await.unwrap().status().is_client_error(), "needs the key");

    // The browser's side of the subscription.
    let rng = ring::rand::SystemRandom::new();
    let ua = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
    let p256dh = URL_SAFE_NO_PAD.encode(ua.compute_public_key().unwrap().as_ref());
    let auth = [9u8; 16];
    let subscription = |endpoint: &str, p256dh: &str| {
        json!({
            "endpoint": endpoint,
            "keys": { "p256dh": p256dh, "auth": URL_SAFE_NO_PAD.encode(auth) },
            "origin": "https://box.example.ts.net/#/config",
            "label": "Test phone",
        })
    };
    for bad in [subscription("ftp://push.example/x", &p256dh), subscription(&format!("{service_url}/push/a"), "AAAA")] {
        let resp =
            client.post(format!("{origin}/push/subscriptions")).bearer_auth("k").json(&bad).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    }
    let endpoint = format!("{service_url}/push/device-token");
    let created: Value = client
        .post(format!("{origin}/push/subscriptions"))
        .bearer_auth("k")
        .json(&subscription(&endpoint, &p256dh))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    let again: Value = client
        .post(format!("{origin}/push/subscriptions"))
        .bearer_auth("k")
        .json(&subscription(&endpoint, &p256dh))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["id"], id.as_str(), "the same endpoint is the same device");
    let status: Value =
        client.get(format!("{origin}/push")).bearer_auth("k").send().await.unwrap().json().await.unwrap();
    assert_eq!(status["subscriptions"][0]["label"], "Test phone");
    assert_eq!(status["subscriptions"][0]["origin"], "https://box.example.ts.net");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(temp.0.join(STATE_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let sent =
        client.post(format!("{origin}/push/test")).bearer_auth("k").json(&json!({ "id": id })).send().await.unwrap();
    assert_eq!(sent.status(), reqwest::StatusCode::OK);
    let got = rx.recv().await.unwrap();
    assert_eq!(got.headers["ttl"], "43200");
    assert_eq!(got.headers["content-encoding"], "aes128gcm");
    let authorization = got.headers["authorization"].to_str().unwrap();
    assert!(authorization.starts_with("vapid t="));
    assert!(authorization.ends_with(&format!(", k={public_key}")));
    let message: Value = serde_json::from_slice(&crypto::decrypt(ua, &auth, &got.body).unwrap()).unwrap();
    assert_eq!(message["web_push"], 8030);
    assert_eq!(message["notification"]["title"], "Notifications are on");
    assert_eq!(message["notification"]["navigate"], "https://box.example.ts.net/#/settings/notifications");
    assert_eq!(message["notification"]["app_badge"], "0");

    // The push service forgot the device: it is removed.
    let gone =
        client.post(format!("{origin}/push/test")).bearer_auth("k").json(&json!({ "id": id })).send().await.unwrap();
    assert_eq!(gone.status(), reqwest::StatusCode::GONE);
    assert!(app.push.subscriptions().is_empty());
    let missing = client.delete(format!("{origin}/push/subscriptions/{id}")).bearer_auth("k").send().await.unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    server.abort();
    service.abort();
}

#[test]
fn a_large_usage_database_or_a_full_disk_is_a_fault() {
    use crate::usage::store::{DatabaseStats, TrimBlocked};
    let stats = |bytes: u64, free: u64| DatabaseStats {
        bytes,
        live_bytes: bytes,
        growth_bytes_per_day: 14_000_000,
        disk_free_bytes: Some(free),
        ..Default::default()
    };
    assert!(faults::storage(None, 2048).is_none());
    assert!(faults::storage(Some(&stats(1 << 30, 100 << 30)), 2048).is_none());
    let large = faults::storage(Some(&stats(3 << 30, 100 << 30)), 2048).unwrap();
    assert_eq!((large.kind, large.level, large.path.as_str()), ("storage", "warn", "#/usage"));
    assert!(large.detail.unwrap().contains("14 MB a day"));
    // With retention known, it says where the database levels off instead.
    let settled = DatabaseStats { retention_days: 90, settles_near_bytes: 3_100_000_000, ..stats(3 << 30, 100 << 30) };
    let detail = faults::storage(Some(&settled), 2048).unwrap().detail.unwrap();
    assert!(detail.contains("90 days of records level off near 3100 MB"), "{detail}");
    assert!(detail.contains("kept as totals"), "{detail}");
    assert!(detail.contains("usage.max-database-mb"), "{detail}");
    assert!(faults::storage(Some(&stats(3 << 30, 100 << 30)), 0).is_none(), "0 turns the size warning off");
    let full = faults::storage(Some(&stats(1 << 20, 500 << 20)), 0).unwrap();
    assert_eq!(full.level, "err");
    assert_eq!(faults::badge(std::slice::from_ref(&full)), 1);
    assert_eq!(full.json()["badge"], true);

    // When a size cap is enabled, warn_database_mb is ignored and alerts follow trimmer state.
    let capped = DatabaseStats {
        max_bytes: 4_096_000_000,
        retention_days: 90,
        min_retention_days: 14,
        ..stats(3_900_000_000, 100 << 30)
    };
    assert!(faults::storage(Some(&capped), 2048).is_none(), "under cap stays quiet even above warn_mb");
    let trimming = DatabaseStats { bytes: 4_500_000_000, live_bytes: 4_400_000_000, trimming: true, ..capped.clone() };
    assert!(faults::storage(Some(&trimming), 2048).is_none(), "quiet while actively trimming");
    let floor = DatabaseStats {
        bytes: 4_500_000_000,
        live_bytes: 4_420_000_000,
        trim_blocked: Some(TrimBlocked::AtRetentionFloor),
        ..capped.clone()
    };
    let floor_fault = faults::storage(Some(&floor), 2048).unwrap();
    assert_eq!(floor_fault.title, "Usage database is large");
    assert!(floor_fault.detail.as_deref().unwrap().contains("4420 MB live (4500 MB on disk)"));
    assert!(floor_fault.detail.as_deref().unwrap().contains("14 days of records exceeds the 4096 MB cap"));
    assert!(floor_fault.detail.as_deref().unwrap().contains("Lower usage.min-retention-days"));
    // When retention_days == min_retention_days, suggest lowering usage.retention-days instead.
    let floor_eq = DatabaseStats { retention_days: 1, min_retention_days: 1, ..floor };
    let eq_detail = faults::storage(Some(&floor_eq), 2048).unwrap().detail.unwrap();
    assert!(eq_detail.contains("last 1 day of records"), "{eq_detail}");
    assert!(eq_detail.contains("Lower usage.retention-days"), "{eq_detail}");
    let vacuum = DatabaseStats {
        bytes: 4_800_000_000,
        live_bytes: 3_500_000_000,
        trim_blocked: Some(TrimBlocked::NeedsVacuum),
        ..capped.clone()
    };
    let vac_fault = faults::storage(Some(&vacuum), 2048).unwrap();
    assert_eq!(vac_fault.title, "Usage database cannot shrink on disk");
    assert!(vac_fault.detail.as_deref().unwrap().contains("4800 MB on disk (3500 MB live)"));
    let stalled = DatabaseStats { bytes: 4_500_000_000, trim_blocked: Some(TrimBlocked::Failed), ..capped.clone() };
    assert_eq!(faults::storage(Some(&stalled), 2048).unwrap().title, "Usage database trimming stalled");
    // Low disk still errs unconditionally even while capped and trimming.
    let low_disk = DatabaseStats { disk_free_bytes: Some(500 << 20), ..trimming };
    assert_eq!(faults::storage(Some(&low_disk), 2048).unwrap().level, "err");
}

#[test]
fn a_used_up_account_is_not_an_error_once_its_limit_renews() {
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        claude_api_key: vec![crate::config::KeyEntry { api_key: "mock-only".into(), ..Default::default() }],
        ..Default::default()
    };
    let app = App::new(cfg, "/nonexistent/config.yaml".into());
    let account = app.pool.all()[0].clone();
    let kinds = || -> Vec<String> {
        let faults = current_faults(&app);
        faults.as_array().unwrap().iter().map(|f| f["kind"].as_str().unwrap().to_string()).collect()
    };
    let spent = "subscription quota exhausted: This request would exceed your account's rate limit.";
    account.exhaust("claude-sonnet-5-5", Utc::now() + Span::hours(1), spent);
    assert_eq!(kinds(), ["quota"]);
    // The limit renewed and no request has reached the account since.
    account.exhaust("claude-sonnet-5-5", Utc::now() - Span::seconds(1), spent);
    assert!(kinds().is_empty(), "a renewed limit is not an account error");
    assert_eq!(account.snapshot()["last_error"], Value::Null);
    account.rate_limit("claude-sonnet-5-5", Utc::now() - Span::seconds(1), "429: slow down");
    assert!(kinds().is_empty(), "nor is an ended rate limit");
    account.cool(None, Utc::now() - Span::seconds(1), "403: forbidden");
    assert_eq!(kinds(), ["error"], "other errors stay after their cooldown");
}

#[test]
fn phone_app_devices_saved_by_an_older_version_are_left_out() {
    let temp = Temp::new();
    let device = |id: &str, extra: Value| {
        let mut device = json!({
            "id": id, "endpoint": format!("relay:{id}"), "p256dh": "", "auth": "", "origin": "",
            "label": id, "created_at": "2026-11-01T12:00:00Z",
        });
        device.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        device
    };
    let stored = json!({
        "vapid": "kept",
        "subscriptions": [
            device("iphone", json!({ "relay": { "handle": "h", "key": "k" } })),
            device("direct", json!({ "apns": { "token": "a1", "environment": "production" } })),
            device("android", json!({ "fcm": { "token": "t" } })),
            device("browser", json!({ "endpoint": "https://push.example/x", "p256dh": "BPub", "auth": "secret" })),
        ],
        "notified": ["signin:a"],
        "active": true,
    });
    std::fs::write(temp.0.join(STATE_FILE), stored.to_string()).unwrap();
    let push = Push::load(&temp.0);
    let left: Vec<String> = push.subscriptions().into_iter().map(|s| s.id).collect();
    assert_eq!(left, ["browser"], "browsers and the installed dashboard keep their notifications");
    let kept = push.stored.lock();
    assert_eq!((kept.vapid.as_deref(), kept.active), (Some("kept"), true));
    assert!(kept.notified.contains("signin:a"), "faults already sent aren't sent again");
}
