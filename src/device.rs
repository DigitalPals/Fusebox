//! OAuth device-code sign-in (RFC 8628) for Kimi, xAI (Grok) and Meta (Muse), and
//! OpenAI's own device-code sign-in for Codex: show a code, the user approves it in a
//! browser, we poll for the token.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use chrono::Utc;
use serde_json::{Value, json};

use crate::accounts::{OAuth, Provider};
use crate::oauth::{file_safe, jwt_claims};
use crate::state::App;

pub mod kimi {
    pub const CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
    pub const DOMAIN_COM: &str = "kimi.com";
    pub const DOMAIN_AI: &str = "kimi.ai";
    pub const DEVICE_URL: &str = "https://auth.kimi.com/api/oauth/device_authorization";
    pub const TOKEN_URL: &str = "https://auth.kimi.com/api/oauth/token";
    pub const API_BASE: &str = "https://api.kimi.com/coding";
    pub const AI_DEVICE_URL: &str = "https://auth.kimi.ai/api/oauth/device_authorization";
    pub const AI_TOKEN_URL: &str = "https://auth.kimi.ai/api/oauth/token";
    pub const AI_API_BASE: &str = "https://api.kimi.ai/coding";

    /// Strictly validates a user-supplied Kimi domain (`kimi.com` or `kimi.ai`).
    pub fn validate_domain(raw: &str) -> Option<&'static str> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "kimi.com" => Some(DOMAIN_COM),
            "kimi.ai" => Some(DOMAIN_AI),
            _ => None,
        }
    }

    /// Resolves the Kimi domain from saved OAuth credential metadata (`domain`, `type`, or
    /// `base_url`), defaulting to `kimi.com`.
    pub fn domain_of(o: &crate::accounts::OAuth) -> &'static str {
        if let Some(d) = o.field("domain").and_then(validate_domain) {
            return d;
        }
        if o.field("type").is_some_and(|t| t.eq_ignore_ascii_case("kimi-ai")) {
            return DOMAIN_AI;
        }
        if o.base_url
            .as_deref()
            .and_then(|u| url::Url::parse(u).ok())
            .is_some_and(|u| u.host_str().is_some_and(|host| host == DOMAIN_AI || host.ends_with(".kimi.ai")))
        {
            return DOMAIN_AI;
        }
        DOMAIN_COM
    }

    pub fn device_url(domain: &str) -> &'static str {
        if domain.eq_ignore_ascii_case(DOMAIN_AI) { AI_DEVICE_URL } else { DEVICE_URL }
    }

    pub fn token_url(domain: &str) -> &'static str {
        if domain.eq_ignore_ascii_case(DOMAIN_AI) { AI_TOKEN_URL } else { TOKEN_URL }
    }

    pub fn api_base(domain: &str) -> &'static str {
        if domain.eq_ignore_ascii_case(DOMAIN_AI) { AI_API_BASE } else { API_BASE }
    }
}

pub mod xai {
    pub const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
    pub const DISCOVERY: &str = "https://auth.x.ai/.well-known/openid-configuration";
    pub const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
    pub const API_BASE: &str = "https://api.x.ai/v1";
    /// Grok Build subscriptions are served by the CLI chat proxy.
    pub const CLI_BASE: &str = "https://cli-chat-proxy.grok.com/v1";
    pub const CLIENT_VERSION: &str = "1.0.70";
}

pub mod meta {
    pub const CLIENT_ID: &str = "1031625952748946";
    pub const DEVICE_URL: &str = "https://auth.meta.com/oidc/device/authorization/";
    pub const TOKEN_URL: &str = "https://auth.meta.com/oidc/device/token/";
    pub const MINT_URL: &str = "https://api.meta.ai/muse-code/key";
    pub const API_BASE: &str = "https://api.meta.ai/v1";
    pub const AUTH_UA: &str = "muse-code/1.0.2";
    /// Muse Code 1.4.14 for macOS arm64; the build hash is the commit compiled into that release.
    pub const API_UA: &str =
        "muse-build/1.4.14 (interactive; macos-aarch64; build dec7d7497fecdad135ec5835a8161dbc92e55b58)";
}

