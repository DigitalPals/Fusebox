//! Sign in with ChatGPT (SIWC): a second OpenAI grant kept inside a Codex credential
//! file, as CLIProxyAPI keeps it. The file's nested `siwc` object holds the grant and its
//! top-level `use_siwc` switches it on. With it on, requests from anything other than a
//! native Codex client go to OpenAI's public Responses API (`api.openai.com/v1`) with the
//! nested grant; Codex clients keep the outer ChatGPT sign-in on the Codex backend.
//!
//! The two grants are renewed apart from each other: a refused SIWC token never takes a
//! Codex client's requests down, and the outer sign-in's troubles don't mark SIWC failed.
//! When SIWC is on but its grant is missing, unusable or refused, the account can't serve
//! a non-Codex request; that request moves to another account or gets a clear error. It
//! is never sent with the outer token.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use axum::http::HeaderMap;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use crate::accounts::{Account, Credential, OAuth, Provider};
use crate::config::Config;
use crate::state::App;

/// The client id a first authorization asks for; OpenAI answers with one issued for it.
pub const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
pub const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
pub const RESOURCE: &str = "https://api.openai.com/v1";
/// The callback the Codex sign-in already listens on (`127.0.0.1:1455`).
pub const REDIRECT: &str = "http://127.0.0.1:1455/auth/callback";
/// The scope that lets the grant call the Responses API on the ChatGPT subscription.
pub const DIRECT_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// Where requests on the grant go, unless the account names its own base URL.
pub const API_BASE: &str = "https://api.openai.com/v1";
pub const DEFAULT_IDENTIFIER: &str = "Fusebox";
/// CLIProxyAPI's margin between `expires_at` and the `expired` it writes.
const EXPIRY_MARGIN_SECONDS: i64 = 180;
/// How long a non-Codex caller stays off an account whose grant OpenAI refused (403).
const REFUSED_PAUSE_MINUTES: i64 = 10;

/// The credential-file fields this module owns.
const SIWC_FIELD: &str = "siwc";
const USE_FIELD: &str = "use_siwc";

/// A grant's renewal starts this long before its access token expires.
pub fn refresh_lead() -> chrono::Duration {
    chrono::Duration::minutes(5)
}

/// How the main pipeline routes a request on SIWC (see [`crate::upstream::Target`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Route {
    /// A model suffix already set the effort, so a `configuration_update` item's effort
    /// must not replace it.
    pub keep_effort: bool,
}

/// The grant as the credential file's `siwc` object holds it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Token {
    pub access_token: String,
    pub refresh_token: String,
    pub client_id: String,
    pub device_id: Option<String>,
    /// When the access token really expires: `expires_at`, else the JWT's `exp`, else the
    /// earlier, margin-deducted `expired`.
    pub expires_at: Option<DateTime<Utc>>,
    /// OpenAI's lower bound for renewing it.
    pub earliest_refresh_at: Option<DateTime<Utc>>,
    pub scope: Option<String>,
}

impl Token {
    pub fn parse(value: &Value) -> Option<Self> {
        let map = value.as_object()?;
        let text =
            |key: &str| map.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let access_token = text("access_token").or_else(|| text("access")).unwrap_or_default();
        let jwt_exp =
            || crate::oauth::jwt_claims(&access_token)["exp"].as_i64().and_then(|exp| DateTime::from_timestamp(exp, 0));
        let expires_at = map
            .get("expires_at")
            .or_else(|| map.get("expiresAt"))
            .and_then(crate::accounts::parse_time)
            .or_else(jwt_exp)
            .or_else(|| map.get("expired").and_then(crate::accounts::parse_time));
        Some(Self {
            refresh_token: text("refresh_token").unwrap_or_default(),
            client_id: text("client_id").unwrap_or_default(),
            device_id: text("device_id"),
            expires_at,
            earliest_refresh_at: map.get("earliest_refresh_at").and_then(crate::accounts::parse_time),
            scope: text("scope"),
            access_token,
        })
    }

    /// The access token can serve now: present and not expired.
    pub fn serves(&self, now: DateTime<Utc>) -> bool {
        !self.access_token.is_empty() && self.expires_at.is_none_or(|t| t > now)
    }

    /// It can be renewed: a refresh token and the client id OpenAI issued for it.
    pub fn renewable(&self) -> bool {
        !self.refresh_token.is_empty() && !self.client_id.is_empty()
    }
}

/// A grant refresh token the token endpoint refused for good. Only digests are kept.
#[derive(Debug, Clone)]
pub struct Hold {
    refresh: [u8; 32],
    pub reason: String,
}

impl Hold {
    fn applies(&self, token: &Token) -> bool {
        self.refresh == crate::accounts::token_digest(&token.refresh_token)
    }
}

/// The account a renewal, a bind or a pending save started on: its credential identity and
/// that identity's epoch. A reload may meanwhile give the same file (and the same
/// [`Account`]) to another sign-in; a grant meant for the first is then written nowhere,
/// neither in memory nor on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    identity: String,
    epoch: u64,
}

impl Origin {
    pub fn of(acct: &Account) -> Self {
        let st = acct.state.lock();
        Self { identity: st.credential_identity.clone(), epoch: st.identity_epoch }
    }

    /// The account is still the sign-in this started on: its credential in memory, and the
    /// identity and epoch its state was given for it.
    pub fn holds(&self, acct: &Account) -> bool {
        let identity = acct.cred.read().identity(acct.provider);
        let st = acct.state.lock();
        identity == self.identity && st.credential_identity == self.identity && st.identity_epoch == self.epoch
    }

    /// A credential file's sign-in is this one.
    fn owns(&self, disk: OAuth, provider: Provider) -> bool {
        Credential::OAuth(disk).identity(provider) == self.identity
    }
}

/// A renewed grant the credential file doesn't hold yet, and the account it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingSave {
    grant: Map<String, Value>,
    origin: Origin,
}

#[cfg(test)]
impl PendingSave {
    pub fn new(grant: Map<String, Value>, origin: Origin) -> Self {
        Self { grant, origin }
    }
}

/// SIWC's own renewal state, apart from the outer sign-in's `refresh_hold`.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub(crate) refresh_delay: Option<crate::oauth::RefreshDelay>,
    /// Its refresh token was refused for good (`siwc_refresh_hold`).
    pub hold: Option<Hold>,
    /// The access token OpenAI refused (SHA-256).
    pub access_refused: Option<[u8; 32]>,
    /// OpenAI refused the grant (403): non-Codex callers stay off the account until then.
    pub paused_until: Option<DateTime<Utc>>,
    /// The latest problem, as the dashboard shows it. Never a token.
    pub error: Option<String>,
    /// A renewed grant the credential file doesn't hold yet (saving failed).
    pub pending_save: Option<PendingSave>,
}

