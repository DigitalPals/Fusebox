use std::net::SocketAddr;

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use chrono::{Local, Utc};
use serde_json::Value;
use tower::ServiceExt;

use super::*;
use crate::config::{Config, NamedClient};
use crate::usage::pricing::Catalogue;
use crate::usage::store::reprice;
use crate::usage::types::Observation;

fn client(id: &str) -> NamedClient {
    NamedClient { id: id.into(), label: id.into(), key: format!("fbx_{id}"), ..Default::default() }
}

async fn send(app: &Arc<App>, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let resp = router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 1 << 16).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, body)
}

fn get_usage_me(auth: Option<&str>) -> Request<Body> {
    let mut builder = Request::get("/v1/usage/me");
    if let Some(v) = auth {
        builder = builder.header(header::AUTHORIZATION, v);
    }
    builder.body(Body::empty()).unwrap()
}

fn assert_no_cors(headers: &HeaderMap, ctx: &str) {
    let cors = headers.keys().filter(|k| k.as_str().starts_with("access-control-")).count();
    assert_eq!(cors, 0, "{ctx}: unexpected CORS headers {headers:?}");
}

fn assert_no_store(headers: &HeaderMap, ctx: &str) {
    assert_eq!(
        headers.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "{ctx}: expected Cache-Control: no-store, got {headers:?}"
    );
}