/// OpenAI's device-code sign-in for Codex (`codex login --device-auth`). It is not RFC
/// 8628: the poll answers 403/404 until the code is approved, then hands out an
/// authorization code and its PKCE verifier, traded at the usual token endpoint.
pub mod codex_device {
    pub const USER_CODE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
    pub const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
    pub const VERIFICATION_URL: &str = "https://auth.openai.com/codex/device";
    /// The redirect URI the authorization code was issued for.
    pub const REDIRECT: &str = "https://auth.openai.com/deviceauth/callback";
    /// Polls no faster than this, whatever the server suggests.
    pub const MIN_INTERVAL_SECS: u64 = 5;
    /// How long a code may wait for approval.
    pub const TIMEOUT_SECS: u64 = 15 * 60;
}

const GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

#[derive(Clone, Debug)]
pub struct Device {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
    pub expires_in: u64,
    pub token_endpoint: String,
    /// Kimi binds tokens to a device id sent in headers.
    pub device_id: String,
    /// Kimi regional domain (`kimi.com` or `kimi.ai`), empty for other providers.
    pub domain: String,
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| "localhost".into())
}

fn device_model() -> String {
    let os = match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        other => other,
    };
    format!("{os} {}", std::env::consts::ARCH)
}

/// Headers Kimi's auth and API servers expect from a Kimi Code client.
pub fn kimi_headers(device_id: &str) -> Vec<(String, String)> {
    vec![
        ("X-Msh-Platform".into(), "CLIProxyAPI".into()),
        ("X-Msh-Version".into(), env!("CARGO_PKG_VERSION").into()),
        ("X-Msh-Device-Name".into(), hostname()),
        ("X-Msh-Device-Model".into(), device_model()),
        ("X-Msh-Device-Id".into(), device_id.into()),
    ]
}

async fn xai_endpoints(http: &reqwest::Client) -> Result<(String, String)> {
    let v: Value = http.get(xai::DISCOVERY).header("accept", "application/json").send().await?.json().await?;
    let ok = |k: &str| -> Result<String> {
        let u = v[k].as_str().ok_or_else(|| anyhow!("xAI discovery has no {k}"))?;
        let host = url::Url::parse(u).ok().and_then(|p| p.host_str().map(String::from)).unwrap_or_default();
        if !u.starts_with("https://") || !(host == "x.ai" || host.ends_with(".x.ai")) {
            bail!("unexpected xAI endpoint {u}");
        }
        Ok(u.to_string())
    };
    Ok((ok("device_authorization_endpoint")?, ok("token_endpoint")?))
}

pub async fn xai_token_endpoint(http: &reqwest::Client) -> Result<String> {
    Ok(xai_endpoints(http).await?.1)
}

pub async fn start(app: &App, provider: Provider) -> Result<Device> {
    start_with_domain(app, provider, None).await
}

pub async fn start_kimi(app: &App, domain: &str) -> Result<Device> {
    let valid = kimi::validate_domain(domain)
        .ok_or_else(|| anyhow!("invalid Kimi domain `{domain}` (expected kimi.com or kimi.ai)"))?;
    start_with_domain(app, Provider::Kimi, Some(valid)).await
}

