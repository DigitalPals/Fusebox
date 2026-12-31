//! Sign in with ChatGPT end to end, over real HTTP and websockets against a mock OpenAI:
//! CLIProxyAPI's `siwc` files, the split between Codex clients (outer ChatGPT sign-in)
//! and everyone else (the grant, on the public API), renewal, binding and the
//! management endpoints.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

use crate::config::{Config, Routing};
use crate::routing_tests::{Server, serve};
use crate::siwc::SCOPE;
use crate::state::App;

const MODEL: &str = "gpt-6.1-sol";
const CODEX: [(&str, &str); 2] =
    [("user-agent", "codex_cli_rs/0.170.2 (Mac OS 26.5.2; arm64) iTerm.app/3.6.11"), ("originator", "codex_cli_rs")];

#[derive(Default)]
struct Mock {
    /// Every HTTP request: path, headers and body (JSON, or null when it isn't).
    http: Mutex<Vec<(String, HeaderMap, Value)>>,
    /// Every websocket handshake's headers, and the messages sent on them.
    handshakes: Mutex<Vec<HeaderMap>>,
    frames: Mutex<Vec<Value>>,
    /// Every token endpoint form.
    forms: Mutex<Vec<HashMap<String, String>>>,
    /// 1: requests on a grant are refused as a capability the subscription lacks.
    mode: AtomicU8,
    /// 1: the token endpoint refuses the refresh token for good.
    token_mode: AtomicU8,
}

impl Mock {
    fn tokens(&self) -> Vec<String> {
        self.http.lock().iter().map(|(_, headers, _)| bearer(headers)).collect()
    }
}

fn bearer(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .trim_start_matches("Bearer ")
        .to_string()
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn completed(token: &str, model: &Value) -> Value {
    json!({"id":"resp_1","object":"response","status":"completed","model":model,
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":token}]}],
        "usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":0},"output_tokens":1}})
}

fn events(token: &str, model: &Value) -> Vec<Value> {
    vec![
        json!({"type":"response.created","response":{"id":"resp_1","model":model}}),
        json!({"type":"response.output_text.delta","delta":token,"output_index":0,"content_index":0}),
        json!({"type":"response.completed","response":completed(token, model)}),
    ]
}

async fn responses(State(mock): State<Arc<Mock>>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let token = bearer(&headers);
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    mock.http.lock().push((uri.path().to_string(), headers.clone(), body.clone()));
    if token == "siwc-stale" {
        let error =
            json!({"error":{"code":"invalid_api_key","message":"expired token","type":"invalid_request_error"}});
        return (StatusCode::UNAUTHORIZED, Json(error)).into_response();
    }
    if token.starts_with("siwc") && mock.mode.load(Ordering::Relaxed) == 1 {
        let error = json!({"error":{"code":"subscription_sharing_unsupported_capability","type":"invalid_request_error",
            "message":"This capability is not included in subscription sharing"}});
        return (StatusCode::BAD_REQUEST, Json(error)).into_response();
    }
    if uri.path().ends_with("/compact") {
        return Json(json!({"id":"cmp_1","object":"response.compaction","output":[{"type":"message","role":"user",
            "content":[{"type":"input_text","text":token}]}]}))
        .into_response();
    }
    let sse: String = events(&token, &body["model"]).iter().map(|e| format!("data: {e}\n\n")).collect();
    ([("content-type", "text/event-stream")], sse).into_response()
}

async fn socket(State(mock): State<Arc<Mock>>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    mock.handshakes.lock().push(headers.clone());
    let token = bearer(&headers);
    upgrade
        .on_upgrade(move |socket| async move {
            let (mut tx, mut rx) = socket.split();
            while let Some(Ok(message)) = rx.next().await {
                let Message::Text(text) = message else { continue };
                let body: Value = serde_json::from_str(&text).unwrap();
                mock.frames.lock().push(body.clone());
                for event in events(&token, &body["model"]) {
                    if tx.send(Message::Text(event.to_string().into())).await.is_err() {
                        return;
                    }
                }
            }
        })
        .into_response()
}

async fn token(State(mock): State<Arc<Mock>>, body: Bytes) -> Response {
    let form: HashMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();
    mock.forms.lock().push(form.clone());
    if mock.token_mode.load(Ordering::Relaxed) == 1 {
        let error = json!({"error":"invalid_grant","error_description":"refresh token revoked"});
        return (StatusCode::BAD_REQUEST, Json(error)).into_response();
    }
    let (access, refresh) = match form.get("grant_type").map(String::as_str) {
        Some("authorization_code") => ("siwc-bound", "siwc-bound-refresh"),
        _ => ("siwc-renewed", "siwc-refresh-2"),
    };
    let life = if mock.token_mode.load(Ordering::Relaxed) == 2 { 120 } else { 3600 };
    Json(json!({"access_token":access,"refresh_token":refresh,"expires_in":life,"scope":SCOPE,"token_type":"Bearer"}))
        .into_response()
}

struct Fixture {
    directory: PathBuf,
    app: Arc<App>,
    proxy: Server,
    provider: Server,
    mock: Arc<Mock>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// A grant as CLIProxyAPI writes it, with fields Fusebox doesn't use.
fn grant(access: &str, expires_at: chrono::DateTime<chrono::Utc>) -> Value {
    let at = |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    json!({"access_token":access,"refresh_token":"siwc-refresh","client_id":"issued-client",
        "expired":at(expires_at - chrono::Duration::minutes(3)),"expires_at":at(expires_at),
        "last_refresh":at(chrono::Utc::now()),"scope":SCOPE,"scopes":SCOPE.split(' ').collect::<Vec<_>>(),
        "device_id":"6f1c1f9e-0f0e-4c47-9d6b-2f1a7d1c9e01","id_token":"cpa-id-token","token_type":"Bearer"})
}

fn far() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::Duration::days(30)
}

