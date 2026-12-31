//! Browser OAuth login (Claude, Codex, Antigravity) and token refresh for
//! every provider with expiring credentials.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::accounts::{Account, Credential, OAuth, PendingOAuthSave, Provider, write_oauth_file};
use crate::antigravity;
use crate::device;
use crate::state::App;

/// Refreshes must outlive cancelled client requests, but must finish before the
/// runtime exits. Registration and shutdown use one lock so none can slip past
/// the final drain.
#[derive(Clone, Default)]
pub struct RefreshTasks {
    inner: Arc<RefreshTaskState>,
}

#[derive(Default)]
struct RefreshTaskState {
    lifecycle: parking_lot::Mutex<RefreshLifecycle>,
    idle: tokio::sync::Notify,
}

#[derive(Default)]
struct RefreshLifecycle {
    closing: bool,
    active: usize,
}

pub(crate) struct RefreshRegistration(Arc<RefreshTaskState>);

impl RefreshTasks {
    pub(crate) fn register(&self) -> Result<RefreshRegistration> {
        let mut lifecycle = self.inner.lifecycle.lock();
        if lifecycle.closing {
            bail!("token refresh is unavailable while the server is shutting down");
        }
        lifecycle.active += 1;
        Ok(RefreshRegistration(self.inner.clone()))
    }

    pub async fn shutdown(&self) {
        loop {
            let idle = self.inner.idle.notified();
            tokio::pin!(idle);
            // Register the waiter before checking the count, avoiding a missed
            // notification when the last worker exits concurrently.
            idle.as_mut().enable();
            {
                let mut lifecycle = self.inner.lifecycle.lock();
                lifecycle.closing = true;
                if lifecycle.active == 0 {
                    return;
                }
            }
            idle.await;
        }
    }
}

impl Drop for RefreshRegistration {
    fn drop(&mut self) {
        let mut lifecycle = self.0.lifecycle.lock();
        lifecycle.active -= 1;
        if lifecycle.active == 0 {
            self.0.idle.notify_waiters();
        }
    }
}

pub mod claude {
    pub const AUTH_URL: &str = "https://claude.ai/oauth/authorize";
    pub const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
    pub const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
    pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
    pub const REDIRECT: &str = "http://localhost:54545/callback";
    pub const PORT: u16 = 54545;
    /// The scopes a token refresh names.
    pub const SCOPE: &str = "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
    /// The scopes a sign-in asks for. Since November 2026 Anthropic answers a sign-in link
    /// without the Console scope, which Claude Code sends, with "Invalid request format".
    pub const AUTHORIZE_SCOPE: &str =
        "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
}

pub mod codex {
    pub const AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
    pub const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
    pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
    pub const REDIRECT: &str = "http://localhost:1455/auth/callback";
    pub const PORT: u16 = 1455;
}

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

pub fn pkce() -> Pkce {
    let bytes: Vec<u8> = (0..96).map(|_| rand::random::<u8>()).collect();
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Pkce { verifier, challenge }
}

