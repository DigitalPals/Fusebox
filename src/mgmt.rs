//! Management API used by the dashboard, plus OAuth login orchestration.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use axum::Json;
use axum::Router;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[cfg(test)]
use crate::accounts::write_oauth_file;
use crate::accounts::{Credential, Only, Provider, set_file_disabled, write_sign_in_file};
use crate::config::{Config, ModelAlias};
use crate::oauth;
use crate::state::App;

#[derive(Clone, Serialize)]
pub struct Login {
    pub provider: Provider,
    pub status: &'static str,
    pub message: Option<String>,
    pub url: String,
    pub callback: bool,
    /// "redirect" (browser OAuth) or "device" (enter `user_code` at `url`).
    pub kind: &'static str,
    pub user_code: Option<String>,
    #[serde(skip)]
    pub verifier: String,
    #[serde(skip)]
    pub created: Instant,
    #[serde(skip)]
    pub exchanging: bool,
}

static CLAUDE_CB: AtomicBool = AtomicBool::new(false);
static CODEX_CB: AtomicBool = AtomicBool::new(false);
static ANTIGRAVITY_CB: AtomicBool = AtomicBool::new(false);

fn remember(app: &Arc<App>, state: &str, login: &Login) {
    let mut logins = app.logins.lock();
    logins.retain(|_, l| l.created.elapsed() < Duration::from_secs(1800));
    logins.insert(state.to_string(), login.clone());
}

fn settle(app: &Arc<App>, state: &str, result: &Result<String>) {
    if let Some(l) = app.logins.lock().get_mut(state) {
        l.exchanging = false;
        match result {
            Ok(label) => {
                l.status = "done";
                l.message = Some(label.clone());
            }
            Err(e) if l.status != "done" => {
                l.status = "error";
                l.message = Some(format!("{e:#}"));
            }
            Err(_) => {}
        }
    }
    app.broadcast("login", json!({ "state": state }));
}

pub async fn start_login(app: &Arc<App>, provider: Provider) -> Result<(String, Login)> {
    let state = oauth::random_state(provider);
    match provider {
        Provider::Claude | Provider::Codex | Provider::Antigravity => {
            let pkce = oauth::pkce();
            let url = oauth::auth_url(provider, &state, &pkce);
            let callback = ensure_callback_server(app, provider).await;
            let login = Login {
                provider,
                status: "pending",
                message: None,
                url,
                callback,
                kind: "redirect",
                user_code: None,
                verifier: pkce.verifier,
                created: Instant::now(),
                exchanging: false,
            };
            remember(app, &state, &login);
            Ok((state, login))
        }
        Provider::Kimi | Provider::Xai | Provider::Meta => {
            let dev = crate::device::start(app, provider).await?;
            let login = Login {
                provider,
                status: "pending",
                message: None,
                url: dev.verification_uri.clone(),
                callback: true,
                kind: "device",
                user_code: Some(dev.user_code.clone()),
                verifier: String::new(),
                created: Instant::now(),
                exchanging: false,
            };
            remember(app, &state, &login);
            let (app2, state2) = (app.clone(), state.clone());
            tokio::spawn(async move {
                let result = async {
                    let signed = crate::device::wait(&app2, provider, &dev).await?;
                    save_signed(&app2, provider, signed).await
                }
                .await;
                settle(&app2, &state2, &result);
            });
            Ok((state, login))
        }
        Provider::Devin => {
            // Devin accepts any localhost redirect, so use a fresh port per login.
            let pkce = oauth::pkce();
            let (callback, redirect) = match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
                Ok(listener) => {
                    let port = listener.local_addr()?.port();
                    serve_callback(app, listener, "/callback", provider, None);
                    (true, format!("http://127.0.0.1:{port}/callback"))
                }
                Err(_) => (false, String::new()),
            };
            let login = Login {
                provider,
                status: "pending",
                message: None,
                url: crate::devin::auth_url(&redirect, &state, &pkce.challenge),
                callback,
                kind: "redirect",
                user_code: None,
                verifier: pkce.verifier,
                created: Instant::now(),
                exchanging: false,
            };
            remember(app, &state, &login);
            Ok((state, login))
        }
        Provider::Vertex => Err(anyhow!("Vertex uses a service account key: import the JSON instead")),
        Provider::Gemini | Provider::Compat => Err(anyhow!("{} uses API keys", provider.as_str())),
    }
}

/// Where a new sign-in is saved: `name`, unless Fusebox already has this account in a
/// file named otherwise (older releases used other names). That file is then signed in
/// again, so the account keeps its ID, selections and settings, and no stale copy is left
/// retrying a revoked refresh token. When `name` holds another account (`a+b@x` and
/// `a_b@x` share a file name, as do one email's ChatGPT workspaces), the sign-in gets a
/// name of its own, `<stem>-<8 hex of its identity>.json`, rather than overwriting it.
fn sign_in_path(app: &App, provider: Provider, cred: &crate::accounts::OAuth, name: &str) -> std::path::PathBuf {
    let fresh = app.cfg().auth_dir().join(name);
    let exact = Credential::OAuth(cred.clone()).identity(provider);
    // Older Claude files can lack the account UUID; one email is one Claude account.
    let by_email = (provider == Provider::Claude && cred.email.is_some())
        .then(|| Credential::OAuth(crate::accounts::OAuth { account_id: None, ..cred.clone() }).identity(provider));
    let mut same: Vec<_> = app
        .pool
        .all()
        .iter()
        .filter(|a| a.provider == provider && matches!(&*a.cred.read(), Credential::OAuth(_)))
        .filter(|a| {
            let identity = a.cred.read().identity(provider);
            identity == exact || by_email.as_ref() == Some(&identity)
        })
        .filter_map(|a| a.path.clone())
        .collect();
    same.sort();
    if !same.is_empty() && !same.contains(&fresh) {
        return same.swap_remove(0);
    }
    // Whether another account holds a file name: the file says, or while it can't be
    // read, the account loaded from it.
    let taken = |path: &std::path::Path| {
        let holder =
            crate::accounts::read_oauth_file(path).map(|(p, o, _, _)| (p, Credential::OAuth(o))).or_else(|| {
                let held = app.pool.all().into_iter().find(|a| a.path.as_deref() == Some(path))?;
                let cred = held.cred.read().clone();
                Some((held.provider, cred))
            });
        holder.is_some_and(|(p, c)| {
            let same_claude_email = matches!(&c, Credential::OAuth(o) if p == Provider::Claude
                && provider == Provider::Claude
                && o.email.as_deref().zip(cred.email.as_deref()).is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)));
            c.identity(p) != exact && !same_claude_email
        })
    };
    if !taken(&fresh) {
        return fresh;
    }
    // The suffix grows in the unlikely case that its shorter form is someone else's too.
    let stem = name.strip_suffix(".json").unwrap_or(name);
    let named = |len: usize| app.cfg().auth_dir().join(format!("{stem}-{}.json", &exact[..len]));
    [8, 16].into_iter().map(named).find(|path| !taken(path)).unwrap_or_else(|| named(exact.len()))
}

/// One sign-in is saved at a time, so two can't pick the same free file name.
static SIGN_IN_SAVES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Saves a sign-in and, when it signs an existing account in again, makes it that
/// account's credential at once. Waiting out a refresh of the old tokens first keeps the
/// reload from taking the new ones for an older copy, and the old sign-in's error ends.
async fn save_sign_in(
    app: &Arc<App>,
    provider: Provider,
    cred: &crate::accounts::OAuth,
    name: &str,
    extra: &[(&str, Value)],
) -> Result<std::path::PathBuf> {
    let _one_at_a_time = SIGN_IN_SAVES.lock().await;
    // Google bans proxied Antigravity use: a sign-in to the Google account of a watch-only
    // account is refused even when it would land in another file, which would make a second
    // copy that serves requests.
    if provider == Provider::Antigravity && crate::accounts::watches_google_account(&app.cfg().auth_dir(), cred) {
        return Err(std::io::Error::other(crate::accounts::WATCH_ONLY_SIGN_IN).into());
    }
    let path = sign_in_path(app, provider, cred, name);
    let existing = app.pool.all().into_iter().find(|a| a.path.as_deref() == Some(path.as_path()));
    let guard = match &existing {
        Some(a) => Some(a.refresh_lock.clone().lock_owned().await),
        None => None,
    };
    // Deferred saves can retry without the refresh lock. Keep one writer from
    // replacing the new grant with the old grant's tokens, or sharing its temp file.
    let mut pending = existing.as_ref().map(|a| a.pending_oauth_save.lock());
    write_sign_in_file(&path, provider, cred, extra)?;
    if let Some(a) = &existing
        && let Some((_, saved, _, _)) = crate::accounts::read_oauth_file(&path)
        && Credential::OAuth(saved.clone()).identity(provider) == a.cred.read().identity(provider)
    {
        // A refresh save still pending holds the old grant's tokens.
        if let Some(save) = pending.as_deref_mut() {
            *save = None;
        }
        *a.cred.write() = Credential::OAuth(saved);
        let mut st = a.state.lock();
        // Signing in again is the owner's answer to Google's hold too. (A watch-only
        // account never gets here: its sign-in is refused above.)
        st.end_google_hold();
        if st
            .last_error(chrono::Utc::now())
            .is_some_and(|e| crate::push::signin_error(e) || crate::oauth::refresh_failure(e))
        {
            st.clear_error();
        }
    }
    drop(pending);
    drop(guard);
    app.reload_accounts();
    Ok(path)
}

/// Reads a new sign-in's usage and plan at once, as the account's quota refresh does,
/// so its meters fill in without waiting for the next poll round (up to a minute).
fn read_signed_in(app: &Arc<App>, path: &std::path::Path) {
    let Some(acct) = app.pool.all().into_iter().find(|a| a.path.as_deref() == Some(path)) else { return };
    if !matches!(acct.provider, Provider::Codex | Provider::Claude | Provider::Meta) || !acct.is_oauth() {
        return;
    }
    let app = app.clone();
    tokio::spawn(async move {
        if oauth::ensure_fresh(&app, &acct, chrono::Duration::minutes(5), false).await.is_err() {
            return;
        }
        acct.state.lock().quota_epoch += 1;
        if let Err(e) = crate::quota::poll(&app, &acct).await {
            tracing::debug!(account = %acct.label, "quota check after sign-in failed: {e:#}");
        }
        if let Err(e) = crate::quota::poll_plan(&app, &acct).await {
            tracing::debug!(account = %acct.label, "plan check after sign-in failed: {e:#}");
        }
        app.broadcast("accounts", Value::Null);
    });
}

async fn save_signed(app: &Arc<App>, provider: Provider, s: crate::device::Signed) -> Result<String> {
    let path = save_sign_in(app, provider, &s.oauth, &s.file, &s.extra).await?;
    read_signed_in(app, &path);
    Ok(s.oauth.email.unwrap_or(s.file))
}

/// Listens on the fixed OAuth redirect port while logins are pending.
async fn ensure_callback_server(app: &Arc<App>, provider: Provider) -> bool {
    let (flag, port, path) = match provider {
        Provider::Claude => (&CLAUDE_CB, oauth::claude::PORT, "/callback"),
        Provider::Antigravity => (&ANTIGRAVITY_CB, crate::antigravity::PORT, "/oauth-callback"),
        _ => (&CODEX_CB, oauth::codex::PORT, "/auth/callback"),
    };
    if flag.load(Ordering::SeqCst) {
        return true;
    }
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(
                "cannot listen on localhost:{port} for the OAuth callback ({e}); paste the redirect URL instead"
            );
            return false;
        }
    };
    flag.store(true, Ordering::SeqCst);
    serve_callback(app, listener, path, provider, Some(flag));
    true
}

/// Serves the OAuth redirect on `listener` until no login for `provider` is pending.
fn serve_callback(
    app: &Arc<App>,
    listener: tokio::net::TcpListener,
    path: &'static str,
    provider: Provider,
    flag: Option<&'static AtomicBool>,
) {
    let router = Router::new().route(path, get(callback)).with_state(app.clone());
    let app2 = app.clone();
    tokio::spawn(async move {
        let shutdown = async move {
            // Stay up while a login for this provider is pending (max 15 minutes).
            let started = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let pending = app2.logins.lock().values().any(|l| l.provider == provider && l.status == "pending");
                if !pending || started.elapsed() > Duration::from_secs(900) {
                    break;
                }
            }
        };
        let _ = axum::serve(listener, router).with_graceful_shutdown(shutdown).await;
        if let Some(f) = flag {
            f.store(false, Ordering::SeqCst);
        }
    });
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