// ------------------------------------------------------------------- reading

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "t" | "yes"),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        _ => false,
    }
}

/// The credential's `use_siwc`.
pub fn enabled(o: &OAuth) -> bool {
    truthy(o.raw.get(USE_FIELD))
}

/// The credential's nested grant, if it has one.
pub fn token(o: &OAuth) -> Option<Token> {
    o.raw.get(SIWC_FIELD).and_then(Token::parse)
}

/// The account's grant, if it has one.
pub fn token_of(acct: &Account) -> Option<Token> {
    current(acct)
}

fn current(acct: &Account) -> Option<Token> {
    match &*acct.cred.read() {
        Credential::OAuth(o) => token(o),
        Credential::ApiKey { .. } => None,
    }
}

/// A Codex sign-in with `use_siwc` on.
pub fn account_enabled(acct: &Account) -> bool {
    acct.provider == Provider::Codex && matches!(&*acct.cred.read(), Credential::OAuth(o) if enabled(o))
}

/// Whether a request goes on SIWC: a Codex sign-in with `use_siwc` on, and a caller that
/// is not a native Codex client. Codex clients always keep the outer ChatGPT sign-in.
/// Model lists and quota checks never ask: they stay on the outer one. Images and
/// compaction have no route on the grant, so a non-Codex caller doesn't get these accounts
/// for them at all ([`crate::media`]).
pub fn route(acct: &Account, codex_client: bool) -> bool {
    !codex_client && account_enabled(acct)
}

/// [`route`] for a request with these headers.
pub fn applies(acct: &Account, client_headers: &HeaderMap) -> bool {
    acct.provider == Provider::Codex && route(acct, crate::clients::is_codex(client_headers))
}

/// The grant's access token (empty when there is none: never the outer token) and the
/// base URL its requests go to.
pub fn credentials(acct: &Account) -> (String, String) {
    match &*acct.cred.read() {
        Credential::OAuth(o) => {
            let token = token(o).map(|t| t.access_token).unwrap_or_default();
            let base = o.base_url.as_deref().map(|b| b.trim_end_matches('/').to_string()).filter(|b| !b.is_empty());
            (token, base.unwrap_or_else(|| API_BASE.into()))
        }
        Credential::ApiKey { .. } => (String::new(), API_BASE.into()),
    }
}

/// Whether two credentials hold different grants or switches, which a reload or a sign-in
/// saved over the account makes a new grant generation (`siwc_generation`).
pub fn differs(a: &Credential, b: &Credential) -> bool {
    let fields = |c: &Credential| match c {
        Credential::OAuth(o) => (o.raw.get(SIWC_FIELD).cloned(), o.raw.get(USE_FIELD).cloned()),
        Credential::ApiKey { .. } => (None, None),
    };
    fields(a) != fields(b)
}

/// What request preparation caches must vary on: the grant's access token and switch.
pub fn stamp(acct: &Account) -> String {
    match &*acct.cred.read() {
        Credential::OAuth(o) if acct.provider == Provider::Codex => {
            format!("{}:{}", enabled(o), token(o).map(|t| t.access_token).unwrap_or_default())
        }
        _ => String::new(),
    }
}

/// Why a non-Codex request can't use this account's grant now, without asking OpenAI.
/// An expired but renewable grant is ready: the request renews it first.
/// Its text reaches clients, so it never names the account (a label is often an email).
pub fn unready(acct: &Account) -> Option<String> {
    let now = Utc::now();
    let Some(token) = current(acct) else {
        return Some(NO_GRANT.into());
    };
    let st = acct.state.lock();
    let refused = st.siwc.access_refused == Some(crate::accounts::token_digest(&token.access_token));
    let serving = token.serves(now) && !refused;
    if let Some(hold) = st.siwc.hold.as_ref().filter(|h| h.applies(&token))
        && !serving
    {
        return Some(format!(
            "Sign in with ChatGPT is not ready for this account: it can't be renewed ({}); bind it again",
            hold.reason
        ));
    }
    if let Some(until) = st.siwc.paused_until.filter(|t| *t > now) {
        return Some(format!(
            "Sign in with ChatGPT is not ready for this account: OpenAI refused it; next try in {} min",
            (until - now).num_minutes().max(1)
        ));
    }
    if !serving && !token.renewable() {
        return Some(
            "Sign in with ChatGPT is not ready for this account: it has expired and can't be renewed (no refresh token or issued client id); bind it again"
                .into(),
        );
    }
    None
}

/// Why a switched-on account can't serve a non-Codex caller when it has no grant.
const NO_GRANT: &str = "Sign in with ChatGPT is on for this account but no grant is bound; bind one with `fusebox login siwc` or the management API";

/// The account snapshot's `siwc` entry: switches and states, never a token. `None` for
/// accounts that have neither the switch nor a grant, so their snapshots don't change.
pub fn snapshot(acct: &Account) -> Option<Value> {
    if acct.provider != Provider::Codex {
        return None;
    }
    let (on, token) = match &*acct.cred.read() {
        Credential::OAuth(o) => (enabled(o), token(o)),
        Credential::ApiKey { .. } => return None,
    };
    if !on && token.is_none() {
        return None;
    }
    let now = Utc::now();
    let st = acct.state.lock();
    let bound = token.as_ref().is_some_and(|t| !t.access_token.is_empty());
    let held = token.as_ref().is_some_and(|t| st.siwc.hold.as_ref().is_some_and(|h| h.applies(t)));
    Some(json!({
        "use_siwc": on,
        "bound": bound,
        "expires_at": token.as_ref().and_then(|t| t.expires_at).map(|t| t.to_rfc3339()),
        "renewable": token.as_ref().is_some_and(Token::renewable),
        "refresh_held": held,
        "paused_until": st.siwc.paused_until.filter(|t| *t > now).map(|t| t.to_rfc3339()),
        "error": st.siwc.error,
    }))
}

// ------------------------------------------------------------------ requests

/// `<identifier> (<os>; <arch>)`: who is calling, honestly.
pub fn user_agent(cfg: &Config) -> String {
    format!("{} ({}; {})", cfg.siwc_identifier(), std::env::consts::OS, std::env::consts::ARCH)
}

/// Headers for a request on the grant. No ChatGPT account id, originator, routing hint
/// or Codex client identity: the caller is not Codex and says so.
pub fn headers(cfg: &Config, token: &str, session: &str) -> Vec<(String, String)> {
    vec![
        ("authorization".into(), format!("Bearer {token}")),
        ("user-agent".into(), user_agent(cfg)),
        ("session_id".into(), session.into()),
        ("x-client-request-id".into(), session.into()),
    ]
}