async fn start_with_domain(app: &App, provider: Provider, kimi_domain: Option<&str>) -> Result<Device> {
    let http = app.http.control(None);
    let device_id = uuid::Uuid::new_v4().to_string();
    let domain = match provider {
        Provider::Kimi => {
            let raw = kimi_domain.unwrap_or(kimi::DOMAIN_COM);
            kimi::validate_domain(raw)
                .ok_or_else(|| anyhow!("invalid Kimi domain `{raw}` (expected kimi.com or kimi.ai)"))?
                .to_string()
        }
        _ => String::new(),
    };
    type Headers = Vec<(String, String)>;
    let (url, token_endpoint, form, headers): (String, String, Vec<(&str, &str)>, Headers) = match provider {
        Provider::Kimi => (
            kimi::device_url(&domain).into(),
            kimi::token_url(&domain).into(),
            vec![("client_id", kimi::CLIENT_ID)],
            kimi_headers(&device_id),
        ),
        Provider::Xai => {
            let (device, token) = xai_endpoints(&http).await?;
            (device, token, vec![("client_id", xai::CLIENT_ID), ("scope", xai::SCOPE)], vec![])
        }
        Provider::Meta => (
            meta::DEVICE_URL.into(),
            meta::TOKEN_URL.into(),
            vec![("client_id", meta::CLIENT_ID)],
            vec![("user-agent".into(), meta::AUTH_UA.into())],
        ),
        other => bail!("{} does not use device sign-in", other.as_str()),
    };
    let mut rb = http.post(&url).header("accept", "application/json").form(&form);
    for (k, v) in headers {
        rb = rb.header(k, v);
    }
    let v = crate::oauth::read_json(rb.send().await.map_err(crate::oauth::transport_error)?).await?;
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    let verification =
        Some(s("verification_uri_complete")).filter(|u| !u.is_empty()).unwrap_or_else(|| s("verification_uri"));
    if s("device_code").is_empty() || s("user_code").is_empty() || verification.is_empty() {
        bail!("device authorization response is missing fields");
    }
    Ok(Device {
        device_code: s("device_code"),
        user_code: s("user_code"),
        verification_uri: verification,
        interval: v["interval"].as_u64().unwrap_or(5).max(1),
        expires_in: v["expires_in"].as_u64().unwrap_or(900),
        token_endpoint,
        device_id,
        domain,
    })
}

/// One finished sign-in, ready to be written to the auth dir.
pub struct Signed {
    pub oauth: OAuth,
    pub file: String,
    pub extra: Vec<(&'static str, Value)>,
}

/// Polls until the user approves (or the code expires).
pub async fn wait(app: &App, provider: Provider, d: &Device) -> Result<Signed> {
    let http = app.http.control(None);
    let deadline = std::time::Instant::now() + Duration::from_secs(d.expires_in.min(1800));
    let mut interval = d.interval;
    loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if std::time::Instant::now() > deadline {
            bail!("the code expired before it was approved");
        }
        let client_id = match provider {
            Provider::Kimi => kimi::CLIENT_ID,
            Provider::Xai => xai::CLIENT_ID,
            _ => meta::CLIENT_ID,
        };
        let mut rb = http.post(&d.token_endpoint).header("accept", "application/json").form(&[
            ("grant_type", GRANT),
            ("device_code", d.device_code.as_str()),
            ("client_id", client_id),
        ]);
        match provider {
            Provider::Kimi => {
                for (k, v) in kimi_headers(&d.device_id) {
                    rb = rb.header(k, v);
                }
            }
            Provider::Meta => rb = rb.header("user-agent", meta::AUTH_UA),
            _ => {}
        }
        let resp = match rb.send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("device token poll failed: {}", crate::oauth::transport_error(e));
                continue;
            }
        };
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or_default();
        match v["error"].as_str() {
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                interval += 5;
                continue;
            }
            Some("access_denied") => bail!("the sign-in was denied"),
            Some("expired_token") => bail!("the code expired before it was approved"),
            Some(_) => {
                bail!("device sign-in failed ({})", crate::oauth::error_classification(&v).unwrap_or("oauth_error"))
            }
            None => {}
        }
        if !status.is_success() {
            bail!("device token endpoint returned HTTP {}", status.as_u16());
        }
        let Some(access) = v["access_token"].as_str().filter(|t| !t.is_empty()) else { continue };
        return finish(app, provider, d, access, &v).await;
    }
}

