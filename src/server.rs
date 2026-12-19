use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{
    DefaultBodyLimit, Extension, FromRequest, FromRequestParts, Path, Query, RawQuery, Request, State,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower_http::cors::{AllowHeaders, Any, CorsLayer};

use crate::formats::{self, WireFrame as Frame};
use crate::ir::Format;
use crate::proxy::{self, Call, FrameStream, Reply};
use crate::state::App;

mod assets;
mod request_body;

pub fn router(app: Arc<App>) -> Router {
    let api = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/v1/responses", post(responses).get(responses_ws))
        .route("/backend-api/codex/responses", post(responses).get(responses_ws))
        .route("/v1/completions", post(completions))
        .route("/v1/responses/compact", post(compact))
        .route("/v1/images/generations", post(image_generations))
        .route("/v1/images/edits", post(image_edits))
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/videos/{kind}", post(video_create).get(video_status))
        .route("/v1/models", get(models))
        .route("/backend-api/codex/models", get(codex_models_gateway))
        .route("/v1/codex/models.json", get(codex_models))
        .route("/v1beta/models", get(gemini_models))
        .route("/v1beta/models/{*rest}", post(gemini))
        .route("/muse-code/{endpoint}", get(muse_code_read).post(muse_code_send))
        .layer(middleware::from_fn_with_state(app.clone(), request_body::decoded_body))
        .layer(middleware::from_fn_with_state(app.clone(), request_body::encoded_body))
        .layer(middleware::from_fn_with_state(app.clone(), client_auth))
        .layer(middleware::from_fn_with_state(app.clone(), ending_at_shutdown))
        .layer(DefaultBodyLimit::max(request_body::MAX_BODY_SIZE))
        // Any origin, with no cookies or credentials. Headers a preflight asks for are
        // allowed by name: the `*` of `CorsLayer::permissive` doesn't cover `Authorization`.
        .layer(
            CorsLayer::new()
                .allow_headers(AllowHeaders::mirror_request())
                .allow_methods(Any)
                .allow_origin(Any)
                .expose_headers(Any),
        );

    Router::new()
        .merge(api)
        .route("/api/usage-ingest", post(crate::usage::api::ingest).layer(DefaultBodyLimit::max(512 << 10)))
        // Dashboard JSON compresses well (the request log ~20x); streams and
        // WebSocket upgrades are left alone by the layer's default predicate.
        .nest("/api", crate::mgmt::router(app.clone()).layer(tower_http::compression::CompressionLayer::new()))
        .route("/", get(ui_index))
        .route("/ui/{file}", get(ui_asset))
        .route("/ui/fonts/{file}", get(ui_font))
        .route("/favicon.ico", get(favicon))
        .route("/manifest.webmanifest", get(manifest))
        .route("/sw.js", get(service_worker))
        .route("/ui/icons/{file}", get(ui_icon))
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(crate::metrics::readyz))
        .merge(
            Router::new()
                .route("/metrics", get(crate::metrics::metrics))
                .layer(middleware::from_fn_with_state(app.clone(), crate::mgmt::auth)),
        )
        // Pool-level status for client keys (status lines, agents checking
        // quota). Its own light auth, no CORS: it is not a browser API.
        .merge(
            Router::new()
                .route("/v1/fusebox/status", get(fusebox_status))
                .layer(middleware::from_fn_with_state(app.clone(), status_auth)),
        )
        // Monthly USD budget for explicitly opted-in named clients (Codex `usage_url`).
        // Bearer auth only, no CORS, no caching, and no inference side effects.
        .route("/v1/usage/me", get(usage_me))
        // Before anything else, so every check and log line sees the real client.
        .layer(middleware::from_fn_with_state(app.clone(), crate::source::layer))
        .with_state(app)
}

// ------------------------------------------------------------------------ auth

/// The access granted at the handshake. A socket must reconnect if its key or
/// client identity changes, so stale headers cannot bypass a client's limits.
#[derive(Clone)]
pub(crate) enum ClientAuth {
    Open,
    Shared(String),
    Named { id: String, key: String },
}

impl ClientAuth {
    /// The named client this access belongs to, while it still exists.
    pub(crate) fn named<'a>(&self, cfg: &'a crate::config::Config) -> Option<&'a crate::config::NamedClient> {
        match self {
            Self::Named { id, .. } => cfg.named_clients.iter().find(|c| &c.id == id),
            _ => None,
        }
    }

    pub(crate) fn valid(&self, cfg: &crate::config::Config) -> bool {
        match self {
            Self::Open => cfg.api_keys.is_empty() && cfg.named_clients.is_empty(),
            Self::Shared(key) => cfg.api_keys.iter().any(|k| crate::mgmt::constant_eq(k, key)),
            Self::Named { id, key } => {
                cfg.named_clients.iter().any(|c| &c.id == id && crate::mgmt::constant_eq(&c.key, key))
            }
        }
    }
}

/// What a client key starts with in the form Claude Code reads as a gateway's token: an
/// unsigned JWT whose payload is `{"aud":"claude-gateway"}`, with the key where the
/// signature goes. Claude Code never checks a signature; it reads the claim, and only
/// then (or signed in to Claude itself) acts on the limit headers of a dry pool's 429.
/// The dashboard offers a key in this form for Claude Code. It is the same key: the
/// client, its limits and its sessions are those of the key behind the prefix.
pub(crate) const GATEWAY_KEY_PREFIX: &str = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJhdWQiOiJjbGF1ZGUtZ2F0ZXdheSJ9.";

/// The credential a request's headers carry, as sent, in the spellings clients use.
fn header_key(h: &HeaderMap) -> Option<String> {
    let get = |n: &str| h.get(n).and_then(|v| v.to_str().ok()).map(str::trim).map(String::from);
    get("authorization")
        .and_then(|v| v.strip_prefix("Bearer ").map(|s| s.trim().to_string()))
        .or_else(|| get("x-api-key"))
        .or_else(|| get("x-goog-api-key"))
}

/// The credential a request carries, in the spellings clients use.
fn provided_key(req: &Request) -> Option<String> {
    let key = header_key(req.headers()).or_else(|| {
        req.uri().query().and_then(|q| {
            url::form_urlencoded::parse(q.as_bytes()).find(|(k, _)| k == "key").map(|(_, v)| v.into_owned())
        })
    })?;
    Some(key.strip_prefix(GATEWAY_KEY_PREFIX).map(String::from).unwrap_or(key))
}

/// Whether the request's key came in the form Claude Code reads as a gateway's.
pub(crate) fn key_in_gateway_form(headers: &HeaderMap) -> bool {
    header_key(headers).is_some_and(|key| key.starts_with(GATEWAY_KEY_PREFIX))
}

/// A request still waiting for its answer when the time to finish runs out at shutdown
/// ends here: dropping it records it, with what it used, before the usage database is
/// saved. Left alone it would die with the process, unrecorded. Answers are not touched.
async fn ending_at_shutdown(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let format = format_for_path(req.uri().path());
    tokio::select! {
        response = next.run(req) => response,
        _ = app.cutoff.cancelled() => {
            let body = formats::error_body(format, 503, "Fusebox is restarting; try again");
            let mut response = (StatusCode::SERVICE_UNAVAILABLE, axum::Json(body)).into_response();
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            response
        }
    }
}

