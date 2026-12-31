//! Real Axum + mocked upstream acceptance. No provider credentials or personal histories.
use super::*;
use crate::{
    config::{Config, KeyEntry, NamedClient},
    state::App,
};
use axum::{
    Json, Router,
    extract::{
        State,
        ws::{Message, WebSocketUpgrade},
    },
    http::StatusCode,
    response::IntoResponse,
    routing::post,
};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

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
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("fusebox-usage-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn complete(id: String) -> Value {
    json!({"id":id,"object":"response","status":"completed","model":"gpt-6.1-sol","service_tier":"default","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"safe answer"}]}],"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":20,"cache_write_tokens":10,"cache_write_tokens_details":{"ttl_30m_tokens":6,"ttl_12h_tokens":4}},"output_tokens":40,"output_tokens_details":{"reasoning_tokens":30}}})
}
async fn mock(State(count): State<Arc<AtomicUsize>>, Json(body): Json<Value>) -> axum::response::Response {
    let n = count.fetch_add(1, Ordering::SeqCst);
    let v = complete(format!("resp_{n}"));
    if body["metadata"]["retry"] == true && n == 0 {
        return (StatusCode::SERVICE_UNAVAILABLE,Json(json!({"error":{"message":"synthetic unavailable"},"model":"gpt-6.1-sol","service_tier":"default","usage":{"input_tokens":50,"output_tokens":10}}))).into_response();
    }
    if body["stream"] == true {
        let event = json!({"type":"response.completed","response":v});
        let text = format!("data: {event}\n\ndata: {event}\n\n");
        return ([("content-type", "text/event-stream")], text).into_response();
    }
    Json(v).into_response()
}
async fn mock_ws(ws: WebSocketUpgrade) -> axum::response::Response {
    ws.on_upgrade(|mut socket| async move {
        while let Some(Ok(Message::Text(_))) = socket.recv().await {
            let event =
                json!({"type":"response.completed","response":complete(format!("resp_ws_{}",uuid::Uuid::new_v4()))});
            if socket.send(Message::Text(event.to_string().into())).await.is_err() {
                break;
            }
        }
    })
}
fn config(dir: &Directory, url: &str, native: bool) -> Config {
    let mut cfg = Config {
        auth_dir: dir.0.join("auth").to_string_lossy().into(),
        management_key: "synthetic-management".into(),
        named_clients: vec![NamedClient {
            id: "desktop".into(),
            label: "Desktop <safe>".into(),
            key: "synthetic-inference".into(),
            ..Default::default()
        }],
        proxy_url: "direct".into(),
        codex_websockets: native,
        ..Default::default()
    };
    std::fs::create_dir_all(cfg.auth_dir()).unwrap();
    cfg.usage.database = Some(dir.0.join("usage.sqlite3").to_string_lossy().into());
    if native {
        cfg.proxy_url.clear();
        std::fs::write(cfg.auth_dir().join("mock.json"),json!({"type":"codex","access_token":"synthetic-upstream","email":"test@example.invalid","base_url":format!("{url}/v1")}).to_string()).unwrap();
    } else {
        cfg.codex_api_key = vec![KeyEntry {
            api_key: "synthetic-upstream".into(),
            base_url: Some(format!("{url}/v1")),
            ..Default::default()
        }];
    }
    cfg
}
async fn summary(app: &App) -> Value {
    app.usage.as_ref().unwrap().flush().await.unwrap();
    app.usage.as_ref().unwrap().reference_summary(store::Query::default()).await.unwrap()
}

#[tokio::test]
async fn recording_health_distinguishes_new_loss_from_closed_sessions() {
    let dir = Directory::new();
    let cfg = config(&dir, "http://127.0.0.1:9", false);
    let db = store::Store::open(&dir.0.join("usage.sqlite3"), 8, 90, None).unwrap();
    db.call(|conn| {
        conn.execute_batch(
            "INSERT INTO usage_writer_sessions(id,started_at_ms,ended_at_ms,clean,dropped,rejected,writer_errors)
             VALUES ('first',1000,2000,1,4,0,1), ('second',3000,4000,1,0,2,0)",
        )?;
        Ok(())
    })
    .await
    .unwrap();
    db.shutdown().await.unwrap();

    let app = App::new(cfg, dir.0.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();
    let get = |path: &str| client.get(format!("{}{path}", proxy.url)).bearer_auth("synthetic-management").send();
    for (state, rejected, gauge) in [("healthy", 0, 1), ("degraded", 1, 0)] {
        if rejected > 0 {
            let invalid = types::Observation::new("proxy", "bad-timestamp".into(), "openai", 0);
            assert!(!app.usage.as_ref().unwrap().enqueue(invalid));
        }
        let status: Value = get("/api/usage/status").await.unwrap().json().await.unwrap();
        let health = &status["health"];
        assert_eq!(health["state"], state);
        assert_eq!(health["dropped"], 0);
        assert_eq!(health["rejected"], rejected);
        assert_eq!(health["writer_errors"], 0);
        assert_eq!(health["historical_gap"], json!({"dropped":4,"rejected":2,"writer_errors":1}));
        assert_eq!(health["last_gap_session_started_at_ms"], 3000);
        let ready: Value = get("/readyz").await.unwrap().json().await.unwrap();
        assert_eq!(ready["usage"], state);
        assert!(ready.get("historical_gap").is_none());
        let metrics = get("/metrics").await.unwrap().text().await.unwrap();
        assert!(metrics.lines().any(|line| line == format!("fusebox_usage_store_healthy {gauge}")));
        assert!(metrics.lines().any(|line| line == "fusebox_usage_dropped_total 0"));
    }
    app.usage.as_ref().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn retired_summary_needs_management_auth_but_not_an_analytics_store() {
    let dir = Directory::new();
    let mut cfg = config(&dir, "http://127.0.0.1:9", false);
    cfg.usage.enabled = false;
    let app = App::new(cfg, dir.0.join("config.yaml"));
    assert!(app.usage.is_none());
    let proxy = serve(crate::server::router(app)).await;
    let client = reqwest::Client::new();
    for suffix in ["", "?timezone=invalid&start=not-a-date"] {
        let response = client
            .get(format!("{}/api/usage/summary{suffix}", proxy.url))
            .bearer_auth("synthetic-management")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::GONE);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["code"], "usage_summary_retired");
        assert_eq!(body["replacement"], "/api/usage/dashboard");
        assert!(body.get("combined").is_none());
    }
    let response =
        client.get(format!("{}/api/usage/summary", proxy.url)).bearer_auth("synthetic-inference").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = client
        .get(format!("{}/api/usage/dashboard", proxy.url))
        .bearer_auth("synthetic-management")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!dir.0.join("usage.sqlite3").exists());
}

#[tokio::test]
async fn historical_proxy_exceeds_ring_survives_restart_and_streams_do_not_double_count() {
    let dir = Directory::new();
    let count = Arc::new(AtomicUsize::new(0));
    let upstream = serve(
        Router::new().route("/v1/responses", post(mock)).route("/v1/responses/compact", post(mock)).with_state(count),
    )
    .await;
    let cfg = config(&dir, &upstream.url, false);
    let app = App::new(cfg.clone(), dir.0.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();
    for n in 0..305 {
        let r = client
            .post(format!("{}/v1/responses", proxy.url))
            .bearer_auth("synthetic-inference")
            .json(&json!({"model":"gpt-6.1-sol","input":"PRIVATE_TRANSCRIPT_MARKER","stream":n%2==0}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        r.bytes().await.unwrap();
    }
    let r = client
        .post(format!("{}/v1/responses/compact", proxy.url))
        .bearer_auth("synthetic-inference")
        .json(&json!({"model":"gpt-6.1-sol","input":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let s = summary(&app).await;
    assert_eq!(s["proxy"]["logical_requests"], 306);
    assert_eq!(s["proxy"]["attempts"], 306);
    assert_eq!(s["proxy"]["tokens"]["input"], 306 * 70);
    assert_eq!(s["proxy"]["tokens"]["output"], 306 * 40);
    assert!(app.stats.recent.lock().len() <= 300);
    assert!(!serde_json::to_string(&s).unwrap().contains("PRIVATE_TRANSCRIPT_MARKER"));
    let exported = client
        .get(format!("{}/api/usage/export?format=json&limit=50&offset=0&timezone=UTC", proxy.url))
        .bearer_auth("synthetic-management")
        .send()
        .await
        .unwrap();
    assert_eq!(exported.status(), StatusCode::OK);
    let exported = exported.text().await.unwrap();
    assert!(!exported.contains("PRIVATE_TRANSCRIPT_MARKER"));
    assert!(!exported.contains("synthetic-inference"));
    drop(proxy);
    drop(app);
    let restarted = App::new(cfg, dir.0.join("config.yaml"));
    assert_eq!(summary(&restarted).await["proxy"]["attempts"], 306);
}
#[tokio::test]
async fn requested_speed_prices_http_and_sse_without_overwriting_returned_tier() {
    let dir = Directory::new();
    let upstream =
        serve(Router::new().route("/v1/responses", post(mock)).with_state(Arc::new(AtomicUsize::new(0)))).await;
    let app = App::new(config(&dir, &upstream.url, false), dir.0.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();
    for (tier, stream) in [("priority", false), ("ultrafast", true)] {
        let r = client
            .post(format!("{}/v1/responses", proxy.url))
            .bearer_auth("synthetic-inference")
            .json(&json!({"model":"gpt-6.1-sol","input":"synthetic","service_tier":tier,"stream":stream}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        r.bytes().await.unwrap();
    }
    app.usage.as_ref().unwrap().flush().await.unwrap();
    let page = app.usage.as_ref().unwrap().details(store::Query::default()).await.unwrap();
    let mut costs = Vec::new();
    for item in page["items"].as_array().unwrap() {
        assert_eq!(item["service_tier"], "default");
        costs.push(item["pricing_snapshot"]["cost_nanos"].as_i64().unwrap());
    }
    costs.sort_unstable();
    assert_eq!(costs, [1_134_000, 3_402_000]);
}

#[tokio::test]
async fn retries_keep_failed_usage_one_logical_request() {
    let dir = Directory::new();
    let upstream =
        serve(Router::new().route("/v1/responses", post(mock)).with_state(Arc::new(AtomicUsize::new(0)))).await;
    let app = App::new(config(&dir, &upstream.url, false), dir.0.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let r = reqwest::Client::new()
        .post(format!("{}/v1/responses", proxy.url))
        .bearer_auth("synthetic-inference")
        .json(&json!({"model":"gpt-6.1-sol","input":"safe","metadata":{"retry":true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    r.bytes().await.unwrap();
    let s = summary(&app).await;
    assert_eq!(s["proxy"]["logical_requests"], 1);
    assert_eq!(s["proxy"]["attempts"], 2);
    assert_eq!(s["proxy"]["tokens"]["output"], 50);
    assert_eq!(s["proxy"]["partial"], 1);
}
#[tokio::test]
async fn native_websocket_and_translated_http_capture_usage() {
    let dir = Directory::new();
    let upstream =
        serve(Router::new().route("/v1/responses", post(mock).get(mock_ws)).with_state(Arc::new(AtomicUsize::new(0))))
            .await;
    let app = App::new(config(&dir, &upstream.url, true), dir.0.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    use tokio_tungstenite::tungstenite::{Message as WsMessage, client::IntoClientRequest};
    let mut req = format!("{}/v1/responses", proxy.url.replace("http:", "ws:")).into_client_request().unwrap();
    req.headers_mut().insert("authorization", "Bearer synthetic-inference".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws.send(WsMessage::Text(
        json!({"type":"response.create","model":"gpt-6.1-sol","input":[],"service_tier":"priority"}).to_string().into(),
    ))
    .await
    .unwrap();
    let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(text.contains("response.completed"));
    ws.close(None).await.unwrap();
    let r=reqwest::Client::new().post(format!("{}/v1/messages",proxy.url)).bearer_auth("synthetic-inference").json(&json!({"model":"gpt-6.1-sol","max_tokens":100,"messages":[{"role":"user","content":"PRIVATE_TRANSCRIPT_MARKER"}]})).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    r.bytes().await.unwrap();
    let s = summary(&app).await;
    assert_eq!(s["proxy"]["attempts"], 2);
    assert_eq!(s["proxy"]["tokens"]["cache_write"], 20);
    assert_eq!(s["proxy"]["tokens"]["write_30m"], 12);
    assert_eq!(s["proxy"]["tokens"]["write_12h"], 8);
    assert_eq!(s["proxy"]["tokens"]["reasoning"], 60);
    let page = app.usage.as_ref().unwrap().details(store::Query::default()).await.unwrap();
    let native = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["response_id"].as_str().is_some_and(|id| id.starts_with("resp_ws_")))
        .unwrap();
    assert_eq!(native["service_tier"], "default");
    assert_eq!(native["numeric_metadata"]["requested_speed"], 2);
    assert_eq!(native["pricing_snapshot"]["cost_nanos"], 1_134_000);
}
#[tokio::test]
async fn cancelled_interrupted_and_missing_usage_remain_explicit() {
    let dir = Directory::new();
    let upstream = serve(Router::new().route("/v1/responses", post(|Json(body): Json<Value>| async move {
        if body["metadata"]["case"] == "missing" {
            let mut response = complete("resp_missing".into());
            response.as_object_mut().unwrap().remove("usage");
            return Json(response).into_response();
        }
        let cancel = body["metadata"]["case"] == "cancel";
        let event = json!({"type":"response.in_progress","response":complete(if cancel {"resp_cancel"} else {"resp_interrupted"}.into())});
        let stream = async_stream::stream! {
            yield Ok::<_, std::convert::Infallible>(format!("data: {event}\n\n"));
            if cancel {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    yield Ok(": heartbeat\n\n".to_owned());
                }
            }
        };
        ([("content-type", "text/event-stream")], axum::body::Body::from_stream(stream)).into_response()
    }))).await;
    let app = App::new(config(&dir, &upstream.url, false), dir.0.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();
    for case in ["missing", "interrupted", "cancel"] {
        let response = client
            .post(format!("{}/v1/responses", proxy.url))
            .bearer_auth("synthetic-inference")
            .json(&json!({"model":"gpt-6.1-sol","input":[],"stream":case!="missing","metadata":{"case":case}}))
            .send()
            .await
            .unwrap();
        // A stream that ends before any content is a failed attempt, not a 200 that
        // breaks off: with no other account to try, the client hears 502.
        let expected = if case == "interrupted" { StatusCode::BAD_GATEWAY } else { StatusCode::OK };
        assert_eq!(response.status(), expected, "case {case}");
        if case == "cancel" {
            let mut stream = response.bytes_stream();
            assert!(stream.next().await.unwrap().is_ok());
            drop(stream);
        } else {
            response.bytes().await.unwrap();
        }
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if summary(&app).await["proxy"]["attempts"] == 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let s = summary(&app).await;
    assert_eq!(s["proxy"]["logical_requests"], 3);
    assert_eq!(s["proxy"]["missing_usage"], 1);
    assert_eq!(s["proxy"]["partial"], 2);
    assert_eq!(s["proxy"]["tokens"]["output"], 80);
    let details = app.usage.as_ref().unwrap().details(store::Query::default()).await.unwrap();
    let serialized = details.to_string();
    assert!(serialized.contains("499"));
    assert!(serialized.contains("502"));
}
#[tokio::test]
async fn analytics_authentication_and_collector_scope() {
    let dir = Directory::new();
    let mut cfg = config(&dir, "http://127.0.0.1:1", false);
    cfg.codex_api_key.clear();
    let app = App::new(cfg, dir.0.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();
    for key in ["", "synthetic-inference", "fbxc_invalid"] {
        for endpoint in ["summary", "dashboard"] {
            let r = client.get(format!("{}/api/usage/{endpoint}", proxy.url)).bearer_auth(key).send().await.unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        }
    }
    let r = client
        .get(format!("{}/api/usage/dashboard", proxy.url))
        .bearer_auth("synthetic-management")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let v: Value = r.json().await.unwrap();
    assert!(v["combined"]["trends"]["model"].is_array());
    let r = client
        .post(format!("{}/api/usage/collectors", proxy.url))
        .bearer_auth("synthetic-management")
        .json(&json!({"label":"<script>test</script>"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let v: Value = r.json().await.unwrap();
    let credential = v["credential"].as_str().unwrap();
    let r = client
        .post(format!("{}/v1/responses", proxy.url))
        .bearer_auth(credential)
        .json(&json!({"model":"gpt-6.1-sol","input":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = client.get(format!("{}/api/accounts", proxy.url)).bearer_auth(credential).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = client
        .post(format!("{}/api/usage-ingest", proxy.url))
        .bearer_auth(credential)
        .body("x".repeat(600 * 1024))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let r =
        client.get(format!("{}/api/usage/status", proxy.url)).bearer_auth("synthetic-management").send().await.unwrap();
    let text = r.text().await.unwrap();
    assert!(!text.contains(credential));
    assert!(text.contains("<script>test</script>"));
    let mut cfg = app.cfg().as_ref().clone();
    cfg.management_key.clear();
    cfg.named_clients.clear();
    app.set_config(cfg);
    let r = client.get(format!("{}/api/usage/status", proxy.url)).bearer_auth(credential).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = client.get(format!("{}/v1/models", proxy.url)).bearer_auth(credential).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn request_history_keeps_only_safe_attempts_across_restarts() {
    let dir = Directory::new();
    let upstream =
        serve(Router::new().route("/v1/responses", post(mock)).with_state(Arc::new(AtomicUsize::new(0)))).await;
    let cfg = config(&dir, &upstream.url, false);
    let app = App::new(cfg.clone(), dir.0.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let http = reqwest::Client::new();
    let response = http
        .post(format!("{}/v1/responses", proxy.url))
        .bearer_auth("synthetic-inference")
        .header("user-agent", "codex_cli_rs/0.145.0 (private-host)")
        .header("originator", "codex_cli_rs")
        .header("x-fusebox-session-id", "raw-conversation")
        .json(&json!({"model":"gpt-6.1-sol","input":"secret-prompt","metadata":{"retry":true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.bytes().await.unwrap();
    app.usage.as_ref().unwrap().shutdown().await.unwrap();
    drop(proxy);
    drop(app);
    let app = App::new(cfg, dir.0.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let path = format!("{}/api/usage/requests?outcome=retried&q=0.145.0", proxy.url);
    assert!(!http.get(&path).bearer_auth("synthetic-inference").send().await.unwrap().status().is_success());
    let page: Value = http.get(&path).bearer_auth("synthetic-management").send().await.unwrap().json().await.unwrap();
    assert_eq!(page["total"], 1, "{page}");
    assert_eq!(page["dropped"], 0);
    let item = &page["items"][0];
    assert_eq!(item["account_id"], app.pool.all()[0].id);
    assert_eq!(item["client_version"], "0.145.0");
    assert_eq!(item["routing_attempts"][0]["status"], 503);
    assert_eq!(item["routing_attempts"][1]["status"], 200);
    assert!(item["routing_attempts"][0]["elapsed_ms"].is_number());
    let last = &item["routing_attempts"][1];
    assert_eq!(page["accounts"][0]["latency_ms"].as_f64(), last["elapsed_ms"].as_f64());
    assert_eq!(page["accounts"][0]["ttft_ms"].as_f64(), last["ttft_ms"].as_f64());
    assert_eq!(page["accounts"][0]["cache_samples"], 1);
    assert_eq!(page["accounts"][0]["cache_percent"].as_f64(), Some(20.0));
    let store = app.usage.as_ref().unwrap();
    for (q, expected) in [
        ("503", 1),
        ("200", 1),
        ("429", 0),
        ("cache", 0),
        ("failure", 0),
        ("unavailable", 0),
        (item["session_id"].as_str().unwrap(), 1),
        (item["logical_request_id"].as_str().unwrap(), 1),
        (last["attempt_id"].as_str().unwrap(), 1),
    ] {
        let found = store.requests(store::RequestQuery { q: q.to_owned(), ..Default::default() }).await.unwrap();
        assert_eq!(found["total"], expected, "search for {q}");
    }
    let records = store.details(store::Query::default()).await.unwrap();
    for route in item["routing_attempts"].as_array().unwrap() {
        assert!(route["attempt_id"].is_string());
        assert!(
            records["items"].as_array().unwrap().iter().any(
                |o| o["logical_request_id"] == item["logical_request_id"] && o["attempt_id"] == route["attempt_id"]
            )
        );
    }
    let raw = store.requests(Default::default()).await.unwrap().to_string();
    for private in [
        "secret-prompt",
        "safe answer",
        "raw-conversation",
        "private-host",
        "synthetic-unavailable",
        "synthetic unavailable",
        "synthetic-upstream",
        "synthetic-inference",
        "Desktop <safe>",
        "127.0.0.1",
    ] {
        assert!(!raw.contains(private), "{private}");
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn request_history_status_search_ignores_token_counts_and_times() {
    use crate::{
        ir::{Format, Usage},
        proxy::Tracker,
    };
    let dir = Directory::new();
    let app = App::new(config(&dir, "http://127.0.0.1:9", false), dir.0.join("config.yaml"));
    let store = app.usage.as_ref().unwrap();
    for (status, input) in [(200, 14290), (429, 1)] {
        let mut tracker = Tracker::new(&app, Format::Claude, false, "http", "claude-sonnet-5-5");
        tracker.finish(status, &Usage { input, ..Default::default() }, None);
    }
    store.flush().await.unwrap();
    let found = store.requests(store::RequestQuery { q: "429".into(), ..Default::default() }).await.unwrap();
    assert_eq!(found["total"], 1);
    assert_eq!(found["outcomes"], json!({"failed":1}));
    assert_eq!(found["items"][0]["status"], 429);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn request_history_pages_cancellations_and_purge_without_observations() {
    use crate::{
        diagnostics,
        ir::{Format, Usage},
        proxy::Tracker,
    };
    let dir = Directory::new();
    let app = App::new(config(&dir, "http://127.0.0.1:9", false), dir.0.join("config.yaml"));
    let store = app.usage.as_ref().unwrap();
    for i in 0..53 {
        let downstream = diagnostics::Downstream::default();
        if i == 0 {
            downstream.set("server_shutdown");
        }
        diagnostics::downstream_scope(downstream, async {
            let mut tracker = Tracker::new(&app, Format::Claude, true, "http", "sk-private-model");
            tracker.finish(if i < 2 { 499 } else { 503 }, &Usage::default(), Some("raw private failure".into()));
        })
        .await;
    }
    store.flush().await.unwrap();
    let page = store.requests(Default::default()).await.unwrap();
    assert_eq!(page["total"], 53);
    assert_eq!(page["outcomes"], json!({"cancelled":1, "failed":51, "shutdown":1}));
    assert_eq!(page["items"].as_array().unwrap().len(), 50);
    assert_eq!(page["failures"][0]["count"], 51);
    assert!(!page.to_string().contains("private"));
    let next =
        store.requests(store::RequestQuery { before: page["next"].as_i64(), ..Default::default() }).await.unwrap();
    assert_eq!(next["items"].as_array().unwrap().len(), 3);
    assert_eq!(next["items"][1]["outcome"], "cancelled");
    assert_eq!(next["items"][2]["outcome"], "shutdown");
    store.purge(chrono::Utc::now().timestamp_millis() + 1).await.unwrap();
    assert_eq!(store.requests(Default::default()).await.unwrap()["total"], 0);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn request_history_respects_a_shorter_retention_even_without_billable_usage() {
    use crate::{
        ir::{Format, Usage},
        proxy::Tracker,
    };
    let dir = Directory::new();
    let mut cfg = config(&dir, "http://127.0.0.1:9", false);
    let app = App::new(cfg.clone(), dir.0.join("config.yaml"));
    let store = app.usage.as_ref().unwrap();
    let mut tracker = Tracker::new(&app, Format::Claude, false, "http", "claude-opus-5-5");
    tracker.finish(503, &Usage::default(), None);
    let updated =
        store.call(|conn| Ok(conn.execute("UPDATE usage_requests SET started=started-172800000", [])?)).await.unwrap();
    assert_eq!(updated, 1);
    store.shutdown().await.unwrap();
    cfg.usage.retention_days = 1;
    let reopened = App::new(cfg, dir.0.join("config.yaml"));
    let store = reopened.usage.as_ref().unwrap();
    assert_eq!(store.requests(Default::default()).await.unwrap()["total"], 0);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn request_history_survives_downgrade_and_honors_deletions_by_an_older_release() {
    use crate::{
        ir::{Format, Usage},
        proxy::Tracker,
    };
    let dir = Directory::new();
    let cfg = config(&dir, "http://127.0.0.1:9", false);
    let path = dir.0.join("usage.sqlite3");
    let app = App::new(cfg, dir.0.join("config.yaml"));
    let mut tracker = Tracker::new(&app, Format::Claude, false, "http", "claude-opus-5-5");
    tracker.finish(503, &Usage::default(), None);
    app.usage.as_ref().unwrap().shutdown().await.unwrap();
    store::downgrade(&path).unwrap();
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        let count: u64 = c.query_row("SELECT count(*) FROM usage_requests", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 1);
        c.execute(
            "UPDATE usage_meta SET value=?1 WHERE key='purge_before_ms'",
            [(chrono::Utc::now().timestamp_millis() + 1).to_string()],
        )
        .unwrap();
    }
    let store = store::Store::open(&path, 8, 90, None).unwrap();
    assert_eq!(store.requests(Default::default()).await.unwrap()["total"], 0);
    store.shutdown().await.unwrap();
}
