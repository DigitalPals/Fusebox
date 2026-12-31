//! Responses API over websocket (`GET /v1/responses`), the transport Codex uses.
//!
//! Each `response.create` message is one turn. Codex OAuth accounts get a
//! native upstream websocket (server-side `previous_response_id` works as-is);
//! every other provider is served through the normal pipeline, with
//! `previous_response_id` expanded from a small local history.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, Utf8Bytes, WebSocket};
use axum::http::HeaderMap;
use futures::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite;

use crate::accounts::{Account, Provider};
use crate::formats::{StreamParser, responses};
use crate::ir::{self, Event, Format, Usage};
use crate::proxy::{self, Call, Reply, Tracker};
use crate::state::App;

type Upstream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type ClientTx = futures::stream::SplitSink<WebSocket, Message>;

const UPSTREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PENDING_TURNS: usize = 32;
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
/// A turn upload also gets time for a slow (about 256 kbit/s) uplink, so a long
/// conversation isn't cut off while it is still moving.
const SLOW_UPLINK_BYTES_PER_SEC: usize = 32 * 1024;
const MAX_IDLE_DRAIN: usize = 32;

struct UpstreamFailure {
    operation: &'static str,
    status: u16,
    message: String,
    diagnostic: crate::diagnostics::Failure,
}

impl UpstreamFailure {
    fn timeout(operation: &'static str) -> Self {
        Self {
            operation,
            status: 504,
            message: format!("codex websocket {operation} timed out"),
            diagnostic: crate::diagnostics::Failure { kind: "upstream_timeout", causes: vec!["timeout"] },
        }
    }

    fn socket(operation: &'static str, error: &tungstenite::Error) -> Self {
        Self {
            operation,
            status: match error {
                tungstenite::Error::Http(response) if operation == "handshake" => response.status().as_u16(),
                _ => 502,
            },
            message: format!("codex websocket {operation} failed: {}", socket_error(error)),
            diagnostic: crate::diagnostics::Failure {
                kind: "upstream_websocket",
                causes: crate::diagnostics::cause_chain(error),
            },
        }
    }

    fn log(&self, connection_id: &str, phase: &'static str) {
        tracing::warn!(connection_id, phase, operation = self.operation, status = self.status,
            failure_kind = self.diagnostic.kind, error_causes = ?self.diagnostic.causes, "codex upstream websocket failure");
    }
}

// Some errors contain raw frames, HTTP bodies, or URLs. Keep transport diagnostics safe.
fn socket_error(error: &tungstenite::Error) -> String {
    match error {
        tungstenite::Error::Io(error) => format!("I/O {:?}, OS error {:?}", error.kind(), error.raw_os_error()),
        tungstenite::Error::Protocol(error) => format!("protocol error: {error}"),
        tungstenite::Error::Http(response) => format!("handshake rejected: {}", response.status()),
        tungstenite::Error::ConnectionClosed => "connection closed".into(),
        tungstenite::Error::AlreadyClosed => "connection already closed".into(),
        tungstenite::Error::Tls(_) => "TLS error".into(),
        tungstenite::Error::Capacity(_) => "capacity exceeded".into(),
        tungstenite::Error::WriteBufferFull(_) => "write buffer full".into(),
        tungstenite::Error::Utf8(_) => "invalid UTF-8".into(),
        tungstenite::Error::AttackAttempt => "attack attempt detected".into(),
        tungstenite::Error::Url(_) => "invalid websocket URL".into(),
        tungstenite::Error::HttpFormat(_) => "invalid HTTP format".into(),
    }
}

async fn upstream_write(
    operation: &'static str,
    write: impl Future<Output = Result<(), tungstenite::Error>>,
) -> Result<(), UpstreamFailure> {
    upstream_write_within(UPSTREAM_WRITE_TIMEOUT, operation, write).await
}

fn send_deadline(len: usize) -> Duration {
    UPSTREAM_WRITE_TIMEOUT + Duration::from_secs((len / SLOW_UPLINK_BYTES_PER_SEC) as u64)
}

async fn upstream_write_within(
    deadline: Duration,
    operation: &'static str,
    write: impl Future<Output = Result<(), tungstenite::Error>>,
) -> Result<(), UpstreamFailure> {
    tokio::time::timeout(deadline, write)
        .await
        .map_err(|_| UpstreamFailure::timeout(operation))?
        .map_err(|error| UpstreamFailure::socket(operation, &error))
}

async fn close_upstream(up: &mut Upstream, connection_id: &str, phase: &'static str) {
    if let Err(failure) = upstream_write("close", up.close(None)).await {
        failure.log(connection_id, phase);
    }
}

struct Session {
    upstream: Option<(Arc<Account>, Upstream)>,
    upstream_destination: &'static str,
    /// Response ids known to the current upstream socket.
    upstream_responses: HashSet<String>,
    /// Epoch of the last turn, so late quota events cannot undo a newer quota refresh.
    upstream_quota_epoch: u64,
    /// Credential identity used by the upstream handshake, independent of quota polls.
    upstream_identity_epoch: u64,
    upstream_session: Option<String>,
    /// The access token the upstream handshake used, so a later 401 on that socket is
    /// told about that token rather than a newer one on file. Never logged.
    upstream_token: Option<String>,
    /// The upstream socket is on the account's Sign in with ChatGPT grant.
    upstream_siwc: bool,
    /// The grant generation (`siwc_generation`) the socket was opened on: a renewed,
    /// rebound, unbound or switched grant opens a new one.
    upstream_siwc_generation: u64,
    key: Option<String>,
    source: Option<&'static str>,
    pending_selection: Option<crate::affinity::Selected>,
    connection_id: String,
    /// `response.interrupt` messages the client sent during a native turn, for upstream.
    interrupts: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            upstream: None,
            upstream_destination: "custom",
            upstream_responses: HashSet::new(),
            upstream_quota_epoch: 0,
            upstream_identity_epoch: 0,
            upstream_session: None,
            upstream_token: None,
            upstream_siwc: false,
            upstream_siwc_generation: 0,
            key: None,
            source: None,
            pending_selection: None,
            connection_id: uuid::Uuid::new_v4().to_string(),
            interrupts: None,
        }
    }
}

impl Session {
    fn discard_upstream(&mut self) -> Option<(Arc<Account>, Upstream)> {
        self.upstream_responses.clear();
        self.upstream_quota_epoch = 0;
        self.upstream_identity_epoch = 0;
        self.upstream_session = None;
        self.upstream_token = None;
        self.upstream_siwc = false;
        self.upstream_siwc_generation = 0;
        self.upstream.take()
    }

    async fn close_upstream(&mut self, phase: &'static str) {
        if let Some((_, mut up)) = self.discard_upstream() {
            close_upstream(&mut up, &self.connection_id, phase).await;
        }
    }
}

async fn idle_upstream(sess: &mut Session, event: Option<Result<tungstenite::Message, tungstenite::Error>>) {
    match event {
        Some(Ok(tungstenite::Message::Ping(_))) => {
            // Tungstenite queues its automatic Pong until the next write/flush.
            let (_, up) = sess.upstream.as_mut().unwrap();
            if let Err(failure) = upstream_write("flush", up.flush()).await {
                failure.log(&sess.connection_id, "idle");
                sess.discard_upstream();
            }
        }
        Some(Ok(tungstenite::Message::Close(frame))) => {
            tracing::debug!(
                connection_id = sess.connection_id,
                phase = "idle",
                close_code = frame.as_ref().map(|frame| u16::from(frame.code)),
                "codex upstream websocket closed"
            );
            if let Some((_, mut up)) = sess.discard_upstream()
                && let Err(failure) = upstream_write("flush", up.flush()).await
            {
                failure.log(&sess.connection_id, "idle_close");
            }
        }
        Some(Err(error)) => {
            UpstreamFailure::socket("read", &error).log(&sess.connection_id, "idle");
            sess.discard_upstream();
        }
        None => {
            tracing::debug!(connection_id = sess.connection_id, phase = "idle", "codex upstream websocket ended");
            sess.discard_upstream();
        }
        Some(Ok(tungstenite::Message::Text(text))) => idle_data(sess, &text),
        Some(Ok(tungstenite::Message::Binary(data))) => idle_data(sess, &String::from_utf8_lossy(&data)),
        Some(Ok(_)) => {}
    }
}

fn idle_data(sess: &mut Session, data: &str) {
    if let Ok(value) = serde_json::from_str::<Value>(data)
        && value["type"] == "codex.rate_limits"
    {
        if let Some((acct, _)) = &sess.upstream {
            crate::quota::observe_codex_event(acct, &value, sess.upstream_quota_epoch);
        }
    } else {
        tracing::warn!(
            connection_id = sess.connection_id,
            phase = "idle",
            "unexpected codex upstream application frame between turns"
        );
        sess.discard_upstream();
    }
}

async fn drain_idle_upstream(sess: &mut Session) {
    for _ in 0..MAX_IDLE_DRAIN {
        let Some((_, up)) = &mut sess.upstream else { return };
        // The finite drain supplies its own budget; a cooperative yield is not an empty socket.
        let Some(event) = tokio::task::unconstrained(up.next()).now_or_never() else { return };
        idle_upstream(sess, event).await;
    }
    // A busy upstream must not prevent a ready client from submitting or closing.
    tracing::warn!(
        connection_id = sess.connection_id,
        phase = "idle",
        "codex upstream idle drain limit reached; reconnecting on the next turn"
    );
    sess.discard_upstream();
}

#[derive(Debug)]
struct ClientGone;

async fn send(tx: &mut ClientTx, text: impl Into<Utf8Bytes>) -> Result<(), ClientGone> {
    client_write(tx.send(Message::Text(text.into()))).await
}

async fn client_write<E>(write: impl Future<Output = Result<(), E>>) -> Result<(), ClientGone> {
    match tokio::time::timeout(CLIENT_WRITE_TIMEOUT, write).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => {
            crate::diagnostics::Downstream::current().set("downstream_write_error");
            Err(ClientGone)
        }
        Err(_) => {
            crate::diagnostics::Downstream::current().set("downstream_write_timeout");
            Err(ClientGone)
        }
    }
}

fn message_bytes(message: &Message) -> usize {
    match message {
        Message::Text(text) => text.len(),
        Message::Binary(data) => data.len(),
        _ => 0,
    }
}

