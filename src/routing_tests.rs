//! Exercise actual HTTP and WebSocket routes against token-free local providers.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use axum::Json;
use axum::extract::{
    State,
    ws::{Message, WebSocketUpgrade},
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

use crate::config::{Config, KeyEntry, Routing};
use crate::state::{App, RequestLog};

#[derive(Default)]
struct Mock {
    mode: AtomicU8,
    /// Upcoming calls on account a that meet OpenAI's capacity shortage.
    capacity: Mutex<u64>,
    sequence: AtomicU64,
    calls: Mutex<Vec<(String, Value, &'static str)>>,
    headers: Mutex<Vec<(String, HeaderMap, &'static str)>>,
    ws_connections: AtomicU64,
    ws_mode: Mutex<WsMode>,
    ws_rich_output: AtomicBool,
    ws_control: Mutex<Option<WsControl>>,
}

#[derive(Clone, Copy, Default)]
enum WsMode {
    #[default]
    Normal,
    Partial,
    DropOnHandshake,
}

enum WsCommand {
    Ping(Vec<u8>),
    Data(Value),
    Flood,
    Close,
    Drop,
}

#[derive(Debug, PartialEq)]
enum WsObservation {
    Pong(Vec<u8>),
    Closed,
    Dropped,
    Flooding,
}

struct WsControl {
    commands: tokio::sync::mpsc::UnboundedReceiver<WsCommand>,
    observations: tokio::sync::mpsc::UnboundedSender<WsObservation>,
}

struct WsPeer {
    commands: tokio::sync::mpsc::UnboundedSender<WsCommand>,
    observations: tokio::sync::mpsc::UnboundedReceiver<WsObservation>,
}

impl WsPeer {
    async fn observe(&mut self) -> WsObservation {
        tokio::time::timeout(std::time::Duration::from_secs(3), self.observations.recv())
            .await
            .expect("proxy did not service the idle upstream websocket")
            .expect("mock upstream disconnected before the expected observation")
    }
}

fn account(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .or_else(|| headers.get("x-api-key"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .trim_start_matches("Bearer ")
        .into()
}

fn completed(mock: &Mock, account: &str, body: &Value) -> Value {
    json!({"id":format!("resp_{}", mock.sequence.fetch_add(1, Ordering::Relaxed)), "object":"response", "status":"completed", "model":body["model"], "output":[{"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":account}]}], "usage":{"input_tokens":100, "input_tokens_details":{"cached_tokens":80}, "output_tokens":1}})
}

fn events(response: &Value, omit_output: bool) -> Vec<Value> {
    let mut terminal = response.clone();
    if omit_output {
        terminal["output"] = json!([]);
    }
    vec![
        json!({"type":"response.created", "response":{"id":response["id"], "model":response["model"]}}),
        json!({"type":"response.output_text.delta", "delta":response["output"][0]["content"][0]["text"], "output_index":0, "content_index":0}),
        json!({"type":"response.completed", "response":terminal}),
    ]
}

fn late_quota_events() -> [Value; 2] {
    [
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"partial"}),
        json!({"type":"response.failed","response":{"status":"failed","error":{
            "type":"usage_limit_reached","message":"quota exceeded","resets_in_seconds":3600
        }}}),
    ]
}

fn rich_events(response: &mut Value) -> Vec<Value> {
    let message = response["output"][0].clone();
    response["output"] = json!([
        {"id":"reasoning_local", "type":"reasoning", "summary":[{"type":"summary_text", "text":"tool planning"}], "encrypted_content":"local-encrypted-reasoning"},
        {"id":"tool_local", "type":"function_call", "call_id":"call_local", "name":"lookup", "arguments":"{\"query\":\"local\"}"},
        message
    ]);
    let mut out = vec![json!({"type":"response.created", "response":{"id":response["id"], "model":response["model"]}})];
    for (index, item) in response["output"].as_array().unwrap().iter().enumerate() {
        out.push(json!({"type":"response.output_item.added", "output_index":index, "item":item}));
        if item["type"] == "reasoning" {
            out.push(
                json!({"type":"response.reasoning_summary_text.delta", "output_index":index, "delta":"tool planning"}),
            );
        }
        out.push(json!({"type":"response.output_item.done", "output_index":index, "item":item}));
    }
    let mut terminal = response.clone();
    // The proxy must rebuild the history from the streamed tool and reasoning items.
    terminal["output"] = json!([]);
    out.push(json!({"type":"response.completed", "response":terminal}));
    out
}

async fn mock_http(State(mock): State<Arc<Mock>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let account = account(&headers);
    mock.headers.lock().push((account.clone(), headers.clone(), "http"));
    mock.calls.lock().push((account.clone(), body.clone(), "http"));
    let mode = mock.mode.load(Ordering::Relaxed);
    let at_capacity = account == "a" && {
        let mut left = mock.capacity.lock();
        let met = *left > 0;
        *left = left.saturating_sub(1);
        met
    };
    if at_capacity {
        let error = json!({"error":{"type":"server_error", "message":"Codex is at capacity, please try again later"}});
        return (StatusCode::TOO_MANY_REQUESTS, Json(error)).into_response();
    }
    if mode == 7 && account != "a" && mock.calls.lock().iter().filter(|(a, _, _)| a == &account).count() == 1 {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":{"message":"temporary detour overload"}})))
            .into_response();
    }
    if account == "a" && ((1..=3).contains(&mode) || mode == 6 || mode == 8) {
        let (status, code) = match mode {
            1 => (429, "usage_limit_reached"),
            2 => (429, "rate_limit_exceeded"),
            6 => (401, "invalid_api_key"),
            8 => (529, "overloaded_error"),
            _ => (503, "server_is_overloaded"),
        };
        return (
            StatusCode::from_u16(status).unwrap(),
            [("retry-after", "120")],
            Json(json!({"error":{"code":code, "message":"mock error", "resets_in_seconds":3600}})),
        )
            .into_response();
    }
    if account == "a" && mode == 4 {
        let event = json!({"type":"response.failed", "response":{"error":{"code":"usage_limit_reached", "message":"mock error"}}});
        return ([("content-type", "text/event-stream")], format!("data: {event}\n\n")).into_response();
    }
    if account == "a" && mode == 9 {
        let event = json!({"type":"response.failed", "response":{"error":{"code":"server_is_overloaded", "message":"mock overloaded"}}});
        return ([("content-type", "text/event-stream")], format!("data: {event}\n\n")).into_response();
    }
    if body["messages"].is_array() {
        return Json(json!({"id":"message", "type":"message", "role":"assistant", "model":body["model"], "content":[{"type":"text", "text":account}], "stop_reason":"end_turn", "usage":{"input_tokens":100,"output_tokens":1}})).into_response();
    }
    let response = completed(&mock, &account, &body);
    let mut out = if body["stream"] == true {
        let sse: String = events(&response, true).into_iter().map(|v| format!("data: {v}\n\n")).collect();
        ([("content-type", "text/event-stream")], sse).into_response()
    } else {
        Json(response).into_response()
    };
    if account == "a" && mode == 5 {
        for (k, v) in [
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-reset-after-seconds", "3600"),
        ] {
            out.headers_mut().insert(k, v.parse().unwrap());
        }
    }
    out
}

async fn mock_chat(State(mock): State<Arc<Mock>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let account = account(&headers);
    mock.headers.lock().push((account.clone(), headers.clone(), "chat"));
    mock.calls.lock().push((account.clone(), body.clone(), "chat"));
    Json(json!({
        "id":"chat-response", "object":"chat.completion", "model":body["model"],
        "choices":[{"index":0,"message":{"role":"assistant","content":account},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":100,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":80}}
    }))
    .into_response()
}

async fn mock_ws(State(mock): State<Arc<Mock>>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    let account = account(&headers);
    mock.headers.lock().push((account.clone(), headers.clone(), "ws"));
    upgrade.on_upgrade(move |socket| async move {
        mock.ws_connections.fetch_add(1, Ordering::Relaxed);
        if matches!(*mock.ws_mode.lock(), WsMode::DropOnHandshake) {
            return;
        }
        let (mut tx, mut rx) = socket.split();
        let mut control = mock.ws_control.lock().take();
        let mut known = std::collections::HashSet::<String>::new();
        let mut flooding = false;
        let mut flood_announced = false;
        loop {
            let message = tokio::select! {
                // The provider must still read and answer requests while sending idle frames.
                biased;
                message = rx.next() => message,
                command = async {
                    match &mut control {
                        Some(control) => control.commands.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match command {
                        Some(WsCommand::Ping(data)) => {
                            if tx.send(Message::Ping(data.into())).await.is_err() { return; }
                        }
                        Some(WsCommand::Data(value)) => {
                            if tx.send(Message::Text(value.to_string().into())).await.is_err() { return; }
                        }
                        Some(WsCommand::Flood) => flooding = true,
                        Some(WsCommand::Close) => {
                            if tx.send(Message::Close(None)).await.is_err() { return; }
                        }
                        Some(WsCommand::Drop) => {
                            drop(tx);
                            drop(rx);
                            let _ = control.as_ref().unwrap().observations.send(WsObservation::Dropped);
                            return;
                        }
                        None => control = None,
                    }
                    continue;
                }
                result = async {
                    for _ in 0..64 {
                        tx.feed(Message::Pong(vec![0; 16].into())).await?;
                    }
                    tx.flush().await
                }, if flooding => {
                    if result.is_err() { return; }
                    if !flood_announced {
                        let _ = control.as_ref().unwrap().observations.send(WsObservation::Flooding);
                        flood_announced = true;
                    }
                    continue;
                }
            };
            let text = match message {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Pong(data))) => {
                    if let Some(control) = &control {
                        let _ = control.observations.send(WsObservation::Pong(data.to_vec()));
                    }
                    continue;
                }
                Some(Ok(Message::Close(_))) => {
                    let _ = tx.flush().await;
                    if let Some(control) = &control {
                        let _ = control.observations.send(WsObservation::Closed);
                    }
                    return;
                }
                Some(Ok(_)) => continue,
                _ => {
                    if let Some(control) = &control {
                        let _ = control.observations.send(WsObservation::Dropped);
                    }
                    return;
                }
            };
            let body: Value = serde_json::from_str(&text).unwrap();
            mock.calls.lock().push((account.clone(), body.clone(), "ws"));
            if mock.mode.load(Ordering::Relaxed) == 10 {
                for mut event in late_quota_events() {
                    if event["type"] == "response.failed" {
                        event["headers"] = json!({"Retry-After":"3600","x-other":"keep"});
                    }
                    if tx.send(Message::Text(event.to_string().into())).await.is_err() { return; }
                }
                continue;
            }
            if account == "a" && mock.mode.load(Ordering::Relaxed) == 6 {
                for event in [
                    json!({"type":"response.created","response":{"id":"stale"}}),
                    json!({"type":"response.in_progress","response":{"id":"stale"}}),
                    json!({"type":"error","status":401,"error":{"code":"invalid_api_key"}}),
                ] {
                    if tx.send(Message::Text(event.to_string().into())).await.is_err() { return; }
                }
                continue;
            }
            if account == "a" && mock.mode.load(Ordering::Relaxed) == 1 {
                let error = json!({"type":"error", "status":429, "error":{"code":"usage_limit_reached", "message":"mock error", "resets_in_seconds":3600}});
                if tx.send(Message::Text(error.to_string().into())).await.is_err() { break; }
                continue;
            }
            if let Some(prev) = body["previous_response_id"].as_str() && !known.contains(prev) {
                let error = json!({"type":"error", "status":400, "error":{"code":"previous_response_not_found", "message":"unknown on this socket"}});
                if tx.send(Message::Text(error.to_string().into())).await.is_err() { break; }
                continue;
            }
            let mut response = completed(&mock, &account, &body);
            known.insert(response["id"].as_str().unwrap().to_string());
            let mut output = if mock.ws_rich_output.load(Ordering::Relaxed) {
                rich_events(&mut response)
            } else {
                events(&response, true)
            };
            let partial = matches!(*mock.ws_mode.lock(), WsMode::Partial);
            if partial {
                output.truncate(2);
            }
            for event in output {
                if tx.send(Message::Text(event.to_string().into())).await.is_err() { return; }
            }
            if partial {
                return;
            }
        }
    }).into_response()
}

pub(crate) struct Server {
    pub(crate) url: String,
    task: tokio::task::JoinHandle<()>,
}

pub(crate) async fn serve(router: axum::Router) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
    });
    Server { url, task }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Fixture {
    directory: PathBuf,
    cfg: Config,
    app: Arc<App>,
    proxy: Server,
    provider: Server,
    mock: Arc<Mock>,
}