/// Fields OpenAI refuses on subscription-shared requests.
const UNSUPPORTED: &[&str] =
    &["prompt_cache_retention", "prompt_cache_options", "max_completion_tokens", "temperature"];

/// Makes a Responses body acceptable to the public API on the grant: `store: false`;
/// no `prompt_cache_retention`, `prompt_cache_options`, `max_completion_tokens`,
/// `temperature` or empty `instructions`; `configuration_update` input items folded into
/// the top-level `reasoning.effort`. HTTP bodies stream; websocket turns carry neither
/// `stream` nor `background`.
pub fn sanitize_body(body: &mut Value, model: &str, websocket: bool, keep_effort: bool) {
    body["model"] = model.into();
    body["store"] = false.into();
    let Some(o) = body.as_object_mut() else { return };
    if websocket {
        o.remove("stream");
        o.remove("background");
    } else {
        o.insert("stream".into(), true.into());
        // Nothing is stored upstream, so there is nothing to continue from.
        o.remove("previous_response_id");
    }
    for key in UNSUPPORTED {
        o.remove(*key);
    }
    if o.get("instructions").is_some_and(|i| i.is_null() || i.as_str().is_some_and(|s| s.trim().is_empty())) {
        o.remove("instructions");
    }
    let effort = collapse_configuration_updates(o);
    if let Some(effort) = effort.filter(|_| !keep_effort) {
        let reasoning = o.entry("reasoning").or_insert_with(|| json!({}));
        if !reasoning.is_object() {
            *reasoning = json!({});
        }
        reasoning["effort"] = effort.into();
    }
    if let Some(Value::Array(items)) = o.get_mut("input") {
        // Reasoning tunnelled from another provider can't be decrypted by OpenAI.
        items.retain(|it| {
            !(it["type"] == "reasoning" && it["encrypted_content"].as_str().is_some_and(|e| e.starts_with("cpx-")))
        });
        // Item ids reference server-side state that store=false never kept.
        for it in items.iter_mut() {
            if let Some(io) = it.as_object_mut()
                && io.get("type").and_then(Value::as_str) != Some("item_reference")
            {
                io.remove("id");
            }
        }
    }
}

/// Removes every `configuration_update` input item and returns the last effort one set.
fn collapse_configuration_updates(o: &mut Map<String, Value>) -> Option<String> {
    let Some(Value::Array(items)) = o.get_mut("input") else { return None };
    let mut effort = None;
    items.retain(|item| {
        if item["type"] != "configuration_update" {
            return true;
        }
        if let Some(e) = item["reasoning"]["effort"].as_str().map(|e| e.trim().to_ascii_lowercase())
            && !e.is_empty()
            && e != "auto"
        {
            effort = Some(e);
        }
        false
    });
    effort
}

/// OpenAI refuses a capability the shared subscription doesn't include: that request
/// fails, but the account is fine.
pub fn unsupported_capability(body: &str) -> bool {
    body.contains("subscription_sharing_unsupported_capability")
}

// -------------------------------------------------------------- authorization

/// The authorization URL. A first bind asks for the dynamic client and names Fusebox
/// (`agent_name_hint`); binding again reuses the client OpenAI issued, without the hint.
pub fn authorize_url(
    identifier: &str,
    state: &str,
    nonce: &str,
    device_id: &str,
    challenge: &str,
    reauth_client_id: Option<&str>,
) -> String {
    let host = format!("urn:uuid:{}", device_id.trim().to_ascii_lowercase());
    let client_id = reauth_client_id.unwrap_or(DYNAMIC_CLIENT_ID);
    let mut params: Vec<(&str, &str)> = vec![("client_id", client_id)];
    if reauth_client_id.is_none() {
        params.push(("agent_name_hint", identifier));
    }
    params.extend([
        ("ext_agent_host_id", host.as_str()),
        ("response_type", "code"),
        ("redirect_uri", REDIRECT),
        ("resource", RESOURCE),
        ("scope", SCOPE),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("nonce", nonce),
    ]);
    let query = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(params).finish();
    format!("{AUTHORIZE_URL}?{query}")
}

/// The client id OpenAI issued, if the account's grant has one to reuse.
pub fn reauth_client_id(acct: &Account) -> Option<String> {
    current(acct).map(|t| t.client_id).filter(|c| !c.is_empty() && c != DYNAMIC_CLIENT_ID)
}

/// The device UUID OpenAI knows this host by: the grant's, or a new one.
pub fn device_id(acct: &Account) -> String {
    current(acct)
        .and_then(|t| t.device_id)
        .and_then(|d| uuid::Uuid::parse_str(&d).ok())
        .unwrap_or_else(uuid::Uuid::new_v4)
        .to_string()
}

fn token_url(app: &App) -> String {
    #[cfg(test)]
    if let Some(url) = app.siwc_token_test_url.lock().clone() {
        return url;
    }
    let _ = app;
    TOKEN_URL.into()
}

/// A positive whole number of seconds, as a number or a string.
fn expires_in(value: Option<&Value>) -> Option<i64> {
    let seconds = match value? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))?,
        Value::String(s) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    (1..=10 * 365 * 86_400).contains(&seconds).then_some(seconds)
}