/// The `state` of a sign-in. Anthropic refuses a sign-in link whose state is shorter than
/// Claude Code's 32 random bytes (43 characters); the other providers keep theirs.
pub fn random_state(provider: Provider) -> String {
    let len = if provider == Provider::Claude { 32 } else { 24 };
    let bytes: Vec<u8> = (0..len).map(|_| rand::random::<u8>()).collect();
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn auth_url(provider: Provider, state: &str, p: &Pkce) -> String {
    let (base, params): (&str, Vec<(&str, &str)>) = match provider {
        Provider::Claude => (
            claude::AUTH_URL,
            vec![
                ("code", "true"),
                ("client_id", claude::CLIENT_ID),
                ("response_type", "code"),
                ("redirect_uri", claude::REDIRECT),
                ("scope", claude::AUTHORIZE_SCOPE),
                ("code_challenge", &p.challenge),
                ("code_challenge_method", "S256"),
                ("state", state),
            ],
        ),
        Provider::Antigravity => (
            antigravity::AUTH_URL,
            vec![
                ("access_type", "offline"),
                ("client_id", antigravity::CLIENT_ID),
                ("prompt", "consent"),
                ("redirect_uri", antigravity::REDIRECT),
                ("response_type", "code"),
                ("scope", antigravity::SCOPES),
                ("state", state),
            ],
        ),
        _ => (
            codex::AUTH_URL,
            vec![
                ("client_id", codex::CLIENT_ID),
                ("response_type", "code"),
                ("redirect_uri", codex::REDIRECT),
                ("scope", "openid email profile offline_access"),
                ("state", state),
                ("code_challenge", &p.challenge),
                ("code_challenge_method", "S256"),
                ("prompt", "login"),
                ("id_token_add_organizations", "true"),
                ("codex_cli_simplified_flow", "true"),
            ],
        ),
    };
    let q = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(params).finish();
    format!("{base}?{q}")
}

fn claude_headers(rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    rb.header("Accept", "application/json, text/plain, */*")
        .header("Content-Type", "application/json")
        .header("User-Agent", "axios/1.15.2")
}

/// Decodes the payload of a JWT without verifying it.
pub fn jwt_claims(token: &str) -> Value {
    token
        .split('.')
        .nth(1)
        .and_then(|p| URL_SAFE_NO_PAD.decode(p.trim_end_matches('=')).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

fn is_claude_restricted_error_uri(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if !parsed.scheme().eq_ignore_ascii_case("https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !parsed.host_str().is_some_and(|h| h.eq_ignore_ascii_case("claude.ai"))
    {
        return false;
    }
    if let Some(port) = parsed.port()
        && port != 443
    {
        return false;
    }
    let path = parsed.path().to_ascii_lowercase();
    path == "/restricted" || path.starts_with("/restricted/")
}

/// Only known OAuth protocol codes may enter logs, account status or errors.
/// Provider descriptions and arbitrary "error" strings can contain credentials.
pub(crate) fn error_classification(value: &Value) -> Option<&'static str> {
    let code = value["error"].as_str().or_else(|| value["error"]["code"].as_str())?;
    if code.eq_ignore_ascii_case("invalid_grant") {
        let desc_on_hold =
            value["error_description"].as_str().is_some_and(|d| d.trim().eq_ignore_ascii_case("account_on_hold"));
        let uri_restricted = value["error_uri"].as_str().is_some_and(is_claude_restricted_error_uri);
        if desc_on_hold || uri_restricted {
            return Some("account_on_hold");
        }
        return Some("invalid_grant");
    }
    Some(match code {
        "invalid_request" => "invalid_request",
        "invalid_client" => "invalid_client",
        "unauthorized_client" => "unauthorized_client",
        "unsupported_grant_type" => "unsupported_grant_type",
        "invalid_scope" => "invalid_scope",
        "access_denied" => "access_denied",
        "expired_token" => "expired_token",
        "authorization_pending" => "authorization_pending",
        "slow_down" => "slow_down",
        "server_error" => "server_error",
        "temporarily_unavailable" => "temporarily_unavailable",
        "refresh_token_expired" => "refresh_token_expired",
        "refresh_token_reused" => "refresh_token_reused",
        "refresh_token_invalidated" => "refresh_token_invalidated",
        "token_revoked" => "token_revoked",
        _ => return None,
    })
}

/// Drop reqwest's URL/source chain: configurable OAuth URLs and failed response
/// parsing can contain secrets, even when a response body is never printed.
pub(crate) fn transport_error(error: reqwest::Error) -> anyhow::Error {
    safe_transport_error(&error)
}

fn safe_transport_error(error: &reqwest::Error) -> anyhow::Error {
    if let Some(status) = error.status() {
        anyhow!("OAuth request failed (HTTP {})", status.as_u16())
    } else if error.is_timeout() {
        anyhow!("OAuth request timed out")
    } else if error.is_connect() {
        anyhow!("OAuth connection failed")
    } else {
        anyhow!("OAuth request failed")
    }
}

#[derive(Debug, Clone, Copy)]
struct OAuthResponseFailure {
    status: reqwest::StatusCode,
    classification: Option<&'static str>,
}

impl std::fmt::Display for OAuthResponseFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OAuth endpoint returned HTTP {}", self.status.as_u16())?;
        if let Some(code) = self.classification {
            write!(f, " ({code})")?;
        }
        Ok(())
    }
}

impl std::error::Error for OAuthResponseFailure {}

/// Custom provider helpers may add unsafe context. Preserve only a typed safe
/// response failure or a reqwest classification, never their context chain.
fn sanitize_custom_error(error: anyhow::Error) -> anyhow::Error {
    if let Some(safe) = error.downcast_ref::<OAuthResponseFailure>() {
        anyhow::Error::new(*safe)
    } else if let Some(transport) = error.downcast_ref::<reqwest::Error>() {
        safe_transport_error(transport)
    } else {
        anyhow!("OAuth operation failed")
    }
}

pub(crate) async fn read_json(mut resp: reqwest::Response) -> Result<Value> {
    let status = resp.status();
    let mut bytes = Vec::new();
    // OAuth responses are small. Bound both error parsing and successful token
    // parsing without including serde errors or response excerpts in the chain.
    while let Some(chunk) = resp.chunk().await.map_err(transport_error)? {
        if bytes.len() + chunk.len() > 64 * 1024 {
            bail!("OAuth response too large (HTTP {})", status.as_u16());
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        return Err(anyhow::Error::new(OAuthResponseFailure { status, classification: error_classification(&value) }));
    }
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid OAuth response"))
}

fn expiry(v: &Value) -> Option<chrono::DateTime<Utc>> {
    v["expires_in"].as_i64().map(|s| Utc::now() + chrono::Duration::seconds(s))
}

/// Exchanges an authorization code. Returns the stored credential and file name.
pub async fn exchange(
    app: &App,
    provider: Provider,
    code: &str,
    state: &str,
    verifier: &str,
) -> Result<(OAuth, String, Vec<(&'static str, Value)>)> {
    let http = app.http.control(None);
    match provider {
        Provider::Claude => {
            // The hosted callback page shows `code#state`.
            let (code, code_state) = code.split_once('#').unwrap_or((code, state));
            let body = json!({
                "grant_type": "authorization_code",
                "code": code,
                "redirect_uri": claude::REDIRECT,
                "client_id": claude::CLIENT_ID,
                "code_verifier": verifier,
                "state": code_state,
            });
            let v = read_json(
                claude_headers(http.post(claude::TOKEN_URL)).json(&body).send().await.map_err(transport_error)?,
            )
            .await?;
            let mut o = OAuth {
                access_token: v["access_token"].as_str().unwrap_or_default().to_string(),
                refresh_token: v["refresh_token"].as_str().unwrap_or_default().to_string(),
                expires_at: expiry(&v),
                email: v["account"]["email_address"].as_str().map(String::from),
                account_id: v["account"]["uuid"].as_str().map(String::from),
                ..Default::default()
            };
            // Requests name the account uuid; without one in the token answer, the profile has it.
            if (o.email.is_none() || o.account_id.is_none())
                && let Ok(p) = claude_profile(&http, &o.access_token).await
            {
                o.email = o.email.or_else(|| p["account"]["email"].as_str().map(String::from));
                o.account_id = o.account_id.or_else(|| {
                    p["account"]["uuid"].as_str().map(str::trim).filter(|u| valid_account_uuid(u)).map(String::from)
                });
            }
            let name = format!("claude-{}.json", file_safe(o.email.as_deref().unwrap_or("account")));
            let device: String = (0..32).map(|_| format!("{:02x}", rand::random::<u8>())).collect();
            Ok((o, name, vec![("claude_device_ids", json!([device]))]))
        }
        Provider::Antigravity => {
            let form = [
                ("code", code),
                ("client_id", antigravity::CLIENT_ID),
                ("client_secret", antigravity::CLIENT_SECRET),
                ("redirect_uri", antigravity::REDIRECT),
                ("grant_type", "authorization_code"),
            ];
            let v =
                read_json(http.post(antigravity::TOKEN_URL).form(&form).send().await.map_err(transport_error)?).await?;
            let access = v["access_token"].as_str().unwrap_or_default().to_string();
            let info = read_json(
                http.get(antigravity::USERINFO_URL)
                    .bearer_auth(&access)
                    .header("user-agent", antigravity::user_agent())
                    .send()
                    .await
                    .map_err(transport_error)?,
            )
            .await
            .unwrap_or_default();
            let email = info["email"].as_str().map(String::from);
            let project = match antigravity::fetch_project(app, &http, antigravity::BASE_PROD, &access).await {
                Ok(p) => Some(p),
                Err(e) => {
                    let _ = e;
                    tracing::warn!("antigravity: could not resolve the Cloud project yet");
                    None
                }
            };
            let o = OAuth {
                access_token: access,
                refresh_token: v["refresh_token"].as_str().unwrap_or_default().to_string(),
                expires_at: expiry(&v),
                email,
                project_id: project,
                ..Default::default()
            };
            let name = match &o.email {
                Some(e) => format!("antigravity-{}.json", file_safe(e)),
                None => "antigravity.json".into(),
            };
            let extra =
                vec![("expires_in", v["expires_in"].clone()), ("timestamp", Utc::now().timestamp_millis().into())];
            Ok((o, name, extra))
        }
        _ => codex_exchange(&http, codex::TOKEN_URL, code, codex::REDIRECT, verifier).await,
    }
}

/// Trades a Codex authorization code for tokens and names the credential file. The
/// browser sign-in and the device-code sign-in (whose code and verifier OpenAI hands
/// out itself, for its own redirect URI) both end here, so their files are alike.
pub(crate) async fn codex_exchange(
    http: &reqwest::Client,
    token_url: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<(OAuth, String, Vec<(&'static str, Value)>)> {
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", codex::CLIENT_ID),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
    ];
    let v = read_json(
        http.post(token_url).header("Accept", "application/json").form(&form).send().await.map_err(transport_error)?,
    )
    .await?;
    let id_token = v["id_token"].as_str().unwrap_or_default().to_string();
    let claims = jwt_claims(&id_token);
    let auth = &claims["https://api.openai.com/auth"];
    let o = OAuth {
        access_token: v["access_token"].as_str().unwrap_or_default().to_string(),
        refresh_token: v["refresh_token"].as_str().unwrap_or_default().to_string(),
        expires_at: expiry(&v),
        email: claims["email"].as_str().map(String::from),
        account_id: auth["chatgpt_account_id"].as_str().map(String::from),
        ..Default::default()
    };
    let plan = auth["chatgpt_plan_type"].as_str().unwrap_or("free").to_string();
    let name = format!("codex-{}-{}.json", file_safe(o.email.as_deref().unwrap_or("account")), file_safe(&plan));
    Ok((o, name, vec![("id_token", id_token.into()), ("plan_type", plan.into())]))
}

/// The signed-in account and its organization, which says the subscription plan.
pub(crate) async fn claude_profile(http: &reqwest::Client, token: &str) -> Result<Value> {
    claude_profile_at(http, claude::PROFILE_URL, token).await
}

async fn claude_profile_at(http: &reqwest::Client, url: &str, token: &str) -> Result<Value> {
    let resp = claude_headers(http.get(url)).bearer_auth(token).send().await.map_err(transport_error)?;
    read_json(resp).await
}

/// A Claude account uuid as the profile gives it: one plain token, nothing to escape.
fn valid_account_uuid(uuid: &str) -> bool {
    (1..=128).contains(&uuid.len()) && uuid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A Claude sign-in whose file has no `account_uuid`: its requests would carry an empty
/// one in `metadata.user_id`. Gateways (`base_url`) and watch-only accounts are left alone.
pub(crate) fn lacks_account_uuid(acct: &Account) -> bool {
    acct.provider == Provider::Claude
        && acct.watch.is_none()
        && matches!(&*acct.cred.read(), Credential::OAuth(o)
            if o.account_id.is_none() && o.base_url.is_none() && !o.access_token.is_empty())
}

/// How long until a failed profile read for the account uuid is tried again: a refusal
/// (a setup token has no profile scope) waits six hours, other failures from five minutes
/// up, doubling.
fn account_uuid_backoff(failures: u32, refused: bool) -> Duration {
    if refused {
        return Duration::from_secs(6 * 3600);
    }
    Duration::from_secs((300u64 << failures.saturating_sub(1).min(7)).min(6 * 3600))
}

/// Claim a single background read per sign-in. The request never waits for the
/// profile endpoint or the credential file. Shutdown drains accepted writes.
fn backfill_claude_account_uuid(app: &Arc<App>, acct: &Arc<Account>) {
    if !lacks_account_uuid(acct) || app.shutdown.is_cancelled() {
        return;
    }
    #[cfg(test)]
    let Some(url) = app.claude_profile_test_url.lock().clone() else { return };
    #[cfg(not(test))]
    let url = claude::PROFILE_URL.to_string();
    let Ok(registration) = app.refresh_tasks.register() else { return };
    let epoch = {
        let mut st = acct.state.lock();
        if st.account_uuid_in_flight || st.account_uuid_backoff.is_some_and(|(at, _)| at > std::time::Instant::now()) {
            return;
        }
        st.account_uuid_in_flight = true;
        st.identity_epoch
    };
    let (app, acct) = (app.clone(), acct.clone());
    tokio::spawn(async move {
        let _registration = registration;
        let result = tokio::select! {
            _ = app.shutdown.cancelled() => None,
            result = read_account_uuid(&app, &acct, &url, epoch) => Some(result),
        };
        let refused = match result {
            Some(Ok(uuid)) if adopt_claude_account_uuid(&acct, &uuid, epoch).await => {
                tracing::info!(account = %acct.label, "filled in the Claude account uuid from its profile");
                false
            }
            Some(Err(refused)) => refused,
            _ => false,
        };
        let mut st = acct.state.lock();
        // Rebinding (including successful adoption) clears the old claim.
        if st.identity_epoch == epoch {
            st.account_uuid_in_flight = false;
            if !app.shutdown.is_cancelled() {
                let failures = st.account_uuid_backoff.map_or(1, |(_, n)| n.saturating_add(1));
                st.account_uuid_backoff =
                    Some((std::time::Instant::now() + account_uuid_backoff(failures, refused), failures));
            }
        }
    });
}

/// A 401 can be a stale access token. Retry once with a fresh token before
/// treating it as a profile-scope refusal. Other failures use the shorter backoff.
async fn read_account_uuid(app: &App, acct: &Arc<Account>, url: &str, epoch: u64) -> Result<String, bool> {
    let http = app.http.control_for_account(acct);
    for attempt in 0..=1 {
        if acct.state.lock().identity_epoch != epoch || !lacks_account_uuid(acct) {
            return Err(false);
        }
        let (token, can_refresh) = match &*acct.cred.read() {
            Credential::OAuth(o) => (o.access_token.clone(), !o.refresh_token.is_empty()),
            _ => return Err(false),
        };
        let read = tokio::time::timeout(Duration::from_secs(5), claude_profile_at(&http, url, &token)).await;
        let status = match read {
            Ok(Ok(profile)) => {
                return profile["account"]["uuid"]
                    .as_str()
                    .map(str::trim)
                    .filter(|u| valid_account_uuid(u))
                    .map(String::from)
                    .ok_or(false);
            }
            Ok(Err(e)) => e.downcast_ref::<OAuthResponseFailure>().map(|f| f.status.as_u16()),
            Err(_) => None,
        };
        if status != Some(401) || attempt == 1 || !can_refresh {
            return Err(matches!(status, Some(401 | 403)));
        }
        if matches!(&*acct.cred.read(), Credential::OAuth(o) if o.access_token == token) {
            ensure_fresh(app, acct, chrono::Duration::minutes(5), true).await.map_err(|_| false)?;
        }
    }
    unreachable!()
}

/// Makes `uuid` the Claude sign-in's account uuid, in its file and in memory, when the
/// account still lacks one. The file is written first, under the refresh lock and the
/// credential file's lock, so a refresh or another process never loses it, and only the
/// one field changes. The account keeps its quota, pauses and history.
pub(crate) async fn adopt_claude_account_uuid(acct: &Arc<Account>, uuid: &str, epoch: u64) -> bool {
    let uuid = uuid.trim();
    if !valid_account_uuid(uuid) || !lacks_account_uuid(acct) {
        return false;
    }
    let Ok(_guard) = tokio::time::timeout(CREDENTIAL_LOCK_WAIT, acct.refresh_lock.clone().lock_owned()).await else {
        return false;
    };
    let _file_lock = match acct.path.as_deref() {
        Some(path) => match lock_credential_file(path, CREDENTIAL_LOCK_WAIT).await {
            Ok(lock) => lock,
            Err(CredentialLockBusy) => return false,
        },
        None => None,
    };
    let (acct, uuid) = (acct.clone(), uuid.to_owned());
    tokio::task::spawn_blocking(move || {
        let _locks = (_guard, _file_lock);
        adopt_claude_account_uuid_locked(&acct, &uuid, epoch, crate::accounts::set_file_field).is_some()
    })
    .await
    .unwrap_or(false)
}

fn adopt_claude_account_uuid_locked(
    acct: &Account,
    uuid: &str,
    epoch: u64,
    write: impl FnOnce(&std::path::Path, &str, Option<Value>) -> std::io::Result<()>,
) -> Option<()> {
    let identity = {
        let state = acct.state.lock();
        let cred = acct.cred.read();
        if state.identity_epoch != epoch
            || cred.identity(acct.provider) != state.credential_identity
            || !matches!(&*cred, Credential::OAuth(o) if o.account_id.is_none() && o.base_url.is_none())
        {
            return None;
        }
        state.credential_identity.clone()
    };
    if let Some(path) = acct.path.as_deref() {
        // Finish a pending rotation first, so it cannot overwrite the uuid later.
        retry_pending_save(acct, true);
        if acct.pending_oauth_save.lock().is_some() {
            return None;
        }
        // Only the refresh and file locks span disk I/O. A concurrent reload can
        // change the allocation, so verify it again before publishing.
        let (provider, disk, _, _) = crate::accounts::read_oauth_file(path)?;
        if provider != acct.provider
            || disk.account_id.is_some()
            || Credential::OAuth(disk).identity(provider) != identity
        {
            return None;
        }
        if let Err(error) = write(path, "account_uuid", Some(uuid.into())) {
            tracing::warn!(account = %acct.label, "saving the Claude account uuid failed: {error}");
            return None;
        }
    }
    let mut state = acct.state.lock();
    let mut cred = acct.cred.write();
    if state.identity_epoch != epoch
        || state.credential_identity != identity
        || cred.identity(acct.provider) != identity
    {
        return None;
    }
    let Credential::OAuth(o) = &mut *cred else { return None };
    if o.account_id.is_some() || o.base_url.is_some() {
        return None;
    }
    o.account_id = Some(uuid.to_string());
    o.raw.insert("account_uuid".into(), uuid.into());
    state.rebind_identity(cred.identity(acct.provider));
    Some(())
}

/// The plan a Claude profile names, written the way ChatGPT names its plans: `max_20x`,
/// `max_5x`, `pro`, `team`, `enterprise`. The multiple comes from the organization's rate
/// limit tier (`default_claude_max_20x`); without one, Max is just `max`.
pub fn claude_plan(profile: &Value) -> Option<String> {
    let org = &profile["organization"];
    let account = &profile["account"];
    let kind = match org["organization_type"].as_str().map(str::trim).filter(|t| !t.is_empty()) {
        Some(kind) => kind.to_ascii_lowercase(),
        None if account["has_claude_max"] == true => "claude_max".into(),
        None if account["has_claude_pro"] == true => "claude_pro".into(),
        None => return None,
    };
    let base = kind.strip_prefix("claude_").unwrap_or(&kind);
    let multiple = org["rate_limit_tier"]
        .as_str()
        .and_then(|tier| tier.rsplit('_').next())
        .and_then(|last| last.strip_suffix('x'))
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let plan = match multiple {
        Some(n) => format!("{base}_{n}x"),
        None => base.to_string(),
    };
    Some(plan.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect())
}

/// The plan's name as Claude shows it ("Ultra", "Max"). Names change while the tier
/// identifiers stay (Max 20x became Ultra as `default_claude_max_20x`), so this is only
/// for display.
pub fn claude_plan_name(profile: &Value) -> Option<String> {
    let name = profile["organization"]["plan_display_name"].as_str()?.trim();
    (!name.is_empty() && name.len() <= 40 && !name.chars().any(char::is_control)).then(|| name.to_string())
}

pub fn file_safe(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || "@._-".contains(c) { c } else { '_' }).collect()
}

/// How long a refresh waits for another process (a CLI, a second Fusebox) that is
/// refreshing the same credential file: longer than a token request may take (30 s), so
/// a live holder is done by then. A holder that died has already released the lock; one
/// still holding it is mid-refresh, so the waiter fails rather than send the refresh token
/// the holder may be rotating ([`CredentialLockBusy`]).
pub(crate) const CREDENTIAL_LOCK_WAIT: Duration = Duration::from_secs(35);

/// Another process held a credential file's lock for the whole wait: it is refreshing
/// that file now. A refresh token it may be rotating must not be sent a second time, so
/// the waiter fails for now; the next try reads what the holder saved.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CredentialLockBusy;

impl std::fmt::Display for CredentialLockBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another process is refreshing this credential file; try again shortly")
    }
}

impl std::error::Error for CredentialLockBusy {}

/// How long a refresh waits for the credential file's lock ([`CREDENTIAL_LOCK_WAIT`]).
pub(crate) fn credential_lock_wait(app: &App) -> Duration {
    #[cfg(test)]
    if let Some(wait) = *app.credential_lock_test_wait.lock() {
        return wait;
    }
    let _ = app;
    CREDENTIAL_LOCK_WAIT
}

/// The failure is another process holding the credential file's lock, not the account's.
pub(crate) fn lock_busy(error: &anyhow::Error) -> bool {
    error.downcast_ref::<CredentialLockBusy>().is_some()
}

/// An exclusive advisory lock on `<credential>.lock`, the file CLIProxyAPI locks around
/// its Codex token saves. Released when dropped.
pub(crate) struct CredentialFileLock {
    file: std::fs::File,
}

impl Drop for CredentialFileLock {
    fn drop(&mut self) {
        // By name: newer standard libraries have an inherent File::unlock. A forked child
        // may still hold the descriptor, so release explicitly rather than on close.
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

/// `<credential>.lock`, beside the credential file. The account scan and the auth
/// directory watcher read only `.json` files, so it is never taken for an account.
pub(crate) fn credential_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    name.into()
}

fn open_lock_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    // A lock file another program made with looser permissions is made private too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata().is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(file)
}

/// Takes the lock, trying again until `wait` runs out: `Ok(None)` then. Blocks the
/// calling thread, so async code goes through [`lock_credential_file`].
fn lock_credential_file_blocking(
    path: &std::path::Path,
    wait: Duration,
) -> std::io::Result<Option<CredentialFileLock>> {
    let file = open_lock_file(&credential_lock_path(path))?;
    let deadline = std::time::Instant::now() + wait;
    let contended = fs2::lock_contended_error().raw_os_error();
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(Some(CredentialFileLock { file })),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.raw_os_error() == contended => {}
            Err(e) => return Err(e),
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(left.min(Duration::from_millis(25)));
    }
}

/// The cross-process lock on a credential file, taken off the async runtime and given up
/// after `wait`. `Ok(None)` when the file system can't lock (a read-only directory, no
/// lock support): the caller goes on without it, as it did before there was a lock.
/// [`CredentialLockBusy`] when another process held it all along: the caller fails
/// closed, since that process is refreshing the same tokens.
pub(crate) async fn lock_credential_file(
    path: &std::path::Path,
    wait: Duration,
) -> Result<Option<CredentialFileLock>, CredentialLockBusy> {
    let owned = path.to_path_buf();
    match tokio::task::spawn_blocking(move || lock_credential_file_blocking(&owned, wait)).await {
        Ok(Ok(Some(lock))) => Ok(Some(lock)),
        Ok(Ok(None)) => {
            tracing::warn!(
                "another process held the credential lock for {}s; not refreshing alongside it",
                wait.as_secs()
            );
            Err(CredentialLockBusy)
        }
        Ok(Err(e)) => {
            tracing::debug!("credential lock unavailable ({}); going on without it", e.kind());
            Ok(None)
        }
        Err(_) => Ok(None),
    }
}

/// Under the credential file's lock, before asking the token endpoint: the file's copy
/// when another process (a CLI, a second Fusebox) rotated the token since this account
/// last read it, made the account's credential. The `bool` says its access token is
/// fresh beyond `margin`, so no refresh is needed at all; otherwise the refresh goes on
/// with the newer refresh token. `None` while a save is pending (memory is newer than the
/// file), when the file holds another account (a reload replaces it), or when the file
/// has nothing newer.
fn adopt_newer_on_disk(acct: &Account, current: &OAuth, margin: chrono::Duration) -> Option<(OAuth, bool)> {
    let path = acct.path.as_ref()?;
    let pending = acct.pending_oauth_save.lock();
    if pending.is_some() {
        return None;
    }
    let (provider, disk, _, _) = crate::accounts::read_oauth_file(path)?;
    if provider != acct.provider {
        return None;
    }
    if matches!((disk.expires_at, current.expires_at), (Some(d), Some(c)) if d < c) {
        return None;
    }
    let rotated = !disk.refresh_token.is_empty() && disk.refresh_token != current.refresh_token;
    let fresh = !disk.access_token.is_empty()
        && disk.access_token != current.access_token
        && disk.expires_at.is_none_or(|t| t - Utc::now() >= margin);
    if !rotated && !fresh {
        return None;
    }
    let mut state = acct.state.lock();
    let mut cred = acct.cred.write();
    let identity = Credential::OAuth(disk.clone()).identity(provider);
    if identity != state.credential_identity || cred.identity(provider) != state.credential_identity {
        return None;
    }
    let mut disk = disk;
    crate::siwc::carry(&cred, &mut disk, false, state.siwc.pending_save.is_some());
    let adopted = Credential::OAuth(disk.clone());
    if crate::siwc::differs(&cred, &adopted) {
        state.siwc_generation += 1;
    }
    *cred = adopted;
    Some((disk, fresh))
}

/// The refresh itself, with the credential file locked against other processes for the
/// whole of it: read the file again, use a token another process already rotated, and
/// only otherwise ask the token endpoint and save what it answers.
async fn refresh_file_locked(
    acct: &Arc<Account>,
    http: reqwest::Client,
    mut old: OAuth,
    margin: chrono::Duration,
    lock_wait: Duration,
) -> Result<()> {
    let _file_lock = match acct.path.as_deref() {
        Some(path) => lock_credential_file(path, lock_wait).await?,
        None => None,
    };
    if let Some((disk, fresh)) = adopt_newer_on_disk(acct, &old, margin) {
        if fresh {
            tracing::info!(account = %acct.label, "another process already refreshed the token; using it");
            let mut st = acct.state.lock();
            st.refresh_backoff = None;
            if st.last_error(Utc::now()).is_some_and(refresh_failure) {
                st.clear_error();
            }
            return Ok(());
        }
        tracing::info!(account = %acct.label, "the credential file holds a newer refresh token; refreshing with it");
        old = disk;
    }
    refresh_and_report(acct, http, old, margin).await
}

/// Refreshes an account's access token if it expires within `margin`.
pub async fn ensure_fresh(app: &App, acct: &Arc<Account>, margin: chrono::Duration, force: bool) -> Result<()> {
    ensure_fresh_for_token(app, acct, margin, force, None).await
}

/// Refreshes an account's access token if it expires within `margin`, or if `force` is set
/// and the account still holds `rejected_token`. If another request or reload already
/// installed a different, non-expiring token, skips redundant rotation and returns `Ok(())`.
pub async fn ensure_fresh_for_token(
    app: &App,
    acct: &Arc<Account>,
    margin: chrono::Duration,
    force: bool,
    rejected_token: Option<&str>,
) -> Result<()> {
    // Nothing reaches the provider for a watch-only account: model lists, quota checks,
    // tests and refreshes all start here.
    if acct.watch.is_some() {
        bail!("{}", crate::watch::NO_SIGN_IN);
    }
    // A same-file replacement invalidates the old allocation. It must not
    // refresh and write old credentials over the newly selected account.
    let identity = acct.cred.read().identity(acct.provider);
    if identity != acct.state.lock().credential_identity {
        app.reload_accounts();
        bail!("account identity changed; reload accounts");
    }
    retry_pending_save_file_locked(acct, false).await;
    let identity = acct.cred.read().identity(acct.provider);
    if identity != acct.state.lock().credential_identity {
        app.reload_accounts();
        bail!("account identity changed; reload accounts");
    }
    lift_stale_hold(acct);
    let rejected_digest = rejected_token.filter(|t| !t.is_empty()).map(crate::accounts::token_digest);
    let rotated = |o: &OAuth| {
        rejected_digest
            .is_some_and(|d| !o.access_token.is_empty() && crate::accounts::token_digest(&o.access_token) != d)
    };
    let needs = |acct: &Account| match &*acct.cred.read() {
        Credential::OAuth(o) => {
            let effective_force = force && !rotated(o);
            effective_force || o.access_token.is_empty() || o.expires_at.is_some_and(|t| t - Utc::now() < margin)
        }
        _ => false,
    };
    let force_here = match &*acct.cred.read() {
        Credential::OAuth(o) => force && !rotated(o),
        _ => force,
    };
    // Check an active hold/gate before `!needs(acct)` so an `account_on_hold` or
    // `access_refused` hold blocks smaller-margin callers even while `expires_at > now + margin`.
    if let Some(answer) = refresh_gate(acct, force_here) {
        return answer;
    }
    if !needs(acct) {
        return Ok(());
    }
    let token_before = match &*acct.cred.read() {
        Credential::OAuth(o) => o.access_token.clone(),
        _ => return Ok(()),
    };
    let guard = acct.refresh_lock.clone().lock_owned().await;
    let identity = acct.cred.read().identity(acct.provider);
    if identity != acct.state.lock().credential_identity {
        bail!("account identity changed; reload accounts");
    }
    let old = match &*acct.cred.read() {
        Credential::OAuth(o) => o.clone(),
        _ => return Ok(()),
    };
    // Another task refreshed, or found the token refused / on hold, while we waited for the lock.
    if let Some(answer) = refresh_gate(acct, force && !rotated(&old)) {
        return answer;
    }
    if old.access_token != token_before || !needs(acct) {
        return Ok(());
    }
    let self_minted = matches!(acct.provider, Provider::Vertex | Provider::Meta);
    if old.refresh_token.is_empty() && !self_minted {
        // Said once per access token, not on every minute's attempt.
        let access = crate::accounts::token_digest(&old.access_token);
        let mut st = acct.state.lock();
        if st.no_refresh_reported != Some(access) {
            st.no_refresh_reported = Some(access);
            tracing::warn!(account = %acct.label, "token refresh failed: no refresh token");
            st.set_error("refresh failed: no refresh token");
        }
        bail!("no refresh token");
    }
    let http = app.http.control_for_account(acct);
    let refreshing = acct.clone();
    let lock_wait = credential_lock_wait(app);
    let registration = app.refresh_tasks.register()?;
    // Once submitted, a refresh may rotate the provider's token even if the
    // waiting request is cancelled. Keep the bounded refresh + publication alive
    // independently; the account lock still coalesces concurrent callers.
    let result = tokio::spawn(async move {
        let _registration = registration;
        let _guard = guard;
        refresh_file_locked(&refreshing, http, old, margin, lock_wait).await
    })
    .await
    .context("token refresh task failed")?;
    let identity = acct.cred.read().identity(acct.provider);
    if identity != acct.state.lock().credential_identity {
        app.reload_accounts();
        bail!("account identity changed; reload accounts");
    }
    // Another process is refreshing this file: its new token is read on the next try, and
    // until then the current one serves if it still can.
    let still_forced = match &*acct.cred.read() {
        Credential::OAuth(o) => force && !rotated(o),
        _ => force,
    };
    if let Err(e) = &result
        && lock_busy(e)
        && !still_forced
        && matches!(&*acct.cred.read(), Credential::OAuth(o)
            if !o.access_token.is_empty() && o.expires_at.is_none_or(|t| t > Utc::now()))
    {
        tracing::info!(account = %acct.label, "another process is refreshing this sign-in; its current token still serves");
        return Ok(());
    }
    // A final answer still leaves the access token to serve with until it expires.
    if result.is_err()
        && let Some(answer) = refresh_gate(acct, still_forced)
    {
        return answer;
    }
    result
}

const REFRESH_LEAD: chrono::Duration = chrono::Duration::minutes(10);

/// Successful renewal can leave the new token inside the next check's lead.
/// Wait half its lifetime (at least 30 seconds, capped at expiry). Bind the
/// delay to that exact token pair so a file replacement takes effect at once.
#[derive(Debug, Clone)]
pub(crate) struct RefreshDelay {
    access: [u8; 32],
    refresh: [u8; 32],
    expires: chrono::DateTime<Utc>,
    until: chrono::DateTime<Utc>,
}

impl RefreshDelay {
    pub(crate) fn new(
        access: &str,
        refresh: &str,
        expires: Option<chrono::DateTime<Utc>>,
        lead: chrono::Duration,
    ) -> Option<Self> {
        let now = Utc::now();
        let expires = expires?;
        let life = expires - now;
        if life <= chrono::Duration::zero() || life > lead || access.is_empty() {
            return None;
        }
        Some(Self {
            access: crate::accounts::token_digest(access),
            refresh: crate::accounts::token_digest(refresh),
            expires,
            until: now + (life / 2).max(chrono::Duration::seconds(30)).min(life),
        })
    }

    pub(crate) fn active(
        &self,
        access: &str,
        refresh: &str,
        expires: Option<chrono::DateTime<Utc>>,
        now: chrono::DateTime<Utc>,
    ) -> bool {
        now < self.until
            && Some(self.expires) == expires
            && self.access == crate::accounts::token_digest(access)
            && self.refresh == crate::accounts::token_digest(refresh)
    }
}

/// The credential-file field saying when the token was last renewed (or signed in).
const LAST_REFRESH: &str = "last_refresh";

/// When a sign-in's token was last renewed and when [`refresher`] is due to renew it next,
/// as [`ensure_fresh`] and [`refresh_gate`] would decide it now. For display: times and
/// states, never a token or a provider's answer. `state` is one of
///
/// - `scheduled`: at `next`, give or take the refresher's minute; `reason` is `backoff` when
///   a refused try, not the token's end, sets that time
/// - `due`: at the refresher's next round
/// - `on_hold`: not before the owner acts; `reason` is `signin`, `account_on_hold` or `suspended`
/// - `off`: the account is switched off, which stops renewals too
/// - `no_refresh_token`: the token has an end but nothing to renew it with
/// - `unknown`: the token names no end, so only a refusal gets it renewed
pub(crate) fn renewal_view(
    provider: Provider,
    st: &crate::accounts::AccountState,
    o: &OAuth,
    now: chrono::DateTime<Utc>,
) -> Value {
    let last = o.raw.get(LAST_REFRESH).and_then(crate::accounts::parse_time).filter(|t| t.timestamp() > 0);
    let answer = |state: &str, next: Option<chrono::DateTime<Utc>>, reason: Option<&str>| {
        json!({
            "state": state,
            "last": last.map(|t| t.to_rfc3339()),
            "next": next.map(|t| t.to_rfc3339()),
            "reason": reason,
        })
    };
    if let Some(hold) = st.refresh_hold.as_ref().filter(|hold| hold.applies(o)) {
        return answer("on_hold", None, Some(if hold.account_on_hold { "account_on_hold" } else { "signin" }));
    }
    if st.google_hold.as_ref().is_some_and(|h| h.kind == crate::antigravity::HoldKind::Suspended) {
        return answer("on_hold", None, Some("suspended"));
    }
    if st.disabled {
        return answer("off", None, None);
    }
    let due = match o.expires_at {
        _ if o.access_token.is_empty() => now,
        Some(end) => end.checked_sub_signed(REFRESH_LEAD).unwrap_or(end),
        None => return answer("unknown", None, None),
    };
    if o.refresh_token.is_empty() && !matches!(provider, Provider::Vertex | Provider::Meta) {
        return answer("no_refresh_token", None, None);
    }
    let rested = st
        .refresh_delay
        .as_ref()
        .filter(|delay| delay.active(&o.access_token, &o.refresh_token, o.expires_at, now))
        .map_or(due, |delay| due.max(delay.until));
    let backoff = st.refresh_backoff.map(|(until, _)| until).filter(|until| *until > now.max(rested));
    match backoff {
        Some(until) => answer("scheduled", Some(until), Some("backoff")),
        None if rested > now => answer("scheduled", Some(rested), None),
        None => answer("due", None, None),
    }
}

/// Check provider holds, recent renewals and failure backoff before and after
/// acquiring the refresh lock. A refused token bypasses the proactive delay.
fn refresh_gate(acct: &Account, force: bool) -> Option<Result<()>> {
    let now = Utc::now();
    let mut st = acct.state.lock();
    let cred = acct.cred.read();
    let Credential::OAuth(o) = &*cred else { return None };
    let serving = !force && !o.access_token.is_empty() && o.expires_at.is_none_or(|t| t > now);
    if let Some(hold) = st.refresh_hold.as_ref().filter(|hold| hold.applies(o)) {
        let out = hold.out(o, now);
        if serving && !out {
            return Some(Ok(()));
        }
        let message = hold.gate_message();
        if out {
            drop(cred);
            st.report_held_out();
        }
        return Some(Err(anyhow!(message)));
    }
    if serving
        && st
            .refresh_delay
            .as_ref()
            .is_some_and(|delay| delay.active(&o.access_token, &o.refresh_token, o.expires_at, now))
    {
        return Some(Ok(()));
    }
    let (until, _) = st.refresh_backoff.filter(|(until, _)| *until > now)?;
    if serving {
        return Some(Ok(()));
    }
    Some(Err(anyhow!(
        "token refresh paused after invalid_client; next try in {} min",
        (until - now).num_minutes().max(1)
    )))
}

/// A different refresh token (a sign-in, a new file, a newer copy on disk) lifts a hold,
/// and with it the error that asked for the sign-in.
fn lift_stale_hold(acct: &Account) {
    let mut st = acct.state.lock();
    let Some(hold) = &st.refresh_hold else { return };
    if matches!(&*acct.cred.read(), Credential::OAuth(o) if hold.applies(o)) {
        return;
    }
    if let Some(id) = st.refresh_hold.take().and_then(|hold| hold.error_id) {
        st.clear_error_if(&id);
    }
}

/// The token endpoint's final answer to a Codex-style refresh, as safe text: one no retry
/// with the same refresh token can change. Sign in with ChatGPT holds its grant on it.
pub(crate) fn final_codex_answer(error: &anyhow::Error) -> Option<String> {
    let failure = error.downcast_ref::<OAuthResponseFailure>()?;
    final_refresh_answer(Provider::Codex, failure).then(|| failure.to_string())
}

/// Token-endpoint answers that no retry with the same refresh token can change. Vertex
/// mints from a service account (`invalid_grant` there can be clock skew) and Meta mints
/// its own keys, so neither is held. Only OpenAI's endpoint means a bare 401 for good.
fn final_refresh_answer(provider: Provider, failure: &OAuthResponseFailure) -> bool {
    if matches!(provider, Provider::Vertex | Provider::Meta) {
        return false;
    }
    match failure.classification {
        Some(code) => matches!(
            code,
            "invalid_grant"
                | "account_on_hold"
                | "refresh_token_expired"
                | "refresh_token_reused"
                | "refresh_token_invalidated"
                | "token_revoked"
        ),
        None => provider == Provider::Codex && failure.status == reqwest::StatusCode::UNAUTHORIZED,
    }
}

/// One refresh and what its failure means, each logged once, here. A final answer first
/// looks at the credential file: a CLI or a second Fusebox sharing it may have rotated
/// the token, so the refusal was for an old one. The newer token is used instead;
/// otherwise the refused token is held. `invalid_client` backs off, since it would
/// refuse every account of the provider alike.
async fn refresh_and_report(
    acct: &Arc<Account>,
    http: reqwest::Client,
    mut old: OAuth,
    margin: chrono::Duration,
) -> Result<()> {
    let mut adopted = false;
    loop {
        let result = refresh_locked(acct, http.clone(), old.clone()).await;
        let Err(error) = &result else {
            let mut st = acct.state.lock();
            st.refresh_backoff = None;
            // A passing failure (a 503, a timeout) ends with the refresh that worked.
            if st.last_error(Utc::now()).is_some_and(refresh_failure) {
                st.clear_error();
            }
            return result;
        };
        let failure = error.downcast_ref::<OAuthResponseFailure>().copied();
        if let Some(failure) = failure.filter(|f| final_refresh_answer(acct.provider, f)) {
            if !adopted && let Some(disk) = adopt_rotated(acct, &old) {
                adopted = true;
                tracing::info!(account = %acct.label, "the credential file holds a newer refresh token; using it");
                if !disk.access_token.is_empty() && disk.expires_at.is_none_or(|t| t - Utc::now() >= margin) {
                    return Ok(());
                }
                old = disk;
                continue;
            }
            let claude_on_hold = acct.provider == Provider::Claude && failure.classification == Some("account_on_hold");
            let mut hold = if claude_on_hold {
                tracing::warn!(
                    account = %acct.label,
                    "Claude account is on hold or restricted: {failure}; holding out of rotation until cleared and signed in again"
                );
                crate::accounts::RefreshHold::new_account_on_hold(
                    &old.refresh_token,
                    &old.access_token,
                    failure.to_string(),
                )
            } else {
                tracing::warn!(
                    account = %acct.label,
                    "token refresh failed for good: {failure}; it won't be retried until a sign-in"
                );
                crate::accounts::RefreshHold::new(&old.refresh_token, failure.to_string())
            };
            let mut st = acct.state.lock();
            st.set_error(hold.error_text());
            hold.error_id = st.last_error_id(Utc::now()).map(String::from);
            st.refresh_hold = Some(hold);
            return result;
        }
        tracing::warn!(account = %acct.label, "token refresh failed: {error:#}");
        let mut st = acct.state.lock();
        st.set_error(format!("refresh failed: {error}"));
        if failure.and_then(|f| f.classification) == Some("invalid_client") {
            let n = st.refresh_backoff.map_or(0, |(_, n)| n).saturating_add(1);
            let minutes = (5i64 << (n - 1).min(4)).min(60);
            st.refresh_backoff = Some((Utc::now() + chrono::Duration::minutes(minutes), n));
        }
        return result;
    }
}

/// An error a refresh left, which a later refresh or a sign-in ends.
pub(crate) fn refresh_failure(message: &str) -> bool {
    message.starts_with("refresh failed:") || message.starts_with("token refresh paused after invalid_client")
}

/// The credential file's copy when it has another refresh token than the refused one,
/// made the account's credential. Not while a save is pending (memory is newer than
/// the file then) or when the file now holds another account (a reload replaces it).
fn adopt_rotated(acct: &Account, refused: &OAuth) -> Option<OAuth> {
    let path = acct.path.as_ref()?;
    let pending = acct.pending_oauth_save.lock();
    let (provider, disk, _, _) = crate::accounts::read_oauth_file(path)?;
    if pending.is_some()
        || provider != acct.provider
        || disk.refresh_token.is_empty()
        || disk.refresh_token == refused.refresh_token
    {
        return None;
    }
    let mut state = acct.state.lock();
    let mut cred = acct.cred.write();
    let identity = Credential::OAuth(disk.clone()).identity(provider);
    if identity != state.credential_identity || cred.identity(provider) != state.credential_identity {
        return None;
    }
    let mut disk = disk;
    crate::siwc::carry(&cred, &mut disk, false, state.siwc.pending_save.is_some());
    if state.refresh_hold.as_ref().is_some_and(|h| !h.applies(&disk))
        && let Some(id) = state.refresh_hold.take().and_then(|h| h.error_id)
    {
        state.clear_error_if(&id);
    }
    *cred = Credential::OAuth(disk.clone());
    Some(disk)
}

/// The credential a Meta mint produces: the minted key on the minted base URL,
/// with no fixed expiry (the device token is what expires).
fn meta_oauth(old: &OAuth, minted: &Value) -> OAuth {
    OAuth {
        access_token: minted["api_key"].as_str().unwrap_or_default().to_string(),
        base_url: minted["base_url"].as_str().filter(|s| !s.is_empty()).map(String::from).or(old.base_url.clone()),
        expires_at: None,
        ..old.clone()
    }
}

/// The account-file fields a Meta mint changes: its tier's name (`subs_tier_name`,
/// "Muse Code Max Usage") and the opaque tier id it belongs to (`subs_tier_id`).
/// Meta named the tier when the account signed in, then answered later mints with
/// a null name and the same id, so a mint without a name never erases the saved
/// one. It does tie an id-less saved name (signed in before ids were kept) to its id.
pub(crate) fn meta_tier_fields(old: &OAuth, minted: &Value) -> Vec<(&'static str, Value)> {
    let text = |k: &str| minted[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    let (id, name) = (text("subs_tier_id"), text("subs_tier_name"));
    let mut out = vec![];
    if let Some(name) = name {
        if old.field("subs_tier_name") != Some(name) {
            out.push(("subs_tier_name", name.into()));
        }
        if old.field("subs_tier_id") != id {
            out.push(("subs_tier_id", id.map_or(Value::Null, Value::from)));
        }
    } else if let Some(id) = id
        && old.field("subs_tier_id").is_none()
        && old.field("subs_tier_name").is_some()
    {
        out.push(("subs_tier_id", id.into()));
    }
    out
}

/// Mints a Meta key under the account's refresh lock and returns the mint
/// response. Quota polling mints too, so it must never do so behind the refresh
/// lock's back. Meta hands back the account's same key, so an unchanged key and
/// tier are not published again (that would rewrite the account file on every poll).
pub(crate) async fn meta_mint_refresh(app: &App, acct: &Arc<Account>) -> Result<Value> {
    let _guard = acct.refresh_lock.clone().lock_owned().await;
    // A replaced account must not mint with the old allocation's device token.
    // Read the credential before locking state: publishing locks them the other way.
    let current = || {
        let identity = acct.cred.read().identity(acct.provider);
        identity == acct.state.lock().credential_identity
    };
    if !current() {
        bail!("account identity changed; reload accounts");
    }
    let old = match &*acct.cred.read() {
        Credential::OAuth(o) => o.clone(),
        _ => bail!("Meta subscription usage requires a signed-in account"),
    };
    let dca = old.field("dca_token").ok_or_else(|| anyhow!("no device token to mint a new key; sign in again"))?;
    let http = app.http.control_for_account(acct);
    let minted = device::meta_mint(&http, dca).await.map_err(sanitize_custom_error)?;
    let new = meta_oauth(&old, &minted);
    let tier = meta_tier_fields(&old, &minted);
    let same = new.access_token == old.access_token && new.base_url == old.base_url && tier.is_empty();
    let mut fields = tier;
    fields.push((LAST_REFRESH, Utc::now().to_rfc3339().into()));
    if !(if same { current() } else { publish_refreshed(acct, new, fields) }) {
        bail!("account identity changed; refresh result discarded");
    }
    Ok(minted)
}

async fn refresh_locked(acct: &Arc<Account>, http: reqwest::Client, old: OAuth) -> Result<()> {
    let mut extra: Vec<(&str, Value)> = vec![];
    let mut meta_minted: Option<Value> = None;
    let keep = |access: String, v: &Value| OAuth {
        access_token: access,
        refresh_token: v["refresh_token"].as_str().map(String::from).unwrap_or(old.refresh_token.clone()),
        expires_at: expiry(v),
        ..old.clone()
    };
    let new = match acct.provider {
        Provider::Claude => {
            let body = json!({
                "client_id": claude::CLIENT_ID,
                "grant_type": "refresh_token",
                "refresh_token": old.refresh_token,
                "scope": claude::SCOPE,
            });
            let token_url = claude::TOKEN_URL;
            #[cfg(test)]
            let token_url = old.field("token_endpoint").unwrap_or(token_url);
            let v = read_json(claude_headers(http.post(token_url)).json(&body).send().await.map_err(transport_error)?)
                .await?;
            OAuth {
                email: v["account"]["email_address"].as_str().map(String::from).or(old.email.clone()),
                account_id: v["account"]["uuid"].as_str().map(String::from).or(old.account_id.clone()),
                ..keep(access_of(&v)?, &v)
            }
        }
        Provider::Codex => {
            let form = [
                ("client_id", codex::CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", old.refresh_token.as_str()),
                ("scope", "openid profile email"),
            ];
            let v = read_json(
                http.post(codex::TOKEN_URL)
                    .header("Accept", "application/json")
                    .form(&form)
                    .send()
                    .await
                    .map_err(transport_error)?,
            )
            .await?;
            let id_token = v["id_token"].as_str().map(String::from);
            let claims = id_token.as_deref().map(jwt_claims).unwrap_or(Value::Null);
            if let Some(t) = id_token {
                extra.push(("id_token", t.into()));
            }
            OAuth {
                email: claims["email"].as_str().map(String::from).or(old.email.clone()),
                account_id: codex_refresh_account_id(&old, &claims),
                ..keep(access_of(&v)?, &v)
            }
        }
        Provider::Antigravity => {
            let form = [
                ("client_id", antigravity::CLIENT_ID),
                ("client_secret", antigravity::CLIENT_SECRET),
                ("grant_type", "refresh_token"),
                ("refresh_token", old.refresh_token.as_str()),
            ];
            let v =
                read_json(http.post(antigravity::TOKEN_URL).form(&form).send().await.map_err(transport_error)?).await?;
            extra.push(("expires_in", v["expires_in"].clone()));
            extra.push(("timestamp", Utc::now().timestamp_millis().into()));
            keep(access_of(&v)?, &v)
        }
        Provider::Kimi => {
            let device_id = old.field("device_id").map(String::from).unwrap_or_else(|| acct.device_id.clone());
            let domain = device::kimi::domain_of(&old);
            extra.push(("domain", domain.into()));
            let token_url = device::kimi::token_url(domain);
            #[cfg(test)]
            let token_url = old.field("token_endpoint").unwrap_or(token_url);
            let form = [
                ("client_id", device::kimi::CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", old.refresh_token.as_str()),
            ];
            let mut rb = http.post(token_url).header("accept", "application/json").form(&form);
            for (k, v) in device::kimi_headers(&device_id) {
                rb = rb.header(k, v);
            }
            let v = read_json(rb.send().await.map_err(transport_error)?).await?;
            keep(access_of(&v)?, &v)
        }
        Provider::Xai => {
            let endpoint = match old.field("token_endpoint") {
                Some(e) => e.to_string(),
                None => device::xai_token_endpoint(&http).await.map_err(sanitize_custom_error)?,
            };
            let form = [
                ("grant_type", "refresh_token"),
                ("client_id", device::xai::CLIENT_ID),
                ("refresh_token", old.refresh_token.as_str()),
            ];
            let v = read_json(
                http.post(&endpoint)
                    .header("accept", "application/json")
                    .form(&form)
                    .send()
                    .await
                    .map_err(transport_error)?,
            )
            .await?;
            if let Some(t) = v["id_token"].as_str() {
                extra.push(("id_token", t.into()));
            }
            keep(access_of(&v)?, &v)
        }
        Provider::Meta => {
            let dca =
                old.field("dca_token").ok_or_else(|| anyhow!("no device token to mint a new key; sign in again"))?;
            let minted = device::meta_mint(&http, dca).await.map_err(sanitize_custom_error)?;
            let new = meta_oauth(&old, &minted);
            extra.extend(meta_tier_fields(&old, &minted));
            meta_minted = Some(minted);
            new
        }
        Provider::Vertex => {
            let sa = old.raw.get("service_account").cloned().ok_or_else(|| anyhow!("no service account"))?;
            let (token, expires) = crate::vertex::mint(&http, &sa).await.map_err(sanitize_custom_error)?;
            OAuth { access_token: token, expires_at: Some(expires), ..old.clone() }
        }
        _ => return Ok(()),
    };
    extra.push((LAST_REFRESH, Utc::now().to_rfc3339().into()));
    if !publish_refreshed(acct, new, extra) {
        bail!("account identity changed; refresh result discarded");
    }
    // A Meta mint doubles as a fresh subscription reading; keep the quota it carried.
    if let Some(minted) = &meta_minted {
        crate::quota::usage(&mut acct.state.lock(), Provider::Meta, minted);
    }
    tracing::info!(account = %acct.label, "refreshed {} token", acct.provider.as_str());
    Ok(())
}

/// A refresh updates tokens, never the user's explicitly selected workspace.
fn codex_refresh_account_id(old: &OAuth, claims: &Value) -> Option<String> {
    old.account_id
        .clone()
        .or_else(|| claims["https://api.openai.com/auth"]["chatgpt_account_id"].as_str().map(String::from))
}

/// Token rotation is already committed by the provider. Keep its result usable
/// even if the local filesystem is temporarily unable to save it.
pub(crate) fn publish_refreshed(acct: &Account, mut credential: OAuth, mut extra: Vec<(&str, Value)>) -> bool {
    // Saving something else (Antigravity's project) or saving late is not a renewal: the
    // file keeps the time of the last one rather than the time it is written.
    if !extra.iter().any(|(key, _)| *key == LAST_REFRESH)
        && let Some(last) = credential.raw.get(LAST_REFRESH)
    {
        extra.push((LAST_REFRESH, last.clone()));
    }
    for (key, value) in &extra {
        credential.raw.insert((*key).into(), value.clone());
    }
    {
        let mut pending = acct.pending_oauth_save.lock();
        let mut fields = pending.as_ref().map(|saved| saved.extra.clone()).unwrap_or_default();
        for (key, value) in extra {
            fields.retain(|(existing, _)| existing != key);
            fields.push((key.into(), value));
        }
        let identity = Credential::OAuth(credential.clone()).identity(acct.provider);
        let mut state = acct.state.lock();
        let mut cred = acct.cred.write();
        if cred.identity(acct.provider) != state.credential_identity {
            *pending = None;
            return false;
        }
        // The outer sign-in's refresh never changes Sign in with ChatGPT: keep the grant
        // (and its switch) as memory holds them now, which a SIWC renewal may have changed
        // since this refresh started.
        crate::siwc::carry(&cred, &mut credential, true, false);
        let refreshed = Credential::OAuth(credential.clone());
        let expected_identity = pending
            .as_ref()
            .map(|save| save.expected_identity.clone())
            .unwrap_or_else(|| state.credential_identity.clone());
        // A Claude refresh that names the account uuid the file lacked is the same sign-in.
        let gained_uuid = acct.provider == Provider::Claude
            && matches!(&*cred, Credential::OAuth(old) if old.account_id.is_none()
                && credential.account_id.is_some()
                && old.base_url == credential.base_url
                && (old.email.is_none() || old.email == credential.email));
        *cred = refreshed;
        if gained_uuid {
            state.rebind_identity(identity);
        } else {
            state.update_identity(identity);
        }
        state.refresh_delay =
            RefreshDelay::new(&credential.access_token, &credential.refresh_token, credential.expires_at, REFRESH_LEAD);
        if acct.path.is_some() {
            *pending = Some(PendingOAuthSave {
                credential,
                expected_identity,
                extra: fields,
                retry_at: std::time::Instant::now(),
            });
        }
    }
    retry_pending_save(acct, true);
    let identity = acct.cred.read().identity(acct.provider);
    identity == acct.state.lock().credential_identity
}

/// [`retry_pending_save`] under the credential file's lock, as every other save of the
/// file: when another process holds it, this try is skipped and a later one saves.
pub(crate) async fn retry_pending_save_file_locked(acct: &Account, force: bool) {
    let due = acct
        .pending_oauth_save
        .lock()
        .as_ref()
        .is_some_and(|saved| force || saved.retry_at <= std::time::Instant::now());
    let Some(path) = acct.path.as_deref().filter(|_| due) else { return };
    if let Ok(_file_lock) = lock_credential_file(path, Duration::ZERO).await {
        retry_pending_save(acct, force);
    }
}

/// The caller holds the credential file's lock, or has found it can't be taken.
fn retry_pending_save(acct: &Account, force: bool) {
    let mut pending = acct.pending_oauth_save.lock();
    let (Some(saved), Some(path)) = (pending.as_ref(), acct.path.as_ref()) else { return };
    if !force && saved.retry_at > std::time::Instant::now() {
        return;
    }
    if let Some((provider, disk, _, _)) = crate::accounts::read_oauth_file(path) {
        let disk_identity = Credential::OAuth(disk).identity(provider);
        if disk_identity != saved.expected_identity
            && disk_identity != Credential::OAuth(saved.credential.clone()).identity(acct.provider)
        {
            // An external replacement can happen before the directory watcher
            // runs. Discard the old save and invalidate its in-memory allocation.
            *pending = None;
            let mut state = acct.state.lock();
            state.update_identity(disk_identity);
            state.set_error("account identity changed; refresh result discarded");
            return;
        }
    }
    let extra: Vec<_> = saved.extra.iter().map(|(key, value)| (key.as_str(), value.clone())).collect();
    match write_oauth_file(path, acct.provider, &saved.credential, &extra) {
        Ok(()) => {
            *pending = None;
            let mut state = acct.state.lock();
            if state
                .last_error(Utc::now())
                .is_some_and(|message| message.starts_with("saving refreshed credentials failed:"))
            {
                state.clear_error();
            }
        }
        Err(error) => {
            tracing::warn!(account = %acct.label, "refreshed credentials remain in memory; saving will be retried: {error}");
            acct.state.lock().set_error(format!("saving refreshed credentials failed: {error}"));
            pending.as_mut().unwrap().retry_at = std::time::Instant::now() + Duration::from_secs(30);
        }
    }
}

fn access_of(v: &Value) -> Result<String> {
    Ok(v["access_token"].as_str().ok_or_else(|| anyhow!("missing access_token"))?.to_string())
}

/// Fresh credentials plus any per-provider setup (Antigravity's Cloud project, a Claude
/// sign-in's account uuid).
pub async fn ensure_ready(app: &Arc<App>, acct: &Arc<Account>) -> Result<()> {
    ensure_fresh(app, acct, chrono::Duration::minutes(5), false).await?;
    if acct.provider == Provider::Antigravity && acct.is_oauth() {
        antigravity::ensure_ready(app, acct).await.map_err(sanitize_custom_error)?;
    }
    backfill_claude_account_uuid(app, acct);
    Ok(())
}

/// Periodically refreshes tokens that are about to expire.
pub async fn refresher(app: Arc<App>) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        stream::iter(app.pool.all())
            .for_each_concurrent(4, |acct| {
                let app = &app;
                async move {
                    retry_pending_save_file_locked(&acct, true).await;
                    if !acct.is_oauth() || acct.state.lock().disabled {
                        return;
                    }
                    // A suspended account serves nothing until its owner acts; a new token
                    // wouldn't change that, and a failed refresh only adds noise.
                    if acct.google_hold().is_some_and(|h| h.kind == crate::antigravity::HoldKind::Suspended) {
                        return;
                    }
                    // `ensure_fresh` logs and shows its failures, once each.
                    if let Err(e) = ensure_fresh(app, &acct, REFRESH_LEAD, false).await {
                        tracing::debug!(account = %acct.label, "token refresh: {e:#}");
                    }
                    // Sign in with ChatGPT renews on its own, only where it is on, and only
                    // within its lead and past `earliest_refresh_at` (its gate says when).
                    if crate::siwc::account_enabled(&acct) {
                        if let Err(e) = crate::siwc::retry_pending_save(&acct).await {
                            tracing::debug!(account = %acct.label, "saving the pending Sign in with ChatGPT grant: {e:#}");
                        }
                        if crate::siwc::unready(&acct).is_none()
                            && let Err(e) =
                                crate::siwc::ensure_fresh(app, &acct, crate::siwc::refresh_lead(), false).await
                        {
                            tracing::debug!(account = %acct.label, "Sign in with ChatGPT renewal: {e:#}");
                        }
                    }
                }
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::Pick;
    use crate::config::Config;

    struct Directory(std::path::PathBuf);

    impl Directory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("fusebox-oauth-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Anthropic refuses a sign-in link ("Invalid request format") unless it looks like
    /// Claude Code's: a state of 32 random bytes and the Console scope. A token refresh
    /// keeps the scopes it always named, and the other providers' links are as they were.
    #[test]
    fn a_claude_sign_in_link_carries_a_43_character_state_and_the_console_scope() {
        let query = |provider, state: &str| -> std::collections::HashMap<String, String> {
            let link = auth_url(provider, state, &pkce());
            url::Url::parse(&link).unwrap().query_pairs().into_owned().collect()
        };
        let state = random_state(Provider::Claude);
        assert_eq!(state.len(), 43, "{state}");
        assert_eq!(URL_SAFE_NO_PAD.decode(&state).unwrap().len(), 32);
        let claude = query(Provider::Claude, &state);
        assert_eq!(claude["state"], state, "the state survives the link as it is, case and all");
        assert_eq!(claude["scope"], format!("org:create_api_key {}", claude::SCOPE));
        assert_eq!(claude["scope"], claude::AUTHORIZE_SCOPE);
        assert!(!claude::SCOPE.contains("org:create_api_key"), "a refresh names the scopes it always did");

        for provider in [Provider::Codex, Provider::Antigravity] {
            let state = random_state(provider);
            assert_eq!(state.len(), 32, "{provider:?}");
            assert_eq!(query(provider, &state)["state"], state);
        }
        assert_eq!(query(Provider::Codex, "s")["scope"], "openid email profile offline_access");
        assert_eq!(query(Provider::Antigravity, "s")["scope"], antigravity::SCOPES);
    }

    #[test]
    fn codex_refresh_preserves_selected_workspace_before_claims_fallback() {
        let claims = json!({"https://api.openai.com/auth": {"chatgpt_account_id": "claims-default-workspace"}});
        let selected = OAuth { account_id: Some("selected-workspace".into()), ..Default::default() };
        assert_eq!(codex_refresh_account_id(&selected, &claims).as_deref(), Some("selected-workspace"));
        assert_eq!(codex_refresh_account_id(&OAuth::default(), &claims).as_deref(), Some("claims-default-workspace"));
        assert_eq!(codex_refresh_account_id(&OAuth::default(), &Value::Null), None);
    }

    #[test]
    fn refresh_keeps_removed_account_settings_removed() {
        let directory = Directory::new();
        let path = directory.0.join("account.json");
        std::fs::write(
            &path,
            json!({"type":"codex", "access_token":"old", "refresh_token":"old-refresh", "account_id":"workspace",
                "disabled":true, "priority":10, "operator_note":"removed", "retained":"keep"})
            .to_string(),
        )
        .unwrap();
        let app = App::new(
            Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() },
            directory.0.join("config.yaml"),
        );
        let account = app.pool.all()[0].clone();
        let Credential::OAuth(mut credential) = account.cred.read().clone() else { unreachable!() };
        // The dashboard enables the account, or an operator removes settings while
        // this allocation still holds the old credential metadata.
        crate::accounts::set_file_disabled(&path, false).unwrap();
        crate::accounts::set_file_field(&path, "priority", None).unwrap();
        crate::accounts::set_file_field(&path, "operator_note", None).unwrap();
        crate::accounts::set_file_field(&path, "added", Some(json!("new"))).unwrap();
        credential.access_token = "rotated".into();
        credential.refresh_token = "rotated-refresh".into();
        assert!(publish_refreshed(&account, credential, vec![("id_token", json!("rotated-id"))]));
        let disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for removed in ["disabled", "priority", "operator_note"] {
            assert!(disk.get(removed).is_none(), "refresh resurrected {removed}");
        }
        assert_eq!(disk["retained"], "keep");
        assert_eq!(disk["added"], "new");
        assert_eq!(disk["access_token"], "rotated");
        assert_eq!(disk["refresh_token"], "rotated-refresh");
        assert_eq!(disk["id_token"], "rotated-id");
        app.reload_accounts();
        assert!(!app.pool.all()[0].state.lock().disabled);
        assert_eq!(app.pool.all()[0].priority, 0);
    }

    fn claude_file_without_uuid(directory: &Directory) -> std::path::PathBuf {
        let path = directory.0.join("claude-user.json");
        std::fs::write(
            &path,
            json!({"type":"claude","access_token":"FAKE_ACCESS","refresh_token":"FAKE_REFRESH",
                "email":"user@example.test","retained":"keep"})
            .to_string(),
        )
        .unwrap();
        path
    }

    async fn wait_for_profile(acct: &Account) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while acct.state.lock().account_uuid_in_flight {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("background profile task finished");
    }

    #[tokio::test]
    async fn kimi_refresh_persists_the_resolved_domain_after_normalizing_the_file_type() {
        for (kind, domain) in [("kimi-ai", "kimi.ai"), ("kimi", "kimi.com")] {
            let directory = Directory::new();
            let endpoint =
                TokenEndpoint::new(vec![("old", 200, json!({"access_token":"new","expires_in":3600}))]).await;
            let path = directory.0.join("account.json");
            std::fs::write(
                &path,
                json!({"type":kind,"access_token":"old","refresh_token":"old","token_endpoint":endpoint.url})
                    .to_string(),
            )
            .unwrap();
            let app = App::new(
                Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() },
                directory.0.join("config.yaml"),
            );
            let acct = app.pool.all().remove(0);
            ensure_fresh(&app, &acct, chrono::Duration::zero(), true).await.unwrap();
            let (_, disk, _, _) = crate::accounts::read_oauth_file(&path).unwrap();
            assert_eq!(disk.field("type"), Some("kimi"));
            assert_eq!(disk.field("domain"), Some(domain));
            assert_eq!(device::kimi::domain_of(&disk), domain);
        }
    }

    #[tokio::test]
    async fn profile_401_refreshes_once_and_retries_with_the_new_access_token() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let server = crate::routing_tests::serve(
            axum::Router::new()
                .route(
                    "/token",
                    axum::routing::post(|| async { axum::Json(json!({"access_token":"renewed","expires_in":3600})) }),
                )
                .route(
                    "/profile",
                    axum::routing::get(move |headers: axum::http::HeaderMap| {
                        let n = seen.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if n == 0 {
                                assert_eq!(headers["authorization"], "Bearer FAKE_ACCESS");
                                (axum::http::StatusCode::UNAUTHORIZED, axum::Json(json!({})))
                            } else {
                                assert_eq!(headers["authorization"], "Bearer renewed");
                                (axum::http::StatusCode::OK, axum::Json(json!({"account":{"uuid":"renewed-uuid"}})))
                            }
                        }
                    }),
                ),
        )
        .await;
        let directory = Directory::new();
        let path = claude_file_without_uuid(&directory);
        crate::accounts::set_file_field(&path, "token_endpoint", Some(json!(format!("{}/token", server.url)))).unwrap();
        let app = App::new(
            Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() },
            directory.0.join("config.yaml"),
        );
        *app.claude_profile_test_url.lock() = Some(format!("{}/profile", server.url));
        let acct = app.pool.all().remove(0);
        ensure_ready(&app, &acct).await.unwrap();
        wait_for_profile(&acct).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(crate::upstream::creds(&acct).3.as_deref(), Some("renewed-uuid"));
        assert!(acct.state.lock().account_uuid_backoff.is_none());
    }

    #[tokio::test]
    async fn a_claude_sign_in_without_account_uuid_gets_it_from_its_profile_once() {
        use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let status = Arc::new(AtomicU16::new(403));
        let (seen, answer) = (calls.clone(), status.clone());
        let router = axum::Router::new().route(
            "/api/oauth/profile",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let (seen, answer) = (seen.clone(), answer.clone());
                async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(headers["authorization"], "Bearer FAKE_ACCESS");
                    let status = answer.load(Ordering::SeqCst);
                    let body = if status == 200 {
                        json!({"account":{"uuid":"acct-uuid-1","email":"user@example.test"}})
                    } else {
                        json!({"error":{"type":"permission_error","message":"setup tokens have no profile"}})
                    };
                    (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(body))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let directory = Directory::new();
        let path = claude_file_without_uuid(&directory);
        let app = App::new(
            Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() },
            directory.0.join("config.yaml"),
        );
        *app.claude_profile_test_url.lock() = Some(format!("{origin}/api/oauth/profile"));
        let account = app.pool.all()[0].clone();
        assert!(lacks_account_uuid(&account));
        let paused = Utc::now() + chrono::Duration::minutes(10);
        account.rate_limit("claude-opus-5-5", paused, "429: limited");
        let (identity, epoch) = {
            let st = account.state.lock();
            (st.credential_identity.clone(), st.identity_epoch)
        };

        // A refused profile (a setup token) isn't asked again on the next request.
        ensure_ready(&app, &account).await.unwrap();
        assert!(account.state.lock().account_uuid_in_flight, "ensure_ready returns before the profile read");
        ensure_ready(&app, &account).await.unwrap();
        wait_for_profile(&account).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(lacks_account_uuid(&account));
        let (retry_at, failures) = account.state.lock().account_uuid_backoff.unwrap();
        assert_eq!(failures, 1);
        assert!(retry_at > std::time::Instant::now() + Duration::from_secs(5 * 3600));

        // Once it answers, the uuid is in the file and in memory, and nothing else moves.
        status.store(200, Ordering::SeqCst);
        account.state.lock().account_uuid_backoff = None;
        ensure_ready(&app, &account).await.unwrap();
        wait_for_profile(&account).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(crate::upstream::creds(&account).3.as_deref(), Some("acct-uuid-1"));
        let disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk["account_uuid"], "acct-uuid-1");
        assert_eq!((&disk["access_token"], &disk["refresh_token"]), (&json!("FAKE_ACCESS"), &json!("FAKE_REFRESH")));
        assert_eq!(disk["retained"], "keep");
        {
            let st = account.state.lock();
            assert_eq!(st.credential_identity, account.cred.read().identity(Provider::Claude));
            assert_ne!(st.credential_identity, identity);
            assert_eq!(st.identity_epoch, epoch + 1, "prepared requests carry the new uuid");
            assert!(st.account_uuid_backoff.is_none());
        }
        assert_eq!(account.cooling_until("claude-opus-5-5"), Some(paused), "the account keeps its pauses");
        // A reload finds the same sign-in.
        app.reload_accounts();
        let reloaded = app.pool.all()[0].clone();
        assert_eq!(reloaded.cooling_until("claude-opus-5-5"), Some(paused));
        assert_eq!(reloaded.state.lock().identity_epoch, epoch + 1);
        // Nothing more to ask.
        ensure_ready(&app, &reloaded).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn uuid_save_releases_account_locks_and_rechecks_the_epoch_after_io() {
        let directory = Directory::new();
        let path = claude_file_without_uuid(&directory);
        let app = App::new(
            Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() },
            directory.0.join("config.yaml"),
        );
        let acct = app.pool.all().remove(0);
        let epoch = acct.state.lock().identity_epoch;
        let _guard = acct.refresh_lock.lock().await;
        let _file = lock_credential_file(&path, CREDENTIAL_LOCK_WAIT).await.unwrap();
        let mut wrote = false;
        let saved = adopt_claude_account_uuid_locked(&acct, "uuid", epoch, |path, key, value| {
            assert!(acct.cred.try_write().is_some());
            let mut state = acct.state.try_lock().expect("state lock released for disk I/O");
            state.identity_epoch += 1;
            drop(state);
            wrote = true;
            crate::accounts::set_file_field(path, key, value)
        });
        assert!(wrote && saved.is_none());
        assert!(lacks_account_uuid(&acct));
    }

    #[tokio::test]
    async fn shutdown_cancels_a_stalled_profile_read_and_drains_its_registration() {
        let started = Arc::new(tokio::sync::Notify::new());
        let signal = started.clone();
        let server = crate::routing_tests::serve(axum::Router::new().fallback(move || {
            signal.notify_one();
            std::future::pending::<String>()
        }))
        .await;
        let dir = Directory::new();
        claude_file_without_uuid(&dir);
        let app = App::new(
            Config { auth_dir: dir.0.to_string_lossy().into(), ..Default::default() },
            dir.0.join("config.yaml"),
        );
        *app.claude_profile_test_url.lock() = Some(server.url.clone());
        let acct = app.pool.all().remove(0);
        tokio::time::timeout(Duration::from_secs(2), ensure_ready(&app, &acct)).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(2), started.notified()).await.unwrap();
        app.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(2), app.refresh_tasks.shutdown()).await.unwrap();
        assert!(!acct.state.lock().account_uuid_in_flight);
        assert!(acct.state.lock().account_uuid_backoff.is_none());
        assert!(lacks_account_uuid(&acct));
    }

    #[tokio::test]
    async fn an_account_uuid_is_only_adopted_for_the_sign_in_the_file_still_holds() {
        let directory = Directory::new();
        let path = claude_file_without_uuid(&directory);
        let app = App::new(
            Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() },
            directory.0.join("config.yaml"),
        );
        let account = app.pool.all()[0].clone();
        let epoch = account.state.lock().identity_epoch;
        assert!(!adopt_claude_account_uuid(&account, "bad uuid with spaces", epoch).await);
        assert!(!adopt_claude_account_uuid(&account, "", epoch).await);
        // Another sign-in replaced the file meanwhile: the reload sorts that out.
        crate::accounts::set_file_field(&path, "email", Some(json!("someone-else@example.test"))).unwrap();
        assert!(!adopt_claude_account_uuid(&account, "acct-uuid-1", epoch).await);
        assert!(lacks_account_uuid(&account));
        let disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(disk.get("account_uuid").is_none());
        // A gateway sign-in (`base_url`) is left alone.
        crate::accounts::set_file_field(&path, "email", Some(json!("user@example.test"))).unwrap();
        crate::accounts::set_file_field(&path, "base_url", Some(json!("https://gateway.example"))).unwrap();
        app.reload_accounts();
        assert!(!lacks_account_uuid(&app.pool.all()[0]));
        assert!(!adopt_claude_account_uuid(&app.pool.all()[0], "acct-uuid-1", epoch).await);
        // Backoff: refusals wait six hours, other failures from five minutes up.
        assert_eq!(account_uuid_backoff(1, true), Duration::from_secs(6 * 3600));
        assert_eq!(account_uuid_backoff(1, false), Duration::from_secs(300));
        assert_eq!(account_uuid_backoff(3, false), Duration::from_secs(1200));
        assert_eq!(account_uuid_backoff(30, false), Duration::from_secs(6 * 3600));
    }

    #[test]
    fn a_claude_refresh_that_names_the_missing_uuid_keeps_the_accounts_state() {
        let directory = Directory::new();
        let path = claude_file_without_uuid(&directory);
        let app = App::new(
            Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() },
            directory.0.join("config.yaml"),
        );
        let account = app.pool.all()[0].clone();
        let paused = Utc::now() + chrono::Duration::minutes(10);
        account.rate_limit("claude-opus-5-5", paused, "429: limited");
        let epoch = account.state.lock().identity_epoch;
        let Credential::OAuth(mut credential) = account.cred.read().clone() else { unreachable!() };
        credential.access_token = "FAKE_ROTATED".into();
        credential.account_id = Some("acct-uuid-1".into());
        assert!(publish_refreshed(&account, credential.clone(), vec![]));
        assert_eq!(account.cooling_until("claude-opus-5-5"), Some(paused));
        assert_eq!(account.state.lock().identity_epoch, epoch + 1);
        let disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk["account_uuid"], "acct-uuid-1");
        // A different sign-in is still a new account.
        credential.account_id = Some("acct-uuid-2".into());
        assert!(publish_refreshed(&account, credential, vec![]));
        assert!(account.cooling_until("claude-opus-5-5").is_none());
    }

    #[test]
    fn publishing_rotation_updates_identity_only_when_the_owner_changes() {
        let directory = Directory::new();
        std::fs::write(
            directory.0.join("account.json"),
            json!({
                "type": "codex", "access_token": "FAKE_OLD_ACCESS", "account_id": "selected-workspace",
            })
            .to_string(),
        )
        .unwrap();
        let cfg = Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() };
        let app = App::new(cfg, directory.0.join("config.yaml"));
        let account = app.pool.all().pop().unwrap();
        let epoch = account.state.lock().identity_epoch;
        let identity = account.state.lock().credential_identity.clone();
        let Credential::OAuth(mut credential) = account.cred.read().clone() else { unreachable!() };
        credential.access_token = "FAKE_ROTATED_ACCESS".into();
        credential.refresh_token = "FAKE_ROTATED_REFRESH".into();
        credential.email = Some("updated@example.test".into());
        publish_refreshed(&account, credential.clone(), vec![]);
        assert_eq!(account.state.lock().identity_epoch, epoch);
        assert_eq!(account.state.lock().credential_identity, identity);
        credential.account_id = Some("replacement-workspace".into());
        publish_refreshed(&account, credential.clone(), vec![]);
        assert_eq!(account.state.lock().identity_epoch, epoch + 1);
        assert_eq!(account.state.lock().credential_identity, Credential::OAuth(credential).identity(Provider::Codex));
        assert_ne!(account.state.lock().credential_identity, identity);
        app.reload_accounts();
        assert_eq!(
            app.pool.all()[0].state.lock().identity_epoch,
            epoch + 1,
            "reload must not count the same change again"
        );
    }

    #[tokio::test]
    async fn refresh_errors_and_account_status_exclude_response_and_redirect_secrets() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cases = [
            (400, json!({"error":"invalid_grant", "error_description":"FAKE_SECRET_MARKER", "refresh_token":"FAKE_SECRET_MARKER"}).to_string(), "HTTP 400 (invalid_grant); sign in again"),
            (401, json!({"error":"FAKE_SECRET_MARKER", "error_description":"FAKE_SECRET_MARKER"}).to_string(), "HTTP 401"),
            (503, "FAKE_SECRET_MARKER".into(), "HTTP 503"),
            (307, "FAKE_SECRET_MARKER".into(), "HTTP 307"),
            (200, "{\"FAKE_SECRET_MARKER\": broken FAKE_SECRET_MARKER}".into(), "invalid OAuth response"),
        ];
        for (status, body, expected) in cases {
            let directory = Directory::new();
            let redirected = Arc::new(AtomicUsize::new(0));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let router = axum::Router::new()
                .route(
                    "/token",
                    axum::routing::post(move |form: String| {
                        let body = body.clone();
                        async move {
                            assert!(form.contains("refresh_token=FAKE_REFRESH_REQUEST_MARKER"));
                            (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                [("location", "/target?secret=FAKE_SECRET_MARKER")],
                                body,
                            )
                        }
                    }),
                )
                .route(
                    "/target",
                    axum::routing::any({
                        let redirected = redirected.clone();
                        move || {
                            let redirected = redirected.clone();
                            async move {
                                redirected.fetch_add(1, Ordering::Relaxed);
                                "unexpected"
                            }
                        }
                    }),
                );
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            std::fs::write(directory.0.join("account.json"), json!({
                "type":"xai", "access_token":"FAKE_ACCESS_REQUEST_MARKER", "refresh_token":"FAKE_REFRESH_REQUEST_MARKER",
                "expired": (Utc::now() - chrono::Duration::minutes(1)).to_rfc3339(), "token_endpoint":endpoint,
            }).to_string()).unwrap();
            let cfg = Config {
                auth_dir: directory.0.to_string_lossy().into(),
                proxy_url: "direct".into(),
                ..Default::default()
            };
            let app = App::new(cfg, directory.0.join("config.yaml"));
            let account = app.pool.all().pop().unwrap();
            let error = ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
            // A held refresh token is kept as a digest only.
            let state = format!("{:?}", *account.state.lock());
            for message in [format!("{error:#}"), format!("{error:?}"), account.snapshot().to_string(), state] {
                assert!(!message.contains("FAKE_SECRET_MARKER"), "unsafe OAuth failure: {message}");
                assert!(!message.contains("FAKE_REFRESH_REQUEST_MARKER"));
            }
            assert_eq!(redirected.load(Ordering::Relaxed), 0);
            server.abort();
        }
    }

    /// A token endpoint that answers each refresh token as told (default: `invalid_grant`)
    /// and counts its calls.
    struct TokenEndpoint {
        url: String,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
    }

    impl TokenEndpoint {
        async fn new(answers: Vec<(&'static str, u16, Value)>) -> Self {
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/token", listener.local_addr().unwrap());
            let router = axum::Router::new().route(
                "/token",
                axum::routing::post({
                    let calls = calls.clone();
                    move |form: String| {
                        calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let (status, body) = answers
                            .iter()
                            .find(|(token, ..)| {
                                form.contains(&format!("refresh_token={token}&"))
                                    || form.ends_with(&format!("refresh_token={token}"))
                            })
                            .map(|(_, status, body)| (*status, body.clone()))
                            .unwrap_or((400, json!({"error":"invalid_grant"})));
                        async move { (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(body)) }
                    }
                }),
            );
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Self { url, calls, server }
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl Drop for TokenEndpoint {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// An xAI sign-in (its token endpoint is configurable) whose access token expires in `left`.
    fn signed_in(directory: &Directory, endpoint: &TokenEndpoint, refresh: &str, left: chrono::Duration) -> Arc<App> {
        std::fs::write(
            directory.0.join("account.json"),
            json!({"type":"xai", "access_token":"FAKE_ACCESS", "refresh_token":refresh,
                "expired": (Utc::now() + left).to_rfc3339(), "token_endpoint":endpoint.url})
            .to_string(),
        )
        .unwrap();
        let cfg =
            Config { auth_dir: directory.0.to_string_lossy().into(), proxy_url: "direct".into(), ..Default::default() };
        App::new(cfg, directory.0.join("config.yaml"))
    }

    #[tokio::test]
    async fn short_lived_renewals_are_shared_until_due_unless_rejected_or_expired() {
        let directory = Directory::new();
        let endpoint = TokenEndpoint::new(vec![(
            "FAKE_OK",
            200,
            json!({
                "access_token":"FAKE_NEW", "refresh_token":"FAKE_OK", "expires_in":120
            }),
        )])
        .await;
        let app = signed_in(&directory, &endpoint, "FAKE_OK", chrono::Duration::minutes(3));
        let account = app.pool.all().pop().unwrap();
        let lead = chrono::Duration::minutes(5);
        let (bg, request) =
            tokio::join!(ensure_fresh(&app, &account, REFRESH_LEAD, false), ensure_fresh(&app, &account, lead, false));
        bg.unwrap();
        request.unwrap();
        app.reload_accounts();
        let account = app.pool.all().pop().unwrap();
        ensure_ready(&app, &account).await.unwrap();
        ensure_fresh_for_token(&app, &account, lead, true, Some("FAKE_ACCESS")).await.unwrap();
        assert_eq!(endpoint.calls(), 1);
        let delay = account.state.lock().refresh_delay.clone().unwrap();
        let now = Utc::now();
        assert!(delay.active("FAKE_NEW", "FAKE_OK", Some(delay.expires), now));
        assert!(!delay.active("FAKE_NEW", "replacement", Some(delay.expires), now));
        assert!(!delay.active("FAKE_NEW", "FAKE_OK", Some(delay.expires), now + chrono::Duration::seconds(61)));
        ensure_fresh_for_token(&app, &account, lead, true, Some("FAKE_NEW")).await.unwrap();
        assert_eq!(endpoint.calls(), 2);
        if let Credential::OAuth(o) = &mut *account.cred.write() {
            o.expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
        }
        ensure_ready(&app, &account).await.unwrap();
        assert_eq!(endpoint.calls(), 3);
    }

    /// What the accounts page says of the next renewal is what the refresher would do.
    #[test]
    fn the_shown_renewal_follows_the_refresh_policy() {
        use crate::accounts::{AccountState, RefreshHold};
        let now = Utc::now();
        let minutes = chrono::Duration::minutes;
        let last = now - minutes(50);
        let token = |left: Option<i64>| OAuth {
            access_token: "FAKE_ACCESS".into(),
            refresh_token: "FAKE_REFRESH".into(),
            expires_at: left.map(|left| now + minutes(left)),
            raw: json!({"last_refresh": last.to_rfc3339()}).as_object().unwrap().clone(),
            ..Default::default()
        };
        let view = |st: &AccountState, o: &OAuth| renewal_view(Provider::Claude, st, o, now);
        let shown = |state: &str, next: Option<chrono::DateTime<Utc>>, reason: Option<&str>| {
            let next = next.map(|t| t.to_rfc3339());
            json!({"state": state, "last": last.to_rfc3339(), "next": next, "reason": reason})
        };
        let with = |set: &dyn Fn(&mut AccountState)| {
            let mut st = AccountState::default();
            set(&mut st);
            st
        };
        let idle = AccountState::default();
        // Ten minutes before the token ends, and at once inside those ten minutes.
        assert_eq!(view(&idle, &token(Some(60))), shown("scheduled", Some(now + minutes(50)), None));
        for left in [10, 3, -5] {
            assert_eq!(view(&idle, &token(Some(left))), shown("due", None, None), "{left} minutes left");
        }
        assert_eq!(view(&idle, &OAuth { access_token: String::new(), ..token(None) }), shown("due", None, None));
        // Without an end there is no schedule, and without a refresh token no renewal.
        assert_eq!(view(&idle, &token(None)), shown("unknown", None, None));
        let bare = OAuth { refresh_token: String::new(), ..token(Some(60)) };
        assert_eq!(view(&idle, &bare), shown("no_refresh_token", None, None));
        assert_eq!(renewal_view(Provider::Vertex, &idle, &bare, now)["state"], "scheduled", "it mints its own");

        // A short-lived token rests for half its life, though it is inside the lead.
        let short = token(Some(8));
        let delay =
            RefreshDelay::new(&short.access_token, &short.refresh_token, short.expires_at, REFRESH_LEAD).unwrap();
        let until = delay.until;
        let rested = with(&|st| st.refresh_delay = Some(delay.clone()));
        assert_eq!(view(&rested, &short), shown("scheduled", Some(until), None));
        assert_eq!(view(&rested, &token(Some(3))), shown("due", None, None), "the rest is for that token alone");

        // After `invalid_client`, not before the pause ends; a pause that ends earlier changes nothing.
        let backoff = |until| with(&|st| st.refresh_backoff = Some((until, 1)));
        let later = now + minutes(20);
        assert_eq!(view(&backoff(later), &token(Some(3))), shown("scheduled", Some(later), Some("backoff")));
        assert_eq!(view(&backoff(later), &token(Some(60))), shown("scheduled", Some(now + minutes(50)), None));
        assert_eq!(view(&backoff(now - minutes(1)), &token(Some(3))), shown("due", None, None));

        // A hold waits for its owner, whatever the clock says; another refresh token isn't held.
        let held = |hold: RefreshHold| {
            with(&|st| {
                st.refresh_hold = Some(hold.clone());
                st.disabled = true;
            })
        };
        let refused = held(RefreshHold::new("FAKE_REFRESH", "invalid_grant FAKE_ANSWER".into()));
        assert_eq!(view(&refused, &token(Some(60))), shown("on_hold", None, Some("signin")));
        let restricted = held(RefreshHold::new_account_on_hold("FAKE_REFRESH", "FAKE_ACCESS", "x".into()));
        assert_eq!(view(&restricted, &token(Some(60))), shown("on_hold", None, Some("account_on_hold")));
        let old = held(RefreshHold::new("FAKE_OLDER", "invalid_grant".into()));
        assert_eq!(view(&old, &token(Some(60))), shown("off", None, None), "switched off, so not renewed");
        let google = |kind: crate::antigravity::HoldKind| {
            let hold = json!({"kind": kind, "message": "FAKE_ANSWER", "since": now.to_rfc3339()});
            with(&|st| st.google_hold = serde_json::from_value(hold.clone()).unwrap())
        };
        let suspended = view(&google(crate::antigravity::HoldKind::Suspended), &token(Some(60)));
        assert_eq!(suspended, shown("on_hold", None, Some("suspended")));
        assert_eq!(view(&google(crate::antigravity::HoldKind::Verify), &token(Some(60)))["state"], "scheduled");

        // A missing or empty time (CLIProxyAPI's zero one) is no time.
        for none in [Value::Null, "".into(), "0001-01-01T00:00:00Z".into(), 0.into()] {
            let mut never = token(Some(60));
            never.raw.insert("last_refresh".into(), none.clone());
            assert_eq!(view(&idle, &never)["last"], Value::Null, "{none}");
        }
    }

    #[tokio::test]
    async fn the_last_renewal_is_the_refresh_itself_and_never_shows_a_token() {
        let directory = Directory::new();
        let answer = json!({"access_token":"FAKE_NEW", "refresh_token":"FAKE_NEXT", "expires_in":3600});
        let endpoint = TokenEndpoint::new(vec![("FAKE_OK", 200, answer)]).await;
        let app = signed_in(&directory, &endpoint, "FAKE_OK", chrono::Duration::minutes(3));
        let account = app.pool.all().pop().unwrap();
        let view = |account: &Account| account.snapshot()["token_refresh"].clone();
        assert_eq!(view(&account), json!({"state":"due", "last":null, "next":null, "reason":null}));

        let before = Utc::now();
        ensure_fresh(&app, &account, REFRESH_LEAD, false).await.unwrap();
        let shown = view(&account);
        let last = crate::accounts::parse_time(&shown["last"]).unwrap();
        assert!(last >= before && last <= Utc::now(), "{shown}");
        let next = crate::accounts::parse_time(&shown["next"]).unwrap() - last;
        assert!(shown["state"] == "scheduled" && (next.num_minutes() - 50).abs() <= 1, "{shown}");
        for secret in ["FAKE_NEW", "FAKE_NEXT", "FAKE_OK"] {
            assert!(!account.snapshot().to_string().contains(secret));
        }
        // The file has that same time, so a restart shows it too.
        let file = directory.0.join("account.json");
        let saved = |file: &std::path::Path| -> Value {
            serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
        };
        assert_eq!(saved(&file)["last_refresh"], shown["last"]);
        app.reload_accounts();
        assert_eq!(view(&app.pool.all().pop().unwrap()), shown);

        // Saving something else about the sign-in, as Antigravity's project, isn't a renewal.
        let account = app.pool.all().pop().unwrap();
        let Credential::OAuth(mut same) = account.cred.read().clone() else { unreachable!() };
        same.project_id = Some("project".into());
        assert!(publish_refreshed(&account, same, vec![]));
        assert_eq!(view(&account)["last"], shown["last"]);
        assert_eq!((&saved(&file)["project_id"], &saved(&file)["last_refresh"]), (&json!("project"), &shown["last"]));
    }

    #[tokio::test]
    async fn a_final_refresh_answer_is_asked_once_whoever_asks_again() {
        let directory = Directory::new();
        let endpoint = TokenEndpoint::new(vec![]).await;
        let app = signed_in(&directory, &endpoint, "FAKE_REFUSED", -chrono::Duration::minutes(1));
        let account = app.pool.all().pop().unwrap();
        let error = ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.unwrap_err();
        assert!(error.to_string().contains("sign in again"), "{error:#}");
        assert_eq!(endpoint.calls(), 1);
        let first_error = account.state.lock().last_error_id(Utc::now()).map(String::from);
        // The request path, a forced refresh after a 401, the periodic refresher's margin,
        // quota and discovery checks, the dashboard's refresh button: none asks again.
        for (margin, force) in [(5, false), (5, true), (10, false), (60, true)] {
            let error = ensure_fresh(&app, &account, chrono::Duration::minutes(margin), force).await.unwrap_err();
            assert!(error.to_string().contains("sign in again"), "{error:#}");
        }
        assert!(ensure_ready(&app, &account).await.is_err());
        assert_eq!(endpoint.calls(), 1);
        assert_eq!(account.state.lock().last_error_id(Utc::now()).map(String::from), first_error, "said once");
        // Out of rotation as a disabled account is, not paused: a pause would hide the
        // sign-in fault behind "Cooling".
        assert!(account.held_out());
        let cfg = app.cfg();
        assert!(matches!(app.pool.pick("grok-4.20", &[], &cfg, None, None, &Default::default()), Pick::None));
        let st = account.state.lock();
        assert!(st.pauses(Utc::now()).is_empty());
        assert!(crate::push::signin_error(st.last_error(Utc::now()).unwrap()));
        assert!(!st.last_error(Utc::now()).unwrap().contains("FAKE_REFUSED"));
    }

    #[tokio::test]
    async fn a_refused_refresh_token_serves_until_its_access_token_expires() {
        let directory = Directory::new();
        let endpoint = TokenEndpoint::new(vec![]).await;
        let app = signed_in(&directory, &endpoint, "FAKE_REFUSED", chrono::Duration::minutes(3));
        let account = app.pool.all().pop().unwrap();
        let cfg = app.cfg();
        // Due for renewal within the 5-minute margin, but still valid for 3 minutes.
        ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.unwrap();
        ensure_ready(&app, &account).await.unwrap();
        assert_eq!(endpoint.calls(), 1);
        assert!(!account.held_out());
        assert!(matches!(app.pool.pick("grok-4.20", &[], &cfg, None, None, &Default::default()), Pick::Ok(..)));
        // A successful request doesn't end the need to sign in again.
        account.record_ok();
        assert!(crate::push::signin_error(account.state.lock().last_error(Utc::now()).unwrap()));
        // The provider refusing the access token too ends serving at once.
        assert!(ensure_fresh(&app, &account, chrono::Duration::minutes(5), true).await.is_err());
        account.state.lock().clear_error();
        assert!(account.refuse_access());
        assert!(account.held_out());
        assert!(crate::push::signin_error(account.state.lock().last_error(Utc::now()).unwrap()), "shown again");
        assert!(matches!(app.pool.pick("grok-4.20", &[], &cfg, None, None, &Default::default()), Pick::None));
        assert_eq!(endpoint.calls(), 1);
        // Expiry does the same without a refusal.
        let app = signed_in(&directory, &endpoint, "FAKE_REFUSED", chrono::Duration::minutes(3));
        let account = app.pool.all().pop().unwrap();
        ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.unwrap();
        if let Credential::OAuth(o) = &mut *account.cred.write() {
            o.expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
        }
        assert!(account.held_out());
        assert!(ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.is_err());
        assert_eq!(endpoint.calls(), 2, "one per App: a restart may ask once");
    }

    #[tokio::test]
    async fn the_hold_lifts_for_a_new_file_or_a_newer_token_already_on_disk() {
        let fresh = json!({"access_token":"FAKE_RENEWED", "refresh_token":"FAKE_NEXT", "expires_in":3600});
        let endpoint = TokenEndpoint::new(vec![("FAKE_ON_DISK", 200, fresh)]).await;
        // A new credential file with another refresh token, picked up by a reload.
        let directory = Directory::new();
        let app = signed_in(&directory, &endpoint, "FAKE_REFUSED", -chrono::Duration::minutes(1));
        let account = app.pool.all().pop().unwrap();
        assert!(ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.is_err());
        assert!(account.held_out());
        std::fs::write(
            directory.0.join("account.json"),
            json!({"type":"xai", "access_token":"FAKE_NEW", "refresh_token":"FAKE_NEW_REFRESH",
                "expired": (Utc::now() + chrono::Duration::hours(1)).to_rfc3339(), "token_endpoint":endpoint.url})
            .to_string(),
        )
        .unwrap();
        app.reload_accounts();
        let account = app.pool.all().pop().unwrap();
        assert!(!account.held_out());
        ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.unwrap();
        assert!(account.state.lock().refresh_hold.is_none());
        assert_eq!(account.state.lock().last_error(Utc::now()), None, "the sign-in error ends with the hold");
        assert_eq!(endpoint.calls(), 1);

        // Another program rotated the token on disk before the refresh: the file is read
        // again under its lock, so the old refresh token is never sent.
        let directory = Directory::new();
        let app = signed_in(&directory, &endpoint, "FAKE_REFUSED", -chrono::Duration::minutes(1));
        let account = app.pool.all().pop().unwrap();
        crate::accounts::set_file_field(
            &directory.0.join("account.json"),
            "refresh_token",
            Some(json!("FAKE_ON_DISK")),
        )
        .unwrap();
        ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.unwrap();
        assert_eq!(endpoint.calls(), 2, "only the token on disk");
        let Credential::OAuth(current) = account.cred.read().clone() else { unreachable!() };
        assert_eq!((current.access_token.as_str(), current.refresh_token.as_str()), ("FAKE_RENEWED", "FAKE_NEXT"));
        assert!(account.state.lock().refresh_hold.is_none());
        assert!(!account.held_out());
        let saved: Value = serde_json::from_slice(&std::fs::read(directory.0.join("account.json")).unwrap()).unwrap();
        assert_eq!(saved["refresh_token"], "FAKE_NEXT");
    }

    /// Writes what another process's refresh leaves in an xAI credential file.
    fn rotate_on_disk(directory: &Directory, endpoint: &TokenEndpoint, access: &str, refresh: &str) {
        std::fs::write(
            directory.0.join("account.json"),
            json!({"type":"xai", "access_token":access, "refresh_token":refresh,
                "expired": (Utc::now() + chrono::Duration::hours(1)).to_rfc3339(), "token_endpoint":endpoint.url})
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn the_credential_lock_is_exclusive_private_and_never_waits_past_its_bound() {
        let directory = Directory::new();
        let path = directory.0.join("account.json");
        let lock_path = credential_lock_path(&path);
        assert_eq!(lock_path, directory.0.join("account.json.lock"));
        // A lock file left behind, not held, with looser permissions: taken at once, made private.
        std::fs::write(&lock_path, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let started = std::time::Instant::now();
        let first = lock_credential_file_blocking(&path, Duration::ZERO).unwrap().expect("a stale lock file is free");
        assert!(started.elapsed() < Duration::from_secs(1));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // A second holder (another open, as another process has) waits, then gives up.
        let started = std::time::Instant::now();
        assert!(lock_credential_file_blocking(&path, Duration::from_millis(80)).unwrap().is_none());
        assert!(started.elapsed() >= Duration::from_millis(80));
        assert!(started.elapsed() < Duration::from_secs(2), "bounded");
        // Released by the first holder while the second waits: the second gets it.
        let waiter = std::thread::spawn({
            let path = path.clone();
            move || lock_credential_file_blocking(&path, Duration::from_secs(10)).unwrap().is_some()
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished(), "no overlap while the first holds it");
        drop(first);
        assert!(waiter.join().unwrap());
        // The lock file is not a credential: the account scan skips it.
        std::fs::write(&path, json!({"type":"codex","access_token":"FAKE_ACCESS"}).to_string()).unwrap();
        let cfg = Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() };
        let app = App::new(cfg, directory.0.join("config.yaml"));
        assert_eq!(app.pool.all().len(), 1);
        assert!(lock_path.exists());
    }

    #[tokio::test]
    async fn waiting_for_the_credential_lock_does_not_block_the_runtime() {
        let directory = Directory::new();
        let path = directory.0.join("account.json");
        let held = lock_credential_file_blocking(&path, Duration::ZERO).unwrap().unwrap();
        let waiting = tokio::spawn({
            let path = path.clone();
            async move { lock_credential_file(&path, Duration::from_secs(10)).await.is_ok_and(|lock| lock.is_some()) }
        });
        // The runtime still runs other work while the lock is awaited.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        drop(held);
        assert!(tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap());
        // A lock another process keeps past the wait is busy: given up, and the caller
        // told so, rather than waited on forever or skipped.
        let _held = lock_credential_file_blocking(&path, Duration::ZERO).unwrap().unwrap();
        assert!(lock_credential_file(&path, Duration::from_millis(50)).await.is_err());
        // A file system that can't lock at all is no contention: the caller goes on without.
        let unlockable = directory.0.join("missing").join("account.json");
        assert!(matches!(lock_credential_file(&unlockable, Duration::ZERO).await, Ok(None)));
    }

    #[tokio::test]
    async fn a_token_another_process_refreshed_under_the_lock_is_used_without_asking_again() {
        let endpoint = TokenEndpoint::new(vec![(
            "FAKE_OLD",
            200,
            json!({"access_token":"FAKE_OURS", "refresh_token":"FAKE_OURS_NEXT", "expires_in":3600}),
        )])
        .await;
        let directory = Directory::new();
        let app = signed_in(&directory, &endpoint, "FAKE_OLD", -chrono::Duration::minutes(1));
        let account = app.pool.all().pop().unwrap();
        // Another process (a CLI, a second Fusebox) is refreshing the same file.
        let path = directory.0.join("account.json");
        let other = lock_credential_file_blocking(&path, Duration::ZERO).unwrap().unwrap();
        let refresh = tokio::spawn({
            let (app, account) = (app.clone(), account.clone());
            async move { ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!refresh.is_finished(), "the refresh waits for the other process");
        assert_eq!(endpoint.calls(), 0);
        rotate_on_disk(&directory, &endpoint, "FAKE_THEIRS", "FAKE_THEIRS_NEXT");
        drop(other);
        tokio::time::timeout(Duration::from_secs(5), refresh).await.unwrap().unwrap().unwrap();
        assert_eq!(endpoint.calls(), 0, "the rotated refresh token was never sent again");
        let Credential::OAuth(current) = account.cred.read().clone() else { unreachable!() };
        assert_eq!(
            (current.access_token.as_str(), current.refresh_token.as_str()),
            ("FAKE_THEIRS", "FAKE_THEIRS_NEXT")
        );
        assert!(account.pending_oauth_save.lock().is_none());
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["refresh_token"], "FAKE_THEIRS_NEXT");

        // A fresh access token on disk under the same refresh token is used as well.
        let directory = Directory::new();
        let app = signed_in(&directory, &endpoint, "FAKE_OLD", -chrono::Duration::minutes(1));
        let account = app.pool.all().pop().unwrap();
        rotate_on_disk(&directory, &endpoint, "FAKE_THEIRS", "FAKE_OLD");
        ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.unwrap();
        assert_eq!(endpoint.calls(), 0);
        let Credential::OAuth(current) = account.cred.read().clone() else { unreachable!() };
        assert_eq!(current.access_token, "FAKE_THEIRS");

        // Nothing newer on disk: the refresh asks the endpoint once and saves under the lock.
        let directory = Directory::new();
        let app = signed_in(&directory, &endpoint, "FAKE_OLD", -chrono::Duration::minutes(1));
        let account = app.pool.all().pop().unwrap();
        ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.unwrap();
        assert_eq!(endpoint.calls(), 1);
        let saved: Value = serde_json::from_slice(&std::fs::read(directory.0.join("account.json")).unwrap()).unwrap();
        assert_eq!(saved["refresh_token"], "FAKE_OURS_NEXT");
        // The lock is free again once the refresh is done.
        assert!(lock_credential_file_blocking(&directory.0.join("account.json"), Duration::ZERO).unwrap().is_some());
    }

    /// A lock another process keeps past the wait may be held by a refresh about to spend
    /// the same refresh token: the refresh fails closed and sends nothing. A token that still
    /// serves keeps serving through it, unless the refresh was forced by a refusal.
    #[tokio::test]
    async fn a_credential_lock_that_stays_busy_fails_the_refresh_without_sending_the_token() {
        let endpoint = TokenEndpoint::new(vec![(
            "FAKE_OLD",
            200,
            json!({"access_token":"FAKE_OURS", "refresh_token":"FAKE_OURS_NEXT", "expires_in":3600}),
        )])
        .await;
        for (left, force, serves) in [
            (-chrono::Duration::minutes(1), false, false),
            (chrono::Duration::minutes(2), false, true),
            (chrono::Duration::minutes(2), true, false),
        ] {
            let directory = Directory::new();
            let app = signed_in(&directory, &endpoint, "FAKE_OLD", left);
            *app.credential_lock_test_wait.lock() = Some(Duration::from_millis(100));
            let account = app.pool.all().pop().unwrap();
            let _other = lock_credential_file_blocking(&directory.0.join("account.json"), Duration::ZERO)
                .unwrap()
                .expect("the other process holds the lock");
            let result = ensure_fresh(&app, &account, chrono::Duration::minutes(5), force).await;
            match result {
                Ok(()) => assert!(serves, "left {left}, force {force}: a busy lock must fail closed"),
                Err(error) => {
                    assert!(!serves, "left {left}: the current token still serves: {error:#}");
                    assert!(lock_busy(&error), "{error:#}");
                }
            }
            assert_eq!(endpoint.calls(), 0, "left {left}, force {force}: the refresh token was never sent");
            let Credential::OAuth(current) = account.cred.read().clone() else { unreachable!() };
            assert_eq!(current.refresh_token, "FAKE_OLD");
            assert!(account.state.lock().refresh_hold.is_none(), "a busy lock is no refusal");
        }
    }

    /// A writer that doesn't take the lock can still rotate the token during the request:
    /// the refusal of the old one then looks at the file once more, as before.
    #[tokio::test]
    async fn a_rotation_during_the_request_is_still_adopted_after_the_refusal() {
        let directory = Directory::new();
        let path = directory.0.join("account.json");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let router = axum::Router::new().route(
            "/token",
            axum::routing::post({
                let (calls, path, url) = (calls.clone(), path.clone(), url.clone());
                move |form: String| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let (path, url) = (path.clone(), url.clone());
                    async move {
                        if form.contains("refresh_token=FAKE_REFUSED") {
                            std::fs::write(
                                &path,
                                json!({"type":"xai", "access_token":"FAKE_ACCESS", "refresh_token":"FAKE_ON_DISK",
                                    "expired": (Utc::now() - chrono::Duration::minutes(1)).to_rfc3339(),
                                    "token_endpoint":url})
                                .to_string(),
                            )
                            .unwrap();
                            return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error":"invalid_grant"})));
                        }
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(
                                json!({"access_token":"FAKE_RENEWED", "refresh_token":"FAKE_NEXT", "expires_in":3600}),
                            ),
                        )
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        std::fs::write(
            &path,
            json!({"type":"xai", "access_token":"FAKE_ACCESS", "refresh_token":"FAKE_REFUSED",
                "expired": (Utc::now() - chrono::Duration::minutes(1)).to_rfc3339(), "token_endpoint":url})
            .to_string(),
        )
        .unwrap();
        let cfg =
            Config { auth_dir: directory.0.to_string_lossy().into(), proxy_url: "direct".into(), ..Default::default() };
        let app = App::new(cfg, directory.0.join("config.yaml"));
        let account = app.pool.all().pop().unwrap();
        ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2, "the refused token, then the one on disk");
        let Credential::OAuth(current) = account.cred.read().clone() else { unreachable!() };
        assert_eq!(current.refresh_token, "FAKE_NEXT");
        assert!(account.state.lock().refresh_hold.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn only_final_answers_hold_and_invalid_client_backs_off() {
        let endpoint = TokenEndpoint::new(vec![
            ("FAKE_UNAVAILABLE", 503, json!({"error":"temporarily_unavailable"})),
            ("FAKE_CLIENT", 401, json!({"error":"invalid_client"})),
            ("FAKE_BARE", 401, json!({})),
        ])
        .await;
        for (refresh, calls_after_two) in [("FAKE_UNAVAILABLE", 2), ("FAKE_BARE", 2), ("FAKE_CLIENT", 1)] {
            let directory = Directory::new();
            let start = endpoint.calls();
            let app = signed_in(&directory, &endpoint, refresh, -chrono::Duration::minutes(1));
            let account = app.pool.all().pop().unwrap();
            for _ in 0..2 {
                assert!(ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.is_err());
            }
            assert_eq!(endpoint.calls() - start, calls_after_two, "{refresh}");
            let st = account.state.lock();
            assert!(st.refresh_hold.is_none(), "{refresh}: not final");
            assert_eq!(st.refresh_backoff.is_some(), refresh == "FAKE_CLIENT", "{refresh}");
        }
        let failure = |status: u16, classification| OAuthResponseFailure {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            classification,
        };
        for code in [
            "invalid_grant",
            "refresh_token_expired",
            "refresh_token_reused",
            "refresh_token_invalidated",
            "token_revoked",
        ] {
            for provider in [Provider::Claude, Provider::Codex, Provider::Antigravity, Provider::Kimi, Provider::Xai] {
                assert!(final_refresh_answer(provider, &failure(400, Some(code))), "{provider:?} {code}");
            }
            // A JWT mint (clock skew) and a self-minted key are never held.
            for provider in [Provider::Vertex, Provider::Meta] {
                assert!(!final_refresh_answer(provider, &failure(400, Some(code))), "{provider:?} {code}");
            }
        }
        assert!(final_refresh_answer(Provider::Codex, &failure(401, None)), "a bare 401 from OpenAI");
        assert!(!final_refresh_answer(Provider::Claude, &failure(401, None)));
        assert!(!final_refresh_answer(Provider::Codex, &failure(401, Some("invalid_client"))));
        assert!(!final_refresh_answer(Provider::Codex, &failure(503, None)));
        assert!(!final_refresh_answer(Provider::Codex, &failure(400, Some("invalid_request"))));
    }

    #[tokio::test]
    async fn a_refresh_that_works_ends_a_passing_refresh_error() {
        let fresh = json!({"access_token":"FAKE_RENEWED", "refresh_token":"FAKE_NEXT", "expires_in":3600});
        let endpoint = TokenEndpoint::new(vec![
            ("FAKE_UNAVAILABLE", 503, json!({"error":"temporarily_unavailable"})),
            ("FAKE_WORKS", 200, fresh),
            ("FAKE_NEXT", 200, json!({"access_token":"FAKE_LATER", "refresh_token":"FAKE_LAST", "expires_in":3600})),
        ])
        .await;
        let directory = Directory::new();
        let app = signed_in(&directory, &endpoint, "FAKE_UNAVAILABLE", -chrono::Duration::minutes(1));
        let account = app.pool.all().pop().unwrap();
        assert!(ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.is_err());
        let error = account.state.lock().last_error(Utc::now()).map(String::from);
        assert_eq!(
            error.as_deref(),
            Some("refresh failed: OAuth endpoint returned HTTP 503 (temporarily_unavailable)")
        );
        // The endpoint answers again (here: for another refresh token of the same account).
        if let Credential::OAuth(o) = &mut *account.cred.write() {
            o.refresh_token = "FAKE_WORKS".into();
        }
        crate::accounts::set_file_field(&directory.0.join("account.json"), "refresh_token", Some(json!("FAKE_WORKS")))
            .unwrap();
        ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await.unwrap();
        assert_eq!(account.state.lock().last_error(Utc::now()), None);
        // Other errors are not the refresh's to clear.
        account.state.lock().set_error("500: upstream exploded");
        ensure_fresh(&app, &account, chrono::Duration::hours(2), false).await.unwrap();
        assert_eq!(account.state.lock().last_error(Utc::now()), Some("500: upstream exploded"));
    }

    #[tokio::test]
    async fn a_missing_refresh_token_is_reported_once() {
        let directory = Directory::new();
        std::fs::write(
            directory.0.join("account.json"),
            json!({"type":"codex", "access_token":"FAKE_ACCESS", "expired":"2000-01-01T00:00:00Z"}).to_string(),
        )
        .unwrap();
        let cfg = Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() };
        let app = App::new(cfg, directory.0.join("config.yaml"));
        let account = app.pool.all().pop().unwrap();
        assert!(ensure_fresh(&app, &account, chrono::Duration::minutes(10), false).await.is_err());
        let first = account.state.lock().last_error_id(Utc::now()).map(String::from);
        assert!(first.is_some());
        for _ in 0..3 {
            assert!(ensure_fresh(&app, &account, chrono::Duration::minutes(10), false).await.is_err());
        }
        assert_eq!(account.state.lock().last_error_id(Utc::now()).map(String::from), first);
    }

    #[test]
    fn oauth_classifications_are_allowlisted_and_transport_urls_are_discarded() {
        assert_eq!(
            error_classification(&json!({"error":"invalid_grant", "error_description":"FAKE_SECRET_MARKER"})),
            Some("invalid_grant")
        );
        assert_eq!(
            error_classification(&json!({"error":{"code":"access_denied", "message":"FAKE_SECRET_MARKER"}})),
            Some("access_denied")
        );
        assert_eq!(error_classification(&json!({"error":"token_revoked"})), Some("token_revoked"));
        assert_eq!(error_classification(&json!({"error":{"code":"token_revoked"}})), Some("token_revoked"));
        for value in [
            json!({"error":"FAKE_SECRET_MARKER"}),
            json!({"error":"invalid_grant\nFAKE_SECRET_MARKER"}),
            json!({"error":"x".repeat(10000)}),
        ] {
            assert_eq!(error_classification(&value), None);
        }
        let error = reqwest::Client::new().get("http://[FAKE_SECRET_MARKER").build().unwrap_err();
        let error = transport_error(error);
        assert!(!format!("{error:#}").contains("FAKE_SECRET_MARKER"));
        assert!(!format!("{error:?}").contains("FAKE_SECRET_MARKER"));
    }

    #[test]
    fn custom_refresh_failures_strip_context_but_preserve_safe_status_and_classification() {
        let unsafe_error = anyhow!("Meta provider response: FAKE_SECRET_MARKER").context("FAKE_CONTEXT_MARKER");
        let sanitized = sanitize_custom_error(unsafe_error);
        assert_eq!(sanitized.to_string(), "OAuth operation failed");
        let safe = anyhow::Error::new(OAuthResponseFailure {
            status: reqwest::StatusCode::BAD_REQUEST,
            classification: Some("invalid_grant"),
        })
        .context("FAKE_SECRET_MARKER");
        let sanitized = sanitize_custom_error(safe);
        assert_eq!(sanitized.to_string(), "OAuth endpoint returned HTTP 400 (invalid_grant)");
        assert!(!format!("{sanitized:#}").contains("FAKE_SECRET_MARKER"));
        assert_eq!(sanitized.chain().count(), 1);
    }

    #[tokio::test]
    async fn rotated_credentials_survive_failed_save_reload_and_retry_without_refresh() {
        let directory = Directory::new();
        let path = directory.0.join("account.json");
        std::fs::write(
            &path,
            json!({
                "type":"codex", "access_token":"old-access", "refresh_token":"old-refresh",
                "expired": (Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "custom_field":"keep-me", "id_token":"old-id"
            })
            .to_string(),
        )
        .unwrap();
        let mut cfg = Config {
            auth_dir: directory.0.to_string_lossy().into(),
            proxy_url: "http://127.0.0.1:1".into(),
            ..Default::default()
        };
        let app = App::new(cfg.clone(), directory.0.join("config.yaml"));
        let original = app.pool.all().pop().unwrap();
        let Credential::OAuth(old) = original.cred.read().clone() else { panic!("OAuth account") };
        // Deterministic save failure, even when tests run as root.
        let obstacle = path.with_extension("json.tmp");
        std::fs::create_dir(&obstacle).unwrap();
        publish_refreshed(
            &original,
            OAuth { access_token: "new-access".into(), refresh_token: "new-refresh".into(), ..old },
            vec![("id_token", json!("new-id"))],
        );
        assert!(original.pending_oauth_save.lock().is_some());
        // Provider setup can update metadata while a rotated token still needs
        // saving; neither update may discard the other's pending fields.
        let Credential::OAuth(mut updated) = original.cred.read().clone() else { panic!("OAuth account") };
        updated.project_id = Some("discovered-project".into());
        publish_refreshed(&original, updated, vec![]);
        app.pool.reload(&cfg);
        assert!(Arc::ptr_eq(&original, &app.pool.all()[0]));
        // A metadata change replaces the Account allocation, but must preserve
        // both rotated credentials and the lock shared with in-flight work.
        cfg.oauth_excluded_models.insert("codex".into(), vec!["unused-model".into()]);
        app.pool.reload(&cfg);
        let reloaded = app.pool.all().pop().unwrap();
        assert!(!Arc::ptr_eq(&original, &reloaded));
        assert!(Arc::ptr_eq(&original.cred, &reloaded.cred));
        assert!(Arc::ptr_eq(&original.refresh_lock, &reloaded.refresh_lock));
        let Credential::OAuth(current) = reloaded.cred.read().clone() else { panic!("OAuth account") };
        assert_eq!(current.refresh_token, "new-refresh");
        std::fs::remove_dir(&obstacle).unwrap();
        // Retry the save as the periodic refresher does after a disk failure.
        retry_pending_save(&reloaded, true);
        // The access token remains fresh: this only retries persistence. A
        // refresh attempt would contact a real provider and fail this test.
        ensure_fresh(&app, &reloaded, chrono::Duration::minutes(5), false).await.unwrap();
        assert!(reloaded.pending_oauth_save.lock().is_none());
        let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved["access_token"], "new-access");
        assert_eq!(saved["refresh_token"], "new-refresh");
        assert_eq!(saved["id_token"], "new-id");
        assert_eq!(saved["project_id"], "discovered-project");
        assert_eq!(saved["custom_field"], "keep-me");
    }

    #[tokio::test]
    async fn reload_during_refresh_preserves_the_shared_token_and_refresh_lock() {
        let directory = Directory::new();
        let path = directory.0.join("account.json");
        std::fs::write(&path, r#"{"type":"codex","access_token":"disk-old"}"#).unwrap();
        let mut cfg = Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() };
        let app = App::new(cfg.clone(), directory.0.join("config.yaml"));
        let original = app.pool.all().pop().unwrap();
        let guard = original.refresh_lock.lock().await;
        *original.cred.write() = Credential::OAuth(OAuth { access_token: "memory-new".into(), ..Default::default() });
        cfg.oauth_excluded_models.insert("codex".into(), vec!["unused-model".into()]);
        app.pool.reload(&cfg);
        let reloaded = app.pool.all().pop().unwrap();
        assert!(reloaded.refresh_lock.try_lock().is_err());
        assert!(Arc::ptr_eq(&original.state, &reloaded.state));
        let Credential::OAuth(current) = reloaded.cred.read().clone() else { panic!("OAuth account") };
        assert_eq!(current.access_token, "memory-new");
        drop(guard);
        assert!(reloaded.refresh_lock.try_lock().is_ok());
        let epoch = reloaded.state.lock().identity_epoch;
        let Credential::OAuth(mut changed) = original.cred.read().clone() else { unreachable!() };
        changed.account_id = Some("newly-discovered-workspace".into());
        publish_refreshed(&original, changed, vec![]);
        assert_eq!(reloaded.state.lock().identity_epoch, epoch + 1);
        assert_eq!(reloaded.state.lock().credential_identity, reloaded.cred.read().identity(Provider::Codex));
    }

    #[tokio::test]
    async fn account_replacement_wins_over_inflight_refresh_and_pending_save() {
        for provider in ["claude", "codex"] {
            for pending_save in [false, true] {
                let directory = Directory::new();
                let path = directory.0.join("account.json");
                let initial = json!({"type":provider,"account_id":"workspace-A","access_token":"FAKE_A","claude_device_ids":["a".repeat(64)]});
                std::fs::write(&path, initial.to_string()).unwrap();
                let cfg = Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() };
                let app = App::new(cfg, directory.0.join("config.yaml"));
                let original = app.pool.all().pop().unwrap();
                let Credential::OAuth(mut rotated) = original.cred.read().clone() else { unreachable!() };
                rotated.access_token = "FAKE_ROTATED_A".into();
                let obstacle = path.with_extension("json.tmp");
                if pending_save {
                    std::fs::create_dir(&obstacle).unwrap();
                    assert!(publish_refreshed(&original, rotated.clone(), vec![]));
                    assert!(original.pending_oauth_save.lock().is_some());
                    std::fs::remove_dir(&obstacle).unwrap();
                }
                let guard = original.refresh_lock.lock().await;
                std::fs::write(&path, json!({"type":provider,"account_id":"workspace-B","access_token":"FAKE_B","claude_device_ids":["a".repeat(64)]}).to_string()).unwrap();
                app.reload_accounts();
                let replacement = app.pool.all().pop().unwrap();
                assert!(!Arc::ptr_eq(&original, &replacement));
                assert_ne!(original.device_id, replacement.device_id);
                assert!(replacement.refresh_lock.try_lock().is_ok());
                assert!(!publish_refreshed(&original, rotated, vec![]));
                retry_pending_save(&original, true);
                let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                assert_eq!(saved["account_id"], "workspace-B");
                assert_eq!(saved["access_token"], "FAKE_B");
                drop(guard);
                assert!(ensure_fresh(&app, &original, chrono::Duration::minutes(5), false).await.is_err());
                assert!(Arc::ptr_eq(&replacement, &app.pool.all()[0]));
            }
        }
    }

    #[tokio::test]
    async fn replacement_before_watcher_discards_refresh_publication_or_pending_retry() {
        for pending_save in [false, true] {
            let directory = Directory::new();
            let path = directory.0.join("account.json");
            std::fs::write(
                &path,
                json!({"type":"codex","account_id":"workspace-A","access_token":"FAKE_A"}).to_string(),
            )
            .unwrap();
            let cfg = Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() };
            let app = App::new(cfg, directory.0.join("config.yaml"));
            let original = app.pool.all().pop().unwrap();
            let Credential::OAuth(mut rotated) = original.cred.read().clone() else { unreachable!() };
            rotated.access_token = "FAKE_ROTATED_A".into();
            let obstacle = path.with_extension("json.tmp");
            if pending_save {
                std::fs::create_dir(&obstacle).unwrap();
                assert!(publish_refreshed(&original, rotated.clone(), vec![]));
                std::fs::remove_dir(&obstacle).unwrap();
            }
            std::fs::write(
                &path,
                json!({"type":"codex","account_id":"workspace-B","access_token":"FAKE_B"}).to_string(),
            )
            .unwrap();
            if pending_save {
                retry_pending_save(&original, true);
            } else {
                assert!(!publish_refreshed(&original, rotated, vec![]));
            }
            assert!(original.pending_oauth_save.lock().is_none());
            assert!(ensure_fresh(&app, &original, chrono::Duration::minutes(5), false).await.is_err());
            let replacement = app.pool.all().pop().unwrap();
            assert!(!Arc::ptr_eq(&original, &replacement));
            let Credential::OAuth(current) = replacement.cred.read().clone() else { unreachable!() };
            assert_eq!(current.account_id.as_deref(), Some("workspace-B"));
            let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved["access_token"], "FAKE_B");
        }
    }

    #[tokio::test]
    async fn cancelling_the_request_does_not_discard_a_provider_token_rotation() {
        let directory = Directory::new();
        let accepted = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let router = axum::Router::new().route("/token", axum::routing::post({
            let accepted = accepted.clone();
            let release = release.clone();
            move || {
                let (accepted, release) = (accepted.clone(), release.clone());
                async move {
                    accepted.notify_one();
                    release.notified().await;
                    axum::Json(json!({"access_token":"rotated-access","refresh_token":"rotated-refresh","expires_in":3600}))
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let path = directory.0.join("account.json");
        std::fs::write(
            &path,
            json!({
                "type":"xai", "access_token":"old-access", "refresh_token":"old-refresh",
                "expired": (Utc::now() - chrono::Duration::minutes(1)).to_rfc3339(), "token_endpoint":endpoint,
            })
            .to_string(),
        )
        .unwrap();
        let cfg =
            Config { auth_dir: directory.0.to_string_lossy().into(), proxy_url: "direct".into(), ..Default::default() };
        let app = App::new(cfg, directory.0.join("config.yaml"));
        let account = app.pool.all().pop().unwrap();
        let request = tokio::spawn({
            let (app, account) = (app.clone(), account.clone());
            async move { ensure_fresh(&app, &account, chrono::Duration::minutes(5), false).await }
        });
        tokio::time::timeout(Duration::from_secs(2), accepted.notified()).await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        let mut shutdown = tokio::spawn({
            let refresh_tasks = app.refresh_tasks.clone();
            async move { refresh_tasks.shutdown().await }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !app.refresh_tasks.inner.lifecycle.lock().closing {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(app.refresh_tasks.register().is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut shutdown).await.is_err(),
            "shutdown must wait for the accepted token rotation"
        );
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), shutdown).await.unwrap().unwrap();
        let Credential::OAuth(current) = account.cred.read().clone() else { panic!("OAuth account") };
        assert_eq!(current.refresh_token, "rotated-refresh");
        let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved["access_token"], "rotated-access");
        assert_eq!(saved["refresh_token"], "rotated-refresh");
        let error = ensure_fresh(&app, &account, chrono::Duration::minutes(5), true).await.unwrap_err();
        assert!(error.to_string().contains("shutting down"));
        server.abort();
    }

    #[tokio::test]
    async fn shutdown_waits_for_every_registered_refresh_and_is_idempotent() {
        let tasks = RefreshTasks::default();
        let first = tasks.register().unwrap();
        let last = tasks.register().unwrap();
        let mut shutdown = tokio::spawn({
            let tasks = tasks.clone();
            async move { tasks.shutdown().await }
        });
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut shutdown).await.is_err());
        assert!(tasks.register().is_err());
        drop(first);
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut shutdown).await.is_err());
        drop(last);
        tokio::time::timeout(Duration::from_secs(1), shutdown).await.unwrap().unwrap();
        tasks.shutdown().await;
        assert!(tasks.register().is_err());
    }

    #[test]
    fn claude_profiles_name_their_plan() {
        let profile = |org: Value, account: Value| json!({ "organization": org, "account": account });
        let max =
            |tier: &str| profile(json!({ "organization_type": "claude_max", "rate_limit_tier": tier }), json!({}));
        assert_eq!(claude_plan(&max("default_claude_max_20x")).as_deref(), Some("max_20x"));
        assert_eq!(claude_plan(&max("default_claude_max_5x")).as_deref(), Some("max_5x"));
        assert_eq!(claude_plan(&max("default_claude_ai")).as_deref(), Some("max"), "a tier without a multiple");
        assert_eq!(claude_plan(&max("")).as_deref(), Some("max"));
        let pro = profile(json!({ "organization_type": "claude_pro", "rate_limit_tier": null }), json!({}));
        assert_eq!(claude_plan(&pro).as_deref(), Some("pro"));
        let team = profile(json!({ "organization_type": "claude_team", "seat_tier": "premium" }), json!({}));
        assert_eq!(claude_plan(&team).as_deref(), Some("team"));
        let odd = profile(json!({ "organization_type": "Claude Enterprise" }), json!({}));
        assert_eq!(claude_plan(&odd).as_deref(), Some("claude_enterprise"), "only plain names lose the prefix");
        // Older profiles only flag the account.
        let flagged = profile(json!({}), json!({ "has_claude_max": true, "has_claude_pro": false }));
        assert_eq!(claude_plan(&flagged).as_deref(), Some("max"));
        let flagged = profile(json!(null), json!({ "has_claude_max": false, "has_claude_pro": true }));
        assert_eq!(claude_plan(&flagged).as_deref(), Some("pro"));
        assert_eq!(claude_plan(&profile(json!({}), json!({ "has_claude_max": false }))), None);
        assert_eq!(claude_plan(&json!({})), None);
        // Production on 2026-10-31: Max 20x renamed Ultra, its tier unchanged.
        let ultra = profile(
            json!({ "organization_type": "claude_max", "rate_limit_tier": "default_claude_max_20x",
                "plan_display_name": "Ultra", "plan_display_label": "Ultra plan" }),
            json!({ "has_claude_max": true }),
        );
        assert_eq!(claude_plan(&ultra).as_deref(), Some("max_20x"), "the identifier stays");
        assert_eq!(claude_plan_name(&ultra).as_deref(), Some("Ultra"));
        assert_eq!(claude_plan_name(&max("default_claude_max_5x")), None, "older profiles have no name");
        for odd in [json!(""), json!("  "), json!(5), json!("a\nb"), json!("x".repeat(41))] {
            assert_eq!(claude_plan_name(&profile(json!({ "plan_display_name": odd }), json!({}))), None);
        }
    }

    #[test]
    fn a_meta_tier_name_saved_at_sign_in_shows_until_meta_reports_another_tier() {
        let directory = Directory::new();
        let path = directory.0.join("meta-a.json");
        // Production's file on 2026-11-04: the sign-in mint's name, no tier id yet.
        std::fs::write(
            &path,
            json!({"type":"meta","auth_kind":"oauth","api_key":"k","base_url":"https://api.meta.ai/v1",
                "dca_token":"test-only","email":"a@example.test","subs_tier_name":"Muse Code Max Usage"})
            .to_string(),
        )
        .unwrap();
        let app = App::new(
            Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() },
            directory.0.join("config.yaml"),
        );
        let account = app.pool.all()[0].clone();
        assert_eq!(account.provider, Provider::Meta);
        let shown = |account: &Account| account.snapshot()["quota"]["plan_name"].as_str().map(String::from);
        let disk = || serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap();
        let credential = |account: &Account| match account.cred.read().clone() {
            Credential::OAuth(o) => o,
            Credential::ApiKey { .. } => unreachable!(),
        };
        // A mint as poll_meta sees it: publish what changed, then read its quota.
        let mint = |account: &Arc<Account>, minted: Value| {
            let old = credential(account);
            let fields = meta_tier_fields(&old, &minted);
            let wrote = !fields.is_empty();
            if wrote {
                assert!(publish_refreshed(account, meta_oauth(&old, &minted), fields));
            }
            crate::quota::usage(&mut account.state.lock(), Provider::Meta, &minted);
            wrote
        };
        assert_eq!(shown(&account).as_deref(), Some("Max Usage"), "Meta's product prefix is dropped");

        // Later mints name no tier: the saved name stays and is tied to the mint's id, once.
        let unnamed =
            json!({"api_key":"k","is_subs_active":false,"subs_tier_id":"28367280949604159","subs_tier_name":null});
        assert!(mint(&account, unnamed.clone()));
        assert_eq!(
            (disk()["subs_tier_name"].as_str(), disk()["subs_tier_id"].as_str()),
            (Some("Muse Code Max Usage"), Some("28367280949604159"))
        );
        assert!(!mint(&account, unnamed), "an unchanged tier does not rewrite the file");
        assert_eq!(shown(&account).as_deref(), Some("Max Usage"));
        crate::quota::observe_meta_frame(
            &account,
            &json!({"type":"response.subscription_usage",
            "subscription":{"tier":"28367280949604159","weekly":{"used_percent":1,"resets_at":4102444800i64}}}),
        );
        assert_eq!(shown(&account).as_deref(), Some("Max Usage"));

        // A frame from another tier hides the name instead of showing the old plan.
        crate::quota::observe_meta_frame(
            &account,
            &json!({"type":"response.subscription_usage",
            "subscription":{"tier":"tier-9","weekly":{"used_percent":1,"resets_at":4102444800i64}}}),
        );
        assert_eq!(shown(&account), None);
        assert!(
            !mint(&account, json!({"api_key":"k","subs_tier_id":"tier-9","subs_tier_name":null})),
            "a nameless mint never moves a saved id"
        );
        assert_eq!(shown(&account), None);

        // A mint that names the new tier saves both, and the name shows again.
        assert!(mint(
            &account,
            json!({"api_key":"k","subs_tier_id":"tier-9","subs_tier_name":"Muse Code Power Usage"})
        ));
        assert_eq!(
            (disk()["subs_tier_name"].as_str(), disk()["subs_tier_id"].as_str()),
            (Some("Muse Code Power Usage"), Some("tier-9"))
        );
        assert_eq!(shown(&account).as_deref(), Some("Power Usage"));
        assert_eq!(disk()["api_key"], "k", "the key is kept");

        // A named mint without an id clears the saved id: nothing left to compare.
        assert!(mint(&account, json!({"api_key":"k","subs_tier_name":"High Usage"})));
        assert!(disk()["subs_tier_id"].is_null());
        crate::quota::observe_meta_frame(
            &account,
            &json!({"type":"response.subscription_usage",
            "subscription":{"tier":"tier-1"}}),
        );
        assert_eq!(shown(&account).as_deref(), Some("High Usage"), "a name without the prefix is kept whole");

        // Restarting reads the saved name from the file.
        app.reload_accounts();
        assert_eq!(shown(&app.pool.all()[0]).as_deref(), Some("High Usage"));
    }

    #[test]
    fn meta_tier_fields_write_only_what_a_mint_changes() {
        let saved = |name: Option<&str>, id: Option<&str>| {
            let mut o = OAuth::default();
            if let Some(n) = name {
                o.raw.insert("subs_tier_name".into(), n.into());
            }
            if let Some(i) = id {
                o.raw.insert("subs_tier_id".into(), i.into());
            }
            o
        };
        let named = json!({"subs_tier_id":"t1","subs_tier_name":"Muse Code Max Usage"});
        // Sign-in: nothing saved yet.
        assert_eq!(
            meta_tier_fields(&OAuth::default(), &named),
            vec![("subs_tier_name", json!("Muse Code Max Usage")), ("subs_tier_id", json!("t1"))]
        );
        assert!(meta_tier_fields(&saved(Some("Muse Code Max Usage"), Some("t1")), &named).is_empty());
        // No name saved and none minted: an id alone is not worth keeping.
        assert!(meta_tier_fields(&OAuth::default(), &json!({"subs_tier_id":"t1","subs_tier_name":null})).is_empty());
        // Blank names count as none.
        assert!(
            meta_tier_fields(&saved(Some("Max"), Some("t1")), &json!({"subs_tier_id":"t2","subs_tier_name":"  "}))
                .is_empty()
        );
    }

    #[tokio::test]
    async fn stale_401_does_not_rotate_or_hold_out_a_newer_token() {
        let dir = std::env::temp_dir().join(format!("fusebox-stale-401-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("codex-a.json");
        let fresh_exp = (Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "type": "codex",
                "email": "a@example.com",
                "access_token": "tok-new",
                "refresh_token": "ref-new",
                "expired": fresh_exp,
            }))
            .unwrap(),
        )
        .unwrap();
        let cfg = Config { auth_dir: dir.display().to_string(), ..Default::default() };
        let app = App::new(cfg, dir.join("config.yaml"));
        let acct = app.pool.all().into_iter().next().unwrap();

        // A delayed 401 for the old token returns Ok without calling any token endpoint.
        ensure_fresh_for_token(&app, &acct, chrono::Duration::minutes(5), true, Some("tok-old"))
            .await
            .expect("stale 401 should see newer token and skip rotation");
        assert!(acct.access_token_rotated(Some("tok-old")));
        assert!(!acct.access_token_rotated(Some("tok-new")));

        // Even if a refresh hold exists for the current refresh token, a stale 401 for the old
        // access token must not mark the newer access token refused.
        let o = match &*acct.cred.read() {
            Credential::OAuth(o) => o.clone(),
            _ => unreachable!(),
        };
        acct.state.lock().refresh_hold = Some(crate::accounts::RefreshHold::new(
            &o.refresh_token,
            "OAuth endpoint returned HTTP 400 (invalid_grant)".into(),
        ));
        assert!(!acct.refuse_access_for(Some("tok-old")));
        assert!(!acct.held_out(), "stale 401 must not hold out newer token");
        assert!(acct.refuse_access_for(Some("tok-new")));
        assert!(acct.held_out(), "matching 401 holds out the account");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn claude_account_on_hold_classifies_holds_immediately_persists_and_redacts_uri() {
        // 1. Classification allowlist and exact matching.
        assert_eq!(
            error_classification(&json!({"error":"invalid_grant","error_description":"account_on_hold"})),
            Some("account_on_hold")
        );
        assert_eq!(
            error_classification(&json!({"error":"invalid_grant","error_description":" ACCOUNT_ON_HOLD "})),
            Some("account_on_hold")
        );
        assert_eq!(
            error_classification(&json!({
                "error": "invalid_grant",
                "error_uri": "https://claude.ai/restricted?ref=SECRET_REF_TOKEN"
            })),
            Some("account_on_hold")
        );
        assert_eq!(
            error_classification(&json!({
                "error": "invalid_grant",
                "error_uri": "https://claude.ai:443/restricted/appeal?ref=abc"
            })),
            Some("account_on_hold")
        );
        // Must not match loose descriptions, non-invalid_grant errors, or forged/non-HTTPS URIs.
        for plain_grant in [
            json!({"error":"invalid_grant","error_description":"account_on_hold extra"}),
            json!({"error":"invalid_grant","error_uri":"http://claude.ai/restricted"}),
            json!({"error":"invalid_grant","error_uri":"https://evil.claude.ai/restricted"}),
            json!({"error":"invalid_grant","error_uri":"https://claude.ai.evil.com/restricted"}),
            json!({"error":"invalid_grant","error_uri":"https://claude.ai:8443/restricted"}),
            json!({"error":"invalid_grant","error_uri":"https://user:pass@claude.ai/restricted"}),
            json!({"error":"invalid_grant","error_uri":"https://claude.ai/restricted-other"}),
            json!({"error":"invalid_grant","error_uri":"https://claude.ai/login"}),
        ] {
            assert_eq!(error_classification(&plain_grant), Some("invalid_grant"), "{plain_grant}");
        }
        assert_eq!(
            error_classification(&json!({"error":"invalid_request","error_description":"account_on_hold"})),
            Some("invalid_request")
        );

        // 2. Live Claude refresh returning 400 invalid_grant + account_on_hold holds out immediately
        //    even while the access token still has time remaining, never leaks error_uri, and persists across restart.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_url = format!("http://{}/v1/oauth/token", listener.local_addr().unwrap());
        let router = axum::Router::new().route(
            "/v1/oauth/token",
            axum::routing::post({
                let calls = calls.clone();
                move |_body: String| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    async move {
                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(json!({
                                "error": "invalid_grant",
                                "error_description": "account_on_hold",
                                "error_uri": "https://claude.ai/restricted?ref=SECRET_REF_999"
                            })),
                        )
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let directory = Directory::new();
        let cred_path = directory.0.join("claude-held.json");
        let write_cred = |refresh: &str| {
            std::fs::write(
                &cred_path,
                json!({
                    "type": "claude",
                    "email": "held@example.com",
                    "access_token": "FAKE_CLAUDE_ACCESS",
                    "refresh_token": refresh,
                    "expired": (Utc::now() + chrono::Duration::minutes(3)).to_rfc3339(),
                    "token_endpoint": token_url,
                })
                .to_string(),
            )
            .unwrap();
        };
        write_cred("FAKE_CLAUDE_REFRESH_1");
        let cfg =
            Config { auth_dir: directory.0.to_string_lossy().into(), proxy_url: "direct".into(), ..Default::default() };
        let app = App::new(cfg.clone(), directory.0.join("config.yaml"));
        let acct = app.pool.all().pop().unwrap();

        // Proactive refresh within 5-minute margin (access token still has 3 min left) must immediately hold out.
        let err = ensure_fresh(&app, &acct, chrono::Duration::minutes(5), false).await.unwrap_err();
        assert!(err.to_string().contains("account_on_hold"), "{err:#}");
        assert!(!err.to_string().contains("sign in again"), "{err:#}");
        assert!(!err.to_string().contains("SECRET_REF_999"), "{err:#}");
        assert!(!err.to_string().contains("restricted"), "{err:#}");
        assert!(acct.held_out(), "account_on_hold must immediately take Claude out of rotation");
        assert!(matches!(app.pool.pick("claude-opus-5-5", &[], &cfg, None, None, &Default::default()), Pick::None));

        let last_err = acct.state.lock().last_error(Utc::now()).unwrap().to_string();
        assert!(last_err.contains("account_on_hold"), "{last_err}");
        assert!(!last_err.contains("SECRET_REF_999") && !last_err.contains("restricted"), "{last_err}");
        assert!(!crate::push::signin_error(&last_err), "must not mislabel as expired sign-in: {last_err}");
        assert!(refresh_failure(&last_err), "must clear on fresh sign-in: {last_err}");

        // Repeated ensure_fresh (including smaller-margin callers when 8 minutes remain on
        // the access token, e.g. background 10m refresh followed by 5m window_starter/quota)
        // must still fail immediately without hitting the token endpoint again.
        if let Credential::OAuth(o) = &mut *acct.cred.write() {
            o.expires_at = Some(Utc::now() + chrono::Duration::minutes(8));
        }
        acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);
        assert!(
            ensure_fresh(&app, &acct, chrono::Duration::minutes(5), false).await.is_err(),
            "smaller-margin ensure_fresh must not bypass active account_on_hold when 8m remain"
        );
        assert!(ensure_ready(&app, &acct).await.is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);

        // Cooldowns state round-trip keeps the account immediately held out across restarts.
        let saved = app.pool.cooldowns();
        let app2 = App::new(cfg.clone(), directory.0.join("config.yaml"));
        app2.pool.restore_cooldowns(&saved);
        let acct2 = app2.pool.all().pop().unwrap();
        assert!(acct2.held_out(), "persisted account_on_hold must stay held out after restart");
        let restored_err = acct2.state.lock().last_error(Utc::now()).unwrap().to_string();
        assert!(restored_err.contains("account_on_hold") && !crate::push::signin_error(&restored_err));

        // A new refresh token lifts the hold cleanly on restart/reload.
        write_cred("FAKE_CLAUDE_REFRESH_2");
        let app3 = App::new(cfg, directory.0.join("config.yaml"));
        app3.pool.restore_cooldowns(&saved);
        let acct3 = app3.pool.all().pop().unwrap();
        assert!(!acct3.held_out(), "a new refresh token must lift the persisted hold");

        // Non-Claude providers do not create a Claude `account_on_hold` immediate hold.
        let xai_dir = Directory::new();
        let xai_ep = TokenEndpoint::new(vec![(
            "FAKE_XAI_HOLD",
            400,
            json!({"error":"invalid_grant","error_description":"account_on_hold"}),
        )])
        .await;
        let xai_app = signed_in(&xai_dir, &xai_ep, "FAKE_XAI_HOLD", chrono::Duration::minutes(3));
        let xai_acct = xai_app.pool.all().pop().unwrap();
        ensure_fresh(&xai_app, &xai_acct, chrono::Duration::minutes(5), false).await.unwrap();
        assert!(!xai_acct.held_out(), "non-Claude still serves until access token expires");
        assert!(!xai_acct.state.lock().refresh_hold.as_ref().unwrap().account_on_hold);

        server.abort();
    }
}