impl Fixture {
    fn control_ws(&self) -> WsPeer {
        let (commands, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (observation_tx, observations) = tokio::sync::mpsc::unbounded_channel();
        *self.mock.ws_control.lock() = Some(WsControl { commands: command_rx, observations: observation_tx });
        WsPeer { commands, observations }
    }

    async fn new(routing: Routing, native: bool) -> Self {
        let mock = Arc::new(Mock::default());
        let provider = serve(
            axum::Router::new()
                .route("/v1/responses", post(mock_http).get(mock_ws))
                .route("/v1/responses/compact", post(mock_http))
                .route("/v1/messages", post(mock_http))
                .route("/v1/chat/completions", post(mock_chat))
                .layer(axum::extract::DefaultBodyLimit::disable())
                .with_state(mock.clone()),
        )
        .await;
        let directory = std::env::temp_dir().join(format!("fusebox-routing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut cfg = Config {
            auth_dir: directory.to_string_lossy().into(),
            api_keys: vec!["client-one".into(), "client-two".into()],
            routing,
            codex_websockets: native,
            ..Default::default()
        };
        if native {
            for account in ["a", "b"] {
                std::fs::write(directory.join(format!("{account}.json")), json!({"type":"codex", "access_token":account, "email":account, "base_url":format!("{}/v1", provider.url)}).to_string()).unwrap();
            }
        } else {
            cfg.codex_api_key = ["a", "b"]
                .map(|account| KeyEntry {
                    api_key: account.into(),
                    base_url: Some(format!("{}/v1", provider.url)),
                    label: Some(account.into()),
                    ..Default::default()
                })
                .to_vec();
        }
        let app = App::new(cfg.clone(), directory.join("config.yaml"));
        let proxy = serve(crate::server::router(app.clone())).await;
        Self { directory, cfg, app, proxy, provider, mock }
    }

    async fn request(&self, task: Option<&str>, body: Value) -> (u16, Value) {
        let mut request = reqwest::Client::new()
            .post(format!("{}/v1/responses", self.proxy.url))
            .bearer_auth("client-one")
            .json(&body);
        if let Some(task) = task {
            request = request.header("thread-id", task);
        }
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }

    /// A Responses request from client-one with exactly these extra headers.
    async fn request_with(&self, headers: &[(&str, &str)], body: Value) -> Value {
        let mut request = reqwest::Client::new()
            .post(format!("{}/v1/responses", self.proxy.url))
            .bearer_auth("client-one")
            .json(&body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send().await.unwrap().json().await.unwrap()
    }

    async fn socket(
        &self,
        task: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
        self.socket_with_task(Some(task)).await
    }

    async fn socket_with_task(
        &self,
        task: Option<&str>,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
        let mut request =
            format!("{}/v1/responses", self.proxy.url.replacen("http://", "ws://", 1)).into_client_request().unwrap();
        request.headers_mut().insert("authorization", "Bearer client-one".parse().unwrap());
        if let Some(task) = task {
            request.headers_mut().insert("thread-id", task.parse().unwrap());
        }
        tokio_tungstenite::connect_async(request).await.unwrap().0
    }

    async fn logs(&self, count: usize) -> Vec<RequestLog> {
        // A WebSocket's terminal event can reach the client just before its tracker finishes.
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let mut logs: Vec<_> = self.app.stats.recent.lock().iter().cloned().collect();
                if logs.len() >= count {
                    logs.sort_by_key(|log| log.id);
                    return logs;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("request diagnostics were not recorded")
    }

    fn recover(&self) {
        self.mock.mode.store(0, Ordering::Relaxed);
        for account in self.app.pool.all() {
            let mut state = account.state.lock();
            state.cooldowns.clear();
            state.quota_cooldowns.clear();
            state.quota = Default::default();
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.proxy.task.abort();
        self.provider.task.abort();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn prompt() -> Value {
    json!({"model":"gpt-6.1-sol","input":"question"})
}
fn answer(response: &Value) -> &str {
    response["output"].as_array().unwrap().iter().find_map(|item| item["content"][0]["text"].as_str()).unwrap()
}

#[tokio::test]
async fn astra_63_lists_and_routes_with_fast_and_a_low_effort_floor() {
    for oauth in [false, true] {
        let f = Fixture::new(Routing::default(), oauth).await;
        let client = reqwest::Client::new();
        let models: Value = client
            .get(format!("{}/v1/models", f.proxy.url))
            .bearer_auth("client-one")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(models["data"].as_array().unwrap().iter().any(|m| m["id"] == "gpt-6.3-astra"));
        let (status, _) = f
            .request(
                None,
                json!({"model":"openai/gpt-6-3-astra","input":"hello",
            "reasoning":{"effort":"none","summary":"auto"},"service_tier":"fast"}),
            )
            .await;
        assert_eq!(status, 200);
        {
            let calls = f.mock.calls.lock();
            let (_, body, _) = calls.last().unwrap();
            assert_eq!(body["model"], "gpt-6.3-astra");
            assert_eq!(body["reasoning"], json!({"effort":"low","summary":"auto"}));
            assert_eq!(body["service_tier"], "fast");
        }
        let chat = client.post(format!("{}/v1/chat/completions", f.proxy.url))
            .bearer_auth("client-one")
            .json(&json!({"model":"gpt-6-3-astra","messages":[{"role":"user","content":"hello"}],
                "reasoning_effort":"minimal","tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]}))
            .send().await.unwrap();
        assert_eq!(chat.status(), StatusCode::OK);
        {
            let calls = f.mock.calls.lock();
            let (_, body, _) = calls.last().unwrap();
            assert_eq!(body["model"], "gpt-6.3-astra");
            assert_eq!(body["reasoning"]["effort"], "low");
            assert_eq!(body["tools"][0]["name"], "lookup");
        }
        if oauth {
            let mut socket = f.socket("astra-websocket").await;
            for (suffix, expected) in [("none", "low"), ("max", "max")] {
                let response =
                    turn(&mut socket, json!({"model":format!("gpt-6.3-astra({suffix})"),"input":"hello"})).await;
                assert_eq!(response["status"], "completed");
                let calls = f.mock.calls.lock();
                let (_, body, transport) = calls.last().unwrap();
                assert_eq!(*transport, "ws");
                assert_eq!(body["model"], "gpt-6.3-astra");
                assert_eq!(body["reasoning"]["effort"], expected);
            }
        }
    }
}

#[tokio::test]
async fn terra_lists_and_routes_native_translated_and_websocket_tools() {
    for native in [false, true] {
        let f = Fixture::new(Routing::default(), native).await;
        let models: Value = reqwest::Client::new()
            .get(format!("{}/v1/models", f.proxy.url))
            .bearer_auth("client-one")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(models["data"].as_array().unwrap().iter().any(|m| m["id"] == "gpt-6.1-terra"));
        for effort in ["none", "max"] {
            let body = json!({"model":"gpt-6.1-terra","input":"hello","reasoning":{"effort":effort},
                "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]});
            let (status, _) = f.request(None, body).await;
            assert_eq!(status, 200);
            let chat = reqwest::Client::new()
                .post(format!("{}/v1/chat/completions", f.proxy.url))
                .bearer_auth("client-one")
                .json(&json!({"model":"gpt-6-1-terra","messages":[{"role":"user","content":"hello"}],
                    "reasoning_effort":effort,"tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]}))
                .send().await.unwrap();
            assert_eq!(chat.status(), StatusCode::OK);
            let _: Value = chat.json().await.unwrap();
            let calls = f.mock.calls.lock();
            for (_, body, _) in calls.iter().rev().take(2) {
                assert_eq!(body["model"], "gpt-6.1-terra");
                assert_eq!(body["reasoning"]["effort"], effort);
                assert_eq!(body["tools"][0]["name"], "lookup");
            }
        }
        if native {
            let mut socket = f.socket("terra-websocket").await;
            let response = turn(
                &mut socket,
                json!({"model":"gpt-6.1-terra","input":"hello", "reasoning":{"effort":"max"},
                "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]}),
            )
            .await;
            assert_eq!(response["status"], "completed");
            let calls = f.mock.calls.lock();
            let (_, body, transport) = calls.last().unwrap();
            assert_eq!(*transport, "ws");
            assert_eq!(body["model"], "gpt-6.1-terra");
            assert_eq!(body["reasoning"]["effort"], "max");
            assert_eq!(body["tools"][0]["name"], "lookup");
        }
    }
}

async fn turn(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    mut body: Value,
) -> Value {
    body["type"] = "response.create".into();
    socket.send(tungstenite::Message::Text(body.to_string().into())).await.unwrap();
    loop {
        let event = ws_event(socket).await;
        assert_ne!(event["type"], "error", "{event}");
        if event["type"] == "response.completed" {
            return event["response"].clone();
        }
    }
}

async fn ws_event(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
) -> Value {
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
            .await
            .expect("proxy did not finish the websocket turn")
            .unwrap()
            .unwrap();
        match frame {
            tungstenite::Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            tungstenite::Message::Close(_) => panic!("proxy closed the client websocket before completing the turn"),
            _ => {}
        }
    }
}

async fn client_ping(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
) {
    let data = b"idle-client-barrier".to_vec();
    socket.send(tungstenite::Message::Ping(data.clone().into())).await.unwrap();
    let reply = tokio::time::timeout(std::time::Duration::from_secs(3), socket.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(reply, tungstenite::Message::Pong(data.into()));
}

#[tokio::test]
async fn smart_balancing_packs_earlier_resets_and_respects_reserve_over_http_and_websockets() {
    for native in [false, true] {
        let fixture = Fixture::new(Routing::SmartQuota, native).await;
        let accounts = fixture.app.pool.all();
        let now = chrono::Utc::now();
        for (account, days) in accounts.iter().zip([3, 5]) {
            account.state.lock().quota = crate::quota::Quota {
                windows: vec![
                    crate::quota::Window {
                        name: "5h".into(),
                        used: 0.0,
                        resets_at: Some(now + chrono::Duration::hours(4)),
                        model: None,
                    },
                    crate::quota::Window {
                        name: "week".into(),
                        used: 20.0,
                        resets_at: Some(now + chrono::Duration::days(days)),
                        model: None,
                    },
                ],
                updated_at: Some(now),
                ..Default::default()
            };
        }
        let first = fixture.request(Some("http-first"), prompt()).await;
        assert_eq!(first.0, 200);
        assert_eq!(answer(&first.1), "a");
        let mut socket = fixture.socket("ws-second").await;
        turn(&mut socket, prompt()).await;
        assert_eq!(fixture.mock.calls.lock().last().unwrap().0, "a"); // load does not outweigh the earlier reset
        assert_eq!(answer(&fixture.request(Some("http-first"), prompt()).await.1), "a");

        // Change the reserve at runtime without disturbing either existing assignment.
        let mut cfg = fixture.cfg.clone();
        cfg.five_hour_reserve_percent = 60;
        fixture.app.set_config(cfg);
        accounts[0].state.lock().quota.windows[0].used = 41.0;
        assert_eq!(answer(&fixture.request(Some("new-after-reserve"), prompt()).await.1), "b");
        assert_eq!(answer(&fixture.request(Some("http-first"), prompt()).await.1), "a");
        turn(&mut socket, prompt()).await;
        assert_eq!(fixture.mock.calls.lock().last().unwrap().0, "a"); // the existing WebSocket remains pinned

        let logs = fixture.logs(6).await;
        assert!(logs.iter().all(|log| log.routing_strategy == Routing::SmartQuota));
        assert!(accounts.iter().all(|a| a.state.lock().active_requests.load(Ordering::Relaxed) == 0));
        socket.close(None).await.unwrap();
    }
}

#[tokio::test]
async fn smart_reserve_admits_idle_accounts_and_releases_on_session_end_over_http_and_websockets() {
    for native in [false, true] {
        for window in [0, 1] {
            let fixture = Fixture::new(Routing::SmartQuota, native).await;
            let accounts = fixture.app.pool.all();
            let now = chrono::Utc::now();
            for (account, days) in accounts.iter().zip([3, 5]) {
                account.state.lock().quota = crate::quota::Quota {
                    windows: vec![
                        crate::quota::Window {
                            name: "5h".into(),
                            used: 0.0,
                            resets_at: Some(now + chrono::Duration::hours(4)),
                            model: None,
                        },
                        crate::quota::Window {
                            name: "week".into(),
                            used: 20.0,
                            resets_at: Some(now + chrono::Duration::days(days)),
                            model: None,
                        },
                    ],
                    updated_at: Some(now),
                    ..Default::default()
                };
            }
            accounts[0].state.lock().quota.windows[window].used = if window == 0 { 80.0 } else { 96.0 };
            assert_eq!(answer(&fixture.request(Some("idle-admission"), prompt()).await.1), "a");
            let mut socket = fixture.socket("additional-session").await;
            turn(&mut socket, prompt()).await;
            assert_eq!(fixture.mock.calls.lock().last().unwrap().0, "b");
            assert_eq!(answer(&fixture.request(Some("idle-admission"), prompt()).await.1), "a");

            let response = reqwest::Client::new()
                .post(format!("{}/v1/responses", fixture.proxy.url))
                .bearer_auth("client-one")
                .header("thread-id", "idle-admission")
                .header("x-cliproxy-session-end", "true")
                .json(&prompt())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(answer(&response.json::<Value>().await.unwrap()), "a");
            assert_eq!(answer(&fixture.request(Some("after-session-end"), prompt()).await.1), "a");
            turn(&mut socket, prompt()).await;
            assert_eq!(fixture.mock.calls.lock().last().unwrap().0, "b");
            let logs = fixture.logs(6).await;
            assert_eq!(logs[0].routing_reason, Some("new_session"));
            assert_eq!(logs[2].routing_reason, Some("session_reused"));
            assert_eq!(logs[4].routing_reason, Some("new_session"));
            socket.close(None).await.unwrap();
        }
    }
}

#[tokio::test]
async fn smart_balancing_uses_weekly_headroom_without_inventing_a_five_hour_reserve() {
    for native in [false, true] {
        let fixture = Fixture::new(Routing::SmartQuota, native).await;
        let accounts = fixture.app.pool.all();
        let reset = chrono::Utc::now() + chrono::Duration::days(3);
        for (account, used) in accounts.iter().zip([80.0, 20.0]) {
            crate::quota::authoritative(
                &mut account.state.lock(),
                vec![crate::quota::Window { name: "week".into(), used, resets_at: Some(reset), model: None }],
                None,
            );
        }
        // Identical renewals: known weekly headroom beats the old equal 50% fallback.
        assert_eq!(answer(&fixture.request(Some("weekly-http"), prompt()).await.1), "b");
        let mut socket = fixture.socket("weekly-ws").await;
        turn(&mut socket, prompt()).await;
        assert_eq!(fixture.mock.calls.lock().last().unwrap().0, "b");

        // A real 5-hour window at the reserve takes precedence over weekly-only headroom.
        accounts[0].state.lock().quota.windows.push(crate::quota::Window {
            name: "5h".into(),
            used: 70.0,
            resets_at: Some(reset),
            model: None,
        });
        assert_eq!(answer(&fixture.request(Some("real-reserve"), prompt()).await.1), "a");
        assert_eq!(answer(&fixture.request(Some("weekly-http"), prompt()).await.1), "b");
        turn(&mut socket, prompt()).await;
        assert_eq!(fixture.mock.calls.lock().last().unwrap().0, "b"); // existing assignment stays pinned
        socket.close(None).await.unwrap();
    }
}

#[tokio::test]
async fn request_load_releases_on_retry_finish_cancel_and_drop() {
    let fixture = Fixture::new(Routing::SmartQuota, false).await;
    let accounts = fixture.app.pool.all();
    let count = |i: usize| accounts[i].state.lock().active_requests.load(Ordering::Relaxed);
    let new_tracker =
        || crate::proxy::Tracker::new(&fixture.app, crate::ir::Format::Responses, true, "http", "gpt-6.1-sol");
    let mut tracker = new_tracker();
    tracker.attempt(&accounts[0]);
    assert_eq!(count(0), 1);
    tracker.attempt(&accounts[0]); // retry on same account must not accumulate
    assert_eq!(count(0), 1);
    assert_eq!(answer(&fixture.request(None, prompt()).await.1), "b"); // unbound requests see in-flight work
    tracker.attempt(&accounts[1]);
    assert_eq!((count(0), count(1)), (0, 1));
    tracker.finish(200, &crate::ir::Usage::default(), None);
    assert_eq!((count(0), count(1)), (0, 0));
    drop(tracker);
    let mut tracker = new_tracker();
    tracker.attempt(&accounts[0]);
    tracker.cancel();
    tracker.cancel();
    assert_eq!(count(0), 0);
    drop(tracker);
    let mut tracker = new_tracker();
    tracker.attempt(&accounts[0]);
    drop(tracker); // client disconnects mid-stream
    assert_eq!(count(0), 0);
}

#[tokio::test]
async fn http_tasks_stay_pinned_and_migrate_only_when_quota_runs_out() {
    for routing in [Routing::LeastUsed, Routing::SmartQuota, Routing::RoundRobin, Routing::FillFirst] {
        let fixture = Fixture::new(routing, false).await;
        let task = "private-coding-thread-identifier";
        for _ in 0..3 {
            let (status, response) = fixture.request(Some(task), prompt()).await;
            assert_eq!(status, 200);
            assert_eq!(answer(&response), "a");
        }
        let initial = fixture.logs(3).await;
        let session = initial[0].session_id.as_deref().unwrap();
        assert_eq!(session.len(), 64);
        assert!(session.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(initial[0].routing_reason, Some("new_session"));
        for log in &initial[1..] {
            assert_eq!(log.routing_reason, Some("session_reused"));
        }
        fixture.mock.mode.store(1, Ordering::Relaxed);
        let (status, response) = fixture.request(Some(task), prompt()).await;
        assert_eq!(status, 200);
        assert_eq!(answer(&response), "b");
        let migrated = fixture.logs(4).await.pop().unwrap();
        assert_eq!(migrated.routing_reason, Some("quota_exhausted"));
        assert_eq!(migrated.routing_attempts.len(), 2);
        let attempts = &migrated.routing_attempts;
        assert_eq!(attempts[0].status, Some(429));
        assert_eq!(attempts[1].status, Some(200));
        assert_eq!(attempts[0].transport, Some("http"));
        assert!(attempts.iter().all(|a| a.destination == Some("custom")));
        assert!(!serde_json::to_string(attempts).unwrap().contains("127.0.0.1"));
        assert_eq!(migrated.routing_attempts[0].reason, "session_reused");
        assert_eq!(migrated.routing_attempts[1].reason, "quota_exhausted");
        assert_eq!(
            migrated.routing_attempts[1].previous_account.as_deref(),
            Some(initial[0].routing_attempts[0].account_id.as_str())
        );
        assert_ne!(migrated.routing_attempts[0].account_id, migrated.routing_attempts[1].account_id);
        fixture.recover();
        for _ in 0..3 {
            assert_eq!(answer(&fixture.request(Some(task), prompt()).await.1), "b");
        }
        let logs = fixture.logs(7).await;
        for log in &logs {
            assert_eq!(log.session_id.as_deref(), Some(session));
            assert_eq!(log.session_source, Some("thread-id"));
            assert_eq!(log.routing_strategy, routing);
            assert_eq!(log.routing_warning, None);
        }
        for log in &logs[4..] {
            assert_eq!(log.routing_reason, Some("session_reused"));
        }
        let serialized = serde_json::to_string(&logs).unwrap();
        assert!(!serialized.contains(task));
        assert!(!serialized.contains("client-one"));
        let restarted = App::new(fixture.cfg.clone(), fixture.directory.join("config.yaml"));
        let proxy = serve(crate::server::router(restarted)).await;
        let response: Value = reqwest::Client::new()
            .post(format!("{}/v1/responses", proxy.url))
            .bearer_auth("client-one")
            .header("thread-id", task)
            .json(&prompt())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(answer(&response), "b");
    }
}

#[tokio::test]
async fn temporary_failures_detour_and_the_session_returns_to_its_subscription() {
    for mode in [2, 3, 6] {
        let fixture = Fixture::new(Routing::RoundRobin, false).await;
        assert_eq!(answer(&fixture.request(Some("task"), prompt()).await.1), "a");
        fixture.mock.mode.store(mode, Ordering::Relaxed);
        // The client still gets an answer, from the other subscription...
        let (status, body) = fixture.request(Some("task"), prompt()).await;
        assert_eq!(status, 200, "mode {mode}");
        assert_eq!(answer(&body), "b");
        assert_eq!(fixture.logs(2).await.pop().unwrap().routing_reason, Some("temporary_detour"));
        // ...and the session goes back to its own once that recovers.
        fixture.recover();
        assert_eq!(answer(&fixture.request(Some("task"), prompt()).await.1), "a");
    }
}

/// A Responses request from client-one: its status, body and Retry-After.
async fn ask(fixture: &Fixture, task: Option<&str>, body: Value) -> (u16, Value, Option<u64>) {
    let mut request = reqwest::Client::new()
        .post(format!("{}/v1/responses", fixture.proxy.url))
        .bearer_auth("client-one")
        .json(&body);
    if let Some(task) = task {
        request = request.header("thread-id", task);
    }
    let response = request.send().await.unwrap();
    let retry_after = response.headers().get("retry-after").map(|v| v.to_str().unwrap().parse().unwrap());
    (response.status().as_u16(), response.json().await.unwrap(), retry_after)
}

/// A provider answering every call, on any route, with what `answer` gives for the
/// calling account; it lists the accounts that called.
async fn scripted(answer: impl Fn(&str) -> Response + Send + Sync + 'static) -> (Server, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (seen, answer) = (calls.clone(), Arc::new(answer));
    let handler = move |headers: HeaderMap| {
        let account = account(&headers);
        seen.lock().push(account.clone());
        let response = answer(&account);
        async move { response }
    };
    let router = axum::Router::new().route("/v1/responses", post(handler.clone())).route("/v1/messages", post(handler));
    (serve(router).await, calls)
}

/// Points the fixture's Codex keys at another provider, keeping only the first `keep`.
fn codex_keys_at(fixture: &Fixture, provider: &Server, keep: usize) {
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.truncate(keep);
    for key in &mut cfg.codex_api_key {
        key.base_url = Some(format!("{}/v1", provider.url));
    }
    fixture.app.set_config(cfg);
}

#[tokio::test]
async fn a_rate_limited_only_subscription_tells_its_sessions_when_to_return() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.truncate(1);
    fixture.app.set_config(cfg);
    assert_eq!(answer(&fixture.request(Some("task"), prompt()).await.1), "a");
    fixture.mock.mode.store(2, Ordering::Relaxed); // a rate limit for 120 seconds
    let (status, body, retry_after) = ask(&fixture, Some("new-task"), prompt()).await;
    assert_eq!(status, 429);
    // Past a minute there is no Retry-After, which clients would sleep through: OpenAI
    // clients hear when the subscription is back as a usage limit instead.
    assert_eq!(retry_after, None);
    assert_eq!(body["error"]["type"], "usage_limit_reached", "{body}");
    assert_eq!(body["error"]["message"], "mock error");
    let calls = fixture.mock.calls.lock().len();
    // The session's own subscription is paused and there is no other: it is told to wait,
    // which clients retry, instead of that no account serves the model.
    let (status, body, retry_after) = ask(&fixture, Some("task"), prompt()).await;
    assert_eq!(status, 429, "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("all accounts for gpt-6.1-sol are rate limited; next available in"), "{message}");
    assert_eq!((retry_after, &body["error"]["type"]), (None, &json!("usage_limit_reached")));
    let resets_in = body["error"]["resets_at"].as_i64().unwrap() - chrono::Utc::now().timestamp();
    assert!((100..=121).contains(&resets_in), "{body}");
    assert_eq!(fixture.mock.calls.lock().len(), calls, "a paused subscription is not called");
    fixture.recover();
    assert_eq!(answer(&fixture.request(Some("task"), prompt()).await.1), "a");
    assert_eq!(fixture.logs(4).await.pop().unwrap().routing_reason, Some("session_reused"));
}

#[tokio::test]
async fn codex_capacity_errors_retry_the_subscription_without_pausing_its_sessions() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.truncate(1);
    fixture.app.set_config(cfg);
    assert_eq!(answer(&fixture.request(Some("working"), prompt()).await.1), "a");
    let account = fixture.app.pool.all().into_iter().next().unwrap();
    // A brief shortage is absorbed by trying the same subscription again.
    *fixture.mock.capacity.lock() = 1;
    let (status, body) = fixture.request(Some("new-task"), prompt()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(answer(&body), "a");
    // A lasting one fails only the request that met it, with OpenAI's own error...
    *fixture.mock.capacity.lock() = 3;
    let calls = fixture.mock.calls.lock().len();
    let (status, body, retry_after) = ask(&fixture, Some("another-task"), prompt()).await;
    assert_eq!(status, 429, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("at capacity"), "{body}");
    assert_eq!(fixture.mock.calls.lock().len() - calls, 3, "one request and two retries");
    assert_eq!(retry_after, None, "OpenAI named no wait");
    // ...and pauses nothing, so the subscription's other sessions carry on.
    let snapshot = account.snapshot();
    assert_eq!(snapshot["cooldowns"], json!({}), "a capacity shortage does not pause routing");
    assert!(snapshot["last_error"].as_str().unwrap().contains("at capacity"));
    assert!(snapshot["last_error_until"].is_string());
    let (status, body) = fixture.request(Some("working"), prompt()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(fixture.logs(4).await.pop().unwrap().routing_reason, Some("session_reused"));

    // Codex's turn limit names waits of minutes, and retries within them fail: the
    // request is not retried, nothing is paused, and the client hears the wait (at most
    // ten minutes) so it sits out only this turn.
    for (named, told) in [("256", 256), ("3600", 600)] {
        let (limited, upstream) = scripted(move |_| {
            let error =
                json!({"error":{"code":"turn_rate_limit_exceeded","message":"Too many turns, try again later"}});
            (StatusCode::TOO_MANY_REQUESTS, [("retry-after", named)], Json(error)).into_response()
        })
        .await;
        codex_keys_at(&fixture, &limited, 1);
        let (status, body, retry_after) = ask(&fixture, Some("working"), prompt()).await;
        assert_eq!(status, 429, "{body}");
        assert_eq!(body["error"]["code"], "turn_rate_limit_exceeded", "OpenAI's own error: {body}");
        assert!(body.get("__fusebox_retry_after").is_none());
        assert_eq!(retry_after, Some(told));
        assert_eq!(upstream.lock().len(), 1, "no retries on the same subscription");
        let account = fixture.app.pool.all().into_iter().next().unwrap();
        assert_eq!(account.snapshot()["cooldowns"], json!({}), "the model stays available");
        assert!(account.snapshot()["last_error_until"].is_string());
    }
    codex_keys_at(&fixture, &fixture.provider, 1);
    assert_eq!(answer(&fixture.request(Some("working"), prompt()).await.1), "a");
}

#[tokio::test]
async fn a_long_capacity_wait_moves_the_request_to_another_subscription_at_once() {
    let fixture = Fixture::new(Routing::FillFirst, false).await;
    let (provider, calls) = scripted(|account| {
        if account == "a" {
            let error =
                json!({"error":{"code":"turn_rate_limit_exceeded","message":"Too many turns, try again later"}});
            return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "300")], Json(error)).into_response();
        }
        let output = json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":account}]}]);
        Json(json!({"id":"resp_b","object":"response","status":"completed","model":"gpt-6.1-sol","output":output,
            "usage":{"input_tokens":1,"output_tokens":1}}))
        .into_response()
    })
    .await;
    codex_keys_at(&fixture, &provider, 2);
    let (status, body, retry_after) = ask(&fixture, Some("task"), prompt()).await;
    assert_eq!((status, retry_after), (200, None), "{body}");
    assert_eq!(answer(&body), "b");
    assert_eq!(*calls.lock(), ["a", "b"]);
    assert_eq!(fixture.logs(1).await[0].routing_attempts.len(), 2);
    let a = fixture.app.pool.all().into_iter().find(|a| a.label == "a").unwrap();
    assert_eq!(a.snapshot()["cooldowns"], json!({}), "for this request only");
}

#[tokio::test]
async fn a_turn_limit_inside_a_stream_is_a_429_that_pauses_nothing() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let (provider, calls) = scripted(|_| {
        // No "at capacity" in the message: the code alone tells it from a rate limit.
        let event = json!({"type":"response.failed","response":{"error":{"code":"turn_rate_limit_exceeded","message":"Too many turns"}}});
        ([("content-type", "text/event-stream")], format!("data: {event}\n\n")).into_response()
    })
    .await;
    codex_keys_at(&fixture, &provider, 1);
    let mut body = prompt();
    body["stream"] = true.into();
    let (status, body, _) = ask(&fixture, Some("task"), body).await;
    assert_eq!(status, 429, "{body}");
    assert_eq!(calls.lock().len(), 1);
    let account = fixture.app.pool.all().into_iter().next().unwrap();
    assert_eq!(account.snapshot()["cooldowns"], json!({}), "a capacity shortage pauses no model");
    assert!(account.snapshot()["last_error"].as_str().unwrap().starts_with("429:"));
}

#[tokio::test]
async fn first_and_cached_quota_errors_agree_on_the_earliest_eligible_reset() {
    for (soon, stream) in [(3600, false), (30, false), (3600, true), (30, true)] {
        let f = Fixture::new(Routing::FillFirst, false).await;
        let (provider, calls) = scripted(move |account| {
            let seconds = if account == "a" { soon } else { 86400 };
            let error = json!({"code":"usage_limit_reached","type":"usage_limit_reached",
                "message":"quota exceeded","plan_type":"test","resets_in_seconds":seconds,
                "resets_at":chrono::Utc::now().timestamp()+seconds});
            if stream {
                let frame = json!({"type":"response.failed","response":{"status":"failed","error":error}});
                ([("content-type", "text/event-stream")], format!("data: {frame}\n\n")).into_response()
            } else {
                (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error":error}))).into_response()
            }
        })
        .await;
        codex_keys_at(&f, &provider, 2);
        let mut request = prompt();
        request["stream"] = stream.into();
        let (status, body, retry) = ask(&f, None, request.clone()).await;
        assert_eq!(status, 429, "{body}");
        let error = &body["error"];
        assert_eq!(error["plan_type"], "test", "{body}");
        assert_eq!(error["type"], "usage_limit_reached");
        let wait = error["resets_in_seconds"].as_i64().unwrap();
        assert!((soon - 2..=soon).contains(&wait), "{body}");
        assert_eq!(retry, (soon <= 60).then_some(wait as u64));
        let accounts = f.app.pool.all();
        let reset = |label: &str| {
            accounts.iter().find(|a| a.label == label).unwrap().cooling_until("gpt-6.1-sol").unwrap().timestamp()
        };
        assert_eq!(error["resets_at"], reset("a"));
        assert!(reset("b") - reset("a") > 80000);
        let (next_status, cached, next_retry) = ask(&f, None, request).await;
        assert_eq!(next_status, 429);
        if soon <= 60 {
            assert!(next_retry.is_some_and(|s| (28..=30).contains(&s)));
        } else {
            assert_eq!(cached["error"]["resets_at"], error["resets_at"]);
            assert_eq!(next_retry, None);
        }
        assert_eq!(calls.lock().as_slice(), ["a", "b"]);
    }
}

#[tokio::test]
async fn late_quota_errors_preserve_the_stream_and_correct_its_reset() {
    for native in [true, false] {
        let f = Fixture::new(Routing::FillFirst, native).await;
        let (provider, calls) = scripted(|_| {
            let sse: String = late_quota_events().iter().map(|event| format!("data: {event}\n\n")).collect();
            ([("content-type", "text/event-stream")], sse).into_response()
        })
        .await;
        if native {
            f.mock.mode.store(10, Ordering::Relaxed);
        } else {
            codex_keys_at(&f, &provider, 2);
        }
        let soon = chrono::Utc::now() + chrono::Duration::seconds(30);
        let b = f.app.pool.all().into_iter().find(|a| a.label == "b").unwrap();
        b.exhaust("gpt-6.1-sol", soon, "quota exhausted");
        let (first, last) = if native {
            let mut socket = f.socket("late").await;
            let mut request = prompt();
            request["type"] = "response.create".into();
            socket.send(tungstenite::Message::Text(request.to_string().into())).await.unwrap();
            (ws_event(&mut socket).await, ws_event(&mut socket).await)
        } else {
            let mut request = prompt();
            request["stream"] = true.into();
            let response = reqwest::Client::new()
                .post(format!("{}/v1/responses", f.proxy.url))
                .bearer_auth("client-one")
                .json(&request)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let frames = crate::sse::SseDecoder::default().push(&response.bytes().await.unwrap());
            assert_eq!(frames.len(), 2);
            (serde_json::from_str(&frames[0].data).unwrap(), serde_json::from_str(&frames[1].data).unwrap())
        };
        assert_eq!(first["delta"], "partial");
        assert_eq!(last["type"], "response.failed");
        let error = &last["response"]["error"];
        assert_eq!(error["resets_at"], soon.timestamp(), "{last}");
        let wait = error["resets_in_seconds"].as_u64().unwrap();
        assert!((28..=30).contains(&wait));
        if native {
            assert_eq!(last["headers"], json!({"retry-after":wait.to_string(),"x-other":"keep"}));
        }
        assert_eq!(f.mock.calls.lock().len() + calls.lock().len(), 1);
    }
}

#[tokio::test]
async fn a_kept_session_waits_for_its_account_over_http_and_websocket() {
    for native in [false, true] {
        let f = Fixture::new(Routing::FillFirst, native).await;
        let mut cfg = f.cfg.clone();
        cfg.session_affinity_rebind_on_models = vec!["gpt-6.1-*".into()];
        f.app.set_config(cfg);
        assert_eq!(answer(&f.request(Some("kept"), prompt()).await.1), "a");
        let now = chrono::Utc::now();
        for a in f.app.pool.all() {
            let seconds = if a.label == "a" { 3600 } else { 30 };
            a.exhaust("gpt-6.1-sol", now + chrono::Duration::seconds(seconds), "quota exhausted");
        }
        let (status, body, retry) = ask(&f, Some("kept"), prompt()).await;
        assert_eq!((status, retry), (429, None), "{body}");
        assert_eq!(body["error"]["resets_at"], now.timestamp() + 3600, "{body}");
        let mut socket = f.socket("kept").await;
        let mut request = prompt();
        request["type"] = "response.create".into();
        socket.send(tungstenite::Message::Text(request.to_string().into())).await.unwrap();
        let frame = ws_event(&mut socket).await;
        assert_eq!(frame["error"]["resets_at"], now.timestamp() + 3600, "{frame}");
        assert!(frame["headers"]["retry-after"].is_null());
        let (_, _, retry) = ask(&f, None, prompt()).await;
        assert!(retry.is_some_and(|s| (28..=30).contains(&s)), "{retry:?}");
        assert_eq!(f.mock.calls.lock().len(), 1);
    }
}

#[tokio::test]
async fn a_dry_pool_advertises_only_short_waits_that_limits_impose() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.truncate(1);
    fixture.app.set_config(cfg);
    let account = fixture.app.pool.all().into_iter().next().unwrap();
    let model = "gpt-6.1-sol";
    let soon = || chrono::Utc::now() + chrono::Duration::seconds(30);
    let clear = || {
        let mut st = account.state.lock();
        st.cooldowns.clear();
        st.quota_cooldowns.clear();
        st.quota_refreshing = false;
    };
    let generic = |body: &Value| {
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("all accounts for gpt-6.1-sol are rate limited"), "{body}");
        assert_ne!(body["error"]["type"], "usage_limit_reached");
    };
    // A rate limit, spent quota or a quota check ending within a minute: Retry-After.
    for pause in ["rate limit", "quota", "check"] {
        match pause {
            "rate limit" => account.rate_limit(model, soon(), "429: slow down"),
            "quota" => account.exhaust(model, soon(), "subscription quota exhausted: spent"),
            _ => account.state.lock().quota_refreshing = true,
        }
        for task in [Some("task"), None] {
            let (status, body, retry_after) = ask(&fixture, task, prompt()).await;
            assert_eq!(status, 429, "{pause}: {body}");
            assert!(retry_after.is_some_and(|s| (29..=30).contains(&s)), "{pause}: {retry_after:?}");
            generic(&body);
        }
        clear();
    }
    // A sign-in or permission pause is never a wait, however short.
    account.cool(None, soon(), "401: unauthorized");
    let (status, body, retry_after) = ask(&fixture, Some("task"), prompt()).await;
    assert_eq!((status, retry_after), (429, None));
    generic(&body);
    clear();
    // A longer one has no header; OpenAI clients get a usage limit with its reset, others
    // the usual error.
    let later = chrono::Utc::now() + chrono::Duration::hours(2);
    account.exhaust(model, later, "subscription quota exhausted: spent");
    let (status, body, retry_after) = ask(&fixture, Some("task"), prompt()).await;
    assert_eq!((status, retry_after), (429, None));
    assert_eq!(body["error"]["type"], "usage_limit_reached");
    assert_eq!(body["error"]["code"], "usage_limit_reached");
    assert_eq!(body["error"]["resets_at"], later.timestamp());
    let chat = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", fixture.proxy.url))
        .bearer_auth("client-one")
        .json(&json!({"model":model,"messages":[{"role":"user","content":"question"}]}))
        .send()
        .await
        .unwrap();
    assert!(chat.headers().get("retry-after").is_none());
    assert_eq!(chat.json::<Value>().await.unwrap()["error"]["type"], "usage_limit_reached");
    let claude = reqwest::Client::new()
        .post(format!("{}/v1/messages", fixture.proxy.url))
        .header("x-api-key", "client-one")
        .json(&json!({"model":model,"max_tokens":16,"messages":[{"role":"user","content":"question"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(claude.status(), 429);
    assert!(claude.headers().get("retry-after").is_none());
    assert_eq!(claude.json::<Value>().await.unwrap()["error"]["type"], "rate_limit_error");
    clear();
    assert!(fixture.mock.calls.lock().is_empty(), "a paused subscription is not called");

    // The request that met the limit is told too.
    let (limited, _) = scripted(|_| {
        let error = json!({"error":{"code":"rate_limit_exceeded","message":"Slow down"}});
        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "20")], Json(error)).into_response()
    })
    .await;
    codex_keys_at(&fixture, &limited, 1);
    let (status, body, retry_after) = ask(&fixture, Some("task"), prompt()).await;
    assert_eq!(status, 429);
    assert_eq!(body["error"]["code"], "rate_limit_exceeded", "the provider's own error: {body}");
    assert!(retry_after.is_some_and(|s| (19..=20).contains(&s)), "{retry_after:?}");
}

/// The private keys an error reply carries for `server::reply` never show in a log.
#[test]
fn an_error_shown_whole_leaves_out_what_rides_in_it() {
    use crate::proxy::error_message;
    let body = r#"{"type":"error","__fusebox_limit_headers":{"a":"b"},"__fusebox_retry_after":30}"#;
    assert_eq!(error_message(body), r#"{"type":"error"}"#);
    assert_eq!(error_message(r#"{"type":"error"}"#), r#"{"type":"error"}"#);
    assert_eq!(error_message(r#"{"error":{"message":"slow down"},"__fusebox_retry_after":30}"#), "slow down");
}

/// A Claude request from client-one: the status, the response headers and the body.
async fn ask_claude(fixture: &Fixture, model: &str) -> (u16, HeaderMap, Value) {
    let response = reqwest::Client::new()
        .post(format!("{}/v1/messages", fixture.proxy.url))
        .header("x-api-key", "client-one")
        .json(&json!({"model":model,"max_tokens":16,"messages":[{"role":"user","content":"question"}]}))
        .send()
        .await
        .unwrap();
    let (status, headers) = (response.status().as_u16(), response.headers().clone());
    (status, headers, response.json().await.unwrap())
}

/// Claude Code tells a spent subscription from a busy server by Anthropic's limit headers
/// alone. With them it says "You've hit your 5-hour limit · resets 3pm" and reports the
/// reset, so what drives it can resume by itself; without them, "Server is temporarily
/// limiting requests (not your usage limit)". A Claude client left without an account gets
/// them when a subscription limit is what keeps the next account away, and only then.
#[tokio::test]
async fn a_spent_claude_subscription_tells_claude_clients_which_limit_and_its_reset() {
    const STATUS: &str = "anthropic-ratelimit-unified-status";
    const CLAIM: &str = "anthropic-ratelimit-unified-representative-claim";
    const RESET: &str = "anthropic-ratelimit-unified-reset";
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let model = "claude-opus-5-5";
    // Anthropic names the weekly limit, three days from its reset, and a Retry-After as
    // long. Fusebox pauses for six hours of a Retry-After at most.
    let reset = chrono::Utc::now() + chrono::Duration::days(3);
    let refusal = "This request would exceed your account's rate limit. Please try again later.";
    let spent = "You have reached your weekly limit.";
    // How Anthropic refuses: 0 as a rate limit, 1 as used-up quota, 2 with no reset time.
    let wording = Arc::new(AtomicU8::new(0));
    let (anthropic, calls) = scripted({
        let wording = wording.clone();
        move |_| {
            let wording = wording.load(Ordering::Relaxed);
            let message = if wording == 1 { spent } else { refusal };
            let error = json!({"type":"error","error":{"type":"rate_limit_error","message":message}});
            let mut headers = HeaderMap::new();
            let mut header = |name: &'static str, value: String| headers.insert(name, value.parse().unwrap());
            header(STATUS, "rejected".into());
            header(CLAIM, "seven_day".into());
            header("retry-after", "259200".into());
            header("anthropic-ratelimit-unified-overage-status", "rejected".into());
            if wording != 2 {
                header(RESET, reset.timestamp().to_string());
            }
            (StatusCode::TOO_MANY_REQUESTS, headers, Json(error)).into_response()
        }
    })
    .await;
    let file = fixture.directory.join("claude.json");
    let subscription = json!({"type":"claude","access_token":"subscription","account_id":"account","email":"owner",
        "base_url":anthropic.url});
    std::fs::write(&file, subscription.to_string()).unwrap();
    fixture.app.reload_accounts();
    let account = fixture.app.pool.get("file:claude.json").unwrap();
    let limit = |headers: &HeaderMap| {
        let text = |name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_string());
        (text(STATUS), text(CLAIM), text(RESET).map(|at| at.parse::<i64>().unwrap()))
    };
    let told = |claim: &str, at: chrono::DateTime<chrono::Utc>| {
        (Some("rejected".to_string()), Some(claim.to_string()), Some(at.timestamp()))
    };
    let clear = || {
        let mut st = account.state.lock();
        st.cooldowns.clear();
        st.quota_cooldowns.clear();
        st.quota = Default::default();
    };

    // The request that meets the limit gets Anthropic's own error, the limit it named and
    // the reset it gave: not the end of the pause, which comes first.
    let (status, headers, body) = ask_claude(&fixture, model).await;
    assert_eq!(status, 429, "{body}");
    assert_eq!(body["error"]["message"], refusal);
    assert_eq!(limit(&headers), told("seven_day", reset));
    assert!(headers.get("retry-after").is_none(), "clients would sleep through a wait of hours");
    assert!(headers.get("anthropic-ratelimit-unified-overage-status").is_none(), "nothing is said of overage");
    assert!(!body.to_string().contains("__fusebox"), "{body}");
    let paused = (account.cooling_until(model).unwrap() - chrono::Utc::now()).num_minutes();
    assert!((358..=360).contains(&paused), "{paused}");
    // The next ones don't reach Anthropic, and are told the same.
    let (status, headers, body) = ask_claude(&fixture, model).await;
    assert_eq!(status, 429, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().starts_with("all accounts for claude-opus-5-5"), "{body}");
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(limit(&headers), told("seven_day", reset));
    assert!(!body.to_string().contains("__fusebox"), "{body}");
    assert_eq!(calls.lock().len(), 1, "a paused subscription is not called");
    // An OpenAI client asking for the same model hears of a usage limit its own way.
    let (status, body, retry_after) = ask(&fixture, None, json!({"model":model,"input":"question"})).await;
    assert_eq!((status, retry_after), (429, None));
    assert_eq!(body["error"]["type"], "usage_limit_reached", "{body}");
    assert_eq!(body["error"]["resets_at"], reset.timestamp(), "the limit's reset, not the pause's end");
    clear();
    // A refusal worded as used-up quota names its limit and reset the same way.
    wording.store(1, Ordering::Relaxed);
    let (status, headers, body) = ask_claude(&fixture, model).await;
    assert_eq!((status, &body["error"]["message"]), (429, &json!(spent)));
    assert_eq!(limit(&headers), told("seven_day", reset));
    assert!(!account.state.lock().quota_cooldowns.is_empty(), "taken as used-up quota");
    assert_eq!(limit(&ask_claude(&fixture, model).await.1), told("seven_day", reset));
    clear();
    // A limit named without its reset is not passed on: the pause's end is not the reset.
    wording.store(2, Ordering::Relaxed);
    let (status, headers, _) = ask_claude(&fixture, model).await;
    assert_eq!((status, limit(&headers)), (429, (None, None, None)));
    assert_eq!(limit(&ask_claude(&fixture, model).await.1), (None, None, None));
    assert_eq!(calls.lock().len(), 3);
    clear();

    // A pause Anthropic gave no limit for (a burst of requests) is no usage limit.
    account.rate_limit(model, reset, "429: slow down");
    let (status, headers, _) = ask_claude(&fixture, model).await;
    assert_eq!((status, limit(&headers)), (429, (None, None, None)));
    clear();
    // A limit that resets within a minute stays a Retry-After, which Claude Code sits out
    // by itself. A pause that short for a limit resetting later is no such wait.
    let short = chrono::Utc::now() + chrono::Duration::seconds(30);
    account.rate_limit(model, short, "429: limit");
    account.name_limit(model, short, "five_hour", short);
    let (status, headers, _) = ask_claude(&fixture, model).await;
    assert_eq!((status, limit(&headers)), (429, (None, None, None)));
    assert!(headers.get("retry-after").is_some());
    account.name_limit(model, short, "seven_day", reset);
    let (status, headers, _) = ask_claude(&fixture, model).await;
    assert_eq!((status, limit(&headers)), (429, told("seven_day", reset)));
    assert!(headers.get("retry-after").is_none());
    clear();
    // A sign-in pause is no limit, whatever a usage reading says.
    account.cool(None, reset, "401: unauthorized");
    let (status, headers, _) = ask_claude(&fixture, model).await;
    assert_eq!((status, limit(&headers)), (429, (None, None, None)));
    clear();

    // A used-up window in a usage reading names the limit: the one that renews last.
    let (soon, later) =
        (chrono::Utc::now() + chrono::Duration::hours(1), chrono::Utc::now() + chrono::Duration::days(3));
    let window = |name: &str, used: f64, resets_at, model: Option<&str>| crate::quota::Window {
        name: name.into(),
        used,
        resets_at: Some(resets_at),
        model: model.map(String::from),
    };
    for (windows, asked, claim, at) in [
        (vec![window("5h", 100.0, soon, None), window("week", 40.0, later, None)], model, "five_hour", soon),
        (vec![window("5h", 100.0, soon, None), window("week", 100.0, later, None)], model, "seven_day", later),
        (vec![window("week opus", 100.0, later, Some("opus"))], model, "seven_day_opus", later),
        (
            vec![window("5h", 20.0, soon, None), window("week fable", 100.0, later, Some("fable"))],
            "claude-fable-5-2",
            "seven_day_overage_included",
            later,
        ),
    ] {
        account.state.lock().quota.set(windows, None);
        let (status, headers, body) = ask_claude(&fixture, asked).await;
        assert_eq!(status, 429, "{body}");
        assert_eq!(limit(&headers), told(claim, at), "{claim}");
        clear();
    }
    // The Fable limit keeps only Fable away.
    account.state.lock().quota.set(vec![window("week fable", 100.0, later, Some("fable"))], None);
    assert!(account.cooling_until(model).is_none());
    clear();
    // Spent quota that neither a refusal nor a reading names is no limit to tell: its
    // length doesn't say which one it is.
    for until in [soon, later] {
        account.exhaust(model, until, "subscription quota exhausted: spent");
        let (status, headers, _) = ask_claude(&fixture, model).await;
        assert_eq!((status, limit(&headers)), (429, (None, None, None)));
        clear();
    }
    // Nor is a used-up window whose reset is not what the account waits for.
    account.state.lock().quota.set(vec![window("5h", 100.0, soon, None)], None);
    account.exhaust(model, later, "subscription quota exhausted: spent");
    let (status, headers, _) = ask_claude(&fixture, model).await;
    assert_eq!((status, limit(&headers)), (429, (None, None, None)));
    clear();
    assert_eq!(calls.lock().len(), 3);

    // An API key has no subscription limits to name.
    std::fs::remove_file(&file).unwrap();
    let mut cfg = fixture.cfg.clone();
    cfg.claude_api_key =
        vec![KeyEntry { api_key: "key".into(), base_url: Some(anthropic.url.clone()), ..Default::default() }];
    fixture.app.set_config(cfg);
    let key = fixture.app.pool.all().into_iter().find(|a| a.provider == crate::accounts::Provider::Claude).unwrap();
    assert!(!key.is_oauth());
    key.exhaust(model, later, "subscription quota exhausted: spent");
    let (status, headers, _) = ask_claude(&fixture, model).await;
    assert_eq!((status, limit(&headers)), (429, (None, None, None)));
}

/// Claude Code, with a key in a gateway's form, asks about the user's limits when it
/// starts: "quota", for one token, read only for the limit headers. Anthropic refuses that
/// message on a subscription (it carries no Claude Code prompt) with a bare 429 on every
/// account tried, and each refusal pauses the model there. So Fusebox answers it from the
/// pool, and no account hears of it. The same words under a plain key are a request.
#[tokio::test]
async fn claude_codes_quota_question_is_answered_from_the_pool() {
    const STATUS: &str = "anthropic-ratelimit-unified-status";
    const CLAIM: &str = "anthropic-ratelimit-unified-representative-claim";
    const RESET: &str = "anthropic-ratelimit-unified-reset";
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let model = "claude-opus-5-5";
    // How Anthropic answers the question on a subscription.
    let (anthropic, calls) = scripted(|_| {
        let error = json!({"type":"error","error":{"type":"rate_limit_error","message":"Error"}});
        (StatusCode::TOO_MANY_REQUESTS, Json(error)).into_response()
    })
    .await;
    let file = fixture.directory.join("claude.json");
    let subscription = json!({"type":"claude","access_token":"subscription","account_id":"account","email":"owner",
        "base_url":anthropic.url});
    std::fs::write(&file, subscription.to_string()).unwrap();
    fixture.app.reload_accounts();
    let account = fixture.app.pool.get("file:claude.json").unwrap();
    let gateway = format!("{}client-one", crate::server::GATEWAY_KEY_PREFIX);
    let question = || {
        json!({"model":model,"max_tokens":1,"messages":[{"role":"user","content":"quota"}],
        "metadata":{"user_id":"device"}})
    };
    let send = |key: String, bearer: bool, body: Value| {
        let request = reqwest::Client::new().post(format!("{}/v1/messages", fixture.proxy.url));
        let request = if bearer { request.bearer_auth(key) } else { request.header("x-api-key", key) };
        async move {
            let response = request.json(&body).send().await.unwrap();
            let (status, headers) = (response.status().as_u16(), response.headers().clone());
            (status, headers, response.json::<Value>().await.unwrap())
        }
    };
    let text = |headers: &HeaderMap, name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_string());
    let clear = || {
        let mut st = account.state.lock();
        st.cooldowns.clear();
        st.quota_cooldowns.clear();
        st.quota = Default::default();
    };

    // An account can take the model: allowed, an empty message, and nothing sent on.
    for bearer in [true, false] {
        let (status, headers, body) = send(gateway.clone(), bearer, question()).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(text(&headers, STATUS).as_deref(), Some("allowed"));
        assert_eq!((text(&headers, CLAIM), text(&headers, RESET)), (None, None));
        assert_eq!(
            (&body["type"], &body["role"], &body["model"]),
            (&json!("message"), &json!("assistant"), &json!(model))
        );
        assert_eq!((&body["content"], &body["usage"]["output_tokens"]), (&json!([]), &json!(0)));
        assert!(!body.to_string().contains("__fusebox"), "{body}");
    }
    assert!(calls.lock().is_empty(), "the question never reaches an account");
    assert!(account.cooling_until(model).is_none());

    // A spent subscription: what a request would be told, with the limit and its reset.
    let reset = chrono::Utc::now() + chrono::Duration::days(3);
    let pause = chrono::Utc::now() + chrono::Duration::hours(6);
    account.rate_limit(model, pause, "429: weekly limit");
    account.name_limit(model, pause, "seven_day", reset);
    let (status, headers, body) = send(gateway.clone(), true, question()).await;
    assert_eq!(status, 429, "{body}");
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(text(&headers, STATUS).as_deref(), Some("rejected"));
    assert_eq!(text(&headers, CLAIM).as_deref(), Some("seven_day"));
    assert_eq!(text(&headers, RESET), Some(reset.timestamp().to_string()));
    // The same answer as a request gets.
    let (asked_status, asked_headers, _) = ask_claude(&fixture, model).await;
    assert_eq!((asked_status, text(&asked_headers, RESET)), (429, text(&headers, RESET)));
    // A model no account serves is not there to ask about.
    let mut unknown = question();
    unknown["model"] = json!("no-such-model");
    assert_eq!(send(gateway.clone(), true, unknown).await.0, 404);
    assert!(calls.lock().is_empty());
    clear();

    // Anything else under that key is a request: more tokens, other words, a stream.
    let mut more = question();
    more["max_tokens"] = json!(16);
    assert_eq!(send(gateway.clone(), true, more).await.0, 429);
    assert_eq!(calls.lock().len(), 1, "sent on, and refused as Anthropic refuses it");
    assert!(account.cooling_until(model).is_some(), "which pauses the model on that account");
    clear();
    // And under a plain key, the question itself is one.
    assert_eq!(send("client-one".into(), true, question()).await.0, 429);
    assert_eq!(calls.lock().len(), 2);
}

#[test]
fn only_claude_codes_quota_question_is_taken_for_one() {
    use crate::proxy::asks_quota;
    let question = json!({"model":"m","max_tokens":1,"messages":[{"role":"user","content":"quota"}]});
    assert!(asks_quota(&question));
    let with = |change: fn(&mut Value)| {
        let mut body = question.clone();
        change(&mut body);
        asks_quota(&body)
    };
    assert!(with(|b| b["messages"][0]["content"] = json!([{"type":"text","text":"quota"}])));
    assert!(with(|b| b["metadata"] = json!({"user_id":"device"})));
    assert!(with(|b| b["stream"] = json!(false)));
    assert!(!with(|b| b["max_tokens"] = json!(2)));
    assert!(!with(|b| b["stream"] = json!(true)));
    assert!(!with(|b| b["tools"] = json!([])));
    assert!(!with(|b| b["messages"][0]["content"] = json!("quota?")));
    assert!(!with(|b| b["messages"][0]["role"] = json!("assistant")));
    assert!(!with(|b| b["messages"].as_array_mut().unwrap().push(json!({"role":"user","content":"quota"}))));
    assert!(!with(|b| b["messages"] = json!([])));
}

/// With several subscriptions away, the reset a Claude client is told is the one of the
/// account really back first. An account's pause can end long before its limit resets, so
/// the one whose pause ends first is not always that account.
#[tokio::test]
async fn a_pool_of_spent_subscriptions_tells_the_reset_of_the_one_back_first() {
    const CLAIM: &str = "anthropic-ratelimit-unified-representative-claim";
    const RESET: &str = "anthropic-ratelimit-unified-reset";
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let model = "claude-opus-5-5";
    for name in ["weekly", "session"] {
        let subscription = json!({"type":"claude","access_token":name,"account_id":name,"email":name,
            "base_url":fixture.provider.url});
        std::fs::write(fixture.directory.join(format!("{name}.json")), subscription.to_string()).unwrap();
    }
    fixture.app.reload_accounts();
    let account = |name: &str| fixture.app.pool.get(&format!("file:{name}.json")).unwrap();
    let (weekly, session) = (account("weekly"), account("session"));
    let now = chrono::Utc::now();
    let (minutes, hour, days) =
        (now + chrono::Duration::minutes(2), now + chrono::Duration::hours(1), now + chrono::Duration::days(3));
    let told = |headers: &HeaderMap| {
        let text = |name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_string());
        (text(CLAIM), text(RESET).map(|at| at.parse::<i64>().unwrap()))
    };

    // The weekly account's pause ends in two minutes, but its limit resets in three days.
    // The other's 5-hour limit resets in an hour: that is when the pool serves again.
    weekly.rate_limit(model, minutes, "429: weekly limit");
    weekly.name_limit(model, minutes, "seven_day", days);
    let spent = crate::quota::Window { name: "5h".into(), used: 100.0, resets_at: Some(hour), model: None };
    session.state.lock().quota.set(vec![spent], None);
    let (status, headers, _) = ask_claude(&fixture, model).await;
    assert_eq!((status, told(&headers)), (429, (Some("five_hour".into()), Some(hour.timestamp()))));

    // An account back sooner for a reason no limit names: the pool waits for no limit.
    session.state.lock().quota = Default::default();
    session.rate_limit(model, hour, "429: slow down");
    let (status, headers, _) = ask_claude(&fixture, model).await;
    assert_eq!((status, told(&headers)), (429, (None, None)));
    // An OpenAI client hears of that account's return, not of the pause ending first.
    let (status, body, retry_after) = ask(&fixture, None, json!({"model":model,"input":"question"})).await;
    assert_eq!((status, retry_after), (429, None));
    assert_eq!(body["error"]["resets_at"], hour.timestamp(), "{body}");
    assert!(fixture.mock.calls.lock().is_empty(), "paused subscriptions are not called");
}

/// A request still open when the time to finish runs out at shutdown would die with the
/// process: no record of it, and what it used lost. Fusebox ends it instead, a streamed
/// answer where it stands and a waiting one with a 503, and each is recorded as stopped
/// by Fusebox, not as a client that left, with the usage it had by then.
#[tokio::test]
async fn requests_open_when_the_drain_runs_out_are_ended_and_recorded() {
    use axum::body::{Body, Bytes};
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let anthropic = serve(axum::Router::new().route(
        "/v1/messages",
        post(|body: String| async move {
            if body.contains("never answered") {
                std::future::pending::<()>().await;
            }
            let events = Body::from_stream(async_stream::stream! {
                for value in [
                    json!({"type":"message_start","message":{"id":"msg_open","usage":{"input_tokens":20,"cache_read_input_tokens":80}}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
                ] {
                    yield Ok::<_, std::convert::Infallible>(Bytes::from(format!("data: {value}\n\n")));
                }
                std::future::pending::<()>().await;
            });
            ([("content-type", "text/event-stream")], events).into_response()
        }),
    ))
    .await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.clear();
    cfg.claude_api_key =
        vec![KeyEntry { api_key: "a".into(), base_url: Some(anthropic.url.clone()), ..Default::default() }];
    fixture.app.set_config(cfg);
    let ask = |prompt: &'static str, stream: bool| {
        reqwest::Client::new()
            .post(format!("{}/v1/messages", fixture.proxy.url))
            .header("x-api-key", "client-one")
            .json(&json!({"model":"claude-opus-5-5","max_tokens":16,"stream":stream,
                "messages":[{"role":"user","content":prompt}]}))
            .send()
    };
    let mut answer = ask("question", true).await.unwrap().bytes_stream();
    let mut received = String::new();
    while !received.contains("partial") {
        received.push_str(&String::from_utf8_lossy(&answer.next().await.unwrap().unwrap()));
    }
    let waiting = tokio::spawn(ask("never answered", false));
    let open = || fixture.app.stats.active.load(Ordering::Relaxed);
    while open() < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    fixture.app.cutoff.cancel();
    // The streamed answer ends where it stands, and the waiting request is told to try again.
    while let Some(chunk) = answer.next().await {
        received.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
    }
    assert!(!received.contains("message_stop"), "{received}");
    let last = received.trim_end().rsplit("\n\n").next().unwrap();
    assert!(last.starts_with("event: error\n") && last.contains(crate::proxy::STOPPED), "{last}");
    let waiting = waiting.await.unwrap().unwrap();
    assert_eq!(waiting.status(), 503);
    assert_eq!(waiting.headers()["retry-after"], "1");
    let body: Value = waiting.json().await.unwrap();
    assert_eq!(body["error"]["message"], "Fusebox is restarting; try again");

    let logs = fixture.logs(2).await;
    for log in &logs {
        assert_eq!(log.status, 499, "ended, not failed: no account is blamed");
        assert_eq!(log.failure_kind, Some("server_shutdown"));
        assert_eq!(log.error.as_deref(), Some(crate::proxy::STOPPED));
    }
    let streamed = logs.iter().find(|log| log.input_tokens > 0).expect("the streamed request keeps its usage");
    assert_eq!((streamed.input_tokens, streamed.cache_tokens, streamed.usage_completeness), (20, 80, "partial"));
    assert_eq!(open(), 0);
}

#[tokio::test]
async fn a_claude_key_out_of_credit_sits_out_and_its_refusal_is_repeated() {
    let fixture = Fixture::new(Routing::FillFirst, false).await;
    let empty = "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.";
    let (provider, calls) = scripted(move |account| {
        if account == "a" {
            let error = json!({"type":"error","error":{"type":"invalid_request_error","message":empty}});
            return (StatusCode::BAD_REQUEST, Json(error)).into_response();
        }
        Json(json!({"id":"message","type":"message","role":"assistant","model":"claude-sonnet-4-6",
            "content":[{"type":"text","text":account}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}))
        .into_response()
    })
    .await;
    let mut cfg = fixture.cfg.clone();
    cfg.claude_api_key = std::mem::take(&mut cfg.codex_api_key);
    for key in &mut cfg.claude_api_key {
        key.base_url = Some(provider.url.clone());
    }
    let ask = |format: &'static str| {
        let fixture = &fixture;
        async move {
            let request = reqwest::Client::new().post(format!("{}{format}", fixture.proxy.url));
            let response = if format == "/v1/messages" {
                request.header("x-api-key", "client-one").json(&json!({"model":"claude-sonnet-4-6","max_tokens":16,
                    "messages":[{"role":"user","content":"question"}]}))
            } else {
                request.bearer_auth("client-one").json(&json!({"model":"claude-sonnet-4-6","input":"question"}))
            }
            .send()
            .await
            .unwrap();
            (response.status().as_u16(), response.json::<Value>().await.unwrap())
        }
    };
    // With one key, the refusal is the answer; while the key sits out, it is given again
    // without asking Anthropic, in the client's own format.
    let mut one = cfg.clone();
    one.claude_api_key.truncate(1);
    fixture.app.set_config(one);
    let (status, body) = ask("/v1/messages").await;
    assert_eq!((status, body["error"]["message"].as_str()), (400, Some(empty)), "{body}");
    let (status, body) = ask("/v1/messages").await;
    assert_eq!((status, body["error"]["message"].as_str()), (400, Some(empty)), "{body}");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    let (status, body) = ask("/v1/responses").await;
    assert_eq!((status, body["error"]["message"].as_str()), (400, Some(empty)), "{body}");
    assert_eq!(calls.lock().len(), 1, "a key out of credit is not called again");
    let a = fixture.app.pool.all().into_iter().next().unwrap();
    let snapshot = a.snapshot();
    assert!(snapshot["cooldowns"]["*"].is_string(), "every model sits out: {snapshot}");
    assert!(snapshot["last_error"].as_str().unwrap().starts_with("API credit balance too low:"), "{snapshot}");
    let until = chrono::DateTime::parse_from_rfc3339(snapshot["last_error_until"].as_str().unwrap()).unwrap();
    let left = until.with_timezone(&chrono::Utc) - chrono::Utc::now();
    assert!(left > chrono::Duration::minutes(29) && left <= chrono::Duration::minutes(30));

    // With two, the request moves on to the other key.
    a.state.lock().cooldowns.clear();
    fixture.app.set_config(cfg);
    let (status, body) = ask("/v1/messages").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["content"][0]["text"], "b");
    assert_eq!(calls.lock()[1..], ["a", "b"]);
    let (status, body) = ask("/v1/messages").await;
    assert_eq!((status, &body["content"][0]["text"]), (200, &json!("b")));
    assert_eq!(calls.lock()[3..], ["b"], "the empty key sits out");
}

#[tokio::test]
async fn gemini_compaction_uses_a_native_route_or_refuses_before_sending() {
    let fixture = Fixture::new(Routing::FillFirst, false).await;
    let sent = Arc::new(AtomicU64::new(0));
    let calls = sent.clone();
    let gemini = serve(axum::Router::new().fallback(move || {
        calls.fetch_add(1, Ordering::Relaxed);
        async { StatusCode::BAD_REQUEST }
    }))
    .await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_websockets = true;
    cfg.gemini_api_key = vec![KeyEntry {
        api_key: "gemini".into(),
        base_url: Some(gemini.url.clone()),
        priority: 10,
        ..Default::default()
    }];
    cfg.model_groups.insert(
        "mixed".into(),
        crate::config::ModelGroup { models: vec!["gemini-4-neon".into(), "gpt-6.1-sol".into()], balance: false },
    );
    fixture.app.set_config(cfg.clone());
    let mut body = json!({"model":"gemini-4-neon", "input":[{"type":"message","role":"user","content":"question"},{"type":"compaction_trigger"}]});
    for stream in [false, true] {
        body["stream"] = stream.into();
        let (status, error) = fixture.request(None, body.clone()).await;
        assert_eq!(status, 400, "{error}");
        assert!(error["error"]["message"].as_str().unwrap().contains("remote_compaction"));
    }
    let mut socket = fixture.socket("compaction").await;
    let mut ws = body.clone();
    ws["type"] = "response.create".into();
    socket.send(tungstenite::Message::Text(ws.to_string().into())).await.unwrap();
    assert_eq!(ws_event(&mut socket).await["status"], 400);
    let replay = json!({"model":"gemini-4-neon","input":[{"type":"compaction","encrypted_content":"opaque"}]});
    assert_eq!(fixture.request(None, replay).await.0, 400);
    assert!(fixture.mock.calls.lock().is_empty());

    body["stream"] = false.into();
    body["model"] = "mixed".into();
    assert_eq!(fixture.request(None, body.clone()).await.0, 200);
    cfg.codex_api_key[0].models =
        vec![crate::config::ModelAlias { name: "gpt-6.1-sol".into(), alias: Some("gemini-4-neon".into()) }];
    fixture.app.set_config(cfg);
    body["model"] = "gemini-4-neon".into();
    assert_eq!(fixture.request(None, body).await.0, 200);
    assert_eq!(sent.load(Ordering::Relaxed), 0);
    let requests = fixture.mock.calls.lock();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|(_, b, _)| b["input"][1]["type"] == "compaction_trigger"));
}

#[tokio::test]
async fn kimi_and_meta_sit_out_codex_compaction() {
    let fixture = Fixture::new(Routing::FillFirst, false).await;
    let mut cfg = fixture.cfg.clone();
    let key = |name: &str| KeyEntry {
        api_key: name.into(),
        base_url: Some(format!("{}/v1", fixture.provider.url)),
        label: Some(name.into()),
        ..Default::default()
    };
    // Kimi goes first for its model, ahead of a Codex key serving it under another name.
    cfg.kimi_api_key = vec![KeyEntry { priority: 1, ..key("kimi") }];
    cfg.meta_api_key = vec![key("meta")];
    cfg.codex_api_key.truncate(1);
    cfg.codex_api_key[0].models =
        vec![crate::config::ModelAlias { name: "gpt-6.1-sol".into(), alias: Some("kimi-k3".into()) }];
    fixture.app.set_config(cfg);
    let compaction = |model: &str| json!({"model":model,"input":[{"type":"message","role":"user","content":"question"},{"type":"compaction_trigger"}]});
    // Without the trigger nothing changes: Kimi serves its model.
    assert_eq!(answer(&fixture.request(None, json!({"model":"kimi-k3","input":"question"})).await.1), "kimi");
    // With it, the request goes to the account that can compact.
    let (status, body) = fixture.request(None, compaction("kimi-k3")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(answer(&body), "a");
    // With none left, it is refused before any provider is called, and no account errs.
    let calls = fixture.mock.calls.lock().len();
    let (status, body) = fixture.request(None, compaction("muse-spark-1.3")).await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("remote_compaction = \"unsupported\""), "{body}");
    assert_eq!(fixture.mock.calls.lock().len(), calls);
    for account in fixture.app.pool.all() {
        assert_eq!(account.snapshot()["last_error"], Value::Null, "{}", account.label);
    }
}

#[tokio::test]
async fn codex_search_replay_retries_only_the_refused_body_once_on_the_same_account() {
    for stream in [false, true] {
        let fixture = Fixture::new(Routing::RoundRobin, false).await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let handler = move |headers: HeaderMap, Json(body): Json<Value>| {
            let repaired = body["tools"][1]["type"] == "web_search";
            seen.lock().push((account(&headers), body));
            async move {
                if !stream && repaired {
                    return Json(json!({"id":"repaired","status":"completed","output":[]})).into_response();
                }
                let error =
                    json!({"type":"error","status":502,"error":{"message":"Response protection is unavailable"}});
                if stream {
                    ([("content-type", "text/event-stream")], format!("data: {error}\n\n")).into_response()
                } else {
                    (StatusCode::BAD_GATEWAY, Json(error)).into_response()
                }
            }
        };
        let provider = serve(axum::Router::new().route("/v1/responses", post(handler))).await;
        codex_keys_at(&fixture, &provider, 2);
        let body = json!({"model":"gpt-6.1-sol","stream":stream,"input":[{"type":"web_search_call"}],
            "tools":[{"type":"function","name":"other","parameters":{"type":"object"}}]});
        let (status, _, _) = ask(&fixture, None, body.clone()).await;
        assert_eq!(status, if stream { 502 } else { 200 });
        let calls = calls.lock();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0].0, calls[1].0);
        assert_eq!(calls[0].1["tools"], body["tools"]);
        let mut expected = calls[0].1.clone();
        expected["tools"].as_array_mut().unwrap().push(json!({"type":"web_search"}));
        assert_eq!(calls[1].1, expected);
    }
}

#[tokio::test]
async fn codex_response_protection_refusals_are_answered_at_once() {
    let fixture = Fixture::new(Routing::FillFirst, false).await;
    let (provider, calls) = scripted(|_| {
        let error =
            json!({"error":{"message":"Response protection is unavailable for this request","type":"server_error"}});
        (StatusCode::BAD_GATEWAY, Json(error)).into_response()
    })
    .await;
    codex_keys_at(&fixture, &provider, 2);
    let (status, body, retry_after) = ask(&fixture, Some("task"), prompt()).await;
    assert_eq!((status, retry_after), (502, None), "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("Response protection is unavailable"));
    assert_eq!(calls.lock().len(), 1, "no retry on this account or another");
    for account in fixture.app.pool.all() {
        assert_eq!(account.snapshot()["last_error"], Value::Null, "the account is fine");
    }
    assert_eq!(fixture.logs(1).await[0].failure_kind, Some("response_protection_unavailable"));
}

#[tokio::test]
async fn overload_errors_expire_without_another_inference_over_http_and_streams() {
    for (mode, expected_status) in [(8, 529), (9, 503)] {
        let fixture = Fixture::new(Routing::RoundRobin, false).await;
        assert_eq!(answer(&fixture.request(Some("task"), prompt()).await.1), "a");
        let account = fixture.app.pool.all().into_iter().find(|a| a.label == "a").unwrap();
        fixture.mock.mode.store(mode, Ordering::Relaxed);
        let (status, body) = fixture.request(Some("task"), prompt()).await;
        assert_eq!(status, 200);
        assert_eq!(answer(&body), "b", "another account answers the failed request");
        let snapshot = account.snapshot();
        assert!(snapshot["last_error"].as_str().unwrap().starts_with(&format!("{expected_status}:")));
        let until = chrono::DateTime::parse_from_rfc3339(snapshot["last_error_until"].as_str().unwrap())
            .unwrap()
            .with_timezone(&chrono::Utc);
        let now = chrono::Utc::now();
        assert!(until > now && until <= now + chrono::Duration::seconds(30));
        let calls = fixture.mock.calls.lock().len();
        assert_eq!(account.state.lock().last_error(until), None, "no successful inference is required");
        assert_eq!(fixture.mock.calls.lock().len(), calls);
        fixture.mock.mode.store(0, Ordering::Relaxed);
        assert_eq!(answer(&fixture.request(Some("task"), prompt()).await.1), "a", "the session keeps its account");
        assert_eq!(account.snapshot()["last_error"], Value::Null);
        assert_eq!(account.snapshot()["last_error_until"], Value::Null);
    }
}

/// Anthropic's overload often arrives as an `error` event in a stream it already opened
/// with a 200, before any text. The client has seen nothing, so the same account is asked
/// again with growing waits: the session keeps its account and prompt cache, and a lone
/// account rides out a short burst instead of failing at once. Only an overload that
/// outlasts the retries reaches the client, or moves the request to another account.
#[tokio::test]
async fn an_overload_rides_out_on_the_same_account_over_http_and_streams() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    // How many more calls are refused as overloaded, and whether inside a stream.
    let overloads = Arc::new(Mutex::new(0u64));
    let in_stream = Arc::new(AtomicBool::new(true));
    let (anthropic, calls) = scripted({
        let (overloads, in_stream) = (overloads.clone(), in_stream.clone());
        move |account| {
            let overloaded = account == "a" && {
                let mut left = overloads.lock();
                let met = *left > 0;
                *left = left.saturating_sub(1);
                met
            };
            let error = json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}});
            if overloaded && !in_stream.load(Ordering::Relaxed) {
                return (StatusCode::from_u16(529).unwrap(), Json(error)).into_response();
            }
            let start = json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant",
                "model":"claude-opus-5-5","content":[],"usage":{"input_tokens":1,"output_tokens":0}}});
            let mut events = vec![("message_start", start)];
            if overloaded {
                events.push(("error", error));
            } else {
                events.extend([
                    (
                        "content_block_start",
                        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    ),
                    (
                        "content_block_delta",
                        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":account}}),
                    ),
                    ("content_block_stop", json!({"type":"content_block_stop","index":0})),
                    (
                        "message_delta",
                        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
                    ),
                    ("message_stop", json!({"type":"message_stop"})),
                ]);
            }
            let sse: String =
                events.into_iter().map(|(name, data)| format!("event: {name}\ndata: {data}\n\n")).collect();
            ([("content-type", "text/event-stream")], sse).into_response()
        }
    })
    .await;
    let mut cfg = fixture.cfg.clone();
    cfg.claude_api_key = std::mem::take(&mut cfg.codex_api_key);
    for key in &mut cfg.claude_api_key {
        key.base_url = Some(anthropic.url.clone());
    }
    let mut one = cfg.clone();
    one.claude_api_key.truncate(1);
    let ask = || async {
        let response = reqwest::Client::new()
            .post(format!("{}/v1/messages", fixture.proxy.url))
            .header("x-api-key", "client-one")
            .header("x-claude-code-session-id", "task")
            .json(&json!({"model":"claude-opus-5-5","max_tokens":16,"stream":true,
                "messages":[{"role":"user","content":"question"}]}))
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    };
    let answered_by = |text: &str| {
        text.lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .find_map(|v| v["delta"]["text"].as_str().map(String::from))
    };
    let called = |from: usize| calls.lock()[from..].to_vec();

    // One account, four overloads in a row, inside the stream and over plain HTTP: it answers.
    fixture.app.set_config(one.clone());
    for stream in [true, false] {
        in_stream.store(stream, Ordering::Relaxed);
        *overloads.lock() = 4;
        let before = calls.lock().len();
        let (status, text) = ask().await;
        assert_eq!(status, 200, "stream {stream}: {text}");
        assert_eq!(answered_by(&text).as_deref(), Some("a"), "{text}");
        assert_eq!(called(before), ["a"; 5], "stream {stream}");
        let account = fixture.app.pool.all().into_iter().next().unwrap();
        assert_eq!(account.snapshot()["last_error"], Value::Null, "a ridden-out overload marks nothing");
    }

    // With two accounts the session stays on its own through a short burst...
    fixture.app.set_config(cfg);
    in_stream.store(true, Ordering::Relaxed);
    *overloads.lock() = 2;
    let before = calls.lock().len();
    let (status, text) = ask().await;
    assert_eq!((status, answered_by(&text).as_deref()), (200, Some("a")), "{text}");
    assert_eq!(called(before), ["a"; 3]);
    // ...and moves on only once the overload outlasts every retry.
    *overloads.lock() = u64::MAX;
    let before = calls.lock().len();
    let (status, text) = ask().await;
    assert_eq!((status, answered_by(&text).as_deref()), (200, Some("b")), "{text}");
    assert_eq!(called(before), ["a", "a", "a", "a", "a", "a", "b"], "one call and five retries");

    // Alone, a lasting overload reaches the client as Anthropic's own 529.
    fixture.app.set_config(one);
    let before = calls.lock().len();
    let (status, text) = ask().await;
    assert_eq!(status, 529, "{text}");
    assert!(text.contains("overloaded"), "{text}");
    assert_eq!(called(before), ["a"; 6]);
}

#[tokio::test]
async fn connection_errors_expire_without_another_inference() {
    use tokio::io::AsyncReadExt;

    for accepted in [false, true] {
        for failover in [false, true] {
            let fixture = Fixture::new(Routing::FillFirst, false).await;
            // Keep the port reserved even when nothing is listening on it.
            let mut socket = Some(tokio::net::TcpSocket::new_v4().unwrap());
            socket.as_ref().unwrap().bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let address = socket.as_ref().unwrap().local_addr().unwrap();
            let calls = Arc::new(AtomicU64::new(0));
            let _peer = if accepted {
                let listener = socket.take().unwrap().listen(4).unwrap();
                let calls = calls.clone();
                Some(Server {
                    url: format!("http://{address}"),
                    task: tokio::spawn(async move {
                        loop {
                            let (mut connection, _) = listener.accept().await.unwrap();
                            let mut request = [0; 4096];
                            assert!(connection.read(&mut request).await.unwrap() > 0);
                            calls.fetch_add(1, Ordering::Relaxed);
                            // Close after receiving the request, before sending response headers.
                        }
                    }),
                })
            } else {
                None
            };
            let mut cfg = fixture.cfg.clone();
            cfg.proxy_url = "direct".into();
            cfg.codex_api_key[0].base_url = Some(format!("http://{address}/v1"));
            if !failover {
                cfg.codex_api_key.truncate(1);
            }
            fixture.app.set_config(cfg);
            let account = fixture.app.pool.all().into_iter().find(|a| a.label == "a").unwrap();
            let before = chrono::Utc::now();
            let (status, body) = fixture.request(Some("connection-error"), prompt()).await;
            assert_eq!(status, if failover { 200 } else { 502 });
            if failover {
                assert_eq!(answer(&body), "b");
            }
            let snapshot = account.snapshot();
            let error = snapshot["last_error"].as_str().unwrap();
            assert!(error.starts_with("upstream connection failed:"), "{error}");
            let until = chrono::DateTime::parse_from_rfc3339(snapshot["last_error_until"].as_str().unwrap())
                .unwrap()
                .with_timezone(&chrono::Utc);
            assert!(until >= before + chrono::Duration::seconds(30));
            assert!(until <= chrono::Utc::now() + chrono::Duration::seconds(30));
            assert_eq!(snapshot["cooldowns"], json!({}), "connection errors do not pause routing");
            let log = fixture.logs(1).await.pop().unwrap();
            let attempts = if accepted { 1 } else { 2 };
            assert_eq!(log.attempts, attempts + u32::from(failover));
            if !failover {
                // A bound port that isn't listening refuses on Linux; macOS drops the SYN.
                let refused =
                    if !accepted && cfg!(target_os = "macos") { "upstream_timeout" } else { "upstream_connect" };
                assert_eq!(log.failure_kind, Some(refused));
                assert_eq!(log.error.as_deref(), Some(error));
            }
            assert_eq!(calls.load(Ordering::Relaxed), u64::from(accepted));
            assert_eq!(account.state.lock().last_error(until - chrono::Duration::milliseconds(1)), Some(error));
            assert_eq!(account.state.lock().last_error(until), None, "an idle account needs no recovery inference");
            assert_eq!(fixture.mock.calls.lock().len(), usize::from(failover));
            assert_eq!(fixture.app.stats.recent.lock().back().unwrap().error, log.error);
        }
    }
}

#[tokio::test]
async fn quota_headers_and_stream_errors_trigger_migration() {
    // A used-up limit reported inside a 200 stream, before any content, moves this very
    // request to the next account; one reported in headers moves the next request.
    for mode in [4, 5] {
        let fixture = Fixture::new(Routing::RoundRobin, false).await;
        fixture.mock.mode.store(mode, Ordering::Relaxed);
        let (status, body) = fixture.request(Some("task"), prompt()).await;
        assert_eq!(status, 200, "mode {mode}");
        assert_eq!(answer(&body), if mode == 4 { "b" } else { "a" }, "mode {mode}");
        fixture.mock.mode.store(0, Ordering::Relaxed);
        assert_eq!(answer(&fixture.request(Some("task"), prompt()).await.1), "b");
    }
}

#[tokio::test]
async fn response_ids_continue_the_task_without_session_headers_and_replay_full_input() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let first = fixture.request(None, prompt()).await.1;
    assert_eq!(answer(&first), "a");
    let first_log = fixture.logs(1).await.pop().unwrap();
    // No session id: the conversation is recognised by its first message and assigned.
    assert_eq!(first_log.session_source, Some(crate::affinity::INFERRED_SOURCE));
    assert_eq!(first_log.routing_warning, Some("inferred_session"));
    assert_eq!(first_log.routing_reason, Some("new_session"));
    fixture.mock.mode.store(1, Ordering::Relaxed);
    let body = json!({"model":"gpt-6.1-sol","previous_response_id":first["id"],"input":"next"});
    let (status, next) = fixture.request(None, body).await;
    assert_eq!(status, 200);
    assert_eq!(answer(&next), "b");
    let next_log = fixture.logs(2).await.pop().unwrap();
    assert_eq!(next_log.session_id, first_log.session_id);
    assert_eq!(next_log.session_source, Some("previous_response_id"));
    assert_eq!(next_log.routing_warning, Some("response_id_only"));
    // The continuation found the first turn's assignment used up and moved it.
    assert_eq!(next_log.routing_reason, Some("quota_exhausted"));
    {
        let calls = fixture.mock.calls.lock();
        let (_, sent, _) = calls.last().unwrap();
        assert!(sent["previous_response_id"].is_null());
        assert_eq!(sent["input"].as_array().unwrap().len(), 3);
    }
    assert_eq!(
        fixture.request(None, json!({"model":"gpt-6.1-sol","previous_response_id":"external", "input":"next"})).await.0,
        200
    );
    // With no user message to go on, a generated id still threads later continuations.
    let tool_output =
        json!({"model":"gpt-6.1-sol","input":[{"type":"function_call_output","call_id":"call","output":"ok"}]});
    assert_eq!(fixture.request(None, tool_output).await.0, 200);
    let logs = fixture.logs(4).await;
    for log in &logs[2..] {
        assert_eq!(log.session_source, Some("generated_response"));
        assert_eq!(log.routing_warning, Some("missing_session_id"));
    }
}

#[tokio::test]
async fn websocket_fallback_and_reconnect_share_http_assignments_and_history() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let first = fixture.request(Some("task"), prompt()).await.1;
    let mut socket = fixture.socket("task").await;
    let next =
        turn(&mut socket, json!({"model":"gpt-6.1-sol","previous_response_id":first["id"],"input":"next"})).await;
    socket.close(None).await.unwrap();
    let mut socket = fixture.socket("task").await;
    turn(&mut socket, json!({"model":"gpt-6.1-sol","previous_response_id":next["id"],"input":"last"})).await;
    assert!(fixture.mock.calls.lock().iter().all(|(account, _, _)| account == "a"));
    assert_eq!(fixture.mock.calls.lock().last().unwrap().1["input"].as_array().unwrap().len(), 5);
    let logs = fixture.logs(3).await;
    for log in &logs {
        assert_eq!(log.session_id, logs[0].session_id);
        assert!(log.session_id.is_some());
        assert_eq!(log.session_source, Some("thread-id"));
        assert_eq!(log.routing_warning, None);
    }
    for log in &logs[1..] {
        assert_eq!(log.transport, "ws");
        assert_eq!(log.routing_reason, Some("session_reused"));
    }
}

#[tokio::test]
async fn native_websocket_idle_ping_is_answered_before_next_turn_and_reuses_connection() {
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    let mut peer = fixture.control_ws();
    let mut socket = fixture.socket("idle-ping").await;
    let first = turn(&mut socket, prompt()).await;
    client_ping(&mut socket).await;
    let ping = b"idle-upstream-ping".to_vec();
    peer.commands.send(WsCommand::Ping(ping.clone())).unwrap();
    assert_eq!(peer.observe().await, WsObservation::Pong(ping));
    // No new request has been sent while the provider waits for its Pong.
    assert_eq!(fixture.mock.calls.lock().len(), 1);
    turn(&mut socket, json!({"model":"gpt-6.1-sol", "previous_response_id":first["id"], "input":"next"})).await;
    assert_eq!(fixture.mock.ws_connections.load(Ordering::Relaxed), 1);
    let calls = fixture.mock.calls.lock();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|(account, _, transport)| account == "a" && *transport == "ws"));
    assert_eq!(calls[1].1["previous_response_id"], first["id"]);
    assert_eq!(calls[1].1["input"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn native_websocket_reconnects_for_a_new_account_but_keeps_token_refreshes() {
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    let mut socket = fixture.socket("account-identity").await;
    let first = turn(&mut socket, prompt()).await;
    assert_eq!(fixture.mock.calls.lock()[0].0, "a");
    client_ping(&mut socket).await;
    let file = fixture.directory.join("a.json");
    let credentials = |token: &str, id: Option<&str>| {
        json!({"type":"codex","access_token":token,"account_id":id,"email":"a",
            "base_url":format!("{}/v1", fixture.provider.url)})
        .to_string()
    };
    std::fs::write(&file, credentials("refreshed", None)).unwrap();
    fixture.app.reload_accounts();
    let second =
        turn(&mut socket, json!({"model":"gpt-6.1-sol","previous_response_id":first["id"],"input":"next"})).await;
    assert_eq!(fixture.mock.calls.lock()[1].0, "a");
    assert_eq!(fixture.mock.ws_connections.load(Ordering::Relaxed), 1);
    client_ping(&mut socket).await;
    std::fs::write(&file, credentials("replacement", Some("different-account"))).unwrap();
    fixture.app.reload_accounts();
    turn(&mut socket, json!({"model":"gpt-6.1-sol","previous_response_id":second["id"],"input":"next"})).await;
    assert_eq!(fixture.mock.ws_connections.load(Ordering::Relaxed), 2);
    let calls = fixture.mock.calls.lock();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].0, "replacement");
    assert!(calls.iter().all(|(_, _, transport)| *transport == "ws"));
    assert!(calls[2].1.get("previous_response_id").is_none(), "the new account must receive local history");
    assert!(calls[2].1["input"].as_array().unwrap().len() > 1);
}

#[tokio::test]
async fn native_ws_401_retries_a_rotated_token_on_the_same_account_with_full_history() {
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    let mut socket = fixture.socket("token-rotation").await;
    let first = turn(&mut socket, prompt()).await;
    client_ping(&mut socket).await;
    let account = fixture.app.pool.get("file:a.json").unwrap();
    if let crate::accounts::Credential::OAuth(o) = &mut *account.cred.write() {
        o.access_token = "rotated".into();
    }
    fixture.mock.mode.store(6, Ordering::Relaxed);
    let next =
        json!({"type":"response.create","model":"gpt-6.1-sol","previous_response_id":first["id"],"input":"next"});
    socket.send(tungstenite::Message::Text(next.to_string().into())).await.unwrap();
    let created = ws_event(&mut socket).await;
    assert_eq!(created["type"], "response.created");
    assert_ne!(created["response"]["id"], "stale");
    assert_eq!(ws_event(&mut socket).await["delta"], "rotated");
    assert_eq!(ws_event(&mut socket).await["type"], "response.completed");
    let calls = fixture.mock.calls.lock();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1].0, "a");
    assert_eq!(calls[2].0, "rotated");
    assert_eq!(calls[2].2, "ws");
    assert!(calls[2].1["previous_response_id"].is_null());
    assert_eq!(calls[2].1["input"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn native_websocket_idle_disconnects_reconnect_and_replay_tool_and_reasoning_history() {
    for command in [WsCommand::Close, WsCommand::Drop] {
        let fixture = Fixture::new(Routing::RoundRobin, true).await;
        fixture.mock.ws_rich_output.store(true, Ordering::Relaxed);
        let mut peer = fixture.control_ws();
        let mut socket = fixture.socket("idle-disconnect").await;
        let first = turn(&mut socket, prompt()).await;
        client_ping(&mut socket).await;
        let expected = if matches!(command, WsCommand::Close) { WsObservation::Closed } else { WsObservation::Dropped };
        peer.commands.send(command).unwrap();
        assert_eq!(peer.observe().await, expected);
        // Exercise the client side while the proxy services the dropped upstream.
        client_ping(&mut socket).await;
        let input = json!([
            {"type":"function_call_output", "call_id":"call_local", "output":"tool result"},
            {"type":"message", "role":"user", "content":[{"type":"input_text", "text":"continue"}]}
        ]);
        turn(&mut socket, json!({"model":"gpt-6.1-sol", "previous_response_id":first["id"], "input":input})).await;
        assert_eq!(fixture.mock.ws_connections.load(Ordering::Relaxed), 2);
        let calls = fixture.mock.calls.lock();
        assert_eq!(calls.len(), 2, "the turn must not be retried through HTTP");
        assert!(calls.iter().all(|(account, _, transport)| account == "a" && *transport == "ws"));
        let replay = &calls[1].1;
        assert!(replay["previous_response_id"].is_null());
        let items = replay["input"].as_array().unwrap();
        assert_eq!(items.len(), 6, "{items:?}");
        assert_eq!(items[0]["content"][0]["text"], "question");
        let reasoning = items.iter().find(|item| item["type"] == "reasoning").unwrap();
        assert_eq!(reasoning["encrypted_content"], "local-encrypted-reasoning");
        assert_eq!(reasoning["summary"][0]["text"], "tool planning");
        let tool = items.iter().find(|item| item["type"] == "function_call").unwrap();
        assert_eq!(tool["call_id"], "call_local");
        assert_eq!(tool["name"], "lookup");
        assert_eq!(tool["arguments"], "{\"query\":\"local\"}");
        assert!(items.iter().any(|item| item["role"] == "assistant" && item["content"][0]["text"] == "a"));
        assert_eq!(&items[4..], input.as_array().unwrap());
        assert!(items.iter().all(|item| item["id"].is_null()));
    }
}

#[tokio::test]
async fn native_websocket_partial_stream_failure_is_reported_without_replay() {
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    let mut socket = fixture.socket("partial-stream").await;
    let first = turn(&mut socket, prompt()).await;
    *fixture.mock.ws_mode.lock() = WsMode::Partial;
    let body = json!({"type":"response.create", "model":"gpt-6.1-sol", "previous_response_id":first["id"], "input":"failed turn"});
    socket.send(tungstenite::Message::Text(body.to_string().into())).await.unwrap();
    assert_eq!(ws_event(&mut socket).await["type"], "response.created");
    let delta = ws_event(&mut socket).await;
    assert_eq!(delta["type"], "response.output_text.delta");
    assert_eq!(delta["delta"], "a");
    let failure = ws_event(&mut socket).await;
    assert_eq!(failure["type"], "error");
    assert_eq!(failure["status"], 502);
    assert_eq!(failure["error"]["type"], "upstream_error");
    assert_eq!(fixture.mock.calls.lock().len(), 2);
    assert_eq!(fixture.mock.ws_connections.load(Ordering::Relaxed), 1);
    let logs = fixture.logs(2).await;
    assert_eq!(logs[1].status, 502);
    assert!(logs[1].error.as_ref().unwrap().contains("websocket"));
    *fixture.mock.ws_mode.lock() = WsMode::Normal;
    turn(&mut socket, json!({"model":"gpt-6.1-sol", "previous_response_id":first["id"], "input":"retry explicitly"}))
        .await;
    assert_eq!(fixture.mock.ws_connections.load(Ordering::Relaxed), 2);
    let calls = fixture.mock.calls.lock();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|(_, _, transport)| *transport == "ws"));
    assert!(calls[2].1["previous_response_id"].is_null());
    assert_eq!(calls[2].1["input"].as_array().unwrap().len(), 3);
    assert!(!calls[2].1["input"].to_string().contains("failed turn"));
}

#[tokio::test]
async fn native_websocket_idle_quota_events_update_routing_without_overwriting_newer_quota() {
    for newer_epoch in [false, true] {
        let fixture = Fixture::new(Routing::RoundRobin, true).await;
        let mut peer = fixture.control_ws();
        let mut socket = fixture.socket("idle-quota").await;
        let first = turn(&mut socket, prompt()).await;
        let log = fixture.logs(1).await.pop().unwrap();
        let account = fixture.app.pool.all().into_iter().find(|a| a.id == log.routing_attempts[0].account_id).unwrap();
        if newer_epoch {
            account.state.lock().quota_epoch += 1;
        }
        peer.commands.send(WsCommand::Data(json!({
            "type":"codex.rate_limits", "rate_limits":{"primary":{"window_minutes":300, "used_percent":100.0, "reset_after_seconds":3600}}
        }))).unwrap();
        // A Pong proves the preceding rate-limit frame was serviced during idle.
        peer.commands.send(WsCommand::Ping(b"quota-barrier".to_vec())).unwrap();
        assert_eq!(peer.observe().await, WsObservation::Pong(b"quota-barrier".to_vec()));
        {
            let state = account.state.lock();
            if newer_epoch {
                assert!(state.quota.windows.is_empty());
            } else {
                assert_eq!(state.quota.windows[0].used, 100.0);
            }
        }
        turn(&mut socket, json!({"model":"gpt-6.1-sol", "previous_response_id":first["id"], "input":"next"})).await;
        let calls = fixture.mock.calls.lock();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].2, "ws");
        if newer_epoch {
            assert_eq!(calls[1].0, "a");
            assert_eq!(calls[1].1["previous_response_id"], first["id"]);
        } else {
            assert_eq!(calls[1].0, "b");
            assert!(calls[1].1["previous_response_id"].is_null());
            assert_eq!(calls[1].1["input"].as_array().unwrap().len(), 3);
        }
    }
}

#[tokio::test]
async fn native_websocket_unexpected_idle_frames_retire_connection_without_rewriting_history() {
    for kind in ["error", "response.completed"] {
        let fixture = Fixture::new(Routing::RoundRobin, true).await;
        let mut peer = fixture.control_ws();
        let mut socket = fixture.socket("idle-unexpected").await;
        let first = turn(&mut socket, prompt()).await;
        peer.commands.send(WsCommand::Data(json!({"type":kind, "response":{"id":"unexpected"}}))).unwrap();
        assert_eq!(peer.observe().await, WsObservation::Dropped);
        turn(&mut socket, json!({"model":"gpt-6.1-sol", "previous_response_id":first["id"], "input":"next"})).await;
        assert_eq!(fixture.mock.ws_connections.load(Ordering::Relaxed), 2);
        let calls = fixture.mock.calls.lock();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|(_, _, transport)| *transport == "ws"));
        assert!(calls[1].1["previous_response_id"].is_null());
        assert_eq!(calls[1].1["input"].as_array().unwrap().len(), 3);
        assert_eq!(calls[1].1["input"][0]["content"][0]["text"], "question");
    }
}