async fn callback(State(app): State<Arc<App>>, Query(q): Query<CallbackQuery>) -> Html<String> {
    let result = match (q.code, q.state, q.error) {
        (_, _, Some(e)) => Err(q.error_description.unwrap_or(e)),
        (Some(code), Some(state), _) => complete_login(&app, &state, &code).await.map_err(|e| format!("{e:#}")),
        _ => Err("missing code or state".to_string()),
    };
    let (title, body, dot) = match result {
        Ok(label) => (
            "Signed in",
            format!(
                "Connected <b style=\"color:#f2efe8;font-weight:500\">{}</b>. You can close this tab.",
                html_escape(&label)
            ),
            "#4ade80",
        ),
        Err(e) => ("Sign-in failed", html_escape(&e), "#fb7185"),
    };
    // Served from the OAuth callback port, so the page carries its own styles and no assets.
    Html(format!(
        r##"<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><meta name="color-scheme" content="dark"><meta name="theme-color" content="#0b0b0a"><title>{title} · Fusebox</title>
<body style="margin:0;min-height:100vh;display:grid;place-items:center;background:#0b0b0a;color:#f2efe8;font:14px/1.45 'IBM Plex Sans',system-ui,-apple-system,sans-serif">
<main style="box-sizing:border-box;width:min(420px,calc(100% - 32px));padding:22px 24px 24px;background:#121210;border:1px solid #24231f;border-radius:8px">
<div style="font:600 11px/1 'IBM Plex Sans Condensed','IBM Plex Sans',system-ui,sans-serif;letter-spacing:.12em;text-transform:uppercase;color:#857f74">Fusebox</div>
<h1 style="display:flex;align-items:center;gap:10px;font-size:17px;font-weight:600;margin:14px 0 6px"><span style="width:8px;height:8px;border-radius:50%;background:{dot}"></span>{title}</h1>
<p style="color:#b4afa4;margin:0;font-size:13px">{body}</p></main></body>"##
    ))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

struct ExchangeGuard {
    app: Arc<App>,
    state: String,
    armed: bool,
}

impl Drop for ExchangeGuard {
    fn drop(&mut self) {
        if self.armed
            && let Some(l) = self.app.logins.lock().get_mut(&self.state)
        {
            l.exchanging = false;
        }
    }
}

pub async fn complete_login(app: &Arc<App>, state: &str, code: &str) -> Result<String> {
    let (provider, verifier) = {
        let mut logins = app.logins.lock();
        let l = logins.get_mut(state).ok_or_else(|| anyhow!("unknown or expired login, start again"))?;
        if l.exchanging {
            return Err(anyhow!("this login is already being completed"));
        }
        if l.status != "pending" {
            return Err(anyhow!("this login was already completed"));
        }
        if l.kind == "device" {
            return Err(anyhow!("approve the code in your browser; there is nothing to paste"));
        }
        l.exchanging = true;
        (l.provider, l.verifier.clone())
    };
    // Clear `exchanging` if the request is dropped or cancelled mid-exchange so the user can retry.
    let mut guard = ExchangeGuard { app: app.clone(), state: state.to_string(), armed: true };
    let result = async {
        if provider == Provider::Devin {
            let signed = crate::devin::complete_login(app, code.trim(), &verifier).await?;
            return save_signed(app, provider, signed).await;
        }
        let (cred, name, extra) = oauth::exchange(app, provider, code.trim(), state, &verifier).await?;
        let path = save_sign_in(app, provider, &cred, &name, &extra).await?;
        read_signed_in(app, &path);
        Ok::<_, anyhow::Error>(cred.email.unwrap_or(name))
    }
    .await;
    guard.armed = false;
    settle(app, state, &result);
    result
}

/// Accepts a pasted redirect URL, a `code#state` string or a bare code.
pub fn parse_pasted(input: &str) -> (String, Option<String>) {
    let input = input.trim();
    if let Some(q) = input.split_once('?').map(|(_, q)| q).filter(|q| q.contains("code=")) {
        let mut code = String::new();
        let mut state = None;
        for (k, v) in url::form_urlencoded::parse(q.split('#').next().unwrap_or(q).as_bytes()) {
            match k.as_ref() {
                "code" => code = v.into_owned(),
                "state" => state = Some(v.into_owned()),
                _ => {}
            }
        }
        return (code, state);
    }
    (input.to_string(), None)
}

// ---------------------------------------------------------------------- router

pub fn router(app: Arc<App>) -> Router<Arc<App>> {
    Router::new()
        .merge(crate::usage::api::router())
        .merge(crate::push::router())
        .route("/overview", get(overview))
        .route("/accounts", get(accounts))
        .route("/accounts/{id}", delete(delete_account))
        .route("/accounts/{id}/toggle", post(toggle_account))
        .route("/accounts/{id}/refresh", post(refresh_account))
        .route("/accounts/{id}/reset", post(reset_account))
        .route("/accounts/{id}/error/clear", post(clear_account_error))
        .route("/accounts/{id}/banked-resets", get(banked_resets).post(apply_banked_reset))
        .route("/accounts/{id}/quota/refresh", post(refresh_quota))
        .route("/accounts/{id}/window-starter", post(start_window))
        .route("/accounts/{id}/activity", get(account_activity))
        .route("/accounts/{id}/test", post(test_account))
        .route("/accounts/{id}/priority", post(set_priority))
        .route("/accounts/{id}/billing", post(set_billing))
        .route("/accounts/{id}/watch", post(crate::watch::link))
        .route("/accounts/{id}/watch/read", post(crate::watch::read))
        .route("/usage/collectors/{id}/watch-account", post(crate::watch::create))
        .route("/clients/usage", get(client_usage))
        .route("/client-identities", get(client_identities))
        .route("/client-identities/reset", post(reset_client_identities))
        .route("/playground", post(crate::server::playground))
        // A pasted request may be as large as one a client sends.
        .route(
            "/inspect",
            post(crate::inspect::inspect).layer(axum::extract::DefaultBodyLimit::max(crate::admission::MAX_BODY_SIZE)),
        )
        .route("/routes", get(routes))
        .route("/keys", post(add_key))
        .route("/vertex", post(import_vertex))
        .route("/requests", get(requests))
        .route("/faults", get(faults))
        .route("/models", get(models))
        .route("/models/added", post(add_model).delete(remove_model))
        .route("/models/check", post(check_models))
        .route("/config", get(get_config).put(put_config))
        .route("/config/settings", get(get_settings).patch(patch_settings))
        .route("/login/{target}", post(login_start).get(login_status))
        .route("/login/{target}/code", post(login_code))
        .route("/live", get(live))
        .layer(middleware::from_fn_with_state(app, auth))
}

async fn client_identities() -> Json<Value> {
    Json(crate::clients::snapshot())
}

async fn reset_client_identities(State(app): State<Arc<App>>) -> Json<Value> {
    crate::clients::reset();
    app.models.save_clients();
    app.broadcast("client-identities", Value::Null);
    Json(crate::clients::snapshot())
}

pub(crate) async fn auth(
    State(app): State<Arc<App>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let cfg = app.cfg();
    let collector_key =
        req.headers().get("authorization").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("Bearer fbxc_"))
            || req.uri().query().is_some_and(|q| {
                url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| k == "key" && v.starts_with("fbxc_"))
            });
    if collector_key {
        return err(StatusCode::UNAUTHORIZED, "collector credentials are ingestion-only");
    }
    let key = cfg.management_key.clone();
    let loopback = addr.ip().to_canonical().is_loopback();
    let local = loopback && !proxied(req.headers());
    if key.is_empty() {
        if local {
            if let Some(problem) = foreign_page(&req) {
                return err(StatusCode::FORBIDDEN, problem);
            }
            return next.run(req).await;
        }
        return err(
            StatusCode::FORBIDDEN,
            if loopback {
                "requests through a proxy (tailscale serve, nginx, Caddy) need management-key"
            } else {
                "the dashboard is only reachable from localhost until you set management-key"
            },
        );
    }
    if cfg.management_allow_remote == Some(false) && !local {
        return err(StatusCode::FORBIDDEN, "remote management is off (allow-remote: false)");
    }
    let bearer = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(String::from);
    let query = req
        .uri()
        .query()
        .and_then(|q| url::form_urlencoded::parse(q.as_bytes()).find(|(k, _)| k == "key").map(|(_, v)| v.into_owned()));
    // Each client has its own count, also behind a proxy that names it: one machine's wrong
    // keys must not lock everyone else out.
    let ip = req.extensions().get::<crate::source::Source>().map_or_else(|| addr.ip().to_canonical(), |s| s.ip);
    if let Some(wait) = app.key_guesses.blocked(ip) {
        let mut resp = err(StatusCode::TOO_MANY_REQUESTS, format!("too many wrong keys; try again in {wait}s"));
        resp.headers_mut().insert("retry-after", wait.into());
        return resp;
    }
    let provided = bearer.or(query);
    if provided.as_deref().is_some_and(|k| management_key_matches(k, &key)) {
        app.key_guesses.forget(ip);
        return next.run(req).await;
    }
    // A missing key is a dashboard that hasn't asked for one yet, not a guess.
    if provided.as_deref().is_some_and(|k| !k.is_empty()) {
        app.key_guesses.wrong(ip);
    }
    err(StatusCode::UNAUTHORIZED, "management key required")
}

/// Wrong management keys per address. After five, the address is locked out, for twice
/// as long with each further wrong key: from 30 seconds up to 15 minutes.
#[derive(Default)]
pub struct Guesses(parking_lot::Mutex<Option<std::collections::HashMap<std::net::IpAddr, (u32, Instant)>>>);

impl Guesses {
    const FREE: u32 = 5;

    fn blocked(&self, ip: std::net::IpAddr) -> Option<u64> {
        let map = self.0.lock();
        let (count, at) = *map.as_ref()?.get(&ip)?;
        let lock = Self::lockout(count)?;
        let left = lock.saturating_sub(at.elapsed());
        (!left.is_zero()).then(|| left.as_secs().max(1))
    }

    fn lockout(count: u32) -> Option<Duration> {
        let over = count.checked_sub(Self::FREE)?;
        Some(Duration::from_secs(30u64.saturating_mul(1 << over.min(5)).min(900)))
    }

    fn wrong(&self, ip: std::net::IpAddr) {
        let mut map = self.0.lock();
        let map = map.get_or_insert_with(Default::default);
        // Forget addresses that have been quiet for an hour, so the map stays small.
        map.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(3600));
        let entry = map.entry(ip).or_insert((0, Instant::now()));
        *entry = (entry.0 + 1, Instant::now());
        if entry.0 > Self::FREE {
            tracing::warn!(address = %ip, attempts = entry.0, "wrong management keys; address locked out for a while");
        }
    }

    fn forget(&self, ip: std::net::IpAddr) {
        if let Some(map) = self.0.lock().as_mut() {
            map.remove(&ip);
        }
    }
}

/// Fusebox trusts this machine's own address where no key is set (the dashboard, a proxy
/// without client keys). A web page must not borrow that trust: one on another site can
/// send requests here, and one whose name now points at 127.0.0.1 (DNS rebinding) is
/// treated by the browser as same-origin. Browsers name both: the page's host is in
/// `Host` or `Origin`. Local tools and pages on this machine are unaffected.
pub(crate) fn foreign_page(req: &Request) -> Option<&'static str> {
    let host = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()));
    // A page rebound to 127.0.0.1 connects directly. Through a reverse proxy (tailscale
    // serve, say), the host is the proxy's own name, so only the page's origin counts.
    if !proxied(req.headers()) && host.is_some_and(|h| !loopback_host(h)) {
        return Some("open Fusebox at http://127.0.0.1 or http://localhost, or set a key to reach it by another name");
    }
    let origin = req.headers().get(axum::http::header::ORIGIN).and_then(|v| v.to_str().ok());
    if let Some(origin) = origin
        && url::Url::parse(origin).ok().and_then(|u| u.host_str().map(loopback_host)) != Some(true)
    {
        return Some("web pages on other sites can't use Fusebox without a key");
    }
    None
}

/// `localhost`, `*.localhost`, `127.x.x.x` or `[::1]`, with or without a port.
pub(crate) fn loopback_host(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default().to_string()
    } else {
        host.rsplit_once(':')
            .filter(|(_, port)| port.parse::<u16>().is_ok())
            .map_or(host.as_str(), |(h, _)| h)
            .to_string()
    };
    name == "localhost"
        || name.ends_with(".localhost")
        || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// A reverse proxy on the same host (tailscale serve, nginx, Caddy) connects from
/// loopback, but its forwarding headers show the request came from somewhere else.
/// Proxies that forward raw TCP add nothing, so behind those only a key protects.
fn proxied(headers: &axum::http::HeaderMap) -> bool {
    ["forwarded", "x-forwarded-for", "x-real-ip", "tailscale-user-login"].iter().any(|h| headers.contains_key(*h))
}

/// Plain keys compare in constant time; bcrypt hashes (CLIProxyAPI hashes
/// `secret-key` on first start) are verified once per key and remembered.
fn management_key_matches(provided: &str, configured: &str) -> bool {
    use sha2::{Digest, Sha256};
    static VERIFIED: parking_lot::Mutex<Vec<[u8; 32]>> = parking_lot::Mutex::new(Vec::new());
    if !["$2a$", "$2b$", "$2y$"].iter().any(|p| configured.starts_with(p)) {
        return constant_eq(provided, configured);
    }
    let id: [u8; 32] = Sha256::digest(format!("{configured}\0{provided}").as_bytes()).into();
    if VERIFIED.lock().contains(&id) {
        return true;
    }
    let ok = bcrypt::verify(provided, configured).unwrap_or(false);
    if ok {
        VERIFIED.lock().push(id);
    }
    ok
}

pub fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

fn ok() -> Response {
    Json(json!({ "ok": true })).into_response()
}

async fn overview(State(app): State<Arc<App>>) -> Json<Value> {
    let cfg = app.cfg();
    // Watch-only accounts never route inference and do not count toward pool totals.
    let accounts: Vec<_> = app.pool.all().into_iter().filter(|a| a.watch.is_none()).collect();
    let (mut active, mut cooling, mut disabled, mut signin) = (0, 0, 0, 0);
    let mut providers = std::collections::BTreeMap::<&str, usize>::new();
    for a in &accounts {
        *providers.entry(a.provider.as_str()).or_default() += 1;
        let held = a.held_out();
        // Google's hold isn't a sign-in to redo: the account sits out like a paused one.
        let google = a.google_hold().is_some();
        let st = a.state.lock();
        if st.disabled {
            disabled += 1;
        } else if google {
            cooling += 1;
        } else if held {
            // Out of rotation until a sign-in.
            signin += 1;
        } else if st.quota_refreshing
            || st.cooldowns.get("*").is_some_and(|t| *t > chrono::Utc::now())
            || st.quota_cooldowns.get("*").is_some_and(|t| *t > chrono::Utc::now())
            || st.quota.exhausted_until("").is_some()
            || st.quota.exhausted("")
        {
            cooling += 1;
        } else {
            active += 1;
        }
    }
    let host = if cfg.host == "0.0.0.0" || cfg.host.is_empty() { "127.0.0.1".to_string() } else { cfg.host.clone() };
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "started_at": app.started.to_rfc3339(),
        "uptime_secs": (chrono::Utc::now() - app.started).num_seconds(),
        "base_url": format!("http://{host}:{}", cfg.port),
        "client_keys": cfg.api_keys,
        // With named clients and no shared key, clients still need a key: their own.
        "named_clients": cfg.named_clients.len(),
        // Clients config.yaml names but whose keys can't be used: with no other key, every
        // request is refused (never open).
        "skipped_clients": cfg.skipped_clients.len(),
        "routing": cfg.routing,
        "banked_resets": cfg.banked_resets,
        "banked_reset_policy": cfg.banked_reset_policy,
        "window_starter": cfg.window_starter,
        "session_affinity": cfg.session_affinity,
        "request_retry": cfg.request_retry.max(1),
        "management_key": !cfg.management_key.is_empty(),
        "totals": *app.stats.totals.lock(),
        "active": app.stats.active.load(Ordering::Relaxed),
        "series": app.stats.series(),
        "accounts": { "total": accounts.len(), "active": active, "cooling": cooling, "disabled": disabled, "signin": signin, "providers": providers },
        // Each provider's subscriptions together, per window, as the pace faults see them.
        // Older iOS and Android builds still draw them.
        "pools": crate::push::current_pools(&app),
        "models": app.pool.models().len(),
        "config_path": app.cfg_path.display().to_string(),
        "auth_dir": cfg.auth_dir().display().to_string(),
    }))
}

async fn accounts(State(app): State<Arc<App>>) -> Json<Value> {
    let cfg = app.cfg();
    let all = app.pool.all();
    // Enabled subscriptions per provider: "prioritized" only means something beside another.
    let mut enabled = std::collections::HashMap::<crate::accounts::Provider, usize>::new();
    for a in &all {
        if !a.state.lock().disabled {
            *enabled.entry(a.provider).or_default() += 1;
        }
    }
    Json(Value::Array(
        all.iter()
            .map(|a| {
                let mut snapshot = a.snapshot();
                let shared = enabled.get(&a.provider).copied().unwrap_or(0) > 1;
                snapshot["banked_reset_plan"] =
                    serde_json::to_value(crate::banked_resets::plan(a, &cfg, shared)).unwrap_or_default();
                // No request goes to a watch-only account: its quota has no one to split by.
                snapshot["quota_attribution"] = match a.watch {
                    Some(_) => Value::Null,
                    None => attribution_json(&a.state.lock().attribution, &cfg),
                };
                snapshot["window_starter_supported"] = json!(a.watch.is_none() && crate::window_starter::supported(a));
                snapshot["window_starter_selected"] = json!(cfg.window_starter.selected(a));
                snapshot
            })
            .collect(),
    ))
}

/// A client key as people know it: the named client's label, the program, or neither.
pub fn client_label(cfg: &Config, key: &str) -> String {
    if key == "system:window-starter" {
        return "Window starter".into();
    }
    let name = |c: &crate::config::NamedClient| if c.label.trim().is_empty() { c.id.clone() } else { c.label.clone() };
    // A shared key's usage id is a hash of the key. One that has since been named keeps
    // its value, so its earlier use goes by the client's name too.
    let named_since = |hash: &str| {
        cfg.named_clients
            .iter()
            .find(|c| crate::affinity::scope_for_key(Some(&c.key)).starts_with(hash))
            .map(|c| format!("{} (before naming)", name(c)))
    };
    if let Some(program) = key.strip_prefix("app:") {
        return program.to_string();
    }
    if let Some(prefix) = key.strip_prefix("key:") {
        return named_since(prefix).filter(|_| prefix.len() >= 8).unwrap_or_else(|| format!("Shared key {prefix}…"));
    }
    match cfg.named_clients.iter().find(|c| c.id == key) {
        Some(c) => name(c),
        None if key.is_empty() => "Other requests".into(),
        None if key == "dashboard" => "Dashboard playground".into(),
        None if key.len() >= 16 && key.bytes().all(|b| b.is_ascii_hexdigit()) => {
            named_since(key).unwrap_or_else(|| format!("Shared key {}…", &key[..8]))
        }
        None => key.to_string(),
    }
}

fn ranked(map: &std::collections::BTreeMap<String, f64>, limit: usize, label: impl Fn(&str) -> String) -> Vec<Value> {
    let mut items: Vec<(&String, &f64)> = map.iter().filter(|(_, p)| **p > 0.0).collect();
    items.sort_by(|a, b| b.1.total_cmp(a.1).then(a.0.cmp(b.0)));
    items
        .into_iter()
        .take(limit)
        .map(|(id, points)| json!({ "id": id, "label": label(id), "points": points }))
        .collect()
}

fn share_json(s: &crate::attribution::Share, cfg: &Config) -> Value {
    json!({
        "key": crate::attribution::window_key(s),
        "name": s.name,
        "model": s.model,
        "resets_at": s.resets_at,
        "since": s.since,
        "used": s.used,
        "before": s.before,
        "attributed": s.attributed(),
        "outside": s.outside,
        "by_tokens": s.by_tokens,
        "clients": ranked(&s.clients, 50, |id| client_label(cfg, id)),
        "models": ranked(&s.models, 20, |m| m.to_string()),
        "sessions": s.sessions.len(),
    })
}