async fn finish(app: &App, provider: Provider, d: &Device, access: &str, v: &Value) -> Result<Signed> {
    let expires_at = v["expires_in"].as_f64().map(|s| Utc::now() + chrono::Duration::seconds(s as i64));
    let refresh = v["refresh_token"].as_str().unwrap_or_default().to_string();
    let mut o = OAuth { access_token: access.into(), refresh_token: refresh, expires_at, ..Default::default() };
    let mut extra: Vec<(&'static str, Value)> = vec![("auth_kind", "oauth".into())];
    let file = match provider {
        Provider::Kimi => {
            let domain = kimi::validate_domain(&d.domain).unwrap_or(kimi::DOMAIN_COM);
            o.base_url = Some(kimi::api_base(domain).into());
            extra.push(("device_id", d.device_id.clone().into()));
            extra.push(("domain", domain.into()));
            if domain == kimi::DOMAIN_AI {
                format!("kimi-ai-{}.json", Utc::now().timestamp_millis())
            } else {
                format!("kimi-{}.json", Utc::now().timestamp_millis())
            }
        }
        Provider::Xai => {
            let id_token = v["id_token"].as_str().unwrap_or_default();
            let claims = jwt_claims(id_token);
            o.email = claims["email"].as_str().map(String::from);
            let sub = claims["sub"].as_str().unwrap_or_default().to_string();
            extra.push(("id_token", id_token.into()));
            extra.push(("token_endpoint", d.token_endpoint.clone().into()));
            extra.push(("sub", sub.clone().into()));
            let who = o.email.clone().unwrap_or(sub);
            format!("xai-{}.json", file_safe(if who.is_empty() { "account" } else { &who }))
        }
        _ => {
            let minted = meta_mint(&app.http.control(None), access).await?;
            o.access_token = minted["api_key"].as_str().unwrap_or_default().to_string();
            o.base_url = minted["base_url"].as_str().filter(|s| !s.is_empty()).map(String::from);
            o.email = minted["user_email"].as_str().filter(|s| !s.is_empty()).map(String::from);
            // The minted key has no fixed expiry; the device token does.
            o.expires_at = None;
            extra.push(("dca_token", access.into()));
            if let Some(t) = expires_at {
                extra.push(("dca_expired", t.to_rfc3339().into()));
            }
            if let Some(s) = minted["user_full_name"].as_str() {
                extra.push(("name", s.into()));
            }
            extra.extend(crate::oauth::meta_tier_fields(&OAuth::default(), &minted));
            format!("meta-{}.json", file_safe(o.email.as_deref().unwrap_or("account")))
        }
    };
    Ok(Signed { oauth: o, file, extra })
}

/// Trades Meta's device token for an API key.
pub async fn meta_mint(http: &reqwest::Client, dca_token: &str) -> Result<Value> {
    let resp = http
        .post(meta::MINT_URL)
        .bearer_auth(dca_token)
        .header("user-agent", meta::AUTH_UA)
        .header("accept", "application/json")
        .json(&json!({ "dca_token": dca_token }))
        .send()
        .await
        .map_err(crate::oauth::transport_error)?;
    let v = crate::oauth::read_json(resp).await?;
    if v["api_key"].as_str().is_none_or(str::is_empty) {
        bail!("mint response has no api_key");
    }
    Ok(v)
}

/// A Codex device sign-in waiting for approval.
#[derive(Clone, Debug)]
pub struct CodexDevice {
    pub device_auth_id: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: Duration,
}

/// Where a Codex device sign-in talks to: OpenAI, or a test's mock.
#[derive(Clone, Copy)]
struct CodexEndpoints<'a> {
    user_code: &'a str,
    poll: &'a str,
    token: &'a str,
}

const CODEX_ENDPOINTS: CodexEndpoints<'static> = CodexEndpoints {
    user_code: codex_device::USER_CODE_URL,
    poll: codex_device::TOKEN_URL,
    token: crate::oauth::codex::TOKEN_URL,
};

/// Asks OpenAI for a user code to show.
pub async fn codex_start(app: &App) -> Result<CodexDevice> {
    codex_request_user_code(&app.http.control(None), CODEX_ENDPOINTS.user_code).await
}

/// Polls until the code is approved, then trades it for tokens.
pub async fn codex_wait(app: &App, d: &CodexDevice) -> Result<Signed> {
    let deadline = std::time::Instant::now() + Duration::from_secs(codex_device::TIMEOUT_SECS);
    codex_complete(&app.http.control(None), CODEX_ENDPOINTS, d, deadline).await
}

/// The poll interval the server asked for (a number or a numeric string), never under
/// five seconds nor over a minute.
fn codex_interval(v: &Value) -> Duration {
    let secs = v
        .as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        .unwrap_or(codex_device::MIN_INTERVAL_SECS);
    Duration::from_secs(secs.clamp(codex_device::MIN_INTERVAL_SECS, 60))
}