impl Fixture {
    /// Account `a` (a Codex sign-in, `use_siwc` per `on`, with `grant` if given) and,
    /// with `plain`, a Codex sign-in `b` without it, ranked below `a`.
    async fn new(on: bool, grant: Option<Value>, plain: bool) -> Self {
        let mock = Arc::new(Mock::default());
        let provider = serve(
            axum::Router::new()
                .route("/v1/responses", post(responses).get(socket))
                .route("/v1/responses/compact", post(responses))
                .route("/oauth/token", post(token))
                .with_state(mock.clone()),
        )
        .await;
        let directory = std::env::temp_dir().join(format!("fusebox-siwc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let base = format!("{}/v1", provider.url);
        let mut a = json!({"type":"codex","access_token":"outer-a","refresh_token":"outer-refresh-a","email":"a@example.com",
            "account_id":"acct-a","expired":"2099-01-01T00:00:00Z","base_url":base,"priority":10,"note":"kept",
            "use_siwc":on});
        if let Some(grant) = grant {
            a["siwc"] = grant;
        }
        std::fs::write(directory.join("a.json"), a.to_string()).unwrap();
        if plain {
            let b = json!({"type":"codex","access_token":"outer-b","refresh_token":"outer-refresh-b","email":"b@example.com",
                "account_id":"acct-b","expired":"2099-01-01T00:00:00Z","base_url":base});
            std::fs::write(directory.join("b.json"), b.to_string()).unwrap();
        }
        let cfg = Config {
            auth_dir: directory.to_string_lossy().into(),
            api_keys: vec!["client-one".into()],
            routing: Routing::FillFirst,
            codex_websockets: true,
            ..Default::default()
        };
        let app = App::new(cfg, directory.join("config.yaml"));
        *app.siwc_token_test_url.lock() = Some(format!("{}/oauth/token", provider.url));
        // Requests on the outer sign-in to the mock would be compressed; the grant's never.
        *app.codex_compression_test_origin.lock() = Some(base);
        let proxy = serve(crate::server::router(app.clone())).await;
        Self { directory, app, proxy, provider, mock }
    }

    fn a(&self) -> Arc<crate::accounts::Account> {
        self.app.pool.get("file:a.json").unwrap()
    }

    fn file(&self, name: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.directory.join(name)).unwrap()).unwrap()
    }

    async fn ask(&self, headers: &[(&str, &str)], body: Value) -> (u16, Value) {
        let mut request = reqwest::Client::new()
            .post(format!("{}/v1/responses", self.proxy.url))
            .bearer_auth("client-one")
            .json(&body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap_or(Value::Null))
    }

    async fn socket(
        &self,
        headers: &[(&'static str, &str)],
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
        let url = format!("{}/v1/responses", self.proxy.url.replacen("http://", "ws://", 1));
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert("authorization", "Bearer client-one".parse().unwrap());
        request.headers_mut().insert("thread-id", uuid::Uuid::new_v4().to_string().parse().unwrap());
        for (name, value) in headers {
            request.headers_mut().insert(*name, value.parse().unwrap());
        }
        tokio_tungstenite::connect_async(request).await.unwrap().0
    }

    async fn api(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut request = reqwest::Client::new().request(method, format!("{}/api{path}", self.proxy.url));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap_or(Value::Null))
    }
}

fn hello() -> Value {
    json!({"model":MODEL,"input":"hello"})
}

fn answer(response: &Value) -> &str {
    response["output"].as_array().and_then(|o| o.iter().find_map(|i| i["content"][0]["text"].as_str())).unwrap_or("")
}

async fn turn(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    mut body: Value,
) -> Value {
    body["type"] = "response.create".into();
    socket.send(tungstenite::Message::Text(body.to_string().into())).await.unwrap();
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
            .await
            .expect("no websocket event")
            .expect("websocket closed")
            .unwrap();
        let tungstenite::Message::Text(text) = frame else { continue };
        let event: Value = serde_json::from_str(&text).unwrap();
        assert_ne!(event["type"], "error", "{event}");
        if event["type"] == "response.completed" {
            return event["response"].clone();
        }
    }
}

#[tokio::test]
async fn cliproxyapi_grants_survive_reloads_and_outer_refreshes_and_show_only_their_state() {
    let f = Fixture::new(true, Some(grant("siwc-access", far())), false).await;
    let a = f.a();
    assert!(crate::siwc::account_enabled(&a));
    let token = crate::siwc::token_of(&a).unwrap();
    assert_eq!((token.access_token.as_str(), token.client_id.as_str()), ("siwc-access", "issued-client"));

    // The dashboard sees the state, never a token; accounts without the switch show nothing.
    let (_, accounts) = f.api(reqwest::Method::GET, "/accounts", None).await;
    let shown = accounts.as_array().unwrap().iter().find(|x| x["id"] == "file:a.json").unwrap();
    assert_eq!((shown["siwc"]["use_siwc"].as_bool(), shown["siwc"]["bound"].as_bool()), (Some(true), Some(true)));
    let text = accounts.to_string();
    assert!(!text.contains("siwc-access") && !text.contains("siwc-refresh"), "{text}");

    // An outer refresh replaces the outer tokens only: memory and file keep the grant.
    let (_, mut outer, _, _) = crate::accounts::read_oauth_file(&f.directory.join("a.json")).unwrap();
    outer.access_token = "outer-a-2".into();
    outer.raw.remove("siwc");
    outer.raw.remove("use_siwc");
    assert!(crate::oauth::publish_refreshed(&a, outer, vec![]));
    assert_eq!(crate::siwc::token_of(&a).unwrap().access_token, "siwc-access");
    assert!(crate::siwc::account_enabled(&a));
    let disk = f.file("a.json");
    assert_eq!(disk["access_token"], "outer-a-2");
    assert_eq!(disk["siwc"]["access_token"], "siwc-access");
    assert_eq!(disk["siwc"]["id_token"], "cpa-id-token", "fields Fusebox doesn't use stay");
    assert_eq!((disk["use_siwc"].as_bool(), disk["note"].as_str()), (Some(true), Some("kept")));

    // A grant renewal changes the grant only.
    crate::siwc::ensure_fresh(&f.app, &a, crate::siwc::refresh_lead(), true).await.unwrap();
    let disk = f.file("a.json");
    assert_eq!(
        (disk["access_token"].as_str(), disk["refresh_token"].as_str()),
        (Some("outer-a-2"), Some("outer-refresh-a"))
    );
    assert_eq!(
        (disk["siwc"]["access_token"].as_str(), disk["siwc"]["refresh_token"].as_str()),
        (Some("siwc-renewed"), Some("siwc-refresh-2"))
    );
    assert_eq!(disk["siwc"]["client_id"], "issued-client");
    let form = f.mock.forms.lock()[0].clone();
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!((form["client_id"].as_str(), form["refresh_token"].as_str()), ("issued-client", "siwc-refresh"));
    assert_eq!(form["resource"], "https://api.openai.com/v1");

    // A reload keeps both, as on disk.
    f.app.reload_accounts();
    let a = f.a();
    assert_eq!(crate::siwc::token_of(&a).unwrap().access_token, "siwc-renewed");
    assert!(matches!(&*a.cred.read(), crate::accounts::Credential::OAuth(o) if o.access_token == "outer-a-2"));
}