/// The grant a token endpoint answer describes, as the credential file keeps it (the
/// shape CLIProxyAPI writes). A renewal starts from the previous grant, so fields it
/// doesn't change stay; a refresh token it doesn't rotate stays too. A returned scope
/// must include `chatgpt.tokens.use.direct`.
pub fn token_map(
    answer: &Value,
    client_id: &str,
    device_id: Option<&str>,
    previous: Option<&Map<String, Value>>,
    exchange: bool,
) -> Result<Map<String, Value>> {
    let o = answer.as_object().ok_or_else(|| anyhow!("OpenAI's token answer is not a JSON object"))?;
    let text = |key: &str| o.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let access = text("access_token").ok_or_else(|| anyhow!("OpenAI's token answer has no access token"))?;
    let refresh = match text("refresh_token") {
        Some(r) => r.to_string(),
        None if !exchange => previous
            .and_then(|p| p.get("refresh_token"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .ok_or_else(|| anyhow!("OpenAI's token answer has no refresh token"))?,
        None => bail!("OpenAI's token answer has no refresh token"),
    };
    let scope = match o.get("scope") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(_) => bail!("OpenAI's token answer has an invalid scope"),
    };
    if let Some(scope) = &scope
        && !scope.split_whitespace().any(|s| s == DIRECT_SCOPE)
    {
        bail!("OpenAI did not grant {DIRECT_SCOPE}, which Sign in with ChatGPT needs");
    }
    let seconds =
        expires_in(o.get("expires_in")).ok_or_else(|| anyhow!("OpenAI's token answer has no valid expires_in"))?;
    let now = Utc::now();
    let ttl = if seconds > EXPIRY_MARGIN_SECONDS { seconds - EXPIRY_MARGIN_SECONDS } else { seconds };
    let at = |seconds: i64| (now + chrono::Duration::seconds(seconds)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut map = previous.cloned().unwrap_or_default();
    map.insert("access_token".into(), access.into());
    map.insert("refresh_token".into(), refresh.into());
    map.insert("client_id".into(), client_id.trim().into());
    map.insert("expired".into(), at(ttl).into());
    map.insert("expires_at".into(), at(seconds).into());
    map.insert("last_refresh".into(), now.to_rfc3339_opts(SecondsFormat::Secs, true).into());
    if let Some(id_token) = text("id_token") {
        map.insert("id_token".into(), id_token.into());
    }
    if let Some(scope) = scope {
        let scopes: Vec<Value> = scope.split_whitespace().map(Value::from).collect();
        map.insert("scope".into(), scope.into());
        map.insert("scopes".into(), Value::Array(scopes));
    }
    match o.get("earliest_refresh_at").filter(|v| !v.is_null()) {
        Some(v) => map.insert("earliest_refresh_at".into(), v.clone()),
        None => map.remove("earliest_refresh_at"),
    };
    if let Some(device) = device_id.map(str::trim).filter(|d| !d.is_empty()) {
        map.insert("device_id".into(), device.into());
    }
    Ok(map)
}

/// Validates and resolves the `client_id` for a Sign in with ChatGPT authorization
/// callback. An initial bind requires an issued `client_id` (never `dynamic_agent_client`);
/// a reauthorization reuses the saved `client_id` when omitted or matching, and rejects
/// a different `client_id` before any token exchange.
pub fn resolve_callback_client_id(saved: Option<&str>, callback: Option<&str>) -> Result<String> {
    let saved = saved.map(str::trim).filter(|c| !c.is_empty());
    let callback = callback.map(str::trim).filter(|c| !c.is_empty());
    match saved {
        Some(expected) => {
            if expected == DYNAMIC_CLIENT_ID {
                bail!("saved Sign in with ChatGPT client_id cannot be {DYNAMIC_CLIENT_ID}");
            }
            match callback {
                None => Ok(expected.to_string()),
                Some(got) if got == expected => Ok(expected.to_string()),
                Some(_) => bail!(
                    "OpenAI's redirect named a different client_id than this account's saved Sign in with ChatGPT registration; unbind and sign in again"
                ),
            }
        }
        None => match callback {
            None => bail!("OpenAI's redirect named no issued client_id; paste the whole redirect URL"),
            Some(got) if got == DYNAMIC_CLIENT_ID => {
                bail!("OpenAI's redirect named {DYNAMIC_CLIENT_ID} instead of an issued client_id")
            }
            Some(got) => Ok(got.to_string()),
        },
    }
}

/// Trades an authorization code for a grant (redirects are never followed).
pub async fn exchange(
    app: &App,
    acct: &Account,
    code: &str,
    client_id: &str,
    verifier: &str,
    device_id: &str,
) -> Result<Map<String, Value>> {
    let client_id = client_id.trim();
    if client_id.is_empty() {
        bail!("OpenAI's callback named no issued client_id; paste the whole redirect URL");
    }
    if client_id == DYNAMIC_CLIENT_ID {
        bail!("OpenAI's callback named {DYNAMIC_CLIENT_ID} instead of an issued client_id");
    }
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", code.trim()),
        ("code_verifier", verifier),
        ("redirect_uri", REDIRECT),
        ("resource", RESOURCE),
    ];
    let http = app.http.control_for_account(acct);
    let answer = crate::oauth::read_json(
        http.post(token_url(app))
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(crate::oauth::transport_error)?,
    )
    .await?;
    token_map(&answer, client_id, Some(device_id), None, true)
}

// ------------------------------------------------------------------- the file

/// The credential file's JSON object, for a Codex sign-in that is still the one `origin`
/// names, in the file and in memory.
fn read_own_file(acct: &Account, path: &std::path::Path, origin: &Origin) -> Result<Map<String, Value>> {
    let text = std::fs::read_to_string(path).context("reading the credential file")?;
    let map: Map<String, Value> = serde_json::from_str(&text).context("the credential file is not JSON")?;
    let (provider, disk, _, _) =
        crate::accounts::read_oauth_file(path).ok_or_else(|| anyhow!("the credential file is not a sign-in"))?;
    if provider != Provider::Codex {
        bail!("the credential file is not a Codex sign-in any more");
    }
    if !origin.owns(disk, provider) || !origin.holds(acct) {
        bail!("the credential file now holds another account; reload accounts");
    }
    Ok(map)
}

/// Writes the grant into the file's `siwc` object, keeping fields it doesn't set and
/// everything outside it. `expires_at` and `earliest_refresh_at` go when the grant has none.
/// The caller holds `pending_oauth_save`: one writer at a time with the outer sign-in's
/// saves, which share the temp file, and with a reload deciding who the file belongs to.
fn save_token_locked(
    acct: &Account,
    path: &std::path::Path,
    grant: &Map<String, Value>,
    origin: &Origin,
) -> Result<()> {
    let mut map = read_own_file(acct, path, origin)?;
    let mut merged = map.get(SIWC_FIELD).and_then(Value::as_object).cloned().unwrap_or_default();
    for key in ["expires_at", "earliest_refresh_at"] {
        if !grant.contains_key(key) {
            merged.remove(key);
        }
    }
    merged.extend(grant.iter().map(|(k, v)| (k.clone(), v.clone())));
    map.insert(SIWC_FIELD.into(), Value::Object(merged));
    crate::accounts::write_credential(path, &map).map_err(|e| anyhow!("{e}"))
}

/// Gives the account a new grant in memory: a new grant generation, so no upstream socket
/// opened on the old one is reused.
fn set_memory_token(acct: &Account, grant: &Map<String, Value>) {
    if let Credential::OAuth(o) = &mut *acct.cred.write() {
        o.raw.insert(SIWC_FIELD.into(), Value::Object(grant.clone()));
    }
    acct.state.lock().siwc_generation += 1;
}

/// Saves a renewed grant, or keeps it pending when the file can't be written: OpenAI has
/// already rotated the refresh token, so the new one must not be lost. Nothing is kept
/// when the account is no longer the sign-in the renewal started on: `false` then.
fn publish(acct: &Account, grant: Map<String, Value>, origin: &Origin) -> bool {
    let _save = acct.pending_oauth_save.lock();
    if !origin.holds(acct) {
        tracing::warn!(account = %acct.label, "the account changed while Sign in with ChatGPT renewed; its renewed grant is dropped");
        return false;
    }
    set_memory_token(acct, &grant);
    let delay = current(acct).and_then(|token| {
        crate::oauth::RefreshDelay::new(&token.access_token, &token.refresh_token, token.expires_at, refresh_lead())
    });
    let saved = match &acct.path {
        Some(path) => save_token_locked(acct, path, &grant, origin),
        None => Ok(()),
    };
    let mut st = acct.state.lock();
    st.siwc.refresh_delay = delay;
    match saved {
        Ok(()) => st.siwc.pending_save = None,
        Err(e) => {
            tracing::warn!(account = %acct.label, "renewed Sign in with ChatGPT grant remains in memory; saving will be retried: {e:#}");
            st.siwc.error = Some(format!("saving the renewed Sign in with ChatGPT grant failed: {e:#}"));
            st.siwc.pending_save = Some(PendingSave { grant, origin: origin.clone() });
        }
    }
    true
}

/// Retries a pending save of a renewed grant, one at a time with renewals (the refresh
/// lock) and with other processes (the credential file's lock). Neither is waited for:
/// a renewal running now saves what it renews, and another process's save is read
/// again on the next try. Only the grant it wrote stops being pending.
pub async fn retry_pending_save(acct: &Arc<Account>) -> Result<()> {
    let Some(path) = acct.path.clone() else { return Ok(()) };
    if acct.state.lock().siwc.pending_save.is_none() {
        return Ok(());
    }
    let Ok(_refresh) = acct.refresh_lock.clone().try_lock_owned() else { return Ok(()) };
    let _file = crate::oauth::lock_credential_file(&path, std::time::Duration::ZERO).await?;
    let _save = acct.pending_oauth_save.lock();
    let Some(pending) = acct.state.lock().siwc.pending_save.clone() else { return Ok(()) };
    let holds = pending.origin.holds(acct);
    let written = if holds {
        save_token_locked(acct, &path, &pending.grant, &pending.origin)
    } else {
        // It belongs to a sign-in this account no longer is: it can never be written here.
        tracing::warn!(account = %acct.label, "a pending Sign in with ChatGPT grant belongs to a replaced account; dropped");
        Err(anyhow!("the account changed; the pending grant was dropped"))
    };
    let mut st = acct.state.lock();
    if st.siwc.pending_save.as_ref() == Some(&pending) && (written.is_ok() || !holds) {
        st.siwc.pending_save = None;
        if st.siwc.error.as_deref().is_some_and(|e| e.starts_with("saving the renewed")) {
            st.siwc.error = None;
        }
    }
    written
}

/// Keeps the in-memory grant when `into` (a copy read from disk, or an outer refresh's
/// result) replaces the account's credential: always for an outer refresh, which never
/// changes the grant; for a disk copy only while a renewed grant waits to be saved.
pub fn carry(from: &Credential, into: &mut OAuth, always: bool, pending: bool) {
    if !(always || pending) {
        return;
    }
    let Credential::OAuth(from) = from else { return };
    match from.raw.get(SIWC_FIELD) {
        Some(grant) => {
            into.raw.insert(SIWC_FIELD.into(), grant.clone());
        }
        None if always => {
            into.raw.remove(SIWC_FIELD);
        }
        None => {}
    }
    if always {
        match from.raw.get(USE_FIELD) {
            Some(on) => into.raw.insert(USE_FIELD.into(), on.clone()),
            None => into.raw.remove(USE_FIELD),
        };
    }
}

/// The file's grant when another process (CLIProxyAPI) renewed it since this account
/// read it, made the account's. Not while a renewed grant waits to be saved here, and
/// only while the file and the account are still the sign-in `origin` names.
fn adopt_newer_on_disk(acct: &Account, current: &Token, origin: &Origin) -> Option<Token> {
    let path = acct.path.as_ref()?;
    let _save = acct.pending_oauth_save.lock();
    if acct.state.lock().siwc.pending_save.is_some() {
        return None;
    }
    let (provider, disk, _, _) = crate::accounts::read_oauth_file(path)?;
    let newer = token(&disk)?;
    if provider != Provider::Codex
        || newer.access_token.is_empty()
        || (newer.refresh_token == current.refresh_token && newer.access_token == current.access_token)
        || matches!((newer.expires_at, current.expires_at), (Some(d), Some(c)) if d < c)
    {
        return None;
    }
    let grant = disk.raw.get(SIWC_FIELD).and_then(Value::as_object).cloned()?;
    if !origin.owns(disk, provider) || !origin.holds(acct) {
        return None;
    }
    set_memory_token(acct, &grant);
    Some(newer)
}

/// Binds a grant to a Codex sign-in: under the credential file's lock, the file is read
/// again and only its `siwc` object and `use_siwc: true` change; the outer tokens and
/// every other field stay as they are on disk. `origin` is the sign-in the bind started
/// for: if the file or the account holds another one now, nothing is written.
pub async fn bind(app: &App, acct: &Arc<Account>, grant: Map<String, Value>, origin: &Origin) -> Result<()> {
    let _ = app;
    let path =
        acct.path.clone().ok_or_else(|| anyhow!("only a file-backed Codex sign-in can take Sign in with ChatGPT"))?;
    if acct.provider != Provider::Codex || !acct.is_oauth() {
        bail!("Sign in with ChatGPT binds only to a Codex sign-in");
    }
    if !origin.holds(acct) {
        bail!("that Codex sign-in changed since binding started; start again");
    }
    let _refresh = acct.refresh_lock.clone().lock_owned().await;
    let _file = crate::oauth::lock_credential_file(&path, crate::oauth::CREDENTIAL_LOCK_WAIT).await?;
    let _save = acct.pending_oauth_save.lock();
    let mut map = read_own_file(acct, &path, origin)?;
    let text = |k: &str| map.get(k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    if !text("access_token") || !text("refresh_token") {
        bail!("the Codex sign-in in this file has no tokens; sign in to Codex first");
    }
    map.insert(SIWC_FIELD.into(), Value::Object(grant.clone()));
    map.insert(USE_FIELD.into(), Value::Bool(true));
    crate::accounts::write_credential(&path, &map).context("saving the credential file")?;
    if let Credential::OAuth(o) = &mut *acct.cred.write() {
        o.raw.insert(SIWC_FIELD.into(), Value::Object(grant));
        o.raw.insert(USE_FIELD.into(), Value::Bool(true));
    }
    let mut st = acct.state.lock();
    st.siwc = State::default();
    st.siwc_generation += 1;
    drop(st);
    tracing::info!(account = %acct.label, "bound Sign in with ChatGPT");
    Ok(())
}

/// Switches `use_siwc`, or (`unbind`) removes the grant and switches it off. Only those
/// fields of the file change, under its lock.
pub async fn set_enabled(acct: &Arc<Account>, on: bool, unbind: bool) -> Result<()> {
    let origin = Origin::of(acct);
    let path = acct.path.clone().ok_or_else(|| anyhow!("only a file-backed Codex sign-in has Sign in with ChatGPT"))?;
    if acct.provider != Provider::Codex || !acct.is_oauth() {
        bail!("Sign in with ChatGPT is only for Codex sign-ins");
    }
    let _refresh = acct.refresh_lock.clone().lock_owned().await;
    let _file = crate::oauth::lock_credential_file(&path, crate::oauth::CREDENTIAL_LOCK_WAIT).await?;
    let _save = acct.pending_oauth_save.lock();
    let mut map = read_own_file(acct, &path, &origin)?;
    map.insert(USE_FIELD.into(), Value::Bool(on));
    if unbind {
        map.remove(SIWC_FIELD);
    }
    crate::accounts::write_credential(&path, &map).context("saving the credential file")?;
    if let Credential::OAuth(o) = &mut *acct.cred.write() {
        o.raw.insert(USE_FIELD.into(), Value::Bool(on));
        if unbind {
            o.raw.remove(SIWC_FIELD);
        }
    }
    let mut st = acct.state.lock();
    if unbind {
        st.siwc = State::default();
    }
    st.siwc_generation += 1;
    Ok(())
}

/// A Codex sign-in named by its account id, file name (with or without `.json`), or
/// email, for `fusebox login siwc <account>`.
pub fn find_account(app: &App, needle: &str) -> Result<Arc<Account>> {
    let needle = needle.trim();
    let file = |a: &Account| a.path.as_ref().and_then(|p| p.file_name()).map(|f| f.to_string_lossy().to_string());
    let found: Vec<Arc<Account>> = app
        .pool
        .all()
        .into_iter()
        .filter(|a| a.provider == Provider::Codex && a.is_oauth() && a.path.is_some())
        .filter(|a| {
            let name = file(a).unwrap_or_default();
            a.id == needle
                || name == needle
                || name.strip_suffix(".json") == Some(needle)
                || a.label.eq_ignore_ascii_case(needle)
        })
        .collect();
    match found.len() {
        1 => Ok(found.into_iter().next().unwrap()),
        0 => bail!("no Codex sign-in named `{needle}`; use its account id, file name or email"),
        _ => bail!("`{needle}` names more than one Codex sign-in; use its file name"),
    }
}

// ------------------------------------------------------------------ renewing

/// What renewing comes to without asking OpenAI: `None` when it should go ahead.
fn gate(acct: &Account, token: &Token, margin: chrono::Duration, force: bool) -> Option<Result<()>> {
    let now = Utc::now();
    let st = acct.state.lock();
    let refused = st.siwc.access_refused == Some(crate::accounts::token_digest(&token.access_token));
    let serving = token.serves(now) && !refused;
    if let Some(hold) = st.siwc.hold.as_ref().filter(|h| h.applies(token)) {
        if serving && !force {
            return Some(Ok(()));
        }
        return Some(Err(anyhow!(
            "Sign in with ChatGPT is not ready for this account: it can't be renewed ({}); bind it again",
            hold.reason
        )));
    }
    if serving
        && !force
        && st
            .siwc
            .refresh_delay
            .as_ref()
            .is_some_and(|delay| delay.active(&token.access_token, &token.refresh_token, token.expires_at, now))
    {
        return Some(Ok(()));
    }
    let due = force || !serving || token.expires_at.is_some_and(|t| t - now < margin);
    if !due {
        return Some(Ok(()));
    }
    if let Some(earliest) = token.earliest_refresh_at.filter(|t| *t > now) {
        if serving && !force {
            return Some(Ok(()));
        }
        return Some(Err(anyhow!(
            "OpenAI asks for Sign in with ChatGPT not to be renewed before {}",
            earliest.to_rfc3339_opts(SecondsFormat::Secs, true)
        )));
    }
    None
}

/// Renews the account's grant when it expires within `margin` (or, `force`, now: OpenAI
/// refused it), on its own: the outer sign-in is neither renewed nor marked by it.
/// Honours `earliest_refresh_at`, and a refresh token OpenAI refused for good is not
/// tried again until the grant is bound again. The account is pinned down first
/// ([`Origin`]): a reload that gives its file to another sign-in meanwhile stops the
/// renewal before OpenAI is asked, or drops what it renewed.
pub async fn ensure_fresh(app: &App, acct: &Arc<Account>, margin: chrono::Duration, force: bool) -> Result<()> {
    ensure_fresh_for_token(app, acct, margin, force, None).await
}

pub async fn ensure_fresh_for_token(
    app: &App,
    acct: &Arc<Account>,
    margin: chrono::Duration,
    force: bool,
    rejected_token: Option<&str>,
) -> Result<()> {
    if acct.provider != Provider::Codex || !acct.is_oauth() {
        bail!("Sign in with ChatGPT is only for Codex sign-ins");
    }
    if let Err(e) = retry_pending_save(acct).await {
        tracing::debug!(account = %acct.label, "saving the pending Sign in with ChatGPT grant failed again: {e:#}");
    }
    let origin = Origin::of(acct);
    if !origin.holds(acct) {
        app.reload_accounts();
        bail!("account identity changed; reload accounts");
    }
    let rejected_digest = rejected_token.filter(|t| !t.is_empty()).map(crate::accounts::token_digest);
    let rotated = |t: &Token| {
        rejected_digest
            .is_some_and(|d| !t.access_token.is_empty() && crate::accounts::token_digest(&t.access_token) != d)
    };
    let token = current(acct).ok_or_else(|| anyhow!(NO_GRANT))?;
    if let Some(answer) = gate(acct, &token, margin, force && !rotated(&token)) {
        return answer;
    }
    let guard = acct.refresh_lock.clone().lock_owned().await;
    if !origin.holds(acct) {
        bail!("account identity changed; reload accounts");
    }
    let now_token = current(acct).ok_or_else(|| anyhow!("Sign in with ChatGPT was unbound from this account"))?;
    // Another task renewed it while this one waited (or before this stale 401 arrived).
    let renewed = now_token.access_token != token.access_token || rotated(&now_token);
    if let Some(answer) = gate(acct, &now_token, margin, force && !renewed) {
        return answer;
    }
    if !now_token.renewable() {
        let message = "it has no refresh token or issued client id; bind it again";
        acct.state.lock().siwc.error = Some(format!("Sign in with ChatGPT can't be renewed: {message}"));
        bail!("Sign in with ChatGPT is not ready for this account: it can't be renewed: {message}");
    }
    let http = app.http.control_for_account(acct);
    let url = token_url(app);
    let lock_wait = crate::oauth::credential_lock_wait(app);
    let registration = app.refresh_tasks.register()?;
    let renewing = acct.clone();
    // Once sent, a renewal may rotate the refresh token even if the caller goes away.
    tokio::spawn(async move {
        let _registration = registration;
        let _guard = guard;
        renew(&renewing, http, &url, now_token, margin, &origin, lock_wait).await
    })
    .await
    .context("Sign in with ChatGPT renewal task failed")?
}

/// Readies the grant for a request: whatever [`unready`] names fails it, and a grant
/// that expires within the refresh lead is renewed first. A failed renewal of a grant
/// that still serves is only logged: the request goes ahead on it.
pub async fn ready(app: &App, acct: &Arc<Account>) -> Result<()> {
    if let Some(reason) = unready(acct) {
        bail!(reason);
    }
    let Err(error) = ensure_fresh(app, acct, refresh_lead(), false).await else { return Ok(()) };
    let serving = current(acct).is_some_and(|t| {
        t.serves(Utc::now())
            && acct.state.lock().siwc.access_refused != Some(crate::accounts::token_digest(&t.access_token))
    });
    if !serving {
        return Err(error);
    }
    tracing::debug!(account = %acct.label, "Sign in with ChatGPT renewal failed early; its token still serves: {error:#}");
    Ok(())
}

async fn renew(
    acct: &Arc<Account>,
    http: reqwest::Client,
    url: &str,
    mut old: Token,
    margin: chrono::Duration,
    origin: &Origin,
    lock_wait: std::time::Duration,
) -> Result<()> {
    // Another process renewing this file now holds a refresh token it is about to rotate:
    // sending the same one would spend it twice, so a busy lock fails this renewal.
    let _file = match acct.path.as_deref() {
        Some(path) => crate::oauth::lock_credential_file(path, lock_wait).await?,
        None => None,
    };
    if let Some(disk) = adopt_newer_on_disk(acct, &old, origin) {
        let now = Utc::now();
        // As for the outer sign-in: only a new access token makes the file's copy fresh. A
        // copy with just a new refresh token still carries the token OpenAI may have refused.
        if disk.access_token != old.access_token
            && disk.serves(now)
            && disk.expires_at.is_none_or(|t| t - now >= margin)
        {
            tracing::info!(account = %acct.label, "another process already renewed Sign in with ChatGPT; using it");
            let mut st = acct.state.lock();
            st.siwc.error = None;
            st.siwc.access_refused = None;
            return Ok(());
        }
        old = disk;
    }
    if !origin.holds(acct) {
        bail!("account identity changed; reload accounts");
    }
    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", old.client_id.as_str()),
        ("refresh_token", old.refresh_token.as_str()),
        ("resource", RESOURCE),
    ];
    let answer = async {
        let resp = http
            .post(url)
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(crate::oauth::transport_error)?;
        crate::oauth::read_json(resp).await
    }
    .await;
    let previous = match &*acct.cred.read() {
        Credential::OAuth(o) => o.raw.get(SIWC_FIELD).and_then(Value::as_object).cloned(),
        Credential::ApiKey { .. } => None,
    };
    // A malformed answer is reported, not held: the refresh token may have been rotated.
    let grant = answer.and_then(|v| token_map(&v, &old.client_id, old.device_id.as_deref(), previous.as_ref(), false));
    match grant {
        Ok(grant) => {
            if !publish(acct, grant, origin) {
                bail!("account identity changed; the renewed Sign in with ChatGPT grant was dropped");
            }
            let mut st = acct.state.lock();
            st.siwc.hold = None;
            st.siwc.access_refused = None;
            st.siwc.paused_until = None;
            if st.siwc.error.as_deref().is_some_and(|e| !e.starts_with("saving the renewed")) {
                st.siwc.error = None;
            }
            tracing::info!(account = %acct.label, "renewed Sign in with ChatGPT");
            Ok(())
        }
        Err(error) => {
            if !origin.holds(acct) {
                return Err(error.context("Sign in with ChatGPT renewal failed"));
            }
            let mut st = acct.state.lock();
            if let Some(reason) = crate::oauth::final_codex_answer(&error) {
                tracing::warn!(account = %acct.label, "Sign in with ChatGPT renewal failed for good: {reason}; it won't be retried until it is bound again");
                st.siwc.hold =
                    Some(Hold { refresh: crate::accounts::token_digest(&old.refresh_token), reason: reason.clone() });
                st.siwc.error = Some(format!("Sign in with ChatGPT renewal failed: {reason}; bind it again"));
                bail!(
                    "Sign in with ChatGPT is not ready for this account: it can't be renewed ({reason}); bind it again"
                );
            }
            tracing::warn!(account = %acct.label, "Sign in with ChatGPT renewal failed: {error:#}");
            st.siwc.error = Some(format!("Sign in with ChatGPT renewal failed: {error:#}"));
            Err(error.context("Sign in with ChatGPT renewal failed"))
        }
    }
}

/// OpenAI refused the access token a request on the grant carried (`sent`), which a
/// renewal didn't fix: non-Codex callers move on until the grant changes. Nothing about
/// the outer sign-in changes, and the account is not cooled.
pub fn refuse_access(acct: &Account, sent: Option<&str>) {
    let mut st = acct.state.lock();
    let current_token = current(acct).map(|t| t.access_token).unwrap_or_default();
    let sent = match sent.filter(|s| !s.is_empty()) {
        Some(token) => {
            if !current_token.is_empty()
                && crate::accounts::token_digest(token) != crate::accounts::token_digest(&current_token)
            {
                // A newer grant token is already installed; ignore the stale 401.
                return;
            }
            token.to_string()
        }
        None => current_token,
    };
    st.siwc.access_refused = Some(crate::accounts::token_digest(&sent));
    st.siwc.error = Some("OpenAI refused the Sign in with ChatGPT access token".into());
}

/// OpenAI refused the grant for a while (403): non-Codex callers stay off the account.
/// The dashboard is told the refusal's kind (its error code, when OpenAI names a plain
/// one), never the text OpenAI sent.
pub fn pause(acct: &Account, upstream_error: &str) {
    let kind = refusal_kind(upstream_error);
    let mut st = acct.state.lock();
    st.siwc.paused_until = Some(Utc::now() + chrono::Duration::minutes(REFUSED_PAUSE_MINUTES));
    st.siwc.error = Some(format!("OpenAI refused Sign in with ChatGPT (HTTP 403, {kind})"));
}

/// An upstream error's code or type as a plain identifier, or `forbidden`: what the
/// snapshot may show of a refusal, which never carries the provider's message.
fn refusal_kind(upstream_error: &str) -> String {
    let v: Value = serde_json::from_str(upstream_error).unwrap_or(Value::Null);
    let error = if v["error"].is_object() {
        &v["error"]
    } else if v["response"]["error"].is_object() {
        &v["response"]["error"]
    } else {
        &v
    };
    [&error["code"], &error["type"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|s| {
            (1..=64).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b))
        })
        .unwrap_or("forbidden")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_parse_as_cliproxyapi_writes_them() {
        let token = Token::parse(&json!({
            "access_token": "a", "refresh_token": "r", "client_id": "issued", "device_id": "D",
            "expired": "2099-01-01T00:00:00Z", "expires_at": "2099-01-01T00:03:00Z",
            "earliest_refresh_at": 4_102_444_800i64, "scope": SCOPE,
        }))
        .unwrap();
        assert_eq!(token.access_token, "a");
        assert_eq!(token.client_id, "issued");
        assert_eq!(token.expires_at.unwrap().to_rfc3339(), "2099-01-01T00:03:00+00:00");
        assert_eq!(token.earliest_refresh_at.unwrap().timestamp(), 4_102_444_800);
        assert!(token.renewable());
        assert!(Token::parse(&json!("x")).is_none());
        for (value, on) in
            [(json!(true), true), (json!("true"), true), (json!(1), true), (json!(false), false), (json!("no"), false)]
        {
            assert_eq!(truthy(Some(&value)), on, "{value}");
        }
    }

    #[test]
    fn first_binds_name_fusebox_and_binding_again_reuses_the_issued_client() {
        let first = authorize_url("Fusebox", "st", "no", "8B5C2B9E-0D1F-4F55-9A44-1F2C3D4E5F60", "ch", None);
        let q: std::collections::HashMap<String, String> =
            url::Url::parse(&first).unwrap().query_pairs().into_owned().collect();
        assert!(first.starts_with(AUTHORIZE_URL));
        assert_eq!(q["client_id"], DYNAMIC_CLIENT_ID);
        assert_eq!(q["agent_name_hint"], "Fusebox");
        assert_eq!(q["ext_agent_host_id"], "urn:uuid:8b5c2b9e-0d1f-4f55-9a44-1f2c3d4e5f60");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["redirect_uri"], REDIRECT);
        assert_eq!(q["resource"], RESOURCE);
        assert_eq!(q["scope"], SCOPE);
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!((q["state"].as_str(), q["nonce"].as_str(), q["code_challenge"].as_str()), ("st", "no", "ch"));
        let again =
            authorize_url("Fusebox", "st", "no", "8b5c2b9e-0d1f-4f55-9a44-1f2c3d4e5f60", "ch", Some("issued-1"));
        let q: std::collections::HashMap<String, String> =
            url::Url::parse(&again).unwrap().query_pairs().into_owned().collect();
        assert_eq!(q["client_id"], "issued-1");
        assert!(!q.contains_key("agent_name_hint"));
    }

    #[test]
    fn token_answers_need_the_direct_scope_and_keep_what_a_renewal_leaves() {
        let answer = json!({"access_token":"a","refresh_token":"r","expires_in":3600,"scope":SCOPE,"id_token":"i","earliest_refresh_at":"2099-01-01T00:00:00Z"});
        let grant = token_map(&answer, "issued", Some("dev"), None, true).unwrap();
        assert_eq!(grant["client_id"], "issued");
        assert_eq!(grant["device_id"], "dev");
        assert_eq!(grant["scopes"].as_array().unwrap().len(), 6);
        assert!(grant.contains_key("earliest_refresh_at"));
        let expired = crate::accounts::parse_time(&grant["expired"]).unwrap();
        let expires = crate::accounts::parse_time(&grant["expires_at"]).unwrap();
        assert_eq!((expires - expired).num_seconds(), EXPIRY_MARGIN_SECONDS);

        let narrow = json!({"access_token":"a","refresh_token":"r","expires_in":3600,"scope":"openid offline_access"});
        assert!(token_map(&narrow, "issued", None, None, true).unwrap_err().to_string().contains(DIRECT_SCOPE));
        // No scope returned: nothing to check.
        let unscoped = json!({"access_token":"a2","expires_in":"60"});
        assert!(token_map(&unscoped, "issued", None, None, true).is_err(), "an exchange needs a refresh token");
        let renewed = token_map(&unscoped, "issued", None, Some(&grant), false).unwrap();
        assert_eq!(renewed["refresh_token"], "r");
        assert_eq!(renewed["id_token"], "i");
        assert_eq!(renewed["access_token"], "a2");
        assert!(!renewed.contains_key("earliest_refresh_at"), "an answer without it lifts the bound");
        assert!(
            token_map(&json!({"access_token":"a","refresh_token":"r","expires_in":0}), "c", None, None, true).is_err()
        );
    }

    #[test]
    fn bodies_lose_what_subscription_sharing_refuses() {
        let mut body = json!({
            "model": "x", "store": true, "temperature": 0.2, "max_completion_tokens": 9,
            "prompt_cache_retention": "24h", "prompt_cache_options": {}, "instructions": "  ",
            "previous_response_id": "resp_1", "reasoning": {"effort": "low", "summary": "auto"},
            "input": [
                {"type":"message","role":"user","id":"msg_1","content":"hi"},
                {"type":"configuration_update","reasoning":{"effort":"medium"}},
                {"type":"reasoning","encrypted_content":"cpx-foreign"},
                {"type":"configuration_update","reasoning":{"effort":"HIGH"}},
                {"type":"item_reference","id":"keep"}
            ]
        });
        sanitize_body(&mut body, "gpt-6-astra", false, false);
        assert_eq!(body["model"], "gpt-6-astra");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        for gone in [
            "temperature",
            "max_completion_tokens",
            "prompt_cache_retention",
            "prompt_cache_options",
            "instructions",
            "previous_response_id",
        ] {
            assert!(body.get(gone).is_none(), "{gone}");
        }
        assert_eq!(body["reasoning"], json!({"effort": "high", "summary": "auto"}));
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert!(input[0].get("id").is_none());
        assert_eq!(input[1]["id"], "keep");

        let mut ws = json!({"stream": true, "background": false, "instructions": "Be brief.", "reasoning": {"effort":"low"},
            "input": [{"type":"configuration_update","reasoning":{"effort":"high"}}]});
        sanitize_body(&mut ws, "m", true, true);
        assert!(ws.get("stream").is_none() && ws.get("background").is_none());
        assert_eq!(ws["instructions"], "Be brief.");
        assert_eq!(ws["reasoning"]["effort"], "low", "a model suffix's effort stays");
        assert_eq!(ws["input"], json!([]));
    }
}