/// Extracts bounded HTTP-like headers carried inside a Codex WebSocket `error` frame.
fn ws_error_headers(v: &Value) -> reqwest::header::HeaderMap {
    const MAX_HEADERS: usize = 64;
    const MAX_VALUE_LEN: usize = 1024;
    let mut out = reqwest::header::HeaderMap::new();
    let candidates = [
        v.get("response").and_then(|r| r.get("error")).and_then(|e| e.get("headers")),
        v.get("error").and_then(|e| e.get("headers")),
        v.get("body").and_then(|b| b.get("headers")),
        v.get("headers"),
    ];
    for map in candidates.into_iter().flatten().filter_map(Value::as_object) {
        for (key, value) in map {
            if out.len() >= MAX_HEADERS {
                return out;
            }
            let Ok(name) = reqwest::header::HeaderName::from_bytes(key.trim().as_bytes()) else {
                continue;
            };
            if out.contains_key(&name) {
                continue;
            }
            let raw = match value {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => continue,
            };
            if raw.trim().is_empty() || raw.len() > MAX_VALUE_LEN {
                continue;
            }
            if let Ok(val) = reqwest::header::HeaderValue::from_str(&raw) {
                out.insert(name, val);
            }
        }
    }
    out
}

fn normalize_ws_error_frame(raw: Utf8Bytes, v: &mut Value, cf_1010: bool) -> Utf8Bytes {
    let kind = v["type"].as_str().unwrap_or_default();
    let mut changed = false;
    let mut fix_code = |obj: &mut serde_json::Map<String, Value>| {
        if cf_1010 {
            obj.insert("code".into(), "unauthorized_client".into());
            changed = true;
        } else if let Some(code) = obj.get_mut("code")
            && !code.is_string()
            && !code.is_null()
        {
            *code = Value::String(code.to_string());
            changed = true;
        }
    };
    if kind == "error" {
        if let Some(err) = v.get_mut("error").and_then(Value::as_object_mut) {
            fix_code(err);
        } else if let Some(root) = v.as_object_mut() {
            fix_code(root);
        }
    } else if kind == "response.failed"
        && let Some(err) = v.get_mut("response").and_then(|r| r.get_mut("error")).and_then(Value::as_object_mut)
    {
        fix_code(err);
    }
    if changed { v.to_string().into() } else { raw }
}

fn error_event(status: u16, body: &Value) -> String {
    let mut err = if body["error"].is_object() {
        body["error"].clone()
    } else {
        json!({ "message": proxy::error_message(&body.to_string()) })
    };
    // Codex reads `error.code` as a string or null, and ignores the whole event (waiting
    // for its idle timeout) when it is anything else, such as `error_body`'s status number.
    if err.get("code").is_some_and(|code| !code.is_string() && !code.is_null()) {
        err["code"] = responses::error_code(status).into();
    }
    let mut event = json!({ "type": "error", "status": status, "error": err });
    // A socket has no response headers: Codex reads the wait from the event's own.
    if let Some(wait) = proxy::retry_after_of(body) {
        event["headers"] = json!({ "retry-after": wait.to_string() });
    }
    event.to_string()
}

fn input_items(body: &Value) -> Vec<Value> {
    crate::affinity::input_items(body)
}

pub async fn handle(app: Arc<App>, headers: HeaderMap, auth: crate::server::ClientAuth, socket: WebSocket) {
    let cfg = app.cfg();
    if crate::clients::observe_trusted(&headers, crate::policy::trusted_identity_source(&cfg, &headers)) {
        app.models.save_clients();
    }
    // An open socket shows on the dashboard's connected list until it closes.
    let key = crate::usage::capture::client_id(&headers).unwrap_or_default();
    let _connected = crate::source::Source::from_headers(&headers).map(|s| app.addresses.begin(key, &s, true));
    let (mut tx, mut rx) = socket.split();
    let mut sess = Session::default();
    let (interrupt, interrupts) = tokio::sync::mpsc::unbounded_channel();
    sess.interrupts = Some(interrupts);
    let mut pending = VecDeque::new();
    let mut pending_bytes = 0usize;
    'connection: loop {
        let msg = if let Some(message) = pending.pop_front() {
            let message: Message = message;
            pending_bytes -= message_bytes(&message);
            Ok(message)
        } else {
            tokio::select! {
                // The client gets priority; queued upstream frames are drained before submission.
                biased;
                msg = rx.next() => {
                    let Some(msg) = msg else { break };
                    msg
                }
                // Shutting down between turns: say so; Codex reconnects to the next run.
                _ = app.shutdown.cancelled() => {
                    let close = axum::extract::ws::CloseFrame {
                        code: axum::extract::ws::close_code::AWAY,
                        reason: "Fusebox is restarting".into(),
                    };
                    let _ = tx.send(Message::Close(Some(close))).await;
                    break;
                }
                upstream = async {
                    match &mut sess.upstream {
                        Some((_, up)) => up.next().await,
                        None => std::future::pending().await,
                    }
                } => {
                    idle_upstream(&mut sess, upstream).await;
                    continue;
                }
            }
        };
        let text = match msg {
            Ok(Message::Text(t)) => t,
            Ok(Message::Binary(b)) => String::from_utf8_lossy(&b).into_owned().into(),
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => continue,
        };
        let Ok(mut body) = serde_json::from_str::<Value>(&text) else {
            if send(&mut tx, error_event(400, &json!({ "error": { "message": "invalid JSON" } }))).await.is_err() {
                break;
            }
            continue;
        };
        // Codex stops a response early with `response.interrupt`; once it has ended there
        // is nothing to stop.
        if body["type"] == "response.interrupt" {
            continue;
        }
        if body["type"] != "response.create" {
            let msg = format!("unsupported message type `{}`", body["type"].as_str().unwrap_or_default());
            if send(&mut tx, error_event(400, &json!({ "error": { "message": msg, "type": "invalid_request_error" } })))
                .await
                .is_err()
            {
                break;
            }
            continue;
        }
        if let Some(o) = body.as_object_mut() {
            o.remove("type");
        }
        // Drain stale interrupts before this turn starts accepting its own.
        while let Some(Ok(_)) = sess.interrupts.as_mut().map(|rx| rx.try_recv()) {}
        // Continue reading the client during setup, upload, generation and writes.
        // Dropping this future cancels the HTTP body or native socket immediately.
        let downstream = crate::diagnostics::Downstream::default();
        let running = crate::diagnostics::downstream_scope(downstream.clone(), async {
            drain_idle_upstream(&mut sess).await;
            turn(&app, &headers, &auth, &mut sess, body, &text, &mut tx).await
        });
        tokio::pin!(running);
        loop {
            tokio::select! {
                // The time to finish at shutdown ran out: dropping the turn records it,
                // with what it used, before the usage database is saved.
                _ = app.cutoff.cancelled() => break 'connection,
                message = rx.next() => match message {
                    Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => {
                        if let Some(text) = interrupt_text(&message) {
                            let _ = interrupt.send(text);
                            continue;
                        }
                        if pending.len() >= MAX_PENDING_TURNS || message_bytes(&message) > MAX_PENDING_BYTES - pending_bytes {
                            downstream.set("downstream_queue_limit");
                            tracing::warn!("websocket pending turn limit exceeded; closing connection");
                            break 'connection;
                        }
                        pending_bytes += message_bytes(&message);
                        pending.push_back(message);
                    }
                    Some(Err(_)) => {
                        downstream.set("downstream_read_error");
                        break 'connection;
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        downstream.set("downstream_disconnect");
                        break 'connection;
                    }
                    Some(Ok(_)) => {}
                },
                result = &mut running => {
                    if result.is_err() { break 'connection; }
                    break;
                }
            }
        }
    }
    // There is no next turn to reuse this socket; dropping it never waits for a
    // provider that may have stopped reading its close handshake.
    sess.discard_upstream();
}

/// A `response.interrupt` for the running turn, which goes upstream instead of queueing.
fn interrupt_text(message: &Message) -> Option<String> {
    let text = match message {
        Message::Text(t) => t.to_string(),
        Message::Binary(b) => String::from_utf8_lossy(b).into_owned(),
        _ => return None,
    };
    let is_interrupt = text.contains("response.interrupt")
        && serde_json::from_str::<Value>(&text).is_ok_and(|v| v["type"] == "response.interrupt");
    is_interrupt.then_some(text)
}