async fn client_auth(State(app): State<Arc<App>>, mut req: Request, next: Next) -> Response {
    let cfg = app.cfg();
    let provided = provided_key(&req);
    // Collector credentials are ingestion-only even on an otherwise open proxy.
    let collector_key = provided.as_deref().is_some_and(|k| k.starts_with("fbxc_"));
    let named = provided.as_ref().and_then(|k| cfg.named_clients.iter().find(|c| crate::mgmt::constant_eq(&c.key, k)));
    let open = cfg.api_keys.is_empty() && cfg.named_clients.is_empty();
    if !collector_key
        && (open
            || named.is_some()
            || provided.as_ref().is_some_and(|k| cfg.api_keys.iter().any(|a| crate::mgmt::constant_eq(a, k))))
    {
        // A proxy without client keys trusts whoever can reach it; on this machine
        // alone, that must not include web pages.
        if open
            && cfg.is_loopback()
            && let Some(problem) = crate::mgmt::foreign_page(&req)
        {
            let format = format_for_path(req.uri().path());
            return (StatusCode::FORBIDDEN, axum::Json(formats::error_body(format, 403, problem))).into_response();
        }
        let websocket = if req.method() == axum::http::Method::GET
            && matches!(req.uri().path(), "/v1/responses" | "/backend-api/codex/responses")
        {
            let (mut parts, body) = req.into_parts();
            // The extractor consumes OnUpgrade; preserve it for the route handler.
            let extensions = parts.extensions.clone();
            let valid = WebSocketUpgrade::from_request_parts(&mut parts, &app).await.is_ok();
            parts.extensions = extensions;
            req = Request::from_parts(parts, body);
            valid
        } else {
            false
        };
        let source = req.extensions().get::<crate::source::Source>().cloned();
        if let Some(client) = named {
            app.clients.sync_app(&app);
            if let Err(denied) = app.clients.admit(client, req.headers(), !websocket) {
                if let Some(source) = &source
                    && !crate::policy::address_allowed(client, req.headers())
                {
                    address_refused(&app, client, source);
                }
                let format = format_for_path(req.uri().path());
                let status = StatusCode::from_u16(denied.status).unwrap_or(StatusCode::FORBIDDEN);
                let mut resp =
                    (status, axum::Json(formats::error_body(format, denied.status, &denied.message))).into_response();
                if let Some(wait) = denied.retry_after {
                    resp.headers_mut().insert(header::RETRY_AFTER, wait.into());
                }
                return resp;
            }
        }
        // Never trust an incoming internal scope header. Query-string credentials
        // and header credentials get the same namespace without forwarding keys.
        let scope = crate::affinity::scope_for_key(provided.as_deref());
        req.headers_mut().remove(crate::usage::capture::REQUEST_HEADER);
        req.headers_mut().remove(crate::usage::capture::CLIENT_HEADER);
        let identity = named
            .map(|c| c.id.clone())
            .or_else(|| provided.as_ref().filter(|_| !cfg.api_keys.is_empty()).map(|_| scope.clone()));
        // A WebSocket's handshake isn't a request; each turn records its address instead.
        if let (Some(client), Some(source), false) = (named, &source, websocket) {
            address_used(&app, client, source);
        }
        if let Some(source) = &source {
            app.addresses.seen(identity.as_deref().unwrap_or(""), source);
        }
        if let Some(identity) = identity {
            app.clients.touch(&identity);
            if let Ok(value) = HeaderValue::from_str(&identity) {
                req.headers_mut().insert(crate::usage::capture::CLIENT_HEADER, value);
            }
        }
        req.headers_mut().remove(crate::affinity::LEGACY_SCOPE_HEADER);
        req.headers_mut().insert(crate::affinity::SCOPE_HEADER, HeaderValue::from_str(&scope).unwrap());
        let auth = match named {
            Some(client) => ClientAuth::Named { id: client.id.clone(), key: client.key.clone() },
            None if open => ClientAuth::Open,
            None => ClientAuth::Shared(provided.unwrap()),
        };
        req.extensions_mut().insert(auth);
        return next.run(req).await;
    }
    let format = format_for_path(req.uri().path());
    (StatusCode::UNAUTHORIZED, axum::Json(formats::error_body(format, 401, "invalid or missing API key")))
        .into_response()
}

/// Status reads accept any client key (never a collector key, which is
/// ingestion-only) and apply only a named client's expiry and address list.
/// They count as no request anywhere: no rate, budget, stats or usage.
async fn status_auth(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let cfg = app.cfg();
    let provided = provided_key(&req);
    let refused = |status: u16, message: &str| {
        (
            StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN),
            axum::Json(formats::error_body(Format::Chat, status, message)),
        )
            .into_response()
    };
    if provided.as_deref().is_some_and(|k| k.starts_with("fbxc_")) {
        return refused(401, "invalid or missing API key");
    }
    let named = provided.as_ref().and_then(|k| cfg.named_clients.iter().find(|c| crate::mgmt::constant_eq(&c.key, k)));
    let open = cfg.api_keys.is_empty() && cfg.named_clients.is_empty();
    let shared = provided.as_ref().is_some_and(|k| cfg.api_keys.iter().any(|a| crate::mgmt::constant_eq(a, k)));
    if !open && named.is_none() && !shared {
        return refused(401, "invalid or missing API key");
    }
    if open
        && cfg.is_loopback()
        && let Some(problem) = crate::mgmt::foreign_page(&req)
    {
        return refused(403, problem);
    }
    if let Some(client) = named
        && let Err(denied) = app.clients.admit_status(client, req.headers())
    {
        return refused(denied.status, &denied.message);
    }
    next.run(req).await
}

