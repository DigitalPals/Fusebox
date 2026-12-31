use super::*;
use crate::accounts::{Credential, OAuth};
use crate::config::{Config, KeyEntry};
use axum::body::{Body, Bytes};
use axum::routing::post;
use std::convert::Infallible;
use std::sync::atomic::Ordering;
use tokio::sync::{Notify, mpsc};

struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(router: axum::Router) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
    });
    Server { url, task }
}

fn app(base: &str, native: bool) -> Arc<App> {
    let key = KeyEntry { api_key: "loopback-only".into(), base_url: Some(base.into()), ..Default::default() };
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        codex_api_key: if native { vec![key.clone()] } else { vec![] },
        claude_api_key: if native { vec![] } else { vec![key] },
        ..Default::default()
    };
    let app = App::new(cfg, "/nonexistent/config.yaml".into());
    if native {
        *app.pool.all()[0].cred.write() = Credential::OAuth(OAuth {
            access_token: "loopback-only".into(),
            base_url: Some(base.into()),
            ..Default::default()
        });
        let account = &app.pool.all()[0];
        account.state.lock().credential_identity = account.cred.read().identity(account.provider);
    }
    app
}

async fn client(server: &Server) -> Upstream {
    tokio_tungstenite::connect_async(format!("{}/v1/responses", server.url.replace("http://", "ws://")))
        .await
        .unwrap()
        .0
}