async fn next_interrupt(rx: &mut Option<tokio::sync::mpsc::UnboundedReceiver<String>>) -> Option<String> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn turn(
    app: &Arc<App>,
    headers: &HeaderMap,
    auth: &crate::server::ClientAuth,
    sess: &mut Session,
    mut body: Value,
    client_text: &str,
    tx: &mut ClientTx,
) -> Result<(), ClientGone> {
    let cfg = app.cfg();
    if !auth.valid(&cfg) {
        let err = crate::formats::error_body(Format::Responses, 401, "invalid or missing API key");
        send(tx, error_event(401, &err)).await?;
        return Err(ClientGone);
    }
    let mut request_headers = headers.clone();
    request_headers.insert(crate::usage::capture::REQUEST_HEADER, uuid::Uuid::new_v4().to_string().parse().unwrap());
    let headers = &request_headers;
    sess.pending_selection = None;
    // Full conversation for local history (and for providers without server state).
    let prev = body["previous_response_id"].as_str().map(String::from);
    let requested = crate::affinity::session_identity(headers, &body);
    let previous =
        prev.as_deref().and_then(|id| app.sessions.previous(headers, id, requested.as_ref().map(|s| s.key.as_str())));
    let (key, source) = if let Some(identity) = requested {
        (identity.key, identity.source)
    } else if let Some((key, _)) = &previous {
        (key.clone(), "previous_response_id")
    } else if let Some(key) = &sess.key {
        (key.clone(), "websocket_connection")
    } else {
        (crate::affinity::connection_key(headers, &sess.connection_id), "websocket_connection")
    };
    if sess.key.as_ref().is_some_and(|old| old != &key) {
        sess.close_upstream("session_changed").await;
    }
    sess.key = Some(key);
    sess.source = Some(source);
    let _lease = app.sessions.hold(sess.key.as_deref().unwrap(), app.cfg().session_affinity_idle_seconds);
    let mut full =
        if prev.is_some() { previous.map(|(_, items)| items) } else { Some(crate::affinity::History::default()) };
    if let Some(items) = &mut full {
        items.extend(input_items(&body));
    }

    // Each turn counts against a named client's limits, and is a request from its address,
    // as an HTTP request would be. The client is the one the handshake authenticated.
    if let Some(client) = auth.named(&cfg) {
        let source = crate::source::Source::from_headers(headers);
        if let Err(d) = app.clients.admit(client, headers, true) {
            if let Some(source) = &source
                && !crate::policy::address_allowed(client, headers)
            {
                crate::server::address_refused(app, client, source);
            }
            let err = crate::formats::error_body(Format::Responses, d.status, &d.message);
            return send(tx, error_event(d.status, &err)).await;
        }
        if let Some(source) = &source {
            crate::server::address_used(app, client, source);
        }
    }
    let mut recovery = proxy::Recovery::default();
    if cfg.codex_websockets {
        loop {
            let result = native_turn(app, headers, sess, &mut body, full.as_ref(), tx, &mut recovery).await;
            if matches!(result, Native::Retry | Native::Fallback(_)) && body.is_null() {
                body = serde_json::from_str(client_text).expect("validated response.create message");
                body.as_object_mut().expect("response.create object").remove("type");
            }
            match result {
                Native::Retry => continue,
                Native::Done => {
                    app.stats.performance.lock().websocket("native");
                    sess.pending_selection = None;
                    if crate::affinity::ends_session(headers) {
                        app.sessions.end(sess.key.as_deref().unwrap());
                        app.sessions.save_async().await;
                    }
                    return Ok(());
                }
                Native::Gone => {
                    sess.pending_selection = None;
                    return Err(ClientGone);
                }
                Native::Fallback(reason) => {
                    app.stats.performance.lock().websocket(reason);
                    break;
                }
            }
        }
    }
    // HTTP drops `generate: false`, so a warmup sent there would run as a real,
    // paid turn. Only a native socket warms up; without one, nothing runs.
    if warmup(&body) {
        sess.pending_selection = None;
        let message = "this warmup (generate: false) needs a native Codex websocket, which this turn can't use; nothing was generated";
        let err = json!({"error":{"message":message,"type":"server_error","code":"websocket_warmup_unavailable"}});
        return send(tx, error_event(503, &err)).await;
    }
    if prev.is_some() {
        if full.is_none() {
            let err = json!({ "error": {
                "message": "Previous response is not available on this websocket; resend the full conversation input without previous_response_id",
                "type": "invalid_request_error", "code": "previous_response_not_found", "param": "previous_response_id"
            }});
            return send(tx, error_event(400, &err)).await;
        }
        body["input"] = Value::Array(full.as_ref().unwrap().to_values());
        body.as_object_mut().unwrap().remove("previous_response_id");
    }

    let call = Call {
        raw_body: None,
        format: Format::Responses,
        body,
        headers: headers.clone(),
        stream: true,
        transport: "ws",
        path_model: None,
        session: sess.key.clone(),
        session_source: sess.source,
        routing_selection: sess.pending_selection.take(),
        pinned_account: None,
    };
    match proxy::execute_with_recovery(app.clone(), call, recovery).await {
        Reply::Stream { mut frames, .. } => {
            while let Some(f) = frames.next().await {
                let raw = Utf8Bytes::try_from(f.data).expect("frame contains UTF-8");
                let frame = if raw.contains("\"error\"") || raw.contains("response.failed") {
                    match serde_json::from_str::<Value>(&raw) {
                        Ok(mut v) => {
                            let status = v["status"]
                                .as_u64()
                                .or_else(|| v["error"]["status"].as_u64())
                                .or_else(|| v["response"]["error"]["status"].as_u64())
                                .or_else(|| v["error"]["code"].as_u64())
                                .or_else(|| v["response"]["error"]["code"].as_u64())
                                .or_else(|| v["code"].as_u64())
                                .and_then(|n| u16::try_from(n).ok())
                                .unwrap_or(0);
                            let msg = v["error"]["message"]
                                .as_str()
                                .or_else(|| v["response"]["error"]["message"].as_str())
                                .or_else(|| v["message"].as_str())
                                .unwrap_or_default();
                            let cf_1010 = proxy::cloudflare_signature_block(status, msg);
                            normalize_ws_error_frame(raw, &mut v, cf_1010)
                        }
                        Err(_) => raw,
                    }
                } else {
                    raw
                };
                send(tx, frame).await?;
            }
            Ok(())
        }
        reply @ (Reply::Json(_) | Reply::RawJson { .. }) => {
            let v = reply.into_json_value().expect("JSON reply");
            send(tx, json!({ "type": "response.completed", "response": v }).to_string()).await
        }
        Reply::Error(status, body) => send(tx, error_event(status, &body)).await,
    }
}

/// A turn that asks the provider only to prepare, not to generate (`generate: false`).
fn warmup(body: &Value) -> bool {
    body.get("generate") == Some(&Value::Bool(false))
}

fn capture(
    app: &App,
    headers: &HeaderMap,
    sess: &mut Session,
    response: &mut Value,
    full: Option<&crate::affinity::History>,
    aggregate: &ir::Aggregate,
) {
    let Some(id) = response["id"].as_str() else { return };
    // Only the most recent responses need connection-local continuation state.
    if sess.upstream_responses.len() >= 100 {
        sess.upstream_responses.clear();
    }
    sess.upstream_responses.insert(id.to_string());
    if let (Some(key), Some(full)) = (&sess.key, full) {
        crate::affinity::complete_output(response, aggregate);
        app.sessions.remember(headers, key, response, full.clone());
    }
}

enum Native {
    Retry,
    Done,
    Gone,
    Fallback(&'static str),
}

async fn connect(
    app: &App,
    acct: &Arc<Account>,
    url: &str,
    headers: Vec<(String, String)>,
) -> Result<Upstream, UpstreamFailure> {
    let mut req = tungstenite::client::IntoClientRequest::into_client_request(url)
        .map_err(|e| UpstreamFailure::socket("handshake", &e))?;
    for (k, v) in headers {
        if let (Ok(name), Ok(val)) =
            (tungstenite::http::HeaderName::from_bytes(k.as_bytes()), tungstenite::http::HeaderValue::from_str(&v))
        {
            req.headers_mut().insert(name, val);
        }
    }
    // The shared TLS setup: roots are read once, sessions resume, and frames go out
    // without waiting for Nagle's algorithm.
    let tls = Some(tokio_tungstenite::Connector::Rustls(app.http.websocket_tls_for_account(acct)));
    let connecting = tokio_tungstenite::connect_async_tls_with_config(req, None, true, tls);
    let (ws, _) = tokio::time::timeout(Duration::from_secs(20), connecting)
        .await
        .map_err(|_| UpstreamFailure::timeout("handshake"))?
        .map_err(|e| UpstreamFailure::socket("handshake", &e))?;
    Ok(ws)
}

/// A server-side tool may already be running when its item is announced.
/// Only known, empty, model-produced items can safely precede a replay.
fn bufferable(v: &Value, text: &str) -> bool {
    use responses::{empty_part, empty_parts, empty_text};
    match v["type"].as_str() {
        Some("response.created" | "response.in_progress") => {
            let response = &v["response"];
            !matches!(response["status"].as_str(), Some("completed" | "failed" | "incomplete"))
                && (response["output"].is_null() || response["output"].as_array().is_some_and(Vec::is_empty))
        }
        Some("response.metadata" | "codex.response.metadata" | "codex.rate_limits" | "keepalive") => true,
        Some("response.content_part.added" | "response.reasoning_summary_part.added") => empty_part(&v["part"]),
        Some("response.output_item.added") => {
            let item = &v["item"];
            match item["type"].as_str() {
                Some("message") => empty_parts(&item["content"]),
                Some("reasoning") => {
                    empty_text(&item["encrypted_content"])
                        && empty_parts(&item["summary"])
                        && empty_parts(&item["content"])
                }
                Some("function_call") => empty_text(&item["arguments"]),
                Some("custom_tool_call") => empty_text(&item["input"]),
                _ => false,
            }
        }
        _ => text.trim().is_empty(),
    }
}

#[derive(Default)]
struct Handshake {
    frames: Vec<Utf8Bytes>,
    bytes: usize,
    committed: bool,
}

impl Handshake {
    const MAX_FRAMES: usize = 48;
    const MAX_BYTES: usize = 1024 * 1024;

    async fn flush(&mut self, tx: &mut ClientTx) -> Result<(), ClientGone> {
        self.committed = true;
        for frame in self.frames.drain(..) {
            send(tx, frame).await?;
        }
        Ok(())
    }