fn text_field(v: &Value, key: &str) -> Option<String> {
    v[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

async fn codex_request_user_code(http: &reqwest::Client, url: &str) -> Result<CodexDevice> {
    let resp = http
        .post(url)
        .header("accept", "application/json")
        .json(&json!({ "client_id": crate::oauth::codex::CLIENT_ID }))
        .send()
        .await
        .map_err(crate::oauth::transport_error)?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        bail!("Codex device sign-in is not available (HTTP 404)");
    }
    let v = crate::oauth::read_json(resp).await?;
    let user_code = text_field(&v, "user_code").or_else(|| text_field(&v, "usercode"));
    let (Some(device_auth_id), Some(user_code)) = (text_field(&v, "device_auth_id"), user_code) else {
        bail!("Codex device sign-in response is missing fields");
    };
    Ok(CodexDevice {
        device_auth_id,
        user_code,
        verification_uri: codex_device::VERIFICATION_URL.into(),
        interval: codex_interval(&v["interval"]),
    })
}

/// Polls the device token endpoint every `d.interval` until the code is approved and
/// returns the authorization code and its PKCE verifier. 403 and 404 mean not yet; a
/// 429 slows the polling down. Other answers end the sign-in with their status and
/// OAuth error code only, never the response body.
async fn codex_poll(
    http: &reqwest::Client,
    url: &str,
    d: &CodexDevice,
    deadline: std::time::Instant,
) -> Result<(String, String)> {
    let mut interval = d.interval;
    loop {
        tokio::time::sleep(interval).await;
        if std::time::Instant::now() > deadline {
            bail!("the code expired before it was approved");
        }
        let body = json!({ "device_auth_id": d.device_auth_id, "user_code": d.user_code });
        let resp = match http.post(url).header("accept", "application/json").json(&body).send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("Codex device token poll failed: {}", crate::oauth::transport_error(e));
                continue;
            }
        };
        match resp.status() {
            reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::NOT_FOUND => continue,
            reqwest::StatusCode::TOO_MANY_REQUESTS => {
                interval = (interval + Duration::from_secs(5)).min(Duration::from_secs(60));
                continue;
            }
            _ => {}
        }
        let v = crate::oauth::read_json(resp).await?;
        match (text_field(&v, "authorization_code"), text_field(&v, "code_verifier")) {
            (Some(code), Some(verifier)) => return Ok((code, verifier)),
            _ => bail!("Codex device sign-in response is missing fields"),
        }
    }
}