/// Pool-level status for whoever holds a client key: combined quota pools,
/// account counts and next resets. No account ids, labels, emails or key
/// material — safe to poll from a status line or a coding agent deciding
/// whether to start more work. `?format=line` answers one line of text.
async fn fusebox_status(
    State(app): State<Arc<App>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let now = chrono::Utc::now();
    let accounts = app.pool.all();
    let (mut ready, mut cooling, mut held, mut disabled) = (0usize, 0usize, 0usize, 0usize);
    let mut by_provider: std::collections::BTreeMap<&str, (usize, usize, Option<chrono::DateTime<chrono::Utc>>)> =
        std::collections::BTreeMap::new();
    let mut lone_windows: std::collections::BTreeMap<&str, Vec<Value>> = std::collections::BTreeMap::new();
    for acct in &accounts {
        // Before the state lock, which `held_out` takes too.
        let is_held = acct.held_out();
        let models = acct.public_models();
        let st = acct.state.lock();
        let pauses = st.pauses(now);
        // Ready means a request can be routed to it: an account serving no
        // model, or with every one of its models paused, is as unavailable as
        // an account-wide pause.
        let routable = models.iter().any(|m| !pauses.contains_key(m.as_str()));
        let is_ready = !is_held && !st.disabled && !pauses.contains_key("*") && routable;
        ready += usize::from(is_ready);
        cooling += usize::from(!st.disabled && !pauses.is_empty());
        held += usize::from(is_held);
        disabled += usize::from(st.disabled);
        let entry = by_provider.entry(acct.provider.as_str()).or_insert((0, 0, None));
        entry.0 += 1;
        entry.1 += usize::from(is_ready);
        for window in &st.quota.windows {
            if let Some(at) = window.resets_at.filter(|at| *at > now) {
                entry.2 = Some(entry.2.map_or(at, |prev| prev.min(at)));
            }
            if window.model.is_none() {
                lone_windows.entry(acct.provider.as_str()).or_default().push(json!({
                    "name": window.name, "used": window.used,
                    "resets_at": window.resets_at.map(|t| t.to_rfc3339()),
                }));
            }
        }
    }
    let mut pools = crate::push::current_pools(&app);
    let pooled: std::collections::HashSet<String> = pools
        .as_array()
        .map(|list| list.iter().filter_map(|p| p["provider"].as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    if let Some(list) = pools.as_array_mut() {
        for pool in list {
            if let Some(pool) = pool.as_object_mut() {
                pool.remove("account_ids");
            }
        }
    }
    // A provider with one account has no pool; its windows ride along here
    // unweighted, with no account identity anywhere near them.
    let providers: Vec<Value> = by_provider
        .into_iter()
        .map(|(provider, (total, ready_n, next_reset))| {
            let windows =
                if pooled.contains(provider) { Vec::new() } else { lone_windows.remove(provider).unwrap_or_default() };
            json!({
                "provider": provider, "accounts": total, "ready": ready_n,
                "next_reset": next_reset.map(|t| t.to_rfc3339()), "windows": windows,
            })
        })
        .collect();
    let status = if ready > 0 { "ready" } else { "unavailable" };
    if query.get("format").is_some_and(|f| f == "line") {
        let mut parts: Vec<String> = Vec::new();
        if let Some(list) = pools.as_array() {
            for pool in list {
                parts.push(format!(
                    "{} {} {:.0}%",
                    pool["provider"].as_str().unwrap_or_default(),
                    pool["window"].as_str().unwrap_or_default(),
                    pool["used"].as_f64().unwrap_or_default()
                ));
            }
        }
        for provider in &providers {
            for window in provider["windows"].as_array().map(Vec::as_slice).unwrap_or_default() {
                parts.push(format!(
                    "{} {} {:.0}%",
                    provider["provider"].as_str().unwrap_or_default(),
                    window["name"].as_str().unwrap_or_default(),
                    window["used"].as_f64().unwrap_or_default()
                ));
            }
        }
        parts.push(format!("{ready}/{} accounts ready", accounts.len()));
        return ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], format!("{}\n", parts.join(" · ")))
            .into_response();
    }
    axum::Json(json!({
        "status": status,
        "accounts": {"total": accounts.len(), "ready": ready, "cooling": cooling, "held": held, "disabled": disabled},
        "providers": providers,
        "pools": pools,
        "models": app.pool.models().len(),
    }))
    .into_response()
}

/// Explicit `Authorization: Bearer <token>` only; never reads query parameters
/// or alternate API-key headers.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    (!token.is_empty()).then(|| token.to_string())
}

fn has_query_token(uri: &axum::http::Uri) -> bool {
    uri.query().is_some_and(|q| url::form_urlencoded::parse(q.as_bytes()).any(|(k, _)| k == "key"))
}

fn usage_me_error(status: u16, message: &str, retry_after: Option<u64>) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
    let mut resp = (code, axum::Json(formats::error_body(Format::Chat, status, message))).into_response();
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(wait) = retry_after {
        resp.headers_mut().insert(header::RETRY_AFTER, wait.into());
    }
    resp
}

/// Self-service monthly USD budget endpoint (`GET /v1/usage/me`) for Codex's `usage_url`.
/// Restricted to explicitly opted-in named clients with `usd-per-month` configured, using
/// Bearer auth only, `admit_status` identity checks, no CORS, `Cache-Control: no-store`,
/// and no inference counters, spend, rate, or provider calls.
async fn usage_me(State(app): State<Arc<App>>, req: Request) -> Response {
    if has_query_token(req.uri()) {
        return usage_me_error(401, "query tokens are not accepted; use Authorization: Bearer", None);
    }
    let Some(token) = bearer_token(req.headers()) else {
        return usage_me_error(401, "invalid or missing API key", None);
    };
    if token.starts_with("fbxc_") {
        return usage_me_error(401, "invalid or missing API key", None);
    }
    let cfg = app.cfg();
    if !cfg.management_key.is_empty()
        && !cfg.management_key.starts_with("$2")
        && crate::mgmt::constant_eq(&cfg.management_key, &token)
    {
        return usage_me_error(401, "invalid or missing API key", None);
    }
    let Some(client) = cfg.named_clients.iter().find(|c| crate::mgmt::constant_eq(&c.key, &token)) else {
        return usage_me_error(401, "invalid or missing API key", None);
    };
    if let Err(denied) = app.clients.admit_status(client, req.headers()) {
        return usage_me_error(denied.status, &denied.message, denied.retry_after);
    }
    if !client.codex_usage {
        return usage_me_error(403, "codex-usage is not enabled for this key", None);
    }
    let Some(limit) = client.usd_per_month else {
        return usage_me_error(404, "this key has no monthly USD budget", None);
    };
    app.clients.sync_app(&app);
    match app.clients.monthly_usage(client, limit) {
        Ok(body) => {
            let mut resp = axum::Json(body).into_response();
            resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            resp
        }
        Err(crate::policy::MonthlyUsageError::Accounting(denied)) => {
            usage_me_error(denied.status, &denied.message, denied.retry_after)
        }
        Err(crate::policy::MonthlyUsageError::UnrepresentableLimit) => {
            usage_me_error(422, "this key's usd-per-month limit cannot be accurately represented for Codex usage", None)
        }
    }
}

/// A named client's admitted request: its address is recorded, and is news when new.
pub(crate) fn address_used(app: &Arc<App>, client: &crate::config::NamedClient, source: &crate::source::Source) {
    if app.addresses.note(&client.id, source) == crate::addresses::Noted::New {
        tracing::info!(client = %client.id, address = %source.ip, "client key used from a new address");
        crate::push::client_address(app, client, source, false);
    }
}

/// A named client's key refused by its address list.
pub(crate) fn address_refused(app: &Arc<App>, client: &crate::config::NamedClient, source: &crate::source::Source) {
    tracing::warn!(client = %client.id, address = %source.ip, "refused a client key from outside its address list");
    crate::push::client_address(app, client, source, true);
}

fn format_for_path(path: &str) -> Format {
    if path.starts_with("/v1/messages") {
        Format::Claude
    } else if path.starts_with("/v1beta") {
        Format::Gemini
    } else if path.contains("/responses") {
        Format::Responses
    } else {
        Format::Chat
    }
}