    async fn forward(&mut self, tx: &mut ClientTx, text: Utf8Bytes, hold: bool) -> Result<(), ClientGone> {
        // Send the frame crossing either bound directly, without retaining it.
        if !self.committed {
            if hold && self.frames.len() + 1 < Self::MAX_FRAMES && self.bytes + text.len() < Self::MAX_BYTES {
                self.bytes += text.len();
                self.frames.push(text);
                return Ok(());
            }
            self.flush(tx).await?;
        }
        send(tx, text).await
    }
}

async fn native_turn(
    app: &Arc<App>,
    headers: &HeaderMap,
    sess: &mut Session,
    body: &mut Value,
    full: Option<&crate::affinity::History>,
    tx: &mut ClientTx,
    recovery: &mut proxy::Recovery,
) -> Native {
    let cfg = app.cfg();
    let residency = match crate::upstream::residency_requirement(headers) {
        Ok(residency) => residency,
        Err(message) => {
            return if send(tx, error_event(400, &json!({"error":{"message":message}}))).await.is_ok() {
                Native::Done
            } else {
                Native::Gone
            };
        }
    };
    // Native websockets don't go through HTTP proxies.
    if !cfg.proxy_url.is_empty() {
        return Native::Fallback("global_proxy");
    }
    let (model, suffix) = ir::split_model_suffix(body["model"].as_str().unwrap_or_default());
    // Model groups, mapped models and the client's model limits are handled
    // on the HTTP pipeline.
    let admitted = crate::policy::admit_model(app, headers, &model);
    if model.is_empty()
        || cfg.model_groups.contains_key(&model)
        || admitted.as_ref().is_ok_and(|a| a.mapped.is_some())
        || admitted.is_err()
    {
        return Native::Fallback("model_group_or_policy");
    }

    let (only, model) = app.pool.route(&model);
    let model = app.pool.canonical(&model, only.as_ref());
    if only.as_ref().is_some_and(|o| *o != crate::accounts::Only::Provider(Provider::Codex)) {
        return Native::Fallback("provider_route");
    }

    // The turn's pre-output deadline runs from its start: a wait for a request slot counts.
    let pre_output_deadline = (cfg.stream_limits.pre_output_timeout_seconds > 0)
        .then(|| tokio::time::Instant::now() + Duration::from_secs(cfg.stream_limits.pre_output_timeout_seconds));
    // A native Codex client keeps the outer ChatGPT sign-in; anyone else goes on a grant
    // where Sign in with ChatGPT is on.
    let codex_client = crate::clients::is_codex(headers);
    // Apply the HTTP eligibility rules before creating a session assignment.
    let residency_excluded = match proxy::ineligible_accounts(
        app,
        Format::Responses,
        body,
        &model,
        only.as_ref(),
        residency.is_some(),
        codex_client,
    ) {
        Ok(ids) => ids,
        Err(_) => return Native::Fallback("unsupported_compaction"),
    };

    // Refresh the shared assignment every turn, including on an existing socket.
    let latency_context = cfg.latency_routing.then(|| crate::latency::Context::new(body, "ws"));
    let parent = (cfg.session_affinity && cfg.session_affinity_subagents)
        .then(|| crate::affinity::parent_session(headers, body))
        .flatten();
    // A corrective retry stays on the account that refused the turn, even
    // when session affinity is disabled or this account is a temporary detour.
    let selected = if let Some(selected) = sess.pending_selection.take() {
        selected
    } else {
        let selected = match app.sessions.pick_session_with_context(
            &app.pool,
            &cfg,
            &model,
            sess.key.as_deref(),
            false,
            &residency_excluded,
            only.as_ref(),
            latency_context.as_ref(),
            parent.as_ref(),
            codex_client,
        ) {
            Ok(pair) => pair,
            Err((status, message)) => {
                let (status, message) = if residency.is_some() && status == 404 {
                    (400, "Requested Codex residency requires an available Codex subscription route".to_string())
                } else {
                    (status, message)
                };
                let scope = proxy::LimitScope {
                    only,
                    exclude: residency_excluded,
                    codex_client,
                    session: sess.key.clone(),
                    pinned: None,
                };
                let (status, error) = proxy::no_account_left(
                    app,
                    Format::Responses,
                    &model,
                    &scope,
                    status,
                    json!({"error":{"message":message}}),
                    true,
                );
                let mut tracker = Tracker::new(app, Format::Responses, true, "ws", &model);
                tracker.client_app(headers);
                tracker.session(sess.key.as_deref(), sess.source, &cfg);
                tracker.resume_routes(recovery);
                tracker.unavailable(&scope);
                tracker.finish(status, &Usage::default(), None);
                let result = send(tx, error_event(status, &error)).await;
                return if result.is_ok() { Native::Done } else { Native::Gone };
            }
        };
        app.sessions.persist_selection(&selected).await;
        selected
    };
    sess.pending_selection = Some(selected.clone());
    let acct = selected.account.clone();
    let upstream_model = selected.model.clone();
    if acct.provider != Provider::Codex || !acct.is_oauth() || acct.proxy_url.is_some() {
        return Native::Fallback("account_ineligible");
    }
    // A non-Codex caller goes on the account's Sign in with ChatGPT grant, never on the
    // outer token. A grant that can't serve leaves the turn to HTTP, which moves on.
    let siwc = crate::siwc::applies(&acct, headers);
    if siwc && residency.is_some() {
        // Switched on since it was picked: HTTP finds a route that keeps the residency.
        return Native::Fallback("siwc_residency");
    }
    // A selected account can fail before opening a socket. Keep the reason
    // with the HTTP fallback, without counting an upstream send.
    let selected_at = chrono::Utc::now();
    let waiting = std::time::Instant::now();
    let preflight = || {
        let mut attempt = crate::state::RoutingAttempt::selected(&selected);
        attempt.started_at = selected_at;
        attempt.elapsed_ms = Some(waiting.elapsed().as_millis() as u64);
        attempt
    };
    let mut before_send = |status, failure| {
        let mut attempt = preflight();
        attempt.status = Some(status);
        attempt.failure = Some(failure);
        recovery.routes.push(attempt);
    };
    // The grant is checked every turn, on a reused socket too: one refused, paused or
    // unbound since the socket opened no longer serves, and one due is renewed first. This
    // happens before the turn waits for a slot: a renewal never holds one.
    if siwc && crate::siwc::ready(app, &acct).await.is_err() {
        sess.close_upstream("siwc_unavailable").await;
        before_send(401, "credential_refresh");
        return Native::Fallback("siwc_unavailable");
    }
    // Read before the token, so a renewal after this only makes the next turn reconnect.
    let siwc_generation = acct.state.lock().siwc_generation;
    // `never` keeps the session on its account: that account's own answer is the turn's,
    // and the turn never moves to another account for it.
    let kept = cfg.session_affinity
        && sess.key.is_some()
        && cfg.rebind_on(&model, Some(&upstream_model)) == crate::config::RebindOn::Never;
    // A slot on the account (`max-concurrent-per-account`), held until the turn ends. The
    // wait ends at the pre-output deadline; a client that leaves drops the turn, and the
    // wait with it.
    let limit = acct.concurrency_limit(&cfg);
    let gate = acct.concurrency();
    let slot = match gate.try_acquire(limit) {
        Some(slot) => Some(slot),
        None => {
            let wait = Duration::from_secs(cfg.account_concurrency_wait_seconds);
            let deadline = pre_output_deadline.unwrap_or_else(|| tokio::time::Instant::now() + wait);
            tokio::select! {
                slot = gate.acquire(limit, wait) => slot,
                _ = tokio::time::sleep_until(deadline) => None,
            }
        }
    };
    let Some(slot) = slot else {
        // Another account with a free slot may take the turn, unless `never` keeps the
        // session here. Clients read the message: it never names the account.
        let others = [acct.id.clone()];
        before_send(429, "account_busy");
        if !kept && proxy::another_slot_free(app, &cfg, &model, only.as_ref(), &others, codex_client) {
            recovery.skip = Some(acct.id.clone());
            return Native::Fallback("account_busy");
        }
        let message = format!(
            "the selected account is busy: {limit} requests are already in flight on it, and none finished in time"
        );
        let body = proxy::with_retry_after(
            json!({"error":{"message":message,"type":"rate_limit_error","code":"rate_limit_exceeded"}}),
            5,
        );
        let mut tracker = Tracker::new(app, Format::Responses, true, "ws", &model);
        tracker.client_app(headers);
        tracker.session(sess.key.as_deref(), sess.source, &cfg);
        tracker.resume_routes(recovery);
        tracker.unavailable(&proxy::LimitScope {
            only,
            exclude: residency_excluded,
            codex_client,
            session: sess.key.clone(),
            pinned: kept.then(|| acct.id.clone()),
        });
        tracker.finish(429, &Usage::default(), None);
        let result = send(tx, error_event(429, &body)).await;
        return if result.is_ok() { Native::Done } else { Native::Gone };
    };
    let (cache_key, cache_scope) =
        crate::cache::key(headers, body, sess.key.as_deref(), sess.source, &cfg.prompt_cache);
    let identity_epoch = acct.state.lock().identity_epoch;
    let provider_session = app.sessions.provider_session(sess.key.as_deref(), &acct, cfg.provider_session_idle_seconds);
    let reuse = sess.upstream.as_ref().is_some_and(|(a, _)| a.id == acct.id)
        && sess.upstream_identity_epoch == identity_epoch
        && sess.upstream_siwc == siwc
        && (!siwc || sess.upstream_siwc_generation == siwc_generation)
        && sess.upstream_session.as_deref() == Some(provider_session.as_str());
    if !reuse {
        sess.close_upstream("account_changed").await;
        if !siwc && crate::oauth::ensure_fresh(app, &acct, chrono::Duration::minutes(5), false).await.is_err() {
            before_send(401, "credential_refresh");
            return Native::Fallback("oauth_refresh");
        }
        let token = if siwc {
            Some(crate::siwc::credentials(&acct).0).filter(|t| !t.is_empty())
        } else {
            match &*acct.cred.read() {
                crate::accounts::Credential::OAuth(o) => Some(o.access_token.clone()),
                crate::accounts::Credential::ApiKey { .. } => None,
            }
        };
        if siwc && token.is_none() {
            before_send(401, "credential_refresh");
            return Native::Fallback("siwc_unavailable");
        }
        let service_tier = body["service_tier"].as_str();
        let (url, mut upstream_headers) = crate::upstream::codex_ws_url_for(
            &acct,
            &app.cfg(),
            headers,
            &upstream_model,
            service_tier,
            siwc.then_some(&provider_session),
        );
        if !siwc {
            crate::upstream::bind_codex_session(&mut upstream_headers, &provider_session);
        }
        sess.upstream_destination = crate::state::RoutingAttempt::destination(&url);
        match connect(app, &acct, &url, upstream_headers).await {
            Ok(ws) => {
                sess.upstream_siwc = siwc;
                sess.upstream_siwc_generation = siwc_generation;
                sess.upstream_token = token;
                sess.upstream_quota_epoch = acct.quota_epoch();
                sess.upstream_identity_epoch = identity_epoch;
                sess.upstream_session = Some(provider_session);
                sess.upstream = Some((acct, ws));
            }
            Err(e) => {
                e.log(&sess.connection_id, "handshake_fallback");
                let mut attempt = preflight();
                attempt.destination = Some(sess.upstream_destination);
                attempt.transport = Some("ws");
                attempt.status = Some(e.status);
                attempt.failure = Some("upstream_connect");
                recovery.routes.push(attempt);
                return Native::Fallback("connect_failed");
            }
        }
    }
    let (acct, mut up) = sess.upstream.take().unwrap();
    let replay = body["previous_response_id"].as_str().is_some_and(|prev| !sess.upstream_responses.contains(prev));
    let replay_input = if replay {
        let Some(full) = full else {
            sess.upstream = Some((acct, up));
            let err = json!({"error":{"message":"Previous response is unavailable on this connection; resend full conversation input without previous_response_id", "code":"previous_response_not_found"}});
            return if send(tx, error_event(400, &err)).await.is_ok() { Native::Done } else { Native::Gone };
        };
        Some(full.to_values())
    } else {
        None
    };

    let cache_request = crate::cache::Requested::of(body);

    let mut payload = body.take();
    if payload["prompt_cache_key"].is_null()
        && let Some(key) = cache_key
    {
        payload["prompt_cache_key"] = key.into();
    }
    if let Some(input) = replay_input {
        payload["input"] = Value::Array(input);
        payload.as_object_mut().unwrap().remove("previous_response_id");
    }
    if siwc {
        crate::siwc::sanitize_body(&mut payload, &upstream_model, true, suffix.is_some());
    } else {
        crate::upstream::sanitize_codex_body(&mut payload, &upstream_model, true);
        if crate::upstream::account_uses_chatgpt_codex_audio_url(&acct) {
            crate::upstream::normalize_codex_input_audio(&mut payload);
        }
    }
    if let Some(r) = &suffix
        && let Some(e) = r.effort_level()
    {
        payload["reasoning"]["effort"] = e.into();
    }
    crate::upstream::codex_effort(&mut payload, &upstream_model);
    payload["type"] = "response.create".into();
    if recovery.search_retried {
        crate::upstream::repair_search_replay(&mut payload);
    }
    if !siwc {
        crate::upstream::order_codex_body(&mut payload);
    }

    let mut tracker = Tracker::new(app, Format::Responses, true, "ws", &model);
    tracker.client_app(headers);
    // Codex preparation preserves both requested-speed fields.
    tracker.requested_speed(&payload);
    tracker.session(sess.key.as_deref(), sess.source, &cfg);
    tracker.latency_context(latency_context);
    tracker.resume_routes(recovery);
    tracker.selected(&selected);
    tracker.upstream(sess.upstream_destination, "ws");
    let quota_epoch = tracker.epoch.quota;
    sess.upstream_quota_epoch = quota_epoch;
    tracker.slot = Some(slot);
    tracker.cache_policy(crate::cache::Policy::for_request(
        &cache_request,
        &payload,
        Format::Responses,
        cache_scope,
        None,
    ));
    let generate_false = warmup(&payload);
    let wire = payload.to_string();
    let deadline = pre_output_deadline.map_or_else(
        || send_deadline(wire.len()),
        |d| d.saturating_duration_since(tokio::time::Instant::now()).min(send_deadline(wire.len())),
    );
    if let Err(failure) =
        upstream_write_within(deadline, "send", up.send(tungstenite::Message::Text(wire.into()))).await
    {
        failure.log(&sess.connection_id, "send_fallback");
        tracker.diagnostic_failure(failure.diagnostic.clone());
        if pre_output_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
            sess.discard_upstream();
            tracker.finish(504, &Usage::default(), Some("upstream pre-output deadline exceeded".into()));
            return if send(tx, error_event(504, &json!({"error":{"message":"upstream pre-output deadline exceeded"}})))
                .await
                .is_ok()
            {
                Native::Done
            } else {
                Native::Gone
            };
        }
        // A send only fails or times out with part of the message still unwritten, and the
        // socket is dropped here, so upstream never received the request: HTTP runs it once.
        sess.discard_upstream();
        tracker.attempt_result(failure.status, Some("upstream_send"));
        tracker.save_routes(recovery);
        tracker.cancel();
        return Native::Fallback("send_failed");
    }