#[tokio::test]
async fn non_codex_callers_never_get_the_outer_token_without_a_usable_grant() {
    // The switch is on, but nothing is bound.
    let f = Fixture::new(true, None, false).await;
    let (status, body) = f.ask(&[], hello()).await;
    assert_eq!(status, 401, "{body}");
    assert!(body.to_string().contains("no grant is bound"), "{body}");
    assert!(!body.to_string().contains("a@example.com"), "a client error never names the account: {body}");
    let sent = f.mock.tokens();
    assert!(sent.is_empty(), "nothing was sent: {sent:?}");
    // Codex itself keeps the outer ChatGPT sign-in.
    let (status, body) = f.ask(&CODEX, hello()).await;
    assert_eq!((status, answer(&body)), (200, "outer-a"), "{body}");
    assert_eq!(header(&f.mock.http.lock()[0].1, "chatgpt-account-id"), Some("acct-a"));

    // An expired grant OpenAI won't renew: held, and asked about once only.
    let f =
        Fixture::new(true, Some(grant("siwc-access", chrono::Utc::now() - chrono::Duration::hours(1))), false).await;
    f.mock.token_mode.store(1, Ordering::Relaxed);
    for _ in 0..2 {
        let (status, body) = f.ask(&[], hello()).await;
        assert_eq!(status, 401, "{body}");
        assert!(body.to_string().contains("bind it again"), "{body}");
    }
    assert_eq!(f.mock.forms.lock().len(), 1, "a refused refresh token isn't tried again");
    let sent = f.mock.tokens();
    assert!(sent.is_empty(), "nothing was sent: {sent:?}");
    let a = f.a();
    {
        let st = a.state.lock();
        assert!(st.refresh_hold.is_none(), "the outer sign-in is not held");
        assert!(st.siwc.hold.is_some());
    }
    assert!(a.cooling_until(MODEL).is_none(), "Codex clients may still use it");
    let (status, body) = f.ask(&CODEX, hello()).await;
    assert_eq!((status, answer(&body)), (200, "outer-a"), "{body}");

    // With another account, a non-Codex request moves there instead.
    let f = Fixture::new(true, None, true).await;
    let (status, body) = f.ask(&[], hello()).await;
    assert_eq!((status, answer(&body)), (200, "outer-b"), "{body}");
    assert_eq!(f.mock.tokens(), vec!["outer-b"]);
}

#[tokio::test]
async fn non_codex_http_requests_go_on_the_grant_to_the_public_api() {
    let f = Fixture::new(true, Some(grant("siwc-access", far())), false).await;
    let body = json!({"model":MODEL,"instructions":"  ","temperature":0.2,"prompt_cache_retention":"24h",
        "prompt_cache_options":{"mode":"x"},"max_completion_tokens":50,"store":true,"reasoning":{"effort":"low"},
        "input":[{"type":"configuration_update","reasoning":{"effort":"medium"}},
            {"type":"message","role":"user","id":"msg_1","content":[{"type":"input_text","text":"hi"}]},
            {"type":"configuration_update","reasoning":{"effort":"high"}}]});
    let (status, answered) = f.ask(&[], body).await;
    assert_eq!((status, answer(&answered)), (200, "siwc-access"), "{answered}");
    let (path, headers, sent) = f.mock.http.lock()[0].clone();
    assert_eq!(path, "/v1/responses");
    assert_eq!(bearer(&headers), "siwc-access");
    let agent = header(&headers, "user-agent").unwrap();
    assert!(agent.starts_with("Fusebox (") && agent.contains(std::env::consts::OS), "{agent}");
    let session = header(&headers, "session_id").unwrap();
    assert_eq!(header(&headers, "x-client-request-id"), Some(session));
    for name in ["chatgpt-account-id", "originator", "x-codex-routing-hint", "content-encoding", "version"] {
        assert!(headers.get(name).is_none(), "{name} was sent: {headers:?}");
    }
    assert_eq!((sent["store"].as_bool(), sent["stream"].as_bool()), (Some(false), Some(true)), "{sent}");
    for field in
        ["temperature", "prompt_cache_retention", "prompt_cache_options", "max_completion_tokens", "instructions"]
    {
        assert!(sent.get(field).is_none(), "{field} was sent: {sent}");
    }
    assert_eq!(sent["reasoning"]["effort"], "high", "the last configuration update wins: {sent}");
    let input = sent["input"].as_array().unwrap();
    assert_eq!(input.len(), 1, "{sent}");
    assert!(input[0].get("id").is_none(), "{sent}");

    // The identifier names the caller; a Codex client still goes on the outer sign-in,
    // compressed as Codex is.
    let mut cfg = (*f.app.cfg()).clone();
    cfg.signin_with_chatgpt_identifier = "My Agent".into();
    f.app.set_config(cfg);
    f.ask(&[], hello()).await;
    let (status, body) = f.ask(&CODEX, hello()).await;
    assert_eq!(status, 200, "{body}");
    {
        let http = f.mock.http.lock();
        assert!(header(&http[1].1, "user-agent").unwrap().starts_with("My Agent ("));
        assert_eq!(bearer(&http[2].1), "outer-a");
        assert_eq!(header(&http[2].1, "chatgpt-account-id"), Some("acct-a"));
        assert_eq!(header(&http[2].1, "content-encoding"), Some("zstd"));
    }

    // Compaction has no route on the grant: a Codex client keeps the outer sign-in, and
    // anyone else never gets it. With no other account, that is a 400, never the outer token.
    let compact = |headers: &'static [(&'static str, &'static str)]| {
        let mut request = reqwest::Client::new()
            .post(format!("{}/v1/responses/compact", f.proxy.url))
            .bearer_auth("client-one")
            .json(&json!({"model":MODEL,"input":"history"}));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send()
    };
    let calls = f.mock.http.lock().len();
    let refused = compact(&[]).await.unwrap();
    assert_eq!(refused.status(), 400);
    let refused: Value = refused.json().await.unwrap();
    assert!(refused.to_string().contains("Sign in with ChatGPT"), "{refused}");
    assert_eq!(f.mock.http.lock().len(), calls, "nothing went upstream on the outer sign-in");
    let response = compact(&CODEX).await.unwrap();
    assert_eq!(response.status(), 200);
    let http = f.mock.http.lock();
    let (path, headers, _) = http.last().unwrap();
    assert_eq!((path.as_str(), bearer(headers).as_str()), ("/v1/responses/compact", "outer-a"));
}