// -------------------------------------------------------------------- handlers

fn parse_body(app: &Arc<App>, format: Format, headers: &HeaderMap, body: &Bytes) -> Result<Value, Box<Response>> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| Box::new(body_error(app, format, headers, 400, "request body must be a JSON object")))
}

fn parse_call_body(
    app: &Arc<App>,
    format: Format,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<(Value, Option<crate::lazy_json::LazyBody>), Box<Response>> {
    // Small bodies cost less to materialize once than to project several times.
    if body.len() < 4096 {
        return parse_body(app, format, headers, &body).map(|body| (body, None));
    }
    match crate::lazy_json::LazyBody::parse(body) {
        Ok(raw) if raw.raw_safe() => Ok((Value::Null, Some(raw))),
        Ok(raw) => Ok((raw.into_value(), None)),
        Err(_) => Err(Box::new(body_error(app, format, headers, 400, "request body must be a JSON object"))),
    }
}

/// Record rejected input without assigning a provider or recording a provider attempt.
fn body_error(app: &Arc<App>, format: Format, headers: &HeaderMap, status: u16, message: &str) -> Response {
    let mut tracker = proxy::Tracker::new(app, format, false, "http", "");
    tracker.client_app(headers);
    tracker.finish(status, &crate::ir::Usage::default(), Some(message.into()));
    reply(format, Reply::Error(status, formats::error_body(format, status, message)), false)
}

async fn run(app: Arc<App>, format: Format, headers: HeaderMap, body: Bytes) -> Response {
    let (body, raw_body) = match parse_call_body(&app, format, &headers, body) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let stream = match &raw_body {
        Some(raw) => raw.get("stream").and_then(|stream| stream.as_bool()).unwrap_or(false),
        None => body["stream"].as_bool().unwrap_or(false),
    };
    let call = Call {
        raw_body,
        format,
        body,
        headers,
        stream,
        transport: "http",
        path_model: None,
        session: None,
        session_source: None,
        routing_selection: None,
        pinned_account: None,
    };
    reply(format, proxy::execute(app, call).await, false)
}

async fn chat(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    run(app, Format::Chat, headers, body).await
}

async fn messages(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    run(app, Format::Claude, headers, body).await
}

async fn responses(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    run(app, Format::Responses, headers, body).await
}

async fn responses_ws(
    State(app): State<Arc<App>>,
    Extension(auth): Extension<ClientAuth>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    ws.max_message_size(256 << 20)
        .max_frame_size(256 << 20)
        .on_upgrade(move |socket| crate::ws::handle(app, headers, auth, socket))
}

fn outcome(o: crate::media::Outcome) -> Response {
    match o {
        Ok(v) => axum::Json(v).into_response(),
        Err((status, body)) => {
            (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY), axum::Json(body)).into_response()
        }
    }
}

/// A named client may only use the models its limits allow, media models
/// included; its model-map rewrites the body's model first, as everywhere.
fn model_denied(app: &App, headers: &HeaderMap, body: &mut Value, fallback: &str) -> Option<Response> {
    let model = body["model"].as_str().filter(|m| !m.is_empty()).unwrap_or(fallback).to_string();
    let admitted = match crate::policy::admit_model(app, headers, &model) {
        Ok(admitted) => admitted,
        Err(denied) => {
            return Some(outcome(Err((
                denied.status,
                formats::error_body(Format::Chat, denied.status, &denied.message),
            ))));
        }
    };
    if admitted.mapped.is_some() {
        body["model"] = admitted.model.into();
    }
    None
}

async fn image_generations(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    match parse_body(&app, Format::Chat, &headers, &body) {
        Ok(mut v) => match model_denied(&app, &headers, &mut v, crate::media::DEFAULT_IMAGE_MODEL) {
            Some(r) => r,
            None => outcome(crate::media::images(app, headers, v, false).await),
        },
        Err(r) => *r,
    }
}

async fn image_edits(State(app): State<Arc<App>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let multipart =
        headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|c| c.starts_with("multipart/"));
    let mut body = if multipart {
        let form = match axum::extract::Multipart::from_request(req, &app).await {
            Ok(f) => f,
            Err(e) => return outcome(Err((400, formats::error_body(Format::Chat, 400, &e.body_text())))),
        };
        match crate::media::multipart_to_json(form).await {
            Ok(v) => v,
            Err(e) => return outcome(Err((400, formats::error_body(Format::Chat, 400, &e)))),
        }
    } else {
        let bytes = match axum::body::to_bytes(req.into_body(), request_body::MAX_BODY_SIZE).await {
            Ok(b) => b,
            Err(e) => return outcome(Err((400, formats::error_body(Format::Chat, 400, &e.to_string())))),
        };
        match parse_body(&app, Format::Chat, &headers, &bytes) {
            Ok(v) => v,
            Err(r) => return *r,
        }
    };
    if let Some(r) = model_denied(&app, &headers, &mut body, crate::media::DEFAULT_IMAGE_MODEL) {
        return r;
    }
    outcome(crate::media::images(app, headers, body, true).await)
}

async fn video_create(
    State(app): State<Arc<App>>,
    Path(kind): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !matches!(kind.as_str(), "generations" | "edits" | "extensions") {
        return outcome(Err((404, formats::error_body(Format::Chat, 404, "unknown video endpoint"))));
    }
    match parse_body(&app, Format::Chat, &headers, &body) {
        Ok(mut v) => match model_denied(&app, &headers, &mut v, crate::media::DEFAULT_VIDEO_MODEL) {
            Some(r) => r,
            None => outcome(crate::media::video_create(app, headers, v, &kind).await),
        },
        Err(r) => *r,
    }
}

async fn embeddings(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    match parse_body(&app, Format::Chat, &headers, &body) {
        Ok(v) => crate::embeddings::embeddings_response(app, headers, v).await,
        Err(r) => *r,
    }
}

#[derive(serde::Deserialize)]
pub struct PlaygroundBody {
    model: String,
    prompt: String,
}

/// The dashboard's playground: one prompt to one model, streamed back as Chat
/// Completions. It goes through routing like any request and shows on the Usage page
/// as the client `dashboard`.
pub async fn playground(
    State(app): State<Arc<App>>,
    incoming: HeaderMap,
    axum::Json(b): axum::Json<PlaygroundBody>,
) -> Response {
    let mut headers = HeaderMap::new();
    // Where the dashboard user is, as `source::layer` resolved it.
    if let Some(source) = incoming.get(crate::source::HEADER) {
        headers.insert(crate::source::HEADER, source.clone());
    }
    let scope = crate::affinity::scope_for_key(Some("fusebox-dashboard-playground"));
    if let (Ok(scope), Ok(client)) = (HeaderValue::from_str(&scope), HeaderValue::from_str("dashboard")) {
        headers.insert(crate::affinity::SCOPE_HEADER, scope);
        headers.insert(crate::usage::capture::CLIENT_HEADER, client);
    }
    headers.insert(header::USER_AGENT, HeaderValue::from_static("fusebox-playground"));
    let body = json!({
        "model": b.model.trim(),
        "stream": true,
        "stream_options": { "include_usage": true },
        "messages": [{ "role": "user", "content": b.prompt }],
    });
    let call = Call {
        raw_body: None,
        format: Format::Chat,
        body,
        headers,
        stream: true,
        transport: "http",
        path_model: None,
        session: None,
        session_source: None,
        routing_selection: None,
        pinned_account: None,
    };
    reply(Format::Chat, proxy::execute(app, call).await, false)
}