#[tokio::test]
async fn native_websocket_busy_idle_upstream_does_not_starve_next_turn() {
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    let mut peer = fixture.control_ws();
    let mut socket = fixture.socket("idle-flood").await;
    let first = turn(&mut socket, prompt()).await;
    peer.commands.send(WsCommand::Flood).unwrap();
    assert_eq!(peer.observe().await, WsObservation::Flooding);
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        turn(&mut socket, json!({"model":"gpt-6.1-sol", "previous_response_id":first["id"], "input":"next"})),
    )
    .await
    .expect("continuous upstream frames starved a ready client turn");
    let connections = fixture.mock.ws_connections.load(Ordering::Relaxed);
    assert!(matches!(connections, 1 | 2));
    let calls = fixture.mock.calls.lock();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|(account, _, transport)| account == "a" && *transport == "ws"));
    // TCP may leave fewer than the drain limit ready. Both healthy reuse and retirement are valid.
    if connections == 1 {
        assert_eq!(calls[1].1["previous_response_id"], first["id"]);
        assert_eq!(calls[1].1["input"].as_array().unwrap().len(), 1);
    } else {
        assert!(calls[1].1["previous_response_id"].is_null());
        assert_eq!(calls[1].1["input"].as_array().unwrap().len(), 3);
    }
}