#[tokio::test]
async fn non_codex_websocket_turns_go_on_the_grant_to_the_public_api_socket() {
    let f = Fixture::new(true, Some(grant("siwc-access", far())), false).await;
    let mut socket = f.socket(&[]).await;
    let body = json!({"model":MODEL,"stream":true,"background":false,"temperature":0.3,
        "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}]});
    let response = turn(&mut socket, body).await;
    assert_eq!(answer(&response), "siwc-access", "{response}");
    let handshake = f.mock.handshakes.lock()[0].clone();
    assert_eq!(bearer(&handshake), "siwc-access");
    assert_eq!(header(&handshake, "openai-beta"), Some("responses_websockets=2026-02-06"));
    assert!(header(&handshake, "user-agent").unwrap().starts_with("Fusebox ("));
    let session = header(&handshake, "session_id").unwrap();
    assert_eq!(header(&handshake, "x-client-request-id"), Some(session));
    for name in ["chatgpt-account-id", "originator", "x-codex-routing-hint", "session-id"] {
        assert!(handshake.get(name).is_none(), "{name} was sent: {handshake:?}");
    }
    let sent = f.mock.frames.lock()[0].clone();
    assert_eq!((sent["type"].as_str(), sent["store"].as_bool()), (Some("response.create"), Some(false)), "{sent}");
    for field in ["stream", "background", "temperature"] {
        assert!(sent.get(field).is_none(), "{field} was sent: {sent}");
    }
    assert!(f.mock.http.lock().is_empty());

    // Codex's own socket stays on the outer sign-in.
    let mut socket = f.socket(&CODEX).await;
    let response = turn(&mut socket, json!({"model":MODEL,"input":[]})).await;
    assert_eq!(answer(&response), "outer-a", "{response}");
    let handshake = f.mock.handshakes.lock()[1].clone();
    assert_eq!((bearer(&handshake).as_str(), header(&handshake, "chatgpt-account-id")), ("outer-a", Some("acct-a")));
}

#[tokio::test]
async fn a_capability_the_shared_subscription_lacks_fails_the_request_not_the_account() {
    let f = Fixture::new(true, Some(grant("siwc-access", far())), false).await;
    f.mock.mode.store(1, Ordering::Relaxed);
    let (status, body) = f.ask(&[], hello()).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"]["code"], "subscription_sharing_unsupported_capability", "{body}");
    let a = f.a();
    assert!(a.cooling_until(MODEL).is_none());
    {
        let st = a.state.lock();
        assert!(st.last_error(chrono::Utc::now()).is_none(), "{:?}", st.last_error(chrono::Utc::now()));
        assert!(st.siwc.paused_until.is_none() && st.siwc.access_refused.is_none());
    }
    assert!(!a.held_out());
    // The request's own failure isn't counted against the account.
    let logs = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let logs: Vec<_> = f.app.stats.recent.lock().iter().cloned().collect();
            if !logs.is_empty() {
                return logs;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the request was not recorded");
    assert!(
        logs.iter().all(|log| log.account_id.is_empty()),
        "{:?}",
        logs.iter().map(|l| &l.account_id).collect::<Vec<_>>()
    );

    // A route off the grant serves it instead.
    let f = Fixture::new(true, Some(grant("siwc-access", far())), true).await;
    f.mock.mode.store(1, Ordering::Relaxed);
    let (status, body) = f.ask(&[], hello()).await;
    assert_eq!((status, answer(&body)), (200, "outer-b"), "{body}");
    assert_eq!(f.mock.tokens(), vec!["siwc-access", "outer-b"]);
    assert!(f.a().cooling_until(MODEL).is_none());
}

#[tokio::test]
async fn a_refused_grant_token_renews_the_grant_not_the_outer_sign_in() {
    let f = Fixture::new(true, Some(grant("siwc-stale", far())), false).await;
    let (status, body) = f.ask(&[], hello()).await;
    assert_eq!((status, answer(&body)), (200, "siwc-renewed"), "{body}");
    assert_eq!(f.mock.tokens(), vec!["siwc-stale", "siwc-renewed"]);
    assert_eq!(f.mock.forms.lock().len(), 1);
    let disk = f.file("a.json");
    assert_eq!(
        (disk["access_token"].as_str(), disk["siwc"]["access_token"].as_str()),
        (Some("outer-a"), Some("siwc-renewed"))
    );
    let a = f.a();
    assert!(a.cooling_until(MODEL).is_none());
    assert!(a.state.lock().refresh_hold.is_none());
}

#[tokio::test]
async fn short_lived_grant_renews_once_but_a_refusal_can_force_it() {
    let f = Fixture::new(true, Some(grant("old", chrono::Utc::now())), false).await;
    f.mock.token_mode.store(2, Ordering::Relaxed);
    let account = f.a();
    for _ in 0..3 {
        crate::siwc::ready(&f.app, &account).await.unwrap();
    }
    assert_eq!(f.mock.forms.lock().len(), 1);
    crate::siwc::ensure_fresh(&f.app, &account, crate::siwc::refresh_lead(), true).await.unwrap();
    assert_eq!(f.mock.forms.lock().len(), 2);
}

#[tokio::test]
async fn renewal_waits_for_earliest_refresh_at_and_keeps_its_own_hold() {
    let soon = chrono::Utc::now() + chrono::Duration::minutes(2);
    let mut early = grant("siwc-access", soon);
    early["earliest_refresh_at"] = (chrono::Utc::now() + chrono::Duration::minutes(1)).timestamp().into();
    let f = Fixture::new(true, Some(early), false).await;
    let a = f.a();
    let lead = crate::siwc::refresh_lead();
    // Due within the lead, but OpenAI asked to wait: the grant still serves, so it's used.
    crate::siwc::ensure_fresh(&f.app, &a, lead, false).await.unwrap();
    let forced = crate::siwc::ensure_fresh(&f.app, &a, lead, true).await.unwrap_err().to_string();
    assert!(forced.contains("not to be renewed before"), "{forced}");
    assert!(f.mock.forms.lock().is_empty(), "nothing was asked before earliest_refresh_at");

    // Past it, the grant renews within the lead.
    let f = Fixture::new(true, Some(grant("siwc-access", soon)), false).await;
    let a = f.a();
    crate::siwc::ensure_fresh(&f.app, &a, lead, false).await.unwrap();
    assert_eq!(f.mock.forms.lock().len(), 1);
    assert_eq!(crate::siwc::token_of(&a).unwrap().access_token, "siwc-renewed");
    // Not due again: nothing more is asked.
    crate::siwc::ensure_fresh(&f.app, &a, lead, false).await.unwrap();
    assert_eq!(f.mock.forms.lock().len(), 1);

    // A refusal for good holds the grant only; the outer sign-in still refreshes.
    f.mock.token_mode.store(1, Ordering::Relaxed);
    assert!(crate::siwc::ensure_fresh(&f.app, &a, lead, true).await.is_err());
    assert!(crate::siwc::ensure_fresh(&f.app, &a, lead, true).await.is_err());
    assert_eq!(f.mock.forms.lock().len(), 2, "a held refresh token isn't sent again");
    let st = a.state.lock();
    assert!(st.siwc.hold.is_some() && st.refresh_hold.is_none());
    assert!(st.siwc.error.as_deref().is_some_and(|e| e.contains("bind it again")), "{:?}", st.siwc.error);
}

#[tokio::test]
async fn binding_patches_only_the_grant_under_the_file_lock() {
    let f = Fixture::new(false, None, false).await;
    let path = f.directory.join("a.json");
    let a = f.a();
    // CLIProxyAPI holds the file while it rotates the outer token.
    let lock = crate::oauth::lock_credential_file(&path, std::time::Duration::from_secs(1)).await.unwrap();
    let mut grant = serde_json::Map::new();
    grant.insert("access_token".into(), "siwc-bound".into());
    grant.insert("client_id".into(), "issued-client".into());
    let (app, acct) = (f.app.clone(), a.clone());
    let origin = crate::siwc::Origin::of(&a);
    let binding = tokio::spawn(async move { crate::siwc::bind(&app, &acct, grant, &origin).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!binding.is_finished(), "binding waits for the file lock");
    let mut rotated = f.file("a.json");
    rotated["access_token"] = "outer-rotated".into();
    std::fs::write(&path, rotated.to_string()).unwrap();
    drop(lock);
    binding.await.unwrap().unwrap();
    let disk = f.file("a.json");
    assert_eq!(disk["access_token"], "outer-rotated", "the file was read again under the lock");
    assert_eq!((disk["siwc"]["access_token"].as_str(), disk["use_siwc"].as_bool()), (Some("siwc-bound"), Some(true)));
    assert_eq!((disk["note"].as_str(), disk["priority"].as_i64()), (Some("kept"), Some(10)));
    assert!(crate::siwc::account_enabled(&a));
}

#[tokio::test]
async fn the_management_api_binds_switches_and_unbinds() {
    let f = Fixture::new(false, None, false).await;
    // A first bind asks for the dynamic client and names Fusebox.
    let (status, started) = f.api(reqwest::Method::POST, "/accounts/file:a.json/siwc/login", Some(json!({}))).await;
    assert_eq!(status, 200, "{started}");
    let auth = url::Url::parse(started["auth_url"].as_str().unwrap()).unwrap();
    let query: HashMap<String, String> = auth.query_pairs().into_owned().collect();
    assert_eq!(auth.as_str().split('?').next(), Some(crate::siwc::AUTHORIZE_URL));
    assert_eq!((query["client_id"].as_str(), query["agent_name_hint"].as_str()), ("dynamic_agent_client", "Fusebox"));
    assert_eq!(query["state"], started["state"].as_str().unwrap());
    assert_eq!((query["scope"].as_str(), query["code_challenge_method"].as_str()), (SCOPE, "S256"));
    assert!(query["ext_agent_host_id"].starts_with("urn:uuid:"));
    // The redirect names the client OpenAI issued; without it or with the dynamic
    // placeholder a first bind fails before calling the token endpoint.
    let state = started["state"].as_str().unwrap();
    let redirect = format!("http://127.0.0.1:1455/auth/callback?code=the-code&state={state}");
    let (status, refused) =
        f.api(reqwest::Method::POST, &format!("/login/{state}/code"), Some(json!({"input": redirect}))).await;
    assert_eq!(status, 400, "{refused}");
    assert!(refused.to_string().contains("client_id"), "{refused}");
    assert!(f.mock.forms.lock().is_empty(), "missing client_id must not call token endpoint");

    let (_, started) = f.api(reqwest::Method::POST, "/accounts/file:a.json/siwc/login", Some(json!({}))).await;
    let state = started["state"].as_str().unwrap();
    let redirect = format!(
        "http://127.0.0.1:1455/auth/callback?code=the-code&state={state}&client_id={}",
        crate::siwc::DYNAMIC_CLIENT_ID
    );
    let (status, refused) =
        f.api(reqwest::Method::POST, &format!("/login/{state}/code"), Some(json!({"input": redirect}))).await;
    assert_eq!(status, 400, "{refused}");
    assert!(refused.to_string().contains(crate::siwc::DYNAMIC_CLIENT_ID), "{refused}");
    assert!(f.mock.forms.lock().is_empty(), "dynamic_agent_client must not call token endpoint");

    let (_, started) = f.api(reqwest::Method::POST, "/accounts/file:a.json/siwc/login", Some(json!({}))).await;
    let state = started["state"].as_str().unwrap();
    let redirect = format!("http://127.0.0.1:1455/auth/callback?code=the-code&state={state}&client_id=issued-client");
    let (status, done) =
        f.api(reqwest::Method::POST, &format!("/login/{state}/code"), Some(json!({"input": redirect}))).await;
    assert_eq!(status, 200, "{done}");
    let form = f.mock.forms.lock().last().cloned().unwrap();
    assert_eq!((form["grant_type"].as_str(), form["client_id"].as_str()), ("authorization_code", "issued-client"));
    assert_eq!((form["code"].as_str(), form["resource"].as_str()), ("the-code", "https://api.openai.com/v1"));
    assert_eq!(form["redirect_uri"], crate::siwc::REDIRECT);
    assert!(!form["code_verifier"].is_empty());
    let disk = f.file("a.json");
    assert_eq!((disk["siwc"]["access_token"].as_str(), disk["use_siwc"].as_bool()), (Some("siwc-bound"), Some(true)));
    assert_eq!(disk["access_token"], "outer-a");

    // Binding again reuses the issued client, without the name hint.
    let (_, again) = f.api(reqwest::Method::POST, "/accounts/file:a.json/siwc/login", Some(json!({}))).await;
    let auth = url::Url::parse(again["auth_url"].as_str().unwrap()).unwrap();
    let query: HashMap<String, String> = auth.query_pairs().into_owned().collect();
    assert_eq!(query["client_id"], "issued-client");
    assert!(!query.contains_key("agent_name_hint"));

    // A mismatched client_id on reauthorization is rejected without exchanging tokens.
    let forms_before = f.mock.forms.lock().len();
    let state = again["state"].as_str().unwrap();
    let mismatch = format!("http://127.0.0.1:1455/auth/callback?code=the-code&state={state}&client_id=other-client");
    let (status, refused) =
        f.api(reqwest::Method::POST, &format!("/login/{state}/code"), Some(json!({"input": mismatch}))).await;
    assert_eq!(status, 400, "{refused}");
    assert!(refused.to_string().contains("different client_id"), "{refused}");
    assert_eq!(f.mock.forms.lock().len(), forms_before, "mismatched client_id must not call token endpoint");

    // Reauthorization succeeds when the callback omits client_id (falling back to the saved one).
    let (_, again) = f.api(reqwest::Method::POST, "/accounts/file:a.json/siwc/login", Some(json!({}))).await;
    let state = again["state"].as_str().unwrap();
    let omitted = format!("http://127.0.0.1:1455/auth/callback?code=the-code&state={state}");
    let (status, done) =
        f.api(reqwest::Method::POST, &format!("/login/{state}/code"), Some(json!({"input": omitted}))).await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(f.mock.forms.lock().last().unwrap()["client_id"], "issued-client");

    // Reauthorization also succeeds when the callback repeats the matching saved client_id.
    let (_, again) = f.api(reqwest::Method::POST, "/accounts/file:a.json/siwc/login", Some(json!({}))).await;
    let state = again["state"].as_str().unwrap();
    let matched = format!("http://127.0.0.1:1455/auth/callback?code=the-code&state={state}&client_id=issued-client");
    let (status, done) =
        f.api(reqwest::Method::POST, &format!("/login/{state}/code"), Some(json!({"input": matched}))).await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(f.mock.forms.lock().last().unwrap()["client_id"], "issued-client");

    // The switch keeps the grant; unbinding removes it.
    let (status, _) =
        f.api(reqwest::Method::POST, "/accounts/file:a.json/siwc", Some(json!({"use_siwc": false}))).await;
    assert_eq!(status, 200);
    let disk = f.file("a.json");
    assert_eq!((disk["use_siwc"].as_bool(), disk["siwc"]["access_token"].as_str()), (Some(false), Some("siwc-bound")));
    let (status, body) = f.ask(&[], hello()).await;
    assert_eq!((status, answer(&body)), (200, "outer-a"), "switched off, it is a plain Codex sign-in again");
    let (status, _) = f.api(reqwest::Method::DELETE, "/accounts/file:a.json/siwc", None).await;
    assert_eq!(status, 200);
    let disk = f.file("a.json");
    assert_eq!((disk["use_siwc"].as_bool(), disk.get("siwc")), (Some(false), None));
    assert_eq!(disk["access_token"], "outer-a");
    let (status, _) = f.api(reqwest::Method::POST, "/accounts/file:a.json/siwc", Some(json!({"use_siwc": true}))).await;
    assert_eq!(status, 409, "nothing to switch on without a grant");
}

#[tokio::test]
async fn inspect_shows_the_grant_route_without_sending_or_renewing() {
    let soon = chrono::Utc::now() + chrono::Duration::minutes(1);
    let f = Fixture::new(true, Some(grant("siwc-access", soon)), false).await;
    let (status, shown) = f.api(reqwest::Method::POST, "/inspect", Some(json!({"body": hello()}))).await;
    assert_eq!(status, 200, "{shown}");
    assert_eq!(shown["request"]["url"], format!("{}/v1/responses", f.provider.url), "{shown}");
    let headers: HashMap<String, String> = shown["request"]["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| (h[0].as_str().unwrap().to_string(), h[1].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(headers["authorization"], "<redacted>");
    assert!(headers["user-agent"].starts_with("Fusebox ("), "{shown}");
    assert!(!headers.contains_key("chatgpt-account-id") && !headers.contains_key("originator"), "{shown}");
    assert!(!shown.to_string().contains("siwc-access"), "{shown}");
    let (_, codex) =
        f.api(reqwest::Method::POST, "/inspect", Some(json!({"body": hello(), "headers": HashMap::from(CODEX)}))).await;
    assert!(codex["request"]["headers"].as_array().unwrap().iter().any(|h| h[0] == "chatgpt-account-id"), "{codex}");
    assert!(f.mock.http.lock().is_empty() && f.mock.forms.lock().is_empty(), "nothing was sent or renewed");
}

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The event that ends a turn: `response.completed`, `response.failed` or `error`.
async fn outcome(socket: &mut Socket, mut body: Value) -> Value {
    body["type"] = "response.create".into();
    socket.send(tungstenite::Message::Text(body.to_string().into())).await.unwrap();
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
            .await
            .expect("no websocket event")
            .expect("websocket closed")
            .unwrap();
        let tungstenite::Message::Text(text) = frame else { continue };
        let event: Value = serde_json::from_str(&text).unwrap();
        if matches!(event["type"].as_str(), Some("response.completed" | "response.failed" | "error")) {
            return event;
        }
    }
}

const RESIDENCY: (&str, &str) = ("x-openai-internal-codex-residency", "us");

fn ws_hello() -> Value {
    json!({"model":MODEL,"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}]})
}

/// The public API a grant goes to takes no Codex residency: a non-Codex caller that asks
/// for one gets another account's outer sign-in, or a 400, never the grant without the
/// residency or the outer token of an account with Sign in with ChatGPT on.
#[tokio::test]
async fn a_codex_residency_never_goes_on_a_grant_or_its_accounts_outer_token() {
    // Another Codex sign-in keeps the residency.
    let f = Fixture::new(true, Some(grant("siwc-access", far())), true).await;
    let (status, body) = f.ask(&[RESIDENCY], hello()).await;
    assert_eq!((status, answer(&body)), (200, "outer-b"), "{body}");
    {
        let http = f.mock.http.lock();
        assert_eq!(http.len(), 1);
        assert_eq!(header(&http[0].1, RESIDENCY.0), Some("us"));
    }
    let mut socket = f.socket(&[RESIDENCY]).await;
    let event = outcome(&mut socket, ws_hello()).await;
    assert_eq!(answer(&event["response"]), "outer-b", "{event}");
    assert!(f.mock.tokens().iter().all(|t| t == "outer-b"), "{:?}", f.mock.tokens());
    for handshake in f.mock.handshakes.lock().iter() {
        assert_eq!(bearer(handshake), "outer-b");
    }

    // None left: a 400, and nothing upstream.
    let f = Fixture::new(true, Some(grant("siwc-access", far())), false).await;
    let (status, body) = f.ask(&[RESIDENCY], hello()).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.to_string().contains("residency"), "{body}");
    let mut socket = f.socket(&[RESIDENCY]).await;
    let event = outcome(&mut socket, ws_hello()).await;
    assert_eq!((event["type"].as_str(), event["status"].as_u64()), (Some("error"), Some(400)), "{event}");
    assert!(f.mock.http.lock().is_empty() && f.mock.handshakes.lock().is_empty(), "nothing went upstream");

    // A Codex client keeps the outer sign-in, and with it the residency.
    let headers = [CODEX[0], CODEX[1], RESIDENCY];
    let (status, body) = f.ask(&headers, hello()).await;
    assert_eq!((status, answer(&body)), (200, "outer-a"), "{body}");
}

/// The outer sign-in's refresh hold and the grant are independent: a non-Codex caller
/// still goes on a healthy grant when the outer sign-in is out, and a Codex client still
/// gets the outer sign-in when the grant is out.
#[tokio::test]
async fn the_outer_hold_and_the_grant_never_keep_each_other_out() {
    let f = Fixture::new(true, Some(grant("siwc-access", far())), true).await;
    let a = f.a();
    a.state.lock().refresh_hold = Some(crate::accounts::RefreshHold::new("outer-refresh-a", "invalid_grant".into()));
    assert!(a.refuse_access() && a.held_out(), "the outer sign-in is out until a sign-in");
    assert!(!a.held_out_for(false) && a.held_out_for(true));
    let (status, body) = f.ask(&[], hello()).await;
    assert_eq!((status, answer(&body)), (200, "siwc-access"), "{body}");
    // `/api/inspect` follows the same caller-aware hold rules as live routing.
    let (inspect_status, inspect_grant) =
        f.api(reqwest::Method::POST, "/inspect", Some(json!({"body": hello()}))).await;
    assert_eq!(inspect_status, 200, "{inspect_grant}");
    assert_eq!(inspect_grant["account"]["id"], a.id, "{inspect_grant}");
    assert_eq!(inspect_grant["request"]["url"], format!("{}/v1/responses", f.provider.url), "{inspect_grant}");
    let (inspect_codex_status, inspect_codex) =
        f.api(reqwest::Method::POST, "/inspect", Some(json!({"body": hello(), "headers": HashMap::from(CODEX)}))).await;
    assert_eq!(inspect_codex_status, 200, "{inspect_codex}");
    assert_ne!(inspect_codex["account"]["id"], a.id, "{inspect_codex}");
    let a_step = inspect_codex["route"].as_array().unwrap().iter().find(|s| s["account"] == a.id).unwrap();
    assert_eq!(a_step["state"], "signin", "{inspect_codex}");
    let mut socket = f.socket(&[]).await;
    assert_eq!(answer(&turn(&mut socket, ws_hello()).await), "siwc-access");
    // A Codex client can't use the held outer sign-in: it goes to the other account.
    let (status, body) = f.ask(&CODEX, hello()).await;
    assert_eq!((status, answer(&body)), (200, "outer-b"), "{body}");
    assert!(!f.mock.tokens().contains(&"outer-a".to_string()));

    // The other way round: a refused grant leaves the outer sign-in to Codex clients, and
    // sends a non-Codex caller to the other account, never onto `a`'s outer token.
    let f = Fixture::new(true, Some(grant("siwc-access", far())), true).await;
    let a = f.a();
    crate::siwc::pause(&a, r#"{"error":{"code":"subscription_sharing_disabled","message":"no"}}"#);
    assert!(a.held_out_for(false) || crate::siwc::unready(&a).is_some());
    assert!(!a.held_out_for(true));
    let (status, body) = f.ask(&CODEX, hello()).await;
    assert_eq!((status, answer(&body)), (200, "outer-a"), "{body}");
    let (status, body) = f.ask(&[], hello()).await;
    assert_eq!((status, answer(&body)), (200, "outer-b"), "{body}");
    let mut socket = f.socket(&[]).await;
    assert_eq!(answer(&turn(&mut socket, ws_hello()).await), "outer-b");
    let tokens = f.mock.tokens();
    assert_eq!(tokens.iter().filter(|t| *t == "outer-a").count(), 1, "only the Codex client used it: {tokens:?}");
    assert!(!tokens.iter().any(|t| t.starts_with("siwc")), "{tokens:?}");
}

/// A socket opened on one grant is never reused once the grant changed: a new grant
/// opens a new socket on it, and a grant that stopped serving takes no more turns there.
#[tokio::test]
async fn a_grant_change_or_refusal_ends_the_reuse_of_its_upstream_socket() {
    let f = Fixture::new(true, Some(grant("siwc-access", far())), false).await;
    let a = f.a();
    let mut socket = f.socket(&[]).await;
    assert_eq!(answer(&turn(&mut socket, ws_hello()).await), "siwc-access");
    assert_eq!(answer(&turn(&mut socket, ws_hello()).await), "siwc-access");
    assert_eq!(f.mock.handshakes.lock().len(), 1, "an unchanged grant reuses its socket");

    let mut bound = serde_json::Map::new();
    bound.insert("access_token".into(), "siwc-bound".into());
    bound.insert("refresh_token".into(), "siwc-bound-refresh".into());
    bound.insert("client_id".into(), "issued-client".into());
    crate::siwc::bind(&f.app, &a, bound, &crate::siwc::Origin::of(&a)).await.unwrap();
    assert_eq!(answer(&turn(&mut socket, ws_hello()).await), "siwc-bound");
    {
        let handshakes = f.mock.handshakes.lock();
        assert_eq!(handshakes.len(), 2, "a new grant opens a new socket");
        assert_eq!(bearer(&handshakes[1]), "siwc-bound");
    }

    // Refused since the socket opened: the next turn never reaches the old socket.
    crate::siwc::pause(&a, r#"{"error":{"code":"subscription_sharing_disabled","message":"no"}}"#);
    let frames = f.mock.frames.lock().len();
    let event = outcome(&mut socket, ws_hello()).await;
    assert_eq!(event["type"], "error", "{event}");
    assert_eq!(f.mock.frames.lock().len(), frames, "no turn went on the refused grant");
    assert_eq!(f.mock.handshakes.lock().len(), 2);
}

/// A warmup (`generate: false`) that can't use a native socket is refused, never run
/// over HTTP, where it could only be inference.
#[tokio::test]
async fn a_warmup_that_cannot_use_the_socket_never_becomes_an_http_turn() {
    // The switch is on but nothing is bound: the grant can't serve the socket.
    let f = Fixture::new(true, None, false).await;
    let mut socket = f.socket(&[]).await;
    let mut warmup = ws_hello();
    warmup["generate"] = false.into();
    let event = outcome(&mut socket, warmup).await;
    assert_eq!(event["type"], "error", "{event}");
    assert_eq!(event["error"]["code"], "websocket_warmup_unavailable", "{event}");
    assert!(f.mock.http.lock().is_empty(), "no HTTP inference call");
    assert!(f.mock.handshakes.lock().is_empty());
}

/// A bind or a pending save started for one sign-in never writes into the file once
/// another sign-in took it, in memory or on disk.
#[tokio::test]
async fn a_grant_for_a_replaced_sign_in_is_written_nowhere() {
    let f = Fixture::new(false, None, false).await;
    let a = f.a();
    let origin = crate::siwc::Origin::of(&a);
    let mut other = f.file("a.json");
    other["account_id"] = "acct-other".into();
    other["email"] = "other@example.com".into();
    other["access_token"] = "outer-other".into();
    other["refresh_token"] = "outer-refresh-other".into();
    std::fs::write(f.directory.join("a.json"), other.to_string()).unwrap();
    f.app.reload_accounts();
    assert!(!origin.holds(&a) && !origin.holds(&f.a()));

    let mut grant = serde_json::Map::new();
    grant.insert("access_token".into(), "siwc-bound".into());
    grant.insert("client_id".into(), "issued-client".into());
    for acct in [a.clone(), f.a()] {
        let refused = crate::siwc::bind(&f.app, &acct, grant.clone(), &origin).await;
        assert!(refused.is_err(), "a bind for the replaced sign-in was written");
        assert!(crate::siwc::token_of(&acct).is_none());
    }
    // A renewed grant left pending for the old sign-in is dropped, not written.
    let fresh = f.a();
    fresh.state.lock().siwc.pending_save = Some(crate::siwc::PendingSave::new(grant.clone(), origin.clone()));
    assert!(crate::siwc::retry_pending_save(&fresh).await.is_err());
    assert!(fresh.state.lock().siwc.pending_save.is_none());
    let disk = f.file("a.json");
    assert_eq!(disk["account_id"], "acct-other");
    assert!(disk.get("siwc").is_none() && disk["use_siwc"] != true, "{disk}");

    // One for the account it is is written, and stops being pending.
    let current = crate::siwc::Origin::of(&fresh);
    fresh.state.lock().siwc.pending_save = Some(crate::siwc::PendingSave::new(grant, current));
    crate::siwc::retry_pending_save(&fresh).await.unwrap();
    assert!(fresh.state.lock().siwc.pending_save.is_none());
    assert_eq!(f.file("a.json")["siwc"]["access_token"], "siwc-bound");
}

/// After a refusal (a forced renewal), the file's copy counts as renewed only with a new
/// access token: one with just another refresh token still holds the refused token.
#[tokio::test]
async fn a_forced_renewal_never_takes_the_files_copy_of_the_refused_token_as_fresh() {
    let f = Fixture::new(true, Some(grant("siwc-access", far())), false).await;
    let a = f.a();
    let mut disk = f.file("a.json");
    disk["siwc"]["refresh_token"] = "siwc-refresh-other".into();
    std::fs::write(f.directory.join("a.json"), disk.to_string()).unwrap();
    crate::siwc::ensure_fresh(&f.app, &a, crate::siwc::refresh_lead(), true).await.unwrap();
    let forms = f.mock.forms.lock().clone();
    assert_eq!(forms.len(), 1, "the refused token was renewed");
    assert_eq!(forms[0]["refresh_token"], "siwc-refresh-other", "with the file's newer refresh token");
    assert_eq!(crate::siwc::token_of(&a).unwrap().access_token, "siwc-renewed");
}

/// Another process holding the credential file past the wait may be renewing the same
/// grant: the renewal fails closed and its refresh token is never sent.
#[tokio::test]
async fn a_busy_credential_lock_fails_the_grant_renewal_without_sending_it() {
    let f = Fixture::new(true, Some(grant("siwc-access", far())), false).await;
    let a = f.a();
    *f.app.credential_lock_test_wait.lock() = Some(std::time::Duration::from_millis(100));
    let _other = crate::oauth::lock_credential_file(&f.directory.join("a.json"), std::time::Duration::ZERO)
        .await
        .unwrap()
        .expect("the other process holds the lock");
    let error = crate::siwc::ensure_fresh(&f.app, &a, crate::siwc::refresh_lead(), true).await.unwrap_err();
    assert!(crate::oauth::lock_busy(&error), "{error:#}");
    assert!(f.mock.forms.lock().is_empty(), "the refresh token was never sent");
    assert!(a.state.lock().siwc.hold.is_none(), "a busy lock is no refusal");
}

/// OpenAI's refusal text may name the account: the state (which the dashboard shows and
/// errors repeat) keeps only its kind.
#[tokio::test]
async fn a_refusal_is_kept_as_its_kind_never_as_the_upstream_text() {
    let f = Fixture::new(true, Some(grant("siwc-access", far())), false).await;
    let a = f.a();
    crate::siwc::pause(
        &a,
        r#"{"error":{"code":"subscription_sharing_disabled","message":"a@example.com can't share this subscription"}}"#,
    );
    let error = a.state.lock().siwc.error.clone().unwrap();
    assert!(error.contains("subscription_sharing_disabled") && error.contains("403"), "{error}");
    assert!(!error.contains("a@example.com"), "{error}");
    let (status, body) = f.ask(&[], hello()).await;
    assert_ne!(status, 200, "{body}");
    assert!(!body.to_string().contains("a@example.com"), "{body}");
}