/// Muse Code's catalog and settings, from Meta (see [`crate::muse_code`]).
async fn muse_code_read(
    State(app): State<Arc<App>>,
    Extension(auth): Extension<ClientAuth>,
    Path(endpoint): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let cfg = app.cfg();
    let client = auth.named(&cfg);
    crate::muse_code::relay(&app, client, Method::GET, &endpoint, query.as_deref(), &headers, Bytes::new()).await
}

/// Muse Code's web search, to Meta.
async fn muse_code_send(
    State(app): State<Arc<App>>,
    Extension(auth): Extension<ClientAuth>,
    Path(endpoint): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let cfg = app.cfg();
    let client = auth.named(&cfg);
    crate::muse_code::relay(&app, client, Method::POST, &endpoint, query.as_deref(), &headers, body).await
}

async fn video_status(State(app): State<Arc<App>>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    outcome(crate::media::video_status(app, headers, id).await)
}

async fn compact(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    match parse_body(&app, Format::Responses, &headers, &body) {
        Ok(mut v) => match model_denied(&app, &headers, &mut v, "") {
            Some(r) => r,
            None => outcome(crate::media::compact(app, headers, v).await),
        },
        Err(r) => *r,
    }
}

/// Legacy `/v1/completions`, served through the chat pipeline.
async fn completions(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let body = match parse_body(&app, Format::Chat, &headers, &body) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let prompt = match &body["prompt"] {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    };
    let mut chat = json!({ "model": body["model"], "messages": [{ "role": "user", "content": prompt }] });
    for k in [
        "max_tokens",
        "temperature",
        "top_p",
        "stop",
        "stream",
        "stream_options",
        "user",
        "metadata",
        "prompt_cache_key",
    ] {
        if !body[k].is_null() {
            chat[k] = body[k].clone();
        }
    }
    let stream = body["stream"].as_bool().unwrap_or(false);
    let call = Call {
        raw_body: None,
        format: Format::Chat,
        body: chat,
        headers,
        stream,
        transport: "http",
        path_model: None,
        session: None,
        session_source: None,
        routing_selection: None,
        pinned_account: None,
    };
    match proxy::execute(app, call).await {
        reply @ (Reply::Json(_) | Reply::RawJson { .. }) => {
            let v = reply.into_json_value().expect("JSON reply");
            let choice = &v["choices"][0];
            axum::Json(json!({
                "id": v["id"].as_str().map(|s| s.replace("chatcmpl-", "cmpl-")),
                "object": "text_completion", "created": v["created"], "model": v["model"],
                "choices": [{
                    "text": choice["message"]["content"].as_str().unwrap_or_default(), "index": 0,
                    "logprobs": null, "finish_reason": choice["finish_reason"],
                }],
                "usage": v["usage"],
            }))
            .into_response()
        }
        Reply::Stream { frames, account } => {
            let frames: FrameStream = Box::pin(frames.filter_map(|f| async move {
                let Ok(v) = serde_json::from_slice::<Value>(&f.data) else { return Some(f) };
                if v["error"].is_object() {
                    return Some(f);
                }
                let choice = &v["choices"][0];
                let text = choice["delta"]["content"].as_str().unwrap_or_default();
                if text.is_empty() && choice["finish_reason"].is_null() && v["usage"].is_null() {
                    return None;
                }
                let mut out = json!({
                    "id": v["id"].as_str().map(|s| s.replace("chatcmpl-", "cmpl-")), "object": "text_completion", "created": v["created"], "model": v["model"],
                    "choices": if choice.is_null() { json!([]) } else { json!([{
                        "text": text, "index": 0, "logprobs": null, "finish_reason": choice["finish_reason"],
                    }]) },
                });
                if !v["usage"].is_null() {
                    out["usage"] = v["usage"].clone();
                }
                Some(Frame::from_data(out.to_string()))
            }));
            reply(Format::Chat, Reply::Stream { frames, account }, false)
        }
        other => reply(Format::Chat, other, false),
    }
}

async fn count_tokens(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    match parse_body(&app, Format::Claude, &headers, &body) {
        Ok(v) => {
            let (count, estimated) = proxy::count_tokens(app, headers, v).await;
            token_count_response(count, estimated)
        }
        Err(r) => *r,
    }
}

fn token_count_response(body: Value, estimated: bool) -> Response {
    ([("x-fusebox-token-count-estimated", if estimated { "true" } else { "false" })], axum::Json(body)).into_response()
}

async fn gemini(
    State(app): State<Arc<App>>,
    Path(rest): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some((model, action)) = rest.rsplit_once(':') else {
        return reply(
            Format::Gemini,
            Reply::Error(404, formats::error_body(Format::Gemini, 404, "unknown method")),
            false,
        );
    };
    let (body, raw_body) = match parse_call_body(&app, Format::Gemini, &headers, body) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let stream = match action {
        "generateContent" => false,
        "streamGenerateContent" => true,
        "countTokens" => {
            let body = raw_body.map_or(body, crate::lazy_json::LazyBody::into_value);
            return token_count_response(json!({ "totalTokens": proxy::estimate_tokens(&body) }), true);
        }
        _ => {
            return reply(
                Format::Gemini,
                Reply::Error(404, formats::error_body(Format::Gemini, 404, "unknown method")),
                false,
            );
        }
    };
    let json_array = stream && q.get("alt").map(String::as_str) != Some("sse");
    let call = Call {
        raw_body,
        format: Format::Gemini,
        body,
        headers,
        stream,
        transport: "http",
        path_model: Some(model.trim_start_matches("models/").to_string()),
        session: None,
        session_source: None,
        routing_selection: None,
        pinned_account: None,
    };
    reply(Format::Gemini, proxy::execute(app, call).await, json_array)
}