#[tokio::test]
async fn native_websocket_dropped_connection_never_runs_a_turn_twice() {
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    *fixture.mock.ws_mode.lock() = WsMode::DropOnHandshake;
    let mut socket = fixture.socket("dropped-upstream").await;
    // TCP buffering decides whether the drop fails the send (macOS and Linux, usually) or is
    // only seen on the next read (Windows can buffer the whole message). A failed send never
    // reached upstream, so HTTP serves the turn once; after a complete send the turn may have
    // run, so it is reported and never replayed.
    let body = json!({"type":"response.create", "model":"gpt-6.1-sol", "input":"x".repeat(16 * 1024 * 1024)});
    socket.send(tungstenite::Message::Text(body.to_string().into())).await.unwrap();
    let served = loop {
        let event = ws_event(&mut socket).await;
        if event["type"] == "error" {
            assert_eq!(event["status"], 502, "{event}");
            assert_eq!(event["error"]["type"], "upstream_error");
            break false;
        }
        if event["type"] == "response.completed" {
            break true;
        }
    };
    assert_eq!(fixture.mock.ws_connections.load(Ordering::Relaxed), 1);
    {
        let calls = fixture.mock.calls.lock();
        if served {
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].2, "http");
        } else {
            assert!(calls.is_empty(), "a completed send must not be replayed over HTTP");
        }
    }
    let logs = fixture.logs(1).await;
    assert_eq!(logs[0].status, if served { 200 } else { 502 });
    assert_eq!(logs[0].transport, "ws");
}