    let mut parser = responses::Parser::default();
    parser.set_reject_empty_incomplete(!generate_false);
    let mut aggregate = ir::Aggregate::default();
    let mut usage = Usage::default();
    let mut evs = Vec::new();
    let mut error: Option<(u16, String)> = None;
    let mut handshake = Handshake::default();
    // Held frames reach the client within 20 s, or halfway to the pre-output deadline
    // when that is shorter, so the client sees `response.created` before timeout.
    let now = tokio::time::Instant::now();
    let hold_limit = Duration::from_secs(20);
    let release_at =
        now + pre_output_deadline.map_or(hold_limit, |d| (d.saturating_duration_since(now) / 2).min(hold_limit));
    let mut saw_first_token = false;
    let mut terminal = false;
    let drop_private = !proxy::reads_private_events(headers);
    let mut sequence = proxy::PublicSequence::default();
    // A turn whose account the session can't leave, or with no other account to take it,
    // stays here: the account's own answer reaches the client.
    let elsewhere = || !kept && app.pool.another_can_serve_for(&model, &acct.id, only.as_ref(), codex_client);
    loop {
        // The pre-output deadline holds until generated content or a tool call arrives, not
        // just until held frames went out: a stall after `response.created` still ends then.
        let read_timeout = pre_output_deadline
            .filter(|_| !saw_first_token)
            .map_or(Duration::from_secs(600), |d| d.saturating_duration_since(tokio::time::Instant::now()));
        let next = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(release_at), if !handshake.committed && !handshake.frames.is_empty() => {
                if handshake.flush(tx).await.is_err() {
                    sess.discard_upstream();
                    tracker.finish(499, &usage, Some("client disconnected".into()));
                    return Native::Gone;
                }
                continue;
            }
            Some(text) = next_interrupt(&mut sess.interrupts) => {
                if handshake.flush(tx).await.is_err() {
                    sess.discard_upstream();
                    tracker.finish(499, &usage, Some("client disconnected".into()));
                    return Native::Gone;
                }
                // The client explicitly asked to stop this response; an empty incomplete end is expected.
                parser.set_reject_empty_incomplete(false);
                // The response still ends with response.completed, read as usual.
                if let Err(failure) = upstream_write("interrupt", up.send(tungstenite::Message::Text(text.into()))).await {
                    failure.log(&sess.connection_id, "interrupt");
                }
                continue;
            }
            next = tokio::time::timeout(read_timeout, up.next()) => next,
        };
        let text: Utf8Bytes = match next {
            Ok(Some(Ok(tungstenite::Message::Text(t)))) => {
                Utf8Bytes::try_from(bytes::Bytes::from(t)).expect("validated websocket text")
            }
            Ok(Some(Ok(tungstenite::Message::Binary(b)))) => String::from_utf8_lossy(&b).into_owned().into(),
            Ok(Some(Ok(tungstenite::Message::Close(frame)))) => {
                tracing::warn!(
                    connection_id = sess.connection_id,
                    phase = "turn",
                    close_code = frame.as_ref().map(|frame| u16::from(frame.code)),
                    "codex upstream websocket closed during turn"
                );
                if let Err(failure) = upstream_write("flush", up.flush()).await {
                    failure.log(&sess.connection_id, "turn_close");
                }
                tracker.diagnostic_failure(crate::diagnostics::Failure::classified("upstream_websocket_closed"));
                error = Some((502, "codex websocket closed".into()));
                break;
            }
            Ok(None) => {
                tracing::warn!(
                    connection_id = sess.connection_id,
                    phase = "turn",
                    "codex upstream websocket ended during turn"
                );
                tracker.diagnostic_failure(crate::diagnostics::Failure::classified("upstream_websocket_closed"));
                error = Some((502, "codex websocket closed".into()));
                break;
            }
            Ok(Some(Ok(tungstenite::Message::Ping(_)))) => {
                if let Err(failure) = upstream_write("flush", up.flush()).await {
                    failure.log(&sess.connection_id, "turn");
                    tracker.diagnostic_failure(failure.diagnostic.clone());
                    error = Some((failure.status, failure.message));
                    break;
                }
                continue;
            }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(e))) => {
                let failure = UpstreamFailure::socket("read", &e);
                failure.log(&sess.connection_id, "turn");
                tracker.diagnostic_failure(failure.diagnostic.clone());
                error = Some((failure.status, failure.message));
                break;
            }
            Err(_) => {
                let failure = UpstreamFailure::timeout("read");
                failure.log(&sess.connection_id, "turn");
                tracker.diagnostic_failure(failure.diagnostic.clone());
                error = Some((failure.status, failure.message));
                break;
            }
        };
        if text.len() > cfg.stream_limits.for_model(&upstream_model) {
            tracker.diagnostic_failure(crate::diagnostics::Failure::classified("upstream_event_limit"));
            error = Some((502, crate::sse::LIMIT_ERROR.into()));
            break;
        }
        // The shared text-delta validator also returns the text and output
        // index, which the parser needs to rebuild local history.
        if !sequence.shifted()
            && handshake.committed
            && saw_first_token
            && parser.append_passthrough_text_delta(&text, &mut aggregate)
        {
            if send(tx, text).await.is_err() {
                sess.discard_upstream();
                tracker.finish(499, &usage, Some("client disconnected".into()));
                return Native::Gone;
            }
            continue;
        }
        let mut v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        tracker.observe_wire(&v);
        let kind = v["type"].as_str().unwrap_or_default();
        let err_headers = if matches!(kind, "error" | "response.failed") {
            ws_error_headers(&v)
        } else {
            reqwest::header::HeaderMap::new()
        };
        if !err_headers.is_empty() {
            crate::quota::observe(&acct, &err_headers, quota_epoch);
        }
        crate::quota::observe_codex_event(&acct, &v, quota_epoch);
        // The message is already parsed; the parser reads the value, not the text.
        parser.feed_event(None, "", Some(&v), &mut evs);
        let private = drop_private && proxy::private_frame(None, Some(&v), &evs);
        for ev in evs.drain(..) {
            saw_first_token |=
                matches!(ev, Event::Text(_) | Event::Commentary(_) | Event::Reasoning(_) | Event::ToolStart { .. });
            aggregate.push(&ev);
            tracker.observe_stream_event(&ev);
            match ev {
                Event::Usage(u) => usage.merge(&u),
                Event::Error { status, message } => error = Some((status, message)),
                _ => {}
            }
        }
        let hold = !handshake.committed && bufferable(&v, &text);
        if private {
            sequence.omit(Some(&v));
            proxy::count_private_dropped(proxy::client_app(headers));
            // Unknown private events can also indicate work has started.
            if !hold && !handshake.committed && handshake.flush(tx).await.is_err() {
                sess.discard_upstream();
                tracker.finish(499, &usage, Some("client disconnected".into()));
                return Native::Gone;
            }
            continue;
        }
        terminal = matches!(
            kind,
            "response.completed" | "response.incomplete" | "response.done" | "response.failed" | "error"
        );
        if terminal && let Some((status, msg)) = error.clone() {
            let detail = if v["response"]["error"].is_object() {
                &v["response"]["error"]
            } else if v["error"].is_object() {
                &v["error"]
            } else {
                &v
            };
            let code = detail["code"].as_str().or(detail["type"].as_str()).unwrap_or_default();
            let status =
                if code == "auth_unavailable" && !proxy::ambiguous_upstream_status(status) { 401 } else { status };
            let uncommitted = !handshake.committed;
            let mut fallback = None;
            if proxy::ambiguous_upstream_status(status) {
                let clean = proxy::ambiguous_upstream_message(status, &msg);
                let failure =
                    crate::diagnostics::Failure::classified(crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME);
                tracker.diagnostic_failure(failure.clone());
                tracing::warn!(
                    request_id = tracker.request_id(),
                    connection_id = sess.connection_id,
                    account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                    status,
                    failure_kind = failure.kind,
                    "codex upstream websocket timed out with unknown outcome; answering without fallback"
                );
                acct.attempt_error(tracker.epoch, format!("{status}: {clean}"), None);
                let body = crate::formats::error_body(Format::Responses, status, &clean);
                if handshake.forward(tx, error_event(status, &body).into(), false).await.is_err() {
                    sess.discard_upstream();
                    tracker.finish(499, &usage, Some("client disconnected".into()));
                    return Native::Gone;
                }
                sess.upstream = Some((acct.clone(), up));
                tracker.finish(status, &usage, Some(clean));
                return Native::Done;
            }
            if msg == responses::EMPTY_INCOMPLETE_ERROR && status == 502 {
                sess.discard_upstream();
                close_upstream(&mut up, &sess.connection_id, "empty_incomplete").await;
                // A warmup never moves to HTTP, which would run it as inference.
                if uncommitted && !generate_false && elsewhere() {
                    recovery.skip = Some(acct.id.clone());
                    tracker.finish_fallback(status, &usage, Some(msg));
                    tracker.save_routes(recovery);
                    return Native::Fallback("upstream_failed");
                }
                let body = json!({"error":{"message":msg,"type":"server_error","code":responses::error_code(status)}});
                if handshake.forward(tx, error_event(status, &body).into(), false).await.is_err() {
                    tracker.finish(499, &usage, Some("client disconnected".into()));
                    return Native::Gone;
                }
                tracker.finish(status, &usage, Some(msg));
                return Native::Done;
            } else if siwc && crate::siwc::unsupported_capability(&text) {
                // The shared subscription lacks what this turn needs: the account is fine.
                // HTTP moves the turn to a route off the grant, or answers 400.
                tracker.not_the_accounts_failure();
                if uncommitted && elsewhere() {
                    recovery.skip = Some(acct.id.clone());
                    fallback = Some("siwc_unsupported");
                }
            } else if proxy::cloudflare_signature_block(status, &msg)
                || proxy::request_scoped_status(acct.provider, status)
            {
                tracker.not_the_accounts_failure();
            } else if siwc && matches!(status, 401 | 403) {
                // The grant was refused: renew it (never the outer sign-in) and try again
                // once. The account isn't cooled: Codex clients still use the outer one.
                let mut retry = false;
                if status == 401 && recovery.refreshed.is_none() {
                    recovery.refreshed = Some(acct.id.clone());
                    retry = crate::siwc::ensure_fresh_for_token(
                        app,
                        &acct,
                        crate::siwc::refresh_lead(),
                        true,
                        sess.upstream_token.as_deref(),
                    )
                    .await
                    .is_ok();
                }
                if retry && uncommitted {
                    sess.discard_upstream();
                    close_upstream(&mut up, &sess.connection_id, "auth_rejected").await;
                    tracker.attempt_result(status, None);
                    tracker.save_routes(recovery);
                    tracker.cancel();
                    return Native::Retry;
                }
                if !retry && status == 401 {
                    crate::siwc::refuse_access(&acct, sess.upstream_token.as_deref());
                } else if status == 403 {
                    crate::siwc::pause(&acct, &text);
                }
                app.broadcast("accounts", Value::Null);
                error = Some((status, msg.clone()));
                if uncommitted && elsewhere() {
                    recovery.skip = Some(acct.id.clone());
                    fallback = Some("upstream_closed");
                }
            } else if matches!(status, 402 | 429) && proxy::quota_exhausted(&acct, &model, status, &text) {
                proxy::mark_quota_exhausted(&acct, tracker.epoch, &model, &err_headers, &text);
                app.broadcast("accounts", Value::Null);
                if !kept {
                    fallback = Some("upstream_failed");
                }
            } else if status == 401 || (status == 403 && !proxy::forbidden_for_good(&text)) {
                // A 403 that a new token may fix is handled like a 401: renew and retry
                // once while nothing reached the client.
                if status == 401 {
                    proxy::log_codex_401(&acct, sess.upstream_token.as_deref(), tracker.request_id());
                }
                if recovery.refreshed.is_none() {
                    recovery.refreshed = Some(acct.id.clone());
                    let sent = sess.upstream_token.as_deref();
                    let refreshed =
                        crate::oauth::ensure_fresh_for_token(app, &acct, chrono::Duration::minutes(5), true, sent)
                            .await;
                    if refreshed.is_ok() {
                        if uncommitted {
                            sess.discard_upstream();
                            close_upstream(&mut up, &sess.connection_id, "auth_rejected").await;
                            tracker.attempt_result(status, None);
                            tracker.save_routes(recovery);
                            tracker.cancel();
                            return Native::Retry;
                        }
                    } else if refreshed.as_ref().err().is_none_or(|e| !crate::oauth::lock_busy(e)) {
                        acct.handle_auth_failure(
                            status,
                            sent,
                            chrono::Utc::now() + chrono::Duration::seconds(60),
                            "token refresh failed",
                            true,
                        );
                    }
                } else {
                    acct.handle_auth_failure(
                        status,
                        sess.upstream_token.as_deref(),
                        chrono::Utc::now() + chrono::Duration::seconds(60),
                        "refreshed token refused",
                        false,
                    );
                }
                error = Some((status, msg.clone()));
                if uncommitted && elsewhere() {
                    recovery.skip = Some(acct.id.clone());
                    fallback = Some("upstream_closed");
                }
            } else if status == 403 {
                // A region, plan or terms block that no new token fixes: the account sits
                // out, and HTTP moves the turn while nothing reached the client.
                acct.handle_auth_failure(
                    status,
                    sess.upstream_token.as_deref(),
                    chrono::Utc::now() + chrono::Duration::minutes(10),
                    &format!("{status}: {msg}"),
                    false,
                );
                app.broadcast("accounts", Value::Null);
                if uncommitted && elsewhere() {
                    recovery.skip = Some(acct.id.clone());
                    fallback = Some("upstream_forbidden");
                }
            } else if proxy::protection_refused(Provider::Codex, status, &msg) {
                if uncommitted
                    && status == 502
                    && !recovery.search_retried
                    && crate::upstream::can_repair_search_replay(&payload)
                {
                    recovery.search_retried = true;
                    sess.upstream = Some((acct, up));
                    tracker.attempt_result(status, None);
                    tracker.save_routes(recovery);
                    tracker.cancel();
                    return Native::Retry;
                }
                tracker.diagnostic_failure(crate::diagnostics::Failure::classified("response_protection_unavailable"));
            } else if proxy::at_capacity(status, &text)
                || (status >= 500 && !proxy::ambiguous_upstream_status(status) && code == "server_is_overloaded")
            {
                // A bare 5xx is ambiguous. A specific overload rejection before any output,
                // even as the very first frame, ran no work and can safely move to HTTP.
                tracker.attempt_result(status, Some("upstream_overloaded"));
                acct.attempt_error(
                    tracker.epoch,
                    format!("{status}: {msg}"),
                    Some(chrono::Utc::now() + chrono::Duration::seconds(30)),
                );
                app.broadcast("accounts", Value::Null);
                if !kept {
                    fallback = Some("upstream_busy");
                }
            } else if status == 429 {
                let until = proxy::reset_after(&err_headers, &text)
                    .unwrap_or_else(|| chrono::Utc::now() + chrono::Duration::seconds(60));
                acct.rate_limit_for(tracker.epoch, &model, until, &format!("429: {msg}"));
                app.broadcast("accounts", Value::Null);
                if elsewhere() {
                    fallback = Some("upstream_busy");
                }
            }
            // A warmup (`generate: false`) never moves to HTTP, which can only run it as
            // inference: the upstream's own refusal reaches the client.
            if uncommitted
                && !generate_false
                && let Some(reason) = fallback
            {
                sess.discard_upstream();
                close_upstream(&mut up, &sess.connection_id, reason).await;
                tracker.finish_fallback(status, &usage, Some(msg));
                tracker.save_routes(recovery);
                return Native::Fallback(reason);
            }
        }
        let completed = matches!(kind, "response.completed" | "response.incomplete");
        let mut modified = drop_private && sequence.adjust(None, &mut v);
        if let Some((status, _)) = &error {
            let scope = proxy::LimitScope {
                only: only.clone(),
                exclude: residency_excluded.clone(),
                codex_client,
                session: None,
                pinned: kept.then(|| acct.id.clone()),
            };
            tracker.unavailable(&scope);
            if *status == 429 {
                modified |= proxy::update_limit_frame(app, &model, &scope, &mut v, true);
            }
        }
        let text = if modified { v.to_string().into() } else { text };
        let cf_1010 = error.as_ref().is_some_and(|(s, m)| proxy::cloudflare_signature_block(*s, m));
        if error.is_none()
            && completed
            && let Some(response) = v.get_mut("response")
        {
            capture(app, headers, sess, response, full, &aggregate);
        }
        let out_frame = normalize_ws_error_frame(text, &mut v, cf_1010);
        if handshake.forward(tx, out_frame, hold).await.is_err() {
            sess.discard_upstream();
            tracker.finish(499, &usage, Some("client disconnected".into()));
            return Native::Gone;
        }
        if terminal {
            break;
        }
    }
    if terminal && !error.as_ref().is_some_and(|(status, _)| matches!(status, 401 | 403)) {
        sess.upstream = Some((acct.clone(), up));
    } else {
        sess.discard_upstream();
    }
    if !terminal {
        // The upstream socket died mid-turn: tell the client and reconnect next turn.
        let (status, msg) = error.clone().unwrap_or((502, "codex websocket closed".into()));
        let body = json!({ "error": { "message": msg, "type": "upstream_error" } });
        if handshake.forward(tx, error_event(status, &body).into(), false).await.is_err() {
            tracker.finish(status, &usage, Some(msg));
            return Native::Gone;
        }
    }
    match error {
        Some((s, m)) => tracker.finish(s, &usage, Some(m)),
        None => {
            acct.record_ok_for(tracker.epoch, &model);
            tracker.finish(200, &usage, None)
        }
    }
    Native::Done
}

