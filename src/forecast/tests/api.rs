//! `GET /api/usage/forecast` through the real router, beside the dashboard's own numbers,
//! and a benchmark at production's scale.
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::routing::post;
use chrono::{Days, TimeDelta};

use super::super::*;
use crate::config::{Config, NamedClient};
use crate::quota::Window;
use crate::usage::store::insert_batch;
use crate::usage::types::{Observation, Tokens};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("fusebox-forecast-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        Self(dir)
    }
    fn database(&self) -> PathBuf {
        self.0.join("usage.sqlite3")
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn serve(router: Router) -> Server {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(l, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
    });
    Server { url, task }
}

fn config(dir: &Directory, upstream: &str) -> Config {
    let client = |id: &str, budget: Option<f64>| NamedClient {
        id: id.into(),
        label: id.into(),
        key: format!("{id}-key"),
        usd_per_month: budget,
        ..Default::default()
    };
    let mut cfg = Config {
        auth_dir: dir.0.join("auth").to_string_lossy().into(),
        management_key: "test-management".into(),
        named_clients: vec![client("laptop", Some(1e6)), client("agent", None)],
        codex_websockets: false,
        ..Default::default()
    };
    cfg.usage.database = Some(dir.database().to_string_lossy().into());
    std::fs::write(
        cfg.auth_dir().join("codex-test.json"),
        json!({"type":"codex","access_token":"test-upstream","email":"test@example.invalid","base_url":format!("{upstream}/v1")})
            .to_string(),
    )
    .unwrap();
    cfg
}

fn call(source: &str, id: String, at: i64) -> Observation {
    let mut o = Observation::new(source, id, "openai", at);
    o.actual_model = Some("gpt-6.1-sol".into());
    o.completeness = "complete".into();
    o.tokens = Tokens {
        input: Some(10_000 + (at / 1000 % 977) as u64),
        cache_read: Some(500),
        cache_write: Some(0),
        output: Some(900),
        reasoning: Some(0),
        ..Default::default()
    };
    o
}

/// Forty days of calls every seven hours, with copies of some of them and imports of others.
fn traffic(now: i64) -> Vec<Observation> {
    let mut out = Vec::new();
    for i in 0..(40 * 24 / 7) {
        let at = now - 60_000 - i * 7 * 3_600_000 - i * 61_000;
        let mut o = call("proxy", format!("p{i}"), at);
        o.response_id = Some(format!("r{i}"));
        o.client_id = ["laptop", "agent", "someone-else"].get(i as usize % 4).map(|c| c.to_string());
        o.account_id = Some("file:codex-test.json".into());
        out.push(o);
        let mut copy = call("codex", format!("c{i}"), at + 5_000);
        copy.response_id = Some(format!("r{i}"));
        let mut other = call("codex", format!("o{i}"), at + 9_000);
        other.response_id = Some(format!("other{i}"));
        out.extend([copy, other].into_iter().filter(|_| i % 3 == 0));
    }
    out
}

async fn seeded(dir: &Directory, records: Vec<Observation>) {
    let store = Store::open(&dir.database(), 1024, 3650, None).unwrap();
    for chunk in records.chunks(512) {
        let chunk = chunk.to_vec();
        store.call(move |c| insert_batch(c, &chunk)).await.unwrap();
    }
    store.shutdown().await.unwrap();
}

async fn get(url: &str) -> (u16, Value) {
    let response = reqwest::Client::new().get(url).bearer_auth("test-management").send().await.unwrap();
    (response.status().as_u16(), response.json().await.unwrap_or_default())
}