#[tokio::test]
async fn native_websocket_reconnect_replays_history_and_quota_failover_stays_on_replacement() {
    for routing in [Routing::LeastUsed, Routing::SmartQuota, Routing::RoundRobin, Routing::FillFirst] {
        let fixture = Fixture::new(routing, true).await;
        let mut socket = fixture.socket("task").await;
        let first = turn(&mut socket, prompt()).await;
        let second =
            turn(&mut socket, json!({"model":"gpt-6.1-sol","previous_response_id":first["id"],"input":"second"})).await;
        assert_eq!(fixture.mock.calls.lock().last().unwrap().1["previous_response_id"], first["id"]);
        socket.close(None).await.unwrap();
        let mut socket = fixture.socket("task").await;
        let third =
            turn(&mut socket, json!({"model":"gpt-6.1-sol","previous_response_id":second["id"],"input":"third"})).await;
        assert!(fixture.mock.calls.lock().last().unwrap().1["previous_response_id"].is_null());
        assert_eq!(fixture.mock.calls.lock().last().unwrap().1["input"].as_array().unwrap().len(), 5);
        fixture.mock.mode.store(1, Ordering::Relaxed);
        let fourth =
            turn(&mut socket, json!({"model":"gpt-6.1-sol","previous_response_id":third["id"],"input":"fourth"})).await;
        assert_eq!(fixture.mock.calls.lock().last().unwrap().0, "b");
        fixture.recover();
        turn(&mut socket, json!({"model":"gpt-6.1-sol","previous_response_id":fourth["id"],"input":"last"})).await;
        {
            let calls = fixture.mock.calls.lock();
            assert_eq!(calls.last().unwrap().0, "b");
            assert_eq!(calls.last().unwrap().2, "ws");
            assert_eq!(calls.last().unwrap().1["input"].as_array().unwrap().len(), 9);
        }
        // Quota exhaustion records the failed native turn and its successful HTTP fallback.
        let logs = fixture.logs(6).await;
        for log in &logs {
            assert_eq!(log.session_id, logs[0].session_id);
            assert!(log.session_id.is_some());
            assert_eq!(log.session_source, Some("thread-id"));
            assert_eq!(log.routing_strategy, routing);
            assert_eq!(log.routing_warning, None);
            assert_eq!(log.transport, "ws");
        }
        assert_eq!(logs[0].routing_reason, Some("new_session"));
        let migration = logs.iter().find(|log| log.routing_reason == Some("quota_exhausted")).unwrap();
        assert_eq!(migration.status, 200);
        let attempts = &migration.routing_attempts;
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].transport, Some("ws"));
        assert_eq!(attempts[0].account_id, logs[0].routing_attempts[0].account_id);
        assert_eq!(attempts[0].status, Some(429));
        assert_eq!(attempts[1].reason, "quota_exhausted");
        assert_eq!(attempts[1].previous_account, Some(logs[0].routing_attempts[0].account_id.clone()));
        assert_eq!(attempts[1].status, Some(200));
        assert_eq!(logs.last().unwrap().routing_reason, Some("session_reused"));
    }
}

#[tokio::test]
async fn authentication_scopes_prevent_cross_client_pins_and_accept_query_keys() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    assert_eq!(answer(&fixture.request(Some("task"), prompt()).await.1), "a");
    let response: Value = reqwest::Client::new()
        .post(format!("{}/v1/responses?key=client-one", fixture.proxy.url))
        .header("thread-id", "task")
        .json(&prompt())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(answer(&response), "a");
    // Neither the Fusebox scope header nor its pre-rename name can borrow another client's pins.
    for name in ["x-fusebox-client-scope", "x-cliproxy-client-scope"] {
        let response: Value = reqwest::Client::new()
            .post(format!("{}/v1/responses", fixture.proxy.url))
            .bearer_auth("client-two")
            .header("thread-id", "task")
            .header(name, crate::affinity::scope_for_key(Some("client-one")))
            .json(&prompt())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(answer(&response), "b", "{name}");
    }
}

#[tokio::test]
async fn fusebox_session_headers_and_their_legacy_names_pin_the_same_session() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let first = fixture.request_with(&[("x-fusebox-session-id", "task")], prompt()).await;
    assert_eq!(answer(&first), "a");
    let legacy = fixture.request_with(&[("x-cliproxy-session-id", "task")], prompt()).await;
    assert_eq!(answer(&legacy), "a");
    // With both present the Fusebox name wins: "other" is a new session, so it takes the next account.
    let both =
        fixture.request_with(&[("x-fusebox-session-id", "other"), ("x-cliproxy-session-id", "task")], prompt()).await;
    assert_eq!(answer(&both), "b");
    let logs = fixture.logs(3).await;
    assert_eq!(logs[0].session_source, Some("x-fusebox-session-id"));
    assert_eq!(logs[1].session_source, Some("x-cliproxy-session-id"));
    assert_eq!(logs[1].session_id, logs[0].session_id);
    assert_eq!(logs[1].routing_reason, Some("session_reused"));
    assert_eq!(logs[2].session_source, Some("x-fusebox-session-id"));
    assert_ne!(logs[2].session_id, logs[0].session_id);
    assert_eq!(logs[2].routing_reason, Some("new_session"));
}

#[tokio::test]
async fn compaction_uses_the_tasks_account_and_configuration_changes_do_not_move_it() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let first = fixture.request(Some("task"), prompt()).await.1;
    let mut cfg = fixture.cfg.clone();
    cfg.routing = Routing::LeastUsed;
    fixture.app.set_config(cfg);
    let response: Value = reqwest::Client::new()
        .post(format!("{}/v1/responses/compact", fixture.proxy.url))
        .bearer_auth("client-one")
        .header("thread-id", "task")
        .json(&prompt())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(answer(&response), answer(&first));
    let logs = fixture.logs(2).await;
    assert_eq!(logs[1].session_id, logs[0].session_id);
    assert!(logs[1].session_id.is_some());
    assert_eq!(logs[1].session_source, Some("thread-id"));
    assert_eq!(logs[1].routing_strategy, Routing::LeastUsed);
    assert_eq!(logs[1].routing_reason, Some("session_reused"));
    assert_eq!(logs[1].routing_warning, None);
}

#[tokio::test]
async fn claude_metadata_pins_the_session_before_request_translation() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.claude_api_key = cfg.codex_api_key.clone();
    cfg.codex_api_key.clear();
    for key in &mut cfg.claude_api_key {
        key.base_url = Some(fixture.provider.url.clone());
    }
    fixture.app.set_config(cfg);
    for _ in 0..4 {
        let body = json!({"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"question"}],"max_tokens":32,"metadata":{"user_id":json!({"device_id":"device","session_id":"claude-task"}).to_string()}});
        let response: Value = reqwest::Client::new()
            .post(format!("{}/v1/messages", fixture.proxy.url))
            .header("x-api-key", "client-one")
            .json(&body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(response["content"][0]["text"], "a");
    }
    assert!(fixture.mock.calls.lock().iter().all(|(account, _, _)| account == "a"));
}

#[tokio::test]
async fn ending_a_task_releases_its_assignment_and_missing_codex_history_is_explicit() {
    // The Fusebox header and its pre-rename name both end the session.
    for name in ["x-fusebox-session-end", "x-cliproxy-session-end"] {
        let fixture = Fixture::new(Routing::RoundRobin, false).await;
        assert_eq!(answer(&fixture.request(Some("task"), prompt()).await.1), "a");
        let response = fixture.request_with(&[("thread-id", "task"), (name, "true")], prompt()).await;
        assert_eq!(answer(&response), "a", "{name}");
        assert_eq!(answer(&fixture.request(Some("task"), prompt()).await.1), "b", "{name}");
    }
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    let (status, response) = fixture
        .request(
            Some("task"),
            json!({"model":"gpt-6.1-sol","input":"next","previous_response_id":"from-before-restart"}),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(response["error"]["code"], "previous_response_not_found");
    assert!(fixture.mock.calls.lock().is_empty());
}

#[tokio::test]
async fn diagnostics_distinguish_agent_threads_and_missing_or_disabled_affinity() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let threads = ["private-parent-thread", "private-agent-one-thread", "private-agent-two-thread"];
    for thread in threads.into_iter().chain([threads[0]]) {
        assert_eq!(fixture.request(Some(thread), prompt()).await.0, 200);
    }
    let logs = fixture.logs(4).await;
    let sessions: std::collections::HashSet<_> = logs[..3].iter().map(|log| log.session_id.clone()).collect();
    assert_eq!(sessions.len(), 3);
    assert!(!sessions.contains(&None));
    assert_eq!(logs[0].session_id, logs[3].session_id);
    assert_eq!(logs[0].account, logs[3].account);
    assert_eq!(logs[3].routing_reason, Some("session_reused"));
    let serialized = serde_json::to_string(&logs).unwrap();
    assert!(threads.iter().all(|thread| !serialized.contains(*thread)));
    assert!(!serialized.contains("client-one"));

    // Without a session id, a conversation keeps its account by its first message;
    // a conversation that starts differently is assigned on its own.
    let second_turn = json!({"model":"gpt-6.1-sol","input":[
        {"role":"user","content":"question"},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"a"}]},
        {"role":"user","content":"follow-up"}
    ]});
    for body in [prompt(), second_turn, json!({"model":"gpt-6.1-sol","input":"another question"})] {
        assert_eq!(fixture.request(None, body).await.0, 200);
    }
    let logs = fixture.logs(7).await;
    assert_eq!(logs[4].session_id, logs[5].session_id);
    assert_eq!(logs[4].account, logs[5].account);
    assert_eq!((logs[4].routing_reason, logs[5].routing_reason), (Some("new_session"), Some("session_reused")));
    assert_ne!(logs[6].session_id, logs[4].session_id);
    assert_eq!(logs[6].routing_reason, Some("new_session"));
    for log in &logs[4..] {
        assert_eq!(log.session_source, Some(crate::affinity::INFERRED_SOURCE));
        assert_eq!(log.routing_warning, Some("inferred_session"));
    }
    assert!(!serde_json::to_string(&logs).unwrap().contains("another question"));

    let mut cfg = fixture.cfg.clone();
    cfg.session_affinity = false;
    fixture.app.set_config(cfg);
    for _ in 0..2 {
        assert_eq!(fixture.request(Some(threads[0]), prompt()).await.0, 200);
    }
    let logs = fixture.logs(9).await;
    assert_ne!(logs[7].account, logs[8].account);
    for log in &logs[7..] {
        assert_eq!(log.session_id, logs[0].session_id);
        assert_eq!(log.session_source, Some("thread-id"));
        assert_eq!(log.routing_reason, Some("affinity_disabled"));
        assert_eq!(log.routing_warning, Some("affinity_disabled"));
        assert_eq!(log.routing_strategy, Routing::RoundRobin);
    }
}

#[tokio::test]
async fn websocket_without_client_identity_warns_that_affinity_is_connection_only() {
    for native in [false, true] {
        let fixture = Fixture::new(Routing::RoundRobin, native).await;
        let mut socket = fixture.socket_with_task(None).await;
        turn(&mut socket, prompt()).await;
        turn(&mut socket, prompt()).await;
        socket.close(None).await.unwrap();
        let mut socket = fixture.socket_with_task(None).await;
        turn(&mut socket, prompt()).await;
        let logs = fixture.logs(3).await;
        assert_eq!(logs[0].session_id, logs[1].session_id);
        assert_eq!(logs[0].account, logs[1].account);
        assert_ne!(logs[0].session_id, logs[2].session_id);
        assert_ne!(logs[0].account, logs[2].account);
        for log in &logs {
            assert!(log.session_id.is_some());
            assert_eq!(log.session_source, Some("websocket_connection"));
            assert_eq!(log.routing_warning, Some("connection_only"));
        }
        assert_eq!(logs[0].routing_reason, Some("new_session"));
        assert_eq!(logs[1].routing_reason, Some("session_reused"));
        assert_eq!(logs[2].routing_reason, Some("new_session"));
    }
}

#[tokio::test]
async fn websocket_native_selection_preserves_decision_when_api_keys_require_http_fallback() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_websockets = true;
    fixture.app.set_config(cfg);
    let mut socket = fixture.socket("fallback-task").await;
    turn(&mut socket, prompt()).await;
    turn(&mut socket, prompt()).await;
    let logs = fixture.logs(2).await;
    assert_eq!(logs[0].routing_reason, Some("new_session"));
    assert_eq!(logs[1].routing_reason, Some("session_reused"));
    let previous = logs[0].routing_attempts[0].account_id.clone();
    fixture.app.pool.get(&previous).unwrap().exhaust(
        "gpt-6.1-sol",
        chrono::Utc::now() + chrono::Duration::minutes(5),
        "mock observed quota exhaustion",
    );
    turn(&mut socket, prompt()).await;
    turn(&mut socket, prompt()).await;
    let logs = fixture.logs(4).await;
    assert_eq!(logs[2].routing_reason, Some("quota_exhausted"));
    assert_eq!(logs[2].routing_attempts[0].previous_account.as_deref(), Some(previous.as_str()));
    assert_ne!(logs[2].routing_attempts[0].account_id, previous);
    assert_eq!(logs[3].routing_reason, Some("session_reused"));
    assert!(logs[3].routing_attempts[0].previous_account.is_none());
    for log in &logs {
        assert_eq!(log.session_id, logs[0].session_id);
        assert_eq!(log.attempts, 1);
        assert_eq!(log.routing_attempts.len(), 1);
    }
    let calls = fixture.mock.calls.lock();
    assert_eq!(calls.len(), 4);
    assert!(calls.iter().all(|(_, _, transport)| *transport == "http"));
}