/// Model ids clients can ask for: every account's, plus model groups (as `fusebox`'s).
fn listed_models(app: &App) -> Vec<(String, &'static str)> {
    let mut list: Vec<(String, &'static str)> =
        app.pool.models().into_iter().map(|(id, provider)| (id, provider.as_str())).collect();
    for name in app.cfg().model_groups.keys() {
        if !list.iter().any(|(id, _)| id == name) {
            list.push((name.clone(), "fusebox"));
        }
    }
    list
}

async fn models(
    State(app): State<Arc<App>>,
    Extension(auth): Extension<ClientAuth>,
    headers: HeaderMap,
    Query(query): Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    if query.get("client_version").is_some_and(|v| !v.trim().is_empty()) {
        return codex_catalog(&app, &auth, &headers, &query, true);
    }
    let created = app.started.timestamp();
    let cfg = app.cfg();
    let data: Vec<Value> = listed_models(&app)
        .into_iter()
        .filter(|(id, _)| auth.named(&cfg).is_none_or(|client| crate::policy::model_allowed(client, id)))
        .map(|(id, provider)| {
            let caps = crate::model_catalog::capabilities(&app, &id);
            let mut model = json!({
                "id": id, "object": "model", "created": created, "owned_by": provider,
                "type": "model", "display_name": id, "created_at": app.started.to_rfc3339(),
                "capabilities": caps,
            });
            if let Some(n) = caps.context_window {
                model["context_window"] = n.into();
                model["max_input_tokens"] = n.into();
            }
            if let Some(n) = caps.max_output_tokens {
                model["max_output_tokens"] = n.into();
                model["max_tokens"] = n.into();
            }
            model
        })
        .collect();
    let first = data.first().and_then(|m| m["id"].as_str()).map(String::from);
    let last = data.last().and_then(|m| m["id"].as_str()).map(String::from);
    axum::Json(json!({ "object": "list", "data": data, "has_more": false, "first_id": first, "last_id": last }))
        .into_response()
}

async fn gemini_models(State(app): State<Arc<App>>, Extension(auth): Extension<ClientAuth>) -> Response {
    let cfg = app.cfg();
    let models: Vec<Value> = listed_models(&app)
        .into_iter()
        .filter(|(id, _)| auth.named(&cfg).is_none_or(|client| crate::policy::model_allowed(client, id)))
        .map(|(id, _)| {
            let caps = crate::model_catalog::capabilities(&app, &id);
            let mut model = json!({
                "name": format!("models/{id}"), "displayName": id, "version": "001",
                "supportedGenerationMethods": ["generateContent", "streamGenerateContent", "countTokens"],
                "capabilities": caps,
            });
            if let Some(n) = caps.context_window {
                model["inputTokenLimit"] = n.into();
            }
            if let Some(n) = caps.max_output_tokens {
                model["outputTokenLimit"] = n.into();
            }
            model
        })
        .collect();
    axum::Json(json!({ "models": models })).into_response()
}

/// Codex's native `/backend-api/codex/models` catalog endpoint.
async fn codex_models_gateway(
    State(app): State<Arc<App>>,
    Extension(auth): Extension<ClientAuth>,
    headers: HeaderMap,
    Query(query): Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    codex_catalog(&app, &auth, &headers, &query, true)
}

/// Codex needs its full provider template for custom aliases, rather than an
/// OpenAI model-name list. Cached discovery supplies the versioned template.
async fn codex_models(
    State(app): State<Arc<App>>,
    Extension(auth): Extension<ClientAuth>,
    headers: HeaderMap,
    Query(query): Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    codex_catalog(&app, &auth, &headers, &query, false)
}

const CODEX_CATALOG_MAX_BYTES: usize = 1_048_576;

fn codex_catalog(
    app: &App,
    auth: &ClientAuth,
    headers: &HeaderMap,
    query: &std::collections::BTreeMap<String, String>,
    fit_budget: bool,
) -> Response {
    let cfg = app.cfg();
    if crate::clients::observe_trusted(headers, crate::policy::trusted_identity_source(&cfg, headers)) {
        app.models.save_clients();
    }
    use crate::model_catalog::{codex_version, filter_codex_levels};
    let requested_version = query.get("client_version").and_then(|s| codex_version(s));
    let snapshot = crate::model_catalog::CatalogSnapshot::new(app);
    let mut seen_slugs = std::collections::HashSet::new();
    let mut models: Vec<Value> = listed_models(app)
        .into_iter()
        .filter(|(id, _)| query.get("model").is_none_or(|selected| selected == id))
        .filter(|(id, _)| auth.named(&cfg).is_none_or(|client| crate::policy::model_allowed(client, id)))
        .filter_map(|(id, _)| snapshot.codex_template(app, &id))
        .filter(|m| {
            requested_version.is_none_or(|requested| {
                m["minimal_client_version"].as_str().and_then(codex_version).is_none_or(|min| requested >= min)
            })
        })
        .filter(|m| m["slug"].as_str().is_some_and(|s| !s.trim().is_empty() && seen_slugs.insert(s.to_string())))
        .map(|mut model| {
            filter_codex_levels(&mut model, requested_version);
            model
        })
        .collect();
    if models.is_empty() {
        return (StatusCode::UNPROCESSABLE_ENTITY, axum::Json(json!({"error":"No complete Codex model metadata is available for the selected models/client version. Check for new models in Fusebox or use the client's built-in catalog."}))).into_response();
    }
    fn codex_sort_key(m: &Value) -> (i64, bool, &str) {
        let slug = m["slug"].as_str().unwrap_or_default();
        (m["priority"].as_i64().unwrap_or(i64::MAX), slug.contains('/'), slug)
    }
    models.sort_by(|a, b| codex_sort_key(a).cmp(&codex_sort_key(b)));
    let mut body = serde_json::to_vec(&json!({ "models": &models })).unwrap();
    if body.len() > CODEX_CATALOG_MAX_BYTES {
        if !fit_budget {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(json!({"error":"Codex catalogs must fit in 1 MiB. Select one model with the model query parameter."})),
            )
                .into_response();
        }
        // Automatic gateway probes cannot pass `?model=`: keep the highest-priority
        // models that fit within Codex's 1 MiB gateway catalog limit.
        let mut lo = 0usize;
        let mut hi = models.len();
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            let candidate = serde_json::to_vec(&json!({ "models": &models[..mid] })).unwrap();
            if candidate.len() <= CODEX_CATALOG_MAX_BYTES {
                lo = mid;
                body = candidate;
            } else {
                hi = mid - 1;
            }
        }
        if lo == 0 {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(json!({"error":"Codex catalogs must fit in 1 MiB. Select one model with the model query parameter."})),
            )
                .into_response();
        }
    }
    let digest = Sha256::digest(&body);
    let etag = format!("W/\"{}\"", hex::encode(&digest[..16]));
    (
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (header::CACHE_CONTROL, "private, no-cache".to_string()),
            (header::ETAG, etag),
        ],
        body,
    )
        .into_response()
}

// -------------------------------------------------------------------- replies

fn reply(_format: Format, r: Reply, json_array: bool) -> Response {
    match r {
        Reply::Json(mut v) => {
            let limit = proxy::take_limit_headers(&mut v);
            with_headers(axum::Json(v).into_response(), limit)
        }
        Reply::RawJson { bytes, .. } => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Reply::Error(status, mut v) => {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            let wait = proxy::take_retry_after(&mut v);
            let limit = proxy::take_limit_headers(&mut v);
            let mut resp = (code, axum::Json(v)).into_response();
            if let Some(wait) = wait {
                resp.headers_mut().insert(header::RETRY_AFTER, wait.into());
            }
            with_headers(resp, limit)
        }
        Reply::Stream { frames, account } => {
            let (body, ctype) = if json_array {
                (json_array_body(frames), "application/json")
            } else {
                (sse_body(frames), "text/event-stream")
            };
            let mut resp = Response::new(body);
            let h = resp.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            h.insert("x-accel-buffering", HeaderValue::from_static("no"));
            if let Ok(v) = HeaderValue::from_str(&account) {
                h.insert("x-fusebox-account", v);
            }
            resp
        }
    }
}