#[tokio::test]
async fn the_forecast_agrees_with_the_dashboard() {
    let dir = Directory::new();
    let now = Utc::now();
    seeded(&dir, traffic(now.timestamp_millis())).await;
    let mut cfg = config(&dir, "http://127.0.0.1:9");
    // The oldest weeks are only kept as totals, some of this month's days among them.
    cfg.usage.retention_days = 5;
    let app = App::new(cfg, dir.0.join("config.yaml"));
    let window = |name: &str, used, hours| Window {
        name: name.into(),
        used,
        resets_at: Some(now + TimeDelta::hours(hours)),
        model: None,
    };
    let account = app.pool.all().pop().unwrap();
    account.state.lock().set_quota(vec![window("5h", 100.0, 1), window("week", 90.0, 84)], None);
    let server = serve(crate::server::router(app.clone())).await;
    let store = app.usage.clone().unwrap();
    // A purge at start runs on the writer: wait for it.
    store.flush().await.unwrap();

    for zone in ["Europe/Amsterdam", "Asia/Kathmandu", "America/St_Johns"] {
        let (status, f) = get(&format!("{}/api/usage/forecast?timezone={zone}", server.url)).await;
        assert_eq!((status, &f["ready"], &f["reason"]), (200, &json!(true), &Value::Null), "{f}");
        assert_eq!((&f["timezone"], &f["history_days"]), (&json!(zone), &json!(28)));
        let today: chrono::NaiveDate = f["day"]["date"].as_str().unwrap().parse().unwrap();
        assert_eq!(f["day"]["kind"], shape::Kind::of(today).name());
        let first = shape::month_start(today);
        let between = |start: chrono::NaiveDate, end: chrono::NaiveDate| {
            format!("{}/api/usage/dashboard?start={start}&end={end}&timezone={zone}", server.url)
        };
        let (_, day) = get(&between(today, today + Days::new(1))).await;
        let (_, month) = get(&between(first, shape::month_end(today))).await;
        let cost = |v: &Value| v["estimated_cost_nanos"].as_i64().unwrap_or(0);
        assert_eq!(f["day"]["so_far"].as_i64(), Some(cost(&day["combined"]["totals"])), "{zone}");
        assert_eq!(f["month"]["so_far"].as_i64(), Some(cost(&month["combined"]["totals"])), "{zone}");
        for id in ["laptop", "agent"] {
            let clients = month["combined"]["breakdowns"]["client"].as_array().unwrap();
            let spent = clients.iter().find(|c| c["id"] == id).map_or(0, cost);
            assert_eq!(f["clients"][id]["so_far"].as_i64(), Some(spent), "{zone} {id}");
            assert!(f["clients"][id]["likely"].as_i64().unwrap() >= spent);
            assert_eq!((&f["clients"][id]["out_at"], &f["clients"][id]["blocked"]), (&Value::Null, &json!(false)));
        }
        assert_eq!(f["clients"].as_object().unwrap().len(), 2, "named clients only");
        let sum =
            |list: &Value, key: &str| list.as_array().unwrap().iter().map(|h| h[key].as_i64().unwrap()).sum::<i64>();
        let number = |v: &Value| v.as_i64().unwrap();
        assert_eq!(sum(&f["day"]["hours"], "used"), number(&f["day"]["so_far"]));
        assert_eq!(sum(&f["day"]["hours"], "ahead"), number(&f["day"]["likely"]) - number(&f["day"]["so_far"]));
        assert_eq!(sum(&f["month"]["days"], "ahead"), number(&f["month"]["likely"]) - number(&f["month"]["so_far"]));
        for range in [&f["day"], &f["month"]] {
            let [so_far, low, likely, high] = ["so_far", "low", "likely", "high"].map(|k| number(&range[k]));
            assert!(so_far <= low && low <= likely && likely <= high, "{range}");
        }
        assert!((23..=25).contains(&f["day"]["hours"].as_array().unwrap().len()));
        assert_eq!(f["month"]["month"], today.format("%Y-%m").to_string());

        // The spent 5-hour window has no forecast; the week runs out, once the other is back.
        let limits = f["limits"]["file:codex-test.json"].as_array().unwrap();
        assert_eq!(limits.len(), 1, "{limits:?}");
        let week = &limits[0];
        assert_eq!(
            (week["name"].as_str(), &week["model"], week["used"].as_f64()),
            (Some("week"), &Value::Null, Some(90.0))
        );
        assert_eq!((week["left_at_reset"].as_f64(), week["low"].as_f64()), (Some(0.0), Some(0.0)));
        let out: DateTime<Utc> = week["out_at"].as_str().unwrap().parse().unwrap();
        assert!(out > now + TimeDelta::hours(1) && out < now + TimeDelta::hours(84), "{out}");
        assert_eq!(week["ahead"].as_array().unwrap().last().unwrap()[1], 100.0);
        assert_eq!(week["readings"].as_array().unwrap().len(), 1);
    }

    // The notification works from the same limits.
    let subjects = crate::push::forecast_subjects(&app);
    let limits = current_limits(&app, &subjects, now).await.unwrap();
    assert!(limits["file:codex-test.json"][0].out_at.is_some());

    let forecast = format!("{}/api/usage/forecast", server.url);
    assert_eq!(get(&forecast).await.1["timezone"], "UTC", "as the dashboard reads without one");
    for query in ["timezone=Mars/Olympus", "timezone=europe/amsterdam", "zone=UTC"] {
        assert_eq!(get(&format!("{forecast}?{query}")).await.0, 400, "{query}");
    }
    assert_eq!(get(&format!("{}/api/usage/dashboard?timezone=Mars/Olympus", server.url)).await.0, 400);
    let refused = reqwest::Client::new().get(&forecast).bearer_auth("laptop-key").send().await.unwrap();
    assert_eq!(refused.status(), 401);

    // An account that is switched off keeps its place with nothing in it.
    account.state.lock().disabled = true;
    assert_eq!(get(&forecast).await.1["limits"]["file:codex-test.json"], json!([]));
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn without_enough_history_it_says_so() {
    let dir = Directory::new();
    let now = Utc::now().timestamp_millis();
    seeded(&dir, vec![call("proxy", "one".into(), now - 30 * 3_600_000), call("proxy", "two".into(), now)]).await;
    let app = App::new(config(&dir, "http://127.0.0.1:9"), dir.0.join("config.yaml"));
    let f = read(&app, "Europe/Amsterdam").await.unwrap();
    assert_eq!((&f["ready"], &f["reason"]), (&json!(false), &json!("history")));
    assert!(f["history_days"].as_u64().unwrap() < 3);
    assert!(f["day"].is_null() && f["month"].is_null());
    assert_eq!((&f["clients"], &f["limits"]), (&json!({}), &json!({"file:codex-test.json": []})));
    app.usage.as_ref().unwrap().shutdown().await.unwrap();

    let dir = Directory::new();
    let mut cfg = config(&dir, "http://127.0.0.1:9");
    cfg.usage.enabled = false;
    let app = App::new(cfg, dir.0.join("config.yaml"));
    assert_eq!(read(&app, "UTC").await.unwrap()["reason"], "disabled");
    assert!(read(&app, "Mars/Olympus").await.is_err());
    let dir = Directory::new();
    std::fs::write(dir.database(), "not a database, and long enough to be read as one").unwrap();
    let app = App::new(config(&dir, "http://127.0.0.1:9"), dir.0.join("config.yaml"));
    assert_eq!(read(&app, "UTC").await.unwrap()["reason"], "unavailable");
}

fn median(samples: &mut [f64]) -> (f64, f64) {
    samples.sort_by(f64::total_cmp);
    (samples[samples.len() / 2], samples[samples.len() * 95 / 100])
}

/// A month as busy as production's: 200,000 calls, a fifth of them imported, over 7
/// accounts, 12 clients and 5 models, and 14 accounts with three limits each.
/// `fast-test run -- cargo test --release forecast_bench -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "manual benchmark; run with --ignored --nocapture"]
async fn forecast_bench() {
    let dir = Directory::new();
    let now = Utc::now().timestamp_millis();
    let count = 200_000_i64;
    let month = 31 * 86_400_000;
    let records: Vec<Observation> = (0..count)
        .map(|i| {
            let random = (i.wrapping_mul(6_364_136_223_846_793_005) >> 33).unsigned_abs() as usize;
            let mut o = call(
                if random.is_multiple_of(5) { "codex" } else { "proxy" },
                format!("b{i}"),
                now - month + i * (month / count),
            );
            o.response_id = Some(format!("r{i}"));
            o.account_id = Some(format!("account-{}", random % 7));
            o.client_id =
                Some(["laptop", "agent"].get(random % 12).map_or(format!("client-{}", random % 12), |c| c.to_string()));
            o.actual_model = Some(
                ["gpt-6.1-sol", "gpt-6-astra", "gpt-6.1-terra", "gpt-6.2-sol", "gpt-6.3-astra"][random / 7 % 5].into(),
            );
            o
        })
        .collect();
    seeded(&dir, records).await;
    let upstream = serve(Router::new().route(
        "/v1/responses",
        post(|| async {
            let done = json!({"type":"response.completed","response":{"id":uuid::Uuid::new_v4().to_string(),"object":"response",
                "status":"completed","model":"gpt-6.1-sol","output":[],"usage":{"input_tokens":1000,"output_tokens":100}}});
            ([("content-type", "text/event-stream")], format!("data: {done}\n\n"))
        }),
    ))
    .await;
    let cfg = config(&dir, &upstream.url);
    for i in 0..13 {
        std::fs::copy(cfg.auth_dir().join("codex-test.json"), cfg.auth_dir().join(format!("codex-{i}.json"))).unwrap();
    }
    let app = App::new(cfg, dir.0.join("config.yaml"));
    let at = Utc::now();
    for account in app.pool.all() {
        let window = |name: &str, model: Option<&str>, hours| Window {
            name: name.into(),
            used: 40.0,
            resets_at: Some(at + TimeDelta::hours(hours)),
            model: model.map(String::from),
        };
        let mut st = account.state.lock();
        let windows = vec![window("5h", None, 2), window("week", None, 84), window("week", Some("sol"), 84)];
        for hour in (0..84).rev() {
            st.attribution.reading(&windows, at - TimeDelta::hours(hour));
        }
        st.set_quota(windows, None);
    }
    let server = serve(crate::server::router(app.clone())).await;
    let mut out = serde_json::Map::new();
    let started = Instant::now();
    let first = read(&app, "Europe/Amsterdam").await.unwrap();
    out.insert("cold_ms".into(), json!(started.elapsed().as_secs_f64() * 1e3));
    out.insert("response_bytes".into(), json!(first.to_string().len()));
    let mut warm = Vec::new();
    for _ in 0..200 {
        let started = Instant::now();
        read(&app, "Europe/Amsterdam").await.unwrap();
        warm.push(started.elapsed().as_secs_f64() * 1e3);
    }
    out.insert("warm_ms_median_p95".into(), json!(median(&mut warm)));
    let mut over_http = Vec::new();
    for _ in 0..50 {
        let started = Instant::now();
        assert_eq!(get(&format!("{}/api/usage/forecast?timezone=Europe/Amsterdam", server.url)).await.0, 200);
        over_http.push(started.elapsed().as_secs_f64() * 1e3);
    }
    out.insert("warm_http_ms_median_p95".into(), json!(median(&mut over_http)));

    // Proxied requests with nobody looking, and with a forecast asked for all the time.
    let client = reqwest::Client::new();
    for round in 0..3 {
        for busy in [false, true] {
            let asked = Arc::new(AtomicU64::new(0));
            let asking = busy.then(|| {
                let (app, asked) = (app.clone(), asked.clone());
                tokio::spawn(async move {
                    loop {
                        let _ = read(&app, "Europe/Amsterdam").await;
                        asked.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
            });
            let mut samples = Vec::new();
            let round_started = Instant::now();
            while round_started.elapsed() < Duration::from_secs(4) {
                let started = Instant::now();
                let status = client
                    .post(format!("{}/v1/responses", server.url))
                    .bearer_auth("agent-key")
                    .json(&json!({"model":"gpt-6.1-sol","input":"hello","stream":false}))
                    .send()
                    .await
                    .unwrap()
                    .status();
                assert_eq!(status, 200);
                samples.push(started.elapsed().as_secs_f64() * 1e3);
            }
            if let Some(task) = asking {
                task.abort();
            }
            let name = format!("{} requests, {} forecasts", samples.len(), asked.load(Ordering::Relaxed));
            out.insert(format!("proxied_ms_median_p95 {round} {name}"), json!(median(&mut samples)));
        }
    }
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    app.usage.as_ref().unwrap().shutdown().await.unwrap();
}