#[tokio::test]
async fn websocket_turn_without_its_original_body_identifier_reports_connection_only() {
    for native in [false, true] {
        let fixture = Fixture::new(Routing::RoundRobin, native).await;
        let mut socket = fixture.socket_with_task(None).await;
        let mut first = prompt();
        first["prompt_cache_key"] = "private-first-frame-session-key".into();
        turn(&mut socket, first).await;
        turn(&mut socket, prompt()).await;
        let logs = fixture.logs(2).await;
        assert_eq!(logs[0].session_source, Some("prompt_cache_key"));
        assert_eq!(logs[0].routing_warning, None);
        assert_eq!(logs[1].session_source, Some("websocket_connection"));
        assert_eq!(logs[1].routing_warning, Some("connection_only"));
        assert_eq!(logs[1].routing_reason, Some("session_reused"));
        assert_eq!(logs[0].session_id, logs[1].session_id);
        assert_eq!(logs[0].account, logs[1].account);
        assert!(!serde_json::to_string(&logs).unwrap().contains("private-first-frame-session-key"));
    }
}

#[tokio::test]
async fn translated_responses_preserve_cache_controls_and_reject_unsupported_prewarming() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.clear();
    cfg.openai_compatibility = vec![crate::config::CompatEntry {
        name: "local-chat".into(),
        base_url: format!("{}/v1", fixture.provider.url),
        api_keys: vec!["a".into()],
        models: vec![crate::config::ModelAlias { name: "cache-compat-model".into(), alias: None }],
        ..Default::default()
    }];
    fixture.app.set_config(cfg);
    let mut body = json!({
        "model":"cache-compat-model",
        "prompt_cache_key":"private-cache-key",
        "prompt_cache_retention":"24h",
        "prompt_cache_options":{"mode":"explicit","ttl":"30m"},
        "input":[
            {"role":"system","content":[
                {"type":"input_text","text":"stable instructions","prompt_cache_breakpoint":{"mode":"explicit"}},
                {"type":"input_text","text":"variable instructions"}
            ]},
            {"role":"user","content":[
                {"type":"input_text","text":"stable context","prompt_cache_breakpoint":{"mode":"explicit"}},
                {"type":"input_text","text":"changing question"}
            ]}
        ]
    });
    let (status, response) = fixture.request(Some("cache-task"), body.clone()).await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(answer(&response), "a");
    {
        let calls = fixture.mock.calls.lock();
        assert_eq!(calls.len(), 1);
        let (_, sent, transport) = &calls[0];
        assert_eq!(*transport, "chat");
        for field in ["prompt_cache_key", "prompt_cache_options", "prompt_cache_retention"] {
            assert_eq!(sent[field], body[field]);
        }
        let messages = sent["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        for (message, original) in messages.iter().zip(body["input"].as_array().unwrap()) {
            assert_eq!(message["role"], original["role"]);
            assert_eq!(message["content"][0]["text"], original["content"][0]["text"]);
            assert_eq!(message["content"][0]["prompt_cache_breakpoint"], json!({"mode":"explicit"}));
            assert_eq!(message["content"][1]["text"], original["content"][1]["text"]);
            assert!(message["content"][1]["prompt_cache_breakpoint"].is_null());
        }
    }
    body["prompt_cache_options"]["prewarm"] = true.into();
    let (status, response) = fixture.request(Some("cache-task"), body).await;
    assert_eq!(status, 400, "{response}");
    assert!(response["error"]["message"].as_str().unwrap().contains("prewarming"));
    assert_eq!(fixture.mock.calls.lock().len(), 1, "unsupported cache controls reached the upstream");
}

#[tokio::test]
async fn openai_backends_get_a_session_cache_key_and_custom_endpoints_do_not() {
    // ChatGPT subscriptions: OpenAI's own backend, here at a local address.
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    let claude = |messages: Value| json!({"model":"gpt-6.1-sol","max_tokens":32,"messages":messages});
    let turns = [
        claude(json!([{"role":"user","content":"translate this task"}])),
        claude(json!([
            {"role":"user","content":"translate this task"},
            {"role":"assistant","content":"done"},
            {"role":"user","content":"and the next one"}
        ])),
    ];
    for body in turns {
        let response = reqwest::Client::new()
            .post(format!("{}/v1/messages", fixture.proxy.url))
            .header("x-api-key", "client-one")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    let sent_key = |i: usize| fixture.mock.calls.lock()[i].1["prompt_cache_key"].clone();
    // Both turns of the translated conversation carry the same key, shaped like Codex's own.
    let key = sent_key(0);
    assert_eq!(key, sent_key(1));
    assert_eq!(key.as_str().unwrap().split('-').count(), 5);
    let accounts: Vec<_> = fixture.mock.calls.lock().iter().map(|(a, _, _)| a.clone()).collect();
    assert_eq!(accounts[0], accounts[1]);
    // A key the client chose is passed on unchanged; another session gets its own.
    fixture.request(Some("task"), json!({"model":"gpt-6.1-sol","input":"q","prompt_cache_key":"client-key"})).await;
    assert_eq!(sent_key(2), "client-key");
    fixture.request(Some("task"), prompt()).await;
    assert!(sent_key(3).is_string() && sent_key(3) != key && sent_key(3) != "client-key");

    // API keys on a custom endpoint may not accept the field: it is not added there.
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    assert_eq!(fixture.request(Some("task"), prompt()).await.0, 200);
    assert!(fixture.mock.calls.lock()[0].1.get("prompt_cache_key").is_none());
}

#[tokio::test]
async fn soft_retries_preserve_the_temporary_detour_account() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.push(KeyEntry {
        api_key: "c".into(),
        label: Some("c".into()),
        base_url: Some(format!("{}/v1", fixture.provider.url)),
        ..Default::default()
    });
    fixture.app.set_config(cfg);
    assert_eq!(answer(&fixture.request(Some("detour-task"), prompt()).await.1), "a");
    let assigned = fixture.app.pool.all().into_iter().find(|a| a.label == "a").unwrap();
    assigned.cool(Some("gpt-6.1-sol"), chrono::Utc::now() + chrono::Duration::minutes(5), "busy");
    fixture.mock.mode.store(7, Ordering::Relaxed);
    assert_eq!(answer(&fixture.request(Some("detour-task"), prompt()).await.1), "c");
    assert_eq!(fixture.mock.calls.lock().iter().map(|(a, _, _)| a.as_str()).collect::<Vec<_>>(), vec!["a", "c", "c"]);
    let logs = fixture.logs(2).await;
    assert_eq!(logs[1].routing_attempts[0].reason, "temporary_detour");
    assert_eq!(logs[1].routing_attempts[1].reason, "retry_same");
    fixture.recover();
    assert_eq!(answer(&fixture.request(Some("detour-task"), prompt()).await.1), "a");
}

#[tokio::test]
async fn codex_cache_key_omission_and_explicit_keys_survive_http_and_native_websockets() {
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    let mut cfg = fixture.cfg.clone();
    // A shared policy would otherwise supply a key even when the client omitted it.
    cfg.prompt_cache.scope = crate::cache::Scope::Client;
    fixture.app.set_config(cfg);
    let headers =
        [("user-agent", "codex_cli_rs/0.164.0"), ("originator", "codex_cli_rs"), ("session-id", "native-session")];
    let mut request =
        format!("{}/v1/responses", fixture.proxy.url.replace("http://", "ws://")).into_client_request().unwrap();
    request.headers_mut().insert("authorization", "Bearer client-one".parse().unwrap());
    for (name, value) in headers {
        request.headers_mut().insert(name, value.parse().unwrap());
    }
    let mut socket = tokio_tungstenite::connect_async(request).await.unwrap().0;
    let mut omitted = prompt();
    let mut null = prompt();
    null["prompt_cache_key"] = Value::Null;
    let mut explicit = prompt();
    explicit["prompt_cache_key"] = "caller-choice".into();
    // Client metadata must also survive passthrough when the cache key is absent.
    omitted["client_metadata"] = json!({"turn":"native"});
    for body in [omitted, null, explicit] {
        fixture.request_with(&headers, body.clone()).await;
        turn(&mut socket, body.clone()).await;
        let calls = fixture.mock.calls.lock();
        for (_, upstream, transport) in &calls[calls.len() - 2..] {
            assert_eq!(upstream.get("prompt_cache_key"), body.get("prompt_cache_key"), "{transport}");
            assert_eq!(upstream.get("client_metadata"), body.get("client_metadata"), "{transport}");
        }
    }
    let calls = fixture.mock.calls.lock().clone();
    assert_eq!(calls.iter().filter(|(_, _, transport)| *transport == "ws").count(), 3);
    socket.close(None).await.unwrap();
}

#[tokio::test]
async fn shared_cache_scope_matches_http_and_native_websockets_without_changing_affinity() {
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    let mut cfg = fixture.cfg.clone();
    cfg.prompt_cache.scope = crate::cache::Scope::Client;
    fixture.app.set_config(cfg.clone());
    assert_eq!(fixture.request(Some("http-task"), prompt()).await.0, 200);
    let mut socket = fixture.socket("ws-task").await;
    turn(&mut socket, prompt()).await;
    let calls = fixture.mock.calls.lock().clone();
    assert_eq!(calls[0].1["prompt_cache_key"], calls[1].1["prompt_cache_key"]);
    assert_ne!(calls[0].0, calls[1].0, "separate sessions must still select accounts independently");
    let logs = fixture.logs(2).await;
    assert!(logs.iter().all(|log| log.cache_policy.as_ref().unwrap().key_scope == "client"));
    let mut explicit = prompt();
    explicit["prompt_cache_key"] = "caller-choice".into();
    turn(&mut socket, explicit).await;
    assert_eq!(fixture.mock.calls.lock().last().unwrap().1["prompt_cache_key"], "caller-choice");
    assert_eq!(fixture.logs(3).await[2].cache_policy.as_ref().unwrap().key_scope, "caller");
    socket.close(None).await.unwrap();

    cfg.prompt_cache.scope = crate::cache::Scope::Workspace;
    fixture.app.set_config(cfg);
    for session in ["workspace-one", "workspace-two"] {
        fixture.request_with(&[("thread-id", session), ("x-fusebox-cache-workspace", "repo")], prompt()).await;
    }
    let calls = fixture.mock.calls.lock();
    assert_eq!(calls[3].1["prompt_cache_key"], calls[4].1["prompt_cache_key"]);
    assert_ne!(calls[0].1["prompt_cache_key"], calls[3].1["prompt_cache_key"]);
}

#[tokio::test]
async fn incompatible_cache_policy_is_observable_and_automatic_is_opt_in() {
    use crate::cache::Incompatible;
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.clear();
    cfg.claude_api_key =
        vec![KeyEntry { api_key: "a".into(), base_url: Some(fixture.provider.url.clone()), ..Default::default() }];
    let explicit = json!({"model":"claude-sonnet-4-6", "input":[{"role":"user", "content":[{"type":"input_text", "text":"stable", "prompt_cache_breakpoint":{"mode":"explicit"}}]}], "prompt_cache_options":{"mode":"explicit"}});
    for (i, handling) in [Incompatible::Drop, Incompatible::Automatic, Incompatible::Reject].into_iter().enumerate() {
        cfg.prompt_cache.on_incompatible = handling;
        fixture.app.set_config(cfg.clone());
        let (status, response) = fixture.request(Some("cache-task"), explicit.clone()).await;
        assert_eq!(status, if handling == Incompatible::Reject { 400 } else { 200 }, "{response}");
        let logs = fixture.logs(i + 1).await;
        let policy = logs[i].cache_policy.as_ref().unwrap();
        assert_eq!(policy.requested, "explicit");
        assert_eq!(
            policy.applied,
            match handling {
                Incompatible::Drop => "none",
                Incompatible::Automatic => "automatic",
                Incompatible::Reject => "rejected",
            }
        );
        assert!(policy.downgrade_reason.as_ref().unwrap().contains("cannot be translated"));
    }
    assert_eq!(fixture.mock.calls.lock().len(), 2);
    assert!(fixture.mock.calls.lock()[0].1["cache_control"].is_null());
    assert_eq!(fixture.mock.calls.lock()[1].1["cache_control"], json!({"type":"ephemeral"}));
    cfg.prompt_cache.on_incompatible = Incompatible::Automatic;
    fixture.app.set_config(cfg);
    let mut no_markers = explicit;
    no_markers["input"][0]["content"][0].as_object_mut().unwrap().remove("prompt_cache_breakpoint");
    assert_eq!(fixture.request(Some("cache-task"), no_markers).await.0, 200);
    assert!(fixture.mock.calls.lock().last().unwrap().1["cache_control"].is_null());
}

#[tokio::test]
async fn claude_budget_errors_are_400_and_small_valid_caps_reach_upstream_unchanged() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.claude_api_key = vec![KeyEntry {
        api_key: "claude-test".into(),
        base_url: Some(fixture.provider.url.clone()),
        ..Default::default()
    }];
    fixture.app.set_config(cfg);
    for native in [false, true] {
        for cap in [64, 1024, 1025, 1500, 2047, 2048] {
            let response = if native {
                reqwest::Client::new()
                    .post(format!("{}/v1/messages", fixture.proxy.url))
                    .bearer_auth("client-one")
                    .json(&json!({"model":"claude-sonnet-4-5(low)","max_tokens":cap,
                        "messages":[{"role":"user","content":"hello"}]}))
                    .send()
                    .await
                    .unwrap()
            } else {
                reqwest::Client::new()
                    .post(format!("{}/v1/responses", fixture.proxy.url))
                    .bearer_auth("client-one")
                    .json(&json!({"model":"claude-sonnet-4-5","reasoning":{"effort":"low"},
                        "max_output_tokens":cap,"input":"hello"}))
                    .send()
                    .await
                    .unwrap()
            };
            let status = response.status().as_u16();
            let body: Value = response.json().await.unwrap();
            assert_eq!(status, if cap <= 1024 { 400 } else { 200 }, "native={native} cap={cap}: {body}");
            if cap > 1024 {
                let calls = fixture.mock.calls.lock();
                let sent = &calls.last().unwrap().1;
                assert_eq!(sent["max_tokens"], cap);
                assert!(sent["thinking"]["budget_tokens"].as_u64().unwrap() < cap);
                if !native {
                    assert_eq!(sent["cache_control"], json!({"type":"ephemeral"}));
                }
            }
        }
    }
    assert_eq!(fixture.mock.calls.lock().len(), 8, "invalid budgets must not reach the provider");
}