#[tokio::test]
async fn usage_me_auth_matrix_and_cors_no_store() {
    // Open proxy mode (no api-keys, no named-clients) is still excluded from /v1/usage/me.
    let open_app =
        App::new(Config { auth_dir: "/nonexistent".into(), ..Default::default() }, "/nonexistent/c.yaml".into());
    for auth in [None, Some("Bearer anything")] {
        let (status, headers, _) = send(&open_app, get_usage_me(auth)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "open mode auth={auth:?}");
        assert_no_cors(&headers, "open mode");
        assert_no_store(&headers, "open mode");
    }

    let yesterday = Local::now().date_naive().pred_opt().unwrap();
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        management_key: "mgmt_secret".into(),
        api_keys: vec!["fbx_shared".into()],
        named_clients: vec![
            NamedClient { codex_usage: true, usd_per_month: Some(100.0), ..client("opted") },
            NamedClient { codex_usage: false, usd_per_month: Some(100.0), ..client("unopted") },
            NamedClient { codex_usage: true, tokens_per_day: Some(1000), ..client("no_budget") },
            NamedClient {
                codex_usage: true,
                usd_per_month: Some(100.0),
                expires: Some(yesterday),
                ..client("expired")
            },
            NamedClient {
                codex_usage: true,
                usd_per_month: Some(100.0),
                addresses: vec!["10.10.0.0/24".into()],
                ..client("locked")
            },
            NamedClient { codex_usage: true, usd_per_month: Some(1e20), ..client("huge_cap") },
            NamedClient { codex_usage: true, usd_per_month: Some(1e-12), ..client("tiny_cap") },
            NamedClient { codex_usage: true, usd_per_month: Some(100.0 / 3.0), ..client("subnano_cap") },
        ],
        ..Default::default()
    };
    let app = App::new(cfg, "/nonexistent/c.yaml".into());
    for id in ["opted", "unopted", "no_budget", "expired", "locked", "huge_cap", "tiny_cap", "subnano_cap"] {
        app.clients.seed_client_for_test(id, 0, 12_340_000_000, 0, 0);
    }

    // Rejected credentials (401): missing, query tokens, alt headers, gateway prefix, shared, collector, mgmt, unknown, expired.
    let gateway_key = format!("Bearer {GATEWAY_KEY_PREFIX}fbx_opted");
    for (label, req) in [
        ("missing", get_usage_me(None)),
        ("empty bearer", get_usage_me(Some("Bearer "))),
        ("basic auth", get_usage_me(Some("Basic ZmJ4X29wdGVkOg=="))),
        ("query only", Request::get("/v1/usage/me?key=fbx_opted").body(Body::empty()).unwrap()),
        (
            "query plus bearer",
            Request::get("/v1/usage/me?key=fbx_opted")
                .header(header::AUTHORIZATION, "Bearer fbx_opted")
                .body(Body::empty())
                .unwrap(),
        ),
        ("x-api-key", Request::get("/v1/usage/me").header("x-api-key", "fbx_opted").body(Body::empty()).unwrap()),
        (
            "x-goog-api-key",
            Request::get("/v1/usage/me").header("x-goog-api-key", "fbx_opted").body(Body::empty()).unwrap(),
        ),
        ("gateway form", get_usage_me(Some(&gateway_key))),
        ("shared key", get_usage_me(Some("Bearer fbx_shared"))),
        ("collector key", get_usage_me(Some("Bearer fbxc_collector"))),
        ("management key", get_usage_me(Some("Bearer mgmt_secret"))),
        ("unknown key", get_usage_me(Some("Bearer fbx_unknown"))),
        ("expired key", get_usage_me(Some("Bearer fbx_expired"))),
    ] {
        let (status, headers, _) = send(&app, req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{label}");
        assert_no_cors(&headers, label);
        assert_no_store(&headers, label);
    }

    // Bcrypt management key is also excluded.
    let bcrypt_cfg = Config {
        auth_dir: "/nonexistent".into(),
        management_key: bcrypt::hash("mgmt_bcrypt", 4).unwrap(),
        named_clients: vec![NamedClient { codex_usage: true, usd_per_month: Some(100.0), ..client("opted") }],
        ..Default::default()
    };
    let bcrypt_app = App::new(bcrypt_cfg, "/nonexistent/c.yaml".into());
    bcrypt_app.clients.seed_client_for_test("opted", 0, 0, 0, 0);
    assert_eq!(send(&bcrypt_app, get_usage_me(Some("Bearer mgmt_bcrypt"))).await.0, StatusCode::UNAUTHORIZED);

    // Unopted named client -> 403.
    let (status, headers, _) = send(&app, get_usage_me(Some("Bearer fbx_unopted"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_no_store(&headers, "unopted");

    // Address allowlist enforced via admit_status + source::layer.
    let (status, headers, _) = send(&app, get_usage_me(Some("Bearer fbx_locked"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "no source IP must fail closed");
    assert_no_store(&headers, "locked no ip");

    let denied_ip = Request::get("/v1/usage/me")
        .header(header::AUTHORIZATION, "Bearer fbx_locked")
        .extension(ConnectInfo(SocketAddr::from(([192, 168, 1, 9], 5555))))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, denied_ip).await.0, StatusCode::FORBIDDEN);

    let allowed_ip = Request::get("/v1/usage/me")
        .header(header::AUTHORIZATION, "Bearer fbx_locked")
        .extension(ConnectInfo(SocketAddr::from(([10, 10, 0, 7], 5555))))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, allowed_ip).await.0, StatusCode::OK);

    // Opted-in without usd-per-month -> 404.
    let (status, headers, _) = send(&app, get_usage_me(Some("Bearer fbx_no_budget"))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_no_store(&headers, "no budget");

    // Unrepresentable f64 limits -> 422.
    for key in ["fbx_huge_cap", "fbx_tiny_cap", "fbx_subnano_cap"] {
        let (status, headers, _) = send(&app, get_usage_me(Some(&format!("Bearer {key}")))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{key}");
        assert_no_store(&headers, key);
        assert!(!headers.contains_key(header::RETRY_AFTER), "{key}");
    }

    // Non-GET and CORS preflight get no permissive CORS headers.
    let preflight = Request::builder()
        .method("OPTIONS")
        .uri("/v1/usage/me")
        .header(header::ORIGIN, "https://app.example")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
        .body(Body::empty())
        .unwrap();
    let (status, headers, _) = send(&app, preflight).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_no_cors(&headers, "preflight");

    let post_req =
        Request::post("/v1/usage/me").header(header::AUTHORIZATION, "Bearer fbx_opted").body(Body::empty()).unwrap();
    assert_eq!(send(&app, post_req).await.0, StatusCode::METHOD_NOT_ALLOWED);

    // Valid opted-in GET with Origin still returns no CORS headers and Cache-Control: no-store.
    let valid_with_origin = Request::get("/v1/usage/me")
        .header(header::AUTHORIZATION, "Bearer fbx_opted")
        .header(header::ORIGIN, "https://app.example")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = send(&app, valid_with_origin).await;
    assert_eq!(status, StatusCode::OK);
    assert_no_cors(&headers, "valid GET with origin");
    assert_no_store(&headers, "valid GET with origin");
    assert_eq!(body["reached"], false);
    assert_eq!(body["usage_periods"][0]["current_usage_amount"], json!({"amount": "12.34", "unit": "usd"}));
    assert_eq!(body["usage_periods"][0]["effective_usage_limit"], json!({"amount": "100.00", "unit": "usd"}));
}

#[tokio::test]
async fn usage_me_has_no_charge_or_inference_side_effects_and_works_at_limits() {
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        named_clients: vec![NamedClient {
            codex_usage: true,
            usd_per_month: Some(5.0),
            tokens_per_day: Some(100),
            requests_per_minute: Some(1),
            user_agents: vec!["claude-cli/*".into()],
            models: vec!["claude-*".into()],
            ..client("codex")
        }],
        ..Default::default()
    };
    let app = App::new(cfg, "/nonexistent/c.yaml".into());
    // Seed below caps first to consume the 1 RPM slot via inference admission, then push over spend and token caps.
    app.clients.seed_client_for_test("codex", 10, 1_000_000_000, 0, 0);
    let c = app.cfg().named_clients[0].clone();
    let mut ua = HeaderMap::new();
    ua.insert("user-agent", "claude-cli/2.1.300".parse().unwrap());
    assert!(app.clients.admit(&c, &ua, true).is_ok());
    assert_eq!(app.clients.rate_count_for_test("codex"), 1);
    app.clients.seed_client_for_test("codex", 100, 5_500_000_000, 0, 0);
    assert_eq!(app.clients.admit(&c, &ua, true).unwrap_err().status, 429);

    let spend_before = app.clients.spend("codex");
    for _ in 0..10 {
        let req = Request::get("/v1/usage/me")
            .header(header::AUTHORIZATION, "Bearer fbx_codex")
            .header(header::USER_AGENT, "codex_cli_rs/0.179.0")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43210))))
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = send(&app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_no_store(&headers, "at-limit read");
        assert_eq!(body["reached"], true);
        assert_eq!(body["usage_periods"][0]["current_usage_amount"], json!({"amount": "5.50", "unit": "usd"}));
        assert_eq!(body["usage_periods"][0]["effective_usage_limit"], json!({"amount": "5.00", "unit": "usd"}));
    }
    assert_eq!(app.clients.rate_count_for_test("codex"), 1, "reads must not touch RPM counter");
    assert_eq!(app.clients.spend("codex"), spend_before, "reads must not change spend");
    assert_eq!(app.clients.last_used("codex"), None, "reads must not mark last_used");
    assert!(app.addresses.history("codex").is_empty(), "reads must not record client addresses");
    assert_eq!(app.stats.totals.lock().requests, 0, "reads must not count as inference requests");
    assert!(app.stats.recent.lock().is_empty(), "reads must not enter request log");
}