/// The limit headers an answer carried in its body, set on the response.
fn with_headers(mut resp: Response, limit: Vec<(String, String)>) -> Response {
    for (name, value) in limit {
        if let (Ok(name), Ok(value)) = (header::HeaderName::try_from(name), HeaderValue::try_from(value)) {
            resp.headers_mut().insert(name, value);
        }
    }
    resp
}

const KEEPALIVE: Duration = Duration::from_secs(15);

/// One write carries at most this much of what is already waiting.
const BATCH_BYTES: usize = 64 << 10;

/// The next frame, or None when the keepalive interval passed first. One timer is
/// reused for the whole stream instead of a new one per frame.
async fn next_or_keepalive(
    frames: &mut FrameStream,
    keepalive: &mut std::pin::Pin<&mut tokio::time::Sleep>,
) -> Option<Option<Frame>> {
    tokio::select! {
        biased;
        next = frames.next() => Some(next),
        _ = keepalive.as_mut() => None,
    }
}

/// Frames that are ready right now (one upstream chunk often carries several),
/// so they leave in one write. Never waits.
fn drain_ready(frames: &mut FrameStream, mut write: impl FnMut(Frame) -> usize) -> bool {
    use futures::FutureExt;
    let mut written = 0;
    while written < BATCH_BYTES {
        match frames.next().now_or_never() {
            Some(Some(f)) => written += write(f),
            Some(None) => return true,
            None => break,
        }
    }
    false
}

fn sse_body(frames: FrameStream) -> Body {
    struct SseBodyStream {
        frames: FrameStream,
        buf: bytes::BytesMut,
        keepalive: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
        last_activity: tokio::time::Instant,
        done: bool,
    }

    impl futures::Stream for SseBodyStream {
        type Item = Result<Bytes, Infallible>;

        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            use std::{future::Future, task::Poll};

            let this = self.as_mut().get_mut();
            if this.done {
                return Poll::Ready(None);
            }
            while this.buf.len() < BATCH_BYTES {
                match this.frames.as_mut().poll_next(cx) {
                    Poll::Ready(Some(frame)) => frame.write_sse(&mut this.buf),
                    Poll::Ready(None) => {
                        this.done = true;
                        break;
                    }
                    Poll::Pending => break,
                }
            }
            if !this.buf.is_empty() {
                if this.keepalive.is_some() {
                    this.last_activity = tokio::time::Instant::now();
                }
                return Poll::Ready(Some(Ok(this.buf.split().freeze())));
            }
            if this.done {
                return Poll::Ready(None);
            }
            loop {
                let last_activity = &mut this.last_activity;
                let sleep = this.keepalive.get_or_insert_with(|| {
                    let now = tokio::time::Instant::now();
                    *last_activity = now;
                    Box::pin(tokio::time::sleep_until(now + KEEPALIVE))
                });
                match sleep.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(()) => {
                        let now = tokio::time::Instant::now();
                        let deadline = *last_activity + KEEPALIVE;
                        if now >= deadline {
                            *last_activity = now;
                            sleep.as_mut().reset(now + KEEPALIVE);
                            return Poll::Ready(Some(Ok(Bytes::from_static(b": keepalive\n\n"))));
                        }
                        sleep.as_mut().reset(deadline);
                    }
                }
            }
        }
    }

    Body::from_stream(SseBodyStream {
        frames,
        buf: bytes::BytesMut::with_capacity(8192),
        keepalive: None,
        last_activity: tokio::time::Instant::now(),
        done: false,
    })
}

/// Gemini without `alt=sse` streams a JSON array.
fn json_array_body(mut frames: FrameStream) -> Body {
    Body::from_stream(async_stream::stream! {
        let mut first = true;
        yield Ok::<_, Infallible>(Bytes::from_static(b"["));
        let keepalive = tokio::time::sleep(KEEPALIVE);
        tokio::pin!(keepalive);
        loop {
            match next_or_keepalive(&mut frames, &mut keepalive).await {
                Some(Some(f)) => {
                    let mut buf = Vec::with_capacity(f.data.len() + 4);
                    let mut append = |Frame { data, .. }: Frame| {
                        if !first {
                            buf.extend_from_slice(b",\r\n");
                        }
                        first = false;
                        buf.extend_from_slice(&data);
                        data.len()
                    };
                    append(f);
                    let ended = drain_ready(&mut frames, &mut append);
                    yield Ok::<_, Infallible>(Bytes::from(buf));
                    if ended {
                        break;
                    }
                }
                Some(None) => break,
                None => yield Ok(Bytes::from_static(b"\n")),
            }
            keepalive.as_mut().reset(tokio::time::Instant::now() + KEEPALIVE);
        }
        yield Ok(Bytes::from_static(b"]"));
    })
}

// ------------------------------------------------------------------------- ui

const FAVICON: &[u8] = include_bytes!("../ui/favicon.ico");

async fn ui_index(headers: HeaderMap) -> Response {
    assets::serve("/", &headers, None)
}

// `?v=` names the version the index linked to; see assets.rs.
async fn ui_asset(
    Path(file): Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    headers: HeaderMap,
) -> Response {
    assets::serve(&file, &headers, assets::version(query.as_deref()).as_deref())
}

// Self-hosted fonts (latin subset, SIL OFL 1.1; licences in ui/fonts). Their names
// change with their contents, so they can be cached for a long time.
const FONTS: &[(&str, &[u8])] = &[
    ("ibm-plex-sans.woff2", include_bytes!("../ui/fonts/ibm-plex-sans.woff2")),
    ("ibm-plex-sans-condensed-500.woff2", include_bytes!("../ui/fonts/ibm-plex-sans-condensed-500.woff2")),
    ("ibm-plex-sans-condensed-600.woff2", include_bytes!("../ui/fonts/ibm-plex-sans-condensed-600.woff2")),
    ("dm-mono-400.woff2", include_bytes!("../ui/fonts/dm-mono-400.woff2")),
    ("dm-mono-500.woff2", include_bytes!("../ui/fonts/dm-mono-500.woff2")),
];