async fn codex_complete(
    http: &reqwest::Client,
    endpoints: CodexEndpoints<'_>,
    d: &CodexDevice,
    deadline: std::time::Instant,
) -> Result<Signed> {
    let (code, verifier) = codex_poll(http, endpoints.poll, d, deadline).await?;
    let (oauth, file, extra) =
        crate::oauth::codex_exchange(http, endpoints.token, &code, codex_device::REDIRECT, &verifier).await?;
    if oauth.access_token.is_empty() {
        bail!("the token response has no access token");
    }
    Ok(Signed { oauth, file, extra })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    fn id_token() -> String {
        let claims = json!({
            "email": "device@example.test",
            "https://api.openai.com/auth": {"chatgpt_account_id": "workspace-1", "chatgpt_plan_type": "pro"},
        });
        format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    /// A mock of OpenAI's three endpoints. The poll answers 403, then 404, then approves.
    struct Mock {
        base: String,
        polls: Arc<AtomicUsize>,
        exchanged: Arc<parking_lot::Mutex<Vec<String>>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Mock {
        async fn new(poll_answers: Vec<(u16, Value)>) -> Self {
            let polls = Arc::new(AtomicUsize::new(0));
            let exchanged = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let router = axum::Router::new()
                .route(
                    "/usercode",
                    axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                        assert_eq!(body["client_id"], crate::oauth::codex::CLIENT_ID);
                        axum::Json(json!({"device_auth_id":"dev-1", "usercode":"ABCD-1234", "interval":"7"}))
                    }),
                )
                .route(
                    "/poll",
                    axum::routing::post({
                        let polls = polls.clone();
                        move |axum::Json(body): axum::Json<Value>| {
                            let n = polls.fetch_add(1, Ordering::SeqCst);
                            let (status, answer) = poll_answers[n.min(poll_answers.len() - 1)].clone();
                            async move {
                                assert_eq!(body, json!({"device_auth_id":"dev-1", "user_code":"ABCD-1234"}));
                                (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(answer))
                            }
                        }
                    }),
                )
                .route(
                    "/token",
                    axum::routing::post({
                        let exchanged = exchanged.clone();
                        move |form: String| {
                            exchanged.lock().push(form);
                            async move {
                                axum::Json(json!({
                                    "access_token":"FAKE_DEVICE_ACCESS", "refresh_token":"FAKE_DEVICE_REFRESH",
                                    "id_token": id_token(), "expires_in": 3600,
                                }))
                            }
                        }
                    }),
                );
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Self { base, polls, exchanged, server }
        }

        fn url(&self, path: &str) -> String {
            format!("{}/{path}", self.base)
        }
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn http() -> reqwest::Client {
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap()
    }

    #[test]
    fn codex_poll_interval_is_never_under_five_seconds() {
        assert_eq!(codex_interval(&json!(7)), Duration::from_secs(7));
        assert_eq!(codex_interval(&json!(" 9 ")), Duration::from_secs(9));
        assert_eq!(codex_interval(&json!(1)), Duration::from_secs(5));
        assert_eq!(codex_interval(&json!(0)), Duration::from_secs(5));
        assert_eq!(codex_interval(&json!("soon")), Duration::from_secs(5));
        assert_eq!(codex_interval(&Value::Null), Duration::from_secs(5));
        assert_eq!(codex_interval(&json!(3600)), Duration::from_secs(60));
    }

    #[tokio::test]
    async fn codex_device_sign_in_waits_for_approval_then_trades_the_code() {
        let approved = json!({"authorization_code":"FAKE_AUTH_CODE", "code_verifier":"FAKE_VERIFIER",
            "code_challenge":"FAKE_CHALLENGE"});
        let mock = Mock::new(vec![(403, json!({})), (404, json!({})), (200, approved)]).await;
        let http = http();
        let mut d = codex_request_user_code(&http, &mock.url("usercode")).await.unwrap();
        assert_eq!(d.user_code, "ABCD-1234", "the older `usercode` spelling is read too");
        assert_eq!(d.device_auth_id, "dev-1");
        assert_eq!(d.verification_uri, "https://auth.openai.com/codex/device");
        assert_eq!(d.interval, Duration::from_secs(7));
        d.interval = Duration::from_millis(5);
        let endpoints = CodexEndpoints { user_code: "", poll: &mock.url("poll"), token: &mock.url("token") };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let signed = codex_complete(&http, endpoints, &d, deadline).await.unwrap();
        assert_eq!(mock.polls.load(Ordering::SeqCst), 3, "403 and 404 are both still pending");
        let forms = mock.exchanged.lock().clone();
        assert_eq!(forms.len(), 1);
        let form: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(forms[0].as_bytes()).into_owned().collect();
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "FAKE_AUTH_CODE");
        assert_eq!(form["code_verifier"], "FAKE_VERIFIER");
        assert_eq!(form["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann");
        assert_eq!(form["redirect_uri"], "https://auth.openai.com/deviceauth/callback");
        // The same file as a browser sign-in.
        assert_eq!(signed.file, "codex-device@example.test-pro.json");
        assert_eq!(signed.oauth.access_token, "FAKE_DEVICE_ACCESS");
        assert_eq!(signed.oauth.refresh_token, "FAKE_DEVICE_REFRESH");
        assert_eq!(signed.oauth.email.as_deref(), Some("device@example.test"));
        assert_eq!(signed.oauth.account_id.as_deref(), Some("workspace-1"));
        assert!(signed.oauth.expires_at.is_some());
        let extra: std::collections::HashMap<_, _> = signed.extra.into_iter().collect();
        assert_eq!(extra["plan_type"], "pro");
        assert_eq!(extra["id_token"], id_token());
    }

    #[tokio::test]
    async fn codex_device_failures_carry_no_response_body() {
        let refused = json!({"error":"access_denied", "error_description":"FAKE_SECRET_MARKER"});
        let mock = Mock::new(vec![(400, refused)]).await;
        let http = http();
        let d = CodexDevice {
            device_auth_id: "dev-1".into(),
            user_code: "ABCD-1234".into(),
            verification_uri: codex_device::VERIFICATION_URL.into(),
            interval: Duration::from_millis(5),
        };
        let endpoints = CodexEndpoints { user_code: "", poll: &mock.url("poll"), token: &mock.url("token") };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let error = codex_complete(&http, endpoints, &d, deadline).await.err().unwrap();
        let text = format!("{error:#}");
        assert!(text.contains("HTTP 400") && text.contains("access_denied"), "{text}");
        assert!(!text.contains("FAKE_SECRET_MARKER") && !text.contains("127.0.0.1"), "{text}");
        assert!(mock.exchanged.lock().is_empty());

        // An approval that never comes ends at the deadline.
        let pending = Mock::new(vec![(403, json!({}))]).await;
        let endpoints = CodexEndpoints { user_code: "", poll: &pending.url("poll"), token: &pending.url("token") };
        let deadline = std::time::Instant::now() + Duration::from_millis(60);
        let error = codex_complete(&http, endpoints, &d, deadline).await.err().unwrap();
        assert!(error.to_string().contains("expired"), "{error:#}");
        assert!(pending.exchanged.lock().is_empty());

        // A missing endpoint says so without its body or address.
        let error = codex_request_user_code(&http, &pending.url("missing")).await.err().unwrap();
        let text = format!("{error:#}");
        assert!(text.contains("HTTP 404") && !text.contains("127.0.0.1"), "{text}");
    }

    #[test]
    fn kimi_domains_validate_strictly_and_keep_msh_platform_header() {
        assert_eq!(kimi::validate_domain("kimi.com"), Some("kimi.com"));
        assert_eq!(kimi::validate_domain(" KIMI.AI "), Some("kimi.ai"));
        for bad in ["", "evil.com", "https://kimi.ai", "kimi.ai.evil.com", "moonshot.cn"] {
            assert_eq!(kimi::validate_domain(bad), None, "{bad}");
        }
        assert_eq!(kimi::device_url("kimi.com"), "https://auth.kimi.com/api/oauth/device_authorization");
        assert_eq!(kimi::device_url("kimi.ai"), "https://auth.kimi.ai/api/oauth/device_authorization");
        assert_eq!(kimi::token_url("kimi.com"), "https://auth.kimi.com/api/oauth/token");
        assert_eq!(kimi::token_url("kimi.ai"), "https://auth.kimi.ai/api/oauth/token");
        assert_eq!(kimi::api_base("kimi.com"), "https://api.kimi.com/coding");
        assert_eq!(kimi::api_base("kimi.ai"), "https://api.kimi.ai/coding");

        let mut ai_oauth = OAuth::default();
        ai_oauth.raw.insert("domain".into(), "kimi.ai".into());
        assert_eq!(kimi::domain_of(&ai_oauth), "kimi.ai");
        assert_eq!(kimi::token_url(kimi::domain_of(&ai_oauth)), "https://auth.kimi.ai/api/oauth/token");

        let mut com_oauth = OAuth::default();
        com_oauth.raw.insert("domain".into(), "kimi.com".into());
        assert_eq!(kimi::domain_of(&com_oauth), "kimi.com");
        assert_eq!(kimi::token_url(kimi::domain_of(&com_oauth)), "https://auth.kimi.com/api/oauth/token");

        let mut legacy_ai = OAuth::default();
        legacy_ai.raw.insert("type".into(), "kimi-ai".into());
        assert_eq!(kimi::domain_of(&legacy_ai), "kimi.ai");

        for url in ["https://kimi.ai", "https://API.KIMI.AI:443/coding"] {
            assert_eq!(kimi::domain_of(&OAuth { base_url: Some(url.into()), ..Default::default() }), "kimi.ai");
        }
        for url in ["https://kimi.ai.evil.com", "https://notkimi.ai", "https://kimi.ai@evil.com/kimi.ai", "kimi.ai"] {
            assert_eq!(kimi::domain_of(&OAuth { base_url: Some(url.into()), ..Default::default() }), "kimi.com");
        }
        let hdrs = kimi_headers("dev-1");
        assert!(hdrs.iter().any(|(k, v)| k == "X-Msh-Platform" && v == "CLIProxyAPI"));
    }
}