#[tokio::test]
async fn usage_me_current_over_limit_freshness_and_isolation() {
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        named_clients: vec![
            NamedClient {
                codex_usage: true,
                usd_per_month: Some(100.0),
                tokens_per_day: Some(1000),
                ..client("alice")
            },
            NamedClient { codex_usage: true, usd_per_month: Some(50.0), ..client("bob") },
        ],
        ..Default::default()
    };
    let app = App::new(cfg, "/nonexistent/c.yaml".into());
    let alice = app.cfg().named_clients[0].clone();
    let expected_bounds = crate::policy::local_month_bounds(Local::now().date_naive()).unwrap();

    for (nanos, expected_amount, expected_reached) in [
        (0_u64, "0.00", false),
        (78_420_000_000, "78.42", false),
        (99_999_999_999, "99.999999999", false),
        (100_000_000_000, "100.00", true),
        (101_990_000_000, "101.99", true),
    ] {
        app.clients.seed_client_for_test("alice", 0, nanos, 0, 0);
        assert_eq!(
            app.clients.admit(&alice, &HeaderMap::new(), true).is_err(),
            expected_reached,
            "policy reached must match nanos={nanos}"
        );
        let (status, _, body) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["reached"], expected_reached, "nanos={nanos}");
        assert_eq!(body["usage_periods"][0]["period"], "month");
        assert_eq!(body["usage_periods"][0]["period_start"], expected_bounds.0);
        assert_eq!(body["usage_periods"][0]["period_end"], expected_bounds.1);
        assert_eq!(body["usage_periods"][0]["current_usage_amount"], json!({"amount": expected_amount, "unit": "usd"}));
        assert_eq!(body["usage_periods"][0]["effective_usage_limit"], json!({"amount": "100.00", "unit": "usd"}));
    }

    // Freshness and accounting failure modes.
    app.clients.set_refreshing_for_test();
    let (status, headers, _) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("30"));

    app.clients.seed_client_for_test("alice", 0, 0, 0, 0);
    app.clients.set_stale_for_test();
    let (status, headers, _) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("30"));

    app.clients.set_disabled_for_test();
    let (status, headers, _) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!headers.contains_key(header::RETRY_AFTER));

    app.clients.set_unavailable_for_test();
    let (status, headers, _) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!headers.contains_key(header::RETRY_AFTER));

    // Unpriced request blocks Alice with 503 (never partial $0, no Retry-After) while Bob stays 200.
    app.clients.seed_client_for_test("alice", 14, 0, 0, 1);
    app.clients.seed_client_for_test("bob", 50, 2_500_000_000, 0, 0);
    let (status, headers, body) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!headers.contains_key(header::RETRY_AFTER));
    assert!(body["error"]["message"].as_str().unwrap_or_default().contains("unpriced"), "{body}");

    let (status, _, body) = send(&app, get_usage_me(Some("Bearer fbx_bob"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["usage_periods"][0]["current_usage_amount"]["amount"], "2.50");
    assert_eq!(body["usage_periods"][0]["effective_usage_limit"]["amount"], "50.00");

    // Unknown tokens today without unpriced monthly spend blocks daily token admission, not monthly USD read.
    app.clients.seed_client_for_test("alice", 0, 1_000_000_000, 1, 0);
    let (status, _, body) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["usage_periods"][0]["current_usage_amount"]["amount"], "1.00");
    let models_req =
        Request::get("/v1/models").header(header::AUTHORIZATION, "Bearer fbx_alice").body(Body::empty()).unwrap();
    let (status, headers, body) = send(&app, models_req).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!headers.contains_key(header::RETRY_AFTER));
    assert!(body["error"]["message"].as_str().unwrap_or_default().contains("incomplete token"), "{body}");
}