#[cfg(test)]
#[path = "ws_cancel_tests.rs"]
mod cancellation_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{DuplexStream, duplex};
    use tokio_tungstenite::WebSocketStream;
    use tungstenite::protocol::Role;

    async fn blocked_upstream() -> (WebSocketStream<DuplexStream>, DuplexStream) {
        let (socket, peer) = duplex(1);
        (WebSocketStream::from_raw_socket(socket, Role::Client, None).await, peer)
    }

    async fn buffered_upstream(buffer: Vec<u8>) -> (Session, WebSocketStream<tokio::net::TcpStream>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let up = WebSocketStream::from_partially_read(
            tokio_tungstenite::MaybeTlsStream::Plain(client),
            buffer,
            Role::Client,
            None,
        )
        .await;
        let pool = crate::accounts::Pool::default();
        pool.reload(&crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "local-mock".into(), ..Default::default() }],
            ..Default::default()
        });
        let acct = pool.all().pop().unwrap();
        let sess = Session {
            upstream: Some((acct, up)),
            upstream_responses: HashSet::from(["prior-response".into()]),
            upstream_quota_epoch: 7,
            key: Some("retained-session".into()),
            ..Default::default()
        };
        (sess, peer)
    }

    #[tokio::test]
    async fn ready_upstream_drain_stops_at_frame_budget() {
        for frames in [MAX_IDLE_DRAIN - 1, MAX_IDLE_DRAIN, MAX_IDLE_DRAIN + 1] {
            // Every Pong is already buffered, so TCP batching cannot change the ready-frame count.
            let (mut sess, _peer) = buffered_upstream([0x8a, 0].repeat(frames)).await;
            tokio::time::timeout(Duration::from_secs(1), drain_idle_upstream(&mut sess))
                .await
                .expect("a ready upstream drain must return within its frame budget");
            if frames < MAX_IDLE_DRAIN {
                assert!(sess.upstream.is_some());
                assert!(sess.upstream_responses.contains("prior-response"));
                assert_eq!(sess.upstream_quota_epoch, 7);
            } else {
                assert!(sess.upstream.is_none());
                assert!(sess.upstream_responses.is_empty());
                assert_eq!(sess.upstream_quota_epoch, 0);
            }
            assert_eq!(sess.key.as_deref(), Some("retained-session"));
        }
    }

    #[tokio::test]
    async fn ready_upstream_close_is_drained_before_submitting_next_turn() {
        // Buffered server Ping and normal Close make readiness independent of network scheduling.
        let (mut sess, mut peer) = buffered_upstream(vec![0x89, 1, b'p', 0x88, 2, 0x03, 0xe8]).await;
        tokio::time::timeout(Duration::from_secs(1), drain_idle_upstream(&mut sess)).await.unwrap();
        assert!(sess.upstream.is_none());
        assert!(sess.upstream_responses.is_empty());
        assert_eq!(sess.upstream_quota_epoch, 0);
        assert_eq!(sess.key.as_deref(), Some("retained-session"));
        let pong = tokio::time::timeout(Duration::from_secs(1), peer.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(pong, tungstenite::Message::Pong(vec![b'p'].into()));
        let close = tokio::time::timeout(Duration::from_secs(1), peer.next()).await.unwrap().unwrap().unwrap();
        assert!(matches!(close, tungstenite::Message::Close(_)));
    }

    #[test]
    fn turn_uploads_get_time_for_slow_uplinks() {
        assert_eq!(send_deadline(1024), UPSTREAM_WRITE_TIMEOUT);
        // A 6 MB turn at 300 KB/s takes about 20 s; the deadline covers a 256 kbit/s uplink.
        assert_eq!(send_deadline(6 << 20), UPSTREAM_WRITE_TIMEOUT + Duration::from_secs(192));
    }

    #[tokio::test]
    async fn upstream_send_flush_and_close_stop_at_write_deadline() {
        let (mut sender, _sender_peer) = blocked_upstream().await;
        let (mut flusher, _flusher_peer) = blocked_upstream().await;
        let (mut closer, _closer_peer) = blocked_upstream().await;
        // Feed queues a frame; the unread one-byte transport blocks its flush.
        flusher.feed(tungstenite::Message::Text("queued request".into())).await.unwrap();
        let started = tokio::time::Instant::now();
        let failures = tokio::time::timeout(UPSTREAM_WRITE_TIMEOUT + Duration::from_secs(3), async {
            futures::join!(
                upstream_write("send", sender.send(tungstenite::Message::Text("submitted request".into()))),
                upstream_write("flush", flusher.flush()),
                upstream_write("close", closer.close(None)),
            )
        })
        .await
        .expect("blocked websocket writes outlived their deadline");
        assert!(started.elapsed() >= UPSTREAM_WRITE_TIMEOUT);
        for (operation, result) in [("send", failures.0), ("flush", failures.1), ("close", failures.2)] {
            let failure = result.expect_err("an unread duplex transport must block");
            assert_eq!(failure.status, 504);
            assert_eq!(failure.operation, operation);
            assert_eq!(failure.message, format!("codex websocket {operation} timed out"));
        }
    }

    #[test]
    fn upstream_failure_diagnostics_exclude_frames_credentials_bodies_and_urls() {
        let secret = "private-prompt-token-account";
        let errors = [
            tungstenite::Error::WriteBufferFull(Box::new(tungstenite::Message::Text(secret.into()))),
            tungstenite::Error::Utf8(secret.into()),
            tungstenite::Error::Url(tungstenite::error::UrlError::UnableToConnect(secret.into())),
            tungstenite::Error::Io(std::io::Error::other(secret)),
            tungstenite::Error::Http(Box::new(
                tungstenite::http::Response::builder()
                    .status(403)
                    .header("authorization", secret)
                    .body(Some(secret.as_bytes().to_vec()))
                    .unwrap(),
            )),
        ];
        for error in errors {
            let failure = UpstreamFailure::socket("send", &error);
            assert_eq!(failure.status, 502);
            assert!(!failure.message.contains(secret));
            assert!(failure.message.starts_with("codex websocket send failed:"));
        }
        let error = tungstenite::Error::Protocol(tungstenite::error::ProtocolError::ResetWithoutClosingHandshake);
        assert!(UpstreamFailure::socket("read", &error).message.contains("Connection reset without closing handshake"));
    }

    #[test]
    fn ws_error_headers_extracts_bounded_headers_from_error_frames() {
        let mut big = serde_json::Map::new();
        big.insert("retry-after".into(), json!("5"));
        big.insert("x-newline".into(), json!("\n5\n"));
        for i in 0..80 {
            big.insert(format!("x-extra-{i}"), json!("ok"));
        }
        big.insert("x-too-long".into(), json!("a".repeat(2000)));
        big.insert("bad header name".into(), json!("nope"));
        big.insert("x-object".into(), json!({"nested": true}));
        let frame = json!({
            "type": "error",
            "headers": {
                "retry-after": 120,
                "x-flag": true,
                "x-empty": "   "
            },
            "body": {
                "headers": {
                    "retry-after": "999",
                    "x-codex-primary-used-percent": "75"
                }
            },
            "error": {
                "headers": big
            }
        });
        let headers = ws_error_headers(&frame);
        // `error.headers` takes precedence over `body.headers` and top-level `headers` (matching Codex 0.177.1).
        assert_eq!(headers.get("retry-after").and_then(|v| v.to_str().ok()), Some("5"));
        assert!(headers.get("x-newline").is_none(), "control chars in header values must be rejected");
        assert!(headers.get("x-empty").is_none());
        assert!(headers.get("x-too-long").is_none());
        assert!(headers.get("x-object").is_none());
        assert_eq!(headers.len(), 64);

        let failed = json!({
            "type": "response.failed",
            "response": {
                "error": {
                    "code": "rate_limit_exceeded",
                    "headers": { "retry-after": "42" }
                }
            }
        });
        assert_eq!(ws_error_headers(&failed).get("retry-after").and_then(|v| v.to_str().ok()), Some("42"));

        // Smaller map verifies body + top-level fallback when error.headers does not fill the cap.
        let layered = ws_error_headers(&json!({
            "type": "error",
            "headers": { "retry-after": 12, "x-flag": true },
            "body": { "headers": { "x-codex-primary-used-percent": "75" } },
            "error": { "headers": { "retry-after": "5" } }
        }));
        assert_eq!(layered.get("retry-after").and_then(|v| v.to_str().ok()), Some("5"));
        assert_eq!(layered.get("x-flag").and_then(|v| v.to_str().ok()), Some("true"));
        assert_eq!(layered.get("x-codex-primary-used-percent").and_then(|v| v.to_str().ok()), Some("75"));
    }

    #[test]
    fn ws_error_frame_normalizes_numeric_codes_and_cloudflare_1010() {
        let normalize = |mut v: Value, cf_1010: bool| -> Value {
            let raw = Utf8Bytes::from(v.to_string());
            let out = normalize_ws_error_frame(raw, &mut v, cf_1010);
            serde_json::from_str(out.as_str()).unwrap()
        };

        // Nested error.code number becomes a string.
        let out = normalize(json!({"type": "error", "status": 429, "error": {"code": 429, "message": "limit"}}), false);
        assert_eq!(out["error"]["code"], "429");

        // Flat top-level code number on error frame becomes a string.
        let out = normalize(json!({"type": "error", "code": 500, "message": "boom"}), false);
        assert_eq!(out["code"], "500");

        // Nested response.failed.response.error.code number becomes a string.
        let out = normalize(
            json!({
                "type": "response.failed",
                "response": { "status": "failed", "error": { "code": 400, "message": "bad" } }
            }),
            false,
        );
        assert_eq!(out["response"]["error"]["code"], "400");

        // Cloudflare 403 `error code: 1010` gets unauthorized_client on WS error frames too.
        let out = normalize(
            json!({
                "type": "error",
                "status": 403,
                "error": { "code": 403, "message": "error code: 1010" }
            }),
            true,
        );
        assert_eq!(out["error"]["code"], "unauthorized_client");
    }

    #[tokio::test]
    async fn native_ws_error_frame_headers_update_quota_and_rate_limit_wait() {
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_base = format!("http://{}", upstream_listener.local_addr().unwrap());
        let upstream_task = tokio::spawn(async move {
            let (socket, _) = upstream_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let _ = ws.next().await;
            ws.send(tungstenite::Message::Text(
                json!({
                    "type": "error",
                    "status": 429,
                    "headers": {
                        "retry-after": "180",
                        "x-codex-primary-window-minutes": "300",
                        "x-codex-primary-used-percent": "88"
                    },
                    "error": { "message": "rate limit exceeded", "type": "rate_limit_error" }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        });

        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry {
                api_key: "loopback-only".into(),
                base_url: Some(upstream_base.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        {
            let acct = &app.pool.all()[0];
            *acct.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
                access_token: "loopback-only".into(),
                base_url: Some(upstream_base),
                ..Default::default()
            });
            acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);
        }

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_app = app.clone();
        let proxy_task = tokio::spawn(async move {
            axum::serve(
                proxy_listener,
                crate::server::router(proxy_app).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("ws://{proxy_addr}/v1/responses")).await.unwrap();
        client
            .send(tungstenite::Message::Text(
                json!({ "type": "response.create", "model": "gpt-6.1-sol", "input": "hi" }).to_string().into(),
            ))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(3), client.next()).await.unwrap().unwrap().unwrap();
        let tungstenite::Message::Text(reply_text) = reply else { panic!("expected text error frame") };
        let reply_json: Value = serde_json::from_str(&reply_text).unwrap();
        assert_eq!(reply_json["type"], "error");
        assert_eq!(reply_json["status"], 429);

        {
            let acct = &app.pool.all()[0];
            let st = acct.state.lock();
            assert_eq!(st.quota.five_hour_remaining("gpt-6.1-sol"), Some(12.0));
            let wait = st
                .cooldowns
                .get("gpt-6.1-sol")
                .expect("429 should set model cooldown")
                .signed_duration_since(chrono::Utc::now())
                .num_seconds();
            assert!(wait > 120, "retry-after header should drive cooldown (>120s), got {wait}s");
        }

        proxy_task.abort();
        upstream_task.await.unwrap();
    }

    #[tokio::test]
    async fn native_ws_handshake_sends_routing_hint_and_reuses_socket_across_model_changes() {
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_base = format!("http://{}", upstream_listener.local_addr().unwrap());
        let seen_hint = Arc::new(parking_lot::Mutex::new(None::<String>));
        let seen_hint_cb = seen_hint.clone();
        let upstream_task = tokio::spawn(async move {
            let (socket, _) = upstream_listener.accept().await.unwrap();
            #[allow(clippy::result_large_err)]
            let mut ws = tokio_tungstenite::accept_hdr_async(
                socket,
                move |req: &tungstenite::handshake::server::Request, resp: tungstenite::handshake::server::Response| {
                    *seen_hint_cb.lock() =
                        req.headers().get("x-codex-routing-hint").and_then(|v| v.to_str().ok()).map(String::from);
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            for id in ["resp_1", "resp_2"] {
                let _ = ws.next().await;
                ws.send(tungstenite::Message::Text(
                    json!({
                        "type": "response.completed",
                        "response": { "id": id, "status": "completed", "output": [], "usage": { "input_tokens": 1, "output_tokens": 1 } }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }
        });

        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry {
                api_key: "loopback-only".into(),
                base_url: Some(upstream_base.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        {
            let acct = &app.pool.all()[0];
            *acct.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
                access_token: "loopback-only".into(),
                base_url: Some(upstream_base),
                ..Default::default()
            });
            acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);
        }

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_app = app.clone();
        let proxy_task = tokio::spawn(async move {
            axum::serve(
                proxy_listener,
                crate::server::router(proxy_app).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("ws://{proxy_addr}/v1/responses")).await.unwrap();
        for (model, tier, expected_id) in [("gpt-6.1-sol", Some("priority"), "resp_1"), ("gpt-6-astra", None, "resp_2")]
        {
            let mut turn = json!({ "type": "response.create", "model": model, "input": "hi" });
            if let Some(tier) = tier {
                turn["service_tier"] = tier.into();
            }
            client.send(tungstenite::Message::Text(turn.to_string().into())).await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(3), client.next()).await.unwrap().unwrap().unwrap();
            let tungstenite::Message::Text(reply_text) = reply else { panic!("expected text frame") };
            let reply_json: Value = serde_json::from_str(&reply_text).unwrap();
            assert_eq!(reply_json["type"], "response.completed");
            assert_eq!(reply_json["response"]["id"], expected_id);
        }

        assert_eq!(seen_hint.lock().as_deref(), Some("model=gpt-6.1-sol;tier=priority"));
        proxy_task.abort();
        upstream_task.await.unwrap();
    }

    #[tokio::test]
    async fn native_ws_empty_incomplete_emits_502_while_generate_false_and_interrupted_pass_through() {
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_base = format!("http://{}", upstream_listener.local_addr().unwrap());
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conns_cb = connections.clone();
        let upstream_task = tokio::spawn(async move {
            // Connection 1:
            //   turn 1 (generate: false) -> empty incomplete OK;
            //   turn 2 (client sends in-flight response.interrupt) -> empty incomplete without reason OK;
            //   turn 3 (ordinary turn) -> response.completed with status=incomplete + 0 tokens => 502 + socket closed.
            let (socket, _) = upstream_listener.accept().await.unwrap();
            conns_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            for (id, wait_interrupt, event_kind) in [
                ("resp_warm", false, "response.incomplete"),
                ("resp_int", true, "response.incomplete"),
                ("resp_bad", false, "response.completed"),
            ] {
                let _ = ws.next().await;
                ws.send(tungstenite::Message::Text(
                    json!({"type":"response.created","response":{"id":id,"status":"in_progress"}}).to_string().into(),
                ))
                .await
                .unwrap();
                if wait_interrupt {
                    let msg = ws.next().await.unwrap().unwrap();
                    let tungstenite::Message::Text(txt) = msg else { panic!("expected interrupt text") };
                    let parsed: Value = serde_json::from_str(&txt).unwrap();
                    assert_eq!(parsed["type"], "response.interrupt");
                }
                let resp = json!({
                    "id": id,
                    "status": "incomplete",
                    "output": [],
                    "usage": { "input_tokens": 2, "output_tokens": 0 }
                });
                ws.send(tungstenite::Message::Text(json!({ "type": event_kind, "response": resp }).to_string().into()))
                    .await
                    .unwrap();
            }
            // Connection 2 proves turn 3 discarded the upstream socket.
            let (socket2, _) = upstream_listener.accept().await.unwrap();
            conns_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut ws2 = tokio_tungstenite::accept_async(socket2).await.unwrap();
            let _ = ws2.next().await;
            ws2.send(tungstenite::Message::Text(
                json!({
                    "type": "response.completed",
                    "response": { "id": "resp_ok", "status": "completed", "output": [], "usage": { "input_tokens": 1, "output_tokens": 1 } }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        });

        let cfg = crate::config::Config {
            // The client waits for the handshake before interrupting turn 2.
            stream_limits: crate::stream_limits::Limits { pre_output_timeout_seconds: 1, ..Default::default() },
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry {
                api_key: "loopback-only".into(),
                base_url: Some(upstream_base.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        {
            let acct = &app.pool.all()[0];
            *acct.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
                access_token: "loopback-only".into(),
                base_url: Some(upstream_base),
                ..Default::default()
            });
            acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);
        }

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_app = app.clone();
        let proxy_task = tokio::spawn(async move {
            axum::serve(
                proxy_listener,
                crate::server::router(proxy_app).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("ws://{proxy_addr}/v1/responses")).await.unwrap();
        async fn recv(client: &mut Upstream) -> Value {
            let frame = tokio::time::timeout(Duration::from_secs(3), client.next()).await.unwrap().unwrap().unwrap();
            let tungstenite::Message::Text(text) = frame else { panic!("expected text") };
            serde_json::from_str::<Value>(&text).unwrap()
        }

        async fn wait_recent(app: &App, expected_len: usize) -> u16 {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let status = {
                        let recent = app.stats.recent.lock();
                        (recent.len() >= expected_len).then(|| recent.back().unwrap().status)
                    };
                    if let Some(status) = status {
                        return status;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("expected request log entry")
        }

        // Turn 1: generate=false warmup passes through as response.incomplete (status 200).
        client
            .send(tungstenite::Message::Text(
                json!({"type":"response.create","model":"gpt-6.1-sol","input":"warm","generate":false})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        assert_eq!(recv(&mut client).await["type"], "response.created");
        assert_eq!(recv(&mut client).await["type"], "response.incomplete");
        assert_eq!(wait_recent(&app, 1).await, 200);

        // Turn 2: in-flight client response.interrupt allows an empty incomplete (even without reason) as 200.
        client
            .send(tungstenite::Message::Text(
                json!({"type":"response.create","model":"gpt-6.1-sol","input":"stop"}).to_string().into(),
            ))
            .await
            .unwrap();
        assert_eq!(recv(&mut client).await["type"], "response.created");
        client.send(tungstenite::Message::Text(json!({"type":"response.interrupt"}).to_string().into())).await.unwrap();
        assert_eq!(recv(&mut client).await["type"], "response.incomplete");
        assert_eq!(wait_recent(&app, 2).await, 200);

        // Turn 3: empty incomplete without output becomes 502 error frame with string code, discards socket.
        client
            .send(tungstenite::Message::Text(
                json!({"type":"response.create","model":"gpt-6.1-sol","input":"hi"}).to_string().into(),
            ))
            .await
            .unwrap();
        assert_eq!(recv(&mut client).await["type"], "response.created");
        let err = recv(&mut client).await;
        assert_eq!(err["type"], "error");
        assert_eq!(err["status"], 502);
        assert_eq!(err["error"]["code"], "server_error");
        assert_eq!(wait_recent(&app, 3).await, 502);

        // Turn 4 opens a fresh upstream connection, proving turn 3 discarded the broken socket.
        client
            .send(tungstenite::Message::Text(
                json!({"type":"response.create","model":"gpt-6.1-sol","input":"retry"}).to_string().into(),
            ))
            .await
            .unwrap();
        assert_eq!(recv(&mut client).await["type"], "response.completed");
        assert_eq!(connections.load(std::sync::atomic::Ordering::Relaxed), 2);

        proxy_task.abort();
        upstream_task.await.unwrap();
    }

    #[tokio::test]
    async fn native_ws_ambiguous_524_and_504_with_overloaded_code_do_not_fallback_to_http() {
        use axum::extract::ws::{Message as AxumWsMessage, WebSocketUpgrade};
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let http_calls = Arc::new(AtomicUsize::new(0));
        let ws_turns = Arc::new(AtomicUsize::new(0));
        let http_cb = http_calls.clone();
        let ws_cb = ws_turns.clone();

        let upstream_router = axum::Router::new().route(
            "/responses",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let ws_cb = ws_cb.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let statuses = [524u16, 504u16];
                        for status in statuses {
                            let Some(Ok(AxumWsMessage::Text(_))) = socket.next().await else { break };
                            ws_cb.fetch_add(1, Ordering::SeqCst);
                            let err = json!({
                                "type": "error",
                                "status": status,
                                "error": {
                                    "code": "server_is_overloaded",
                                    "message": format!("<!DOCTYPE html><html><title>{status}</title></html>")
                                }
                            });
                            let _ = socket.send(AxumWsMessage::Text(err.to_string().into())).await;
                        }
                    })
                }
            })
            .post(move || {
                let http_cb = http_cb.clone();
                async move {
                    http_cb.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({"id":"resp_http","status":"completed","output":[]})).into_response()
                }
            }),
        );
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_base = format!("http://{}", upstream_listener.local_addr().unwrap());
        let upstream_task = tokio::spawn(async move { axum::serve(upstream_listener, upstream_router).await.unwrap() });

        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![
                crate::config::KeyEntry {
                    api_key: "loopback-a".into(),
                    base_url: Some(upstream_base.clone()),
                    priority: 10,
                    ..Default::default()
                },
                crate::config::KeyEntry {
                    api_key: "loopback-b".into(),
                    base_url: Some(upstream_base.clone()),
                    priority: 0,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        for acct in app.pool.all() {
            *acct.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
                access_token: "loopback-tok".into(),
                base_url: Some(upstream_base.clone()),
                ..Default::default()
            });
            acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);
        }

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_app = app.clone();
        let proxy_task = tokio::spawn(async move {
            axum::serve(
                proxy_listener,
                crate::server::router(proxy_app).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("ws://{proxy_addr}/v1/responses")).await.unwrap();
        for (idx, want_status) in [524u16, 504u16].into_iter().enumerate() {
            client
                .send(tungstenite::Message::Text(
                    json!({"type":"response.create","model":"gpt-6.1-sol","input":format!("turn-{idx}")})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(3), client.next()).await.unwrap().unwrap().unwrap();
            let tungstenite::Message::Text(text) = frame else { panic!("expected text error frame") };
            let err: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(err["type"], "error", "{err}");
            assert_eq!(err["status"], want_status, "{err}");
            assert_eq!(err["error"]["code"], "server_error", "{err}");
            let msg = err["error"]["message"].as_str().unwrap_or_default();
            assert!(msg.contains("outcome unknown"), "{msg}");
            assert!(!msg.contains("<!DOCTYPE") && !msg.contains("<html"), "WS leaked HTML: {msg}");

            let expected_len = idx + 1;
            let log = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let found = {
                        let recent = app.stats.recent.lock();
                        (recent.len() >= expected_len).then(|| recent.back().unwrap().clone())
                    };
                    if let Some(log) = found {
                        return log;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("expected request log");
            assert_eq!(log.status, want_status);
            assert_eq!(log.failure_kind, Some(crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME));
        }

        assert_eq!(http_calls.load(Ordering::SeqCst), 0, "ambiguous WS timeout must never fall back to HTTP");
        assert_eq!(ws_turns.load(Ordering::SeqCst), 2, "each turn must execute once");

        proxy_task.abort();
        upstream_task.abort();
    }
}