async fn ui_font(Path(file): Path<String>) -> Response {
    match FONTS.iter().find(|(name, _)| *name == file) {
        Some((_, body)) => (
            [(header::CONTENT_TYPE, "font/woff2"), (header::CACHE_CONTROL, "public, max-age=31536000, immutable")],
            *body,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

// Installing the dashboard as an app: the manifest, its icons, and the service worker,
// served from the root so its scope covers the dashboard at `/`.
const ICONS: &[(&str, &[u8])] = &[
    ("icon-192.png", include_bytes!("../ui/icons/icon-192.png")),
    ("icon-512.png", include_bytes!("../ui/icons/icon-512.png")),
    ("maskable-512.png", include_bytes!("../ui/icons/maskable-512.png")),
    ("apple-touch-icon.png", include_bytes!("../ui/icons/apple-touch-icon.png")),
];

async fn manifest(headers: HeaderMap) -> Response {
    assets::serve("manifest.webmanifest", &headers, None)
}

async fn service_worker(headers: HeaderMap) -> Response {
    assets::serve("sw.js", &headers, None)
}

async fn ui_icon(Path(file): Path<String>) -> Response {
    match ICONS.iter().find(|(name, _)| *name == file) {
        Some((_, body)) => {
            ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "public, max-age=86400")], *body)
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn favicon() -> Response {
    ([(header::CONTENT_TYPE, "image/x-icon"), (header::CACHE_CONTROL, "public, max-age=86400")], FAVICON)
        .into_response()
}

#[cfg(test)]
#[path = "server/usage_me_tests.rs"]
mod usage_me_tests;

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn serves_the_installable_app() {
        let cfg = crate::config::Config { auth_dir: "/nonexistent".into(), ..Default::default() };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        for (path, ctype) in [
            ("/manifest.webmanifest", "application/manifest+json"),
            ("/sw.js", "text/javascript; charset=utf-8"),
            ("/ui/icons/icon-192.png", "image/png"),
            ("/ui/icons/maskable-512.png", "image/png"),
            ("/ui/icons/apple-touch-icon.png", "image/png"),
        ] {
            let resp = router(app.clone()).oneshot(Request::get(path).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(resp.headers()[header::CONTENT_TYPE], ctype, "{path}");
        }
        let missing = router(app.clone()).oneshot(Request::get("/ui/icons/nope.png").body(Body::empty()).unwrap());
        assert_eq!(missing.await.unwrap().status(), StatusCode::NOT_FOUND);

        // Every icon the manifest names is served.
        let resp = router(app.clone()).oneshot(Request::get("/manifest.webmanifest").body(Body::empty()).unwrap());
        let manifest: Value =
            serde_json::from_slice(&to_bytes(resp.await.unwrap().into_body(), 1 << 16).await.unwrap()).unwrap();
        assert_eq!(manifest["scope"], "/");
        for icon in manifest["icons"].as_array().unwrap() {
            let src = icon["src"].as_str().unwrap();
            let resp = router(app.clone()).oneshot(Request::get(src).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{src}");
        }
    }

    #[tokio::test]
    async fn a_key_in_the_form_claude_code_reads_as_a_gateways_is_the_same_key() {
        use base64::Engine;
        // What Claude Code looks for: three parts, the second a JSON object whose `aud` is
        // `claude-gateway`. The key takes the third part's place.
        let parts: Vec<&str> = GATEWAY_KEY_PREFIX.split('.').collect();
        let decode = |part: &str| -> Value {
            serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
        };
        assert_eq!(parts.len(), 3);
        assert_eq!(decode(parts[0]), json!({"alg": "none", "typ": "JWT"}));
        assert_eq!(decode(parts[1]), json!({"aud": "claude-gateway"}));
        assert_eq!(parts[2], "");
        // The dashboard offers a key behind this same prefix.
        assert!(include_str!("../ui/app.js").contains(&format!("const GATEWAY_KEY = '{GATEWAY_KEY_PREFIX}';")));

        // However it is sent, the key behind the prefix is the one that counts: its
        // client, limits and sessions are found by it.
        let gateway = |key: &str| format!("{GATEWAY_KEY_PREFIX}{key}");
        let sent = |name: &str, value: String| {
            provided_key(&Request::get("/v1/models").header(name, value).body(Body::empty()).unwrap())
        };
        assert_eq!(sent("authorization", format!("Bearer {}", gateway("fbx_laptop"))).as_deref(), Some("fbx_laptop"));
        assert_eq!(sent("x-api-key", gateway("fbx_laptop")).as_deref(), Some("fbx_laptop"));
        assert_eq!(sent("authorization", "Bearer fbx_laptop".into()).as_deref(), Some("fbx_laptop"));
        let query = format!("/v1/models?key={}", gateway("fbx_laptop"));
        assert_eq!(provided_key(&Request::get(query).body(Body::empty()).unwrap()).as_deref(), Some("fbx_laptop"));

        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            api_keys: vec!["shared-key".into()],
            named_clients: vec![crate::config::NamedClient {
                id: "laptop".into(),
                label: "Laptop".into(),
                key: "fbx_laptop".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let status = async |path: &str, key: String| {
            let request = Request::get(path).header("authorization", format!("Bearer {key}"));
            router(app.clone()).oneshot(request.body(Body::empty()).unwrap()).await.unwrap().status()
        };
        for path in ["/v1/models", "/v1/fusebox/status"] {
            for key in ["fbx_laptop", "shared-key"] {
                assert_eq!(status(path, key.into()).await, StatusCode::OK, "{path} {key}");
                assert_eq!(status(path, gateway(key)).await, StatusCode::OK, "{path} {key} as a gateway's");
            }
            // The form opens nothing by itself, and a collector's key stays ingestion-only.
            for key in ["", "fbx_other", "fbxc_collector"] {
                assert_eq!(status(path, gateway(key)).await, StatusCode::UNAUTHORIZED, "{path} {key:?}");
            }
        }
    }

    #[tokio::test]
    async fn browser_apps_may_send_a_bearer_key_to_the_proxy_routes_only() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            api_keys: vec!["client-key".into()],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let preflight = |path: &str| {
            Request::builder()
                .method("OPTIONS")
                .uri(path)
                .header(header::ORIGIN, "https://app.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization,content-type,x-stainless-os")
                .body(Body::empty())
                .unwrap()
        };
        for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
            let resp = router(app.clone()).oneshot(preflight(path)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            let h = resp.headers();
            assert_eq!(h[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*", "{path}");
            assert_eq!(h[header::ACCESS_CONTROL_ALLOW_HEADERS], "authorization,content-type,x-stainless-os", "{path}");
            assert_eq!(h[header::ACCESS_CONTROL_ALLOW_METHODS], "*", "{path}");
            assert!(!h.contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS), "{path}");
        }
        // The answer itself still exposes every header, and is still authenticated.
        let request = Request::get("/v1/models").header(header::ORIGIN, "https://app.example");
        let resp = router(app.clone()).oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS], "*");
        assert!(!resp.headers().contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS));

        // The management API, the dashboard and metrics get no CORS headers at all.
        for path in ["/api/accounts", "/api/config", "/", "/metrics"] {
            let resp = router(app.clone()).oneshot(preflight(path)).await.unwrap();
            let cors = resp.headers().keys().filter(|k| k.as_str().starts_with("access-control-")).count();
            assert_eq!(cors, 0, "{path}: {:?}", resp.headers());
            let request = Request::get(path).header(header::ORIGIN, "https://app.example");
            let resp = router(app.clone()).oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
            let cors = resp.headers().keys().filter(|k| k.as_str().starts_with("access-control-")).count();
            assert_eq!(cors, 0, "{path}: {:?}", resp.headers());
        }
    }
}