#[tokio::test]
async fn usage_me_and_admission_recover_end_to_end_after_reprice_with_real_db() {
    let dir = std::env::temp_dir().join(format!("fusebox-usage-me-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Usage disabled -> 503 with no Retry-After.
    let disabled_cfg = Config {
        auth_dir: dir.to_string_lossy().into(),
        usage: crate::usage::types::UsageConfig { enabled: false, ..Default::default() },
        named_clients: vec![NamedClient { codex_usage: true, usd_per_month: Some(100.0), ..client("alice") }],
        ..Default::default()
    };
    let disabled_app = App::new(disabled_cfg, dir.join("disabled.yaml"));
    let (status, headers, body) = send(&disabled_app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!headers.contains_key(header::RETRY_AFTER));
    assert!(body["error"]["message"].as_str().unwrap_or_default().contains("disabled"), "{body}");

    // 2. Database failed to open -> 503 with no Retry-After.
    std::fs::write(dir.join("not-a-dir"), "x").unwrap();
    let broken_cfg = Config {
        auth_dir: dir.to_string_lossy().into(),
        usage: crate::usage::types::UsageConfig {
            enabled: true,
            database: Some(dir.join("not-a-dir/usage.sqlite3").to_string_lossy().into()),
            ..Default::default()
        },
        named_clients: vec![NamedClient { codex_usage: true, usd_per_month: Some(100.0), ..client("alice") }],
        ..Default::default()
    };
    let broken_app = App::new(broken_cfg, dir.join("broken.yaml"));
    let (status, headers, body) = send(&broken_app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!headers.contains_key(header::RETRY_AFTER));
    assert!(body["error"]["message"].as_str().unwrap_or_default().contains("unavailable"), "{body}");

    // 3. Working DB: refreshing before first refresh -> ready -> unpriced block -> reprice recovery.
    let cfg = Config {
        auth_dir: dir.to_string_lossy().into(),
        usage: crate::usage::types::UsageConfig {
            enabled: true,
            database: Some(dir.join("usage.sqlite3").to_string_lossy().into()),
            ..Default::default()
        },
        named_clients: vec![
            NamedClient { codex_usage: true, usd_per_month: Some(100.0), ..client("alice") },
            NamedClient { codex_usage: true, usd_per_month: Some(100.0), ..client("bob") },
        ],
        ..Default::default()
    };
    let app = App::new(cfg, dir.join("config.yaml"));

    // Before first refresh -> 503 with Retry-After: 30.
    let (status, headers, _) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("30"));

    crate::policy::refresh(&app).await;
    let (status, _, body) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["usage_periods"][0]["current_usage_amount"]["amount"], "0.00");

    // Record + enqueue an unpriced request for Alice.
    let store = app.usage.as_ref().unwrap();
    let mut o = Observation::new("proxy", "evt-unpriced".into(), "openai", Utc::now().timestamp_millis());
    o.client_id = Some("alice".into());
    o.actual_model = Some("mystery-model".into());
    o.status = Some(200);
    o.completeness = "complete".into();
    o.tokens = crate::usage::types::Tokens {
        input: Some(10),
        cache_read: Some(0),
        cache_write: Some(0),
        output: Some(4),
        ..Default::default()
    };
    app.clients.record(&o, Some(store));
    assert!(store.enqueue(o));
    store.flush().await.unwrap();
    crate::policy::refresh(&app).await;

    // Alice gets 503 without Retry-After on both /v1/usage/me and /v1/models; Bob stays 200.
    let (status, headers, _) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!headers.contains_key(header::RETRY_AFTER));

    let models_req =
        Request::get("/v1/models").header(header::AUTHORIZATION, "Bearer fbx_alice").body(Body::empty()).unwrap();
    let (status, headers, body) = send(&app, models_req).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!headers.contains_key(header::RETRY_AFTER));
    assert!(body["error"]["message"].as_str().unwrap_or_default().contains("1 unpriced request"), "{body}");

    assert_eq!(send(&app, get_usage_me(Some("Bearer fbx_bob"))).await.0, StatusCode::OK);

    // Add rate for `mystery-model`, reprice, and refresh -> Alice recovers cleanly.
    let repriced = store
        .call(|conn| {
            let raw: String = conn.query_row("SELECT value FROM usage_meta WHERE key='catalogue'", [], |r| r.get(0))?;
            let mut cat: Catalogue = serde_json::from_str(&raw)?;
            let mut rate = cat
                .rates
                .iter()
                .find(|r| r.provider == "openai" && r.models.iter().any(|m| m == "gpt-6-astra"))
                .cloned()
                .expect("gpt-6-astra rate");
            rate.models = vec!["mystery-model".into()];
            cat.rates.push(rate);
            conn.execute("UPDATE usage_meta SET value=?1 WHERE key='catalogue'", [serde_json::to_string(&cat)?])?;
            reprice(conn)
        })
        .await
        .unwrap();
    assert_eq!(repriced, 1);

    crate::policy::refresh(&app).await;
    let (status, _, body) = send(&app, get_usage_me(Some("Bearer fbx_alice"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(body["usage_periods"][0]["current_usage_amount"]["amount"], "0.00");

    let models_req =
        Request::get("/v1/models").header(header::AUTHORIZATION, "Bearer fbx_alice").body(Body::empty()).unwrap();
    assert_eq!(send(&app, models_req).await.0, StatusCode::OK);

    store.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