async fn create(client: &mut Upstream, native: bool, input: &str) {
    client
        .send(tungstenite::Message::Text(
            json!({
                "type":"response.create", "model":if native {"gpt-6.1-sol"} else {"claude-sonnet-4-6"}, "input":input
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
}

async fn until_event(client: &mut Upstream, kind: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let message = client.next().await.unwrap().unwrap();
            if let tungstenite::Message::Text(text) = message {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["type"] == kind {
                    return value;
                }
            }
        }
    })
    .await
    .expect("expected downstream event")
}

async fn cancelled(app: &App, input: u64, cache: u64) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(log) = app.stats.recent.lock().front().cloned() {
                assert_eq!(log.status, 499);
                assert!(matches!(log.failure_kind, Some("downstream_disconnect" | "downstream_read_error")));
                assert_eq!(log.usage_completeness, if input > 0 { "partial" } else { "missing" });
                assert_eq!((log.input_tokens, log.cache_tokens), (input, cache));
                assert_eq!(app.stats.active.load(Ordering::Relaxed), 0);
                assert_eq!(app.pool.all()[0].state.lock().active_requests.load(Ordering::Relaxed), 0);
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("disconnected client must cancel a silent turn promptly");
}

#[tokio::test]
async fn downstream_disconnect_cancels_silent_native_generation() {
    for graceful in [true, false] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let disconnected = Arc::new(Notify::new());
        let observed = disconnected.clone();
        let (sent, created_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            socket.next().await.unwrap().unwrap();
            socket
                .send(tungstenite::Message::Text(
                    json!({
                        "type":"response.created", "response":{"id":"native-pending","status":"in_progress"}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            sent.send(()).unwrap();
            loop {
                match socket.next().await {
                    Some(Ok(tungstenite::Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
            observed.notify_one();
        });
        let _upstream = Server { url: base.clone(), task };
        let app = app(&base, true);
        let proxy = serve(crate::server::router(app.clone())).await;
        let mut socket = client(&proxy).await;
        create(&mut socket, true, "first").await;
        tokio::time::timeout(Duration::from_secs(3), created_rx).await.unwrap().unwrap();
        if graceful {
            socket.close(None).await.unwrap();
        }
        drop(socket);
        cancelled(&app, 0, 0).await;
        tokio::time::timeout(Duration::from_secs(2), disconnected.notified())
            .await
            .expect("the provider socket must be released on client cancellation");
    }
}

#[tokio::test]
async fn downstream_disconnect_cancels_http_generation_and_keeps_usage() {
    let upstream = serve(axum::Router::new().route("/v1/messages", post(|| async {
        let body = Body::from_stream(async_stream::stream! {
            for value in [
                json!({"type":"message_start","message":{"id":"msg_pending","usage":{"input_tokens":20,"cache_read_input_tokens":80}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
            ] {
                yield Ok::<_, Infallible>(Bytes::from(format!("data: {value}\n\n")));
            }
            std::future::pending::<()>().await;
        });
        ([("content-type", "text/event-stream")], body)
    }))).await;
    let app = app(&upstream.url, false);
    let proxy = serve(crate::server::router(app.clone())).await;
    let mut socket = client(&proxy).await;
    create(&mut socket, false, "first").await;
    until_event(&mut socket, "response.output_text.delta").await;
    socket.close(None).await.unwrap();
    drop(socket);
    cancelled(&app, 20, 80).await;
}

/// A turn still running on a socket when the time to finish runs out at shutdown is ended
/// by Fusebox, natively or over HTTP, and recorded as that with what it used.
#[tokio::test]
async fn turns_open_when_the_drain_runs_out_are_ended_and_recorded() {
    let stopped = |app: &Arc<App>, input: u64, cache: u64| {
        let app = app.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(log) = app.stats.recent.lock().front().cloned() {
                        assert_eq!((log.status, log.failure_kind), (499, Some("server_shutdown")));
                        assert_eq!(log.error.as_deref(), Some(crate::proxy::STOPPED));
                        assert_eq!((log.input_tokens, log.cache_tokens), (input, cache));
                        assert_eq!(app.stats.active.load(Ordering::Relaxed), 0);
                        return;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("a turn open at the cutoff must be recorded promptly");
        }
    };

    // Natively: the provider's socket is let go, too.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let released = Arc::new(Notify::new());
    let observed = released.clone();
    let (sent, created_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        socket.next().await.unwrap().unwrap();
        let created = json!({"type":"response.created", "response":{"id":"native-open","status":"in_progress"}});
        socket.send(tungstenite::Message::Text(created.to_string().into())).await.unwrap();
        sent.send(()).unwrap();
        loop {
            match socket.next().await {
                Some(Ok(tungstenite::Message::Close(_))) | Some(Err(_)) | None => break,
                _ => {}
            }
        }
        observed.notify_one();
    });
    let _upstream = Server { url: base.clone(), task };
    let app = app(&base, true);
    let proxy = serve(crate::server::router(app.clone())).await;
    let mut socket = client(&proxy).await;
    create(&mut socket, true, "first").await;
    tokio::time::timeout(Duration::from_secs(3), created_rx).await.unwrap().unwrap();
    app.cutoff.cancel();
    stopped(&app, 0, 0).await;
    tokio::time::timeout(Duration::from_secs(2), released.notified())
        .await
        .expect("the provider socket must be released at the cutoff");

    // Over HTTP, for a provider without a native socket.
    let upstream = serve(axum::Router::new().route("/v1/messages", post(|| async {
        let body = Body::from_stream(async_stream::stream! {
            for value in [
                json!({"type":"message_start","message":{"id":"msg_open","usage":{"input_tokens":20,"cache_read_input_tokens":80}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
            ] {
                yield Ok::<_, Infallible>(Bytes::from(format!("data: {value}\n\n")));
            }
            std::future::pending::<()>().await;
        });
        ([("content-type", "text/event-stream")], body)
    }))).await;
    let app = self::app(&upstream.url, false);
    let proxy = serve(crate::server::router(app.clone())).await;
    let mut socket = client(&proxy).await;
    create(&mut socket, false, "first").await;
    until_event(&mut socket, "response.output_text.delta").await;
    app.cutoff.cancel();
    stopped(&app, 20, 80).await;
}

#[tokio::test]
async fn pipelined_creates_wait_for_prior_completion_and_keep_their_order() {
    let released = Arc::new(Notify::new());
    let (calls, mut received) = mpsc::unbounded_channel();
    let upstream = serve(axum::Router::new().route("/v1/messages", post({
        let released = released.clone();
        move |axum::Json(body): axum::Json<Value>| {
            let released = released.clone();
            let calls = calls.clone();
            async move {
                let prompt = body["messages"][0]["content"][0]["text"].as_str().unwrap().to_string();
                calls.send(prompt.clone()).unwrap();
                let body = Body::from_stream(async_stream::stream! {
                    let start = json!({"type":"message_start","message":{"id":format!("msg_{prompt}"),"usage":{"input_tokens":1}}});
                    yield Ok::<_, Infallible>(Bytes::from(format!("data: {start}\n\n")));
                    if prompt == "first" { released.notified().await; }
                    let text = json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":prompt}});
                    yield Ok(Bytes::from(format!("data: {text}\n\n")));
                    let stop = json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}});
                    yield Ok(Bytes::from(format!("data: {stop}\n\ndata: {{\"type\":\"message_stop\"}}\n\n")));
                });
                ([("content-type", "text/event-stream")], body)
            }
        }
    }))).await;
    let app = app(&upstream.url, false);
    let proxy = serve(crate::server::router(app.clone())).await;
    let mut socket = client(&proxy).await;
    create(&mut socket, false, "first").await;
    assert_eq!(received.recv().await.unwrap(), "first");
    for prompt in ["second", "third"] {
        create(&mut socket, false, prompt).await;
    }
    assert!(tokio::time::timeout(Duration::from_millis(50), received.recv()).await.is_err());
    released.notify_one();
    for prompt in ["first", "second", "third"] {
        let completed = until_event(&mut socket, "response.completed").await;
        assert_eq!(completed["response"]["output"][0]["content"][0]["text"], prompt);
    }
    assert_eq!(received.recv().await.unwrap(), "second");
    assert_eq!(received.recv().await.unwrap(), "third");
}

#[tokio::test]
async fn downstream_write_deadline_releases_a_blocked_sink() {
    let (socket, _peer) = tokio::io::duplex(1);
    let mut sender =
        tokio_tungstenite::WebSocketStream::from_raw_socket(socket, tungstenite::protocol::Role::Client, None).await;
    let started = tokio::time::Instant::now();
    let downstream = crate::diagnostics::Downstream::default();
    assert!(
        crate::diagnostics::downstream_scope(
            downstream.clone(),
            client_write(sender.send(tungstenite::Message::Text("blocked response".into())))
        )
        .await
        .is_err()
    );
    assert_eq!(downstream.kind(), "downstream_write_timeout");
    assert!(started.elapsed() >= CLIENT_WRITE_TIMEOUT);
    assert!(started.elapsed() < CLIENT_WRITE_TIMEOUT + Duration::from_secs(2));
}

#[tokio::test]
async fn downstream_socket_error_is_distinct_from_write_timeout() {
    let downstream = crate::diagnostics::Downstream::default();
    assert!(
        crate::diagnostics::downstream_scope(
            downstream.clone(),
            client_write(async { Err::<(), _>("private socket error") })
        )
        .await
        .is_err()
    );
    assert_eq!(downstream.kind(), "downstream_write_error");
}

#[tokio::test]
async fn native_completion_reports_full_usage_without_durable_analytics() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        socket.next().await.unwrap().unwrap();
        socket.send(tungstenite::Message::Text(json!({
            "type":"response.completed", "response":{"id":"native-complete","status":"completed","output":[],
                "usage":{"input_tokens":12,"output_tokens":2,"input_tokens_details":{"cached_tokens":4,"cache_creation_tokens":0}}}
        }).to_string().into())).await.unwrap();
        while socket.next().await.is_some() {}
    });
    let _upstream = Server { url: base.clone(), task };
    let app = app(&base, true);
    assert!(app.usage.is_none());
    let proxy = serve(crate::server::router(app.clone())).await;
    let mut socket = client(&proxy).await;
    create(&mut socket, true, "first").await;
    until_event(&mut socket, "response.completed").await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(log) = app.stats.recent.lock().front().cloned() {
                assert_eq!(log.status, 200);
                assert_eq!(log.transport, "ws");
                assert_eq!(log.usage_completeness, "complete");
                assert_eq!(log.failure_kind, None);
                assert_eq!((log.input_tokens, log.output_tokens, log.cache_tokens), (8, 2, 4));
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn codex_interrupts_reach_the_running_native_response() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (seen_tx, mut seen) = mpsc::unbounded_channel::<Value>();
    let (sent, created_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        socket.next().await.unwrap().unwrap();
        socket
            .send(tungstenite::Message::Text(
                json!({"type":"response.created","response":{"id":"resp-int","status":"in_progress"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        sent.send(()).unwrap();
        // The response only ends once the interrupt arrives.
        let tungstenite::Message::Text(text) = socket.next().await.unwrap().unwrap() else { panic!() };
        seen_tx.send(serde_json::from_str(&text).unwrap()).unwrap();
        socket
            .send(tungstenite::Message::Text(
                json!({
                    "type":"response.completed", "response":{"id":"resp-int","status":"completed","output":[],
                        "usage":{"input_tokens":3,"output_tokens":0}}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        while socket.next().await.is_some() {}
    });
    let _upstream = Server { url: base.clone(), task };
    let app = app(&base, true);
    let proxy = serve(crate::server::router(app.clone())).await;
    let mut socket = client(&proxy).await;
    create(&mut socket, true, "long answer").await;
    tokio::time::timeout(Duration::from_secs(3), created_rx).await.unwrap().unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(50), socket.next()).await.is_err());
    let interrupt = json!({"type":"response.interrupt","response_id":"resp-int","mode":"discard_partial_items"});
    socket.send(tungstenite::Message::Text(interrupt.to_string().into())).await.unwrap();
    let events = turn_events(&mut socket).await;
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[1]["type"], "response.completed");
    assert_eq!(seen.recv().await.unwrap(), interrupt);
    // A late interrupt, after the response ended, is dropped rather than answered with an error.
    socket.send(tungstenite::Message::Text(interrupt.to_string().into())).await.unwrap();
    create(&mut socket, true, "next").await;
    let next = tokio::time::timeout(Duration::from_millis(500), socket.next()).await;
    if let Ok(Some(Ok(tungstenite::Message::Text(text)))) = next {
        assert!(!text.contains("unsupported message type"), "{text}");
    }
}

async fn client_with(server: &Server, headers: &[(&'static str, &str)]) -> Upstream {
    let url = format!("{}/v1/responses", server.url.replace("http://", "ws://"));
    let mut request = tungstenite::client::IntoClientRequest::into_client_request(url).unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

/// Every event of one turn, through its terminal event.
async fn turn_events(client: &mut Upstream) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut events = Vec::new();
        loop {
            let tungstenite::Message::Text(text) = client.next().await.unwrap().unwrap() else { continue };
            let value: Value = serde_json::from_str(&text).unwrap();
            let terminal = matches!(value["type"].as_str(), Some("response.completed" | "response.failed" | "error"));
            events.push(value);
            if terminal {
                return events;
            }
        }
    })
    .await
    .expect("the turn did not end")
}

/// Codex parses an `error` event with `code: Option<String>` and drops the event otherwise.
fn codex_reads(event: &Value) -> &str {
    assert_eq!(event["type"], "error", "{event}");
    assert!(event["status"].is_u64(), "{event}");
    event["error"]["code"].as_str().unwrap_or_else(|| panic!("Codex ignores this error event: {event}"))
}

#[derive(Default)]
struct Turns {
    /// Accounts whose socket received a turn, in order.
    websocket: parking_lot::Mutex<Vec<String>>,
    bodies: parking_lot::Mutex<Vec<Value>>,
    /// Accounts that served a turn over HTTP.
    http: parking_lot::Mutex<Vec<String>>,
}

fn bearer(headers: &axum::http::HeaderMap) -> String {
    headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_string()
}

/// A Codex upstream whose socket answers each turn with `frames`, and whose HTTP
/// endpoint completes it.
async fn codex_upstream(frames: Vec<Value>) -> (Server, Arc<Turns>) {
    let turns = Arc::new(Turns::default());
    let (ws_turns, http_turns) = (turns.clone(), turns.clone());
    let router = axum::Router::new().route(
        "/responses",
        axum::routing::get(move |headers: axum::http::HeaderMap, upgrade: axum::extract::ws::WebSocketUpgrade| {
            let (turns, frames) = (ws_turns.clone(), frames.clone());
            async move {
                upgrade.on_upgrade(move |mut socket| async move {
                    while let Some(Ok(message)) = socket.next().await {
                        let axum::extract::ws::Message::Text(text) = message else { continue };
                        turns.bodies.lock().push(serde_json::from_str(&text).unwrap());
                        turns.websocket.lock().push(bearer(&headers));
                        for frame in &frames {
                            let text = axum::extract::ws::Message::Text(frame.to_string().into());
                            if socket.send(text).await.is_err() {
                                return;
                            }
                        }
                    }
                })
            }
        })
        .post(move |headers: axum::http::HeaderMap| {
            let turns = http_turns.clone();
            async move {
                let account = bearer(&headers);
                turns.http.lock().push(account.clone());
                let events = [
                    json!({"type":"response.created","response":{"id":"resp-http","status":"in_progress"}}),
                    json!({"type":"response.output_text.delta","delta":account}),
                    json!({"type":"response.completed","response":{"id":"resp-http","status":"completed","output":[],
                        "usage":{"input_tokens":5,"output_tokens":1}}}),
                ];
                let body: String = events.iter().map(|v| format!("data: {v}\n\n")).collect();
                ([("content-type", "text/event-stream")], body)
            }
        }),
    );
    (serve(router).await, turns)
}

/// Codex subscriptions `a` and `b` on one upstream, both able to open native sockets.
fn codex_app(base: &str) -> Arc<App> {
    codex_app_with(base, |_| {})
}

/// [`codex_app`] with its configuration changed first.
fn codex_app_with(base: &str, change: impl FnOnce(&mut Config)) -> Arc<App> {
    let key = |name: &str| KeyEntry {
        api_key: name.into(),
        base_url: Some(base.into()),
        label: Some(name.into()),
        ..Default::default()
    };
    let mut cfg =
        Config { auth_dir: "/nonexistent".into(), codex_api_key: vec![key("a"), key("b")], ..Default::default() };
    change(&mut cfg);
    let app = App::new(cfg, "/nonexistent/config.yaml".into());
    for account in app.pool.all() {
        *account.cred.write() = Credential::OAuth(OAuth {
            access_token: account.label.clone(),
            base_url: Some(base.into()),
            ..Default::default()
        });
        account.state.lock().credential_identity = account.cred.read().identity(account.provider);
    }
    app
}

async fn fallback_attempts(app: &App) -> Vec<crate::state::RoutingAttempt> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(log) =
                app.stats.recent.lock().back().filter(|l| l.status == 200 && l.routing_attempts.len() > 1)
            {
                break log.routing_attempts.clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("HTTP fallback records both attempts")
}

#[tokio::test]
async fn rejected_socket_upgrade_keeps_its_status_beside_the_http_result() {
    let upstream = serve(axum::Router::new().route("/responses",
        axum::routing::get(|| async { axum::http::StatusCode::FORBIDDEN }).post(|| async {
            let frame = json!({"type":"response.completed","response":{"id":"resp-http","status":"completed","output":[],
                "usage":{"input_tokens":5,"output_tokens":1}}});
            ([("content-type", "text/event-stream")], format!("data: {frame}\n\n"))
        }))).await;
    let app = codex_app(&upstream.url);
    let proxy = serve(crate::server::router(app.clone())).await;
    let mut socket = client(&proxy).await;
    create(&mut socket, true, "question").await;
    assert_eq!(turn_events(&mut socket).await.last().unwrap()["type"], "response.completed");
    let attempts = fallback_attempts(&app).await;
    assert_eq!(attempts.len(), 2);
    assert_eq!(
        (attempts[0].transport, attempts[0].status, attempts[0].failure),
        (Some("ws"), Some(403), Some("upstream_connect"))
    );
    assert_eq!((attempts[1].transport, attempts[1].status), (Some("sse"), Some(200)));
    assert!(attempts.iter().all(|a| a.destination == Some("custom")));
    assert!(attempts.iter().all(|a| a.elapsed_ms.is_some()));
    assert_eq!(app.stats.recent.lock().back().unwrap().attempts, 1);
}

#[tokio::test]
async fn a_busy_first_frame_falls_back_to_http_but_never_after_output_or_on_a_bare_5xx() {
    let capacity = json!({"type":"error","status":429,"error":{"type":"server_error","code":"turn_rate_limit_exceeded",
        "message":"Codex is at capacity, please try again later"}});
    let rate_limit = json!({"type":"error","status":429,"error":{"code":"rate_limit_exceeded","message":"slow down"}});
    let created = json!({"type":"response.created","response":{"id":"resp-ws","status":"in_progress"}});
    let delta = json!({"type":"response.output_text.delta","delta":"partial"});
    let overloaded = json!({"type":"response.failed","response":{"id":"resp-ws","status":"failed",
        "error":{"code":"server_is_overloaded","message":"Codex is overloaded"}}});
    let server_error =
        json!({"type":"error","status":503,"error":{"code":"server_is_overloaded","message":"overloaded"}});
    let bare_5xx = json!({"type":"error","status":503,"error":{"message":"upstream hiccup"}});
    let rate_limits =
        json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":10.0,"window_minutes":300}}});
    for (name, frames, falls_back) in [
        ("capacity first", vec![capacity.clone()], true),
        ("rate limit first", vec![rate_limit.clone()], true),
        // A frame only Fusebox read reached no client: still nothing forwarded.
        ("capacity after a private frame", vec![rate_limits, capacity.clone()], true),
        ("capacity after output", vec![created.clone(), delta.clone(), capacity.clone()], false),
        ("rate limit after created", vec![created.clone(), rate_limit.clone()], true),
        ("rate limit after output", vec![created.clone(), delta, rate_limit], false),
        (
            "capacity after search",
            vec![
                created.clone(),
                json!({"type":"response.output_item.added",
            "item":{"type":"web_search_call","status":"in_progress"}}),
                capacity.clone(),
            ],
            false,
        ),
        ("capacity after unknown", vec![created.clone(), json!({"type":"response.future"}), capacity], false),
        ("bad request", vec![created, json!({"type":"error","status":400,"error":{"message":"bad input"}})], false),
        // An overload rejection as the very first frame ran nothing: HTTP takes the turn.
        ("overloaded response.failed first", vec![overloaded], true),
        ("overloaded error first", vec![server_error], true),
        // A bare 5xx is ambiguous: the turn may have run.
        ("bare 5xx first", vec![bare_5xx], false),
    ] {
        let (upstream, turns) = codex_upstream(frames.clone()).await;
        let app = codex_app(&upstream.url);
        let proxy = serve(crate::server::router(app.clone())).await;
        let mut socket = client(&proxy).await;
        create(&mut socket, true, "question").await;
        let events = turn_events(&mut socket).await;
        let websocket = turns.websocket.lock().clone();
        let http = turns.http.lock().clone();
        assert_eq!(websocket.len(), 1, "{name}");
        if falls_back {
            // The client sees one clean HTTP turn, never the upstream's error.
            let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
            assert_eq!(kinds, ["response.created", "response.output_text.delta", "response.completed"], "{name}");
            assert_eq!(http.len(), 1, "{name}");
            let attempts = fallback_attempts(&app).await;
            assert_eq!(attempts.len(), 2, "{name}");
            assert_eq!(attempts[0].transport, Some("ws"));
            assert!(attempts[0].status.is_some_and(|s| s >= 400));
            assert!(attempts.iter().all(|a| a.elapsed_ms.is_some()));
            if name.starts_with("capacity") || name.starts_with("overloaded") {
                assert_eq!(attempts[0].failure, Some("upstream_overloaded"), "{name}");
            }
            assert_eq!(attempts[1].transport, Some("sse"));
            assert_eq!(attempts[1].status, Some(200));
            assert!(attempts.iter().all(|a| a.destination == Some("custom")));
            if name.starts_with("rate limit") {
                assert_ne!(http[0], websocket[0], "{name}: a rate limit moves the turn to another account");
            }
        } else {
            assert!(http.is_empty(), "{name}: a turn that may have run, or was seen, is never replayed");
            let shown: Vec<_> = frames.iter().filter(|f| f["type"] != "codex.rate_limits").cloned().collect();
            assert_eq!(events, shown, "{name}");
        }
        let account = app.pool.all().into_iter().find(|a| a.label == websocket[0]).unwrap();
        let rate_limited = account.cooling_until("gpt-6.1-sol").is_some();
        assert_eq!(rate_limited, name.starts_with("rate limit"), "{name}: only a plain rate limit pauses the model");
    }
}

#[tokio::test]
async fn handshake_rejections_do_not_leak_the_failed_turn() {
    for refusal in [
        json!({"type":"response.failed","response":{"status":"failed","error":{"code":"server_is_overloaded"}}}),
        json!({"type":"error","status":503,"error":{"code":"server_is_overloaded"}}),
        json!({"type":"error","error":{"code":"turn_rate_limit_exceeded"}}),
        json!({"type":"error","error":{"code":"usage_limit_reached"}}),
        json!({"type":"error","error":{"code":"credit_balance_exhausted"}}),
        json!({"type":"error","error":{"code":"subscription_sharing_usage_limit_exceeded"}}),
        json!({"type":"error","status":401,"error":{"code":"invalid_api_key"}}),
        json!({"type":"error","status":503,"error":{"code":"auth_unavailable"}}),
        json!({"type":"response.incomplete","response":{"status":"incomplete","output":[],"usage":{"output_tokens":0}}}),
    ] {
        let frames = vec![
            json!({"type":"response.created","response":{"id":"rejected"}}),
            json!({"type":"response.in_progress","response":{"id":"rejected"}}),
            json!({"type":"response.metadata"}),
            json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":10.0,"window_minutes":300}}}),
            json!({"type":"response.output_item.added","item":{"type":"message","content":[{"type":"output_text","text":""}]}}),
            json!({"type":"response.output_item.added","item":{"type":"function_call","arguments":""}}),
            json!({"type":"response.content_part.added","part":{"type":"output_text","text":""}}),
            refusal.clone(),
        ];
        let (upstream, turns) = codex_upstream(frames).await;
        let app = codex_app(&upstream.url);
        let proxy = serve(crate::server::router(app.clone())).await;
        let mut socket = client_with(&proxy, &[("originator", "codex_cli_rs")]).await;
        create(&mut socket, true, "question").await;
        let events = turn_events(&mut socket).await;
        assert_eq!(events.len(), 3, "{refusal}: {events:?}");
        assert_eq!(events[0]["response"]["id"], "resp-http", "{refusal}");
        assert_eq!(events[2]["type"], "response.completed");
        let ws = turns.websocket.lock();
        let http = turns.http.lock();
        assert_eq!((ws.len(), http.len()), (1, 1));
        if !matches!(
            refusal["error"]["code"].as_str().or(refusal["response"]["error"]["code"].as_str()),
            Some("server_is_overloaded" | "turn_rate_limit_exceeded")
        ) {
            assert_ne!(ws[0], http[0], "{refusal}");
        }
    }
}

#[tokio::test]
async fn ws_search_replay_is_repaired_once_before_commit() {
    let created = json!({"type":"response.created","response":{"id":"search"}});
    let refusal = json!({"type":"error","status":502,"error":{"message":"Response protection is unavailable"}});
    let (upstream, turns) = codex_upstream(vec![created.clone(), refusal.clone()]).await;
    let proxy = serve(crate::server::router(codex_app(&upstream.url))).await;
    let mut socket = client(&proxy).await;
    let request = json!({"type":"response.create","model":"gpt-6.1-sol","input":[{"type":"web_search_call"}]});
    socket.send(tungstenite::Message::Text(request.to_string().into())).await.unwrap();
    assert_eq!(turn_events(&mut socket).await, [created, refusal]);
    let calls = turns.websocket.lock();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    let bodies = turns.bodies.lock();
    assert!(bodies[0].get("tools").is_none());
    assert_eq!(bodies[1]["tools"], json!([{"type":"web_search"}]));
    assert!(turns.http.lock().is_empty());
}

#[tokio::test]
async fn native_ws_warmup_flushes_created_and_completed_together() {
    let frames = vec![
        json!({"type":"response.created","response":{"id":"warm"}}),
        json!({"type":"response.completed","response":{"id":"warm","status":"completed","output":[]}}),
    ];
    let (upstream, turns) = codex_upstream(frames.clone()).await;
    let proxy = serve(crate::server::router(codex_app(&upstream.url))).await;
    let mut socket = client(&proxy).await;
    let request = json!({"type":"response.create","model":"gpt-6.1-sol","input":[],"generate":false});
    socket.send(tungstenite::Message::Text(request.to_string().into())).await.unwrap();
    assert_eq!(turn_events(&mut socket).await, frames);
    assert_eq!(turns.bodies.lock()[0]["generate"], false);
    assert!(turns.http.lock().is_empty());
}

#[tokio::test]
async fn handshake_limits_commit_before_a_late_refusal() {
    for mut frames in [
        vec![json!({"type":"keepalive"}); 48],
        vec![json!({"type":"response.created","padding":"x".repeat(1024 * 1024)})],
    ] {
        frames.push(json!({"type":"error","status":429,"error":{"code":"turn_rate_limit_exceeded"}}));
        let (upstream, turns) = codex_upstream(frames.clone()).await;
        let proxy = serve(crate::server::router(codex_app(&upstream.url))).await;
        let mut socket = client(&proxy).await;
        create(&mut socket, true, "question").await;
        assert_eq!(turn_events(&mut socket).await, frames);
        assert!(turns.http.lock().is_empty());
    }
}

#[test]
fn only_known_empty_announcements_can_be_replayed() {
    for item in [
        json!({"type":"function_call","arguments":"{"}),
        json!({"type":"custom_tool_call","input":"a"}),
        json!({"type":"reasoning","encrypted_content":"a"}),
        json!({"type":"message","content":[{"type":"output_audio"}]}),
        json!({"type":"message","content":[{"type":"output_text","text":"a"}]}),
        json!({"type":"web_search_call"}),
    ] {
        assert!(!bufferable(&json!({"type":"response.output_item.added","item":item}), "event"));
    }
    for kind in ["response.reasoning_text.delta", "response.function_call_arguments.delta", "unknown"] {
        assert!(!bufferable(&json!({"type":kind}), "event"));
    }
    assert!(bufferable(
        &json!({"type":"response.reasoning_summary_part.added","part":{"type":"summary_text","text":""}}),
        "event"
    ));
}

#[tokio::test]
async fn native_sockets_send_private_events_to_codex_clients_only() {
    let frames = vec![
        json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":40.0,"window_minutes":300,"reset_after_seconds":3600}}}),
        json!({"type":"response.metadata","metadata":{"buffer":true}}),
        json!({"type":"response.created","response":{"id":"resp-private","status":"in_progress"}}),
        json!({"type":"codex.response.metadata","headers":{"x-models-etag":"etag"}}),
        json!({"type":"response.output_text.delta","delta":"OK"}),
        json!({"type":"response.subscription_usage","subscription":{"tier":"t1","window":{"used_percent":3,"window_duration_mins":300,"resets_at":4102444800i64},"weekly":{"used_percent":1,"resets_at":4102444800i64}}}),
        json!({"type":"responsesapi.websocket_timing","elapsed_ms":3}),
        json!({"type":"response.completed","response":{"id":"resp-private","status":"completed","output":[],
            "usage":{"input_tokens":12,"output_tokens":2,"input_tokens_details":{"cached_tokens":4}}}}),
    ];
    let t3 = "T3 Code/0.164.0 (Mac OS 26.5.2; arm64) xterm-256color (T3 Code; 0.5.1)";
    for (headers, codex) in [
        (vec![("user-agent", "OpenAI/Python 2.3.0")], false),
        (vec![], false),
        (vec![("user-agent", t3), ("originator", "T3 Code")], true),
        (vec![("user-agent", crate::upstream::CODEX_USER_AGENT), ("originator", "codex-tui")], true),
    ] {
        let (upstream, _turns) = codex_upstream(frames.clone()).await;
        let app = codex_app(&upstream.url);
        let proxy = serve(crate::server::router(app.clone())).await;
        let mut socket = client_with(&proxy, &headers).await;
        create(&mut socket, true, "question").await;
        let events = turn_events(&mut socket).await;
        if codex {
            assert_eq!(events, frames, "{headers:?}");
        } else {
            let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
            assert_eq!(kinds, ["response.created", "response.output_text.delta", "response.completed"], "{headers:?}");
        }
        // Fusebox read the quota event either way, and recorded the usage.
        let account = app.pool.all().into_iter().find(|a| a.state.lock().quota.windows.len() == 1);
        assert!(account.is_some(), "{headers:?}: the quota event was not observed");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(log) = app.stats.recent.lock().front().cloned() {
                    assert_eq!(log.status, 200);
                    assert_eq!((log.input_tokens, log.output_tokens, log.cache_tokens), (8, 2, 4));
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn translated_and_refused_turns_send_error_events_codex_can_read() {
    let upstream = serve(axum::Router::new().route(
        "/v1/messages",
        post(|axum::Json(body): axum::Json<Value>| async move {
            let prompt = body["messages"][0]["content"][0]["text"].as_str().unwrap_or_default().to_string();
            let message = if prompt == "long" {
                "prompt is too long: 210000 tokens > 200000 maximum"
            } else {
                "messages: text content blocks must be non-empty"
            };
            let error = json!({"type":"error","error":{"type":"invalid_request_error","message":message}});
            (axum::http::StatusCode::BAD_REQUEST, axum::Json(error))
        }),
    ))
    .await;
    let app = app(&upstream.url, false);
    let mut cfg = (*app.cfg()).clone();
    cfg.named_clients = vec![crate::config::NamedClient {
        id: "socket".into(),
        label: "socket".into(),
        key: "fbx_socket".into(),
        requests_per_minute: Some(2),
        ..Default::default()
    }];
    app.set_config(cfg);
    let proxy = serve(crate::server::router(app.clone())).await;
    let mut socket = client_with(&proxy, &[("authorization", "Bearer fbx_socket")]).await;

    create(&mut socket, false, "long").await;
    let events = turn_events(&mut socket).await;
    assert_eq!(events.len(), 1);
    assert_eq!(codex_reads(&events[0]), "context_length_exceeded");
    assert_eq!(events[0]["status"], 400);
    assert!(events[0]["error"]["message"].as_str().unwrap().starts_with("prompt is too long"));

    create(&mut socket, false, "other").await;
    let events = turn_events(&mut socket).await;
    assert_eq!(codex_reads(&events[0]), "invalid_request_error");
    assert_eq!(events[0]["status"], 400);

    // The key's third turn this minute is refused before any upstream.
    create(&mut socket, false, "long").await;
    let events = turn_events(&mut socket).await;
    assert_eq!(codex_reads(&events[0]), "rate_limit_exceeded");
    assert_eq!(events[0]["status"], 429);
    assert!(events[0]["error"]["message"].as_str().unwrap().contains("requests a minute"));

    // Codes the body already names as strings are kept as they are.
    let body = json!({"error":{"message":"gone","code":"previous_response_not_found"}});
    let event: Value = serde_json::from_str(&error_event(400, &body)).unwrap();
    assert_eq!(codex_reads(&event), "previous_response_not_found");
    let event: Value =
        serde_json::from_str(&error_event(502, &json!({"error":{"message":"x","type":"upstream_error"}}))).unwrap();
    assert!(event["error"].get("code").is_none());
    let event: Value =
        serde_json::from_str(&error_event(401, &crate::formats::error_body(Format::Responses, 401, "no key"))).unwrap();
    assert_eq!(codex_reads(&event), "invalid_api_key");
}

/// With no other account to take it, a plain rate limit as the first frame reaches the
/// client as the provider sent it: falling back would only meet the pause it just set.
#[tokio::test]
async fn a_plain_rate_limit_on_the_only_account_reaches_the_client_as_sent() {
    let rate_limit = json!({"type":"error","status":429,"error":{"code":"rate_limit_exceeded","message":"slow down"}});
    let (upstream, turns) = codex_upstream(vec![rate_limit.clone()]).await;
    let app = codex_app(&upstream.url);
    let only = app.pool.all().into_iter().find(|a| a.label == "a").unwrap();
    for account in app.pool.all().into_iter().filter(|a| a.id != only.id) {
        account.state.lock().disabled = true;
    }
    let proxy = serve(crate::server::router(app.clone())).await;
    let mut socket = client(&proxy).await;
    create(&mut socket, true, "question").await;
    let events = turn_events(&mut socket).await;
    assert_eq!(events, [rate_limit]);
    assert!(turns.http.lock().is_empty(), "no HTTP turn");
    assert!(only.cooling_until("gpt-6.1-sol").is_some(), "the rate limit still pauses the model");
}

/// A socket has no response headers, so a wait for the client goes in the error event's
/// own `headers`, where Codex reads it; the private marker never reaches the client.
#[test]
fn error_events_carry_a_wait_in_their_headers() {
    let body = json!({"error":{"message":"all accounts are rate limited","code":429},"__fusebox_retry_after":30});
    let event: Value = serde_json::from_str(&error_event(429, &body)).unwrap();
    assert_eq!(event["headers"]["retry-after"], "30");
    assert_eq!(event["error"]["code"], "rate_limit_exceeded");
    assert!(!event.to_string().contains("__fusebox"), "{event}");
    let plain: Value = serde_json::from_str(&error_event(400, &json!({"error":{"message":"bad"}}))).unwrap();
    assert!(plain.get("headers").is_none(), "{plain}");
}

/// A 401 after output, on an account whose refresh token was refused for good, puts it
/// out until a sign-in, as over HTTP; a cooldown would only hide that it needs one.
#[tokio::test]
async fn a_refused_token_after_output_puts_a_held_account_out_rather_than_cooling_it() {
    let created = json!({"type":"response.created","response":{"id":"resp-ws","status":"in_progress"}});
    let refused = json!({"type":"error","status":401,"error":{"code":"invalid_api_key","message":"token revoked"}});
    let (upstream, _turns) =
        codex_upstream(vec![created, json!({"type":"response.output_text.delta","delta":"partial"}), refused]).await;
    let app = codex_app(&upstream.url);
    for account in app.pool.all() {
        account.state.lock().refresh_hold = Some(crate::accounts::RefreshHold::new("", "invalid_grant".into()));
        assert!(!account.held_out(), "it serves while its access token lasts");
    }
    let proxy = serve(crate::server::router(app.clone())).await;
    let mut socket = client(&proxy).await;
    create(&mut socket, true, "question").await;
    let events = turn_events(&mut socket).await;
    assert_eq!(events.last().unwrap()["status"], 401, "{events:?}");
    let refused = app.pool.all().into_iter().find(|a| a.held_out()).expect("the refusing account is out");
    assert!(refused.state.lock().cooldowns.is_empty(), "no cooldown hides the sign-in");
}

fn warmup_request() -> tungstenite::Message {
    tungstenite::Message::Text(
        json!({"type":"response.create","model":"gpt-6.1-sol","input":[],"generate":false}).to_string().into(),
    )
}

/// A refused warmup (`generate: false`) reaches the client as refused: HTTP could only
/// run it as inference, whatever would have moved a real turn there.
#[tokio::test]
async fn a_refused_warmup_never_becomes_an_http_inference_call() {
    for refusal in [
        json!({"type":"error","status":429,"error":{"type":"server_error","code":"turn_rate_limit_exceeded",
            "message":"Codex is at capacity, please try again later"}}),
        json!({"type":"error","status":429,"error":{"code":"rate_limit_exceeded","message":"slow down"}}),
        json!({"type":"error","status":503,"error":{"code":"server_is_overloaded","message":"overloaded"}}),
        json!({"type":"error","status":403,"error":{"code":"unsupported_country_region_territory",
            "message":"Country, region, or territory not supported"}}),
    ] {
        let (upstream, turns) = codex_upstream(vec![refusal.clone()]).await;
        let proxy = serve(crate::server::router(codex_app(&upstream.url))).await;
        let mut socket = client(&proxy).await;
        socket.send(warmup_request()).await.unwrap();
        assert_eq!(turn_events(&mut socket).await, std::slice::from_ref(&refusal));
        assert_eq!(turns.websocket.lock().len(), 1, "{refusal}");
        assert!(turns.http.lock().is_empty(), "{refusal}: no HTTP inference call");
    }
}

/// Even when `codex-websockets` is disabled, a `generate: false` warmup must never fall
/// through to HTTP, which drops `generate` and runs paid inference.
#[tokio::test]
async fn a_warmup_is_refused_when_codex_websockets_is_disabled() {
    let (upstream, turns) = codex_upstream(vec![]).await;
    let app = codex_app_with(&upstream.url, |cfg| cfg.codex_websockets = false);
    let proxy = serve(crate::server::router(app)).await;
    let mut socket = client(&proxy).await;
    socket.send(warmup_request()).await.unwrap();
    let events = turn_events(&mut socket).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["status"], 503, "{events:?}");
    assert_eq!(events[0]["error"]["code"], "websocket_warmup_unavailable", "{events:?}");
    assert!(turns.websocket.lock().is_empty(), "native websocket is disabled");
    assert!(turns.http.lock().is_empty(), "warmup must never run over HTTP");
}

/// A 401, or a 403 a new token may fix, before anything reached the client is renewed
/// and moved on as over HTTP. A 403 no token fixes (region, plan, terms) cools the account
/// for longer and moves the turn too.
#[tokio::test]
async fn an_uncommitted_401_or_403_on_a_socket_moves_the_turn() {
    let created = json!({"type":"response.created","response":{"id":"resp-ws","status":"in_progress"}});
    let refused = |status: u16, code: &str, message: &str| json!({"type":"error","status":status,"error":{"code":code,"message":message}});
    for (name, refusal, for_good) in [
        ("401", refused(401, "invalid_api_key", "token revoked"), false),
        ("403", refused(403, "token_invalidated", "Your authentication token has been invalidated"), false),
        (
            "403 for good",
            refused(403, "unsupported_country_region_territory", "Country, region, or territory not supported"),
            true,
        ),
    ] {
        let (upstream, turns) = codex_upstream(vec![created.clone(), refusal]).await;
        let app = codex_app(&upstream.url);
        let proxy = serve(crate::server::router(app.clone())).await;
        let mut socket = client(&proxy).await;
        create(&mut socket, true, "question").await;
        let events = turn_events(&mut socket).await;
        let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            ["response.created", "response.output_text.delta", "response.completed"],
            "{name}: {events:?}"
        );
        let (websocket, http) = (turns.websocket.lock().clone(), turns.http.lock().clone());
        assert_eq!((websocket.len(), http.len()), (1, 1), "{name}");
        assert_ne!(websocket[0], http[0], "{name}: the turn moved to the other account");
        let refusing = app.pool.all().into_iter().find(|a| a.label == websocket[0]).unwrap();
        let until = refusing.cooling_until("gpt-6.1-sol").expect("the refusing account sits out");
        let long = until > chrono::Utc::now() + chrono::Duration::minutes(5);
        assert_eq!(long, for_good, "{name}: only a 403 no token fixes cools it for minutes");
    }
}

/// `session-affinity-rebind-on: never` keeps a socket turn on its account: the account's
/// own refusal reaches the client, never another account's answer or a generic error.
#[tokio::test]
async fn never_rebind_keeps_a_socket_turn_on_its_account_with_the_real_error() {
    for refusal in [
        json!({"type":"error","status":429,"error":{"code":"rate_limit_exceeded","message":"slow down"}}),
        json!({"type":"error","status":503,"error":{"code":"server_is_overloaded","message":"overloaded"}}),
        json!({"type":"error","status":403,"error":{"code":"unsupported_country_region_territory",
            "message":"Country, region, or territory not supported"}}),
    ] {
        let (upstream, turns) = codex_upstream(vec![refusal.clone()]).await;
        let app = codex_app_with(&upstream.url, |cfg| {
            cfg.session_affinity_rebind_on = crate::config::RebindOn::Never;
        });
        let proxy = serve(crate::server::router(app)).await;
        let mut socket = client(&proxy).await;
        create(&mut socket, true, "question").await;
        assert_eq!(turn_events(&mut socket).await, std::slice::from_ref(&refusal));
        assert!(turns.http.lock().is_empty(), "{refusal}: the turn never left its account");
    }
}

/// Frames held for the handshake go out by the pre-output deadline, and that deadline
/// still holds after them: a stall after `response.created` ends the turn then, not after
/// the ten-minute read timeout.
#[tokio::test]
async fn a_stall_after_held_frames_still_ends_at_the_pre_output_deadline() {
    let created = json!({"type":"response.created","response":{"id":"resp-ws","status":"in_progress"}});
    let (upstream, turns) = codex_upstream(vec![created.clone()]).await;
    let app = codex_app_with(&upstream.url, |cfg| cfg.stream_limits.pre_output_timeout_seconds = 1);
    let proxy = serve(crate::server::router(app)).await;
    let mut socket = client(&proxy).await;
    let started = std::time::Instant::now();
    create(&mut socket, true, "question").await;
    let events = turn_events(&mut socket).await;
    assert_eq!(events[0], created);
    assert_eq!(events.last().unwrap()["type"], "error", "{events:?}");
    assert!(started.elapsed() < Duration::from_secs(4), "ended after {:?}", started.elapsed());
    assert!(turns.http.lock().is_empty(), "a turn the client saw start is never replayed");
}

/// A session's account with every request slot taken: the turn waits no longer than its
/// pre-output deadline, moves to an account with a free slot when its policy lets it, and
/// otherwise answers 429 without naming the account.
#[tokio::test]
async fn a_full_account_moves_a_socket_turn_or_answers_429_by_the_deadline() {
    let frames = vec![
        json!({"type":"response.created","response":{"id":"resp-ws","status":"in_progress"}}),
        json!({"type":"response.output_text.delta","delta":"ws"}),
        json!({"type":"response.completed","response":{"id":"resp-ws","status":"completed","output":[],
            "usage":{"input_tokens":5,"output_tokens":1}}}),
    ];
    for (name, never, other_free) in [("moves", false, true), ("never", true, true), ("alone", false, false)] {
        let (upstream, turns) = codex_upstream(frames.clone()).await;
        let app = codex_app_with(&upstream.url, |cfg| {
            cfg.max_concurrent_per_account = 1;
            cfg.account_concurrency_wait_seconds = 30;
            cfg.stream_limits.pre_output_timeout_seconds = 1;
            if never {
                cfg.session_affinity_rebind_on = crate::config::RebindOn::Never;
            }
        });
        let proxy = serve(crate::server::router(app.clone())).await;
        let mut socket = client(&proxy).await;
        create(&mut socket, true, "first").await;
        assert_eq!(turn_events(&mut socket).await.last().unwrap()["type"], "response.completed");
        let bound = turns.websocket.lock()[0].clone();
        let account = app.pool.all().into_iter().find(|a| a.label == bound).unwrap();
        if !other_free {
            for other in app.pool.all().into_iter().filter(|a| a.id != account.id) {
                other.state.lock().disabled = true;
            }
        }
        // Another request holds the session's account's only slot.
        let held = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(slot) = account.concurrency().try_acquire(1) {
                    return slot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first turn gives its slot back");
        let started = std::time::Instant::now();
        create(&mut socket, true, "second").await;
        let events = turn_events(&mut socket).await;
        assert!(started.elapsed() < Duration::from_secs(4), "{name}: waited {:?}", started.elapsed());
        let http = turns.http.lock().clone();
        if name == "moves" {
            assert_eq!(events.last().unwrap()["type"], "response.completed", "{name}: {events:?}");
            assert_eq!(http.len(), 1, "{name}");
            assert_ne!(http[0], bound, "{name}: the turn went to the account with a free slot");
            let attempts = fallback_attempts(&app).await;
            assert_eq!(attempts.len(), 2);
            assert_eq!(attempts[0].account, bound);
            assert_eq!((attempts[0].status, attempts[0].failure), (Some(429), Some("account_busy")));
            assert_eq!((attempts[0].destination, attempts[0].transport), (None, None));
            assert_eq!(attempts[1].account, http[0]);
            assert_eq!((attempts[1].transport, attempts[1].status), (Some("sse"), Some(200)));
        } else {
            let last = events.last().unwrap();
            assert_eq!((last["type"].as_str(), last["status"].as_u64()), (Some("error"), Some(429)), "{name}: {last}");
            assert_eq!(
                last["error"]["message"],
                "the selected account is busy: 1 requests are already in flight on it, and none finished in time",
                "{name}"
            );
            assert!(http.is_empty(), "{name}");
            let recent = app.stats.recent.lock();
            let log = recent.back().unwrap();
            assert_eq!(log.status, 429);
            assert_eq!(log.provider, Provider::Codex.as_str());
            assert_eq!(log.unavailable.as_ref().unwrap().counts["busy"], 1);
            assert_eq!(log.routing_attempts[0].failure, Some("account_busy"));
            assert!(log.routing_attempts[0].elapsed_ms.is_some());
        }
        assert_eq!(turns.websocket.lock().len(), 1, "{name}: the full account took no second turn");
        drop(held);
    }
}

#[tokio::test]
async fn a_native_turn_cannot_restore_a_pause_cleared_after_it_started() {
    // A real permission block still applies even across a pause reset.
    for (status, reset, paused) in [(429, true, false), (429, false, true), (403, true, true)] {
        let release = Arc::new(Notify::new());
        let resume = release.clone();
        let upstream = serve(axum::Router::new().route(
            "/responses",
            axum::routing::get(move |upgrade: axum::extract::ws::WebSocketUpgrade| async move {
                upgrade.on_upgrade(move |mut socket| async move {
                    socket.next().await.unwrap().unwrap();
                    let delta = json!({"type":"response.output_text.delta","delta":"start"});
                    socket.send(axum::extract::ws::Message::Text(delta.to_string().into())).await.unwrap();
                    resume.notified().await;
                    let error = if status == 403 {
                        json!({"code":"permission_denied","message":"not available in your region"})
                    } else {
                        json!({"code":"usage_limit_reached","message":"usage limit reached"})
                    };
                    let frame = json!({"type":"error","status":status,"error":error});
                    socket.send(axum::extract::ws::Message::Text(frame.to_string().into())).await.unwrap();
                })
            }),
        ))
        .await;
        let app = app(&upstream.url, true);
        let account = app.pool.all()[0].clone();
        let proxy = serve(crate::server::router(app.clone())).await;
        let mut socket = client(&proxy).await;
        create(&mut socket, true, "question").await;
        until_event(&mut socket, "response.output_text.delta").await;
        if reset {
            account.state.lock().end_pause();
        }
        release.notify_one();
        assert_eq!(until_event(&mut socket, "error").await["status"], status);
        assert_eq!(account.cooling_until("gpt-6.1-sol").is_some(), paused, "{status} reset={reset}");
    }
}

#[tokio::test]
async fn public_socket_numbers_restart_for_each_turn_and_include_the_terminal_frame() {
    let frames = vec![
        json!({"type":"response.created","sequence_number":0,"response":{"id":"resp-num","status":"in_progress"}}),
        json!({"type":"response.output_text.delta","sequence_number":1,"delta":"a"}),
        json!({"type":"response.metadata","sequence_number":2}),
        json!({"type":"responsesapi.websocket_timing"}),
        json!({"type":"response.output_text.delta","sequence_number":3,"delta":"b"}),
        json!({"type":"response.completed","sequence_number":4,"response":{"id":"resp-num","status":"completed","output":[]}}),
    ];
    let (upstream, _) = codex_upstream(frames.clone()).await;
    let proxy = serve(crate::server::router(codex_app(&upstream.url))).await;
    let mut socket = client(&proxy).await;
    for input in ["one", "two"] {
        create(&mut socket, true, input).await;
        let events = turn_events(&mut socket).await;
        assert_eq!(events.iter().map(|e| e["sequence_number"].as_u64().unwrap()).collect::<Vec<_>>(), [0, 1, 2, 3]);
        assert_eq!(events[2]["delta"], "b");
    }
    let mut native = client_with(&proxy, &[("originator", "T3 Code")]).await;
    create(&mut native, true, "native").await;
    assert_eq!(turn_events(&mut native).await, frames);
}