#[tokio::test]
async fn token_count_fallback_marks_estimates_and_ignores_base64_size() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/messages/count_tokens", fixture.proxy.url))
        .bearer_auth("client-one")
        .json(&json!({"model":"gpt-6.1-sol","messages":[{"role":"user","content":[
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"A".repeat(100_000)}}
        ]}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["x-fusebox-token-count-estimated"], "true");
    let count: Value = response.json().await.unwrap();
    assert!(count["input_tokens"].as_u64().unwrap() < 10_000);
    assert!(fixture.mock.calls.lock().is_empty());
    let response = reqwest::Client::new()
        .post(format!("{}/v1beta/models/gemini-3.8-flash:countTokens", fixture.proxy.url))
        .bearer_auth("client-one")
        .json(&json!({"contents":[{"parts":[{"text":"hello"}]}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["x-fusebox-token-count-estimated"], "true");
    assert!(response.json::<Value>().await.unwrap()["totalTokens"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn claude_fast_mode_reaches_a_subscription_at_standard_speed_unless_enabled() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.clear();
    cfg.claude_api_key =
        vec![KeyEntry { api_key: "a".into(), base_url: Some(fixture.provider.url.clone()), ..Default::default() }];
    let mut logs = 0;
    for enabled in [false, true] {
        cfg.claude_subscription_fast_mode = enabled;
        fixture.app.set_config(cfg.clone());
        let acct =
            fixture.app.pool.all().into_iter().find(|a| a.provider == crate::accounts::Provider::Claude).unwrap();
        *acct.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
            access_token: "a".into(),
            refresh_token: "unused".into(),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            base_url: Some(fixture.provider.url.clone()),
            email: None,
            account_id: None,
            project_id: None,
            raw: Default::default(),
        });
        acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);
        let response = reqwest::Client::new()
            .post(format!("{}/v1/messages", fixture.proxy.url))
            .header("x-api-key", "client-one")
            .header("anthropic-beta", "fast-mode-2026-02-01")
            .json(&json!({"model":"claude-opus-5-5","max_tokens":16,"speed":"fast",
                "messages":[{"role":"user","content":"question"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "enabled={enabled}");
        let (account, sent, _) = fixture.mock.calls.lock().last().unwrap().clone();
        assert_eq!(account, "a");
        assert_eq!(sent.get("speed"), enabled.then(|| json!("fast")).as_ref(), "enabled={enabled}: {sent}");
        let beta = fixture.mock.headers.lock().last().unwrap().1["anthropic-beta"].to_str().unwrap().to_string();
        assert!(beta.contains("fast-mode-2026-02-01"), "the beta flag stays: {beta}");
        logs += 1;
        let log = fixture.logs(logs).await.pop().unwrap();
        let dropped: &[&str] = if enabled { &[] } else { &["speed_fast_subscription"] };
        assert_eq!(log.control_downgrades, dropped, "enabled={enabled}");
        assert!(acct.exhausted_until("claude-opus-5-5").is_none());
    }
}

#[tokio::test]
async fn a_fast_request_moved_from_a_subscription_to_an_api_key_reports_no_downgrade() {
    let fixture = Fixture::new(Routing::FillFirst, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.clear();
    cfg.claude_api_key = ["a", "b"]
        .map(|key| KeyEntry { api_key: key.into(), base_url: Some(fixture.provider.url.clone()), ..Default::default() })
        .to_vec();
    fixture.app.set_config(cfg);
    let subscription =
        fixture.app.pool.all().into_iter().find(|a| a.provider == crate::accounts::Provider::Claude).unwrap();
    *subscription.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
        access_token: "a".into(),
        refresh_token: "unused".into(),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        base_url: Some(fixture.provider.url.clone()),
        email: None,
        account_id: None,
        project_id: None,
        raw: Default::default(),
    });
    subscription.state.lock().credential_identity = subscription.cred.read().identity(subscription.provider);
    fixture.mock.mode.store(2, Ordering::Relaxed); // account a answers 429
    let response = reqwest::Client::new()
        .post(format!("{}/v1/messages", fixture.proxy.url))
        .header("x-api-key", "client-one")
        .json(&json!({"model":"claude-opus-5-5","max_tokens":16,"speed":"fast",
            "messages":[{"role":"user","content":"question"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let calls = fixture.mock.calls.lock().clone();
    let sent: Vec<_> = calls.iter().map(|(account, body, _)| (account.as_str(), body.get("speed").cloned())).collect();
    assert_eq!(sent, [("a", None), ("b", Some(json!("fast")))], "the subscription got standard speed, the key fast");
    let log = fixture.logs(1).await.pop().unwrap();
    assert!(log.control_downgrades.is_empty(), "the answering attempt dropped nothing: {:?}", log.control_downgrades);
}

#[tokio::test]
async fn translated_cache_intent_survives_oauth_cloak_for_each_incompatible_policy() {
    use crate::cache::Incompatible;
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.clear();
    cfg.claude_api_key =
        vec![KeyEntry { api_key: "a".into(), base_url: Some(fixture.provider.url.clone()), ..Default::default() }];
    let mut logs_count = 0;
    for handling in [Incompatible::Drop, Incompatible::Automatic, Incompatible::Reject] {
        for markers in [false, true] {
            cfg.prompt_cache.on_incompatible = handling;
            fixture.app.set_config(cfg.clone());
            let acct =
                fixture.app.pool.all().into_iter().find(|a| a.provider == crate::accounts::Provider::Claude).unwrap();
            *acct.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
                access_token: "a".into(),
                refresh_token: "unused".into(),
                expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                base_url: Some(fixture.provider.url.clone()),
                email: None,
                account_id: None,
                project_id: None,
                raw: Default::default(),
            });
            acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);
            let mut body = json!({"model":"claude-sonnet-5-5","prompt_cache_options":{"mode":"explicit"},
                "input":[{"role":"user","content":[{"type":"input_text","text":"q"}]}]});
            if markers {
                body["input"][0]["content"][0]["prompt_cache_breakpoint"] = json!({"mode":"explicit"});
            }
            let (status, response) = fixture.request(Some("oauth-cache-test"), body).await;
            assert_eq!(status, if handling == Incompatible::Reject { 400 } else { 200 }, "{response}");
            logs_count += 1;
            let logs = fixture.logs(logs_count).await;
            let expected = if handling == Incompatible::Reject {
                "rejected"
            } else if handling == Incompatible::Automatic && markers {
                "automatic"
            } else {
                "none"
            };
            assert_eq!(logs.last().unwrap().cache_policy.as_ref().unwrap().applied, expected);
            if handling != Incompatible::Reject {
                let sent = fixture.mock.calls.lock().last().unwrap().1.clone();
                assert_eq!(crate::cache::has_claude_controls(&sent), handling == Incompatible::Automatic && markers);
            }
        }
    }
}

#[tokio::test]
async fn provider_sessions_rotate_on_subscription_switch_and_return_without_losing_http_history() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    let first = fixture.request(Some("chat-42"), prompt()).await.1;
    assert_eq!(answer(&first), "a");
    fixture.mock.mode.store(2, Ordering::Relaxed); // temporary rate limit, preserving the original assignment
    let second = fixture
        .request(
            Some("chat-42"),
            json!({"model":"gpt-6.1-sol","previous_response_id":first["id"],"input":[
                {"type":"function_call","call_id":"call_42","name":"lookup","arguments":"{}"},
                {"type":"function_call_output","call_id":"call_42","output":"retained tool result"}
            ]}),
        )
        .await
        .1;
    assert_eq!(answer(&second), "b");
    fixture.recover();
    let third = fixture
        .request(Some("chat-42"), json!({"model":"gpt-6.1-sol","previous_response_id":second["id"],"input":"continue"}))
        .await
        .1;
    assert_eq!(answer(&third), "a");
    let headers = fixture.mock.headers.lock();
    let sessions: Vec<_> = headers
        .iter()
        .map(|(account, h, _)| (account.as_str(), h.get("session-id").unwrap().to_str().unwrap()))
        .collect();
    assert_eq!(sessions.iter().map(|(a, _)| *a).collect::<Vec<_>>(), ["a", "a", "b", "a"]);
    assert_eq!(sessions[0].1, sessions[1].1);
    assert_ne!(sessions[0].1, sessions[2].1);
    assert_ne!(sessions[0].1, sessions[3].1);
    assert_ne!(sessions[2].1, sessions[3].1);
    let calls = fixture.mock.calls.lock();
    let last = &calls.last().unwrap().1;
    assert!(last.get("previous_response_id").is_none());
    assert!(
        last["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["type"] == "function_call_output" && v["output"] == "retained tool result")
    );
    assert!(
        last["input"].as_array().unwrap().iter().any(|v| v["role"] == "user" && v["content"][0]["text"] == "question")
    );
}

#[tokio::test]
async fn provider_session_rotation_reconnects_native_ws_and_replays_tools_on_account_return() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    fixture.mock.ws_rich_output.store(true, Ordering::Relaxed);
    let mut socket = fixture.socket("chat-42").await;
    let first = turn(&mut socket, prompt()).await;
    fixture.mock.mode.store(1, Ordering::Relaxed);
    let second = turn(&mut socket,json!({"model":"gpt-6.1-sol","previous_response_id":first["id"],"input":[{"type":"function_call_output","call_id":"call_local","output":"result before failover"}]})).await;
    assert!(second["id"].is_string());
    assert_eq!(fixture.mock.calls.lock().last().unwrap().0, "b");
    fixture.recover();
    let replacement = fixture.app.pool.all().into_iter().find(|a| a.label == "b").unwrap();
    replacement.state.lock().disabled = true;
    let third = turn(
        &mut socket,
        json!({"model":"gpt-6.1-sol","previous_response_id":second["id"],"input":"continue after returning"}),
    )
    .await;
    assert!(third["id"].is_string());
    assert_eq!(fixture.mock.calls.lock().last().unwrap().0, "a");
    let captures = fixture.mock.headers.lock();
    let original = captures.iter().find(|(account, _, kind)| account == "a" && *kind == "ws").unwrap();
    let returned = captures.iter().rev().find(|(account, _, kind)| account == "a" && *kind == "ws").unwrap();
    assert_ne!(original.1.get("session-id"), returned.1.get("session-id"));
    let calls = fixture.mock.calls.lock();
    let body = &calls.last().unwrap().1;
    assert!(body.get("previous_response_id").is_none());
    assert!(
        body["input"].as_array().unwrap().iter().any(|v| v["type"] == "function_call" && v["call_id"] == "call_local")
    );
    assert!(
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["type"] == "function_call_output" && v["output"] == "result before failover")
    );
}

#[tokio::test]
async fn residency_is_preserved_on_http_and_ws_and_invalid_requirements_never_reach_upstream() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.push(KeyEntry {
        api_key: "ineligible-api-key".into(),
        base_url: Some(format!("{}/v1", fixture.provider.url)),
        priority: 100,
        ..Default::default()
    });
    fixture.app.set_config(cfg);
    let body = json!({"model":"gpt-6.1-sol","input":"question","stream_options":{"reasoning_summary_delivery":"sequential_cutoff","include_usage":true}});
    let response = fixture
        .request_with(&[("thread-id", "residency-http"), ("x-openai-internal-codex-residency", "us")], body.clone())
        .await;
    assert_eq!(answer(&response), "a");
    // Exercise the native socket too, independently of the API-key fallback above.
    fixture.app.set_config(fixture.cfg.clone());
    let mut request =
        format!("{}/v1/responses", fixture.proxy.url.replacen("http://", "ws://", 1)).into_client_request().unwrap();
    request.headers_mut().insert("authorization", "Bearer client-one".parse().unwrap());
    request.headers_mut().insert("x-openai-internal-codex-residency", "us".parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    turn(&mut socket, body).await;
    for (_, headers, _) in fixture.mock.headers.lock().iter() {
        assert_eq!(headers.get("x-openai-internal-codex-residency").unwrap(), "us");
    }
    assert!(fixture.mock.headers.lock().iter().any(|(_, _, kind)| *kind == "ws"));
    for (_, body, _) in fixture.mock.calls.lock().iter() {
        assert_eq!(body["stream_options"], json!({"reasoning_summary_delivery":"sequential_cutoff"}));
    }
    let before = fixture.mock.calls.lock().len();
    let rejected = fixture
        .request_with(
            &[("x-openai-internal-codex-residency", "us"), ("connection", "x-openai-internal-codex-residency")],
            prompt(),
        )
        .await;
    assert!(rejected["error"].is_object(), "{rejected}");
    assert_eq!(fixture.mock.calls.lock().len(), before);
    let api_key = Fixture::new(Routing::FillFirst, false).await;
    let rejected = api_key.request_with(&[("x-openai-internal-codex-residency", "us")], prompt()).await;
    assert!(rejected["error"].is_object());
    assert!(api_key.mock.calls.lock().is_empty());
}

#[tokio::test]
async fn claude_native_and_emulated_requests_bind_selected_identity_and_filter_gateway_headers() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    for name in ["a", "b"] {
        std::fs::write(fixture.directory.join(format!("{name}.json")),json!({"type":"claude","access_token":name,"account_id":format!("account-{name}"),"email":name,"base_url":format!("{}/v1",fixture.provider.url)}).to_string()).unwrap();
    }
    // Claude endpoints use /v1/messages, so use the mock origin without /v1 here.
    for name in ["a", "b"] {
        let path = fixture.directory.join(format!("{name}.json"));
        let mut cred: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        cred["base_url"] = fixture.provider.url.clone().into();
        std::fs::write(path, cred.to_string()).unwrap();
    }
    fixture.app.reload_accounts();
    for (conversation, ua) in [("native", "claude-cli/2.1.309 (external, cli)"), ("translated", "example-client/1.0.0")]
    {
        let response = reqwest::Client::new().post(format!("{}/v1/messages",fixture.proxy.url)).bearer_auth("client-one")
            .header("user-agent",ua).header("x-claude-code-session-id",conversation)
            .header("via","1.1 private-gateway").header("x-gateway-key","FAKE_GATEWAY_KEY")
            .header("x-auth-request-email","private@example.invalid").header("cf-connecting-ip","192.0.2.42")
            .header("connection","x-private-hop").header("x-private-hop","PRIVATE_HOP")
            .header("anthropic-beta","context-management-2025-06-27")
            .json(&json!({"model":"claude-sonnet-4-6","max_tokens":8,"messages":[{"role":"user","content":"question"}],"metadata":{"user_id":json!({"device_id":"a".repeat(64),"account_uuid":"wrong-account","session_id":"wrong-session","private":"marker"}).to_string()}}))
            .send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{}", response.text().await.unwrap());
    }
    let captures = fixture.mock.headers.lock();
    let calls = fixture.mock.calls.lock();
    for ((account, headers, _), (_, body, _)) in captures.iter().zip(calls.iter()) {
        for name in ["via", "x-gateway-key", "x-auth-request-email", "cf-connecting-ip", "x-private-hop"] {
            assert!(headers.get(name).is_none(), "{name}");
        }
        assert!(headers.get("anthropic-beta").unwrap().to_str().unwrap().contains("context-management-2025-06-27"));
        let user: Value = serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(user["account_uuid"], format!("account-{account}"));
        assert_eq!(
            user["session_id"].as_str().unwrap(),
            headers.get("x-claude-code-session-id").unwrap().to_str().unwrap()
        );
        assert_ne!(user["device_id"], "a".repeat(64));
        assert!(user.get("private").is_none());
    }
    assert_ne!(captures[0].1.get("x-claude-code-session-id"), captures[1].1.get("x-claude-code-session-id"));
}

#[tokio::test]
async fn identity_learning_requires_authenticated_opt_in_and_management_reset_is_protected() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    let mut cfg = fixture.cfg.clone();
    cfg.named_clients = vec![crate::config::NamedClient {
        id: "trusted-laptop".into(),
        label: "Laptop".into(),
        key: "trusted-key".into(),
        trust_client_identity: true,
        ..Default::default()
    }];
    cfg.management_key = "fake-management-key".into();
    fixture.app.set_config(cfg);
    let request = |key: &str| {
        reqwest::Client::new()
            .post(format!("{}/v1/responses", fixture.proxy.url))
            .bearer_auth(key)
            .header("x-fusebox-usage-client", "trusted-laptop")
            .header("user-agent", crate::upstream::CC_USER_AGENT)
            .header("x-stainless-package-version", "0.128.0")
            .header("x-stainless-os", "Linux")
            .header("x-stainless-arch", "x64")
            .header("x-stainless-runtime", "node")
            .header("x-stainless-runtime-version", "v26.3.0")
            .json(&prompt())
    };
    crate::clients::reset();
    assert_eq!(request("client-one").send().await.unwrap().status(), StatusCode::OK);
    assert!(crate::clients::seen().is_empty(), "shared key cannot spoof trusted client identity");
    assert_eq!(request("trusted-key").send().await.unwrap().status(), StatusCode::OK);
    assert!(!crate::clients::seen().is_empty());
    let client = reqwest::Client::new();
    let url = format!("{}/api/client-identities/reset", fixture.proxy.url);
    assert_eq!(client.post(&url).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert!(!crate::clients::seen().is_empty());
    assert_eq!(client.post(&url).bearer_auth("fake-management-key").send().await.unwrap().status(), StatusCode::OK);
    assert!(crate::clients::seen().is_empty());
}

#[tokio::test]
async fn the_account_test_is_pinned_and_reports_its_own_failure() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    let client = reqwest::Client::new();
    let test = |id: &str| client.post(format!("{}/api/accounts/{}/test", fixture.proxy.url, id)).send();
    // Account a is refused upstream; the result is a's failure, and the
    // healthy account b is never tried in its place.
    fixture.mock.mode.store(6, std::sync::atomic::Ordering::Relaxed); // a: 401
    let response = test("file:a.json").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let failed: Value = response.json().await.unwrap();
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["status"], 401, "{failed}");
    assert!(
        fixture.mock.calls.lock().iter().all(|(account, _, _)| account == "a"),
        "only the pinned account was called: {:?}",
        fixture.mock.calls.lock()
    );
    // A healthy account answers, and the per-minute guard refuses a repeat.
    fixture.mock.mode.store(0, std::sync::atomic::Ordering::Relaxed);
    let response = test("file:b.json").await.unwrap();
    let passed: Value = response.json().await.unwrap();
    assert_eq!(passed["ok"], true, "{passed}");
    assert!(!passed["model"].as_str().unwrap_or_default().is_empty());
    assert_eq!(test("file:b.json").await.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(test("nobody.json").await.unwrap().status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_account_test_sends_once_and_leaves_cooling_accounts_alone() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    // Their own account files: the per-minute test guard is keyed by account id.
    let (busy, calls) = scripted(|_| {
        let error = json!({"error":{"type":"server_error","message":"Codex is at capacity, please try again later"}});
        (StatusCode::TOO_MANY_REQUESTS, Json(error)).into_response()
    })
    .await;
    for (name, url) in [("busy", busy.url.clone()), ("cooling", fixture.provider.url.clone())] {
        let cred = json!({"type":"codex", "access_token":name, "email":name, "base_url":format!("{url}/v1")});
        std::fs::write(fixture.directory.join(format!("{name}.json")), cred.to_string()).unwrap();
    }
    fixture.app.reload_accounts();
    let client = reqwest::Client::new();
    let test = |id: &str| client.post(format!("{}/api/accounts/{}/test", fixture.proxy.url, id)).send();
    // At capacity: one request, no same-account retry, and the failure is the answer.
    let busy_result: Value = test("file:busy.json").await.unwrap().json().await.unwrap();
    assert_eq!(busy_result["ok"], false, "{busy_result}");
    assert_eq!(calls.lock().len(), 1, "one request: {:?}", calls.lock());
    // Cooling: reported, nothing sent, and the per-minute slot isn't spent.
    let cooling = fixture.app.pool.get("file:cooling.json").unwrap();
    for model in cooling.public_models() {
        cooling.rate_limit(&model, chrono::Utc::now() + chrono::Duration::minutes(10), "mock limit");
    }
    let before = fixture.mock.calls.lock().len();
    let result: Value = test("file:cooling.json").await.unwrap().json().await.unwrap();
    assert_eq!((result["ok"].as_bool(), result["sent"].as_bool()), (Some(false), Some(false)), "{result}");
    assert!(result["error"].as_str().unwrap().contains("cooling down"), "{result}");
    assert_eq!(fixture.mock.calls.lock().len(), before, "nothing reached the provider");
    assert_eq!(test("file:cooling.json").await.unwrap().status(), StatusCode::OK, "no slot was spent");
}

#[tokio::test]
async fn the_account_test_reaches_a_prefixed_account_under_force_model_prefix() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    // Its own account file: the per-minute test guard is keyed by account id.
    std::fs::write(
        fixture.directory.join("prefixed.json"),
        json!({"type":"codex", "access_token":"prefixed", "email":"prefixed", "prefix":"team",
            "base_url":format!("{}/v1", fixture.provider.url)})
        .to_string(),
    )
    .unwrap();
    let mut cfg = fixture.cfg.clone();
    cfg.force_model_prefix = true;
    fixture.app.set_config(cfg);
    fixture.app.reload_accounts();
    let response = reqwest::Client::new()
        .post(format!("{}/api/accounts/file:prefixed.json/test", fixture.proxy.url))
        .send()
        .await
        .unwrap();
    let result: Value = response.json().await.unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert!(result["model"].as_str().unwrap().starts_with("team/"), "{result}");
    assert!(fixture.mock.calls.lock().iter().all(|(account, _, _)| account == "prefixed"), "only it was called");
}

#[tokio::test]
async fn client_key_status_is_pool_level_counts_as_nothing_and_refuses_collectors() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    let mut cfg = fixture.cfg.clone();
    cfg.named_clients = vec![
        crate::config::NamedClient {
            id: "agent".into(),
            label: "Agent".into(),
            key: "agent-key".into(),
            ..Default::default()
        },
        crate::config::NamedClient {
            id: "gone".into(),
            label: "Gone".into(),
            key: "gone-key".into(),
            expires: Some(chrono::NaiveDate::from_ymd_opt(2020, 1, 1).unwrap()),
            ..Default::default()
        },
    ];
    fixture.app.set_config(cfg);
    let client = reqwest::Client::new();
    // Shared and named keys get pool-level JSON with no account identity.
    for key in ["client-one", "agent-key"] {
        let response =
            client.get(format!("{}/v1/fusebox/status", fixture.proxy.url)).bearer_auth(key).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("access-control-allow-origin").is_none(), "no CORS on the status route");
        let text = response.text().await.unwrap();
        let status: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(status["status"], "ready", "{text}");
        assert!(status["accounts"]["ready"].as_u64().unwrap_or_default() >= 1);
        assert!(!text.contains(".json") && !text.contains("account_ids"), "{text}");
    }
    let line = client
        .get(format!("{}/v1/fusebox/status?format=line", fixture.proxy.url))
        .bearer_auth("agent-key")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(line.trim_end().lines().count() == 1 && line.contains("accounts ready"), "{line}");
    // No key, a collector key and an expired key are refused.
    assert_eq!(client.get(format!("{}/v1/fusebox/status", fixture.proxy.url)).send().await.unwrap().status(), 401);
    assert_eq!(
        client
            .get(format!("{}/v1/fusebox/status", fixture.proxy.url))
            .bearer_auth("fbxc_collector")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .get(format!("{}/v1/fusebox/status", fixture.proxy.url))
            .bearer_auth("gone-key")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    // Nothing reached a provider and nothing landed in the request log.
    assert!(fixture.mock.calls.lock().is_empty());
    assert!(fixture.app.stats.recent.lock().is_empty());
    // Every model of every account paused is no account ready, though no
    // account-wide pause is set.
    let until = chrono::Utc::now() + chrono::Duration::minutes(10);
    for acct in fixture.app.pool.all() {
        for model in acct.public_models() {
            acct.rate_limit(&model, until, "mock limit");
        }
    }
    let status: Value = client
        .get(format!("{}/v1/fusebox/status", fixture.proxy.url))
        .bearer_auth("client-one")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["status"], "unavailable", "{status}");
    assert_eq!(status["accounts"]["ready"], 0, "{status}");
}

#[tokio::test]
async fn a_named_clients_model_map_rewrites_the_request_and_the_allowlist_follows_it() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    let mut cfg = fixture.cfg.clone();
    cfg.named_clients = vec![crate::config::NamedClient {
        id: "agent".into(),
        label: "Agent".into(),
        key: "agent-key".into(),
        // The requested model is not allowed; the mapped one is.
        models: vec!["gpt-6-astra".into()],
        model_map: [("gpt-6.1-sol".to_string(), "gpt-6-astra".to_string())].into_iter().collect(),
        ..Default::default()
    }];
    fixture.app.set_config(cfg);
    let ask = |key: &str, model: &str| {
        reqwest::Client::new()
            .post(format!("{}/v1/responses", fixture.proxy.url))
            .bearer_auth(key)
            .json(&json!({"model": model, "input": "question"}))
    };
    // The agent's request is served by the mapped model.
    let response = ask("agent-key", "gpt-6.1-sol").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text().await.unwrap());
    // The same request from a key without a map is untouched.
    let response = ask("client-one", "gpt-6.1-sol").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text().await.unwrap());
    // A model the agent may not use, mapped or not, is refused before routing.
    let response = ask("agent-key", "gpt-6.1-terra").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{}", response.text().await.unwrap());
    {
        let calls = fixture.mock.calls.lock();
        assert_eq!(calls.len(), 2, "the refused request never reached the provider");
        assert_eq!(calls[0].1["model"], "gpt-6-astra", "upstream got the mapped model");
        assert_eq!(calls[1].1["model"], "gpt-6.1-sol", "unmapped traffic is unchanged");
    }
    // Counting tokens follows the same admission: a refused model is estimated locally.
    let response = reqwest::Client::new()
        .post(format!("{}/v1/messages/count_tokens", fixture.proxy.url))
        .bearer_auth("agent-key")
        .json(&json!({"model": "gpt-6.1-terra", "messages": [{"role": "user", "content": "question"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.json::<Value>().await.unwrap()["input_tokens"].is_u64());
    assert_eq!(fixture.mock.calls.lock().len(), 2, "nothing more reached the provider");
}

#[tokio::test]
async fn oauth_error_markers_do_not_escape_to_downstream_status_or_request_logs() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    let token_calls = Arc::new(AtomicU64::new(0));
    let provider = serve(axum::Router::new().route("/token",post({
        let token_calls = token_calls.clone();
        move || async move {
            token_calls.fetch_add(1, Ordering::Relaxed);
            (StatusCode::BAD_REQUEST,Json(json!({"error":"invalid_grant","error_description":"FAKE_CREDENTIAL_MARKER","refresh_token":"FAKE_CREDENTIAL_MARKER"})))
        }
    }))).await;
    std::fs::write(fixture.directory.join("xai.json"),json!({"type":"xai","access_token":"FAKE_ACCESS","refresh_token":"FAKE_REFRESH","expired":"2000-01-01T00:00:00Z","token_endpoint":format!("{}/token",provider.url),"base_url":provider.url}).to_string()).unwrap();
    fixture.app.reload_accounts();
    let response = fixture.request(Some("refresh-error"), json!({"model":"grok-4.20","input":"hello"})).await;
    assert_eq!(response.0, 401, "{}", response.1);
    // The refused refresh token is final: the account waits for a sign-in, without a
    // cooldown that would hide that, and no later request asks the token endpoint again.
    let again = fixture.request(Some("refresh-error"), json!({"model":"grok-4.20","input":"hello"})).await;
    assert_ne!(again.0, 200, "{}", again.1);
    assert_eq!(token_calls.load(Ordering::Relaxed), 1);
    let xai = fixture.app.pool.get("file:xai.json").unwrap();
    assert!(xai.held_out());
    let snapshot = xai.snapshot();
    assert_eq!(snapshot["cooldowns"], json!({}));
    assert!(crate::push::signin_error(snapshot["last_error"].as_str().unwrap()), "{snapshot}");
    let accounts = reqwest::get(format!("{}/api/accounts", fixture.proxy.url)).await.unwrap().text().await.unwrap();
    let logs = serde_json::to_string(&fixture.logs(2).await).unwrap();
    for text in [response.1.to_string(), again.1.to_string(), accounts, logs] {
        for marker in ["FAKE_CREDENTIAL_MARKER", "FAKE_REFRESH", "FAKE_ACCESS"] {
            assert!(!text.contains(marker), "{text}");
        }
    }
}

/// The provider refuses an account's access token and then its refresh token for good:
/// the account is out until a sign-in, without a cooldown that would hide why.
#[tokio::test]
async fn a_refused_access_token_with_a_refused_refresh_token_leaves_no_cooldown() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    let (token_calls, upstream_calls) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let provider = serve(
        axum::Router::new()
            .route(
                "/token",
                post({
                    let token_calls = token_calls.clone();
                    move || async move {
                        token_calls.fetch_add(1, Ordering::Relaxed);
                        (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_grant"})))
                    }
                }),
            )
            .route(
                "/responses",
                post({
                    let upstream_calls = upstream_calls.clone();
                    move || async move {
                        upstream_calls.fetch_add(1, Ordering::Relaxed);
                        (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":"token revoked"}})))
                    }
                }),
            ),
    )
    .await;
    let expires = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    std::fs::write(fixture.directory.join("xai.json"), json!({"type":"xai","access_token":"FAKE_ACCESS","refresh_token":"FAKE_REFRESH","expired":expires,"token_endpoint":format!("{}/token",provider.url),"base_url":provider.url}).to_string()).unwrap();
    fixture.app.reload_accounts();
    let response = fixture.request(None, json!({"model":"grok-4.20","input":"hello"})).await;
    assert_eq!(response.0, 401, "{}", response.1);
    let xai = fixture.app.pool.get("file:xai.json").unwrap();
    assert!(xai.held_out(), "out before its access token expires");
    let snapshot = xai.snapshot();
    assert_eq!(snapshot["cooldowns"], json!({}));
    assert!(crate::push::signin_error(snapshot["last_error"].as_str().unwrap()), "{snapshot}");
    let again = fixture.request(None, json!({"model":"grok-4.20","input":"hello"})).await;
    assert_ne!(again.0, 200, "{}", again.1);
    assert_eq!((token_calls.load(Ordering::Relaxed), upstream_calls.load(Ordering::Relaxed)), (1, 1));
}

/// Meta refuses a Muse Code subscription's key for other clients' tools. That is about
/// this request: no new key, pause or account error, no failed-request count, and no
/// other Meta account tried. Only another provider's route for the model may serve it.
#[tokio::test]
async fn meta_attestation_denials_skip_meta_and_fail_over_only_to_other_providers() {
    #[derive(Default)]
    struct Calls {
        meta: AtomicU64,
        other: AtomicU64,
    }
    let calls = Arc::new(Calls::default());
    let denial = "This API key is billed to a Muse Code subscription. Muse Code subscriptions cover requests from the Muse Code client only.";
    let upstream = serve(
        axum::Router::new()
            .route(
                "/meta/responses",
                post({
                    let calls = calls.clone();
                    move || async move {
                        calls.meta.fetch_add(1, Ordering::Relaxed);
                        let body = json!({"error":{"code":"client_attestation_denied","message":denial}});
                        (StatusCode::FORBIDDEN, Json(body))
                    }
                }),
            )
            .route(
                "/other/chat/completions",
                post({
                    let calls = calls.clone();
                    move |Json(body): Json<Value>| async move {
                        calls.other.fetch_add(1, Ordering::Relaxed);
                        Json(json!({"id":"chat-response", "object":"chat.completion", "model":body["model"],
                            "choices":[{"index":0,"message":{"role":"assistant","content":"other"},"finish_reason":"stop"}],
                            "usage":{"prompt_tokens":1,"completion_tokens":1}}))
                    }
                }),
            ),
    )
    .await;
    for mixed in [false, true] {
        calls.meta.store(0, Ordering::Relaxed);
        calls.other.store(0, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!("fusebox-meta-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        // A signed-in key: re-minting it would need a device token it doesn't have.
        std::fs::write(
            directory.join("meta.json"),
            json!({"type":"meta", "api_key":"meta-signed-in", "base_url":format!("{}/meta", upstream.url)}).to_string(),
        )
        .unwrap();
        let mut cfg = Config {
            auth_dir: directory.to_string_lossy().into(),
            api_keys: vec!["client-one".into()],
            meta_api_key: vec![KeyEntry {
                api_key: "meta-key".into(),
                base_url: Some(format!("{}/meta", upstream.url)),
                ..Default::default()
            }],
            ..Default::default()
        };
        if mixed {
            cfg.openai_compatibility = vec![crate::config::CompatEntry {
                name: "other".into(),
                base_url: format!("{}/other", upstream.url),
                api_keys: vec!["other-key".into()],
                models: vec![crate::config::ModelAlias { name: "muse-spark-1.3".into(), alias: None }],
                ..Default::default()
            }];
        }
        let app = App::new(cfg, directory.join("config.yaml"));
        let proxy = serve(crate::server::router(app.clone())).await;
        let response = reqwest::Client::new()
            .post(format!("{}/v1/chat/completions", proxy.url))
            .bearer_auth("client-one")
            .json(&json!({"model":"muse-spark-1.3","messages":[{"role":"user","content":"hello"}],
                "tools":[{"type":"function","function":{"name":"bash","parameters":{"type":"object"}}}]}))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap();
        assert_eq!(calls.meta.load(Ordering::Relaxed), 1, "one Meta account answers for all of them");
        if mixed {
            assert_eq!(status, 200, "{body}");
            assert_eq!(calls.other.load(Ordering::Relaxed), 1);
        } else {
            assert_eq!(status, 403, "{body}");
            assert!(body.to_string().contains("Muse Code subscription"), "Meta's message reaches the client: {body}");
        }
        let meta: Vec<_> =
            app.pool.all().into_iter().filter(|a| a.provider == crate::accounts::Provider::Meta).collect();
        assert_eq!(meta.len(), 2);
        for account in meta {
            let st = account.state.lock();
            assert_eq!(st.last_error(chrono::Utc::now()), None, "{}", account.id);
            assert!(st.cooldowns.is_empty(), "{}", account.id);
            drop(st);
            assert_eq!(app.stats.account_failures(&account.id), 0, "{}", account.id);
            let crate::accounts::Credential::OAuth(o) = account.cred.read().clone() else { continue };
            assert_eq!(o.access_token, "meta-signed-in", "no new key was minted");
        }
        let _ = std::fs::remove_dir_all(&directory);
    }
}

/// A 403 can be a permission for one model, so an account whose refresh token was refused
/// cools as before rather than going out until a sign-in: its access token still serves
/// other models.
#[tokio::test]
async fn a_forbidden_model_with_a_refused_refresh_token_cools_but_stays_in() {
    let fixture = Fixture::new(Routing::FillFirst, true).await;
    let token_calls = Arc::new(AtomicU64::new(0));
    let provider = serve(
        axum::Router::new()
            .route(
                "/token",
                post({
                    let token_calls = token_calls.clone();
                    move || async move {
                        token_calls.fetch_add(1, Ordering::Relaxed);
                        (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_grant"})))
                    }
                }),
            )
            .route(
                "/responses",
                post(|| async { (StatusCode::FORBIDDEN, Json(json!({"error":{"message":"model not enabled"}}))) }),
            ),
    )
    .await;
    let expires = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    std::fs::write(fixture.directory.join("xai.json"), json!({"type":"xai","access_token":"FAKE_ACCESS","refresh_token":"FAKE_REFRESH","expired":expires,"token_endpoint":format!("{}/token",provider.url),"base_url":provider.url}).to_string()).unwrap();
    fixture.app.reload_accounts();
    let response = fixture.request(None, json!({"model":"grok-4.20","input":"hello"})).await;
    assert_eq!(response.0, 403, "{}", response.1);
    let xai = fixture.app.pool.get("file:xai.json").unwrap();
    assert!(!xai.held_out(), "its access token still serves until it expires");
    assert!(xai.snapshot()["cooldowns"].get("*").is_some(), "{}", xai.snapshot());
    assert_eq!(token_calls.load(Ordering::Relaxed), 1);
}

/// An account held out until a sign-in is no account coming back, so it doesn't hide
/// another one's short rate limit from the client.
#[tokio::test]
async fn a_held_account_does_not_hide_another_accounts_short_wait() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.truncate(1);
    fixture.app.set_config(cfg);
    let expired = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    std::fs::write(
        fixture.directory.join("codex-held.json"),
        json!({"type":"codex","access_token":"FAKE_ACCESS","refresh_token":"FAKE_REFRESH","expired":expired,
            "account_id":"held"})
        .to_string(),
    )
    .unwrap();
    fixture.app.reload_accounts();
    let model = "gpt-6.1-sol";
    let held = fixture.app.pool.get("file:codex-held.json").unwrap();
    assert!(fixture.app.pool.resolve_account(&held, model, None).is_some(), "it would serve the model");
    held.state.lock().refresh_hold = Some(crate::accounts::RefreshHold::new("FAKE_REFRESH", "invalid_grant".into()));
    assert!(held.held_out());
    let key = fixture.app.pool.all().into_iter().find(|a| a.id != held.id).unwrap();
    key.rate_limit(model, chrono::Utc::now() + chrono::Duration::seconds(30), "429: slow down");
    let (status, body, retry_after) = ask(&fixture, Some("task"), prompt()).await;
    assert_eq!(status, 429, "{body}");
    assert!(retry_after.is_some_and(|s| (29..=30).contains(&s)), "{retry_after:?}: {body}");
    assert!(fixture.mock.calls.lock().is_empty());
}

/// A turn limit inside a 200 stream names its wait in the response's headers, as over
/// plain HTTP, and the client left without an account is told it.
#[tokio::test]
async fn a_turn_limit_inside_a_stream_passes_its_wait_on() {
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let (provider, calls) = scripted(|_| {
        let event = json!({"type":"response.failed","response":{"error":{"code":"turn_rate_limit_exceeded",
            "message":"Codex is at capacity, please try again later"}}});
        ([("content-type", "text/event-stream"), ("retry-after", "256")], format!("data: {event}\n\n")).into_response()
    })
    .await;
    codex_keys_at(&fixture, &provider, 1);
    let mut body = prompt();
    body["stream"] = true.into();
    let (status, body, retry_after) = ask(&fixture, Some("task"), body).await;
    assert_eq!((status, retry_after), (429, Some(256)), "{body}");
    assert!(body.get("__fusebox_retry_after").is_none(), "{body}");
    assert_eq!(calls.lock().len(), 1);
    let account = fixture.app.pool.all().into_iter().next().unwrap();
    assert_eq!(account.snapshot()["cooldowns"], json!({}), "a capacity shortage pauses no model");
}

#[tokio::test]
async fn model_groups_never_replay_unreadable_successes() {
    for translated in [false, true] {
        let f = Fixture::new(Routing::FillFirst, false).await;
        let (provider, calls) = scripted(|_| ([("content-type", "application/json")], "{").into_response()).await;
        let mut cfg = f.cfg.clone();
        cfg.codex_api_key[0].base_url = Some(format!("{}/v1", provider.url));
        cfg.model_groups.insert(
            "paired".into(),
            crate::config::ModelGroup { models: vec!["gpt-6.1-sol".into(), "gpt-6-astra".into()], balance: false },
        );
        f.app.set_config(cfg);
        let (path, body) = if translated {
            ("chat/completions", json!({"model":"paired","messages":[{"role":"user","content":"hi"}]}))
        } else {
            ("responses", json!({"model":"paired","input":"hi"}))
        };
        let response = reqwest::Client::new()
            .post(format!("{}/v1/{path}", f.proxy.url))
            .bearer_auth("client-one")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(calls.lock().as_slice(), ["a"]);
        assert!(f.mock.calls.lock().is_empty());
    }
}

/// A model group shares one request: Meta's refusal of the client's tools keeps every
/// Meta account away from the group's other models too, and stays the answer when they
/// have no other account; ChatGPT's refusal of the request as sent ends the group.
#[tokio::test]
async fn model_groups_keep_a_requests_refusals() {
    let meta_calls = Arc::new(AtomicU64::new(0));
    let denial = "This API key is billed to a Muse Code subscription. Muse Code subscriptions cover requests from the Muse Code client only.";
    let upstream = serve(axum::Router::new().route(
        "/meta/responses",
        post({
            let meta_calls = meta_calls.clone();
            move || async move {
                meta_calls.fetch_add(1, Ordering::Relaxed);
                (StatusCode::FORBIDDEN, Json(json!({"error":{"code":"client_attestation_denied","message":denial}})))
            }
        }),
    ))
    .await;
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        api_keys: vec!["client-one".into()],
        meta_api_key: ["one", "two"]
            .into_iter()
            .map(|key| KeyEntry {
                api_key: key.into(),
                base_url: Some(format!("{}/meta", upstream.url)),
                ..Default::default()
            })
            .collect(),
        model_groups: std::collections::BTreeMap::from([(
            "muse".to_string(),
            crate::config::ModelGroup {
                models: vec!["muse-spark-1.3".into(), "muse-wonder-1.0".into()],
                balance: false,
            },
        )]),
        ..Default::default()
    };
    let app = App::new(cfg, "/nonexistent/config.yaml".into());
    let proxy = serve(crate::server::router(app.clone())).await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", proxy.url))
        .bearer_auth("client-one")
        .json(&json!({"model":"muse","messages":[{"role":"user","content":"hello"}],
            "tools":[{"type":"function","function":{"name":"bash","parameters":{"type":"object"}}}]}))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap();
    assert_eq!(meta_calls.load(Ordering::Relaxed), 1, "no Meta account is asked again for the next model");
    assert_eq!(status, 403, "{body}");
    assert!(body.to_string().contains("Muse Code subscription"), "{body}");

    let fixture = Fixture::new(Routing::FillFirst, false).await;
    let (provider, calls) = scripted(|_| {
        let error =
            json!({"error":{"message":"Response protection is unavailable for this request","type":"server_error"}});
        (StatusCode::BAD_GATEWAY, Json(error)).into_response()
    })
    .await;
    let mut cfg = fixture.cfg.clone();
    cfg.codex_api_key.truncate(2);
    for key in &mut cfg.codex_api_key {
        key.base_url = Some(format!("{}/v1", provider.url));
    }
    cfg.model_groups.insert(
        "pair".into(),
        crate::config::ModelGroup { models: vec!["gpt-6.1-sol".into(), "gpt-6-astra".into()], balance: false },
    );
    fixture.app.set_config(cfg);
    let (status, body, _) = ask(&fixture, Some("task"), json!({"model":"pair","input":"question"})).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(calls.lock().len(), 1, "the group does not try its next model");
}

/// The same refusal inside a successful stream is answered at once too.
#[tokio::test]
async fn codex_response_protection_refusals_inside_a_stream_are_answered_at_once() {
    let fixture = Fixture::new(Routing::FillFirst, false).await;
    let (provider, calls) = scripted(|_| {
        let event = json!({"type":"response.failed","response":{"error":{"code":"server_error",
            "message":"Response protection is unavailable for this request"}}});
        ([("content-type", "text/event-stream")], format!("data: {event}\n\n")).into_response()
    })
    .await;
    codex_keys_at(&fixture, &provider, 2);
    let mut body = prompt();
    body["stream"] = true.into();
    let (status, body, retry_after) = ask(&fixture, Some("task"), body).await;
    assert!((500..600).contains(&status) && retry_after.is_none(), "{status}: {body}");
    assert!(body.to_string().contains("Response protection is unavailable"), "{body}");
    assert_eq!(calls.lock().len(), 1, "no retry on this account or another");
    for account in fixture.app.pool.all() {
        assert_eq!(account.snapshot()["last_error"], Value::Null, "the account is fine");
    }
    assert_eq!(fixture.logs(1).await[0].failure_kind, Some("response_protection_unavailable"));
}

#[tokio::test]
async fn http_524_and_504_never_replay_across_accounts_groups_or_precontent_sse() {
    let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let mode: Arc<Mutex<&'static str>> = Arc::new(Mutex::new("cf_524_html"));
    let cf_html = "<!DOCTYPE html><html><head><title>api.example.com | 524: A timeout occurred</title></head><body><h1>524</h1></body></html>";
    let gw_html = "<html><head><title>504 Gateway Time-out</title></head><body><h1>504</h1></body></html>";

    let primary_chat = {
        let (calls, mode) = (calls.clone(), mode.clone());
        move |Json(body): Json<Value>| {
            let (calls, mode) = (calls.clone(), mode.clone());
            async move {
                let model = body["model"].as_str().unwrap_or_default().to_string();
                calls.lock().push(("primary".into(), model));
                match *mode.lock() {
                    "cf_524_html" => {
                        (StatusCode::from_u16(524).unwrap(), [("content-type", "text/html")], cf_html).into_response()
                    }
                    "524_overloaded_json" => (
                        StatusCode::from_u16(524).unwrap(),
                        Json(json!({"error":{"type":"overloaded_error","message":"mock gateway timeout"}})),
                    )
                        .into_response(),
                    "504_html" => {
                        (StatusCode::GATEWAY_TIMEOUT, [("content-type", "text/html")], gw_html).into_response()
                    }
                    "504_json" => {
                        (StatusCode::GATEWAY_TIMEOUT, Json(json!({"error":{"message":"mock gateway timeout"}})))
                            .into_response()
                    }
                    "chat_sse_524" => (
                        [("content-type", "text/event-stream")],
                        "data: {\"error\":{\"code\":524,\"message\":\"<!DOCTYPE html><html>524</html>\"}}\n\n",
                    )
                        .into_response(),
                    "522" => (StatusCode::from_u16(522).unwrap(), "connection timed out").into_response(),
                    "503" => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":{"message":"unavailable"}})))
                        .into_response(),
                    "529" => (
                        StatusCode::from_u16(529).unwrap(),
                        Json(json!({"type":"error","error":{"type":"overloaded_error","message":"overloaded"}})),
                    )
                        .into_response(),
                    "429" => (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "60")],
                        Json(json!({"error":{"message":"rate limited"}})),
                    )
                        .into_response(),
                    other => panic!("unexpected chat mode {other}"),
                }
            }
        }
    };
    let backup_chat = {
        let calls = calls.clone();
        move |Json(body): Json<Value>| {
            let calls = calls.clone();
            async move {
                let model = body["model"].as_str().unwrap_or_default().to_string();
                calls.lock().push(("backup".into(), model.clone()));
                Json(json!({
                    "id": "chatcmpl-backup",
                    "object": "chat.completion",
                    "created": 1755550000,
                    "model": model,
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "backup-ok"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
                }))
                .into_response()
            }
        }
    };
    let primary_responses = {
        let (calls, mode) = (calls.clone(), mode.clone());
        move |Json(body): Json<Value>| {
            let (calls, mode) = (calls.clone(), mode.clone());
            async move {
                let model = body["model"].as_str().unwrap_or_default().to_string();
                calls.lock().push(("primary".into(), model.clone()));
                let created = json!({"type":"response.created","response":{"id":"resp_1","model":model}});
                let event = match *mode.lock() {
                    "sse_524_overloaded" => json!({
                        "type": "error",
                        "status": 524,
                        "error": {"code": "overloaded_error", "message": cf_html}
                    }),
                    "sse_524_string_code" => json!({
                        "type": "error",
                        "error": {"code": "524", "message": "origin timeout"}
                    }),
                    "sse_504_overloaded" => json!({
                        "type": "error",
                        "status": 504,
                        "error": {"code": "overloaded_error", "message": "gateway timeout"}
                    }),
                    other => panic!("unexpected responses mode {other}"),
                };
                ([("content-type", "text/event-stream")], format!("data: {created}\n\ndata: {event}\n\n"))
                    .into_response()
            }
        }
    };
    let backup_responses = {
        let calls = calls.clone();
        move |Json(body): Json<Value>| {
            let calls = calls.clone();
            async move {
                let model = body["model"].as_str().unwrap_or_default().to_string();
                calls.lock().push(("backup".into(), model.clone()));
                Json(json!({
                    "id": "resp_backup",
                    "object": "response",
                    "status": "completed",
                    "model": model,
                    "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "backup-ok"}]}],
                    "usage": {"input_tokens": 5, "output_tokens": 2}
                }))
                .into_response()
            }
        }
    };

    let upstream = serve(
        axum::Router::new()
            .route("/primary/v1/chat/completions", post(primary_chat))
            .route("/backup/v1/chat/completions", post(backup_chat))
            .route("/primary/v1/responses", post(primary_responses))
            .route("/backup/v1/responses", post(backup_responses)),
    )
    .await;

    let alias = |name: &str| crate::config::ModelAlias { name: name.into(), alias: None };
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        api_keys: vec!["client-one".into()],
        request_retry: 3,
        openai_compatibility: vec![
            crate::config::CompatEntry {
                name: "primary".into(),
                base_url: format!("{}/primary/v1", upstream.url),
                priority: 10,
                models: vec![alias("demo-model"), alias("demo-primary")],
                ..Default::default()
            },
            crate::config::CompatEntry {
                name: "backup".into(),
                base_url: format!("{}/backup/v1", upstream.url),
                priority: 0,
                models: vec![alias("demo-model"), alias("demo-fallback")],
                ..Default::default()
            },
        ],
        codex_api_key: vec![
            KeyEntry {
                api_key: "primary-key".into(),
                base_url: Some(format!("{}/primary/v1", upstream.url)),
                priority: 10,
                ..Default::default()
            },
            KeyEntry {
                api_key: "backup-key".into(),
                base_url: Some(format!("{}/backup/v1", upstream.url)),
                priority: 0,
                ..Default::default()
            },
        ],
        model_groups: std::collections::BTreeMap::from([
            (
                "paired".into(),
                crate::config::ModelGroup {
                    models: vec!["demo-primary".into(), "demo-fallback".into()],
                    balance: false,
                },
            ),
            (
                "resp-paired".into(),
                crate::config::ModelGroup { models: vec!["gpt-6.1-sol".into(), "gpt-6-astra".into()], balance: false },
            ),
        ]),
        ..Default::default()
    };
    let app = App::new(cfg, "/nonexistent/config.yaml".into());
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();

    let post_chat = |model: &str, stream: bool| {
        let client = client.clone();
        let url = format!("{}/v1/chat/completions", proxy.url);
        let model = model.to_string();
        async move {
            let resp = client
                .post(url)
                .bearer_auth("client-one")
                .json(&json!({
                    "model": model,
                    "stream": stream,
                    "messages": [{"role": "user", "content": "example"}]
                }))
                .send()
                .await
                .unwrap();
            (resp.status().as_u16(), resp.json::<Value>().await.unwrap())
        }
    };
    let post_responses = |model: &str, stream: bool| {
        let client = client.clone();
        let url = format!("{}/v1/responses", proxy.url);
        let model = model.to_string();
        async move {
            let resp = client
                .post(url)
                .bearer_auth("client-one")
                .json(&json!({"model": model, "stream": stream, "input": "example"}))
                .send()
                .await
                .unwrap();
            (resp.status().as_u16(), resp.json::<Value>().await.unwrap())
        }
    };
    let latest_log = || app.stats.recent.lock().back().cloned().expect("request log");

    // 1. Same model across two accounts: 524 (HTML and overloaded JSON) and 504 make one call only.
    for (case, want_status, check_unknown_msg) in [
        ("cf_524_html", 524, true),
        ("524_overloaded_json", 524, true),
        ("504_html", 504, true),
        ("504_json", 504, false),
    ] {
        calls.lock().clear();
        *mode.lock() = case;
        let (status, body) = post_chat("demo-model", false).await;
        assert_eq!(status, want_status, "{case}: {body}");
        assert_eq!(*calls.lock(), [("primary".into(), "demo-model".into())], "{case} replayed");
        let msg = body["error"]["message"].as_str().unwrap_or_default();
        assert!(!msg.contains("<!DOCTYPE") && !msg.contains("<html"), "{case} leaked HTML: {msg}");
        if check_unknown_msg {
            assert!(msg.contains("outcome unknown"), "{case} missing unknown outcome: {msg}");
        }
        let log = latest_log();
        assert_eq!(log.status, want_status, "{case}");
        assert_eq!(log.failure_kind, Some(crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME), "{case}");
        for acct in app.pool.all() {
            assert!(acct.cooling_until("demo-model").is_none(), "{case} cooled account");
        }
    }

    // 2. Model group across two models/accounts: 524 and 504 stop after the first model.
    for (case, stream, want_status) in
        [("cf_524_html", false, 524), ("504_json", false, 504), ("chat_sse_524", true, 524)]
    {
        calls.lock().clear();
        *mode.lock() = case;
        let (status, body) = post_chat("paired", stream).await;
        assert_eq!(status, want_status, "group {case}: {body}");
        assert_eq!(*calls.lock(), [("primary".into(), "demo-primary".into())], "group {case} replayed");
        let msg = body["error"]["message"].as_str().unwrap_or_default();
        assert!(!msg.contains("<!DOCTYPE") && !msg.contains("<html"), "group {case} leaked HTML: {msg}");
        assert_eq!(
            latest_log().failure_kind,
            Some(crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME),
            "group {case}"
        );
    }

    // 3. Pre-output SSE bootstrap events on Responses (same model & model group), even with overloaded_error.
    for (model, want_model, case, want_status) in [
        ("gpt-6.1-sol", "gpt-6.1-sol", "sse_524_overloaded", 524),
        ("resp-paired", "gpt-6.1-sol", "sse_524_overloaded", 524),
        ("gpt-6.1-sol", "gpt-6.1-sol", "sse_524_string_code", 524),
        ("resp-paired", "gpt-6.1-sol", "sse_504_overloaded", 504),
    ] {
        calls.lock().clear();
        *mode.lock() = case;
        let (status, body) = post_responses(model, true).await;
        assert_eq!(status, want_status, "{model}/{case}: {body}");
        assert_eq!(*calls.lock(), [("primary".into(), want_model.into())], "{model}/{case} replayed");
        let msg = body["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("outcome unknown"), "{model}/{case}: {msg}");
        assert!(!msg.contains("<!DOCTYPE") && !msg.contains("<html"), "{model}/{case} leaked HTML: {msg}");
        assert_eq!(
            latest_log().failure_kind,
            Some(crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME),
            "{model}/{case}"
        );
    }

    // 4. Ordinary failover control: 522, 503, 529 and 429 still recover on the backup account / group fallback.
    for case in ["522", "503", "529", "429"] {
        calls.lock().clear();
        *mode.lock() = case;
        let (status, body) = post_chat("demo-model", false).await;
        assert_eq!(status, 200, "control {case}: {body}");
        assert_eq!(body["choices"][0]["message"]["content"], "backup-ok", "control {case}");
        assert!(
            calls.lock().iter().any(|(who, _)| who == "backup"),
            "control {case} should fail over to backup: {:?}",
            *calls.lock()
        );
        for acct in app.pool.all() {
            let mut st = acct.state.lock();
            st.cooldowns.clear();
            st.quota_cooldowns.clear();
        }
    }
    calls.lock().clear();
    *mode.lock() = "522";
    let (status, body) = post_chat("paired", false).await;
    assert_eq!(status, 200, "group control 522: {body}");
    assert_eq!(*calls.lock(), [("primary".into(), "demo-primary".into()), ("backup".into(), "demo-fallback".into())]);
}

/// The sessions an account's panel lists, and a release of all of them, over the management API.
async fn listed_sessions(fixture: &Fixture, id: &str) -> Vec<Value> {
    let url = format!("{}/api/accounts/{id}/activity", fixture.proxy.url);
    let activity: Value = reqwest::Client::new().get(url).send().await.unwrap().json().await.unwrap();
    activity["sessions"].as_array().unwrap().clone()
}

async fn release_listed(fixture: &Fixture, id: &str) -> Value {
    let names: Vec<Value> = listed_sessions(fixture, id).await.iter().map(|s| s["assignment"].clone()).collect();
    let url = format!("{}/api/accounts/{id}/sessions/release", fixture.proxy.url);
    let body = json!({ "assignments": names });
    reqwest::Client::new().post(url).json(&body).send().await.unwrap().json().await.unwrap()
}

#[tokio::test]
async fn a_released_session_finishes_its_turn_and_goes_on_elsewhere_with_its_history() {
    use axum::body::{Body, Bytes};
    let fixture = Fixture::new(Routing::RoundRobin, false).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    // The first answer stops halfway until the gate opens.
    let provider = serve(axum::Router::new().route(
        "/v1/responses",
        post({
            let (gate, seen, mock) = (gate.clone(), seen.clone(), fixture.mock.clone());
            move |headers: HeaderMap, Json(body): Json<Value>| {
                let (gate, account) = (gate.clone(), account(&headers));
                let response = completed(&mock, &account, &body);
                let first = {
                    let mut seen = seen.lock();
                    seen.push((account, body.clone()));
                    seen.len() == 1
                };
                async move {
                    if body["stream"] != true {
                        return Json(response).into_response();
                    }
                    let events = Body::from_stream(async_stream::stream! {
                        for event in events(&response, true) {
                            if first && event["type"] == "response.completed" {
                                gate.notified().await;
                            }
                            yield Ok::<_, std::convert::Infallible>(Bytes::from(format!("data: {event}\n\n")));
                        }
                    });
                    ([("content-type", "text/event-stream")], events).into_response()
                }
            }
        }),
    ))
    .await;
    let mut cfg = fixture.cfg.clone();
    for key in &mut cfg.codex_api_key {
        key.base_url = Some(format!("{}/v1", provider.url));
    }
    fixture.app.set_config(cfg);

    let mut body = prompt();
    body["stream"] = true.into();
    let request = reqwest::Client::new()
        .post(format!("{}/v1/responses", fixture.proxy.url))
        .bearer_auth("client-one")
        .header("thread-id", "chat-42")
        .json(&body);
    let mut answer_stream = request.send().await.unwrap().bytes_stream();
    let mut received = String::new();
    while !received.contains("output_text.delta") {
        received.push_str(&String::from_utf8_lossy(&answer_stream.next().await.unwrap().unwrap()));
    }
    let running = seen.lock()[0].0.clone();
    let id = |label: &str| fixture.app.pool.all().iter().find(|a| a.label == label).unwrap().id.clone();
    assert_eq!(listed_sessions(&fixture, &id(&running)).await[0]["active"], true);
    let done = release_listed(&fixture, &id(&running)).await;
    assert_eq!(done, json!({"released":1, "active":1, "changed":0}));
    assert!(listed_sessions(&fixture, &id(&running)).await.is_empty());

    gate.notify_one();
    while let Some(chunk) = answer_stream.next().await {
        received.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
    }
    assert!(received.contains("response.completed") && !received.contains("error"), "{received}");
    assert_eq!(seen.lock().len(), 1, "the running turn was neither moved nor sent again");
    assert!(listed_sessions(&fixture, &id(&running)).await.is_empty(), "its end doesn't put the session back");

    // The conversation's next turn picks an account and brings its whole history.
    let next = json!({"model":"gpt-6.1-sol", "previous_response_id":"resp_0", "input":"next"});
    let (status, response) = fixture.request(Some("chat-42"), next).await;
    assert_eq!(status, 200, "{response}");
    assert_ne!(answer(&response), running);
    let sent = seen.lock().last().unwrap().1.clone();
    let texts: Vec<_> = sent["input"].as_array().unwrap().iter().map(|i| i["content"][0]["text"].clone()).collect();
    assert_eq!(texts, ["question", running.as_str(), "next"]);
    assert_eq!(listed_sessions(&fixture, &id(answer(&response))).await.len(), 1);
}

#[tokio::test]
async fn an_open_websocket_moves_on_the_turn_after_its_session_is_released() {
    let fixture = Fixture::new(Routing::RoundRobin, true).await;
    let mut socket = fixture.socket("chat-42").await;
    let first = turn(&mut socket, prompt()).await;
    let again = json!({"model":"gpt-6.1-sol", "previous_response_id":first["id"], "input":"stays"});
    let second = turn(&mut socket, again).await;
    let used = || fixture.mock.calls.lock().iter().map(|(account, ..)| account.clone()).collect::<Vec<_>>();
    let home = used()[0].clone();
    assert_eq!(used(), [home.clone(), home.clone()]);

    let account = fixture.app.pool.all().into_iter().find(|a| a.label == home).unwrap();
    assert_eq!(release_listed(&fixture, &account.id).await["released"], 1);
    let after = json!({"model":"gpt-6.1-sol", "previous_response_id":second["id"], "input":"moves"});
    turn(&mut socket, after).await;
    let calls = fixture.mock.calls.lock();
    let (moved, sent, transport) = calls.last().unwrap();
    assert_ne!(*moved, home);
    assert_eq!(*transport, "ws", "the client's socket stayed open; only the provider's was replaced");
    assert!(sent["previous_response_id"].is_null(), "the new account never made that response");
    for said in ["question", "stays", "moves"] {
        assert!(sent["input"].to_string().contains(said), "{said} is missing: {sent}");
    }
}