/// Which clients used an account's subscription windows: the current windows and
/// the ones that renewed last, in percentage points of each window.
pub fn attribution_json(a: &crate::attribution::Attribution, cfg: &Config) -> Value {
    json!({
        "basis": "estimate",
        "current": a.current.iter().map(|s| share_json(s, cfg)).collect::<Vec<_>>(),
        "previous": a.previous.iter().take(4).map(|s| share_json(s, cfg)).collect::<Vec<_>>(),
    })
}

#[derive(Deserialize)]
struct RequestsQuery {
    limit: Option<usize>,
}

/// The request log, newest first; `limit` keeps a first paint small.
async fn requests(State(app): State<Arc<App>>, Query(q): Query<RequestsQuery>) -> Json<Value> {
    let recent = app.stats.recent.lock();
    let limit = q.limit.unwrap_or(usize::MAX);
    Json(serde_json::to_value(recent.iter().rev().take(limit).collect::<Vec<_>>()).unwrap_or_default())
}

/// What has tripped: expired sign-ins, used-up limits, rate limits, account errors,
/// runs of failed requests and providers with no account left. The same rules as the
/// faults menu and push notifications. Dismissed faults are left out (`/faults/dismissed`).
async fn faults(State(app): State<Arc<App>>) -> Json<Value> {
    Json(crate::push::current_faults(&app))
}

/// One account's last hour, and the coding sessions pinned to it. Session details
/// (client, model, requests) come from the recent request log, so older ones show none.
async fn account_activity(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let Some(account) = app.pool.get(&id) else {
        return err(StatusCode::NOT_FOUND, "unknown account");
    };
    #[derive(Default)]
    struct Seen {
        session: String,
        since: Option<chrono::DateTime<chrono::Utc>>,
        client: &'static str,
        client_app: Option<&'static str>,
        source: Option<crate::source::Source>,
        key_label: Option<String>,
        model: String,
        requests: u64,
        cache_tokens: u64,
        usage_missing: u64,
        usage_partial: u64,
    }
    let mut seen: std::collections::HashMap<String, Seen> = Default::default();
    for log in app.stats.recent.lock().iter().filter(|l| l.account_id == id) {
        let Some(session) = &log.session_id else { continue };
        let s = seen.entry(crate::affinity::owner_of(session)).or_default();
        s.session.clone_from(session);
        s.since = Some(s.since.map_or(log.ts, |t| t.min(log.ts)));
        (s.client, s.client_app) = (log.client, log.client_app);
        if log.source.is_some() {
            s.source.clone_from(&log.source);
            s.key_label.clone_from(&log.key_label);
        }
        s.model.clone_from(&log.model);
        s.requests += 1;
        s.cache_tokens += log.cache_tokens;
        s.usage_missing += u64::from(log.usage_completeness == "missing");
        s.usage_partial += u64::from(log.usage_completeness == "partial");
    }
    let sessions: Vec<Value> = app
        .sessions
        .pinned(&id, app.cfg().session_affinity_idle_seconds)
        .into_iter()
        .map(|p| {
            let s = seen.remove(&p.owner).unwrap_or_default();
            // What this session used of each current window, in points.
            let quota = account.state.lock().attribution.session(&s.session);
            json!({
                "quota": quota,
                "session": Some(s.session).filter(|s| !s.is_empty()),
                "last_seen": chrono::DateTime::from_timestamp(p.last_seen, 0).map(|t| t.to_rfc3339()),
                "active": p.active,
                "since": s.since.map(|t| t.to_rfc3339()),
                "client": Some(s.client).filter(|c| !c.is_empty()),
                "client_app": s.client_app,
                "source": s.source,
                "key_label": s.key_label,
                "model": Some(s.model).filter(|m| !m.is_empty()),
                "requests": s.requests,
                "cache_tokens": s.cache_tokens,
                "usage_missing": s.usage_missing,
                "usage_partial": s.usage_partial,
            })
        })
        .collect();
    Json(json!({ "series": app.stats.account_series(&id), "sessions": sessions })).into_response()
}

/// For every public model, the accounts new sessions would try, in order.
async fn routes(State(app): State<Arc<App>>) -> Json<Value> {
    let cfg = app.cfg();
    let load = app.sessions.account_load(&cfg);
    let models: serde_json::Map<String, Value> = app
        .pool
        .models()
        .into_iter()
        .map(|(id, _)| {
            let (only, model) = app.pool.route(&id);
            let model = app.pool.canonical(&model, only.as_ref());
            let steps = app.pool.route_order(&model, &cfg, only.as_ref(), &load);
            (id, serde_json::to_value(steps).unwrap_or_default())
        })
        .collect();
    let groups: serde_json::Map<String, Value> = cfg
        .model_groups
        .iter()
        .map(|(name, g)| (name.clone(), json!({ "models": g.models, "balance": g.balance })))
        .collect();
    Json(json!({
        "routing": cfg.routing,
        "session_affinity": cfg.session_affinity,
        "request_retry": cfg.request_retry.max(1),
        "models": models,
        "groups": groups,
        "background_model": cfg.background_model,
        "removed_models": app.models.removed(),
    }))
}

/// Public models; `prefix` marks ids that only reach the accounts carrying that prefix,
/// `added` the ones added from the dashboard that Fusebox doesn't know yet.
async fn models(State(app): State<Arc<App>>) -> Json<Value> {
    Json(model_list(&app))
}

/// What `/api/models` returns; its fingerprint decides when dashboards refetch it.
pub fn model_list(app: &App) -> Value {
    let models = app.pool.models().into_iter().map(|(m, p)| {
        let mut v = json!({ "id": m, "provider": p, "capabilities": crate::model_catalog::capabilities(app, &m),
            "codex_catalog": crate::model_catalog::codex_template(app, &m).is_some() });
        match app.pool.route(&m) {
            (Some(Only::Prefix(prefix)), _) => v["prefix"] = prefix.into(),
            (_, base) if crate::discovery::added(app, p, &base) => v["added"] = true.into(),
            _ => {}
        }
        v
    });
    let mut models: Vec<Value> = models.collect();
    for id in app.cfg().model_groups.keys() {
        if !models.iter().any(|m| m["id"] == *id) {
            models.push(json!({ "id": id, "provider": "fusebox", "capabilities": crate::model_catalog::capabilities(app, id), "codex_catalog": false }));
        }
    }
    Value::Array(models)
}

#[derive(Deserialize)]
struct AddedModel {
    provider: String,
    model: String,
}

/// Adds a model Fusebox doesn't know yet to `extra-models`.
async fn add_model(State(app): State<Arc<App>>, Json(b): Json<AddedModel>) -> Response {
    let model = b.model.trim();
    let provider = match Provider::parse(&b.provider) {
        Some(Provider::Compat) => {
            return err(StatusCode::BAD_REQUEST, "Compatible providers list their models in Config");
        }
        Some(p) => p,
        None => return err(StatusCode::BAD_REQUEST, "Choose a provider"),
    };
    if !crate::discovery::valid_model_id(model) {
        return err(StatusCode::BAD_REQUEST, "Use the model id as the provider writes it, like claude-opus-6");
    }
    if app.pool.knows(provider, model) {
        return err(StatusCode::CONFLICT, format!("Fusebox already knows {model}"));
    }
    let mut models = app.cfg().extra_models.clone();
    let list = models.entry(provider.as_str().to_string()).or_default();
    if !list.iter().any(|m| m.eq_ignore_ascii_case(model)) {
        list.push(model.to_string());
    }
    match crate::discovery::save_extra_models(&app, models) {
        Ok(()) => ok(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save config: {e:#}")),
    }
}

async fn remove_model(State(app): State<Arc<App>>, Json(b): Json<AddedModel>) -> Response {
    let Some(provider) = Provider::parse(&b.provider) else { return err(StatusCode::BAD_REQUEST, "Choose a provider") };
    let mut models = app.cfg().extra_models.clone();
    for (key, list) in models.iter_mut() {
        if Provider::parse(key) == Some(provider) {
            list.retain(|m| !m.eq_ignore_ascii_case(b.model.trim()));
        }
    }
    models.retain(|_, list| !list.is_empty());
    match crate::discovery::save_extra_models(&app, models) {
        Ok(()) => ok(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save config: {e:#}")),
    }
}

/// Schedule bounded model checks and report any overlapping checks still in progress.
async fn check_models(State(app): State<Arc<App>>) -> Json<crate::discovery::CheckResult> {
    let result = crate::discovery::check_now(&app).await;
    app.broadcast("accounts", Value::Null);
    Json(result)
}

#[derive(Deserialize)]
struct ToggleBody {
    disabled: bool,
}

async fn toggle_account(State(app): State<Arc<App>>, Path(id): Path<String>, Json(b): Json<ToggleBody>) -> Response {
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    // Switching one on would put an account with no sign-in into rotation.
    if acct.watch.is_some() {
        return err(StatusCode::CONFLICT, crate::watch::NO_SIGN_IN);
    }
    if let Some(path) = &acct.path {
        let _save = acct.pending_oauth_save.lock();
        if let Err(e) = set_file_disabled(path, b.disabled) {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        acct.state.lock().disabled = b.disabled;
    } else if let Err(e) = app.pool.set_key_disabled(&id, b.disabled) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save the account switch: {e}"));
    }
    app.broadcast("accounts", Value::Null);
    ok()
}

async fn refresh_account(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    if acct.watch.is_some() {
        return err(StatusCode::CONFLICT, crate::watch::NO_SIGN_IN);
    }
    if !acct.is_oauth() {
        return err(StatusCode::BAD_REQUEST, "API keys don't need refreshing");
    }
    match oauth::ensure_fresh(&app, &acct, chrono::Duration::minutes(5), true).await {
        Ok(()) => {
            let _ = crate::quota::poll(&app, &acct).await;
            acct.state.lock().cooldowns.remove("*");
            app.broadcast("accounts", Value::Null);
            ok()
        }
        Err(e) => err(StatusCode::BAD_GATEWAY, format!("{e:#}")),
    }
}

/// When each account was last tested from the dashboard (one test a minute).
static ACCOUNT_TESTS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>> =
    std::sync::LazyLock::new(Default::default);

/// The account's cheapest listed model at bundled list prices; unpriced
/// models fall back to the usual small-model names, then alphabetical.
fn cheapest_model(acct: &crate::accounts::Account) -> Option<String> {
    let models = acct.public_models();
    let provider = match acct.provider {
        Provider::Claude => "anthropic",
        Provider::Codex => "openai",
        Provider::Meta => "meta",
        _ => acct.provider.as_str(),
    };
    let priced = models.iter().filter_map(|model| {
        let mut o = crate::usage::types::Observation::new(
            "proxy",
            "account-test-pricing".into(),
            provider,
            chrono::Utc::now().timestamp_millis(),
        );
        o.actual_model = Some(model.clone());
        o.completeness = "complete".into();
        o.tokens.input = Some(1000);
        o.tokens.output = Some(1000);
        // Pricing needs every token field reported; a test reads no cache.
        o.tokens.cache_read = Some(0);
        o.tokens.cache_write = Some(0);
        crate::usage::pricing::Catalogue::bundled_catalogue()
            .and_then(|c| c.price(&o).cost_nanos)
            .map(|cost| (cost, model))
    });
    if let Some((_, model)) = priced.min() {
        return Some(model.clone());
    }
    let small = |m: &String| {
        let m = m.to_ascii_lowercase();
        ["mini", "haiku", "flash", "lite", "nano", "small"].iter().any(|s| m.contains(s))
    };
    models.iter().find(|m| small(m)).cloned().or_else(|| models.iter().min().cloned())
}

/// Sends one tiny request pinned to this account — no failover and no retry on
/// the same account, except once after refreshing a refused token, so the
/// result says whether *this* sign-in works. It is a real request: recorded
/// like the playground and may start a 5-hour window, which the drawer says.
/// An account waiting for a sign-in or cooling down is reported, not sent to.
async fn test_account(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    incoming: axum::http::HeaderMap,
) -> Response {
    use futures::StreamExt as _;
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    if acct.watch.is_some() {
        return err(StatusCode::CONFLICT, crate::watch::NO_SIGN_IN);
    }
    if acct.state.lock().disabled {
        return err(StatusCode::CONFLICT, "this account is disabled; enable it to test it");
    }
    let Some(model) = cheapest_model(&acct) else {
        return err(StatusCode::CONFLICT, "this account serves no models to test with");
    };
    // Sending to an account that waits for a sign-in or is cooling down would
    // say nothing new, and a fresh 429 would extend its pause.
    let not_now = |status: u16, error: String| {
        Json(json!({ "ok": false, "status": status, "model": model, "ms": 0, "reply": "", "error": error, "sent": false }))
            .into_response()
    };
    if let Some(hold) = acct.google_hold() {
        let why = match hold.kind {
            crate::antigravity::HoldKind::Suspended => "Google suspended this account",
            crate::antigravity::HoldKind::Verify => "Google asks to verify this account",
        };
        return not_now(403, format!("{why}; nothing was sent"));
    }
    if acct.held_out() {
        return not_now(401, "this account is waiting for a sign-in; nothing was sent".into());
    }
    if let Some(until) = acct.cooling_until(&model) {
        let left = (until - chrono::Utc::now()).num_seconds().max(1);
        return not_now(429, format!("{model} is cooling down on this account for {left}s more; nothing was sent"));
    }
    {
        let mut tests = ACCOUNT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        if tests.get(&id).is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(60)) {
            return err(StatusCode::TOO_MANY_REQUESTS, "tested just now; wait a minute between tests");
        }
        tests.insert(id.clone(), std::time::Instant::now());
    }
    // A prefixed account is reached as `prefix/model`, the only way it serves
    // anything when `force-model-prefix` is on.
    let model = match acct.prefix.as_deref().filter(|p| !p.is_empty()) {
        Some(prefix) => format!("{prefix}/{model}"),
        None => model,
    };
    let mut headers = axum::http::HeaderMap::new();
    if let Some(source) = incoming.get(crate::source::HEADER) {
        headers.insert(crate::source::HEADER, source.clone());
    }
    let scope = crate::affinity::scope_for_key(Some("fusebox-dashboard-account-test"));
    if let (Ok(scope), Ok(client)) =
        (axum::http::HeaderValue::from_str(&scope), axum::http::HeaderValue::from_str("dashboard"))
    {
        headers.insert(crate::affinity::SCOPE_HEADER, scope);
        headers.insert(crate::usage::capture::CLIENT_HEADER, client);
    }
    headers.insert(axum::http::header::USER_AGENT, axum::http::HeaderValue::from_static("fusebox-account-test"));
    let call = crate::proxy::Call {
        format: crate::ir::Format::Chat,
        body: json!({
            "model": model, "max_tokens": 16, "stream": true,
            "messages": [{ "role": "user", "content": "Reply with the word ok." }],
        }),
        headers,
        stream: true,
        transport: "http",
        path_model: None,
        session: None,
        session_source: None,
        routing_selection: None,
        pinned_account: Some(acct.clone()),
    };
    let started = std::time::Instant::now();
    let (ok, status, text, error) = match crate::proxy::execute(app.clone(), call).await {
        crate::proxy::Reply::Json(v) => {
            (true, 200, v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string(), Value::Null)
        }
        crate::proxy::Reply::Stream { mut frames, .. } => {
            let mut text = String::new();
            let mut error = Value::Null;
            let collect = async {
                while let Some(frame) = frames.next().await {
                    let Ok(v) = serde_json::from_str::<Value>(&frame.data) else { continue };
                    if !v["error"].is_null() {
                        error = v["error"].clone();
                    }
                    if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
                        text.push_str(delta);
                    }
                }
            };
            if tokio::time::timeout(std::time::Duration::from_secs(120), collect).await.is_err() && error.is_null() {
                error = json!({"message": "the test timed out after 120 seconds"});
            }
            (error.is_null(), if error.is_null() { 200 } else { 502 }, text, error)
        }
        crate::proxy::Reply::Error(status, body) => (false, status, String::new(), body["error"].clone()),
    };
    let message = if error.is_null() {
        Value::Null
    } else {
        error["message"].as_str().map_or_else(|| json!(error.to_string()), |m| json!(m))
    };
    Json(json!({
        "ok": ok,
        "status": status,
        "model": model,
        "ms": started.elapsed().as_millis() as u64,
        "reply": text.trim().chars().take(120).collect::<String>(),
        "error": message,
    }))
    .into_response()
}

async fn reset_account(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    let mut st = acct.state.lock();
    st.cooldowns.clear();
    st.quota_cooldowns.clear();
    st.strikes = 0;
    st.clear_error();
    drop(st);
    app.broadcast("accounts", Value::Null);
    ok()
}

const RESETS_OFF: &str = "Banked resets are turned off. Turn them on under Config, Connections.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClearErrorBody {
    error_id: String,
}

async fn clear_account_error(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Json(b): Json<ClearErrorBody>,
) -> Response {
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    let Ok(error_id) = uuid::Uuid::parse_str(&b.error_id) else {
        return err(StatusCode::BAD_REQUEST, "A valid error ID is required");
    };
    if !acct.state.lock().clear_error_if(&error_id.to_string()) {
        return err(StatusCode::CONFLICT, "A newer error arrived. Review it before clearing.");
    }
    app.broadcast("accounts", Value::Null);
    Json(acct.snapshot()).into_response()
}

async fn start_window(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Json(action): Json<crate::window_starter::Action>,
) -> Response {
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    if acct.watch.is_some() {
        return err(StatusCode::CONFLICT, crate::watch::NO_SIGN_IN);
    }
    // The journal remains authoritative if the browser disconnects mid-request.
    match tokio::spawn(crate::window_starter::start(app, acct, action, false)).await {
        Ok(Ok(view)) => Json(view).into_response(),
        Ok(Err(e)) => err(StatusCode::CONFLICT, e.to_string()),
        Err(_) => {
            err(StatusCode::INTERNAL_SERVER_ERROR, "Window starter interrupted; check provider status before retrying")
        }
    }
}

async fn banked_resets(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    if !app.cfg().banked_resets {
        return err(StatusCode::NOT_FOUND, RESETS_OFF);
    }
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    if acct.watch.is_some() {
        return err(StatusCode::CONFLICT, crate::watch::NO_SIGN_IN);
    }
    match crate::banked_resets::refresh(&app, &acct).await {
        Ok(view) => Json(view).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}
async fn apply_banked_reset(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Json(body): Json<crate::banked_resets::Action>,
) -> Response {
    if !app.cfg().banked_resets {
        return err(StatusCode::NOT_FOUND, RESETS_OFF);
    }
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    if acct.watch.is_some() {
        return err(StatusCode::CONFLICT, crate::watch::NO_SIGN_IN);
    }
    match tokio::spawn(crate::banked_resets::apply(app, acct, body)).await {
        Ok(Ok(view)) => Json(view).into_response(),
        Ok(Err(e)) => err(StatusCode::CONFLICT, e.to_string()),
        Err(_) => {
            err(StatusCode::INTERNAL_SERVER_ERROR, "Reset operation interrupted; refresh its status before continuing")
        }
    }
}
async fn refresh_quota(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    if acct.watch.is_some() {
        return err(StatusCode::CONFLICT, crate::watch::NO_SIGN_IN);
    }
    if !matches!(acct.provider, Provider::Codex | Provider::Claude | Provider::Meta) || !acct.is_oauth() {
        return err(
            StatusCode::BAD_REQUEST,
            "Subscription quota is only available for Codex, Claude and Meta OAuth accounts",
        );
    }
    if oauth::ensure_fresh(&app, &acct, chrono::Duration::minutes(5), false).await.is_err() {
        return err(StatusCode::BAD_GATEWAY, "Could not refresh subscription credentials");
    }
    // Quota can still refresh if this subscription does not offer banked resets.
    acct.state.lock().quota_epoch += 1;
    if let Err(e) = crate::quota::poll(&app, &acct).await {
        if e.downcast_ref::<crate::quota::UsageWait>().is_some() {
            return err(StatusCode::TOO_MANY_REQUESTS, e.to_string());
        }
        return err(StatusCode::BAD_GATEWAY, "Could not refresh provider usage");
    }
    let _ = crate::quota::poll_plan(&app, &acct).await;
    app.broadcast("accounts", Value::Null);
    // Banked resets are a Claude/Codex feature; a Meta refresh ends with quota.
    if !app.cfg().banked_resets || acct.provider == Provider::Meta {
        return ok();
    }
    match crate::banked_resets::refresh(&app, &acct).await {
        Ok(view) => Json(view).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn delete_account(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    if let Some(path) = &acct.path {
        // A submitted refresh may rotate and save tokens after its caller leaves.
        // Let it finish before deleting, then invalidate old request allocations so
        // a later save cannot recreate the removed credential file.
        let refreshing = acct.refresh_lock.lock().await;
        let mut pending = acct.pending_oauth_save.lock();
        if let Err(e) = std::fs::remove_file(path) {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        *pending = None;
        {
            let mut state = acct.state.lock();
            state.disabled = true;
            state.update_identity(String::new());
        }
        drop(pending);
        drop(refreshing);
        app.reload_accounts();
        return ok();
    }
    delete_key_entry(&app, &id)
}

#[derive(Deserialize)]
struct KeyBody {
    provider: String,
    api_key: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    models: String,
}

async fn add_key(State(app): State<Arc<App>>, Json(b): Json<KeyBody>) -> Response {
    let key = b.api_key.trim().to_string();
    let base = Some(b.base_url.trim().to_string()).filter(|s| !s.is_empty());
    let models: Vec<ModelAlias> = b
        .models
        .split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|m| match m.split_once('=') {
            Some((alias, name)) => ModelAlias { name: name.trim().into(), alias: Some(alias.trim().into()) },
            None => ModelAlias { name: m.into(), alias: None },
        })
        .collect();
    let models: Vec<(String, Option<String>)> = models.into_iter().map(|m| (m.name, m.alias)).collect();
    let (group, name) = match Provider::parse(&b.provider) {
        Some(Provider::Compat) => {
            let Some(base) = &base else { return err(StatusCode::BAD_REQUEST, "base URL is required") };
            if models.is_empty() {
                return err(StatusCode::BAD_REQUEST, "list at least one model");
            }
            let name = if b.name.trim().is_empty() {
                url::Url::parse(base)
                    .ok()
                    .and_then(|u| u.host_str().map(String::from))
                    .unwrap_or_else(|| "provider".into())
            } else {
                b.name.trim().to_string()
            };
            ("openai-compatibility", Some(name))
        }
        Some(
            p @ (Provider::Claude
            | Provider::Codex
            | Provider::Gemini
            | Provider::Vertex
            | Provider::Kimi
            | Provider::Xai
            | Provider::Meta),
        ) => {
            if key.is_empty() {
                return err(StatusCode::BAD_REQUEST, "API key is required");
            }
            (p.as_str(), None)
        }
        Some(p) => return err(StatusCode::BAD_REQUEST, format!("{} does not take API keys", p.as_str())),
        None => return err(StatusCode::BAD_REQUEST, "unknown provider"),
    };
    let new = crate::compat::NewKey { group, api_key: &key, base_url: base.as_deref(), models, name: name.as_deref() };
    edit_config(&app, |doc| crate::compat::add_key(doc, &new))
}

#[derive(Deserialize)]
struct VertexBody {
    json: String,
    #[serde(default)]
    location: String,
}

async fn import_vertex(State(app): State<Arc<App>>, Json(b): Json<VertexBody>) -> Response {
    match crate::vertex::import(&app, &b.json, &b.location).await {
        Ok(label) => Json(json!({ "ok": true, "label": label })).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

/// Applies an edit to the config file's YAML tree, keeping every setting this
/// binary doesn't know about (so the file still works with CLIProxyAPI).
/// A rewrite drops comments, so the commented original is kept once as config.yaml.bak.
pub(crate) fn keep_original(app: &App, text: &str) {
    let backup = app.cfg_path.with_extension("yaml.bak");
    if text.contains('#') && !backup.exists() {
        let _ = std::fs::write(&backup, text);
    }
}

fn edit_config(app: &Arc<App>, edit: impl FnOnce(&mut Value)) -> Response {
    let _guard = app.config_write.lock();
    let text = match std::fs::read_to_string(&app.cfg_path) {
        Ok(text) => text,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not read config: {e}")),
    };
    let mut doc = match crate::yaml::from_str(&text) {
        Ok(Value::Null) | Err(_) if text.trim().is_empty() => Value::Object(Default::default()),
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("config.yaml doesn't parse: {e}")),
    };
    let original = doc.clone();
    edit(&mut doc);
    let out = match crate::config_editor::render(&text, &original, &doc) {
        Ok((t, rewritten)) => {
            if rewritten {
                keep_original(app, &text);
            }
            t
        }
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    };
    let cfg = match Config::parse(&out) {
        Ok(c) => c,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    };
    if let Err(e) = std::fs::write(&app.cfg_path, out) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    app.set_config(cfg);
    ok()
}

async fn get_config(State(app): State<Arc<App>>) -> Json<Value> {
    let text = std::fs::read_to_string(&app.cfg_path).unwrap_or_default();
    let revision = crate::config_editor::revision(&text);
    Json(json!({ "text": text, "revision": revision, "path": app.cfg_path.display().to_string() }))
}

#[derive(Deserialize)]
struct ConfigBody {
    text: String,
    /// The revision the edit started from; the save is refused if the file moved on.
    revision: String,
}

async fn put_config(State(app): State<Arc<App>>, Json(b): Json<ConfigBody>) -> Response {
    let _guard = app.config_write.lock();
    let current = std::fs::read_to_string(&app.cfg_path).unwrap_or_default();
    if b.revision != crate::config_editor::revision(&current) {
        return err(StatusCode::CONFLICT, "The config changed since you opened it. Reload the file before saving.");
    }
    let cfg = match Config::parse(&b.text) {
        Ok(c) => c,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    if let Err(e) = std::fs::write(&app.cfg_path, &b.text) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let restart = !crate::config_editor::restart_fields(&app.startup_config, &cfg).is_empty();
    let warnings = cfg.warnings.clone();
    app.set_config(cfg);
    let revision = crate::config_editor::revision(&b.text);
    Json(json!({ "ok": true, "restart_required": restart, "revision": revision, "warnings": warnings })).into_response()
}

fn settings_response(app: &Arc<App>, text: &str) -> anyhow::Result<Value> {
    let cfg = Config::parse(text)?;
    let restart = crate::config_editor::restart_fields(&app.startup_config, &cfg);
    Ok(json!({
        "values": crate::config_editor::values(text)?,
        "defaults": crate::config_editor::values("")?,
        "revision": crate::config_editor::revision(text),
        "path": app.cfg_path.display().to_string(),
        "ignored": cfg.ignored,
        "warnings": cfg.warnings,
        "restart_fields": restart,
        "restart_required": !restart.is_empty(),
    }))
}

async fn get_settings(State(app): State<Arc<App>>) -> Response {
    let _guard = app.config_write.lock();
    let text = match std::fs::read_to_string(&app.cfg_path) {
        Ok(text) => text,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not read config: {e}")),
    };
    match settings_response(&app, &text) {
        Ok(body) => Json(body).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct SettingsBody {
    revision: String,
    changes: serde_json::Map<String, Value>,
    /// Work out the new file and return it next to the current one, without saving.
    #[serde(default)]
    dry_run: bool,
}

async fn patch_settings(State(app): State<Arc<App>>, Json(body): Json<SettingsBody>) -> Response {
    let _guard = app.config_write.lock();
    let text = match std::fs::read_to_string(&app.cfg_path) {
        Ok(text) => text,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not read config: {e}")),
    };
    if body.revision != crate::config_editor::revision(&text) {
        return err(
            StatusCode::CONFLICT,
            "The config changed since you opened it. Reload the latest settings before saving.",
        );
    }
    let (out, cfg, rewritten) = match crate::config_editor::apply(&text, &body.changes) {
        Ok(result) => result,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    if body.dry_run {
        return Json(json!({ "before": text, "after": out, "rewritten": rewritten })).into_response();
    }
    let mut response = match settings_response(&app, &out) {
        Ok(body) => body,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    response["rewritten"] = rewritten.into();
    // Also catch external file changes made while validation was running.
    if std::fs::read_to_string(&app.cfg_path).ok().as_deref() != Some(&text) {
        return err(StatusCode::CONFLICT, "The config changed while saving. Reload the latest settings before saving.");
    }
    if out != text {
        if rewritten {
            keep_original(&app, &text);
        }
        if let Err(e) = std::fs::write(&app.cfg_path, &out) {
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save config: {e}"));
        }
        app.set_config(cfg);
    }
    Json(response).into_response()
}

async fn login_start(State(app): State<Arc<App>>, Path(target): Path<String>) -> Response {
    let Some(provider) = Provider::parse(&target) else { return err(StatusCode::BAD_REQUEST, "unknown provider") };
    match start_login(&app, provider).await {
        Ok((state, l)) => Json(json!({
            "state": state, "url": l.url, "callback": l.callback, "kind": l.kind, "user_code": l.user_code,
        }))
        .into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

async fn login_status(State(app): State<Arc<App>>, Path(target): Path<String>) -> Response {
    match app.logins.lock().get(&target) {
        Some(l) => Json(serde_json::to_value(l).unwrap_or_default()).into_response(),
        None => err(StatusCode::NOT_FOUND, "unknown login"),
    }
}

#[derive(Deserialize)]
struct CodeBody {
    input: String,
}

async fn login_code(State(app): State<Arc<App>>, Path(target): Path<String>, Json(b): Json<CodeBody>) -> Response {
    let (code, state) = parse_pasted(&b.input);
    if code.is_empty() {
        return err(StatusCode::BAD_REQUEST, "no authorization code found");
    }
    if state.as_deref().is_some_and(|s| s != target) {
        return err(StatusCode::BAD_REQUEST, "that URL belongs to a different login attempt");
    }
    match complete_login(&app, &target, &code).await {
        Ok(label) => Json(json!({ "ok": true, "label": label })).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

/// What each busy account is doing right now: requests in flight (including
/// streams that have not finished), coding sessions seen in the last few minutes,
/// and those seen in the last half hour, which are still going on between turns.
fn account_load(app: &App) -> Value {
    let counts = app.sessions.session_counts(app.cfg().session_affinity_idle_seconds);
    let mut load = serde_json::Map::new();
    for a in app.pool.all() {
        let in_flight = a.state.lock().active_requests.load(Ordering::Relaxed);
        let (sessions, ongoing) = counts.get(&a.id).copied().unwrap_or_default();
        if in_flight > 0 || ongoing > 0 {
            load.insert(
                a.id.clone(),
                json!({ "in_flight": in_flight, "sessions": sessions, "ongoing_sessions": ongoing }),
            );
        }
    }
    Value::Object(load)
}

fn live_tick(app: &App) -> String {
    json!({ "type": "tick", "data": {
        "active": app.stats.active.load(Ordering::Relaxed),
        "totals": *app.stats.totals.lock(),
    }})
    .to_string()
}

fn live_load(app: &App) -> String {
    format!(r#"{{"type":"load","data":{}}}"#, account_load(app))
}

fn live_faults(app: &App) -> String {
    let (shown, dismissed) = crate::push::listed_faults(app);
    format!(r#"{{"type":"faults","data":{shown},"dismissed":{dismissed}}}"#)
}

/// One ticker for every dashboard: account load and faults are checked each second
/// and totals every five, computed once and broadcast only when they change. It
/// starts with the first dashboard connection and idles while none is connected.
async fn live_ticker(app: Arc<App>) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (mut load, mut faults, mut tick) = (String::new(), String::new(), String::new());
    let mut seconds = 0_u64;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = app.shutdown.cancelled() => return,
        }
        if app.live.receiver_count() == 0 {
            continue;
        }
        seconds += 1;
        let send = |last: &mut String, next: String| {
            if *last != next {
                let _ = app.live.send(next.clone());
                *last = next;
            }
        };
        send(&mut load, live_load(&app));
        send(&mut faults, live_faults(&app));
        if seconds.is_multiple_of(5) {
            send(&mut tick, live_tick(&app));
        }
    }
}

async fn live(State(app): State<Arc<App>>, ws: WebSocketUpgrade) -> Response {
    if !app.live_ticker.swap(true, Ordering::AcqRel) {
        tokio::spawn(live_ticker(app.clone()));
    }
    ws.on_upgrade(move |mut socket| async move {
        let mut rx = app.live.subscribe();
        // The current state first; the ticker only broadcasts changes.
        for msg in [live_load(&app), live_faults(&app), live_tick(&app)] {
            if socket.send(Message::Text(msg.into())).await.is_err() {
                return;
            }
        }
        loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Ok(m) => if socket.send(Message::Text(m.into())).await.is_err() { break },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                },
                incoming = socket.recv() => match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                },
                // Going away: the dashboard reconnects to the next run by itself.
                _ = app.shutdown.cancelled() => {
                    let _ = socket.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                        code: axum::extract::ws::close_code::AWAY,
                        reason: "Fusebox is restarting".into(),
                    }))).await;
                    break;
                }
            }
        }
    })
}

/// An API-key entry (or one key of a compatible provider) as the settings API lists it:
/// `values[field][idx]`, `["api-keys"][key_idx]` for a compatible provider's key.
struct KeyPlace {
    field: &'static str,
    idx: usize,
    key_idx: Option<usize>,
    provider_prefix: String,
    api_key: Option<String>,
    base_url: Option<String>,
    prefix: Option<String>,
}

/// The config's API-key entries in the order the pool makes accounts of them, so
/// [`key_place_ids`] gives each its account's ID.
fn key_places(values: &Value) -> Vec<KeyPlace> {
    let fields = [
        ("claude-api-key", "claude"),
        ("codex-api-key", "codex"),
        ("gemini-api-key", "gemini"),
        ("vertex-api-key", "vertex"),
        ("kimi-api-key", "kimi"),
        ("xai-api-key", "xai"),
        ("meta-api-key", "meta"),
    ];
    let text = |v: &Value| v.as_str().map(String::from);
    let mut places = Vec::new();
    for (field, provider) in fields {
        for (idx, entry) in values[field].as_array().into_iter().flatten().enumerate() {
            let Some(k) = entry["api-key"].as_str().filter(|k| !k.trim().is_empty()) else { continue };
            places.push(KeyPlace {
                field,
                idx,
                key_idx: None,
                provider_prefix: provider.into(),
                api_key: Some(k.into()),
                base_url: text(&entry["base-url"]),
                prefix: text(&entry["prefix"]),
            });
        }
    }
    for (idx, entry) in values["openai-compatibility"].as_array().into_iter().flatten().enumerate() {
        if entry["disabled"].as_bool() == Some(true) {
            continue;
        }
        let provider_prefix = format!("compat-{}", entry["name"].as_str().unwrap_or_default());
        let base_url = entry["base-url"].as_str().unwrap_or_default();
        let keys: Vec<(usize, &str)> = entry["api-keys"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(i, k)| Some((i, k.as_str()?)))
            .filter(|(_, k)| !k.trim().is_empty())
            .collect();
        let place = |key_idx, api_key| KeyPlace {
            field: "openai-compatibility",
            idx,
            key_idx,
            provider_prefix: provider_prefix.clone(),
            api_key,
            base_url: Some(base_url.into()),
            prefix: text(&entry["prefix"]),
        };
        if !keys.is_empty() {
            places.extend(keys.into_iter().map(|(i, k)| place(Some(i), Some(k.to_string()))));
        } else if !base_url.is_empty() {
            places.push(place(None, None));
        }
    }
    places
}

fn key_place_ids(places: &[KeyPlace], holders: &std::collections::BTreeMap<String, String>) -> Vec<String> {
    let descriptors: Vec<_> = places
        .iter()
        .map(|p| crate::accounts::KeyEntryId {
            provider_prefix: &p.provider_prefix,
            api_key: p.api_key.as_deref(),
            base_url: p.base_url.as_deref(),
            model_prefix: p.prefix.as_deref(),
        })
        .collect();
    crate::accounts::assign_key_ids(&descriptors, holders).0.into_iter().map(|(id, _)| id).collect()
}

/// Deletes exactly the API-key entry behind account `id`, not the first entry with the same
/// key. The copies left keep their own on/off switches, even those whose IDs move up.
fn delete_key_entry(app: &Arc<App>, id: &str) -> Response {
    let _guard = app.config_write.lock();
    let text = match std::fs::read_to_string(&app.cfg_path) {
        Ok(text) => text,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not read config: {e}")),
    };
    let values = match crate::config_editor::values(&text) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    let holders = app.pool.key_holders();
    let mut places = key_places(&values);
    let ids = key_place_ids(&places, &holders);
    let Some(pos) = ids.iter().position(|assigned| assigned == id) else {
        return err(StatusCode::NOT_FOUND, "that key isn't in config.yaml");
    };
    let place = places.remove(pos);
    let mut list = values[place.field].as_array().cloned().unwrap_or_default();
    let keys_left = place.key_idx.and_then(|k| {
        let keys = list[place.idx]["api-keys"].as_array_mut()?;
        keys.remove(k);
        Some(keys.iter().any(|k| k.as_str().is_some_and(|k| !k.trim().is_empty())))
    });
    // A compatible provider without keys would take requests keyless: it goes with its last key.
    if keys_left != Some(true) {
        list.remove(place.idx);
    }
    let changes = serde_json::Map::from_iter([(place.field.to_string(), Value::Array(list))]);
    let (out, cfg, rewritten) = match crate::config_editor::apply(&text, &changes) {
        Ok(result) => result,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    if rewritten {
        keep_original(app, &text);
    }
    if let Err(e) = std::fs::write(&app.cfg_path, &out) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save config: {e}"));
    }
    let mut before = ids;
    before.remove(pos);
    let moved: Vec<(String, String)> =
        before.into_iter().zip(key_place_ids(&places, &holders)).filter(|(old, new)| old != new).collect();
    if let Err(e) = app.pool.key_deleted(id, &moved) {
        tracing::warn!("could not save which API keys are switched off: {e}");
    }
    app.set_config(cfg);
    ok()
}

#[derive(Deserialize)]
struct PriorityBody {
    priority: i32,
}

/// Higher priorities take new sessions first. A sign-in keeps it in its credential file;
/// an API key in its config entry (a compatible provider's applies to all its keys).
async fn set_priority(State(app): State<Arc<App>>, Path(id): Path<String>, Json(b): Json<PriorityBody>) -> Response {
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    if let Some(path) = &acct.path {
        app.suppress_reload();
        let value = (b.priority != 0).then(|| json!(b.priority));
        let saving = acct.pending_oauth_save.lock();
        if let Err(e) = crate::accounts::set_file_field(path, "priority", value) {
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save the priority: {e}"));
        }
        drop(saving);
        app.reload_accounts();
        return ok();
    }
    let _guard = app.config_write.lock();
    let text = match std::fs::read_to_string(&app.cfg_path) {
        Ok(text) => text,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not read config: {e}")),
    };
    let values = match crate::config_editor::values(&text) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    let places = key_places(&values);
    let ids = key_place_ids(&places, &app.pool.key_holders());
    let change = ids.iter().zip(&places).find(|(assigned, _)| **assigned == id).map(|(_, place)| {
        let mut list = values[place.field].as_array().cloned().unwrap_or_default();
        set_entry_priority(&mut list[place.idx], b.priority);
        (place.field, list)
    });
    let Some((field, list)) = change else { return err(StatusCode::NOT_FOUND, "that key isn't in config.yaml") };
    let changes = serde_json::Map::from_iter([(field.to_string(), Value::Array(list))]);
    let (out, cfg, rewritten) = match crate::config_editor::apply(&text, &changes) {
        Ok(result) => result,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    if rewritten {
        keep_original(&app, &text);
    }
    if let Err(e) = std::fs::write(&app.cfg_path, &out) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save config: {e}"));
    }
    app.set_config(cfg);
    ok()
}

#[derive(Deserialize)]
struct BillingBody {
    /// A day it charges or charged; none clears it.
    date: Option<chrono::NaiveDate>,
    #[serde(default)]
    period: crate::quota::BillingPeriod,
    /// Cancelled: it ends when the period paid for runs out.
    #[serde(default)]
    ends: bool,
}

/// The billing day of a subscription whose provider gives none (Claude, Meta), kept in
/// its credential file as `billing`, with the plan it was set on.
async fn set_billing(State(app): State<Arc<App>>, Path(id): Path<String>, Json(b): Json<BillingBody>) -> Response {
    use crate::quota::{Billing, BillingPeriod};
    use chrono::Datelike;
    let Some(acct) = app.pool.get(&id) else { return err(StatusCode::NOT_FOUND, "unknown account") };
    if !acct.takes_billing() {
        let why = if acct.provider == Provider::Codex {
            "ChatGPT gives its own billing date"
        } else {
            "Only Claude and Meta subscriptions take a billing date"
        };
        return err(StatusCode::BAD_REQUEST, why);
    }
    if b.period == BillingPeriod::Yearly && acct.provider != Provider::Claude {
        return err(StatusCode::BAD_REQUEST, "Only Claude Pro is billed yearly");
    }
    let today = chrono::Local::now().date_naive();
    let value = match b.date {
        None => None,
        Some(date) => {
            let latest = today.checked_add_months(chrono::Months::new(b.period.months())).unwrap_or(today);
            if date > latest {
                let most = if b.period == BillingPeriod::Yearly { "a year" } else { "a month" };
                return err(StatusCode::BAD_REQUEST, format!("The next charge is at most {most} away"));
            }
            if date.year() < 2000 {
                return err(StatusCode::BAD_REQUEST, "That date is too long ago");
            }
            let plan = acct.state.lock().quota.plan.clone();
            Some(json!(Billing::new(date, b.period, b.ends, plan, today)))
        }
    };
    let Some(path) = &acct.path else { return err(StatusCode::BAD_REQUEST, "This account has no credential file") };
    app.suppress_reload();
    let saving = acct.pending_oauth_save.lock();
    if let Err(e) = crate::accounts::set_file_field(path, "billing", value) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save the billing date: {e}"));
    }
    drop(saving);
    app.reload_accounts();
    ok()
}

/// Normal priority (0) is no `priority` line at all, as in a file that never set one.
fn set_entry_priority(entry: &mut Value, priority: i32) {
    if let Some(o) = entry.as_object_mut() {
        if priority == 0 {
            o.remove("priority");
        } else {
            o.insert("priority".into(), json!(priority));
        }
    }
}

/// Addresses listed per named client.
const ADDRESSES_SHOWN: usize = 20;

/// What each named client used today and this month, beside its limits, and when each
/// client key was last used since Fusebox started (shared keys in `api-keys` order),
/// where named clients were used from, and which keys and addresses are connected now.
async fn client_usage(State(app): State<Arc<App>>) -> Json<Value> {
    let cfg = app.cfg();
    let clients: serde_json::Map<String, Value> =
        cfg.named_clients.iter().map(|c| (c.id.clone(), json!(app.clients.spend(&c.id)))).collect();
    let key_used = |key: &str| app.clients.last_used(&crate::affinity::scope_for_key(Some(key)));
    // A client named from a shared key was last used under that key's hash until then.
    let last_used: serde_json::Map<String, Value> = cfg
        .named_clients
        .iter()
        .filter_map(|c| Some((c.id.clone(), json!(app.clients.last_used(&c.id).max(key_used(&c.key))?))))
        .collect();
    let shared_last_used: Vec<_> = cfg.api_keys.iter().map(|k| key_used(k)).collect();
    // Where each named client's key was used from, most recent first.
    let addresses: serde_json::Map<String, Value> = cfg
        .named_clients
        .iter()
        .map(|c| {
            let seen: Vec<Value> = app
                .addresses
                .history(&c.id)
                .into_iter()
                .take(ADDRESSES_SHOWN)
                .map(|(ip, s)| {
                    json!({ "ip": ip, "via": s.via, "login": s.login, "first": s.first, "last": s.last, "requests": s.requests })
                })
                .collect();
            (c.id.clone(), json!(seen))
        })
        .collect();
    let connected: Vec<Value> = app
        .addresses
        .connected()
        .into_iter()
        .map(|c| {
            let mut v = json!(c);
            v["label"] = json!(client_label(&cfg, &c.key));
            v
        })
        .collect();
    Json(json!({
        "clients": clients,
        "estimates": app.usage.is_some(),
        "last_used": last_used,
        "shared_last_used": shared_last_used,
        "addresses": addresses,
        "connected": connected,
    }))
}

/// The account endpoints, for other modules' tests.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    pub async fn toggle(app: Arc<App>, id: &str, disabled: bool) -> Response {
        toggle_account(State(app), Path(id.into()), Json(ToggleBody { disabled })).await
    }

    pub async fn refresh(app: Arc<App>, id: &str) -> Response {
        refresh_account(State(app), Path(id.into())).await
    }

    pub async fn refresh_quota(app: Arc<App>, id: &str) -> Response {
        super::refresh_quota(State(app), Path(id.into())).await
    }

    pub async fn test(app: Arc<App>, id: &str) -> Response {
        test_account(State(app), Path(id.into()), axum::http::HeaderMap::new()).await
    }

    pub async fn accounts(app: Arc<App>) -> Value {
        super::accounts(State(app)).await.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_account_test_model_is_the_cheapest_priced_one() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "k".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        let price = |model: &str| {
            let mut o = crate::usage::types::Observation::new("proxy", "t".into(), "openai", 0);
            o.actual_model = Some(model.into());
            o.completeness = "complete".into();
            o.tokens.input = Some(1000);
            o.tokens.output = Some(1000);
            o.tokens.cache_read = Some(0);
            o.tokens.cache_write = Some(0);
            crate::usage::pricing::Catalogue::bundled_catalogue().and_then(|c| c.price(&o).cost_nanos)
        };
        let chosen = cheapest_model(&acct).unwrap();
        let cost = price(&chosen).expect("the chosen model is priced, so the pricing branch ran");
        for model in acct.public_models() {
            assert!(price(&model).is_none_or(|other| other >= cost), "{model} is cheaper than {chosen}");
        }
    }

    #[tokio::test]
    async fn removing_a_sign_in_waits_for_refresh_and_invalidates_old_saves() {
        let dir = std::env::temp_dir().join(format!("fusebox-remove-refresh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("account.json");
        std::fs::write(
            &path,
            json!({"type":"codex", "access_token":"old", "refresh_token":"refresh", "account_id":"workspace"})
                .to_string(),
        )
        .unwrap();
        let app =
            App::new(Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() }, dir.join("config.yaml"));
        let account = app.pool.all()[0].clone();
        let refreshing = account.refresh_lock.clone().lock_owned().await;
        let mut deleting = tokio::spawn({
            let app = app.clone();
            let id = account.id.clone();
            async move { delete_account(State(app), Path(id)).await }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut deleting).await.is_err(),
            "deletion must wait until a rotating token has been saved"
        );
        let Credential::OAuth(mut credential) = account.cred.read().clone() else { unreachable!() };
        credential.access_token = "rotated".into();
        assert!(oauth::publish_refreshed(&account, credential.clone(), vec![]));
        drop(refreshing);
        assert_eq!(deleting.await.unwrap().status(), StatusCode::OK);
        assert!(!path.exists());
        assert!(app.pool.get(&account.id).is_none());
        // Work that selected the old allocation before deletion cannot recreate it.
        assert!(!oauth::publish_refreshed(&account, credential, vec![]));
        assert!(!path.exists());
        app.reload_accounts();
        assert!(app.pool.all().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn api_key_switches_survive_reload_and_restart() {
        let dir = std::env::temp_dir().join(format!("fusebox-key-switches-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config {
            auth_dir: dir.to_string_lossy().into(),
            claude_api_key: vec![crate::config::KeyEntry {
                api_key: "synthetic-claude-key".into(),
                ..Default::default()
            }],
            openai_compatibility: vec![
                crate::config::CompatEntry {
                    name: "compatible".into(),
                    base_url: "http://127.0.0.1:1/v1".into(),
                    api_keys: vec!["synthetic-compat-a".into(), "synthetic-compat-b".into()],
                    ..Default::default()
                },
                crate::config::CompatEntry {
                    name: "keyless".into(),
                    base_url: "http://127.0.0.1:2/v1".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let app = App::new(cfg.clone(), dir.join("config.yaml"));
        let ids: Vec<_> = app.pool.all().iter().map(|a| a.id.clone()).collect();
        assert_eq!(ids.len(), 4);
        for id in &ids {
            assert_eq!(
                toggle_account(State(app.clone()), Path(id.clone()), Json(ToggleBody { disabled: true }))
                    .await
                    .status(),
                StatusCode::OK
            );
            app.reload_accounts();
            assert!(app.pool.get(id).unwrap().state.lock().disabled, "reload re-enabled {id}");
        }
        // A changed configuration may replace Account allocations too.
        cfg.claude_api_key[0].priority = 10;
        cfg.openai_compatibility[0].priority = 10;
        app.set_config(cfg.clone());
        let restarted = App::new(cfg.clone(), dir.join("config.yaml"));
        for id in &ids {
            assert!(app.pool.get(id).unwrap().state.lock().disabled);
            assert!(restarted.pool.get(id).unwrap().state.lock().disabled, "restart re-enabled {id}");
        }
        // Enabling one compatible key leaves its sibling disabled.
        assert_eq!(
            toggle_account(State(restarted), Path(ids[1].clone()), Json(ToggleBody { disabled: false })).await.status(),
            StatusCode::OK
        );
        let restarted = App::new(cfg, dir.join("config.yaml"));
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(restarted.pool.get(id).unwrap().state.lock().disabled, i != 1);
        }
        let saved = std::fs::read_to_string(dir.join(".disabled-api-keys.state")).unwrap();
        assert!(!saved.contains("synthetic-"), "the switch state must not contain API keys");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.join(".disabled-api-keys.state")).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_billing_day_set_by_hand_is_kept_in_the_file_and_shown_as_the_renewal() {
        let dir = std::env::temp_dir().join(format!("fusebox-billing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, body: Value| std::fs::write(dir.join(name), body.to_string()).unwrap();
        file("claude-a.json", json!({"type":"claude","access_token":"a","refresh_token":"b","email":"a@example.test"}));
        file("codex-c.json", json!({"type":"codex","access_token":"c","refresh_token":"d","email":"c@example.test"}));
        file("meta-m.json", json!({"type":"meta","api_key":"m","refresh_token":"r","email":"m@example.test"}));
        let app = App::new(
            Config {
                auth_dir: dir.to_string_lossy().into(),
                claude_api_key: vec![crate::config::KeyEntry { api_key: "k".into(), ..Default::default() }],
                ..Default::default()
            },
            dir.join("config.yaml"),
        );
        let by = |file: &str| app.pool.all().into_iter().find(|a| a.id == format!("file:{file}")).unwrap();
        let key = app.pool.all().into_iter().find(|a| a.path.is_none()).unwrap();
        app.pool.get("file:claude-a.json").unwrap().state.lock().quota.plan = Some("pro".into());
        let set = |id: String, body: Value| {
            let app = app.clone();
            async move {
                let body: BillingBody = serde_json::from_value(body).unwrap();
                set_billing(State(app), Path(id), Json(body)).await.status()
            }
        };
        let today = chrono::Local::now().date_naive();
        let date = |d: chrono::NaiveDate| d.format("%Y-%m-%d").to_string();
        let soon = today + chrono::Duration::days(10);
        assert_eq!(set(by("claude-a.json").id.clone(), json!({ "date": date(soon) })).await, StatusCode::OK);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("claude-a.json")).unwrap()).unwrap();
        assert_eq!(saved["billing"], json!({ "date": date(soon), "period": "monthly", "plan": "pro" }));
        assert_eq!(saved["refresh_token"], "b", "the rest of the file is kept");
        let shown = by("claude-a.json").snapshot();
        assert_eq!(shown["takes_billing"], true);
        assert_eq!(shown["billing"]["plan_changed"], false);
        let renewal = &shown["quota"]["renewal"];
        assert_eq!((renewal["manual"].as_bool(), renewal["estimated"].as_bool()), (Some(true), Some(false)));
        let at = chrono::DateTime::parse_from_rfc3339(renewal["at"].as_str().unwrap()).unwrap();
        assert_eq!(at.with_timezone(&chrono::Local).date_naive(), soon);
        // A plan change keeps the day but makes it an estimate to check.
        by("claude-a.json").state.lock().quota.plan = Some("max_5x".into());
        let shown = by("claude-a.json").snapshot();
        assert_eq!(
            (shown["billing"]["plan_changed"].as_bool(), shown["quota"]["renewal"]["estimated"].as_bool()),
            (Some(true), Some(true))
        );
        // Yearly is Claude Pro's alone, and a date is at most one period away.
        let year = today + chrono::Duration::days(200);
        assert_eq!(set(by("claude-a.json").id.clone(), json!({ "date": date(year) })).await, StatusCode::BAD_REQUEST);
        assert_eq!(
            set(by("claude-a.json").id.clone(), json!({ "date": date(year), "period": "yearly" })).await,
            StatusCode::OK
        );
        assert_eq!(
            set(by("meta-m.json").id.clone(), json!({ "date": date(soon), "period": "yearly" })).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            set(by("meta-m.json").id.clone(), json!({ "date": date(soon), "ends": true })).await,
            StatusCode::OK
        );
        assert_eq!(by("meta-m.json").snapshot()["quota"]["renewal"]["ends"], true);
        // ChatGPT and API keys give no file to keep it in, or a date of their own.
        assert_eq!(set(by("codex-c.json").id.clone(), json!({ "date": date(soon) })).await, StatusCode::BAD_REQUEST);
        assert_eq!(set(key.id.clone(), json!({ "date": date(soon) })).await, StatusCode::BAD_REQUEST);
        assert_eq!(by("codex-c.json").snapshot()["takes_billing"], false);
        // Clearing it leaves no field behind.
        assert_eq!(set(by("claude-a.json").id.clone(), json!({ "date": null })).await, StatusCode::OK);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("claude-a.json")).unwrap()).unwrap();
        assert!(saved.get("billing").is_none());
        assert!(by("claude-a.json").snapshot()["quota"].get("renewal").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_unsaved_key_switch_returns_an_error_and_keeps_the_previous_state() {
        let dir = std::env::temp_dir().join(format!("fusebox-key-switch-error-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = App::new(
            Config {
                auth_dir: dir.to_string_lossy().into(),
                codex_api_key: vec![crate::config::KeyEntry { api_key: "synthetic".into(), ..Default::default() }],
                ..Default::default()
            },
            dir.join("config.yaml"),
        );
        let account = app.pool.all()[0].clone();
        let state_path = dir.join(".disabled-api-keys.state");
        // A directory at the destination reliably rejects replacement on every OS.
        std::fs::create_dir(&state_path).unwrap();
        assert_eq!(
            toggle_account(State(app.clone()), Path(account.id.clone()), Json(ToggleBody { disabled: true }))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(!account.state.lock().disabled);
        app.reload_accounts();
        assert!(!app.pool.get(&account.id).unwrap().state.lock().disabled);
        std::fs::remove_dir(&state_path).unwrap();
        assert_eq!(
            toggle_account(State(app.clone()), Path(account.id.clone()), Json(ToggleBody { disabled: true }))
                .await
                .status(),
            StatusCode::OK
        );
        assert!(account.state.lock().disabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_new_sign_in_replaces_the_revoked_tokens_even_while_they_refresh() {
        let dir = std::env::temp_dir().join(format!("fusebox-sign-in-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("claude-d204ac98-x@example.test.json");
        std::fs::write(
            &old,
            json!({"type":"claude","access_token":"old","refresh_token":"revoked","email":"x@example.test",
                "account_uuid":"u1","expired":"2000-01-01T00:00:00Z"})
            .to_string(),
        )
        .unwrap();
        let app =
            App::new(Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() }, dir.join("config.yaml"));
        let acct = app.pool.all()[0].clone();
        let id = acct.id.clone();
        // A refresh of the revoked token is under way when the new sign-in arrives.
        let refreshing = acct.refresh_lock.clone().lock_owned().await;
        let fresh = crate::accounts::OAuth {
            access_token: "new".into(),
            refresh_token: "fresh".into(),
            email: Some("x@example.test".into()),
            account_id: Some("u1".into()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(8)),
            ..Default::default()
        };
        let saving = tokio::spawn({
            let app = app.clone();
            async move { save_sign_in(&app, Provider::Claude, &fresh, "claude-x@example.test.json", &[]).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!saving.is_finished(), "the save waits for the refresh");
        // The refresh ends refused for good: the account waits for a sign-in.
        {
            let mut hold =
                crate::accounts::RefreshHold::new("revoked", "OAuth endpoint returned HTTP 400 (invalid_grant)".into());
            let mut st = acct.state.lock();
            st.set_error(hold.error_text());
            hold.error_id = st.last_error_id(chrono::Utc::now()).map(String::from);
            st.refresh_hold = Some(hold);
        }
        assert!(acct.held_out());
        drop(refreshing);
        saving.await.unwrap().unwrap();
        let all = app.pool.all();
        assert_eq!(all.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), [id.as_str()], "one account, same ID");
        let Credential::OAuth(o) = all[0].cred.read().clone() else { panic!() };
        assert_eq!((o.access_token.as_str(), o.refresh_token.as_str()), ("new", "fresh"));
        assert_eq!(all[0].state.lock().last_error(chrono::Utc::now()), None, "the old sign-in's error is over");
        assert!(!all[0].held_out(), "the new refresh token lifts the hold");
        oauth::ensure_fresh(&app, &all[0], chrono::Duration::minutes(5), false).await.unwrap();
        assert!(all[0].state.lock().refresh_hold.is_none());
        assert!(!dir.join("claude-x@example.test.json").exists());
        // Other errors are not the sign-in's to clear.
        all[0].state.lock().set_error("500: upstream exploded");
        let again = crate::accounts::OAuth { refresh_token: "fresher".into(), ..o };
        save_sign_in(&app, Provider::Claude, &again, "claude-x@example.test.json", &[]).await.unwrap();
        assert_eq!(app.pool.all()[0].state.lock().last_error(chrono::Utc::now()), Some("500: upstream exploded"));
        // A passing refresh failure is: the sign-in brings a working token.
        app.pool.all()[0]
            .state
            .lock()
            .set_error("refresh failed: OAuth endpoint returned HTTP 503 (temporarily_unavailable)");
        let latest = crate::accounts::OAuth { refresh_token: "freshest".into(), ..again };
        save_sign_in(&app, Provider::Claude, &latest, "claude-x@example.test.json", &[]).await.unwrap();
        assert_eq!(app.pool.all()[0].state.lock().last_error(chrono::Utc::now()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn signing_in_again_waits_for_pending_credential_writes() {
        let dir = std::env::temp_dir().join(format!("fusebox-sign-in-save-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("account.json");
        std::fs::write(
            &path,
            json!({"type":"codex", "access_token":"old", "refresh_token":"old-refresh", "account_id":"workspace"})
                .to_string(),
        )
        .unwrap();
        let app =
            App::new(Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() }, dir.join("config.yaml"));
        let account = app.pool.all()[0].clone();
        let Credential::OAuth(old) = account.cred.read().clone() else { unreachable!() };
        // A failed disk write leaves the old grant's rotated tokens to save later.
        let obstacle = path.with_extension("json.tmp");
        std::fs::create_dir(&obstacle).unwrap();
        assert!(oauth::publish_refreshed(
            &account,
            crate::accounts::OAuth {
                access_token: "rotated".into(),
                refresh_token: "rotated-refresh".into(),
                ..old.clone()
            },
            vec![],
        ));
        std::fs::remove_dir(obstacle).unwrap();
        let mut pending = account.pending_oauth_save.lock();
        assert!(pending.is_some());
        let fresh =
            crate::accounts::OAuth { access_token: "signed-in".into(), refresh_token: "fresh-grant".into(), ..old };
        let (started, start) = std::sync::mpsc::channel();
        let (finished, finish) = std::sync::mpsc::channel();
        let saving = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            started.send(()).unwrap();
            let result = runtime.block_on(save_sign_in(&app, Provider::Codex, &fresh, "account.json", &[]));
            let _ = finished.send(());
            result
        });
        start.recv().unwrap();
        assert!(finish.recv_timeout(Duration::from_millis(50)).is_err(), "the pending writer still owns the file");
        // Complete the deferred write under its normal lock. The new grant must
        // be written afterwards, or this retry restores the superseded tokens.
        let deferred = pending.as_ref().unwrap();
        write_oauth_file(&path, Provider::Codex, &deferred.credential, &[]).unwrap();
        *pending = None;
        drop(pending);
        saving.join().unwrap().unwrap();
        let disk: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(disk["access_token"], "signed-in");
        assert_eq!(disk["refresh_token"], "fresh-grant");
    }

    #[tokio::test]
    async fn a_sign_in_never_overwrites_another_accounts_file() {
        let dir = std::env::temp_dir().join(format!("fusebox-sign-in-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let app =
            App::new(Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() }, dir.join("config.yaml"));
        let oauth = |id: &str, email: &str| crate::accounts::OAuth {
            access_token: format!("FAKE_ACCESS_{id}"),
            refresh_token: format!("FAKE_REFRESH_{id}"),
            email: Some(email.into()),
            account_id: Some(id.into()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(8)),
            ..Default::default()
        };
        let hex = |p: Provider, o: &crate::accounts::OAuth| Credential::OAuth(o.clone()).identity(p)[..8].to_string();
        let token = |path: &std::path::Path| {
            let saved: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            saved["access_token"].as_str().unwrap().to_string()
        };
        let cases = [
            // `file_safe` writes both `a+b@x` and `a_b@x` as `a_b@x`.
            (
                Provider::Claude,
                oauth("u1", "a_b@example.test"),
                oauth("u2", "a+b@example.test"),
                "claude-a_b@example.test",
            ),
            // One email, two ChatGPT workspaces on the same plan.
            (
                Provider::Codex,
                oauth("w1", "w@example.test"),
                oauth("w2", "w@example.test"),
                "codex-w@example.test-plus",
            ),
        ];
        for (provider, first, second, stem) in cases {
            let name = format!("{stem}.json");
            let first_path = save_sign_in(&app, provider, &first, &name, &[]).await.unwrap();
            assert_eq!(first_path, dir.join(&name));
            let second_path = save_sign_in(&app, provider, &second, &name, &[]).await.unwrap();
            assert_eq!(second_path, dir.join(format!("{stem}-{}.json", hex(provider, &second))));
            assert_eq!(token(&first_path), "FAKE_ACCESS_".to_string() + first.account_id.as_deref().unwrap());
            assert_eq!(token(&second_path), "FAKE_ACCESS_".to_string() + second.account_id.as_deref().unwrap());
            // Signing in again finds each account's own file.
            let again = crate::accounts::OAuth { access_token: "FAKE_AGAIN".into(), ..second.clone() };
            assert_eq!(save_sign_in(&app, provider, &again, &name, &[]).await.unwrap(), second_path);
            assert_eq!(save_sign_in(&app, provider, &first, &name, &[]).await.unwrap(), first_path);
            assert_eq!(token(&second_path), "FAKE_AGAIN");
        }
        assert_eq!(app.pool.all().len(), 4, "four accounts, none overwritten");
        // A file under the suffixed name holding yet another account is kept as well.
        let third = oauth("w3", "w@example.test");
        let squatter = dir.join(format!("codex-w@example.test-plus-{}.json", hex(Provider::Codex, &third)));
        std::fs::write(
            &squatter,
            json!({"type":"codex","access_token":"FAKE_SQUATTER","refresh_token":"FAKE_R","email":"w@example.test",
                "account_id":"w9"})
            .to_string(),
        )
        .unwrap();
        let full = Credential::OAuth(third.clone()).identity(Provider::Codex);
        let third_path =
            save_sign_in(&app, Provider::Codex, &third, "codex-w@example.test-plus.json", &[]).await.unwrap();
        assert_eq!(third_path, dir.join(format!("codex-w@example.test-plus-{}.json", &full[..16])));
        assert_eq!(token(&squatter), "FAKE_SQUATTER");
        assert_eq!(token(&third_path), "FAKE_ACCESS_w3");
        // One email is one Claude account: a new UUID for it still signs that file in again.
        let renewed = oauth("u3", "a_b@example.test");
        assert_eq!(
            sign_in_path(&app, Provider::Claude, &renewed, "claude-a_b@example.test.json"),
            dir.join("claude-a_b@example.test.json")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn signing_in_again_reuses_the_accounts_file_whatever_it_is_called() {
        let dir = std::env::temp_dir().join(format!("fusebox-sign-in-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, body: Value| std::fs::write(dir.join(name), body.to_string()).unwrap();
        // Production on 2026-10-31: an older release named this file with a prefix.
        file(
            "claude-d204ac98-x@example.test.json",
            json!({"type":"claude","access_token":"old","refresh_token":"revoked","email":"x@example.test",
                "account_uuid":"u1","expired":"2099-01-01T00:00:00Z","priority":10}),
        );
        file(
            "claude-legacy-old@example.test.json",
            json!({"type":"claude","access_token":"a","refresh_token":"b","email":"old@example.test"}),
        );
        file(
            "codex-w@example.test-plus.json",
            json!({"type":"codex","access_token":"c","refresh_token":"d","email":"w@example.test","account_id":"w1"}),
        );
        let app =
            App::new(Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() }, dir.join("config.yaml"));
        let oauth = |id: &str, email: &str| crate::accounts::OAuth {
            access_token: "new".into(),
            refresh_token: "fresh".into(),
            email: Some(email.into()),
            account_id: Some(id.into()),
            ..Default::default()
        };
        let path = |p: Provider, o: &crate::accounts::OAuth, name: &str| sign_in_path(&app, p, o, name);
        let x = oauth("u1", "x@example.test");
        assert_eq!(
            path(Provider::Claude, &x, "claude-x@example.test.json"),
            dir.join("claude-d204ac98-x@example.test.json")
        );
        let other = oauth("u9", "y@example.test");
        assert_eq!(
            path(Provider::Claude, &other, "claude-y@example.test.json"),
            dir.join("claude-y@example.test.json")
        );
        let legacy = oauth("u5", "old@example.test");
        assert_eq!(
            path(Provider::Claude, &legacy, "claude-old@example.test.json"),
            dir.join("claude-legacy-old@example.test.json"),
            "a Claude file without its UUID is found by email"
        );
        // A ChatGPT email can have several workspaces: only the same account ID counts, and
        // another workspace gets a file of its own rather than overwriting this one.
        let workspace = oauth("w2", "w@example.test");
        let hex = &Credential::OAuth(workspace.clone()).identity(Provider::Codex)[..8];
        assert_eq!(
            path(Provider::Codex, &workspace, "codex-w@example.test-plus.json"),
            dir.join(format!("codex-w@example.test-plus-{hex}.json"))
        );
        let same = oauth("w1", "w@example.test");
        assert_eq!(
            path(Provider::Codex, &same, "codex-w@example.test-pro.json"),
            dir.join("codex-w@example.test-plus.json")
        );
        assert_eq!(path(Provider::Claude, &same, "claude-w@example.test.json"), dir.join("claude-w@example.test.json"));

        // Signing in again keeps the account's ID and settings and replaces only its tokens.
        let before: Vec<String> = app.pool.all().iter().map(|a| a.id.clone()).collect();
        let target = path(Provider::Claude, &x, "claude-x@example.test.json");
        write_oauth_file(&target, Provider::Claude, &x, &[]).unwrap();
        app.reload_accounts();
        let after: Vec<String> = app.pool.all().iter().map(|a| a.id.clone()).collect();
        assert_eq!(after, before, "no second account");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!((saved["refresh_token"].as_str(), saved["priority"].as_i64()), (Some("fresh"), Some(10)));
        // Where the usual name already holds the account too, that file is the one used.
        file(
            "claude-x@example.test.json",
            json!({"type":"claude","access_token":"e","refresh_token":"f","email":"x@example.test","account_uuid":"u1"}),
        );
        app.reload_accounts();
        assert_eq!(path(Provider::Claude, &x, "claude-x@example.test.json"), dir.join("claude-x@example.test.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clearing_an_account_error_is_authenticated_scoped_and_race_safe() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let app = App::new(
            Config {
                auth_dir: "/nonexistent".into(),
                management_key: "management-only".into(),
                api_keys: vec!["inference-only".into()],
                claude_api_key: vec![crate::config::KeyEntry { api_key: "mock-only".into(), ..Default::default() }],
                ..Default::default()
            },
            "/nonexistent/config.yaml".into(),
        );
        let account = app.pool.all()[0].clone();
        let now = chrono::Utc::now();
        {
            let mut state = account.state.lock();
            state.cooldowns.insert("claude-opus-5-5".into(), now + chrono::Duration::minutes(1));
            state.quota_cooldowns.insert("*".into(), now + chrono::Duration::hours(1));
            state.quota.set(
                vec![crate::quota::Window {
                    name: "week".into(),
                    used: 100.0,
                    resets_at: Some(now + chrono::Duration::hours(1)),
                    model: None,
                }],
                None,
            );
            state.counters.requests = 19;
            state.strikes = 3;
            state.disabled = true;
            state.set_error("400: billing restriction");
        }
        let before = account.snapshot();
        let old_id = before["last_error_id"].as_str().unwrap().to_string();
        let service = router(app.clone()).with_state(app.clone());
        let post = |key: Option<&str>, body: Value, id: &str| {
            let mut request = Request::builder()
                .method("POST")
                .uri(format!("/accounts/{id}/error/clear"))
                .header("content-type", "application/json");
            if let Some(key) = key {
                request = request.header("authorization", format!("Bearer {key}"));
            }
            let mut request = request.body(Body::from(body.to_string())).unwrap();
            request.extensions_mut().insert(ConnectInfo("192.0.2.1:1234".parse::<SocketAddr>().unwrap()));
            service.clone().oneshot(request)
        };
        let body = json!({"error_id":old_id});
        assert_eq!(post(None, body.clone(), &account.id).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            post(Some("inference-only"), body.clone(), &account.id).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(account.snapshot()["last_error_id"], before["last_error_id"]);
        assert_eq!(
            post(Some("management-only"), json!({}), &account.id).await.unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post(Some("management-only"), json!({"error_id":"invalid"}), &account.id).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post(Some("management-only"), body.clone(), "missing").await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

        // Repeated identical messages are distinct occurrences.
        account.state.lock().set_error("400: billing restriction");
        let newer_id = account.snapshot()["last_error_id"].as_str().unwrap().to_string();
        assert_ne!(old_id, newer_id);
        assert_eq!(post(Some("management-only"), body, &account.id).await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(account.snapshot()["last_error_id"], newer_id);
        let mut events = app.live.subscribe();
        let body = json!({"error_id":newer_id});
        let response = post(Some("management-only"), body.clone(), &account.id).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 65536).await.unwrap();
        let after: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(after["last_error"].is_null());
        assert!(after["last_error_id"].is_null());
        for field in ["cooldowns", "cooldown_kinds", "quota", "counters", "disabled"] {
            assert_eq!(after[field], before[field], "clearing an error preserves {field}");
        }
        assert_eq!(account.state.lock().strikes, 3);
        assert_eq!(app.stats.recent.lock().len(), 0, "no inference or request-history entry is generated");
        let event: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
        assert_eq!(event["type"], "accounts");
        assert_eq!(
            post(Some("management-only"), body, &account.id).await.unwrap().status(),
            StatusCode::OK,
            "duplicate clears are harmless"
        );

        // An ordinary error with no cooldown must be dismissible too.
        {
            let mut state = account.state.lock();
            state.cooldowns.clear();
            state.quota_cooldowns.clear();
            state.quota = Default::default();
            state.set_error("400: third-party billing");
        }
        let body = json!({"error_id":account.snapshot()["last_error_id"]});
        assert_eq!(post(Some("management-only"), body, &account.id).await.unwrap().status(), StatusCode::OK);
        assert!(account.snapshot()["last_error"].is_null());
    }

    #[tokio::test]
    async fn requests_through_a_local_proxy_need_the_management_key() {
        let app = App::new(
            Config { auth_dir: "/nonexistent".into(), ..Default::default() },
            "/nonexistent/config.yaml".into(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let service = router(app.clone()).with_state(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
        let client = reqwest::Client::new();
        let status = |header: Option<(&'static str, &'static str)>, key: Option<&'static str>| {
            let mut req = client.get(format!("{origin}/requests"));
            if let Some((name, value)) = header {
                req = req.header(name, value);
            }
            if let Some(key) = key {
                req = req.bearer_auth(key);
            }
            async move { req.send().await.unwrap().status().as_u16() }
        };
        let tailscale = Some(("tailscale-user-login", "someone@example.com"));
        let nginx = Some(("x-forwarded-for", "100.64.0.7"));

        assert_eq!(status(None, None).await, 200, "localhost needs no key");
        assert_eq!(status(tailscale, None).await, 403);
        assert_eq!(status(nginx, None).await, 403);
        assert_eq!(status(Some(("forwarded", "for=192.0.2.60")), None).await, 403);

        let mut cfg = (*app.cfg()).clone();
        cfg.management_key = "secret".into();
        app.set_config(cfg.clone());
        assert_eq!(status(nginx, None).await, 401);
        assert_eq!(status(nginx, Some("secret")).await, 200);
        cfg.management_allow_remote = Some(false);
        app.set_config(cfg);
        assert_eq!(status(nginx, Some("secret")).await, 403, "a proxied request is remote");
        assert_eq!(status(None, Some("secret")).await, 200);
        server.abort();
    }

    #[tokio::test]
    async fn faults_are_listed_and_streamed_when_they_change() {
        use futures::StreamExt;

        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            management_key: "secret".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "mock-only".into(), ..Default::default() }],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let account = app.pool.all()[0].clone();
        account.state.lock().set_error("upstream exploded");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = router(app.clone()).with_state(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });

        let client = reqwest::Client::new();
        let proxied = client.get(format!("http://{addr}/faults")).header("x-forwarded-for", "100.64.0.7");
        assert_eq!(proxied.send().await.unwrap().status(), 401, "faults need the management key");
        let listed: Value = client
            .get(format!("http://{addr}/faults"))
            .header("x-forwarded-for", "100.64.0.7")
            .bearer_auth("secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let fault = &listed.as_array().unwrap()[0];
        assert_eq!((fault["kind"].as_str(), fault["level"].as_str()), (Some("error"), Some("err")));
        assert_eq!(
            (fault["account_id"].as_str(), fault["detail"].as_str()),
            (Some(account.id.as_str()), Some("upstream exploded"))
        );

        let mut request =
            tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(format!("ws://{addr}/live"))
                .unwrap();
        request.headers_mut().insert("authorization", "Bearer secret".parse().unwrap());
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        // Waits for a faults message with this list (the ticker's first broadcast may repeat
        // the state the socket started with).
        let mut faults_become = async |want: &Value, what: &str| loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
                .await
                .unwrap_or_else(|_| panic!("{what}"))
                .unwrap()
                .unwrap();
            let msg: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if msg["type"] == "faults" && msg["data"] == *want {
                return msg["dismissed"].clone();
            }
        };
        faults_become(&listed, "a new socket starts with every fault").await;

        // Dismissed, the fault leaves the list everywhere, and comes back when restored.
        let post = |path: &str, body: Value| {
            client
                .post(format!("http://{addr}/{path}"))
                .header("x-forwarded-for", "100.64.0.7")
                .bearer_auth("secret")
                .json(&body)
                .send()
        };
        let get = |path: &str| {
            let request = client.get(format!("http://{addr}/{path}")).header("x-forwarded-for", "100.64.0.7");
            async move { request.bearer_auth("secret").send().await.unwrap().json::<Value>().await.unwrap() }
        };
        let key = fault["key"].clone();
        assert_eq!(post("faults/dismiss", json!({"key": "error:nobody"})).await.unwrap().status(), 404);
        assert_eq!(post("faults/dismiss", json!({"key": key})).await.unwrap().status(), 200);
        assert_eq!(faults_become(&json!([]), "a dismissed fault leaves the live list").await, listed);
        assert_eq!(get("faults").await, json!([]));
        assert_eq!(get("faults/dismissed").await, listed);
        assert_eq!(post("faults/restore", json!({"key": key})).await.unwrap().status(), 200);
        assert_eq!(faults_become(&listed, "a restored fault is listed again").await, json!([]));
        assert_eq!(get("faults/dismissed").await, json!([]));

        account.state.lock().clear_error();
        faults_become(&json!([]), "a cleared fault is sent at once").await;
        server.abort();
    }

    #[tokio::test]
    async fn the_overview_pools_subscriptions_as_the_pace_faults_do() {
        // Keys reporting usage limits count as subscriptions, as on the dashboard.
        let key = |k: &str| crate::config::KeyEntry { api_key: k.into(), ..Default::default() };
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![key("one"), key("two")],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let resets = chrono::Utc::now() + chrono::Duration::days(3);
        for (a, used) in app.pool.all().iter().zip([90.0, 60.0]) {
            a.state.lock().quota.windows =
                vec![crate::quota::Window { name: "week".into(), used, resets_at: Some(resets), model: None }];
        }
        let Json(view) = overview(State(app.clone())).await;
        let [pool] = view["pools"].as_array().unwrap().as_slice() else { panic!("one pool: {}", view["pools"]) };
        assert_eq!((pool["provider"].as_str(), pool["window"].as_str()), (Some("codex"), Some("week")));
        assert_eq!(
            (pool["accounts"].as_u64(), pool["reported"].as_u64(), pool["used"].as_f64()),
            (Some(2), Some(2), Some(75.0))
        );
        assert_eq!((pool["priced"].as_bool(), pool["runs_out_early"].as_bool()), (Some(false), Some(true)));
        assert_eq!(pool["until"], resets.to_rfc3339());
        let faults = crate::push::current_faults(&app);
        let pace: Vec<&Value> = faults.as_array().unwrap().iter().filter(|f| f["kind"] == "pace").collect();
        assert_eq!(pace.len(), 1);
        assert_eq!(
            (pace[0]["key"].as_str(), pace[0]["until"].as_str()),
            (Some("pace:pool:codex:week"), pool["until"].as_str())
        );
    }

    #[test]
    fn load_reports_live_and_ongoing_sessions_per_account() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "mock-only".into(), ..Default::default() }],
            ..Default::default()
        };
        let mut app = App::new(cfg.clone(), "/nonexistent/config.yaml".into());
        Arc::get_mut(&mut app).unwrap().sessions = Arc::new(crate::affinity::Sessions::memory());
        assert_eq!(account_load(&app), json!({}), "idle accounts are left out");
        let (account, _) = app.sessions.pick(&app.pool, &cfg, "gpt-6.1-sol", Some("task"), &[], None).unwrap();
        assert_eq!(account_load(&app)[&account.id], json!({ "in_flight": 0, "sessions": 1, "ongoing_sessions": 1 }));
    }

    #[tokio::test]
    async fn pinned_session_activity_preserves_missing_and_partial_usage() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "mock-only".into(), ..Default::default() }],
            ..Default::default()
        };
        let mut app = App::new(cfg.clone(), "/nonexistent/config.yaml".into());
        Arc::get_mut(&mut app).unwrap().sessions = Arc::new(crate::affinity::Sessions::memory());
        let model = "gpt-6.1-sol";
        let mut account_id = String::new();
        for (session, cached) in [("mixed", 0), ("mixed", 40), ("missing", 0)] {
            let (account, _) = app.sessions.pick(&app.pool, &cfg, model, Some(session), &[], None).unwrap();
            account_id.clone_from(&account.id);
            let mut tracker = crate::proxy::Tracker::new(&app, crate::ir::Format::Responses, true, "http", model);
            tracker.session(Some(session), Some("thread-id"), &cfg);
            tracker.attempt(&account);
            tracker.finish(499, &crate::ir::Usage { cache_read: cached, ..Default::default() }, None);
        }
        let response = account_activity(State(app), Path(account_id)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        let sessions = payload["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 2);
        let mixed = sessions.iter().find(|s| s["session"] == "mixed").unwrap();
        assert_eq!((mixed["requests"].as_u64(), mixed["cache_tokens"].as_u64()), (Some(2), Some(40)));
        assert_eq!((mixed["usage_missing"].as_u64(), mixed["usage_partial"].as_u64()), (Some(1), Some(1)));
        let missing = sessions.iter().find(|s| s["session"] == "missing").unwrap();
        assert_eq!((missing["requests"].as_u64(), missing["cache_tokens"].as_u64()), (Some(1), Some(0)));
        assert_eq!((missing["usage_missing"].as_u64(), missing["usage_partial"].as_u64()), (Some(1), Some(0)));
    }

    #[tokio::test]
    async fn key_edits_fall_back_to_a_rewrite_when_formatting_cannot_be_kept() {
        let dir = std::env::temp_dir().join(format!("fusebox-edit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        let original = format!(
            "# indentless list\nauth-dir: {}\nclaude-api-key:\n- api-key: first\n  headers: {{X-Team: core}}\n",
            dir.display()
        );
        std::fs::write(&path, &original).unwrap();
        let app = App::new(Config::parse(&original).unwrap(), path.clone());
        let response = edit_config(&app, |doc| {
            crate::compat::add_key(
                doc,
                &crate::compat::NewKey {
                    group: "claude",
                    api_key: "second",
                    base_url: None,
                    models: vec![],
                    name: None,
                },
            )
        });
        assert_eq!(response.status(), StatusCode::OK);
        let cfg = Config::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(cfg.claude_api_key.len(), 2);
        assert_eq!(cfg.claude_api_key[0].headers["X-Team"], "core");
        assert_eq!(std::fs::read_to_string(dir.join("config.yaml.bak")).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn structured_saves_validate_and_reject_stale_edits() {
        let dir = std::env::temp_dir().join(format!("fusebox-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        let original = format!("# Keep this comment\nport: 8317 # port note\nauth-dir: {}\n", dir.display());
        std::fs::write(&path, &original).unwrap();
        let app = App::new(Config::parse(&original).unwrap(), path.clone());
        let version = crate::config_editor::revision(&original);
        let response = patch_settings(
            State(app.clone()),
            Json(SettingsBody {
                revision: version.clone(),
                changes: json!({"port": 70000}).as_object().unwrap().clone(),
                dry_run: false,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let response = patch_settings(
            State(app.clone()),
            Json(SettingsBody {
                revision: version.clone(),
                changes: json!({"port": 9000}).as_object().unwrap().clone(),
                dry_run: false,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("# Keep this comment"));
        assert!(saved.contains("# port note"));
        let response = patch_settings(
            State(app.clone()),
            Json(SettingsBody {
                revision: version,
                changes: json!({"request-retry": 4}).as_object().unwrap().clone(),
                dry_run: false,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        let response = patch_settings(
            State(app.clone()),
            Json(SettingsBody {
                revision: crate::config_editor::revision(&saved),
                changes: json!({"request-retry": 4}).as_object().unwrap().clone(),
                dry_run: false,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let response: Value =
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(response["restart_fields"], json!(["port"]));
        assert_eq!(response["values"]["request-retry"], json!(4));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bcrypt_management_keys() {
        let hash = bcrypt::hash("open sesame", 4).unwrap();
        assert!(management_key_matches("open sesame", &hash));
        assert!(management_key_matches("open sesame", &hash));
        assert!(!management_key_matches("wrong", &hash));
        assert!(management_key_matches("plain", "plain"));
        assert!(!management_key_matches("plain", "other"));
    }

    #[test]
    fn a_shared_key_named_later_keeps_its_history_under_the_name() {
        let hash = crate::affinity::scope_for_key(Some("fbx_was_shared"));
        let other = crate::affinity::scope_for_key(Some("fbx_still_shared"));
        let mut cfg = Config { api_keys: vec!["fbx_still_shared".into()], ..Default::default() };
        assert_eq!(client_label(&cfg, &hash), format!("Shared key {}…", &hash[..8]));
        cfg.named_clients = vec![crate::config::NamedClient {
            id: "macbook".into(),
            label: "MacBook Pro".into(),
            key: "fbx_was_shared".into(),
            ..Default::default()
        }];
        assert_eq!(client_label(&cfg, "macbook"), "MacBook Pro");
        assert_eq!(client_label(&cfg, &hash), "MacBook Pro (before naming)");
        assert_eq!(client_label(&cfg, &format!("key:{}", &hash[..12])), "MacBook Pro (before naming)");
        assert_eq!(client_label(&cfg, &other), format!("Shared key {}…", &other[..8]));
        assert_eq!(client_label(&cfg, "key:"), "Shared key …", "an empty prefix names nobody");
    }

    #[tokio::test]
    async fn re_sign_in_keeps_antigravity_watch_only_clears_unlinked_disable_and_preserves_operator_disable() {
        let dir = std::env::temp_dir().join(format!("fusebox-resignin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
        let app = App::new(cfg, dir.join("config.yaml"));

        // 1. Watch-only Antigravity account: a sign-in is refused, and the file stays
        //    watch-only without a Google sign-in.
        let cid = uuid::Uuid::new_v4().to_string();
        let watch_path = dir.join("antigravity-watch.json");
        let watch_file = json!({"type":"antigravity","email":"watch@example.com","quota_collector":cid}).to_string();
        std::fs::write(&watch_path, &watch_file).unwrap();
        app.reload_accounts();
        let fresh = crate::accounts::OAuth {
            access_token: "fresh-tok".into(),
            refresh_token: "fresh-ref".into(),
            email: Some("watch@example.com".into()),
            ..Default::default()
        };
        let err = save_sign_in(&app, Provider::Antigravity, &fresh, "antigravity-watch.json", &[]).await.unwrap_err();
        assert!(err.to_string().contains(crate::accounts::WATCH_ONLY_SIGN_IN), "{err:#}");
        assert_eq!(std::fs::read_to_string(&watch_path).unwrap(), watch_file, "the watch-only file is untouched");
        let acct = app.pool.get("file:antigravity-watch.json").unwrap();
        assert_eq!(acct.watch.as_deref(), Some(cid.as_str()));
        assert!(
            matches!(&*acct.cred.read(), Credential::OAuth(o) if o.access_token.is_empty() && o.refresh_token.is_empty()),
            "no Google sign-in is loaded"
        );

        // 2. After Stop watching (marker gone, disabled: true, no tokens) a sign-in turns it on.
        crate::accounts::set_file_watch(&watch_path, None).unwrap();
        app.reload_accounts();
        assert!(app.pool.get("file:antigravity-watch.json").unwrap().state.lock().disabled);
        let saved_path =
            save_sign_in(&app, Provider::Antigravity, &fresh, "antigravity-watch.json", &[]).await.unwrap();
        assert_eq!(saved_path, watch_path);
        let acct = app.pool.get("file:antigravity-watch.json").unwrap();
        assert!(acct.watch.is_none());
        assert!(!acct.state.lock().disabled);

        // 3. Ordinary credentialed account with operator's disabled: true keeps disabled: true.
        set_file_disabled(&watch_path, true).unwrap();
        app.reload_accounts();
        assert!(app.pool.get("file:antigravity-watch.json").unwrap().state.lock().disabled);
        save_sign_in(&app, Provider::Antigravity, &fresh, "antigravity-watch.json", &[]).await.unwrap();
        assert!(app.pool.get("file:antigravity-watch.json").unwrap().state.lock().disabled);

        // 4. Only Antigravity can be watch-only: on another provider's file the marker is a
        //    mistake that keeps the account off, and a sign-in removes it.
        let claude_path = dir.join("claude-stray.json");
        std::fs::write(
            &claude_path,
            json!({"type":"claude","email":"c@example.com","quota_collector":cid}).to_string(),
        )
        .unwrap();
        write_sign_in_file(&claude_path, Provider::Claude, &fresh, &[]).unwrap();
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&claude_path).unwrap()).unwrap();
        assert!(raw.get(crate::accounts::WATCH_FIELD).is_none() && raw.get("disabled").is_none());
        assert_eq!(raw["access_token"], "fresh-tok");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_sign_in_never_makes_a_routing_copy_of_a_watch_only_antigravity_account() {
        // Watch-only files that differ from the sign-in in ways an identity match misses:
        // the email's case, a base URL, an account id.
        let cid = uuid::Uuid::new_v4().to_string();
        for watch in [
            json!({"type":"antigravity","email":"Watch@Example.com","quota_collector":cid}),
            json!({"type":"antigravity","email":"watch@example.com","base_url":"https://gw.example","quota_collector":cid}),
            json!({"type":"antigravity","email":"watch@example.com","account_id":"g-123","quota_collector":cid}),
        ] {
            let dir = std::env::temp_dir().join(format!("fusebox-watch-copy-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let app = App::new(
                Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() },
                dir.join("config.yaml"),
            );
            let watch_path = dir.join(format!("antigravity-watch-{}.json", &cid[..8]));
            std::fs::write(&watch_path, watch.to_string()).unwrap();
            app.reload_accounts();
            let fresh = crate::accounts::OAuth {
                access_token: "fresh-tok".into(),
                refresh_token: "fresh-ref".into(),
                email: Some("watch@example.com".into()),
                ..Default::default()
            };
            for name in ["antigravity-watch@example.com.json", &format!("antigravity-watch-{}.json", &cid[..8])] {
                let err = save_sign_in(&app, Provider::Antigravity, &fresh, name, &[]).await.unwrap_err();
                assert!(err.to_string().contains(crate::accounts::WATCH_ONLY_SIGN_IN), "{watch}: {err:#}");
            }
            let files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(files.len(), 1, "{watch}: no second account file: {files:?}");
            assert_eq!(std::fs::read_to_string(&watch_path).unwrap(), watch.to_string());
            app.reload_accounts();
            assert!(app.pool.all().iter().all(|a| a.watch.is_some()), "{watch}: nothing that routes");
            // Another Google account still signs in.
            let other = crate::accounts::OAuth { email: Some("other@example.com".into()), ..fresh.clone() };
            save_sign_in(&app, Provider::Antigravity, &other, "antigravity-other@example.com.json", &[]).await.unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn overview_excludes_watch_only_and_counts_unknown_reset_exhaustion_as_cooling() {
        let dir = std::env::temp_dir().join(format!("fusebox-overview-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cid = uuid::Uuid::new_v4().to_string();
        std::fs::write(
            dir.join("watch.json"),
            json!({"type":"antigravity","email":"w@example.com","quota_collector":cid}).to_string(),
        )
        .unwrap();
        let cfg = Config {
            auth_dir: dir.to_string_lossy().into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "sk-oai".into(), ..Default::default() }],
            ..Default::default()
        };
        let app = App::new(cfg, dir.join("config.yaml"));
        let codex = app.pool.all().into_iter().find(|a| a.provider == Provider::Codex).unwrap();
        codex
            .state
            .lock()
            .quota
            .set(vec![crate::quota::Window { name: "5h".into(), used: 100.0, resets_at: None, model: None }], None);
        let Json(ov) = overview(State(app)).await;
        assert_eq!(ov["accounts"]["total"], 1);
        assert_eq!(ov["accounts"]["disabled"], 0);
        assert_eq!(ov["accounts"]["cooling"], 1);
        assert_eq!(ov["accounts"]["active"], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn overview_counts_skipped_clients_so_the_dashboard_never_calls_fusebox_open() {
        let dir = std::env::temp_dir().join(format!("fusebox-overview-skipped-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::parse("named-clients:\n  - id: a\n    label: A\n    key: \" fbx_a \"\n").unwrap();
        cfg.auth_dir = dir.to_string_lossy().into();
        let app = App::new(cfg, dir.join("config.yaml"));
        let Json(ov) = overview(State(app)).await;
        assert_eq!(ov["named_clients"], 0);
        assert_eq!(ov["skipped_clients"], 1);
        assert_eq!(ov["client_keys"], json!([]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn deleting_api_key_only_removes_target_provider_and_priority_edits_colliding_keys() {
        let dir = std::env::temp_dir().join(format!("fusebox-del-prio-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.yaml");
        let yaml = r#"
claude-api-key:
  - api-key: sk-shared
    base-url: https://one.example
  - api-key: sk-shared
    base-url: https://two.example
codex-api-key:
  - api-key: sk-shared
"#;
        std::fs::write(&cfg_path, yaml).unwrap();
        let mut cfg = Config::parse(yaml).unwrap();
        cfg.auth_dir = dir.to_string_lossy().into();
        let app = App::new(cfg, cfg_path.clone());
        let claude_ids: Vec<String> =
            app.pool.all().into_iter().filter(|a| a.provider == Provider::Claude).map(|a| a.id.clone()).collect();
        assert_eq!(claude_ids.len(), 2);
        // Priority edit on the 2nd colliding Claude entry updates only that entry.
        let resp =
            set_priority(State(app.clone()), Path(claude_ids[1].clone()), Json(PriorityBody { priority: 7 })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(app.pool.get(&claude_ids[0]).unwrap().priority, 0);
        assert_eq!(app.pool.get(&claude_ids[1]).unwrap().priority, 7);

        // Deleting a Codex account with the same key leaves Claude entries intact.
        let codex_id = app.pool.all().into_iter().find(|a| a.provider == Provider::Codex).unwrap().id.clone();
        let resp = delete_account(State(app.clone()), Path(codex_id)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(app.pool.all().iter().filter(|a| a.provider == Provider::Codex).count(), 0);
        assert_eq!(app.pool.all().iter().filter(|a| a.provider == Provider::Claude).count(), 2);

        // Deleting one duplicate Claude entry removes only that base-url entry and leaves its sibling.
        let resp = delete_account(State(app.clone()), Path(claude_ids[1].clone())).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let remaining: Vec<_> = app.pool.all().into_iter().filter(|a| a.provider == Provider::Claude).collect();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, claude_ids[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Deletes the copy labelled `label` through the API and returns the labels left in
    /// config.yaml, with whether each copy is switched off now.
    async fn delete_copy(app: &Arc<App>, label: &str) -> Vec<(String, bool)> {
        let id = app.pool.all().into_iter().find(|a| a.label == label).unwrap().id.clone();
        let resp = delete_account(State(app.clone()), Path(id)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let cfg = Config::parse(&std::fs::read_to_string(&app.cfg_path).unwrap()).unwrap();
        cfg.claude_api_key
            .iter()
            .map(|e| {
                let label = e.label.clone().unwrap();
                let off = app.pool.all().into_iter().find(|a| a.label == label).unwrap().state.lock().disabled;
                (label, off)
            })
            .collect()
    }

    #[tokio::test]
    async fn deleting_one_of_identical_key_copies_removes_that_one_and_keeps_the_others_switches() {
        let flat = "claude-api-key:\n  - api-key: sk-dup\n    label: one\n  - api-key: sk-dup\n    label: two\n  - api-key: sk-dup\n    label: three\n";
        let v8 = "config-version: 8\napi-keys:\n  claude:\n    - keys:\n        - api-key: sk-dup\n          label: one\n        - api-key: sk-dup\n          label: two\n        - api-key: sk-dup\n          label: three\n";
        for layout in [flat, v8] {
            let dir = std::env::temp_dir().join(format!("fusebox-del-copy-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let cfg_path = dir.join("config.yaml");
            let yaml = format!("auth-dir: {}\n{layout}", dir.display());
            std::fs::write(&cfg_path, &yaml).unwrap();
            let app = App::new(Config::parse(&yaml).unwrap(), cfg_path.clone());
            let id = |label: &str| app.pool.all().into_iter().find(|a| a.label == label).unwrap().id.clone();
            app.pool.set_key_disabled(&id("two"), true).unwrap();

            // The middle copy goes, not the first with the same key.
            let left = delete_copy(&app, "three").await;
            assert_eq!(left, [("one".to_string(), false), ("two".to_string(), true)], "{yaml}");
            // Deleting the first moves "two" up a place: it stays off, and "one" is gone.
            let left = delete_copy(&app, "one").await;
            assert_eq!(left, [("two".to_string(), true)], "{yaml}");
            // A copy added later starts switched on, whatever was deleted before it.
            app.pool.set_key_disabled(&id("two"), false).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn complete_login_prevents_concurrent_exchange_and_preserves_done() {
        let cfg = Config { auth_dir: "/nonexistent".into(), ..Default::default() };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let login = Login {
            provider: Provider::Claude,
            status: "pending",
            message: None,
            url: "https://example.com".into(),
            callback: false,
            kind: "redirect",
            user_code: None,
            verifier: "v".into(),
            created: Instant::now(),
            exchanging: true,
        };
        remember(&app, "st-1", &login);
        let err = complete_login(&app, "st-1", "code").await.unwrap_err();
        assert!(err.to_string().contains("already being completed"), "{err}");
        // Once settled as done, a late error cannot overwrite it.
        settle(&app, "st-1", &Ok("user@example.com".into()));
        settle(&app, "st-1", &Err(anyhow!("late failure")));
        let l = app.logins.lock().get("st-1").cloned().unwrap();
        assert_eq!(l.status, "done");
        assert_eq!(l.message.as_deref(), Some("user@example.com"));

        // Dropping an in-flight complete_login future mid-exchange clears `exchanging` so a retry isn't stuck.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _hold = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        let app2 = App::new(
            Config { auth_dir: "/nonexistent".into(), proxy_url: format!("http://{addr}"), ..Default::default() },
            "/nonexistent/config.yaml".into(),
        );
        let pending_login = Login { exchanging: false, ..login };
        remember(&app2, "st-drop", &pending_login);
        let fut = complete_login(&app2, "st-drop", "code");
        let _ = tokio::time::timeout(std::time::Duration::from_millis(50), fut).await;
        let after_drop = app2.logins.lock().get("st-drop").cloned().unwrap();
        assert!(!after_drop.exchanging, "cancelled exchange must clear exchanging flag");
        assert_eq!(after_drop.status, "pending");
    }
}
