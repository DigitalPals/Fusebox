//! Builds the HTTP request for each upstream provider.

use axum::http::HeaderMap;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

use crate::accounts::{Account, Credential, Provider};
use crate::config::Config;
use crate::device;
use crate::ir::Format;

pub const CLAUDE_API: &str = "https://api.anthropic.com";
pub const CODEX_BACKEND: &str = "https://chatgpt.com/backend-api/codex";
pub const OPENAI_API: &str = "https://api.openai.com/v1";
pub const GEMINI_API: &str = "https://generativelanguage.googleapis.com";

pub const CC_VERSION: &str = "2.1.351";
pub const CC_USER_AGENT: &str = "claude-cli/2.1.351 (external, cli)";
const CC_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const CC_FINGERPRINT_SALT: &str = "59cf53e54c78";
pub const CODEX_USER_AGENT: &str = "codex-tui/0.177.1 (Mac OS 26.5.2; arm64) iTerm.app/3.6.11 (codex-tui; 0.177.1)";
pub const CODEX_ORIGINATOR: &str = "codex-tui";
/// The Codex release `CODEX_USER_AGENT` claims; its model list depends on it.
pub const CODEX_VERSION: &str = "0.177.1";
pub const CODEX_WS_BETA: &str = "responses_websockets=2026-02-06";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XaiToolOriginal {
    pub name: String,
    pub namespace: Option<String>,
}

/// Reversible tool-name map for xAI Responses requests that flattened `namespace`
/// tools or aliased a client `function` named `"web_search"`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XaiToolRestore {
    pub by_upstream: HashMap<String, XaiToolOriginal>,
}

impl XaiToolRestore {
    pub fn is_empty(&self) -> bool {
        self.by_upstream.is_empty()
    }

    fn restore_item(&self, item: &mut Value) -> bool {
        let Some(obj) = item.as_object_mut() else { return false };
        let is_call = matches!(obj.get("type").and_then(Value::as_str), Some("function_call" | "custom_tool_call"));
        if !is_call {
            return false;
        }
        let Some(name) = obj.get("name").and_then(Value::as_str) else { return false };
        let Some(orig) = self.by_upstream.get(name) else { return false };
        obj.insert("name".into(), Value::String(orig.name.clone()));
        if let Some(ns) = &orig.namespace {
            obj.insert("namespace".into(), Value::String(ns.clone()));
        }
        true
    }

    /// Rewrites remapped upstream tool names back to the caller's original names (and
    /// restores `namespace` for flattened namespace tools) in both non-streaming JSON
    /// responses and streaming SSE event payloads.
    pub fn restore_value(&self, v: &mut Value) -> bool {
        if self.by_upstream.is_empty() {
            return false;
        }
        let mut changed = false;
        if let Some(obj) = v.as_object_mut() {
            if let Some(item) = obj.get_mut("item") {
                changed |= self.restore_item(item);
            }
            if let Some(output) = obj.get_mut("output").and_then(Value::as_array_mut) {
                for item in output {
                    changed |= self.restore_item(item);
                }
            }
            if let Some(output) =
                obj.get_mut("response").and_then(|r| r.get_mut("output")).and_then(Value::as_array_mut)
            {
                for item in output {
                    changed |= self.restore_item(item);
                }
            }
            if obj.get("type").and_then(Value::as_str).is_some_and(|t| t.starts_with("response.function_call"))
                && let Some(name) = obj.get("name").and_then(Value::as_str)
                && let Some(orig) = self.by_upstream.get(name)
            {
                obj.insert("name".into(), Value::String(orig.name.clone()));
                if let Some(ns) = &orig.namespace {
                    obj.insert("namespace".into(), Value::String(ns.clone()));
                }
                changed = true;
            }
        }
        changed |= self.restore_item(v);
        changed
    }
}

pub struct Prepared {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
    /// Pre-encoded body (Devin's protobuf); `body` is then only for logging.
    pub raw: Option<Vec<u8>>,
    /// Reversible xAI Responses tool-name remapping (`None` when no names were remapped).
    pub tool_restore: Option<XaiToolRestore>,
}

pub struct Target<'a> {
    pub acct: &'a Account,
    pub cfg: &'a Config,
    pub client_headers: &'a HeaderMap,
    pub model: &'a str,
    /// Dialect of `body` (one of the provider's wires).
    pub wire: Format,
    pub passthrough: bool,
    pub stream: bool,
    pub count_tokens: bool,
    /// A stable per-session key for providers that route their prompt cache by one.
    pub cache_key: Option<&'a str>,
    /// Provider-visible identity for this conversation's stint on the selected account.
    pub provider_session: Option<&'a str>,
    /// Whether final Claude preparation may add default cache boundaries.
    pub cache_defaults: bool,
    /// Send this Codex OAuth request through the account's Sign in with ChatGPT grant to
    /// the OpenAI API, not to the ChatGPT backend. Only the main proxy pipeline sets it.
    pub siwc: Option<crate::siwc::Route>,
}

/// Headers never copied from the client to an upstream.
const HOP: &[&str] = &[
    "host",
    "authorization",
    "x-api-key",
    "x-goog-api-key",
    "content-length",
    "connection",
    "accept-encoding",
    "transfer-encoding",
    "cookie",
    "upgrade",
    "te",
    "keep-alive",
    "proxy-authorization",
    "proxy-authenticate",
    "proxy-connection",
    "trailer",
    "via",
    "set-cookie",
    "www-authenticate",
    "x-fusebox-usage-request",
    "x-fusebox-usage-client",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "forwarded",
    "origin",
    "referer",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-extensions",
    "sec-websocket-protocol",
];

/// Whether a client header may be copied upstream. Fusebox's own headers (session ids,
/// the client scope, usage tags) are for Fusebox alone, whatever their spelling.
/// Where a client is (forwarding headers, the Tailscale user) is not the provider's business.
fn forwardable(name: &str) -> bool {
    !HOP.contains(&name)
        && !name.starts_with("x-fusebox-")
        && !name.starts_with("x-cliproxy-")
        && !name.starts_with("tailscale-")
        && !name.starts_with("x-forwarded-")
        && !name.starts_with("x-real-")
        && !name.starts_with("x-auth-")
        && !name.starts_with("x-authenticated-")
        && !name.starts_with("x-original-")
        && !name.starts_with("x-envoy-")
        && !name.starts_with("x-amzn-")
        && !name.starts_with("cf-")
        && !name.starts_with("sec-")
        && !name.split(['-', '_']).any(|part| {
            matches!(
                part,
                "authorization"
                    | "authentication"
                    | "auth"
                    | "apikey"
                    | "key"
                    | "token"
                    | "secret"
                    | "password"
                    | "credential"
                    | "credentials"
                    | "cookie"
                    | "internal"
                    | "private"
                    | "forwarded"
                    | "gateway"
                    | "management"
                    | "proxy"
            )
        })
}

const CODEX_RESIDENCY: &str = "x-openai-internal-codex-residency";
const CODEX_HEADERS: &[&str] = &[
    "user-agent",
    "originator",
    "version",
    "session_id",
    "session-id",
    "thread-id",
    "x-codex-turn-metadata",
    "x-codex-turn-state",
    "x-codex-beta-features",
    "x-client-request-id",
    "x-codex-window-id",
    "x-openai-internal-codex-responses-lite",
    CODEX_RESIDENCY,
];

fn safe_header(provider: Provider, name: &str) -> bool {
    axum::http::HeaderName::from_bytes(name.as_bytes()).is_ok()
        && (forwardable(name)
            || (provider == Provider::Codex
                && matches!(name, CODEX_RESIDENCY | "x-openai-internal-codex-responses-lite")))
}

fn reserved_header(name: &str) -> bool {
    matches!(
        name,
        "chatgpt-account-id"
            | "session_id"
            | "session-id"
            | "x-claude-code-session-id"
            | "user-agent"
            | "originator"
            | "version"
            | "anthropic-version"
            | "anthropic-beta"
            | "openai-beta"
            | "content-type"
            | "content-encoding"
            | "accept"
            | "x-client-request-id"
            | "x-codex-routing-hint"
            | "x-app"
    )
}

/// Extensions cannot override authentication, provider identity or transport controls.
pub fn header_extension_allowed(provider: Provider, name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    safe_header(provider, &name) && !reserved_header(&name)
}

/// Operator-supplied gateway credentials are intentional on API/custom routes.
/// Subscription identities retain the stricter provider privacy policy.
pub fn custom_header_allowed(provider: Provider, oauth: bool, name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    axum::http::HeaderName::from_bytes(name.as_bytes()).is_ok()
        && !HOP.contains(&name.as_str())
        && !name.starts_with("x-fusebox-")
        && !name.starts_with("x-cliproxy-")
        && !reserved_header(&name)
        && (!(oauth && matches!(provider, Provider::Claude | Provider::Codex)) || safe_header(provider, &name))
}

fn connection_headers(client: &HeaderMap) -> HashSet<String> {
    client
        .get_all("connection")
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .filter_map(|value| std::str::from_utf8(value).ok())
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty())
        .collect()
}

/// Validate a managed-residency constraint before routing, without reflecting caller values.
pub fn residency_requirement(headers: &HeaderMap) -> Result<Option<String>, String> {
    if headers.contains_key(CODEX_RESIDENCY) && connection_headers(headers).contains(CODEX_RESIDENCY) {
        return Err("Codex residency cannot be nominated by Connection".into());
    }
    let mut requirement: Option<String> = None;
    for value in headers.get_all(CODEX_RESIDENCY) {
        let value = value.to_str().map_err(|_| "Invalid Codex residency requirement")?;
        if value.is_empty()
            || value.len() > 64
            || value.trim() != value
            || !value.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || !value.as_bytes()[0].is_ascii_lowercase()
            || value.ends_with('-')
        {
            return Err("Invalid Codex residency requirement".into());
        }
        if requirement.as_deref().is_some_and(|existing| existing != value) {
            return Err("Conflicting Codex residency requirements".into());
        }
        requirement = Some(value.into());
    }
    Ok(requirement)
}

/// Header names a genuine client sent that Fusebox drops are recorded (names
/// only) as evidence for client-compatibility reviews: a header a new client
/// release adds would otherwise vanish silently for all production traffic.
/// Expected drops are not recorded: anything `forwardable` already excludes
/// (auth, hop-by-hop, forwarding, Fusebox's own), the transport headers
/// Fusebox sets itself, and names the client's `Connection` header nominated.
fn note_dropped(provider: Provider, recorded_as: Option<&'static str>, nominated: &HashSet<String>, name: &str) {
    let Some(recorded_as) = recorded_as else { return };
    if INSPECTING.with(std::cell::Cell::get) {
        return;
    }
    if nominated.contains(name)
        || !forwardable(name)
        || matches!(name, "content-type" | "content-encoding" | "accept")
        || (provider == Provider::Codex && name == "x-codex-routing-hint")
    {
        return;
    }
    if crate::clients::note_dropped_header(recorded_as, name) {
        tracing::info!(
            provider = provider.as_str(),
            header = name,
            "client header is not forwarded upstream; recorded for the compatibility review"
        );
    }
}

thread_local! {
    static INSPECTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the current `prepare` is an inspection's.
pub(crate) fn is_inspecting() -> bool {
    INSPECTING.with(std::cell::Cell::get)
}

/// Runs `f` (a synchronous `prepare`) for an inspection: a request that is never
/// sent is no evidence of what clients send, so dropped headers aren't recorded.
pub(crate) fn inspecting<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            INSPECTING.with(|i| i.set(self.0));
        }
    }
    let _reset = Reset(INSPECTING.with(|i| i.replace(true)));
    f()
}

fn inbound_headers(provider: Provider, cfg: Option<&Config>, client: &HeaderMap) -> Vec<(String, String)> {
    let nominated = connection_headers(client);
    let recorded_as = match provider {
        Provider::Claude if crate::clients::is_claude_code(client) => Some(crate::clients::CLAUDE_CODE),
        Provider::Codex if crate::clients::is_codex(client) => Some(crate::clients::CODEX),
        _ => None,
    };
    let extensions = cfg.and_then(|cfg| cfg.upstream_header_allowlist.get(provider.as_str()));
    client
        .iter()
        .filter_map(|(name, value)| {
            let name = name.as_str();
            let documented = match provider {
                Provider::Claude => {
                    name.starts_with("anthropic-")
                        || name.starts_with("x-claude-code-")
                        || name.starts_with("x-stainless-")
                        || matches!(name, "user-agent" | "x-app" | "x-client-request-id" | "x-request-id")
                }
                Provider::Codex => CODEX_HEADERS.contains(&name),
                _ => false,
            };
            let extended = header_extension_allowed(provider, name)
                && extensions.is_some_and(|names| names.iter().any(|n| n.eq_ignore_ascii_case(name)));
            if !nominated.contains(name)
                && safe_header(provider, name)
                && (documented || extended)
                && let Ok(value) = value.to_str()
            {
                return Some((name.to_string(), value.to_string()));
            }
            tracing::debug!(provider = provider.as_str(), header = name, "dropping upstream header");
            // A documented name dropped for its value (not UTF-8) says nothing about the allowlist.
            if !(documented || extended) {
                note_dropped(provider, recorded_as, &nominated, name);
            }
            None
        })
        .collect()
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    headers.retain(|(key, _)| !key.eq_ignore_ascii_case(name));
    headers.push((name.to_string(), value));
}

fn header(h: &HeaderMap, name: &str) -> Option<String> {
    h.get(name).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn is_claude_code(h: &HeaderMap) -> bool {
    crate::clients::is_claude_code(h)
}

/// A request-local memoization stamp. Credentials themselves are never retained
/// in a cache key or diagnostics, and token rotation invalidates prepared headers.
pub fn credential_stamp(acct: &Account) -> String {
    let (token, _, _, _) = creds(acct);
    stamp([token, crate::siwc::stamp(acct), backend_stamp(acct), acct.state.lock().identity_epoch.to_string()])
}

/// The account's base URL, provider account id and configured custom headers.
/// A header-only reload keeps the credential identity, so caches of prepared
/// requests or upstream results must include this as well.
pub fn backend_stamp(acct: &Account) -> String {
    let (_, base, _, account) = creds(acct);
    let headers = acct.headers.iter().flat_map(|(k, v)| [k.clone(), v.clone()]);
    stamp([base.unwrap_or_default(), account.unwrap_or_default()].into_iter().chain(headers))
}

fn stamp(values: impl IntoIterator<Item = String>) -> String {
    let mut hash = Sha256::new();
    for value in values {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value.as_bytes());
    }
    hex::encode(hash.finalize())
}

pub(crate) type Credentials = (String, Option<String>, bool, Option<String>);

pub(crate) fn creds(acct: &Account) -> Credentials {
    match &*acct.cred.read() {
        Credential::OAuth(o) => (
            o.access_token.clone(),
            o.base_url.as_ref().map(|b| b.trim_end_matches('/').to_string()),
            true,
            o.account_id.clone(),
        ),
        Credential::ApiKey { key, base_url } => (
            key.clone(),
            base_url.clone().filter(|b| !b.trim().is_empty()).map(|b| b.trim_end_matches('/').to_string()),
            false,
            None,
        ),
    }
}

fn push_custom(acct: &Account, client: &HeaderMap, headers: &mut Vec<(String, String)>) {
    let nominated = connection_headers(client);
    for (k, v) in &acct.headers {
        let name = k.to_ascii_lowercase();
        if !custom_header_allowed(acct.provider, acct.is_oauth(), &name)
            || nominated.contains(&name)
            || axum::http::HeaderValue::from_str(v).is_err()
        {
            tracing::debug!(provider = acct.provider.as_str(), header = name, "dropping configured upstream header");
            continue;
        }
        // A caller's residency requirement must survive account configuration.
        if name == CODEX_RESIDENCY && headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
            continue;
        }
        set_header(headers, &name, v.clone());
    }
}

/// Fields the normal native preparation can leave at their original positions
/// without inspecting or editing them. Its URL, headers and small fields still
/// follow the same provider code as materialized requests.
pub fn deferred_fields(
    provider: Provider,
    oauth: bool,
    cfg: &Config,
    headers: &HeaderMap,
    format: Format,
    body: &crate::lazy_json::LazyBody,
) -> Vec<&'static str> {
    let untouched = |key| body.raw(key).is_some();
    match (provider, format) {
        (Provider::Compat, Format::Chat) if untouched("messages") => vec!["messages"],
        (Provider::Codex, Format::Responses) => {
            let can_defer = body.raw("input").is_some_and(|input| {
                !oauth
                    || (input.starts_with('[')
                        && !body.field_has_id_key("input")
                        && !body.field_has_system_role("input")
                        && !body.field_has_cpx_value("input")
                        && !body.field_has_input_audio("input"))
            });
            if can_defer { vec!["input"] } else { Vec::new() }
        }
        (Provider::Claude, Format::Claude) if !oauth || !cfg.claude_cloak || is_claude_code(headers) => {
            let mut fields = Vec::new();
            // Keep small `system` ahead of `messages` so cache marker scans hit it first.
            if untouched("system") {
                fields.push("system");
            }
            if body.raw("messages").is_some()
                && !body.field_has_cpx_value("messages")
                && body.raw_array_all_have_content("messages")
            {
                fields.push("messages");
            }
            fields
        }
        _ => Vec::new(),
    }
}

pub fn prepare(t: &Target, body: Value) -> Prepared {
    prepare_with_credentials(t, body, None, &mut Default::default())
}

pub(crate) fn prepare_with_credentials(
    t: &Target,
    body: Value,
    credentials: Option<Credentials>,
    devin_turns: &mut crate::devin::RequestTurns,
) -> Prepared {
    use crate::accounts::Provider::*;
    let mut p = match t.acct.provider {
        Claude => return claude(t, body, credentials.unwrap_or_else(|| creds(t.acct))),
        Codex => codex(t, body, credentials.unwrap_or_else(|| creds(t.acct))),
        Gemini => gemini(t, body),
        Vertex => vertex(t, body),
        Antigravity => antigravity(t, body),
        Kimi => kimi(t, body),
        Xai | Meta => responses_api(t, body),
        Devin => crate::devin::prepare(t, body, devin_turns),
        Compat => compat(t, body),
    };
    push_custom(t.acct, t.client_headers, &mut p.headers);
    if t.siwc.is_some() && t.acct.provider == Codex {
        strip_siwc_headers(&mut p.headers);
    }
    p
}

// ---------------------------------------------------------------------- claude

fn claude(t: &Target, mut body: Value, (token, base, oauth, account_uuid): Credentials) -> Prepared {
    let anthropic = is_anthropic_base(base.as_deref());
    let base = base.unwrap_or_else(|| CLAUDE_API.into());
    let path = if t.count_tokens { "/v1/messages/count_tokens" } else { "/v1/messages" };
    let url = if oauth { format!("{base}{path}?beta=true") } else { format!("{base}{path}") };
    body["model"] = t.model.into();
    if claude_speed_downgrade(t.acct, t.cfg, t.model, &body).is_some()
        && let Some(object) = body.as_object_mut()
    {
        object.remove("speed");
    }
    strip_foreign_thinking(&mut body);
    if anthropic {
        strip_empty_text(&mut body);
    }
    crate::formats::claude::normalize_disabled_thinking(&mut body, t.model);

    let uncloaked = !oauth || !t.cfg.claude_cloak;
    if !t.passthrough && t.cache_defaults && uncloaked && !t.count_tokens && !crate::cache::has_markers(&body) {
        body["cache_control"] = json!({"type":"ephemeral"});
    }
    let native_cc = t.passthrough && is_claude_code(t.client_headers);
    if !native_cc && !t.count_tokens {
        // A relayed or reshaped history must not fail the whole request on a
        // thinking-prefix mismatch. Native Claude Code manages its own history.
        let signed = messages_have_signed_thinking(&body["messages"]);
        bind_preserved_thinking(&mut body, t.model, signed);
    }
    let mut headers = inbound_headers(Provider::Claude, Some(t.cfg), t.client_headers);

    if !native_cc && oauth && t.cfg.claude_cloak {
        // A generated Node/Claude Code profile must not retain another SDK's
        // async/runtime/helper headers. Operator extensions are explicit.
        let extensions = t.cfg.upstream_header_allowlist.get(Provider::Claude.as_str());
        headers.retain(|(name, _)| {
            name == "anthropic-beta"
                || (header_extension_allowed(Provider::Claude, name)
                    && extensions.is_some_and(|names| names.iter().any(|n| n.eq_ignore_ascii_case(name))))
        });
        if t.count_tokens {
            // Token counting is not a Messages call: Claude Code sends it a minimal
            // beta set, no billing or identity prompt and no request timeout.
            for beta in CC_COUNT_TOKENS_BETAS {
                ensure_claude_beta(&mut headers, beta);
            }
            relocate_count_tokens_system(&mut body);
        } else {
            let mut cc = vec![
                "claude-code-20250219",
                "oauth-2025-04-20",
                "interleaved-thinking-2025-05-14",
                "context-management-2025-06-27",
                "prompt-caching-scope-2026-01-05",
            ];
            if body["output_config"]["effort"].is_string() && !has_claude_beta_family(&headers, "effort-") {
                cc.push("effort-2025-11-24");
            }
            if body["output_config"]["format"].is_object() {
                cc.push("structured-outputs-2025-12-15");
            }
            for beta in cc {
                ensure_claude_beta(&mut headers, beta);
            }
            cloak_body(&mut body, false, t.cache_defaults);
        }
        // The newest Claude Code release known, with the runtime headers the user's
        // own installation sends (see `clients`).
        let (user_agent, profile) = crate::clients::claude_identity();
        let learned = |name: &str| profile.iter().find(|(n, _)| *n == name).map(|(_, v)| v.clone()).unwrap_or_default();
        for (name, value) in [
            ("anthropic-version", "2023-06-01".to_string()),
            ("anthropic-dangerous-direct-browser-access", "true".to_string()),
            ("x-app", "cli".to_string()),
            ("user-agent", user_agent),
            ("x-stainless-lang", "js".to_string()),
            ("x-stainless-package-version", learned("x-stainless-package-version")),
            ("x-stainless-os", learned("x-stainless-os")),
            ("x-stainless-arch", learned("x-stainless-arch")),
            ("x-stainless-runtime", "node".to_string()),
            ("x-stainless-runtime-version", learned("x-stainless-runtime-version")),
            ("x-stainless-retry-count", "0".to_string()),
            ("x-stainless-timeout", "600".to_string()),
        ] {
            if t.count_tokens && name == "x-stainless-timeout" {
                continue;
            }
            set_header(&mut headers, name, value);
        }
    } else if !native_cc && body["output_config"]["effort"].is_string() && !has_claude_beta_family(&headers, "effort-")
    {
        ensure_claude_beta(&mut headers, "effort-2025-11-24");
    }
    if body["thinking"].get("block_binding").is_some() {
        // Anthropic refuses `thinking.block_binding` without its beta.
        ensure_claude_beta(&mut headers, CLAUDE_THINKING_BINDING_BETA);
    }
    if !native_cc && !t.count_tokens && claude_has_long_cache_ttl(&body) {
        // Only a caller's own 1h breakpoint asks for it; Fusebox never lengthens caching.
        ensure_claude_beta(&mut headers, CLAUDE_EXTENDED_CACHE_TTL_BETA);
    }
    if !headers.iter().any(|(name, _)| name == "anthropic-version") {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    if !headers.iter().any(|(name, _)| name == "user-agent") {
        headers.push(("user-agent".into(), format!("Fusebox/{}", env!("CARGO_PKG_VERSION"))));
    }
    // Include configured runtime headers in the device identity.
    push_custom(t.acct, t.client_headers, &mut headers);
    if crate::formats::claude::is_claude_5_6(&t.model.to_ascii_lowercase()) {
        // Anthropic's migration guide removes the Fast beta as well as speed.
        headers.retain_mut(|(name, value)| {
            if name != "anthropic-beta" || !value.contains("fast-mode-2026-02-01") {
                return true;
            }
            *value =
                value.split(',').filter(|flag| flag.trim() != "fast-mode-2026-02-01").collect::<Vec<_>>().join(",");
            !value.trim().is_empty()
        });
    }
    if oauth {
        ensure_claude_beta(&mut headers, "oauth-2025-04-20");
        let session = t.provider_session.map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        set_header(&mut headers, "x-claude-code-session-id", session.clone());
        if !t.count_tokens {
            // Caller identity belongs to a different credential/account until rebound.
            // Preserve other metadata, but never retain unvalidated compound identity.
            if !body["metadata"].is_object() {
                body["metadata"] = json!({});
            }
            body["metadata"]["user_id"] = json!({
                "device_id": claude_device_id(&t.acct.device_id, &headers),
                "account_uuid": account_uuid.unwrap_or_default(),
                "session_id": session,
            })
            .to_string()
            .into();
        }
        headers.push(("authorization".into(), format!("Bearer {token}")));
    } else {
        headers.push(("x-api-key".into(), token));
    }
    if t.count_tokens
        && let Some(object) = body.as_object_mut()
    {
        object.remove("metadata");
    }
    if !headers.iter().any(|(name, value)| name == "x-client-request-id" && !value.trim().is_empty()) {
        set_header(&mut headers, "x-client-request-id", uuid::Uuid::new_v4().to_string());
    }
    headers.retain(|(k, _)| k != "content-type" && k != "accept");
    headers.push(("content-type".into(), "application/json".into()));
    headers.push(("accept".into(), if t.stream { "text/event-stream" } else { "application/json" }.into()));
    Prepared { url, headers, body, raw: None, tool_restore: None }
}

/// Why Claude fast mode (`speed: "fast"`) comes off a request to this account, if it does;
/// the request then goes at standard speed. A subscription bills fast mode to usage
/// credits only, and without them Anthropic refuses it with a 429 that reads like a spent
/// account, so subscriptions get it only with `claude-subscription-fast-mode`. Only
/// Fable 5.2, Mythos 5.2, Opus 5.5 and Opus 5 have fast mode. Other models
/// refuse the field. The `fast-mode` beta flag stays, as on Claude Code's own
/// standard-speed retries.
pub fn claude_speed_downgrade(acct: &Account, cfg: &Config, model: &str, body: &Value) -> Option<&'static str> {
    if body.get("speed").and_then(Value::as_str) != Some("fast") {
        return None;
    }
    if !claude_fast_model(model, chrono::Utc::now()) {
        return Some("speed_fast_unsupported_model");
    }
    (acct.is_oauth() && !cfg.claude_subscription_fast_mode).then_some("speed_fast_subscription")
}

/// Models Anthropic runs in fast mode at `now`. Opus 4.8 loses it on 2026-11-30, when the
/// API starts refusing fast requests for it. Fable and Mythos have it from 5.2 on only.
fn claude_fast_model(model: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    let model = model.to_ascii_lowercase();
    let opus_4_8_until = chrono::DateTime::from_timestamp(1_795_996_800, 0).unwrap_or_default(); // 2026-11-30 UTC
    // Opus 5.6 launched without Fast mode. Match exact versions and dated snapshots.
    let model = model.strip_suffix("[1m]").unwrap_or(&model);
    ["claude-opus-5", "claude-opus-5-5", "claude-opus-5.5", "claude-fable-5-2", "claude-mythos-5-2"]
        .iter()
        .any(|prefix| crate::formats::claude::exact_or_dated(model, prefix))
        || (model.starts_with("claude-opus-4-8") && now < opus_4_8_until)
}

/// The betas Claude Code sends to `count_tokens`.
const CC_COUNT_TOKENS_BETAS: [&str; 5] = [
    "claude-code-20250219",
    "oauth-2025-04-20",
    "interleaved-thinking-2025-05-14",
    "context-management-2025-06-27",
    "token-counting-2024-11-01",
];
pub(crate) const CLAUDE_THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
pub(crate) const CLAUDE_EXTENDED_CACHE_TTL_BETA: &str = "extended-cache-ttl-2025-04-11";

/// One stable device per account and outgoing runtime profile.
fn claude_device_id(base: &str, headers: &[(String, String)]) -> String {
    let get = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    let os = stainless_os(get("x-stainless-os").unwrap_or("MacOS"));
    let arch = stainless_arch(get("x-stainless-arch").unwrap_or("arm64"));
    if os == "macos" && arch == "arm64" {
        return base.to_owned();
    }
    hex::encode(Sha256::digest(format!("{base}\0{os}\0{arch}").as_bytes()))
}

fn stainless_os(os: &str) -> String {
    let os = os.trim().to_ascii_lowercase();
    match os.as_str() {
        "macos" | "darwin" | "mac os" | "mac os x" | "osx" | "mac" => "macos".into(),
        _ => os,
    }
}

fn stainless_arch(arch: &str) -> String {
    let arch = arch.trim().to_ascii_lowercase();
    match arch.as_str() {
        "arm64" | "aarch64" => "arm64".into(),
        "x64" | "x86_64" | "amd64" => "x64".into(),
        _ => arch,
    }
}

/// Models whose signed thinking blocks Anthropic binds to the conversation prefix they
/// were made under (Opus and Sonnet 5.5 and 5.6, Haiku 5.5, Fable 5.1 and 5.2; not Mythos 5.1).
pub(crate) fn claude_preserved_thinking_model(model: &str) -> bool {
    let model = model.to_ascii_lowercase().replace('.', "-");
    let version = |family: &str| {
        model.match_indices(family).any(|(at, _)| {
            !model[at + family.len()..].starts_with(|c: char| c.is_ascii_digit())
                && (at == 0 || !model[..at].ends_with(|c: char| c.is_ascii_alphanumeric()))
        })
    };
    crate::formats::claude::is_claude_5_6(&model)
        || ["opus-5-5", "sonnet-5-5", "haiku-5-5", "fable-5-1", "fable-5-2"].iter().any(|family| version(family))
}

/// Haiku and Sonnet 5.5 take `block_binding` with adaptive thinking only; the others
/// with manual (`enabled`) thinking too.
fn thinking_accepts_block_binding(model: &str, kind: &str) -> bool {
    match kind.trim().to_ascii_lowercase().as_str() {
        "adaptive" => true,
        "enabled" => {
            let model = model.to_ascii_lowercase().replace('.', "-");
            !model.contains("haiku-5-5") && !model.contains("sonnet-5-5")
        }
        _ => false,
    }
}

/// A replayed thinking block with a signature, or a redacted one with data: history
/// Anthropic checks against the prefix it was made under.
pub(crate) fn messages_have_signed_thinking(messages: &Value) -> bool {
    messages.as_array().into_iter().flatten().any(|message| {
        message["content"].as_array().into_iter().flatten().any(|block| match block["type"].as_str() {
            Some("thinking") => block["signature"].as_str().is_some_and(|s| !s.trim().is_empty()),
            Some("redacted_thinking") => block["data"].as_str().is_some_and(|s| !s.trim().is_empty()),
            _ => false,
        })
    })
}

/// The raw-JSON form of [`messages_have_signed_thinking`] for a field left unparsed. It
/// may say yes for a structural match inside tool input, which only adds a harmless
/// `drop_block`; it never says no for real signed thinking.
pub(crate) fn raw_messages_may_have_signed_thinking(raw: &str) -> bool {
    raw.contains("\"type\":\"redacted_thinking\"")
        || raw.match_indices("\"signature\":\"").any(|(at, needle)| !raw[at + needle.len()..].starts_with('"'))
}

/// On a preserved-thinking model, a request that replays signed thinking asks Anthropic
/// to drop blocks whose prefix no longer matches (`drop_block`) instead of refusing the
/// whole request. An omitted `thinking` runs adaptive thinking on these models, so it is
/// spelled out; disabled or between-tools thinking and a caller's own `block_binding`
/// stay as they are, as does a forced tool choice. Returns whether it changed the body.
pub(crate) fn bind_preserved_thinking(body: &mut Value, model: &str, signed: bool) -> bool {
    if !signed || !claude_preserved_thinking_model(model) || !body.is_object() {
        return false;
    }
    if matches!(body["tool_choice"]["type"].as_str(), Some("any" | "tool")) {
        return false;
    }
    match body.get("thinking") {
        None | Some(Value::Null) => body["thinking"] = json!({"type": "adaptive"}),
        Some(thinking) => {
            let kind = thinking["type"].as_str().unwrap_or_default();
            if !thinking.is_object()
                || thinking.get("block_binding").is_some()
                || !thinking_accepts_block_binding(model, kind)
            {
                return false;
            }
        }
    }
    body["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
    true
}

/// Whether the caller marked a 1h cache breakpoint anywhere Anthropic reads one: the
/// top level, tools, system blocks, or message blocks (tool results included).
fn claude_has_long_cache_ttl(body: &Value) -> bool {
    fn blocks(value: &Value) -> bool {
        match value {
            Value::Array(items) => items.iter().any(blocks),
            Value::Object(block) => {
                block.get("cache_control").is_some_and(|c| c["ttl"] == "1h") || block.get("content").is_some_and(blocks)
            }
            _ => false,
        }
    }
    body["cache_control"]["ttl"] == "1h"
        || blocks(&body["tools"])
        || blocks(&body["system"])
        || body["messages"].as_array().into_iter().flatten().any(|message| blocks(&message["content"]))
}

/// The raw-JSON form of [`claude_has_long_cache_ttl`] for fields left unparsed.
pub(crate) fn raw_has_long_cache_ttl(raw: &str) -> bool {
    raw.contains("\"ttl\":\"1h\"")
}

/// Keep native beta formatting and unknown provider flags; append only missing requirements.
fn has_claude_beta_family(headers: &[(String, String)], prefix: &str) -> bool {
    headers
        .iter()
        .filter(|(name, _)| name == "anthropic-beta")
        .any(|(_, value)| value.split(',').any(|flag| flag.trim().starts_with(prefix)))
}

pub(crate) fn ensure_claude_beta(headers: &mut Vec<(String, String)>, beta: &str) {
    if headers
        .iter()
        .filter(|(name, _)| name == "anthropic-beta")
        .any(|(_, value)| value.split(',').any(|flag| flag.trim() == beta))
    {
        return;
    }
    if let Some((_, value)) = headers.iter_mut().find(|(name, _)| name == "anthropic-beta") {
        if !value.is_empty() {
            value.push(',');
        }
        value.push_str(beta);
    } else {
        headers.push(("anthropic-beta".into(), beta.into()));
    }
}

/// Thinking blocks that carried another provider's reasoning through a Claude
/// client would fail Anthropic's signature check.
fn strip_foreign_thinking(body: &mut Value) {
    for m in body["messages"].as_array_mut().into_iter().flatten() {
        if let Some(blocks) = m["content"].as_array_mut() {
            blocks.retain(|b| {
                !(b["type"] == "thinking" && b["signature"].as_str().is_some_and(|s| s.starts_with("cpx-")))
            });
        }
    }
}

/// Whether a Claude account's base URL (`None`: the default) is Anthropic's own API, not a gateway.
pub(crate) fn is_anthropic_base(base: Option<&str>) -> bool {
    match base.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(url) => {
            crate::proxy::is_official_claude_messages_url(&format!("{}/v1/messages", url.trim_end_matches('/')))
        }
    }
}

/// Anthropic refuses a whole request over one zero-length text block, which an interrupted
/// answer can leave in a client's history. Those blocks go, and so does an assistant turn
/// that held nothing else. Whitespace is text, and what other blocks hold (tool input,
/// tool results) is the client's own.
fn strip_empty_text(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else { return };
    messages.retain_mut(|message| {
        let assistant = message["role"] == "assistant";
        let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else { return true };
        let before = blocks.len();
        blocks.retain(|block| !(block["type"] == "text" && block["text"] == ""));
        !(assistant && blocks.is_empty() && before > 0)
    });
}

/// The raw-JSON test for an empty text block in an unparsed `messages` field. An empty
/// `text` inside a tool's input matches too; that only costs the parse.
pub(crate) fn raw_may_have_empty_text(raw: &str) -> bool {
    raw.contains(r#""text":"""#)
}

/// The advisor `tool_use_id` a Claude content block carries, if it is advisor state:
/// an advisor server tool call, its result, or a tool result holding a redacted one.
pub(crate) fn advisor_block_id(block: &Value) -> Option<&str> {
    let id = match block["type"].as_str()? {
        "server_tool_use" if block["name"] == "advisor" => block["id"].as_str(),
        "advisor_tool_result" | "advisor_redacted_result" => block["tool_use_id"].as_str(),
        "tool_result" if holds_redacted_advisor(&block["content"]) => block["tool_use_id"].as_str(),
        _ => None,
    }?;
    Some(id.trim()).filter(|id| !id.is_empty())
}

fn holds_redacted_advisor(content: &Value) -> bool {
    match content {
        Value::Object(_) => content["type"] == "advisor_redacted_result",
        Value::Array(items) => items.iter().any(|item| item["type"] == "advisor_redacted_result"),
        _ => false,
    }
}

/// The raw-JSON test for advisor state in an unparsed `messages` field.
pub(crate) fn raw_may_have_advisor_blocks(raw: &str) -> bool {
    raw.contains("\"advisor_") || raw.contains("\"name\":\"advisor\"")
}

/// What [`strip_foreign_advisor_blocks`] did.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct AdvisorStrip {
    /// Advisor blocks removed or emptied.
    pub(crate) stripped: usize,
    /// Advisor ids no account is known to own; the account that accepts the request owns them.
    pub(crate) unknown: Vec<String>,
}

/// Advisor blocks are encrypted for the account that made them; another account
/// refuses the request. Before a conversation goes to `account`, this removes advisor
/// calls and results `owner` says another account made, including redacted results
/// nested in a tool result. A message left empty goes, and the messages around it
/// merge when they then share a role.
pub(crate) fn strip_foreign_advisor_blocks(
    body: &mut Value,
    account: &str,
    owner: impl Fn(&str) -> Option<String>,
) -> AdvisorStrip {
    let mut result = AdvisorStrip::default();
    let Some(messages) = body["messages"].as_array_mut() else { return result };
    let has_advisor = |message: &Value| match &message["content"] {
        Value::Array(blocks) => blocks.iter().any(|block| advisor_block_id(block).is_some()),
        content @ Value::Object(_) => advisor_block_id(content).is_some(),
        _ => false,
    };
    if !messages.iter().any(has_advisor) {
        return result;
    }
    let ordinary: HashSet<String> = messages
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "tool_use")
        .filter_map(|block| block["id"].as_str().map(|id| id.trim().to_string()))
        .collect();
    let mut owners: HashMap<String, Option<String>> = HashMap::new();
    let mut foreign = |id: &str, unknown: &mut Vec<String>| {
        let recorded = owners.entry(id.to_string()).or_insert_with(|| owner(id));
        match recorded {
            Some(recorded) => recorded != account,
            None => {
                if !unknown.iter().any(|known| known == id) {
                    unknown.push(id.to_string());
                }
                false
            }
        }
    };
    let mut kept: Vec<Value> = Vec::with_capacity(messages.len());
    // Whether a message was dropped since the last one kept.
    let mut gap = false;
    for mut message in messages.drain(..) {
        let mut drop = false;
        match message.get_mut("content") {
            Some(Value::Array(blocks)) => {
                let before = blocks.len();
                blocks.retain_mut(|block| {
                    match block["type"].as_str() {
                        Some("server_tool_use" | "advisor_tool_result" | "advisor_redacted_result") => {
                            let Some(id) = advisor_block_id(block).map(str::to_string) else { return true };
                            if foreign(&id, &mut result.unknown) {
                                result.stripped += 1;
                                return false;
                            }
                        }
                        Some("tool_result") => {
                            let Some(id) = advisor_block_id(block).map(str::to_string) else { return true };
                            if !foreign(&id, &mut result.unknown) {
                                return true;
                            }
                            let paired = ordinary.contains(&id);
                            match &mut block["content"] {
                                Value::Array(items) if paired => {
                                    let had = items.len();
                                    items.retain(|item| item["type"] != "advisor_redacted_result");
                                    result.stripped += had - items.len();
                                    if items.is_empty() {
                                        block["content"] = "".into();
                                    }
                                }
                                Value::Object(_) if paired => {
                                    block["content"] = "".into();
                                    result.stripped += 1;
                                }
                                _ => {
                                    // Its advisor call goes in this same pass: no dangling result.
                                    result.stripped += 1;
                                    return false;
                                }
                            }
                        }
                        _ => {}
                    }
                    true
                });
                drop = before > 0 && blocks.is_empty();
            }
            Some(content @ Value::Object(_)) => {
                if let Some(id) = advisor_block_id(content).map(str::to_string)
                    && foreign(&id, &mut result.unknown)
                {
                    result.stripped += 1;
                    drop = true;
                }
            }
            _ => {}
        }
        if drop {
            gap = true;
            continue;
        }
        match kept.last_mut() {
            Some(previous) if gap && previous["role"] == message["role"] => merge_content(previous, message),
            _ => kept.push(message),
        }
        gap = false;
    }
    *messages = kept;
    result
}

/// Appends `next`'s content to `message`'s, both as block lists.
fn merge_content(message: &mut Value, next: Value) {
    let blocks = |content: Value| match content {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        Value::Array(blocks) => blocks,
        Value::Null => vec![],
        other => vec![other],
    };
    let mut merged = blocks(message["content"].take());
    merged.extend(blocks(next["content"].clone()));
    message["content"] = Value::Array(merged);
}

/// JavaScript-compatible 3-char build fingerprint Claude Code puts in its billing header.
fn cc_fingerprint(message: &str) -> String {
    // JavaScript indexes UTF-16 code units, including individual surrogates.
    // Only these three positions matter, regardless of the prompt's length.
    let mut units = message.encode_utf16();
    let sampled = [units.nth(4), units.nth(2), units.nth(12)].map(|unit| unit.unwrap_or(b'0' as u16));
    let version = crate::clients::version(crate::clients::CLAUDE_CODE);
    let input = format!("{CC_FINGERPRINT_SALT}{}{version}", String::from_utf16_lossy(&sampled));
    hex::encode(Sha256::digest(input.as_bytes()))[..3].to_string()
}

fn first_user_text(body: &Value) -> (Option<usize>, &str) {
    let Some(msgs) = body["messages"].as_array() else { return (None, "") };
    let Some(idx) = msgs.iter().position(|m| m["role"] == "user") else { return (None, "") };
    let text = match &msgs[idx]["content"] {
        Value::String(s) => s.as_str(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .find(|t| !t.starts_with("<system-reminder>"))
            .unwrap_or_default(),
        _ => "",
    };
    (Some(idx), text)
}

/// Makes a third-party request look like Claude Code: Claude Code system
/// prompt on top and caller instructions moved into the first user turn.
/// Account/session identity is bound separately for native and cloaked requests alike.
fn cloak_body(body: &mut Value, count_tokens: bool, cache_defaults: bool) {
    let configured_cache = !cache_defaults || crate::cache::has_claude_controls(body);
    let original: Vec<Value> = match body["system"].take() {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(blocks) => blocks,
        _ => vec![],
    };
    let caller = caller_reminders(&original);

    let (first_user, text) = first_user_text(body);
    let billing = format!(
        "x-anthropic-billing-header: cc_version={}.{}; cc_entrypoint=cli;",
        crate::clients::version(crate::clients::CLAUDE_CODE),
        cc_fingerprint(text)
    );
    body["system"] = json!([
        { "type": "text", "text": billing },
        { "type": "text", "text": CC_IDENTITY }
    ]);
    for block in &original {
        let text = block["text"].as_str().unwrap_or_default();
        let index = if text == CC_IDENTITY {
            Some(1)
        } else if text.starts_with("x-anthropic-billing-header") {
            Some(0)
        } else {
            None
        };
        if let Some(index) = index
            && !block["cache_control"].is_null()
        {
            body["system"][index]["cache_control"] = block["cache_control"].clone();
        }
    }
    // An extra 5m breakpoint could exceed Anthropic's four-breakpoint limit or
    // precede the caller's 1h breakpoint. Respect explicit and automatic caching.
    // Without any, cache the shared tools and system prompt, and let automatic caching
    // follow the growing conversation (which now holds the caller's instructions too).
    if !configured_cache {
        body["system"][1]["cache_control"] = json!({"type": "ephemeral"});
        if !count_tokens {
            body["cache_control"] = json!({"type": "ephemeral"});
        }
    }

    if let Some(idx) = first_user.filter(|_| !caller.is_empty()) {
        let has_long_cache = caller.iter().any(|b| b["cache_control"]["ttl"] == "1h");
        let short_cache = |block: &Value| !block["cache_control"].is_null() && block["cache_control"]["ttl"] != "1h";
        let earlier_short_cache = body["system"].as_array().unwrap().iter().any(short_cache)
            || body["messages"].as_array().unwrap()[..idx]
                .iter()
                .any(|message| message["content"].as_array().into_iter().flatten().any(short_cache));
        let content = &mut body["messages"][idx]["content"];
        let mut blocks = match content.take() {
            Value::String(s) => vec![json!({ "type": "text", "text": s })],
            Value::Array(a) => a,
            _ => vec![],
        };
        let at = blocks.iter().take_while(|b| b["type"] == "tool_result").count();
        let ttl_conflict = has_long_cache && (earlier_short_cache || blocks[..at].iter().any(short_cache));
        if ttl_conflict {
            // Keep the original system-cache order before any earlier assistant
            // or leading tool-result block with a shorter cache lifetime.
            body["system"] = cloaked_system_in_original_order(&original, &body["system"], caller);
        } else {
            blocks.splice(at..at, caller);
        }
        body["messages"][idx]["content"] = Value::Array(blocks);
    } else if first_user.is_none() {
        body["system"] = cloaked_system_in_original_order(&original, &body["system"], caller);
    }
    normalize_claude_cache_scope(body);
}

/// Anthropic requires `cache_control.scope: "global"` only when every earlier breakpoint
/// in evaluation order (`tools` -> `system` -> `messages` -> top-level) is also global.
/// Cloaking adds an unscoped breakpoint on the identity block and relocates caller system
/// blocks after it, so any later `scope: "global"` would fail with HTTP 400. Drop `scope`
/// from later global blocks while leaving valid global-first prefixes intact.
fn normalize_claude_cache_scope(body: &mut Value) {
    fn visit_cc(block: &mut Value, seen_narrower: &mut bool) {
        if let Some(cc) = block.get_mut("cache_control").and_then(Value::as_object_mut)
            && cc.get("type").is_some_and(Value::is_string)
        {
            if cc.get("scope").and_then(Value::as_str) != Some("global") {
                *seen_narrower = true;
            } else if *seen_narrower {
                cc.remove("scope");
            }
        }
    }
    fn visit_block(block: &mut Value, seen_narrower: &mut bool) {
        // In Anthropic's prompt order, nested `tool_result.content[*]` precedes the outer
        // `tool_result.cache_control` breakpoint, so recurse before checking the parent.
        if let Some(nested) = block.get_mut("content").and_then(Value::as_array_mut) {
            for child in nested {
                visit_block(child, seen_narrower);
            }
        }
        visit_cc(block, seen_narrower);
    }
    let mut seen_narrower = false;
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            visit_block(tool, &mut seen_narrower);
        }
    }
    if let Some(system) = body.get_mut("system").and_then(Value::as_array_mut) {
        for block in system {
            visit_block(block, &mut seen_narrower);
        }
    }
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
                for block in content {
                    visit_block(block, &mut seen_narrower);
                }
            }
        }
    }
    visit_cc(body, &mut seen_narrower);
}

/// The caller's own system blocks as `<system-reminder>` text blocks: without Claude
/// Code's identity or billing line, empty text, or non-text blocks.
fn caller_reminders(original: &[Value]) -> Vec<Value> {
    original
        .iter()
        .filter_map(|block| {
            let text = block["text"].as_str()?;
            if text.trim().is_empty() || text == CC_IDENTITY || text.starts_with("x-anthropic-billing-header") {
                return None;
            }
            let mut reminder =
                json!({"type": "text", "text": format!("<system-reminder>\n{}\n</system-reminder>", text.trim_end())});
            if !block["cache_control"].is_null() {
                reminder["cache_control"] = block["cache_control"].clone();
            }
            Some(reminder)
        })
        .collect()
}

/// A generated `count_tokens` request carries no billing or identity prompt: the
/// caller's system text moves into the first user turn as reminders, as on Messages,
/// and stays the system prompt when there is no user turn.
fn relocate_count_tokens_system(body: &mut Value) {
    let Some(object) = body.as_object_mut() else { return };
    let original: Vec<Value> = match object.remove("system") {
        Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
        Some(Value::Array(blocks)) => blocks,
        _ => vec![],
    };
    let caller = caller_reminders(&original);
    if caller.is_empty() {
        return;
    }
    match first_user_text(body).0 {
        Some(idx) => {
            let content = &mut body["messages"][idx]["content"];
            let mut blocks = match content.take() {
                Value::String(s) => vec![json!({ "type": "text", "text": s })],
                Value::Array(a) => a,
                _ => vec![],
            };
            let at = blocks.iter().take_while(|b| b["type"] == "tool_result").count();
            blocks.splice(at..at, caller);
            *content = Value::Array(blocks);
        }
        None => {
            let kept: Vec<Value> = original
                .into_iter()
                .filter(|block| {
                    let text = block["text"].as_str().unwrap_or_default();
                    !text.trim().is_empty() && text != CC_IDENTITY && !text.starts_with("x-anthropic-billing-header")
                })
                .collect();
            body["system"] = Value::Array(kept);
        }
    }
    normalize_claude_cache_scope(body);
}

fn cloaked_system_in_original_order(original: &[Value], identity: &Value, caller: Vec<Value>) -> Value {
    let mut system = Vec::new();
    for index in 0..2 {
        let present = original.iter().any(|block| {
            let text = block["text"].as_str().unwrap_or_default();
            if index == 0 { text.starts_with("x-anthropic-billing-header") } else { text == CC_IDENTITY }
        });
        if !present {
            system.push(identity[index].clone());
        }
    }
    let mut reminders = caller.into_iter();
    for block in original {
        let text = block["text"].as_str().unwrap_or_default();
        if text == CC_IDENTITY {
            system.push(identity[1].clone());
        } else if text.starts_with("x-anthropic-billing-header") {
            system.push(identity[0].clone());
        } else if !text.trim().is_empty()
            && let Some(reminder) = reminders.next()
        {
            system.push(reminder);
        }
    }
    Value::Array(system)
}

// ----------------------------------------------------------------------- codex

/// Fields the ChatGPT Codex backend rejects (`generate` is fine on websockets).
const CODEX_STRIP: &[&str] = &[
    "max_output_tokens",
    "max_completion_tokens",
    "temperature",
    "top_p",
    "safety_identifier",
    "prompt_cache_retention",
    "generate",
    "user",
    "truncation",
    "background",
];

/// `websocket`: the request is a native websocket turn, which keeps `previous_response_id`
/// and `generate` (Codex warms a connection up with `generate: false`).
pub fn sanitize_codex_body(body: &mut Value, model: &str, websocket: bool) {
    body["model"] = model.into();
    body["store"] = false.into();
    if let Some(o) = body.as_object_mut() {
        for k in CODEX_STRIP.iter().filter(|k| !(websocket && **k == "generate")) {
            o.remove(*k);
        }
        // Native Codex requests use this summary-delivery control on both transports.
        // Chat Completions stream options such as include_usage are unsupported here.
        if let Some(options) = o.get_mut("stream_options") {
            if let Some(options) = options.as_object_mut() {
                options.retain(|name, _| name == "reasoning_summary_delivery");
            }
            if !options.is_object() || options.as_object().is_some_and(|options| options.is_empty()) {
                o.remove("stream_options");
            }
        }
        // The ChatGPT backend only takes a list ("Input must be a list").
        // Only a string is read: the (possibly very large) input array is never copied.
        if let Some(text) = o.get("input").and_then(Value::as_str).map(str::to_owned) {
            o.insert(
                "input".into(),
                json!([{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] }]),
            );
        }
        // Codex 0.162 sends base instructions as developer input, on HTTP and websockets.
        if let Some(Value::String(text)) = o.remove("instructions")
            && !text.is_empty()
        {
            let input = o.entry("input").or_insert_with(|| json!([]));
            if input.is_null() {
                *input = json!([]);
            }
            if let Some(items) = input.as_array_mut() {
                items.insert(
                    0,
                    json!({ "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": text }] }),
                );
            }
        }
        if !websocket {
            o.remove("previous_response_id");
        }
        if let Some(Value::Array(items)) = o.get_mut("input") {
            // Reasoning tunnelled from another provider can't be decrypted by OpenAI.
            items.retain(|it| {
                !(it["type"] == "reasoning" && it["encrypted_content"].as_str().is_some_and(|e| e.starts_with("cpx-")))
            });
            // Item ids reference server-side state that store=false never kept.
            for it in items.iter_mut() {
                // ChatGPT plan usage accepts developer instructions, not system
                // message items. Normalize here for HTTP and WebSocket callers,
                // retaining message endings and per-block cache metadata.
                if it["role"] == "system" && matches!(it["type"].as_str(), None | Some("message")) {
                    it["role"] = "developer".into();
                }
                if let Some(io) = it.as_object_mut()
                    && io.get("type").and_then(Value::as_str) != Some("item_reference")
                {
                    io.remove("id");
                }
            }
        }
    }
}

/// Codex 0.162 sends routing fields first; other keys keep their order after these.
const CODEX_FIELD_ORDER: &[&str] = &[
    "type",
    "model",
    "stream",
    "service_tier",
    "previous_response_id",
    "input",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "store",
    "stream_options",
    "include",
    "prompt_cache_key",
    "prompt_cache_options",
    "text",
    "generate",
    "client_metadata",
    "access_programs",
];

/// Puts a Codex request body's fields in the order Codex itself writes them.
pub fn order_codex_body(body: &mut Value) {
    let Some(o) = body.as_object_mut() else { return };
    let mut rest = std::mem::take(o);
    for k in CODEX_FIELD_ORDER {
        if let Some(v) = rest.remove(*k) {
            o.insert((*k).to_string(), v);
        }
    }
    o.extend(rest);
}

#[cfg(test)]
pub fn codex_headers(client: &HeaderMap, token: &str, account_id: Option<&str>, oauth: bool) -> Vec<(String, String)> {
    codex_headers_with_config(client, token, account_id, oauth, None)
}

fn codex_headers_with_config(
    client: &HeaderMap,
    token: &str,
    account_id: Option<&str>,
    oauth: bool,
    cfg: Option<&Config>,
) -> Vec<(String, String)> {
    let mut h = inbound_headers(Provider::Codex, cfg, client);
    set_header(&mut h, "authorization", format!("Bearer {token}"));
    if oauth {
        let generated_version = crate::clients::codex_version();
        let generated_agent = CODEX_USER_AGENT.replace(CODEX_VERSION, &generated_version);
        // Recognition chooses the client profile, never the forwarding policy.
        let nominated = connection_headers(client);
        let native = crate::clients::is_codex(client)
            && !["user-agent", "originator", "version"].iter().any(|name| nominated.contains(*name));
        if !native {
            set_header(&mut h, "version", generated_version);
            set_header(&mut h, "user-agent", generated_agent);
            set_header(&mut h, "originator", CODEX_ORIGINATOR.into());
        } else {
            // Connection-nominated profile fields must not be copied back in.
            for (name, value) in [
                ("version", crate::clients::native_codex_version(client).unwrap_or(generated_version)),
                ("user-agent", generated_agent),
                ("originator", CODEX_ORIGINATOR.into()),
            ] {
                if !h.iter().any(|(key, _)| key == name) {
                    h.push((name.into(), value));
                }
            }
        }
        if let Some(a) = account_id {
            h.push(("chatgpt-account-id".into(), a.into()));
        }
    } else {
        set_header(&mut h, "user-agent", format!("Fusebox/{}", env!("CARGO_PKG_VERSION")));
        h.retain(|(name, _)| name != "originator");
    }
    h
}

/// Replaces caller/cache-derived session identity while retaining thread/window/turn metadata.
pub fn bind_codex_session(headers: &mut Vec<(String, String)>, session: &str) {
    headers.retain(|(name, _)| !name.eq_ignore_ascii_case("session_id") && !name.eq_ignore_ascii_case("session-id"));
    headers.push(("session-id".into(), session.into()));
}

/// Builds ChatGPT Codex's `x-codex-routing-hint` header from the final upstream
/// model and optional `service_tier`, omitting it for Guardian reviewer requests
/// (`x-codex-guardian: reviewer`) to match `openai/codex`.
pub fn codex_routing_hint(client: &HeaderMap, model: &str, service_tier: Option<&str>) -> Option<String> {
    if !connection_headers(client).contains("x-codex-guardian")
        && client
            .get_all("x-codex-guardian")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|v| v.trim().eq_ignore_ascii_case("reviewer"))
    {
        return None;
    }
    let model = model.trim();
    if model.is_empty() || model.contains([';', '=']) {
        return None;
    }
    let tier = service_tier.map(str::trim).filter(|t| !t.is_empty());
    if tier.is_some_and(|t| t.contains([';', '='])) {
        return None;
    }
    let hint = match tier {
        Some(tier) => format!("model={model};tier={tier}"),
        None => format!("model={model}"),
    };
    axum::http::HeaderValue::from_str(&hint).ok()?;
    Some(hint)
}

/// Native Responses skip the translation step. Apply the same effort floor
/// after any model suffix, without adding an effort to requests that omit it.
pub fn codex_effort(body: &mut Value, model: &str) {
    if let Some(effort @ ("none" | "minimal")) = body["reasoning"]["effort"].as_str() {
        let normalized = crate::formats::responses::normalize_reasoning_effort(effort, model);
        if normalized != effort {
            body["reasoning"]["effort"] = normalized.into();
        }
    }
}

/// Only used after Codex explicitly refused replaying search history. Responses
/// Lite carries its own tool declarations in the input and must stay unchanged.
pub(crate) fn can_repair_search_replay(body: &Value) -> bool {
    let Some(input) = body["input"].as_array() else { return false };
    let declared = |tool: &Value| {
        matches!(tool["type"].as_str(), Some("web_search" | "web_search_preview" | "web_search_preview_2025_03_11"))
    };
    body.get("additional_tools").is_none()
        && !input.iter().any(|item| item["type"] == "additional_tools")
        && input.iter().any(|item| item["type"] == "web_search_call")
        && (body["tools"].is_null() || body["tools"].as_array().is_some_and(|tools| !tools.iter().any(declared)))
}

pub(crate) fn repair_search_replay(body: &mut Value) -> bool {
    if !can_repair_search_replay(body) {
        return false;
    }
    if body["tools"].is_null() {
        body["tools"] = json!([]);
    }
    let tools = body["tools"].as_array_mut().expect("checked search replay tool list");
    tools.push(json!({"type":"web_search"}));
    true
}

fn codex_const_enum(branches: &[Value]) -> Option<Value> {
    if branches.len() < 8 {
        return None;
    }
    let mut seen = HashSet::new();
    let mut values = Vec::with_capacity(branches.len());
    for branch in branches {
        let value = branch.get("const")?;
        if value.is_array()
            || value.is_object()
            || branch.as_object()?.keys().any(|k| !matches!(k.as_str(), "const" | "title" | "description"))
        {
            return None;
        }
        // Duplicate alternatives change the meaning of oneOf. Compare 1 and 1.0 alike.
        let key = value.as_f64().map_or_else(|| value.clone(), |n| json!(n));
        if !seen.insert(key) {
            return None;
        }
        values.push(value.clone());
    }
    Some(Value::Array(values))
}

fn sanitize_codex_schema(schema: &mut Value) {
    if let Some(list) = schema.as_array_mut() {
        list.iter_mut().for_each(sanitize_codex_schema);
        return;
    }
    let Some(obj) = schema.as_object_mut() else { return };
    obj.remove("uniqueItems");
    let unsupported = |s: &str| {
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' && matches!(chars.next(), Some('p' | 'P')) && chars.peek() == Some(&'{') {
                return true;
            }
        }
        false
    };
    if obj.get("pattern").and_then(Value::as_str).is_some_and(unsupported) {
        obj.remove("pattern");
    }
    for key in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
        if let Some(n) = obj.get(key)
            && n.as_i64().is_none()
            && n.as_f64().is_some_and(|v| v.abs() >= i64::MAX as f64)
        {
            obj.remove(key);
        }
    }
    if !obj.contains_key("enum") && obj.contains_key("oneOf") != obj.contains_key("anyOf") {
        let key = if obj.contains_key("oneOf") { "oneOf" } else { "anyOf" };
        if let Some(values) = obj[key].as_array().and_then(|branches| codex_const_enum(branches)) {
            obj.remove(key);
            obj.insert("enum".into(), values);
        }
    }
    // Visit schema positions only. Property names and literal defaults may themselves be keywords.
    for (key, value) in obj {
        match key.as_str() {
            "properties" | "patternProperties" | "definitions" | "$defs" | "dependentSchemas" | "dependencies" => {
                if let Some(map) = value.as_object_mut() {
                    if key == "patternProperties" {
                        map.retain(|name, _| !unsupported(name));
                    }
                    map.values_mut().for_each(sanitize_codex_schema);
                }
            }
            "items"
            | "prefixItems"
            | "additionalItems"
            | "additionalProperties"
            | "propertyNames"
            | "contains"
            | "unevaluatedItems"
            | "unevaluatedProperties"
            | "oneOf"
            | "allOf"
            | "anyOf"
            | "not"
            | "if"
            | "then"
            | "else" => sanitize_codex_schema(value),
            _ => {}
        }
    }
}

fn sanitize_translated_codex(body: &mut Value) {
    for tool in body.get_mut("tools").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(schema) = tool.get_mut("parameters") {
            sanitize_codex_schema(schema);
        }
    }
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else { return };
    // A changed id cannot authenticate encrypted reasoning. Ordinary references
    // and both halves of a tool call use the same deterministic shortening.
    items.retain(|item| {
        !(item["type"] == "reasoning"
            && item["encrypted_content"].as_str().is_some_and(|s| !s.is_empty())
            && item["id"].as_str().is_some_and(|s| s.chars().count() > 64))
    });
    for item in items {
        for field in ["id", "call_id"] {
            if let Some(id) = item[field].as_str().filter(|s| s.chars().count() > 64) {
                let prefix: String =
                    id.chars().take(47).map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
                item[field] = format!("{prefix}_{}", hex::encode(&Sha256::digest(id)[..8])).into();
            }
        }
    }
}

/// True when a Codex OAuth account targets the ChatGPT Codex backend (or a
/// loopback mock in tests), where inline `input_audio` parts must use a
/// sibling `audio_url` data URL instead of nested `input_audio: {data, format}`.
pub(crate) fn uses_chatgpt_codex_audio_url(base: Option<&str>) -> bool {
    let Some(base) = base.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let normalized = base.trim_end_matches('/').to_ascii_lowercase();
    if normalized == CODEX_BACKEND || normalized == "https://chat.openai.com/backend-api/codex" {
        return true;
    }
    url::Url::parse(base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| matches!(h.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]"))
}

pub(crate) fn account_uses_chatgpt_codex_audio_url(acct: &Account) -> bool {
    if acct.provider != Provider::Codex {
        return false;
    }
    match &*acct.cred.read() {
        crate::accounts::Credential::OAuth(o) => uses_chatgpt_codex_audio_url(o.base_url.as_deref()),
        crate::accounts::Credential::ApiKey { .. } => false,
    }
}

fn normalize_codex_input_audio_part(part: &mut Value) -> bool {
    let Some(obj) = part.as_object() else { return false };
    if obj.get("type").and_then(Value::as_str) != Some("input_audio") {
        return false;
    }
    if obj.get("audio_url").and_then(Value::as_str).is_some_and(|u| !u.trim().is_empty()) {
        return false;
    }
    let nested = obj.get("input_audio");
    let audio_data = nested
        .and_then(|v| v.get("data"))
        .and_then(Value::as_str)
        .or_else(|| obj.get("data").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(audio_data) = audio_data else { return false };
    let audio_format = [
        nested.and_then(|v| v.get("format")).and_then(Value::as_str),
        nested.and_then(|v| v.get("mime_type")).and_then(Value::as_str),
        obj.get("format").and_then(Value::as_str),
        obj.get("mime_type").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    let audio_url = if crate::ir::has_data_url_prefix(audio_data) {
        audio_data.to_string()
    } else {
        format!("data:{};base64,{audio_data}", crate::ir::Audio::mime_for_format(audio_format))
    };
    let mut rewritten = serde_json::Map::with_capacity(2);
    rewritten.insert("type".into(), "input_audio".into());
    rewritten.insert("audio_url".into(), audio_url.into());
    if let Some(bp) = obj.get("prompt_cache_breakpoint") {
        rewritten.insert("prompt_cache_breakpoint".into(), bp.clone());
    }
    *part = Value::Object(rewritten);
    true
}

fn normalize_codex_input_audio_parts(parts: &mut [Value]) -> bool {
    let mut changed = false;
    for part in parts {
        changed |= normalize_codex_input_audio_part(part);
    }
    changed
}

/// Rewrites inline `input_audio` content parts in `input[*].content[*]` (and
/// array or single-object tool outputs) into the sibling `audio_url` data URL
/// shape accepted by the ChatGPT Codex backend, preserving part order and bytes.
pub(crate) fn normalize_codex_input_audio(body: &mut Value) -> bool {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for item in items {
        if let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) {
            changed |= normalize_codex_input_audio_parts(parts);
        }
        if let Some(output) = item.get_mut("output") {
            if let Some(parts) = output.as_array_mut() {
                changed |= normalize_codex_input_audio_parts(parts);
            } else if output.is_object() {
                changed |= normalize_codex_input_audio_part(output);
            }
        }
    }
    changed
}

fn codex(t: &Target, mut body: Value, (token, base, oauth, account_id): Credentials) -> Prepared {
    if !t.passthrough {
        sanitize_translated_codex(&mut body);
    }
    if let Some(route) = t.siwc.filter(|_| oauth) {
        return codex_siwc(t, body, route);
    }
    codex_effort(&mut body, t.model);
    let normalize_audio = oauth && uses_chatgpt_codex_audio_url(base.as_deref());
    let base = base.unwrap_or_else(|| if oauth { CODEX_BACKEND.into() } else { OPENAI_API.into() });
    if oauth {
        sanitize_codex_body(&mut body, t.model, false);
        if normalize_audio {
            normalize_codex_input_audio(&mut body);
        }
        body["stream"] = true.into();
    } else {
        body["model"] = t.model.into();
        body["stream"] = t.stream.into();
    }
    // OpenAI routes cache lookups by prefix and this key. Codex always sends one; other
    // clients (and translated requests) get the session's. Custom endpoints may reject it.
    let official = oauth || base.trim_end_matches('/') == OPENAI_API;
    if official
        && body["prompt_cache_key"].is_null()
        && let Some(key) = t.cache_key
    {
        body["prompt_cache_key"] = key.into();
    }
    if oauth {
        order_codex_body(&mut body);
    }
    let mut headers = codex_headers_with_config(t.client_headers, &token, account_id.as_deref(), oauth, Some(t.cfg));
    if oauth
        && let Some(hint) = codex_routing_hint(
            t.client_headers,
            body["model"].as_str().unwrap_or(t.model),
            body["service_tier"].as_str(),
        )
    {
        set_header(&mut headers, "x-codex-routing-hint", hint);
    }
    if let Some(session) = t.provider_session {
        bind_codex_session(&mut headers, session);
    } else if oauth && !headers.iter().any(|(k, _)| k == "session_id" || k == "session-id") {
        // Background calls without a conversation binding must not share account identity.
        bind_codex_session(&mut headers, &uuid::Uuid::new_v4().to_string());
    }
    headers.push(("content-type".into(), "application/json".into()));
    headers.push(("accept".into(), if oauth || t.stream { "text/event-stream" } else { "application/json" }.into()));
    Prepared { url: format!("{base}/responses"), headers, body, raw: None, tool_restore: None }
}

/// A Codex OAuth request on the account's Sign in with ChatGPT grant: the public
/// Responses API with the grant's token, never the outer ChatGPT token, and none of the
/// ChatGPT backend's account, originator or routing headers. Never compressed.
fn codex_siwc(t: &Target, mut body: Value, route: crate::siwc::Route) -> Prepared {
    let (token, base) = crate::siwc::credentials(t.acct);
    crate::siwc::sanitize_body(&mut body, t.model, false, route.keep_effort);
    codex_effort(&mut body, t.model);
    if base == OPENAI_API
        && body["prompt_cache_key"].is_null()
        && let Some(key) = t.cache_key
    {
        body["prompt_cache_key"] = key.into();
    }
    let session = t.provider_session.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    let mut headers = crate::siwc::headers(t.cfg, &token, &session);
    headers.push(("content-type".into(), "application/json".into()));
    headers.push(("accept".into(), "text/event-stream".into()));
    Prepared { url: format!("{base}/responses"), headers, body, raw: None, tool_restore: None }
}

/// Headers a request on the Sign in with ChatGPT grant must never carry, even from an
/// account's configured headers.
pub(crate) fn strip_siwc_headers(headers: &mut Vec<(String, String)>) {
    headers.retain(|(name, _)| {
        !["chatgpt-account-id", "originator", "x-codex-routing-hint", "content-encoding", "version"]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
    });
}

#[cfg(test)]
pub fn codex_ws_url(
    acct: &Account,
    cfg: &Config,
    client_headers: &HeaderMap,
    model: &str,
    service_tier: Option<&str>,
) -> (String, Vec<(String, String)>) {
    codex_ws_url_for(acct, cfg, client_headers, model, service_tier, None)
}

/// [`codex_ws_url`], or with `siwc_session` the public API's websocket on the account's
/// Sign in with ChatGPT grant, with that session id.
pub fn codex_ws_url_for(
    acct: &Account,
    cfg: &Config,
    client_headers: &HeaderMap,
    model: &str,
    service_tier: Option<&str>,
    siwc_session: Option<&str>,
) -> (String, Vec<(String, String)>) {
    if let Some(session) = siwc_session {
        let (token, base) = crate::siwc::credentials(acct);
        let ws = base.replacen("https://", "wss://", 1).replacen("http://", "ws://", 1);
        let mut h = crate::siwc::headers(cfg, &token, session);
        h.push(("openai-beta".into(), CODEX_WS_BETA.into()));
        push_custom(acct, client_headers, &mut h);
        strip_siwc_headers(&mut h);
        return (format!("{ws}/responses"), h);
    }
    let (token, base, oauth, account_id) = creds(acct);
    let base = base.unwrap_or_else(|| if oauth { CODEX_BACKEND.into() } else { OPENAI_API.into() });
    let ws = base.replacen("https://", "wss://", 1).replacen("http://", "ws://", 1);
    let mut h = codex_headers_with_config(client_headers, &token, account_id.as_deref(), oauth, Some(cfg));
    if oauth && let Some(hint) = codex_routing_hint(client_headers, model, service_tier) {
        set_header(&mut h, "x-codex-routing-hint", hint);
    }
    h.push(("openai-beta".into(), CODEX_WS_BETA.into()));
    push_custom(acct, client_headers, &mut h);
    (format!("{ws}/responses"), h)
}

// ---------------------------------------------------------------------- gemini

fn gemini(t: &Target, mut body: Value) -> Prepared {
    let (token, base, _, _) = creds(t.acct);
    let base = base.unwrap_or_else(|| GEMINI_API.into());
    let action = gemini_action(t);
    if let Some(o) = body.as_object_mut() {
        o.remove("model");
    }
    crate::formats::gemini::drop_empty_system_parts(&mut body);
    let headers = vec![
        ("x-goog-api-key".into(), token),
        ("content-type".into(), "application/json".into()),
        ("user-agent".into(), format!("Fusebox/{}", env!("CARGO_PKG_VERSION"))),
    ];
    Prepared { url: format!("{base}/v1beta/models/{}:{action}", t.model), headers, body, raw: None, tool_restore: None }
}

// ---------------------------------------------------------------------- vertex

fn gemini_action(t: &Target) -> &'static str {
    if t.count_tokens {
        "countTokens"
    } else if t.stream {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    }
}

fn vertex(t: &Target, mut body: Value) -> Prepared {
    let (token, base, oauth, _) = creds(t.acct);
    if let Some(o) = body.as_object_mut() {
        o.remove("model");
    }
    crate::formats::gemini::drop_empty_system_parts(&mut body);
    let action = gemini_action(t);
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("user-agent".into(), format!("Fusebox/{}", env!("CARGO_PKG_VERSION"))),
    ];
    let url = if oauth {
        let (project, location) = match &*t.acct.cred.read() {
            Credential::OAuth(o) => {
                (o.project_id.clone().unwrap_or_default(), o.field("location").unwrap_or("us-central1").to_string())
            }
            _ => Default::default(),
        };
        headers.push(("authorization".into(), format!("Bearer {token}")));
        crate::vertex::endpoint_url(base.as_deref(), true, &project, &location, t.model, action)
    } else {
        // Express mode: API key, no project.
        headers.push(("x-goog-api-key".into(), token));
        crate::vertex::endpoint_url(base.as_deref(), false, "", "", t.model, action)
    };
    Prepared { url, headers, body, raw: None, tool_restore: None }
}

// ----------------------------------------------------------------- antigravity

fn antigravity(t: &Target, mut body: Value) -> Prepared {
    let (token, _, _, _) = creds(t.acct);
    // Before wrapping: the envelope moves the instruction under `request`.
    crate::formats::gemini::drop_empty_system_parts(&mut body);
    let project = crate::antigravity::project(t.acct);
    let base = crate::antigravity::request_base(t.acct);
    let path = if t.stream { "streamGenerateContent?alt=sse" } else { "generateContent" };
    let session_salt = t.provider_session.or(t.cache_key);
    Prepared {
        url: format!("{base}/v1internal:{path}"),
        headers: vec![
            ("authorization".into(), format!("Bearer {token}")),
            ("content-type".into(), "application/json".into()),
            ("user-agent".into(), crate::antigravity::user_agent()),
            ("accept".into(), if t.stream { "text/event-stream" } else { "application/json" }.into()),
        ],
        body: crate::antigravity::envelope_for(
            body,
            &crate::antigravity::current_id(t.model),
            project.as_deref(),
            Some(&t.acct.id),
            session_salt,
        ),
        raw: None,
        tool_restore: None,
    }
}

// ------------------------------------------------------------------------ kimi

/// Inlines local `$ref`s and makes sure every tool schema is an object (Moonshot is strict).
fn normalize_chat_tools(body: &mut Value) {
    for tool in body["tools"].as_array_mut().into_iter().flatten() {
        let params = &mut tool["function"]["parameters"];
        if params.is_object() {
            let mut p = crate::schema::inline_only(params);
            if p.get("type").is_none() {
                p["type"] = "object".into();
            }
            *params = p;
        }
    }
}

fn kimi(t: &Target, mut body: Value) -> Prepared {
    let (token, base, oauth, _) = creds(t.acct);
    let base = base.unwrap_or_else(|| {
        let domain = match &*t.acct.cred.read() {
            Credential::OAuth(o) => device::kimi::domain_of(o),
            _ => device::kimi::DOMAIN_COM,
        };
        device::kimi::api_base(domain).into()
    });
    let root = base.trim_end_matches("/v1").to_string();
    let v1 = format!("{root}/v1");
    body["model"] = t.model.into();
    let mut headers = vec![
        ("authorization".into(), format!("Bearer {token}")),
        ("content-type".into(), "application/json".into()),
        ("user-agent".into(), format!("Fusebox/{}", env!("CARGO_PKG_VERSION"))),
        ("accept".into(), if t.stream { "text/event-stream" } else { "application/json" }.into()),
    ];
    if oauth {
        let device_id = match &*t.acct.cred.read() {
            Credential::OAuth(o) => o.field("device_id").map(String::from),
            _ => None,
        };
        headers.extend(device::kimi_headers(&device_id.unwrap_or_else(|| t.acct.device_id.clone())));
    }
    let url = match t.wire {
        Format::Claude => {
            headers.push(("x-api-key".into(), token));
            let version = header(t.client_headers, "anthropic-version").unwrap_or_else(|| "2023-06-01".into());
            headers.push(("anthropic-version".into(), version));
            if let Some(b) = header(t.client_headers, "anthropic-beta") {
                headers.push(("anthropic-beta".into(), b));
            }
            strip_foreign_thinking(&mut body);
            strip_anthropic_billing_header(&mut body);
            format!("{root}/v1/messages")
        }
        Format::Responses => {
            body["stream"] = t.stream.into();
            strip_responses_extras(t.acct.provider, &mut body);
            reorder_kimi_responses_input(&mut body);
            format!("{v1}/responses")
        }
        _ => {
            body["stream"] = t.stream.into();
            if t.stream {
                body["stream_options"] = json!({ "include_usage": true });
            }
            normalize_chat_tools(&mut body);
            if matches!(t.model, "kimi-k3.1-pro" | "kimi-k3.1-pro-highspeed") {
                normalize_kimi_k31(&mut body);
            }
            // Kimi only accepts its fixed temperatures; let it choose.
            let thinking_off = body["thinking"]["type"] == "disabled";
            if !thinking_off {
                backfill_kimi_reasoning_content(&mut body);
            }
            let temp = body["temperature"].as_f64();
            if temp.is_some_and(|x| (thinking_off && x != 0.6) || (!thinking_off && x != 1.0))
                && let Some(o) = body.as_object_mut()
            {
                o.remove("temperature");
            }
            format!("{v1}/chat/completions")
        }
    };
    Prepared { url, headers, body, raw: None, tool_restore: None }
}

/// Strips Claude Code's `x-anthropic-billing-header:` attribution block from top-level `system`
/// when a Messages-wire request routes to Kimi so Anthropic metadata never leaks into Kimi prompts.
fn strip_anthropic_billing_header(body: &mut Value) {
    let starts_with_billing = |s: &str| {
        let prefix = "x-anthropic-billing-header:";
        s.trim_start().get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    };
    let remove_system = match body.get_mut("system") {
        Some(Value::Array(items)) => {
            items.retain(|item| !item.get("text").and_then(Value::as_str).is_some_and(starts_with_billing));
            items.is_empty()
        }
        Some(Value::String(s)) if starts_with_billing(s) => {
            if let Some((_, rest)) = s.split_once('\n') {
                let rest = rest.trim_start_matches(['\r', '\n']);
                if rest.is_empty() {
                    true
                } else {
                    *s = rest.to_string();
                    false
                }
            } else {
                true
            }
        }
        _ => false,
    };
    if remove_system && let Some(o) = body.as_object_mut() {
        o.remove("system");
    }
}

/// Reorders Kimi `/v1/responses` `input[]` so every `function_call_output` /
/// `custom_tool_call_output` matching a contiguous batch of `function_call` / `custom_tool_call`
/// items immediately follows those calls, deferring intervening non-tool messages after them.
fn reorder_kimi_responses_input(body: &mut Value) {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else { return };
    if items.is_empty() {
        return;
    }
    let is_call = |item: &Value| {
        matches!(item.get("type").and_then(Value::as_str).map(str::trim), Some("function_call" | "custom_tool_call"))
    };
    let is_output = |item: &Value| {
        matches!(
            item.get("type").and_then(Value::as_str).map(str::trim),
            Some("function_call_output" | "custom_tool_call_output")
        )
    };
    fn call_id(item: &Value) -> Option<&str> {
        item.get("call_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
    }

    let mut reordered = false;
    let mut order: Vec<usize> = Vec::with_capacity(items.len());
    let mut i = 0;
    while i < items.len() {
        if !is_call(&items[i]) {
            order.push(i);
            i += 1;
            continue;
        }
        let start_calls = i;
        let mut end_calls = i;
        let mut call_ids: HashMap<String, usize> = HashMap::new();
        let mut call_id_count = 0usize;
        while end_calls < items.len() && is_call(&items[end_calls]) {
            if let Some(cid) = call_id(&items[end_calls]) {
                *call_ids.entry(cid.to_string()).or_insert(0) += 1;
                call_id_count += 1;
            }
            end_calls += 1;
        }
        order.extend(start_calls..end_calls);
        if call_id_count == 0 {
            i = end_calls;
            continue;
        }
        let mut needed = call_ids.clone();
        let mut remaining_needed = call_id_count;
        let mut last_matching_idx: Option<usize> = None;
        let mut j = end_calls;
        while j < items.len() && remaining_needed > 0 {
            if is_call(&items[j]) {
                break;
            }
            if is_output(&items[j])
                && let Some(cid) = call_id(&items[j])
                && let Some(count) = needed.get_mut(cid)
                && *count > 0
            {
                *count -= 1;
                remaining_needed -= 1;
                last_matching_idx = Some(j);
            }
            j += 1;
        }
        if remaining_needed == 0
            && let Some(last_idx) = last_matching_idx
        {
            let mut matching_outputs = Vec::with_capacity(call_id_count);
            let mut intervening = Vec::new();
            let mut consumed = call_ids;
            for (idx, item) in items.iter().enumerate().take(last_idx + 1).skip(end_calls) {
                if is_output(item)
                    && let Some(cid) = call_id(item)
                    && let Some(count) = consumed.get_mut(cid)
                    && *count > 0
                {
                    *count -= 1;
                    matching_outputs.push(idx);
                    continue;
                }
                intervening.push(idx);
            }
            if !intervening.is_empty() {
                reordered = true;
            }
            order.extend(matching_outputs);
            order.extend(intervening);
            i = last_idx + 1;
        } else {
            i = end_calls;
        }
    }
    if !reordered {
        return;
    }
    let mut old: Vec<Option<Value>> = items.drain(..).map(Some).collect();
    for idx in order {
        if let Some(item) = old[idx].take() {
            items.push(item);
        }
    }
}

/// Moonshot rejects multi-turn Chat tool calls when an assistant message with `tool_calls`
/// omits `reasoning_content` while thinking is enabled. Preserve any existing reasoning, else
/// backfill from the assistant message's text content or a short placeholder.
fn backfill_kimi_reasoning_content(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else { return };
    for msg in messages {
        let Some(obj) = msg.as_object_mut() else { continue };
        if obj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if !obj.get("tool_calls").and_then(Value::as_array).is_some_and(|calls| !calls.is_empty()) {
            continue;
        }
        if obj.get("reasoning_content").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
            continue;
        }
        let existing_reasoning =
            obj.get("reasoning").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let fallback = existing_reasoning
            .or_else(|| {
                let text = match obj.get("content") {
                    Some(Value::String(s)) => s.trim().to_string(),
                    Some(Value::Array(parts)) => parts
                        .iter()
                        .filter_map(|p| {
                            if p.get("type").and_then(Value::as_str).is_none_or(|t| t == "text") {
                                p.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                (!text.is_empty()).then_some(text)
            })
            .unwrap_or_else(|| "[reasoning unavailable]".to_string());
        obj.insert("reasoning_content".into(), Value::String(fallback));
    }
}

/// K3.1 always thinks and accepts only fixed sampling values. The Chat API
/// names its output limit `max_completion_tokens`, including translated limits.
fn normalize_kimi_k31(body: &mut Value) {
    let Some(o) = body.as_object_mut() else { return };
    for key in ["temperature", "top_p", "n", "presence_penalty", "frequency_penalty"] {
        o.remove(key);
    }
    if let Some(limit) = o.remove("max_tokens") {
        o.entry("max_completion_tokens").or_insert(limit);
    }
    if o.get("thinking").is_some_and(|v| v["type"] == "disabled") {
        o.remove("thinking");
        o.insert("reasoning_effort".into(), "low".into());
    } else if o.get("reasoning_effort").is_some_and(|v| v == "none") {
        o.insert("reasoning_effort".into(), "low".into());
    }
}

// ------------------------------------------------------------------ xai / meta

/// Fields the stateless Responses backends (xAI, Meta) reject. Meta takes a prompt cache
/// lifetime, and only the client's own: without `24h` Muse Ember loses its cache after
/// half an hour, but none is added for a client that asked for none.
fn strip_responses_extras(provider: Provider, body: &mut Value) {
    if let Some(o) = body.as_object_mut() {
        let lifetime = o.get("prompt_cache_retention").and_then(Value::as_str);
        let keep_lifetime = provider == Provider::Meta && matches!(lifetime, Some("in_memory" | "24h"));
        for k in ["previous_response_id", "prompt_cache_retention", "safety_identifier", "stream_options", "stop"] {
            if k != "prompt_cache_retention" || !keep_lifetime {
                o.remove(k);
            }
        }
        if let Some(Value::Array(items)) = o.get_mut("input") {
            items.retain(|it| {
                !(it["type"] == "reasoning" && it["encrypted_content"].as_str().is_some_and(|e| e.starts_with("cpx-")))
            });
        }
    }
}

fn normalize_meta_tools(body: &mut Value) {
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else { return };
    for tool in tools {
        normalize_meta_tool(tool);
    }
}

fn normalize_meta_tool(tool: &mut Value) {
    let Some(obj) = tool.as_object_mut() else { return };
    match obj.get("type").and_then(Value::as_str) {
        Some("web_search") => {
            // Meta only allows `search_content_types` on `web_search_preview`.
            obj.remove("search_content_types");
        }
        Some("namespace") => {
            if let Some(nested) = obj.get_mut("tools").and_then(Value::as_array_mut) {
                for item in nested {
                    normalize_meta_tool(item);
                }
            }
        }
        Some("function") | None => {
            if let Some(params) = obj.get_mut("parameters")
                && let Some(inlined) = crate::schema::inline_local_refs_safe(params)
            {
                *params = inlined;
            }
            if let Some(params) = obj.get_mut("function").and_then(|f| f.get_mut("parameters"))
                && let Some(inlined) = crate::schema::inline_local_refs_safe(params)
            {
                *params = inlined;
            }
        }
        _ => {}
    }
}

fn pick_unique_tool_name(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn is_xai_codex_app_automation_update(tool_name: &str, namespace: Option<&str>) -> bool {
    let clean_ns =
        namespace.unwrap_or_default().trim().strip_prefix("mcp__").unwrap_or(namespace.unwrap_or_default().trim());
    let clean_tool = tool_name.trim().strip_prefix("mcp__").unwrap_or(tool_name.trim());
    if clean_tool.eq_ignore_ascii_case("automation_update")
        && (clean_ns.eq_ignore_ascii_case("codex_app") || clean_ns.eq_ignore_ascii_case("codex_apps"))
    {
        return true;
    }
    clean_tool.eq_ignore_ascii_case("codex_app__automation_update")
        || clean_tool.eq_ignore_ascii_case("codex_apps__automation_update")
        || clean_tool.eq_ignore_ascii_case("codex_app.automation_update")
        || clean_tool.eq_ignore_ascii_case("codex_apps.automation_update")
}

fn schema_has_ref(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.contains_key("$ref") || m.values().any(schema_has_ref),
        Value::Array(a) => a.iter().any(schema_has_ref),
        _ => false,
    }
}

fn schema_type_is_object_only(v: &Value) -> bool {
    match v {
        Value::String(s) => s.trim().eq_ignore_ascii_case("object"),
        Value::Array(a) => {
            !a.is_empty() && a.iter().all(|item| item.as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case("object")))
        }
        _ => false,
    }
}

fn normalize_xai_tool_schema(tool: &mut Value, namespace: Option<&str>, orig_name: &str) {
    let safe_params = || json!({ "type": "object", "additionalProperties": true });
    let relax_strict = |tool: &mut Value| {
        if tool.get("strict").and_then(Value::as_bool) == Some(true) {
            tool["strict"] = Value::Bool(false);
        }
    };
    if is_xai_codex_app_automation_update(orig_name, namespace) {
        tool["parameters"] = safe_params();
        relax_strict(tool);
        return;
    }
    let Some(params) = tool.get_mut("parameters") else { return };
    if !params.is_object() {
        return;
    }
    if schema_has_ref(params) {
        let Some(inlined) = crate::schema::try_inline_only(params) else {
            *params = safe_params();
            relax_strict(tool);
            return;
        };
        *params = inlined;
    }
    let Some(obj) = params.as_object_mut() else { return };
    let has_root_union = ["anyOf", "oneOf"].iter().any(|k| obj.get(*k).is_some_and(Value::is_array));
    if !has_root_union {
        return;
    }
    // Check whether every branch in root `anyOf`/`oneOf` resolves exclusively to objects.
    // Non-object root unions (or unresolved `$ref` branches) cause xAI SSE hangs/rejections.
    let mut non_object_union = false;
    for union_key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = obj.get(union_key) {
            for branch in branches {
                let Some(bm) = branch.as_object() else {
                    non_object_union = true;
                    break;
                };
                if bm.contains_key("$ref") {
                    non_object_union = true;
                    break;
                }
                if let Some(ty) = bm.get("type") {
                    if !schema_type_is_object_only(ty) {
                        non_object_union = true;
                        break;
                    }
                } else if bm.contains_key("items") || bm.contains_key("enum") || bm.contains_key("const") {
                    non_object_union = true;
                    break;
                }
            }
        }
        if non_object_union {
            break;
        }
    }
    if non_object_union {
        tool["parameters"] = safe_params();
        relax_strict(tool);
        return;
    }
    // Ensure root `type: "object"` and add `"type": "object"` to untyped object union branches.
    if obj.get("type").is_none() {
        obj.insert("type".into(), "object".into());
    }
    if obj.get("type").is_some_and(schema_type_is_object_only) {
        for union_key in ["anyOf", "oneOf"] {
            if let Some(Value::Array(branches)) = obj.get_mut(union_key) {
                for branch in branches {
                    if let Some(bm) = branch.as_object_mut()
                        && !bm.contains_key("type")
                        && !bm.contains_key("$ref")
                    {
                        bm.insert("type".into(), "object".into());
                    }
                }
            }
        }
    }
}

fn xai_tool_dedup_key(tool: &Value) -> Option<String> {
    let t = tool.get("type").and_then(Value::as_str).unwrap_or_default().trim();
    if t.is_empty() {
        return None;
    }
    match t {
        // All namespace fragments are flattened together below.
        "namespace" => None,
        "function" | "custom" => {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or_default().trim();
            (!name.is_empty()).then(|| format!("{t}:{name}"))
        }
        other => Some(format!("builtin:{other}")),
    }
}

/// Normalizes xAI Responses tool declarations and conversation items:
/// 1. Promotes `input[]` items of `"type": "additional_tools"` into top-level `tools[]`.
/// 2. Flattens `namespace` tools into collision-safe `function` tools and aliases any
///    client function named `"web_search"` to `"clientfn_web_search"`.
/// 3. Inlines local `$ref`s, types untyped root `anyOf`/`oneOf` object unions, and replaces
///    `codex_app.automation_update` and non-object root unions with a safe object schema.
/// 4. Rewrites matching `tool_choice` and `input[]` `function_call` names and returns a
///    `XaiToolRestore` map only when tool names were actually remapped.
fn normalize_xai_responses_tools(body: &mut Value) -> Option<XaiToolRestore> {
    // 1. Promote `additional_tools` input items into top-level `tools[]`.
    let mut promoted: Vec<Value> = Vec::new();
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        let mut keep = Vec::with_capacity(input.len());
        for mut item in input.drain(..) {
            if item.get("type").and_then(Value::as_str) == Some("additional_tools") {
                if let Some(Value::Array(extra)) = item.get_mut("tools").map(Value::take) {
                    promoted.extend(extra);
                }
            } else {
                keep.push(item);
            }
        }
        *input = keep;
    }
    if !promoted.is_empty() {
        let tools = body.as_object_mut().and_then(|o| {
            let entry = o.entry("tools").or_insert(Value::Null);
            if entry.is_null() {
                *entry = Value::Array(Vec::new());
            }
            entry.as_array_mut()
        });
        if let Some(tools) = tools {
            let mut seen: HashSet<String> = tools.iter().filter_map(xai_tool_dedup_key).collect();
            for tool in promoted {
                if let Some(key) = xai_tool_dedup_key(&tool)
                    && !seen.insert(key)
                {
                    continue;
                }
                tools.push(tool);
            }
        }
    }

    // 2. Collect all existing top-level non-namespace tool names to guarantee collision-free renames.
    let tools_arr = body.get_mut("tools").and_then(Value::as_array_mut)?;
    let mut used_names: HashSet<String> = HashSet::new();
    used_names.insert("web_search".to_string());
    for tool in tools_arr.iter() {
        let t = tool.get("type").and_then(Value::as_str).unwrap_or_default();
        if t != "namespace"
            && let Some(name) = tool.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        {
            used_names.insert(name.to_string());
        }
    }

    // 3. Flatten namespaces, alias client `web_search` functions, and normalize tool schemas.
    let mut restore = XaiToolRestore::default();
    let mut members = HashSet::new();
    let mut ns_forward: HashMap<(String, String), String> = HashMap::new();
    let mut web_search_alias: Option<String> = None;
    let mut rebuilt: Vec<Value> = Vec::with_capacity(tools_arr.len());

    for mut tool in tools_arr.drain(..) {
        let t_type = tool.get("type").and_then(Value::as_str).unwrap_or_default().trim().to_string();
        if t_type == "namespace" {
            let ns = tool.get("name").and_then(Value::as_str).unwrap_or_default().trim().to_string();
            let subtools = tool.get_mut("tools").and_then(Value::as_array_mut).map(std::mem::take).unwrap_or_default();
            for mut sub in subtools {
                let sub_type = sub.get("type").and_then(Value::as_str).unwrap_or("function").trim().to_string();
                let orig_name = sub.get("name").and_then(Value::as_str).unwrap_or_default().trim().to_string();
                if !members.insert((ns.clone(), sub_type.clone(), orig_name.clone())) {
                    continue;
                }
                if matches!(sub_type.as_str(), "function" | "custom") {
                    normalize_xai_tool_schema(&mut sub, (!ns.is_empty()).then_some(ns.as_str()), &orig_name);
                    if let Some(obj) = sub.as_object_mut() {
                        obj.insert("type".into(), "function".into());
                        obj.remove("namespace");
                    }
                    let mut candidate = if ns.is_empty() || orig_name == ns || orig_name.starts_with(&format!("{ns}__"))
                    {
                        orig_name.clone()
                    } else {
                        format!("{ns}__{orig_name}")
                    };
                    if candidate.eq_ignore_ascii_case("web_search") {
                        candidate = "clientfn_web_search".to_string();
                    }
                    let upstream_name = pick_unique_tool_name(&candidate, &mut used_names);
                    if let Some(obj) = sub.as_object_mut() {
                        obj.insert("name".into(), Value::String(upstream_name.clone()));
                    }
                    if !ns.is_empty() && !orig_name.is_empty() {
                        ns_forward.insert((ns.clone(), orig_name.clone()), upstream_name.clone());
                    }
                    restore.by_upstream.insert(
                        upstream_name,
                        XaiToolOriginal { name: orig_name, namespace: (!ns.is_empty()).then_some(ns.clone()) },
                    );
                }
                rebuilt.push(sub);
            }
            continue;
        }
        if matches!(t_type.as_str(), "function" | "custom") {
            let orig_name = tool.get("name").and_then(Value::as_str).unwrap_or_default().trim().to_string();
            normalize_xai_tool_schema(&mut tool, None, &orig_name);
            if orig_name.eq_ignore_ascii_case("web_search") {
                let alias = pick_unique_tool_name("clientfn_web_search", &mut used_names);
                if let Some(obj) = tool.as_object_mut() {
                    obj.insert("name".into(), Value::String(alias.clone()));
                }
                restore.by_upstream.insert(alias.clone(), XaiToolOriginal { name: orig_name, namespace: None });
                web_search_alias = Some(alias);
            }
        }
        rebuilt.push(tool);
    }
    *tools_arr = rebuilt;

    if restore.is_empty() {
        return None;
    }

    // 4. Rewrite matching `tool_choice` and `input[]` function calls.
    let rewrite_ref = |obj: &mut serde_json::Map<String, Value>| {
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or_default();
        if !matches!(kind, "function" | "custom" | "function_call" | "custom_tool_call") {
            return;
        }
        let name = obj.get("name").and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
        if name.is_empty() {
            return;
        }
        if let Some(ns) = obj.get("namespace").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(mapped) = ns_forward.get(&(ns.to_string(), name)) {
                obj.insert("name".into(), Value::String(mapped.clone()));
                obj.remove("namespace");
            }
        } else if name.eq_ignore_ascii_case("web_search")
            && let Some(alias) = &web_search_alias
        {
            obj.insert("name".into(), Value::String(alias.clone()));
        }
    };

    if let Some(tc) = body.get_mut("tool_choice").and_then(Value::as_object_mut) {
        if tc.get("type").and_then(Value::as_str) == Some("allowed_tools") {
            if let Some(allowed) = tc.get_mut("tools").and_then(Value::as_array_mut) {
                for entry in allowed {
                    if let Some(obj) = entry.as_object_mut() {
                        rewrite_ref(obj);
                    }
                }
            }
        } else {
            rewrite_ref(tc);
        }
    }

    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        for item in input {
            if let Some(obj) = item.as_object_mut() {
                rewrite_ref(obj);
            }
        }
    }

    Some(restore)
}

fn responses_api(t: &Target, mut body: Value) -> Prepared {
    let (token, base, oauth, _) = creds(t.acct);
    body["model"] = t.model.into();
    body["stream"] = t.stream.into();
    strip_responses_extras(t.acct.provider, &mut body);
    let mut headers = vec![
        ("authorization".into(), format!("Bearer {token}")),
        ("content-type".into(), "application/json".into()),
        ("accept".into(), if t.stream { "text/event-stream" } else { "application/json" }.into()),
    ];
    let mut tool_restore = None;
    let base = if t.acct.provider == Provider::Meta {
        normalize_meta_tools(&mut body);
        if let Some(effort) = body["reasoning"]["effort"].as_str() {
            body["reasoning"]["effort"] = crate::formats::responses::normalize_reasoning_effort(effort, t.model).into();
        }
        headers.push(("user-agent".into(), device::meta::API_UA.into()));
        headers.push(("x-client-id".into(), "tbh:tui".into()));
        headers.push(("x-tbh-agent-role".into(), "main".into()));
        base.unwrap_or_else(|| device::meta::API_BASE.into())
    } else {
        tool_restore = normalize_xai_responses_tools(&mut body);
        // xAI routes its prompt cache by conversation id.
        if let Some(key) = body["prompt_cache_key"].as_str().or(t.cache_key) {
            headers.push(("x-grok-conv-id".into(), key.to_string()));
        }
        let official = base.as_deref().is_none_or(|b| b.trim_end_matches('/') == device::xai::API_BASE);
        if oauth && official {
            // Grok subscriptions (SuperGrok / X Premium) go through the CLI chat proxy.
            headers.extend(
                [
                    ("x-xai-token-auth", "xai-grok-cli".to_string()),
                    ("x-grok-client-version", crate::clients::version(crate::clients::GROK)),
                    // The interactive CLI: its pager names itself and the shell it runs.
                    (
                        "user-agent",
                        format!(
                            "grok-pager/{v} grok-shell/{v} (macos; aarch64)",
                            v = crate::clients::version(crate::clients::GROK)
                        ),
                    ),
                    ("x-grok-client-identifier", "grok-shell".to_string()),
                    ("x-grok-client-mode", "interactive".to_string()),
                    ("x-authenticateresponse", "authenticate-response".to_string()),
                ]
                .map(|(k, v)| (k.to_string(), v)),
            );
            device::xai::CLI_BASE.into()
        } else {
            headers.push(("user-agent".into(), format!("Fusebox/{}", env!("CARGO_PKG_VERSION"))));
            base.unwrap_or_else(|| device::xai::API_BASE.into())
        }
    };
    Prepared { url: format!("{}/responses", base.trim_end_matches('/')), headers, body, raw: None, tool_restore }
}

// ---------------------------------------------------------------------- compat

fn compat(t: &Target, mut body: Value) -> Prepared {
    let (token, base, _, _) = creds(t.acct);
    let base = base.unwrap_or_else(|| OPENAI_API.into());
    body["model"] = t.model.into();
    if !t.passthrough {
        body["stream"] = true.into();
        if t.cfg
            .openai_compatibility
            .iter()
            .any(|entry| t.acct.group.as_deref() == Some(entry.name.as_str()) && entry.strict_chat_template)
        {
            crate::formats::chat::normalize_strict_template(&mut body);
        }
    }
    let mut headers = vec![
        ("content-type".into(), "application/json".into()),
        ("user-agent".into(), format!("Fusebox/{}", env!("CARGO_PKG_VERSION"))),
    ];
    if !token.is_empty() {
        headers.push(("authorization".into(), format!("Bearer {token}")));
    }
    Prepared { url: format!("{base}/chat/completions"), headers, body, raw: None, tool_restore: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kimi_preserves_unicode_system_prompts_across_the_billing_prefix_boundary() {
        for prompt in ["a中文提示中文提示中文提示", "😀".repeat(10).as_str()] {
            assert!(!prompt.is_char_boundary("x-anthropic-billing-header:".len()));
            for system in [json!(prompt), json!([{"type":"text","text":prompt}])] {
                let mut body = json!({"system":system});
                strip_anthropic_billing_header(&mut body);
                assert_eq!(body["system"], system);
            }
        }
    }

    #[test]
    fn xai_falls_back_on_excessive_schema_expansion() {
        let mut tool = json!({"strict": true, "parameters":crate::schema::diamond_schema(25)});
        normalize_xai_tool_schema(&mut tool, None, "test");
        assert_eq!(tool["parameters"], json!({"type":"object","additionalProperties":true}));
        assert_eq!(tool["strict"], false);
    }

    #[test]
    fn xai_promotes_into_null_and_merges_namespace_members_first_wins() {
        let extra = json!({"type":"namespace","name":"ns","tools":[
            {"type":"function","name":"a","description":"extra"},
            {"type":"function","name":"b"}, {"type":"function","name":"b"}]});
        for tools in [
            Value::Null,
            json!([{"type":"namespace","name":"ns","tools":[
            {"type":"function","name":"a","description":"original"}]}]),
        ] {
            let mut body = json!({"tools":tools,"input":[{"type":"additional_tools","tools":[extra]}]});
            let restore = normalize_xai_responses_tools(&mut body).unwrap();
            assert_eq!(body["input"], json!([]));
            assert_eq!(body["tools"].as_array().unwrap().len(), 2);
            assert_eq!(body["tools"][0]["description"], if tools.is_null() { "extra" } else { "original" });
            for name in ["ns__a", "ns__b"] {
                assert_eq!(restore.by_upstream[name].namespace.as_deref(), Some("ns"));
            }
        }
    }

    #[test]
    fn kimi_k31_chat_omits_fixed_sampling_and_preserves_explicit_completion_limit() {
        let cfg = Config::parse("auth-dir: /nonexistent\nkimi-api-key:\n  - api-key: synthetic-kimi\n").unwrap();
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        let headers = HeaderMap::new();
        for model in ["kimi-k3.1-pro", "kimi-k3.1-pro-highspeed"] {
            let mut target = test_target(&acct, &cfg, &headers);
            target.model = model;
            target.wire = Format::Chat;
            let prepared = prepare(
                &target,
                json!({"messages":[{"role":"user","content":"hello"}],
                "temperature":0.2,"top_p":0.8,"n":2,"presence_penalty":1,"frequency_penalty":1,
                "max_tokens":2048,"reasoning_effort":"none"}),
            );
            assert!(prepared.url.ends_with("/v1/chat/completions"));
            assert_eq!(prepared.body["model"], model);
            assert_eq!(prepared.body["max_completion_tokens"], 2048);
            assert_eq!(prepared.body["reasoning_effort"], "low");
            for key in ["temperature", "top_p", "n", "presence_penalty", "frequency_penalty", "max_tokens"] {
                assert!(prepared.body.get(key).is_none(), "{key}");
            }
            let prepared = prepare(
                &target,
                json!({"max_tokens":100,"max_completion_tokens":200,
                "reasoning_effort":"max"}),
            );
            assert_eq!(prepared.body["max_completion_tokens"], 200);
            assert_eq!(prepared.body["reasoning_effort"], "max");
        }
    }

    fn request_headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(), value.parse().unwrap());
        }
        headers
    }

    fn get_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    #[test]
    fn dropped_genuine_client_header_names_are_recorded_without_changing_forwarding() {
        crate::clients::reset();
        let genuine = request_headers(&[
            ("user-agent", CC_USER_AGENT),
            ("anthropic-beta", "some-beta"),
            ("x-novel-claude-header", "SECRET-VALUE"),
            ("x-forwarded-for", "203.0.113.7"),
            ("x-fusebox-session", "abc"),
            ("authorization", "Bearer SECRET"),
            ("content-type", "application/json"),
            ("accept", "text/event-stream"),
        ]);
        let forwarded = inbound_headers(Provider::Claude, None, &genuine);
        // Forwarding is exactly what it was: the novel header still drops.
        assert!(get_header(&forwarded, "x-novel-claude-header").is_none());
        assert_eq!(get_header(&forwarded, "anthropic-beta"), Some("some-beta"));
        // Only the novel name is recorded; expected drops are not, and no
        // value is kept anywhere in the snapshot.
        let dropped = crate::clients::dropped_headers();
        assert_eq!(
            dropped.get(crate::clients::CLAUDE_CODE).map(|v| v.as_slice()),
            Some(["x-novel-claude-header".to_string()].as_slice())
        );
        assert!(!format!("{:?}", crate::clients::snapshot()).contains("SECRET"));

        // The same headers from a client that is not Claude Code record nothing.
        crate::clients::reset();
        let stranger = request_headers(&[("user-agent", "curl/8.0"), ("x-novel-claude-header", "v")]);
        let _ = inbound_headers(Provider::Claude, None, &stranger);
        assert!(crate::clients::dropped_headers().is_empty());
        crate::clients::reset();
    }

    #[test]
    fn an_inspection_records_no_dropped_header_names() {
        let genuine = request_headers(&[("user-agent", CC_USER_AGENT), ("x-only-seen-while-inspecting", "v")]);
        let forwarded = inspecting(|| inbound_headers(Provider::Claude, None, &genuine));
        assert!(get_header(&forwarded, "x-only-seen-while-inspecting").is_none(), "still dropped");
        let recorded = crate::clients::dropped_headers();
        assert!(
            !recorded.values().flatten().any(|name| name == "x-only-seen-while-inspecting"),
            "an inspection is not evidence of client traffic: {recorded:?}"
        );
        assert!(!INSPECTING.with(std::cell::Cell::get), "the flag is cleared afterwards");
    }

    fn oauth_account(provider: Provider) -> std::sync::Arc<Account> {
        let mut cfg = Config { auth_dir: "/nonexistent".into(), ..Default::default() };
        let key = crate::config::KeyEntry { api_key: "synthetic-key-B".into(), ..Default::default() };
        match provider {
            Provider::Claude => cfg.claude_api_key.push(key),
            Provider::Codex => cfg.codex_api_key.push(key),
            _ => panic!("unsupported test provider"),
        }
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        *acct.cred.write() = Credential::OAuth(crate::accounts::OAuth {
            access_token: "synthetic-selected-token-B".into(),
            account_id: Some("selected-account-B".into()),
            ..Default::default()
        });
        acct
    }

    fn test_target<'a>(acct: &'a Account, cfg: &'a Config, headers: &'a HeaderMap) -> Target<'a> {
        Target {
            acct,
            cfg,
            client_headers: headers,
            model: if acct.provider == Provider::Claude { "claude-sonnet-4-6" } else { "gpt-6.1-sol" },
            wire: if acct.provider == Provider::Claude { Format::Claude } else { Format::Responses },
            passthrough: true,
            stream: true,
            count_tokens: false,
            cache_key: None,
            provider_session: Some("11111111-2222-4333-8444-555555555555"),
            cache_defaults: true,
            siwc: None,
        }
    }

    #[test]
    fn claude_header_policy_applies_to_native_cloaked_and_api_key_requests() {
        let dangerous = [
            "authorization",
            "x-api-key",
            "x-goog-api-key",
            "proxy-authorization",
            "cookie",
            "set-cookie",
            "via",
            "cf-connecting-ip",
            "x-forwarded-user",
            "x-auth-request-email",
            "x-gateway-key",
            "x-management-key",
            "x-fusebox-source",
            "x-cliproxy-source",
            "tailscale-user-login",
            "x-private-feature",
            "anthropic-api-key",
            "x-claude-code-access-token",
            "x-stainless-internal",
            "x-unknown-feature",
            "x-codex-only-feature",
            "x-provider-nominated",
            "anthropic-nominated",
        ];
        for oauth in [false, true] {
            for native in [false, true] {
                for cloak in [false, true] {
                    let acct = if oauth { oauth_account(Provider::Claude) } else { claude_account() };
                    let mut cfg = Config { claude_cloak: cloak, ..Default::default() };
                    // Even unvalidated extension config cannot bypass private-header filtering.
                    cfg.upstream_header_allowlist.insert(
                        "claude".into(),
                        [
                            "x-provider-feature",
                            "x-provider-nominated",
                            "x-gateway-key",
                            "authorization",
                            "chatgpt-account-id",
                        ]
                        .map(String::from)
                        .into(),
                    );
                    cfg.upstream_header_allowlist.insert("codex".into(), vec!["x-codex-only-feature".into()]);
                    let mut headers = request_headers(&[
                        ("user-agent", if native { CC_USER_AGENT } else { "third-party/1.0" }),
                        ("anthropic-version", "2023-06-01"),
                        ("anthropic-feature", "approved-provider-value"),
                        ("x-claude-code-feature", "approved-client-value"),
                        ("x-stainless-os", "Linux"),
                        ("x-app", "cli"),
                        ("x-client-request-id", "approved-request-id"),
                        ("x-provider-feature", "approved-extension"),
                        ("connection", "keep-alive, X-Provider-Nominated"),
                        ("connection", "Anthropic-Nominated"),
                        ("chatgpt-account-id", "synthetic-caller-account-A"),
                    ]);
                    for name in dangerous {
                        headers.insert(
                            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                            "SYNTHETIC_GATEWAY_CREDENTIAL".parse().unwrap(),
                        );
                    }
                    let prepared = prepare(
                        &test_target(&acct, &cfg, &headers),
                        json!({"messages":[{"role":"user","content":"hello"}]}),
                    );
                    for name in dangerous.into_iter().filter(|name| *name != "authorization" && *name != "x-api-key") {
                        assert_eq!(
                            get_header(&prepared.headers, name),
                            None,
                            "{name}: oauth={oauth}, native={native}, cloak={cloak}"
                        );
                    }
                    assert_eq!(get_header(&prepared.headers, "chatgpt-account-id"), None);
                    assert_eq!(get_header(&prepared.headers, "connection"), None);
                    let generated = oauth && !native && cloak;
                    assert_eq!(
                        get_header(&prepared.headers, "anthropic-feature"),
                        (!generated).then_some("approved-provider-value")
                    );
                    assert_eq!(
                        get_header(&prepared.headers, "x-claude-code-feature"),
                        (!generated).then_some("approved-client-value")
                    );
                    assert_eq!(get_header(&prepared.headers, "x-provider-feature"), Some("approved-extension"));
                    if generated {
                        assert!(
                            uuid::Uuid::parse_str(get_header(&prepared.headers, "x-client-request-id").unwrap())
                                .is_ok()
                        );
                    } else {
                        assert_eq!(get_header(&prepared.headers, "x-client-request-id"), Some("approved-request-id"));
                    }
                    if native {
                        assert_eq!(get_header(&prepared.headers, "user-agent"), Some(CC_USER_AGENT));
                        assert_eq!(get_header(&prepared.headers, "x-stainless-os"), Some("Linux"));
                    }
                    let selected = if oauth { "Bearer synthetic-selected-token-B" } else { "test" };
                    assert_eq!(
                        get_header(&prepared.headers, if oauth { "authorization" } else { "x-api-key" }),
                        Some(selected)
                    );
                    assert!(!prepared.headers.iter().any(|(_, value)| value.contains("SYNTHETIC_GATEWAY_CREDENTIAL")));
                }
            }
        }
    }

    #[test]
    fn claude_native_betas_keep_formatting_unknown_flags_and_required_oauth() {
        let acct = oauth_account(Provider::Claude);
        let cfg = Config::default();
        for beta in ["future-beta , oauth-2025-04-20, future-beta", "future-beta , another-beta"] {
            let headers = request_headers(&[("user-agent", CC_USER_AGENT), ("anthropic-beta", beta)]);
            let prepared = prepare(&test_target(&acct, &cfg, &headers), json!({"messages":[]}));
            let expected =
                if beta.contains("oauth-2025-04-20") { beta.into() } else { format!("{beta},oauth-2025-04-20") };
            assert_eq!(get_header(&prepared.headers, "anthropic-beta"), Some(expected.as_str()));
        }
        let headers = request_headers(&[
            ("user-agent", CC_USER_AGENT),
            ("anthropic-beta", "native-first"),
            ("anthropic-beta", "oauth-2025-04-20 , native-second"),
        ]);
        let prepared = prepare(&test_target(&acct, &cfg, &headers), json!({"messages":[]}));
        assert_eq!(
            prepared
                .headers
                .iter()
                .filter(|(name, _)| name == "anthropic-beta")
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>(),
            ["native-first", "oauth-2025-04-20 , native-second"]
        );
    }

    #[test]
    fn claude_nominated_betas_are_not_reintroduced_but_oauth_is_synthesized() {
        let acct = oauth_account(Provider::Claude);
        let cfg = Config::default();
        let headers = request_headers(&[
            ("user-agent", CC_USER_AGENT),
            ("anthropic-beta", "private-caller-beta"),
            ("connection", "ANTHROPIC-BETA, x-client-request-id"),
            ("x-client-request-id", "caller-nominated"),
        ]);
        let prepared = prepare(&test_target(&acct, &cfg, &headers), json!({"messages":[]}));
        assert_eq!(get_header(&prepared.headers, "anthropic-beta"), Some("oauth-2025-04-20"));
        assert!(uuid::Uuid::parse_str(get_header(&prepared.headers, "x-client-request-id").unwrap()).is_ok());
        let mut headers = headers;
        headers.insert("connection", axum::http::HeaderValue::from_bytes(b"\xff, anthropic-beta").unwrap());
        let prepared = prepare(&test_target(&acct, &cfg, &headers), json!({"messages":[]}));
        assert_eq!(get_header(&prepared.headers, "anthropic-beta"), Some("oauth-2025-04-20"));
    }

    #[test]
    fn claude_rebinds_account_a_metadata_to_selected_account_b_in_every_oauth_path() {
        let acct = oauth_account(Provider::Claude);
        let caller_identity = json!({"device_id":"a".repeat(64), "account_uuid":"caller-account-A", "session_id":"caller-session-A", "untrusted":"discard"}).to_string();
        for native in [false, true] {
            for cloak in [false, true] {
                let cfg = Config { claude_cloak: cloak, ..Default::default() };
                let headers = request_headers(&[
                    ("user-agent", if native { CC_USER_AGENT } else { "third-party/1.0" }),
                    ("x-claude-code-session-id", "caller-session-A"),
                ]);
                let body = json!({"messages":[{"role":"user","content":"preserve this"}],
                    "metadata":{"user_id":caller_identity,"unrelated":{"keep":true}},"tools":[{"name":"lookup","input_schema":{"type":"object"}}]});
                let prepared = prepare(&test_target(&acct, &cfg, &headers), body.clone());
                let identity: Value =
                    serde_json::from_str(prepared.body["metadata"]["user_id"].as_str().unwrap()).unwrap();
                assert_eq!(
                    identity,
                    json!({"device_id":acct.device_id,"account_uuid":"selected-account-B","session_id":"11111111-2222-4333-8444-555555555555"})
                );
                assert_eq!(get_header(&prepared.headers, "x-claude-code-session-id"), identity["session_id"].as_str());
                assert_eq!(get_header(&prepared.headers, "authorization"), Some("Bearer synthetic-selected-token-B"));
                assert_eq!(prepared.body["metadata"]["unrelated"], body["metadata"]["unrelated"]);
                assert_eq!(prepared.body["tools"], body["tools"]);
                if native || !cloak {
                    assert_eq!(prepared.body["messages"], body["messages"]);
                }
            }
        }
    }

    #[test]
    fn claude_malformed_identity_is_replaced_and_background_sessions_are_request_local() {
        let acct = oauth_account(Provider::Claude);
        let cfg = Config::default();
        let headers = request_headers(&[("user-agent", CC_USER_AGENT), ("x-claude-code-session-id", "caller-session")]);
        let mut target = test_target(&acct, &cfg, &headers);
        target.provider_session = None;
        let mut sessions = HashSet::new();
        for metadata in [
            Value::Null,
            json!("malformed"),
            json!({"user_id":"not JSON", "unrelated":42}),
            json!({"user_id":{"device_id":"bad"}}),
        ] {
            let prepared = prepare(&target, json!({"messages":[],"metadata":metadata}));
            let identity: Value = serde_json::from_str(prepared.body["metadata"]["user_id"].as_str().unwrap()).unwrap();
            let session = identity["session_id"].as_str().unwrap();
            assert_eq!(get_header(&prepared.headers, "x-claude-code-session-id"), Some(session));
            assert_ne!(session, acct.session_id);
            assert!(uuid::Uuid::parse_str(session).is_ok());
            assert!(sessions.insert(session.to_string()));
            if metadata.is_object() && metadata.get("unrelated").is_some() {
                assert_eq!(prepared.body["metadata"]["unrelated"], metadata["unrelated"]);
            }
            assert!(uuid::Uuid::parse_str(get_header(&prepared.headers, "x-client-request-id").unwrap()).is_ok());
        }
    }

    #[test]
    fn claude_count_tokens_never_has_message_metadata_in_any_path() {
        for oauth in [false, true] {
            for native in [false, true] {
                for cloak in [false, true] {
                    let acct = if oauth { oauth_account(Provider::Claude) } else { claude_account() };
                    let cfg = Config { claude_cloak: cloak, ..Default::default() };
                    let headers =
                        request_headers(&[("user-agent", if native { CC_USER_AGENT } else { "third-party/1.0" })]);
                    let mut target = test_target(&acct, &cfg, &headers);
                    target.count_tokens = true;
                    let prepared =
                        prepare(&target, json!({"messages":[],"metadata":{"user_id":"malformed","unrelated":1}}));
                    assert!(prepared.body.get("metadata").is_none());
                    assert!(prepared.url.contains("/messages/count_tokens"));
                }
            }
        }
    }

    #[test]
    fn claude_fast_mode_goes_at_standard_speed_on_subscriptions_unless_enabled() {
        let fast = |model: &str| json!({"model": model, "speed": "fast", "messages": []});
        for native in [false, true] {
            for cloak in [false, true] {
                for count_tokens in [false, true] {
                    let headers = request_headers(&[
                        ("user-agent", if native { CC_USER_AGENT } else { "third-party/1.0" }),
                        ("anthropic-beta", "fast-mode-2026-02-01"),
                    ]);
                    let send = |acct: &Account, cfg: &Config, model: &str| {
                        let mut target = test_target(acct, cfg, &headers);
                        target.model = model;
                        target.count_tokens = count_tokens;
                        prepare(&target, fast(model))
                    };
                    let subscription = oauth_account(Provider::Claude);
                    let api_key = claude_account();
                    let default = Config { claude_cloak: cloak, ..Default::default() };
                    let enabled = Config { claude_subscription_fast_mode: true, ..default.clone() };
                    let case = format!("native={native} cloak={cloak} count_tokens={count_tokens}");

                    let standard = send(&subscription, &default, "claude-opus-5-5");
                    assert!(standard.body.get("speed").is_none(), "{case}");
                    let beta = get_header(&standard.headers, "anthropic-beta").unwrap_or_default();
                    assert!(beta.contains("fast-mode-2026-02-01"), "{case}: the beta flag stays: {beta}");
                    for (acct, cfg) in [(&subscription, &enabled), (&api_key, &default)] {
                        for model in ["claude-opus-5-5", "claude-opus-5", "claude-fable-5-2", "claude-mythos-5-2"] {
                            assert_eq!(send(acct, cfg, model).body["speed"], "fast", "{case} {model}");
                        }
                    }
                    for acct in [&subscription, &api_key] {
                        for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
                            let prepared = send(acct, &enabled, model);
                            assert!(
                                !get_header(&prepared.headers, "anthropic-beta")
                                    .unwrap_or_default()
                                    .contains("fast-mode-")
                            );
                            assert!(prepared.body.get("speed").is_none());
                        }
                        for model in [
                            "claude-sonnet-5.6",
                            "claude-opus-5.6",
                            "claude-sonnet-5-5",
                            "claude-haiku-4-5-20251001",
                            "claude-opus-4-7",
                            "claude-fable-5-1",
                            "claude-mythos-5-1",
                            "claude-fable-5",
                        ] {
                            assert!(send(acct, &enabled, model).body.get("speed").is_none(), "{case} {model}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn claude_speed_downgrade_names_why_and_leaves_other_speeds_alone() {
        let subscription = oauth_account(Provider::Claude);
        let api_key = claude_account();
        let cfg = Config::default();
        let fast = json!({"speed": "fast"});
        assert_eq!(
            claude_speed_downgrade(&subscription, &cfg, "claude-opus-5-5", &fast),
            Some("speed_fast_subscription")
        );
        assert_eq!(
            claude_speed_downgrade(&api_key, &cfg, "claude-sonnet-5-5", &fast),
            Some("speed_fast_unsupported_model")
        );
        assert_eq!(claude_speed_downgrade(&api_key, &cfg, "claude-opus-5-5", &fast), None);
        let day = |date: &str| chrono::DateTime::parse_from_rfc3339(date).unwrap().with_timezone(&chrono::Utc);
        assert!(claude_fast_model("claude-opus-4-8", day("2026-11-29T23:59:59Z")));
        assert!(!claude_fast_model("claude-opus-4-8", day("2026-11-30T00:00:00Z")));
        assert!(claude_fast_model("claude-opus-5-5", day("2027-06-01T00:00:00Z")));
        for model in ["claude-fable-5-2", "CLAUDE-MYTHOS-5-2"] {
            assert!(claude_fast_model(model, day("2027-06-01T00:00:00Z")), "{model}");
        }
        for model in ["claude-fable-5-1", "claude-mythos-5-1", "claude-fable-5", "claude-mythos-preview"] {
            assert!(!claude_fast_model(model, day("2026-11-09T00:00:00Z")), "{model}");
        }
        for body in [json!({}), json!({"speed": "standard"}), json!({"speed": 1})] {
            assert_eq!(claude_speed_downgrade(&subscription, &cfg, "claude-sonnet-5-5", &body), None);
        }
        let prepared = prepare(
            &Target { model: "claude-opus-5-5", ..test_target(&subscription, &cfg, &HeaderMap::new()) },
            json!({"speed": "standard", "messages": []}),
        );
        assert_eq!(prepared.body["speed"], "standard");
    }

    #[test]
    fn configured_claude_headers_cannot_replace_selected_identity_or_authentication() {
        let mut acct = oauth_account(Provider::Claude);
        std::sync::Arc::get_mut(&mut acct).unwrap().headers = [
            ("Authorization", "synthetic-operator-token-A"),
            ("x-api-key", "synthetic-operator-key-A"),
            ("x-claude-code-session-id", "operator-session-A"),
            ("anthropic-beta", "operator-beta"),
            ("user-agent", "operator-agent"),
            ("x-client-request-id", "operator-request"),
            ("x-gateway-key", "synthetic-operator-gateway-key"),
            ("x-provider-feature", "operator-feature"),
        ]
        .into_iter()
        .map(|(name, value)| (name.into(), value.into()))
        .collect();
        let cfg = Config::default();
        let headers = request_headers(&[("user-agent", CC_USER_AGENT), ("x-client-request-id", "native-request")]);
        let prepared = prepare(&test_target(&acct, &cfg, &headers), json!({"messages":[]}));
        assert_eq!(get_header(&prepared.headers, "authorization"), Some("Bearer synthetic-selected-token-B"));
        assert_eq!(get_header(&prepared.headers, "x-api-key"), None);
        assert_eq!(
            get_header(&prepared.headers, "x-claude-code-session-id"),
            Some("11111111-2222-4333-8444-555555555555")
        );
        assert_eq!(get_header(&prepared.headers, "anthropic-beta"), Some("oauth-2025-04-20"));
        assert_eq!(get_header(&prepared.headers, "user-agent"), Some(CC_USER_AGENT));
        assert_eq!(get_header(&prepared.headers, "x-client-request-id"), Some("native-request"));
        assert_eq!(get_header(&prepared.headers, "x-gateway-key"), None);
        assert_eq!(get_header(&prepared.headers, "x-provider-feature"), Some("operator-feature"));
    }

    #[test]
    fn generated_claude_profile_drops_foreign_sdk_headers_but_keeps_betas_and_explicit_extensions() {
        let acct = oauth_account(Provider::Claude);
        let mut cfg = Config::default();
        cfg.upstream_header_allowlist.insert("claude".into(), vec!["x-provider-feature".into()]);
        let headers = request_headers(&[
            ("user-agent", "anthropic-python/1.0.0"),
            ("x-stainless-async", "async:asyncio"),
            ("x-stainless-read-timeout", "30"),
            ("x-claude-code-helper", "foreign-helper"),
            ("anthropic-custom-feature", "foreign-feature"),
            ("anthropic-beta", " effort-2026-10-01 ,custom-beta"),
            ("x-provider-feature", "explicit-feature"),
        ]);
        let prepared =
            prepare(&test_target(&acct, &cfg, &headers), json!({"messages":[],"output_config":{"effort":"high"}}));
        for name in
            ["x-stainless-async", "x-stainless-read-timeout", "x-claude-code-helper", "anthropic-custom-feature"]
        {
            assert_eq!(get_header(&prepared.headers, name), None);
        }
        assert_eq!(get_header(&prepared.headers, "x-stainless-lang"), Some("js"));
        assert_eq!(get_header(&prepared.headers, "x-stainless-runtime"), Some("node"));
        assert_eq!(get_header(&prepared.headers, "x-provider-feature"), Some("explicit-feature"));
        let beta = get_header(&prepared.headers, "anthropic-beta").unwrap();
        assert!(beta.starts_with(" effort-2026-10-01 ,custom-beta"));
        assert!(!beta.contains("effort-2025-11-24"));
    }

    #[test]
    fn intentional_gateway_credentials_survive_custom_routes_and_never_come_from_the_caller() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            openai_compatibility: vec![crate::config::CompatEntry {
                name: "gateway".into(),
                base_url: "https://gateway.example.invalid/v1".into(),
                api_keys: vec!["FAKE_OPERATOR_KEY".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let mut acct = pool.all().remove(0);
        drop(pool);
        std::sync::Arc::get_mut(&mut acct).unwrap().headers = [
            ("CF-Access-Client-Id".into(), "FAKE_OPERATOR_ID".into()),
            ("CF-Access-Client-Secret".into(), "FAKE_OPERATOR_SECRET".into()),
            ("x-portkey-api-key".into(), "FAKE_OPERATOR_GATEWAY".into()),
        ]
        .into_iter()
        .collect();
        let headers = request_headers(&[
            ("cf-access-client-secret", "FAKE_CALLER_SECRET"),
            ("x-portkey-api-key", "FAKE_CALLER_GATEWAY"),
        ]);
        let cfg = Config::default();
        let prepared = prepare(&test_target(&acct, &cfg, &headers), json!({"messages":[]}));
        assert_eq!(get_header(&prepared.headers, "cf-access-client-secret"), Some("FAKE_OPERATOR_SECRET"));
        assert_eq!(get_header(&prepared.headers, "x-portkey-api-key"), Some("FAKE_OPERATOR_GATEWAY"));
        assert!(!prepared.headers.iter().any(|(_, value)| value.contains("FAKE_CALLER")));
        for provider in [Provider::Claude, Provider::Codex] {
            assert!(!custom_header_allowed(provider, true, "cf-access-client-secret"));
            assert!(custom_header_allowed(provider, false, "cf-access-client-secret"));
        }
    }

    #[test]
    fn codex_repairs_only_translated_schema_and_ids() {
        let acct = oauth_account(Provider::Codex);
        let cfg = Config::default();
        let headers = HeaderMap::new();
        let mut target = test_target(&acct, &cfg, &headers);
        let branches: Vec<_> = (0..8).map(|i| json!({"const":i,"title":"option"})).collect();
        let id = format!("call_{}", "a".repeat(90));
        let body = json!({"input":[
            {"type":"function_call","call_id":id,"name":"run","arguments":"{}"},
            {"type":"function_call_output","call_id":id,"output":"ok"},
            {"type":"item_reference","id":id},
            {"type":"function_call","call_id":"short"}
        ],"tools":[{"type":"function","name":"run","parameters":{
            "type":"object","properties":{
                "choice":{"oneOf":branches},
                "uniqueItems":{"type":"array","uniqueItems":true,"items":{"anyOf":branches}},
                "text":{"pattern":r"^\p{L}+$"},"other":{"pattern":"^[a-z]+$"},"escaped":{"pattern":r"\\p{L}"},
                "num":{"maximum":u64::MAX,"minimum":i64::MIN,"exclusiveMinimum":-1e30},
                "literal":{"default":{"uniqueItems":true}},
                "small":{"oneOf":&branches[..7]}
            }
        }}],"reasoning":{"effort":"disabled"}});
        let native = prepare(&target, body.clone()).body;
        for key in ["input", "tools", "reasoning"] {
            assert_eq!(native[key], body[key]);
        }
        target.passthrough = false;
        let clean = prepare(&target, body).body;
        let items = &clean["input"];
        assert_eq!(items[0]["call_id"].as_str().unwrap().len(), 64);
        assert_eq!(items[0]["call_id"], items[1]["call_id"]);
        assert_eq!(items[2]["id"], items[0]["call_id"]);
        assert_eq!(items[3]["call_id"], "short");
        let props = &clean["tools"][0]["parameters"]["properties"];
        assert_eq!(props["choice"], json!({"enum":[0,1,2,3,4,5,6,7]}));
        assert_eq!(props["uniqueItems"]["items"], props["choice"]);
        assert!(props["uniqueItems"].get("uniqueItems").is_none());
        assert_eq!(props["text"], json!({}));
        assert_eq!(props["other"]["pattern"], "^[a-z]+$");
        assert_eq!(props["escaped"]["pattern"], r"\\p{L}");
        assert_eq!(props["num"], json!({"minimum":i64::MIN}));
        assert_eq!(props["literal"]["default"]["uniqueItems"], true);
        assert!(props["small"]["oneOf"].is_array());
    }

    #[test]
    fn search_replay_requires_undeclared_standard_search_history() {
        let search = json!({"type":"web_search_call"});
        for mut body in [
            json!({"input":"web_search_call"}),
            json!({"input":[search],"tools":[{"type":"web_search"}]}),
            json!({"input":[search,{"type":"additional_tools","tools":[]}]}),
            json!({"input":[search],"additional_tools":[]}),
        ] {
            let before = body.clone();
            assert!(!repair_search_replay(&mut body));
            assert_eq!(body, before);
        }
    }

    #[test]
    fn codex_stream_options_preserve_summary_delivery_on_http_and_websocket() {
        let original = json!({"input":"hello","stream_options":{"reasoning_summary_delivery":"sequential_cutoff","include_usage":true,"unsupported":1},
            "client_metadata":{"turn_id":"turn", "workspace":"permitted-workspace"}, "generate":false});
        let acct = oauth_account(Provider::Codex);
        let cfg = Config::default();
        let headers = HeaderMap::new();
        let prepared = prepare(&test_target(&acct, &cfg, &headers), original.clone());
        let mut websocket = original.clone();
        sanitize_codex_body(&mut websocket, "gpt-6.1-sol", true);
        order_codex_body(&mut websocket);
        for body in [&prepared.body, &websocket] {
            assert_eq!(body["stream_options"], json!({"reasoning_summary_delivery":"sequential_cutoff"}));
            assert_eq!(body["client_metadata"], original["client_metadata"]);
        }
        assert_eq!(websocket["generate"], false);
        assert!(prepared.body.get("generate").is_none());
        for websocket in [false, true] {
            for options in [json!({"include_usage":true}), Value::Null, json!(true)] {
                let mut body = json!({"input":[],"stream_options":options});
                sanitize_codex_body(&mut body, "gpt-6.1-sol", websocket);
                assert!(body.get("stream_options").is_none());
            }
        }
    }

    #[test]
    fn codex_http_and_websocket_share_safe_custom_headers_residency_and_selected_identity() {
        let mut acct = oauth_account(Provider::Codex);
        std::sync::Arc::get_mut(&mut acct).unwrap().headers = [
            ("Authorization", "synthetic-operator-token-A"),
            ("chatgpt-account-id", "operator-account-A"),
            ("session-id", "operator-session-A"),
            ("session_id", "operator-session-A"),
            ("user-agent", "operator-agent"),
            ("originator", "operator-originator"),
            ("version", "999.0.0"),
            ("x-api-key", "synthetic-operator-key"),
            ("x-gateway-key", "synthetic-operator-gateway-key"),
            ("x-forwarded-user", "operator-private-user"),
            ("x-provider-feature", "operator-feature"),
            ("x-provider-nominated", "operator-nominated"),
            ("openai-beta", "operator-beta"),
            ("x-codex-routing-hint", "model=operator-spoof"),
            ("content-encoding", "gzip"),
            (CODEX_RESIDENCY, "eu"),
            ("x-bad-value", "not\na header"),
        ]
        .into_iter()
        .map(|(name, value)| (name.into(), value.into()))
        .collect();
        let mut cfg = Config::default();
        cfg.upstream_header_allowlist.insert(
            "codex".into(),
            vec![
                "x-client-feature".into(),
                "chatgpt-account-id".into(),
                "x-codex-routing-hint".into(),
                "content-encoding".into(),
            ],
        );
        let headers = request_headers(&[
            ("user-agent", CODEX_USER_AGENT),
            ("originator", CODEX_ORIGINATOR),
            ("version", CODEX_VERSION),
            ("authorization", "Bearer SYNTHETIC_GATEWAY_CREDENTIAL"),
            ("chatgpt-account-id", "caller-account-A"),
            ("session_id", "caller-session-A"),
            ("session-id", "caller-session-A"),
            (CODEX_RESIDENCY, "us"),
            ("x-client-feature", "approved-extension"),
            ("x-codex-routing-hint", "model=caller-spoof;tier=fast"),
            ("content-encoding", "br"),
            ("thread-id", "native-thread"),
            ("x-codex-window-id", "native-window"),
            ("x-codex-turn-metadata", "native-turn"),
            ("x-provider-nominated", "caller-nominated"),
            ("connection", "X-Provider-Nominated"),
            ("x-gateway-key", "SYNTHETIC_GATEWAY_CREDENTIAL"),
        ]);
        let target = test_target(&acct, &cfg, &headers);
        let prepared = prepare(&target, json!({"input":[],"prompt_cache_key":"unrelated-cache-key"}));
        let (url, mut websocket) = codex_ws_url(&acct, &cfg, &headers, target.model, None);
        bind_codex_session(&mut websocket, target.provider_session.unwrap());
        assert_eq!(url, "wss://chatgpt.com/backend-api/codex/responses");
        for outbound in [&prepared.headers, &websocket] {
            for (name, value) in [
                ("authorization", "Bearer synthetic-selected-token-B"),
                ("chatgpt-account-id", "selected-account-B"),
                ("session-id", "11111111-2222-4333-8444-555555555555"),
                ("x-codex-routing-hint", "model=gpt-6.1-sol"),
                (CODEX_RESIDENCY, "us"),
                ("user-agent", CODEX_USER_AGENT),
                ("originator", CODEX_ORIGINATOR),
                ("version", CODEX_VERSION),
                ("x-provider-feature", "operator-feature"),
                ("x-client-feature", "approved-extension"),
                ("thread-id", "native-thread"),
                ("x-codex-window-id", "native-window"),
                ("x-codex-turn-metadata", "native-turn"),
            ] {
                assert_eq!(get_header(outbound, name), Some(value), "{name}");
                assert_eq!(outbound.iter().filter(|(key, _)| key.eq_ignore_ascii_case(name)).count(), 1, "{name}");
            }
            for name in [
                "session_id",
                "content-encoding",
                "x-api-key",
                "x-gateway-key",
                "x-forwarded-user",
                "x-provider-nominated",
                "connection",
                "x-bad-value",
            ] {
                assert_eq!(get_header(outbound, name), None, "{name}");
            }
        }
        assert_eq!(get_header(&websocket, "openai-beta"), Some(CODEX_WS_BETA));
        let mut http = prepared.headers;
        http.retain(|(name, _)| name != "content-type" && name != "accept");
        websocket.retain(|(name, _)| name != "openai-beta");
        http.sort();
        websocket.sort();
        assert_eq!(http, websocket);
        assert_eq!(prepared.body["prompt_cache_key"], "unrelated-cache-key");
    }

    #[test]
    fn codex_api_key_transports_preserve_safe_headers_and_replace_caller_credentials() {
        let acct = oauth_account(Provider::Codex);
        *acct.cred.write() = Credential::ApiKey { key: "synthetic-selected-api-key-B".into(), base_url: None };
        let cfg = Config::default();
        let headers = request_headers(&[
            ("authorization", "Bearer caller-key-A"),
            ("x-api-key", "caller-key-A"),
            ("chatgpt-account-id", "caller-account-A"),
            ("x-codex-turn-state", "preserved"),
            (CODEX_RESIDENCY, "us"),
        ]);
        let prepared = prepare(&test_target(&acct, &cfg, &headers), json!({"input":[]}));
        let (_, websocket) = codex_ws_url(&acct, &cfg, &headers, "gpt-6.1-sol", None);
        for outbound in [&prepared.headers, &websocket] {
            assert_eq!(get_header(outbound, "authorization"), Some("Bearer synthetic-selected-api-key-B"));
            assert_eq!(get_header(outbound, "x-api-key"), None);
            assert_eq!(get_header(outbound, "chatgpt-account-id"), None);
            assert_eq!(get_header(outbound, "x-codex-routing-hint"), None);
            assert_eq!(get_header(outbound, "x-codex-turn-state"), Some("preserved"));
            assert_eq!(get_header(outbound, CODEX_RESIDENCY), Some("us"));
        }
    }

    #[test]
    fn codex_recognition_preserves_desktop_and_legacy_native_identity_on_both_builders() {
        let acct = oauth_account(Provider::Codex);
        let cfg = Config::default();
        for (agent, originator, version) in [
            (
                "Codex Desktop/0.164.0 (Mac OS 26.5.2; arm64) unknown (Codex Desktop; 2026.1024.1)",
                "Codex Desktop",
                Some("0.164.0"),
            ),
            ("codex_cli_rs/0.163.0 (Linux 6.12; x86_64) xterm", "codex_cli_rs", None),
        ] {
            let mut headers = request_headers(&[("user-agent", agent), ("originator", originator)]);
            if let Some(version) = version {
                headers.insert("version", version.parse().unwrap());
            }
            let prepared = prepare(&test_target(&acct, &cfg, &headers), json!({"input":[]}));
            let (_, websocket) = codex_ws_url(&acct, &cfg, &headers, "gpt-6.1-sol", None);
            for outbound in [&prepared.headers, &websocket] {
                assert_eq!(get_header(outbound, "user-agent"), Some(agent));
                assert_eq!(get_header(outbound, "originator"), Some(originator));
                assert_eq!(get_header(outbound, "version"), Some(version.unwrap_or("0.163.0")));
            }
        }
        let headers = request_headers(&[
            ("user-agent", "codex-tui/0.170.0 (Linux 6.12; x86_64) xterm"),
            ("originator", "codex-tui"),
            ("version", "0.170.0"),
            ("connection", "USER-AGENT"),
        ]);
        let prepared = prepare(&test_target(&acct, &cfg, &headers), json!({"input":[]}));
        let (_, websocket) = codex_ws_url(&acct, &cfg, &headers, "gpt-6.1-sol", None);
        for outbound in [&prepared.headers, &websocket] {
            assert_eq!(get_header(outbound, "user-agent"), Some(CODEX_USER_AGENT));
            assert_eq!(get_header(outbound, "originator"), Some(CODEX_ORIGINATOR));
            assert_eq!(get_header(outbound, "version"), Some(CODEX_VERSION));
        }
    }

    #[test]
    fn codex_configured_residency_fills_absence_and_connection_nominations_stay_filtered() {
        let mut acct = oauth_account(Provider::Codex);
        std::sync::Arc::get_mut(&mut acct).unwrap().headers.insert(CODEX_RESIDENCY.into(), "us".into());
        let cfg = Config::default();
        for nominated in [false, true] {
            let headers = if nominated {
                request_headers(&[
                    ("connection", "x-codex-turn-state, X-OpenAI-Internal-Codex-Residency"),
                    ("x-codex-turn-state", "private-nominated-state"),
                    (CODEX_RESIDENCY, "us"),
                ])
            } else {
                HeaderMap::new()
            };
            let prepared = prepare(&test_target(&acct, &cfg, &headers), json!({"input":[]}));
            let (_, websocket) = codex_ws_url(&acct, &cfg, &headers, "gpt-6.1-sol", None);
            for outbound in [&prepared.headers, &websocket] {
                assert_eq!(get_header(outbound, CODEX_RESIDENCY), if nominated { None } else { Some("us") });
                assert_eq!(get_header(outbound, "x-codex-turn-state"), None);
            }
        }
    }

    #[test]
    fn codex_explicit_sessions_replace_aliases_without_changing_cache_and_background_gets_fresh_uuid() {
        let acct = oauth_account(Provider::Codex);
        let cfg = Config::default();
        let headers = request_headers(&[("session_id", "caller-session"), ("session-id", "other-caller-session")]);
        let mut target = test_target(&acct, &cfg, &headers);
        target.cache_key = Some("shared-cache");
        let prepared = prepare(&target, json!({"input":[]}));
        assert_eq!(get_header(&prepared.headers, "session-id"), target.provider_session);
        assert_eq!(get_header(&prepared.headers, "session_id"), None);
        assert_eq!(prepared.body["prompt_cache_key"], "shared-cache");
        let headers = HeaderMap::new();
        let mut target = test_target(&acct, &cfg, &headers);
        target.provider_session = None;
        target.cache_key = Some("shared-cache");
        let mut sessions = HashSet::new();
        for _ in 0..2 {
            let prepared = prepare(&target, json!({"input":[]}));
            let session = get_header(&prepared.headers, "session-id").unwrap();
            assert!(uuid::Uuid::parse_str(session).is_ok());
            assert_ne!(session, acct.session_id);
            assert_ne!(session, "shared-cache");
            assert!(sessions.insert(session.to_string()));
        }
    }

    #[test]
    fn residency_validation_rejects_malformed_conflicting_and_hop_by_hop_requirements() {
        assert_eq!(residency_requirement(&HeaderMap::new()).unwrap(), None);
        assert_eq!(
            residency_requirement(&request_headers(&[(CODEX_RESIDENCY, "us"), (CODEX_RESIDENCY, "us")])).unwrap(),
            Some("us".into())
        );
        assert!(residency_requirement(&request_headers(&[(CODEX_RESIDENCY, "us"), (CODEX_RESIDENCY, "eu")])).is_err());
        assert!(
            residency_requirement(&request_headers(&[
                (CODEX_RESIDENCY, "us"),
                ("connection", "keep-alive, X-OpenAI-Internal-Codex-Residency")
            ]))
            .is_err()
        );
        for value in ["", " ", " us", "us ", "us,eu", "us,us", "US", "../us", "us eu", "-us", "us-", "region=us"] {
            let error = residency_requirement(&request_headers(&[(CODEX_RESIDENCY, value)])).unwrap_err();
            assert_eq!(error, "Invalid Codex residency requirement");
        }
        let mut headers = HeaderMap::new();
        headers.insert(CODEX_RESIDENCY, axum::http::HeaderValue::from_bytes(b"\xff").unwrap());
        assert!(residency_requirement(&headers).is_err());
    }

    #[test]
    fn extension_validation_never_authorizes_private_or_reserved_names() {
        for provider in [Provider::Claude, Provider::Codex] {
            for name in [
                "Authorization",
                "x-private-feature",
                "anthropic-access-token",
                "x-forwarded-user",
                "cf-connecting-ip",
                "x-gateway-key",
                "connection",
                "session-id",
                "session_id",
                "chatgpt-account-id",
                "x-claude-code-session-id",
                "user-agent",
                "not a header",
            ] {
                assert!(!header_extension_allowed(provider, name), "{name}");
            }
            assert!(header_extension_allowed(provider, "x-provider-feature"));
        }
        assert!(!header_extension_allowed(Provider::Claude, CODEX_RESIDENCY));
        assert!(header_extension_allowed(Provider::Codex, CODEX_RESIDENCY));
    }

    #[test]
    fn where_a_client_is_never_reaches_a_provider() {
        for name in [
            "x-forwarded-for",
            "forwarded",
            "x-real-ip",
            "tailscale-user-login",
            "tailscale-user-name",
            "x-fusebox-source",
        ] {
            assert!(!forwardable(name), "{name}");
        }
        assert!(forwardable("anthropic-version"));
    }

    #[test]
    fn muse_wonder_native_and_translated_reasoning_agree_without_selecting_full() {
        let cfg = Config::parse("auth-dir: /nonexistent\nmeta-api-key:\n  - api-key: synthetic-meta\n").unwrap();
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        let headers = HeaderMap::new();
        let opts = crate::formats::responses::BuildOpts {
            chatgpt_backend: false,
            custom_tools: false,
            default_reasoning: false,
            ..Default::default()
        };
        for (model, effort, expected) in [
            ("muse-wonder-1.0", "max", "max"),
            ("muse-wonder-full-1.0", "max", "max"),
            ("muse-wonder-1.0", "none", "minimal"),
            ("muse-wonder-full-1.0", "none", "minimal"),
            ("muse-wonder-1.0", "high", "high"),
            ("muse-ember-1.0", "max", "max"),
            ("muse-ember-1.0", "none", "minimal"),
            ("muse-spark-1.3", "max", "max"),
            ("muse-spark-1.3-contributor", "max", "xhigh"),
            ("muse-spark-1.2", "max", "xhigh"),
        ] {
            let mut target = test_target(&acct, &cfg, &headers);
            target.model = model;
            let req = crate::ir::Request {
                reasoning: Some(crate::ir::Reasoning {
                    effort: Some(effort.into()),
                    disabled: effort == "none",
                    ..Default::default()
                }),
                ..Default::default()
            };
            let translated = crate::formats::responses::build_request(&req, model, &opts);
            for body in [json!({"input":"hello","reasoning":{"effort":effort}}), translated] {
                let prepared = prepare(&target, body);
                assert_eq!(prepared.url, "https://api.meta.ai/v1/responses");
                assert_eq!(prepared.body["model"], model);
                assert_eq!(prepared.body["reasoning"]["effort"], expected);
            }
        }
    }

    /// Meta takes a prompt cache lifetime (Muse Ember loses its cache after half an hour
    /// without `24h`), so the client's own reaches it. None is added, anything else is
    /// dropped as before, and xAI, which rejects the field, never gets one.
    #[test]
    fn meta_gets_the_clients_own_prompt_cache_lifetime_and_xai_none() {
        let cfg = Config::parse(
            "auth-dir: /nonexistent\nmeta-api-key:\n  - api-key: synthetic-meta\nxai-api-key:\n  - api-key: synthetic-xai\n",
        )
        .unwrap();
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let headers = HeaderMap::new();
        let sent = |provider: Provider, model: &'static str, lifetime: Value| {
            let acct = pool.all().into_iter().find(|a| a.provider == provider).unwrap();
            let mut target = test_target(&acct, &cfg, &headers);
            target.model = model;
            let mut body = json!({"input":"hello"});
            if !lifetime.is_null() {
                body["prompt_cache_retention"] = lifetime;
            }
            prepare(&target, body).body.get("prompt_cache_retention").cloned()
        };
        for lifetime in ["24h", "in_memory"] {
            assert_eq!(sent(Provider::Meta, "muse-ember-1.0", lifetime.into()), Some(lifetime.into()));
            assert_eq!(sent(Provider::Xai, "grok-4.20", lifetime.into()), None);
        }
        assert_eq!(sent(Provider::Meta, "muse-ember-1.0", Value::Null), None, "none is added");
        for other in [json!("1h"), json!(" 24h"), json!(24), json!(true), json!({"ttl":"24h"})] {
            assert_eq!(sent(Provider::Meta, "muse-ember-1.0", other.clone()), None, "{other}");
        }
    }

    #[test]
    fn muse_requests_match_1_4_14_identity() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            meta_api_key: vec![crate::config::KeyEntry { api_key: "test".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        let headers = HeaderMap::new();
        let prepared = prepare(
            &Target {
                acct: &acct,
                cfg: &cfg,
                client_headers: &headers,
                model: "muse-spark-1.3",
                wire: Format::Responses,
                passthrough: false,
                stream: true,
                count_tokens: false,
                cache_key: None,
                provider_session: None,
                cache_defaults: true,
                siwc: None,
            },
            json!({"input":"Reply OK"}),
        );
        assert_eq!(prepared.url, "https://api.meta.ai/v1/responses");
        for (name, expected) in [
            (
                "user-agent",
                "muse-build/1.4.14 (interactive; macos-aarch64; build dec7d7497fecdad135ec5835a8161dbc92e55b58)",
            ),
            ("x-client-id", "tbh:tui"),
            ("x-tbh-agent-role", "main"),
        ] {
            assert_eq!(
                prepared.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str()),
                Some(expected),
                "{name}"
            );
        }
        assert_eq!(prepared.body, json!({"input":"Reply OK","model":"muse-spark-1.3","stream":true}));
    }

    #[test]
    fn grok_subscription_requests_match_1_0_70_identity() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            xai_api_key: vec![crate::config::KeyEntry { api_key: "test".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        *acct.cred.write() =
            Credential::OAuth(crate::accounts::OAuth { access_token: "test".into(), ..Default::default() });
        let headers = HeaderMap::new();
        let prepared = prepare(
            &Target {
                acct: &acct,
                cfg: &cfg,
                client_headers: &headers,
                model: "grok-4",
                wire: Format::Responses,
                passthrough: false,
                stream: true,
                count_tokens: false,
                cache_key: Some("conversation"),
                provider_session: None,
                cache_defaults: true,
                siwc: None,
            },
            json!({"input":"Reply OK"}),
        );
        assert_eq!(prepared.url, "https://cli-chat-proxy.grok.com/v1/responses");
        for (name, expected) in [
            ("x-grok-client-version", "1.0.70"),
            ("user-agent", "grok-pager/1.0.70 grok-shell/1.0.70 (macos; aarch64)"),
            ("x-grok-client-identifier", "grok-shell"),
            ("x-grok-client-mode", "interactive"),
            ("x-xai-token-auth", "xai-grok-cli"),
            ("x-authenticateresponse", "authenticate-response"),
            ("x-grok-conv-id", "conversation"),
        ] {
            assert_eq!(prepared.headers.iter().find(|(key, _)| key == name).unwrap().1, expected, "{name}");
        }
        assert_eq!(prepared.body, json!({"input":"Reply OK","model":"grok-4","stream":true}));
    }

    fn claude_account() -> std::sync::Arc<Account> {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "test".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        pool.all().remove(0)
    }

    #[test]
    fn claude_generated_requests_match_2_1_351_identity() {
        let acct = claude_account();
        *acct.cred.write() = Credential::OAuth(crate::accounts::OAuth {
            access_token: "test".into(),
            refresh_token: String::new(),
            expires_at: None,
            email: None,
            account_id: None,
            base_url: None,
            project_id: None,
            raw: Default::default(),
        });
        let cfg = Config::default();
        let headers = HeaderMap::new();
        let prepared = prepare(
            &Target {
                acct: &acct,
                cfg: &cfg,
                client_headers: &headers,
                model: "claude-sonnet-4-6",
                wire: Format::Claude,
                passthrough: false,
                stream: true,
                count_tokens: false,
                cache_key: None,
                provider_session: None,
                cache_defaults: true,
                siwc: None,
            },
            json!({"messages":[{"role":"user","content":"Reply OK"}]}),
        );
        assert_eq!(
            prepared.headers.iter().find(|(name, _)| name == "user-agent").unwrap().1,
            "claude-cli/2.1.351 (external, cli)"
        );
        // 2.1.351 keeps 2.1.318's salt and samples; only the version in the hash moves.
        assert_eq!(
            prepared.body["system"][0]["text"],
            "x-anthropic-billing-header: cc_version=2.1.351.530; cc_entrypoint=cli;"
        );
    }

    #[test]
    fn claude_cloak_preserves_four_caller_breakpoints_and_ttl_order() {
        let mut body = json!({
            "tools":[{"name":"lookup","input_schema":{"type":"object"},"cache_control":{"type":"ephemeral","ttl":"1h"}}],
            "system":[
                {"type":"text","text":"stable instructions","cache_control":{"type":"ephemeral","ttl":"1h"}},
                {"type":"text","text":"brief instructions","cache_control":{"type":"ephemeral","ttl":"5m"}}
            ],
            "messages":[{"role":"user","content":[{"type":"text","text":"question","cache_control":{"type":"ephemeral"}}]}]
        });
        cloak_body(&mut body, false, true);
        assert!(body["system"][1]["cache_control"].is_null());
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0]["text"], "<system-reminder>\nstable instructions\n</system-reminder>");
        assert_eq!(blocks[0]["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
        assert_eq!(blocks[1]["cache_control"], json!({"type":"ephemeral","ttl":"5m"}));
        assert_eq!(blocks[2]["cache_control"], json!({"type":"ephemeral"}));
        assert_eq!(body["tools"][0]["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
    }

    #[test]
    fn claude_cloak_respects_automatic_caching_and_retains_default_when_unconfigured() {
        let request = json!({"system":"instructions","messages":[{"role":"user","content":"question"}]});
        let mut automatic = request.clone();
        automatic["cache_control"] = json!({"type":"ephemeral","ttl":"1h"});
        cloak_body(&mut automatic, false, true);
        assert!(automatic["system"][1]["cache_control"].is_null());
        assert_eq!(automatic["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
        let mut default = request.clone();
        cloak_body(&mut default, false, true);
        assert_eq!(default["system"][1]["cache_control"], json!({"type":"ephemeral"}));
        // The conversation, which now holds the caller's instructions, is cached too.
        assert_eq!(default["cache_control"], json!({"type":"ephemeral"}));
        assert_eq!(default["messages"][0]["content"][0]["text"], "<system-reminder>\ninstructions\n</system-reminder>");
        assert!(default["messages"][0]["content"][0]["cache_control"].is_null());
        // Token counting has nothing to cache.
        let mut counted = request;
        cloak_body(&mut counted, true, true);
        assert!(counted["cache_control"].is_null());
    }

    #[test]
    fn translated_automatic_cache_covers_instructions_after_cloaking() {
        let original = json!({"instructions":"stable instructions","input":"question"});
        let req = crate::formats::responses::parse_request(&original).unwrap();
        let mut body = crate::formats::claude::build_request(&req, "claude-sonnet-5-5");
        crate::formats::claude::apply_translated_cache_policy(&original, &mut body);
        cloak_body(&mut body, false, true);
        assert_eq!(body["cache_control"], json!({"type":"ephemeral"}));
        assert!(body["system"][1]["cache_control"].is_null());
        assert_eq!(
            body["messages"][0]["content"][0]["text"],
            "<system-reminder>\nstable instructions\n</system-reminder>"
        );
        assert_eq!(body["messages"][0]["content"][1]["text"], "question");
    }

    #[test]
    fn claude_cloak_does_not_move_long_ttl_after_short_cached_tool_result() {
        let mut body = json!({
            "system":[{"type":"text","text":"instructions","cache_control":{"type":"ephemeral","ttl":"1h"}}],
            "messages":[
                {"role":"assistant","content":[{"type":"tool_use","id":"tool_1","name":"lookup","input":{}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"tool_1","content":"result","cache_control":{"type":"ephemeral"}}]}
            ]
        });
        let messages = body["messages"].clone();
        cloak_body(&mut body, false, true);
        assert_eq!(body["messages"], messages);
        assert_eq!(body["system"][2]["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
        assert_eq!(body["system"][2]["text"], "<system-reminder>\ninstructions\n</system-reminder>");
    }

    #[test]
    fn claude_cloak_preserves_ttl_order_before_assistant_and_identity_markers() {
        let mut body = json!({
            "system":[{"type":"text","text":"instructions","cache_control":{"type":"ephemeral","ttl":"1h"}}],
            "messages":[
                {"role":"assistant","content":[{"type":"tool_use","id":"tool_1","name":"lookup","input":{},"cache_control":{"type":"ephemeral"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"tool_1","content":"result"}]}
            ]
        });
        let messages = body["messages"].clone();
        cloak_body(&mut body, false, true);
        assert_eq!(body["messages"], messages);
        assert_eq!(body["system"][2]["cache_control"]["ttl"], "1h");

        let mut body = json!({
            "system":[
                {"type":"text","text":"instructions","cache_control":{"type":"ephemeral","ttl":"1h"}},
                {"type":"text","text":CC_IDENTITY,"cache_control":{"type":"ephemeral"}}
            ],
            "messages":[{"role":"user","content":"question"}]
        });
        cloak_body(&mut body, false, true);
        assert_eq!(body["system"][1]["cache_control"]["ttl"], "1h");
        assert_eq!(body["system"][2]["text"], CC_IDENTITY);
        assert_eq!(body["system"][2]["cache_control"], json!({"type":"ephemeral"}));
        assert_eq!(body["messages"][0]["content"], json!([{"type":"text","text":"question"}]));
    }

    #[test]
    fn claude_native_code_preserves_cache_controls_without_cloaking() {
        let acct = claude_account();
        *acct.cred.write() = Credential::OAuth(crate::accounts::OAuth {
            access_token: "test".into(),
            refresh_token: String::new(),
            expires_at: None,
            email: None,
            account_id: None,
            base_url: None,
            project_id: None,
            raw: Default::default(),
        });
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", CC_USER_AGENT.parse().unwrap());
        let cfg = Config::default();
        let body = json!({
            "model":"claude-sonnet-4-6",
            "cache_control":{"type":"ephemeral","ttl":"1h"},
            "system":[{"type":"text","text":"instructions","cache_control":{"type":"ephemeral","ttl":"1h"}}],
            "messages":[{"role":"user","content":"question"}]
        });
        let prepared = prepare(
            &Target {
                acct: &acct,
                cfg: &cfg,
                client_headers: &headers,
                model: "claude-sonnet-4-6",
                wire: Format::Claude,
                passthrough: true,
                stream: false,
                count_tokens: false,
                cache_key: None,
                provider_session: None,
                cache_defaults: true,
                siwc: None,
            },
            body.clone(),
        );
        let mut actual = prepared.body.clone();
        actual.as_object_mut().unwrap().remove("metadata");
        assert_eq!(actual, body);
    }

    #[test]
    fn claude_cloak_adds_no_breakpoints_when_the_caller_marked_a_nested_block() {
        let mut body = json!({"system":"instructions","messages":[
            {"role":"assistant","content":[{"type":"tool_use","id":"t","name":"lookup","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":[
                {"type":"text","text":"result","cache_control":{"type":"ephemeral"}}
            ]}]}
        ]});
        cloak_body(&mut body, false, true);
        assert!(body["cache_control"].is_null());
        assert!(body["system"][1]["cache_control"].is_null());
    }

    #[test]
    fn claude_cloak_keeps_instructions_without_a_user_turn() {
        let mut body = json!({"system":[{"type":"text","text":"instructions","cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[]});
        cloak_body(&mut body, false, true);
        assert_eq!(body["system"][2]["text"], "<system-reminder>\ninstructions\n</system-reminder>");
        assert_eq!(body["system"][2]["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
    }

    #[test]
    fn strict_chat_templates_are_opted_in_per_provider_for_translations() {
        let source = json!({"instructions":"base", "input":[
            {"role":"developer","content":"permissions"},
            {"role":"user","content":"agents"},
            {"role":"user","content":"prompt"}
        ]});
        let translated = crate::formats::chat::build_request(
            &crate::formats::responses::parse_request(&source).unwrap(),
            "local-model",
        );
        let headers = HeaderMap::new();
        for strict in [false, true] {
            let cfg = Config {
                auth_dir: "/nonexistent".into(),
                openai_compatibility: vec![crate::config::CompatEntry {
                    name: "local".into(),
                    base_url: "http://localhost:11434/v1".into(),
                    strict_chat_template: strict,
                    ..Default::default()
                }],
                ..Default::default()
            };
            let pool = crate::accounts::Pool::default();
            pool.reload(&cfg);
            let acct = pool.all().remove(0);
            for passthrough in [false, true] {
                let prepared = prepare(
                    &Target {
                        acct: &acct,
                        cfg: &cfg,
                        client_headers: &headers,
                        model: "local-model",
                        wire: Format::Chat,
                        passthrough,
                        stream: true,
                        count_tokens: false,
                        cache_key: None,
                        provider_session: None,
                        cache_defaults: true,
                        siwc: None,
                    },
                    translated.clone(),
                );
                if strict && !passthrough {
                    assert_eq!(
                        prepared.body["messages"],
                        json!([
                            {"role":"system","content":"base\n\npermissions"},
                            {"role":"user","content":"agents\n\nprompt"}
                        ])
                    );
                } else {
                    assert_eq!(prepared.body["messages"], translated["messages"]);
                }
            }
        }
    }

    #[test]
    fn codex_system_roles_become_developer_without_moving_cache_boundaries() {
        let original = json!({"messages":[
            {"role":"system","content":"base"},
            {"role":"developer","content":"permissions"},
            {"role":"user","content":"question"},
            {"role":"system","content":[{"type":"text","text":"late", "prompt_cache_breakpoint":{"mode":"explicit","ttl":"12h"}}]},
            {"role":"user","content":"next"}
        ]});
        let translated = crate::formats::responses::build_request(
            &crate::formats::chat::parse_request(&original).unwrap(),
            "gpt-6.1-sol",
            &crate::formats::responses::BuildOpts {
                chatgpt_backend: true,
                custom_tools: true,
                default_reasoning: true,
                ..Default::default()
            },
        );
        assert_eq!(translated["input"][0]["role"], "system", "public Responses keeps original roles");
        for websocket in [false, true] {
            let mut body = translated.clone();
            sanitize_codex_body(&mut body, "gpt-6.1-sol", websocket);
            let mut expected = translated["input"].clone();
            expected[0]["role"] = "developer".into();
            expected[3]["role"] = "developer".into();
            assert_eq!(body["input"], expected);
            let mut native = json!({"input":[{"role":"system","content":"native"}]});
            sanitize_codex_body(&mut native, "gpt-6.1-sol", websocket);
            assert_eq!(native["input"][0]["role"], "developer");
        }
    }

    #[test]
    fn codex_bodies_follow_codex_field_order_and_keep_websocket_fields() {
        let mut body = json!({"input": [], "instructions": "", "text": {"format": {"type": "text"}},
            "prompt_cache_options": {"retention": "24h"}, "prompt_cache_key": "k", "x-extra": 1, "stream": true,
            "model": "m", "type": "response.create", "store": false, "generate": false, "previous_response_id": "r"});
        sanitize_codex_body(&mut body, "gpt-6.1-sol", true);
        order_codex_body(&mut body);
        let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "type",
                "model",
                "stream",
                "previous_response_id",
                "input",
                "store",
                "prompt_cache_key",
                "prompt_cache_options",
                "text",
                "generate",
                "x-extra"
            ]
        );
        let mut http = json!({"generate": false, "previous_response_id": "r", "input": []});
        sanitize_codex_body(&mut http, "gpt-6.1-sol", false);
        assert!(http.get("generate").is_none() && http.get("previous_response_id").is_none());
    }

    #[test]
    fn codex_routing_hint_matches_model_tier_guardian_and_transport_rules() {
        let acct = oauth_account(Provider::Codex);
        let cfg = Config::default();

        // Upstream model (not caller alias) and non-empty service_tier drive the hint.
        let headers = HeaderMap::new();
        let mut target = test_target(&acct, &cfg, &headers);
        target.model = "gpt-6-astra";
        target.passthrough = false;
        let prepared = prepare(&target, json!({"model": "alias-name", "service_tier": "priority", "input": []}));
        assert_eq!(get_header(&prepared.headers, "x-codex-routing-hint"), Some("model=gpt-6-astra;tier=priority"));

        // Empty or missing service_tier omits `;tier=`.
        let prepared_empty_tier = prepare(&target, json!({"model": "alias-name", "service_tier": "  ", "input": []}));
        assert_eq!(get_header(&prepared_empty_tier.headers, "x-codex-routing-hint"), Some("model=gpt-6-astra"));

        // Guardian reviewer requests omit the hint and never forward x-codex-guardian.
        let guardian = request_headers(&[("x-codex-guardian", "reviewer")]);
        let prepared_guardian = prepare(
            &test_target(&acct, &cfg, &guardian),
            json!({"model": "gpt-6.1-sol", "service_tier": "priority", "input": []}),
        );
        let (_, ws_guardian) = codex_ws_url(&acct, &cfg, &guardian, "gpt-6.1-sol", Some("priority"));
        for outbound in [&prepared_guardian.headers, &ws_guardian] {
            assert_eq!(get_header(outbound, "x-codex-routing-hint"), None);
            assert_eq!(get_header(outbound, "x-codex-guardian"), None);
        }

        // WebSocket handshake carries tier when present.
        let (_, ws_tiered) = codex_ws_url(&acct, &cfg, &headers, "gpt-6-astra", Some("flex"));
        assert_eq!(get_header(&ws_tiered, "x-codex-routing-hint"), Some("model=gpt-6-astra;tier=flex"));

        // Invalid header values or syntax-breaking characters omit the header instead of failing.
        assert_eq!(codex_routing_hint(&headers, "bad\nmodel", None), None);
        assert_eq!(codex_routing_hint(&headers, "   ", Some("priority")), None);
        assert_eq!(codex_routing_hint(&headers, "gpt-6;tier=spoof", None), None);
        assert_eq!(codex_routing_hint(&headers, "gpt-6", Some("fast;x=1")), None);
    }

    #[test]
    fn codex_instructions_are_developer_input_on_both_transports() {
        for websocket in [false, true] {
            let mut body = json!({"instructions": "Follow these rules.", "input": "question"});
            sanitize_codex_body(&mut body, "gpt-6.1-sol", websocket);
            assert!(body.get("instructions").is_none());
            assert_eq!(
                body["input"],
                json!([
                    {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Follow these rules."}]},
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "question"}]}
                ])
            );
            let once = body.clone();
            sanitize_codex_body(&mut body, "gpt-6.1-sol", websocket);
            assert_eq!(body, once, "sanitizing again must not duplicate instructions");
        }
    }

    #[test]
    fn codex_native_developer_input_does_not_gain_an_instructions_field() {
        let input = json!([
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "native instructions"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "question"}]}
        ]);
        for websocket in [false, true] {
            for instructions in [None, Some(Value::Null), Some(json!(""))] {
                let mut body = json!({"input": input});
                if let Some(instructions) = instructions {
                    body["instructions"] = instructions;
                }
                sanitize_codex_body(&mut body, "gpt-6.1-sol", websocket);
                assert!(body.get("instructions").is_none());
                assert_eq!(body["input"], input);
            }
        }
    }

    #[test]
    fn codex_identity_is_the_clients_own_or_the_built_in_release() {
        let get = |h: &[(String, String)], k: &str| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let mut real = HeaderMap::new();
        real.insert("user-agent", "codex-tui/0.170.0 (Linux 6.12; x86_64) xterm (codex-tui; 0.170.0)".parse().unwrap());
        real.insert("originator", "codex-tui".parse().unwrap());
        real.insert("version", "0.170.0".parse().unwrap());
        let h = codex_headers(&real, "t", Some("acct"), true);
        assert_eq!(get(&h, "user-agent").unwrap(), "codex-tui/0.170.0 (Linux 6.12; x86_64) xterm (codex-tui; 0.170.0)");
        assert_eq!(get(&h, "version").unwrap(), "0.170.0");
        assert_eq!(get(&h, "chatgpt-account-id").unwrap(), "acct");
        let other = HeaderMap::new();
        let h = codex_headers(&other, "t", None, true);
        assert_eq!(get(&h, "user-agent").unwrap(), CODEX_USER_AGENT);
        assert_eq!(get(&h, "version").unwrap(), CODEX_VERSION);
        assert_eq!(get(&h, "originator").unwrap(), CODEX_ORIGINATOR);
        assert_eq!(h.iter().filter(|(k, _)| k == "user-agent").count(), 1);
    }

    #[test]
    fn codex_input_strings_become_lists() {
        let mut body = json!({ "input": "hi", "max_output_tokens": 5 });
        sanitize_codex_body(&mut body, "gpt-6-astra", false);
        assert_eq!(body["input"][0]["content"][0]["text"], "hi");
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(body["store"], false);
    }

    #[test]
    fn fingerprint_is_three_hex_chars() {
        let f = cc_fingerprint("hello world, this is a test");
        assert_eq!(f.len(), 3);
        assert!(f.chars().all(|c| c.is_ascii_hexdigit()));
        // Short messages fall back to '0' for missing positions.
        assert_eq!(cc_fingerprint(""), cc_fingerprint("abc"));
    }

    #[test]
    fn bounded_fingerprint_matches_full_utf16_for_unicode_and_short_messages() {
        fn reference(message: &str) -> String {
            let units: Vec<u16> = message.encode_utf16().collect();
            let sampled: Vec<u16> =
                [4usize, 7, 20].iter().map(|&i| units.get(i).copied().unwrap_or(b'0' as u16)).collect();
            let version = crate::clients::version(crate::clients::CLAUDE_CODE);
            let input = format!("{CC_FINGERPRINT_SALT}{}{version}", String::from_utf16_lossy(&sampled));
            hex::encode(Sha256::digest(input.as_bytes()))[..3].to_string()
        }
        // Exercise both halves of astral characters at every sampled position,
        // including a UTF-16 surrogate pair formed by two separated samples.
        for text in ["hello world with enough text", "é中文🦀𐐷x".repeat(30).as_str(), "🦀".repeat(30).as_str()]
        {
            for (end, _) in text.char_indices().chain(std::iter::once((text.len(), '\0'))) {
                assert_eq!(cc_fingerprint(&text[..end]), reference(&text[..end]));
            }
        }
        for padding in 0..24 {
            let text = format!("{}🦀abc𐐷xyz🦀", "a".repeat(padding));
            assert_eq!(cc_fingerprint(&text), reference(&text));
        }
        let long = "prefix with enough text".to_string() + &"é🦀".repeat(200_000);
        assert_eq!(cc_fingerprint(&long), reference(&long));
    }

    fn claude_subscription() -> std::sync::Arc<Account> {
        let acct = oauth_account(Provider::Claude);
        acct.state.lock().credential_identity = acct.cred.read().identity(acct.provider);
        acct
    }

    fn prepare_claude(
        acct: &Account,
        cfg: &Config,
        headers: &HeaderMap,
        passthrough: bool,
        model: &str,
        body: Value,
    ) -> Prepared {
        let mut target = test_target(acct, cfg, headers);
        target.passthrough = passthrough;
        target.model = model;
        prepare(&target, body)
    }

    fn device_of(prepared: &Prepared) -> String {
        let user: Value = serde_json::from_str(prepared.body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        user["device_id"].as_str().unwrap().to_string()
    }

    #[test]
    fn native_claude_code_from_another_machine_gets_its_own_stable_device_id() {
        let acct = claude_subscription();
        let cfg = Config::default();
        let base = acct.device_id.clone();
        let native = |os: Option<&str>, arch: Option<&str>| {
            let mut pairs = vec![("user-agent", CC_USER_AGENT)];
            pairs.extend(os.map(|os| ("x-stainless-os", os)));
            pairs.extend(arch.map(|arch| ("x-stainless-arch", arch)));
            let headers = request_headers(&pairs);
            device_of(&prepare_claude(&acct, &cfg, &headers, true, "claude-sonnet-4-6", json!({"messages":[]})))
        };
        // The default profile and requests without one keep the account's own id.
        assert_eq!(native(Some("MacOS"), Some("arm64")), base);
        assert_eq!(native(Some("darwin"), Some("aarch64")), base);
        assert_eq!(native(None, None), base);
        // Another machine: SHA-256(base \0 os \0 arch), lowercase hex, the same every time.
        let linux = native(Some("Linux"), Some("x64"));
        let expected = hex::encode(Sha256::digest(format!("{base}\0linux\0x64").as_bytes()));
        assert_eq!(linux, expected);
        assert_eq!(linux.len(), 64);
        assert!(linux.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert_eq!(native(Some(" linux "), Some("x86_64")), linux, "spellings of one machine agree");
        assert_ne!(native(Some("Windows"), Some("x64")), linux);
        assert_ne!(native(Some("MacOS"), Some("x64")), base, "an Intel Mac is another machine");
        // A generated (cloaked) request presents the default profile, whatever the caller sends.
        let third_party = request_headers(&[("user-agent", "third-party/1.0"), ("x-stainless-os", "Linux")]);
        let cloaked = prepare_claude(&acct, &cfg, &third_party, true, "claude-sonnet-4-6", json!({"messages":[]}));
        assert_eq!(device_of(&cloaked), base);
        let mut configured = claude_subscription();
        let account = std::sync::Arc::get_mut(&mut configured).unwrap();
        account.headers.insert("x-stainless-os".into(), "Linux".into());
        account.headers.insert("x-stainless-arch".into(), "amd64".into());
        for agent in [CC_USER_AGENT, "third-party/1.0"] {
            let headers = request_headers(&[("user-agent", agent), ("x-stainless-os", "Windows")]);
            let sent = prepare_claude(account, &cfg, &headers, true, "claude-sonnet-4-6", json!({"messages":[]}));
            assert_eq!(get_header(&sent.headers, "x-stainless-os"), Some("Linux"));
            assert_eq!(device_of(&sent), hex::encode(Sha256::digest(format!("{}\0linux\0x64", account.device_id))));
        }
    }

    #[test]
    fn cloaked_count_tokens_carries_no_identity_prompt_timeout_or_messages_betas() {
        let acct = claude_subscription();
        let cfg = Config::default();
        let headers =
            request_headers(&[("user-agent", "third-party/1.0"), ("anthropic-beta", "caller-beta-2026-01-01")]);
        let mut target = test_target(&acct, &cfg, &headers);
        target.count_tokens = true;
        let prepared = prepare(
            &target,
            json!({"system":"be brief","output_config":{"effort":"high","format":{"type":"json_schema"}},
                "messages":[{"role":"user","content":"question"}]}),
        );
        assert!(prepared.url.contains("/v1/messages/count_tokens"));
        let system = prepared.body.get("system");
        assert!(system.is_none(), "no billing or identity prompt: {system:?}");
        let text = prepared.body.to_string();
        assert!(!text.contains("x-anthropic-billing-header") && !text.contains(CC_IDENTITY), "{text}");
        assert_eq!(
            prepared.body["messages"][0]["content"],
            json!([{"type":"text","text":"<system-reminder>\nbe brief\n</system-reminder>"},{"type":"text","text":"question"}])
        );
        assert!(get_header(&prepared.headers, "x-stainless-timeout").is_none());
        let betas: Vec<&str> =
            get_header(&prepared.headers, "anthropic-beta").unwrap().split(',').map(str::trim).collect();
        for beta in ["oauth-2025-04-20", "caller-beta-2026-01-01", "claude-code-20250219", "token-counting-2024-11-01"]
        {
            assert!(betas.contains(&beta), "{beta}: {betas:?}");
        }
        for beta in ["prompt-caching-scope-2026-01-05", "effort-2025-11-24", "structured-outputs-2025-12-15"] {
            assert!(!betas.contains(&beta), "{beta}: {betas:?}");
        }
        // Messages still get the full cloak.
        target.count_tokens = false;
        let messages = prepare(&target, json!({"system":"be brief","messages":[{"role":"user","content":"question"}]}));
        assert_eq!(get_header(&messages.headers, "x-stainless-timeout"), Some("600"));
        assert!(messages.body["system"][0]["text"].as_str().unwrap().starts_with("x-anthropic-billing-header"));
        // Without a user turn, the caller's system text stays the system prompt.
        target.count_tokens = true;
        let alone = prepare(&target, json!({"system":"be brief","messages":[]}));
        assert_eq!(alone.body["system"], json!([{"type":"text","text":"be brief"}]));
    }

    fn signed_history() -> Value {
        json!([
            {"role":"user","content":"first"},
            {"role":"assistant","content":[{"type":"thinking","thinking":"…","signature":"sig-1"},{"type":"text","text":"answer"}]},
            {"role":"user","content":"second"}
        ])
    }

    fn binding(prepared: &Prepared) -> (Value, bool) {
        let beta = get_header(&prepared.headers, "anthropic-beta").unwrap_or_default();
        (prepared.body["thinking"].clone(), beta.split(',').any(|b| b.trim() == CLAUDE_THINKING_BINDING_BETA))
    }

    #[test]
    fn relayed_signed_thinking_on_preserved_thinking_models_drops_mismatched_blocks() {
        let cfg = Config::default();
        let third_party = request_headers(&[("user-agent", "third-party/1.0")]);
        let drop_block = json!({"prefix_mismatch_behavior":"drop_block"});
        for acct in [claude_subscription(), claude_account()] {
            for model in [
                "claude-opus-5-6",
                "claude-sonnet-5-6",
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "claude-haiku-5-5",
                "claude-fable-5-1",
                "claude-fable-5-2",
            ] {
                // Omitted thinking runs adaptive on these models: spelled out, with the binding.
                let omitted =
                    prepare_claude(&acct, &cfg, &third_party, true, model, json!({"messages": signed_history()}));
                assert_eq!(binding(&omitted), (json!({"type":"adaptive","block_binding":drop_block}), true), "{model}");
                let adaptive = json!({"thinking":{"type":"adaptive"},"messages": signed_history()});
                let adaptive = prepare_claude(&acct, &cfg, &third_party, true, model, adaptive);
                assert_eq!(binding(&adaptive).0["block_binding"], drop_block, "{model}");
            }
            // Manual thinking takes it on Opus and Fable, not on Sonnet or Haiku 5.5.
            let enabled = |model| {
                let body = json!({"thinking":{"type":"enabled","budget_tokens":2048},"max_tokens":4096,"messages": signed_history()});
                binding(&prepare_claude(&acct, &cfg, &third_party, true, model, body))
            };
            assert_eq!(enabled("claude-opus-5-5").0["block_binding"], drop_block);
            assert!(enabled("claude-haiku-5-5").0.get("block_binding").is_none());
            // Disabled thinking is never turned on.
            let disabled = json!({"thinking":{"type":"disabled"},"messages": signed_history()});
            let disabled = prepare_claude(&acct, &cfg, &third_party, true, "claude-haiku-5-5", disabled);
            assert_eq!(binding(&disabled), (json!({"type":"disabled"}), false));
            // A caller's own binding stays, and gets its beta.
            let own = json!({"thinking":{"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"error"}},"messages": signed_history()});
            let own = prepare_claude(&acct, &cfg, &third_party, true, "claude-opus-5-5", own);
            assert_eq!(
                binding(&own),
                (json!({"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"error"}}), true)
            );
            // Forced tool use, unsigned history and other models: nothing added.
            let forced = json!({"tool_choice":{"type":"any"},"messages": signed_history()});
            assert_eq!(
                binding(&prepare_claude(&acct, &cfg, &third_party, true, "claude-opus-5-5", forced)),
                (Value::Null, false)
            );
            let unsigned = json!({"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"…","signature":""}]}]});
            assert_eq!(
                binding(&prepare_claude(&acct, &cfg, &third_party, true, "claude-opus-5-5", unsigned)),
                (Value::Null, false)
            );
            for model in
                ["claude-mythos-5-1", "claude-sonnet-4-6", "claude-opus-5", "claude-fable-5-10", "claude-opus-5-60"]
            {
                let body = json!({"messages": signed_history()});
                assert_eq!(
                    binding(&prepare_claude(&acct, &cfg, &third_party, true, model, body)),
                    (Value::Null, false),
                    "{model}"
                );
            }
            // Redacted thinking counts as signed.
            let redacted =
                json!({"messages":[{"role":"assistant","content":[{"type":"redacted_thinking","data":"opaque"}]}]});
            assert_eq!(
                binding(&prepare_claude(&acct, &cfg, &third_party, true, "claude-opus-5-5", redacted)).0["block_binding"],
                drop_block
            );
        }
        // Native Claude Code manages its own history: left as sent.
        let native = request_headers(&[("user-agent", CC_USER_AGENT)]);
        let acct = claude_subscription();
        let body = json!({"messages": signed_history()});
        assert_eq!(binding(&prepare_claude(&acct, &cfg, &native, true, "claude-opus-5-5", body)), (Value::Null, false));
        // The raw-text test never misses signed thinking.
        assert!(raw_messages_may_have_signed_thinking(&signed_history().to_string()));
        assert!(raw_messages_may_have_signed_thinking(r#"[{"content":[{"type":"redacted_thinking","data":"x"}]}]"#));
        assert!(!raw_messages_may_have_signed_thinking(r#"[{"content":[{"type":"thinking","signature":""}]}]"#));
        assert!(!raw_messages_may_have_signed_thinking(r#"[{"content":"the \"signature\":\"x\" text"}]"#));
    }

    #[test]
    fn extended_cache_ttl_beta_follows_a_callers_own_one_hour_breakpoint() {
        let cfg = Config::default();
        let long = json!({"type":"ephemeral","ttl":"1h"});
        let has_beta = |prepared: &Prepared| {
            get_header(&prepared.headers, "anthropic-beta")
                .unwrap_or_default()
                .split(',')
                .any(|b| b.trim() == CLAUDE_EXTENDED_CACHE_TTL_BETA)
        };
        for (native, acct) in [(false, claude_subscription()), (false, claude_account()), (true, claude_subscription())]
        {
            let headers = request_headers(&[("user-agent", if native { CC_USER_AGENT } else { "third-party/1.0" })]);
            let send = |body: Value| prepare_claude(&acct, &cfg, &headers, true, "claude-sonnet-4-6", body);
            for body in [
                json!({"cache_control": long, "messages":[{"role":"user","content":"q"}]}),
                json!({"tools":[{"name":"t","input_schema":{"type":"object"},"cache_control": long}],"messages":[]}),
                json!({"system":[{"type":"text","text":"s","cache_control": long}],"messages":[{"role":"user","content":"q"}]}),
                json!({"messages":[{"role":"user","content":[{"type":"text","text":"q","cache_control": long}]}]}),
                json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":[{"type":"text","text":"r","cache_control": long}]}]}]}),
            ] {
                assert_eq!(has_beta(&send(body.clone())), !native, "native={native} {body}");
            }
            // Five-minute caching, the default, and a "1h" that is only tool input ask for nothing.
            for body in [
                json!({"messages":[{"role":"user","content":[{"type":"text","text":"q","cache_control":{"type":"ephemeral"}}]}]}),
                json!({"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"n","input":{"cache_control":{"ttl":"1h"}}}]}]}),
            ] {
                assert!(!has_beta(&send(body.clone())), "native={native} {body}");
            }
        }
        // Token counting doesn't take it.
        let acct = claude_subscription();
        let headers = request_headers(&[("user-agent", "third-party/1.0")]);
        let mut target = test_target(&acct, &cfg, &headers);
        target.count_tokens = true;
        assert!(!has_beta(&prepare(
            &target,
            json!({"cache_control": long, "messages":[{"role":"user","content":"q"}]})
        )));
        assert!(raw_has_long_cache_ttl(r#"[{"cache_control":{"type":"ephemeral","ttl":"1h"}}]"#));
        assert!(!raw_has_long_cache_ttl(r#"[{"text":"\"ttl\":\"1h\""}]"#));
    }

    #[test]
    fn empty_text_blocks_leave_requests_to_anthropic_only() {
        let cfg = Config::default();
        let kept = json!([
            {"type":"thinking","thinking":"plan","signature":"sig"},
            {"type":"text","text":"  "},
            {"type":"tool_use","id":"call_1","name":"lookup","input":{"type":"text","text":"","items":[{"type":"text","text":""}]}}
        ]);
        let mut mixed = kept.clone();
        mixed.as_array_mut().unwrap().insert(0, json!({"type":"text","text":""}));
        mixed.as_array_mut().unwrap().push(json!({"type":"text","text":""}));
        let result = json!({"type":"tool_result","tool_use_id":"call_1","content":[{"type":"text","text":""}]});
        let history = json!([
            {"role":"user","content":"Say hello."},
            {"role":"assistant","content":[{"type":"text","text":""}]},
            {"role":"user","content":[{"type":"text","text":""},{"type":"text","text":"Try again.","cache_control":{"type":"ephemeral"}}]},
            {"role":"assistant","content":mixed},
            {"role":"user","content":[result.clone()]}
        ]);
        let cleaned = json!([
            {"role":"user","content":"Say hello."},
            {"role":"user","content":[{"type":"text","text":"Try again.","cache_control":{"type":"ephemeral"}}]},
            {"role":"assistant","content":kept},
            {"role":"user","content":[result]}
        ]);
        let native = request_headers(&[("user-agent", CC_USER_AGENT)]);
        let other = request_headers(&[("user-agent", "third-party/1.0")]);
        let account = |oauth: bool, base: Option<&str>| {
            let acct = if oauth { claude_subscription() } else { claude_account() };
            let base = base.map(String::from);
            match &mut *acct.cred.write() {
                Credential::OAuth(oauth) => oauth.base_url = base,
                Credential::ApiKey { base_url, .. } => *base_url = base,
            }
            acct
        };
        for oauth in [false, true] {
            for (base, anthropic) in [
                (None, true),
                (Some("https://api.anthropic.com"), true),
                (Some("https://gateway.example.com"), false),
                (Some("https://api.anthropic.com.example.com"), false),
            ] {
                let acct = account(oauth, base);
                for (headers, client) in [(&native, "native"), (&other, "other")] {
                    for (stream, count_tokens) in [(true, false), (false, false), (false, true)] {
                        let mut target = test_target(&acct, &cfg, headers);
                        (target.stream, target.count_tokens) = (stream, count_tokens);
                        let prepared = prepare(&target, json!({"messages":history}));
                        let case = format!("{client} oauth={oauth} base={base:?} stream={stream} count={count_tokens}");
                        assert_eq!(
                            prepared.body["messages"],
                            if anthropic { &cleaned } else { &history }.clone(),
                            "{case}"
                        );
                    }
                }
            }
        }
        // Nothing to take out: the conversation is sent as it came.
        let plain = json!([{"role":"user","content":""},{"role":"assistant","content":[]},{"role":"user","content":[{"type":"text","text":"\n"}]}]);
        let acct = claude_subscription();
        let prepared = prepare(&test_target(&acct, &cfg, &native), json!({"messages":plain}));
        assert_eq!(prepared.body["messages"], plain);
    }

    fn advisor_history() -> Value {
        json!({"messages":[
            {"role":"user","content":"plan this"},
            {"role":"assistant","content":[
                {"type":"server_tool_use","id":"srvtoolu_foreign","name":"advisor","input":{}},
                {"type":"advisor_tool_result","tool_use_id":"srvtoolu_foreign","content":{"type":"advisor_redacted_result","encrypted_content":"x"}}
            ]},
            {"role":"user","content":"and now?"},
            {"role":"assistant","content":[
                {"type":"server_tool_use","id":"srvtoolu_mine","name":"advisor","input":{}},
                {"type":"advisor_tool_result","tool_use_id":"srvtoolu_mine","content":{"type":"advisor_redacted_result","encrypted_content":"y"}},
                {"type":"text","text":"done"},
                {"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}
            ]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"text","text":"ok"},{"type":"advisor_redacted_result","encrypted_content":"z"}]},
                {"type":"tool_result","tool_use_id":"srvtoolu_other","content":{"type":"advisor_redacted_result","encrypted_content":"w"}}
            ]}
        ]})
    }

    #[test]
    fn foreign_advisor_blocks_leave_a_conversation_that_moves_account() {
        let owners: HashMap<&str, &str> = HashMap::from([
            ("srvtoolu_foreign", "account-a"),
            ("srvtoolu_mine", "account-b"),
            ("toolu_1", "account-a"),
            ("srvtoolu_other", "account-a"),
        ]);
        let owner = |id: &str| owners.get(id).map(|o| o.to_string());
        let mut body = advisor_history();
        let strip = strip_foreign_advisor_blocks(&mut body, "account-b", owner);
        assert_eq!(strip.stripped, 4, "{body:#}");
        assert!(strip.unknown.is_empty());
        let messages = body["messages"].as_array().unwrap();
        // The first assistant turn held only foreign advisor state: it goes, and the user
        // turns around it merge.
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(
            messages[0]["content"],
            json!([{"type":"text","text":"plan this"},{"type":"text","text":"and now?"}])
        );
        // This account's own advisor call stays.
        let own: Vec<&str> =
            messages[1]["content"].as_array().unwrap().iter().filter_map(|b| b["type"].as_str()).collect();
        assert_eq!(own, ["server_tool_use", "advisor_tool_result", "text", "tool_use"]);
        // A redacted result nested in an ordinary tool result goes; the result stays for its call.
        assert_eq!(messages[2]["content"][0]["content"], json!([{"type":"text","text":"ok"}]));
        // One with no ordinary call goes whole.
        assert_eq!(messages[2]["content"].as_array().unwrap().len(), 1);
        assert_eq!(messages.len(), 3);

        // Unknown ids stay, and are reported for the account that accepts them.
        let mut body = advisor_history();
        let strip = strip_foreign_advisor_blocks(&mut body, "account-b", |_| None);
        assert_eq!(strip.stripped, 0);
        assert_eq!(body, advisor_history());
        let mut unknown = strip.unknown.clone();
        unknown.sort();
        assert_eq!(unknown, ["srvtoolu_foreign", "srvtoolu_mine", "srvtoolu_other", "toolu_1"]);
        // A conversation without advisor state is untouched and costs no lookup.
        let mut plain = json!({"messages":[{"role":"user","content":"hi"}]});
        let strip = strip_foreign_advisor_blocks(&mut plain, "account-b", |_| panic!("no lookup"));
        assert_eq!(strip, AdvisorStrip::default());
        assert!(raw_may_have_advisor_blocks(&advisor_history()["messages"].to_string()));
        assert!(!raw_may_have_advisor_blocks(r#"[{"role":"user","content":"ask the advisor"}]"#));
    }

    #[test]
    fn meta_normalizes_local_refs_and_web_search_content_types() {
        let cfg = Config::parse("auth-dir: /nonexistent\nmeta-api-key:\n  - api-key: meta-k\n").unwrap();
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        let headers = HeaderMap::new();
        let body = json!({
            "model": "muse-spark-1.3",
            "input": [{"role": "user", "content": "hi"}],
            "tools": [
                {
                    "type": "function",
                    "name": "create_item",
                    "parameters": {
                        "$id": "https://example.com/root.json",
                        "type": "object",
                        "$defs": { "Tag": { "type": "string", "minLength": 1 } },
                        "properties": { "tag": { "$ref": "#/$defs/Tag", "description": "item tag" } }
                    }
                },
                {
                    "type": "namespace",
                    "name": "crm",
                    "tools": [
                        {
                            "type": "function",
                            "name": "lookup",
                            "parameters": {
                                "type": "object",
                                "definitions": { "Id": { "type": "integer" } },
                                "properties": { "id": { "$ref": "#/definitions/Id" } }
                            }
                        },
                        { "type": "web_search", "search_content_types": ["text", "image"] }
                    ]
                },
                {
                    "type": "function",
                    "name": "nested_id_kept",
                    "parameters": {
                        "type": "object",
                        "$defs": { "Sub": { "$id": "https://example.com/sub.json", "type": "string" } },
                        "properties": { "x": { "$ref": "#/$defs/Sub" } }
                    }
                },
                {
                    "type": "function",
                    "name": "anchor_and_external_kept",
                    "parameters": {
                        "type": "object",
                        "$defs": { "A": { "$anchor": "a", "type": "string" } },
                        "properties": { "x": { "$ref": "https://example.com/ext.json" }, "d": { "$dynamicRef": "#meta" } }
                    }
                },
                {
                    "type": "function",
                    "name": "cycle_keeps_defs",
                    "parameters": {
                        "type": "object",
                        "$defs": { "Node": { "type": "object", "properties": { "next": { "$ref": "#/$defs/Node" } } } },
                        "properties": { "root": { "$ref": "#/$defs/Node" } }
                    }
                },
                { "type": "web_search", "search_content_types": ["text"] },
                { "type": "web_search_preview", "search_content_types": ["text"] }
            ]
        });
        let prep = prepare(
            &Target {
                acct: &acct,
                cfg: &cfg,
                client_headers: &headers,
                model: "muse-spark-1.3",
                wire: Format::Responses,
                passthrough: true,
                stream: false,
                count_tokens: false,
                cache_key: None,
                cache_defaults: true,
                provider_session: None,
                siwc: None,
            },
            body,
        );
        let tools = prep.body["tools"].as_array().unwrap();
        // Root $id allowed; local $ref inlined and $defs removed.
        assert_eq!(tools[0]["parameters"]["properties"]["tag"]["type"], "string");
        assert_eq!(tools[0]["parameters"]["properties"]["tag"]["description"], "item tag");
        assert!(tools[0]["parameters"].get("$defs").is_none());
        // Namespaced function $ref inlined & definitions removed; namespaced web_search stripped.
        assert_eq!(tools[1]["tools"][0]["parameters"]["properties"]["id"]["type"], "integer");
        assert!(tools[1]["tools"][0]["parameters"].get("definitions").is_none());
        assert!(tools[1]["tools"][1].get("search_content_types").is_none());
        // Nested $id skipped cleanly.
        assert_eq!(tools[2]["parameters"]["properties"]["x"]["$ref"], "#/$defs/Sub");
        assert!(tools[2]["parameters"].get("$defs").is_some());
        // $anchor / $dynamicRef / external $ref skipped cleanly.
        assert_eq!(tools[3]["parameters"]["properties"]["x"]["$ref"], "https://example.com/ext.json");
        assert!(tools[3]["parameters"].get("$defs").is_some());
        // Recursive cycle keeps $defs so remaining $ref stays valid.
        assert_eq!(tools[4]["parameters"]["properties"]["root"]["properties"]["next"]["$ref"], "#/$defs/Node");
        assert!(tools[4]["parameters"].get("$defs").is_some());
        // Top-level web_search stripped; web_search_preview untouched.
        assert!(tools[5].get("search_content_types").is_none());
        assert_eq!(tools[6]["search_content_types"], json!(["text"]));
    }

    #[test]
    fn kimi_domain_inference_urls_and_request_normalizations() {
        let dir = std::env::temp_dir().join(format!("fusebox-kimi-wave4b-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("kimi-ai-1.json"),
            json!({
                "type": "kimi",
                "access_token": "tok-ai",
                "refresh_token": "ref-ai",
                "domain": "kimi.ai",
                "device_id": "dev-ai"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("kimi-com-1.json"),
            json!({
                "type": "kimi",
                "access_token": "tok-com",
                "refresh_token": "ref-com",
                "domain": "kimi.com",
                "device_id": "dev-com"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("kimi-override.json"),
            json!({
                "type": "kimi",
                "access_token": "tok-custom",
                "refresh_token": "ref-custom",
                "domain": "kimi.ai",
                "base_url": "https://custom.kimi.example/coding"
            })
            .to_string(),
        )
        .unwrap();
        let cfg = Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let _ = std::fs::remove_dir_all(&dir);
        let acct_ai = pool.get("file:kimi-ai-1.json").unwrap();
        let acct_com = pool.get("file:kimi-com-1.json").unwrap();
        let acct_custom = pool.get("file:kimi-override.json").unwrap();
        let headers = HeaderMap::new();
        let run = |acct: &Account, wire: Format, body: Value| {
            prepare(
                &Target {
                    acct,
                    cfg: &cfg,
                    client_headers: &headers,
                    model: "k3",
                    wire,
                    passthrough: true,
                    stream: false,
                    count_tokens: false,
                    cache_key: None,
                    cache_defaults: true,
                    provider_session: None,
                    siwc: None,
                },
                body,
            )
        };

        // 1. Domain inference URLs & untouched X-Msh-Platform header.
        let p_ai = run(&acct_ai, Format::Chat, json!({"messages": []}));
        let p_com = run(&acct_com, Format::Chat, json!({"messages": []}));
        let p_custom = run(&acct_custom, Format::Chat, json!({"messages": []}));
        assert_eq!(p_ai.url, "https://api.kimi.ai/coding/v1/chat/completions");
        assert_eq!(p_com.url, "https://api.kimi.com/coding/v1/chat/completions");
        assert_eq!(p_custom.url, "https://custom.kimi.example/coding/v1/chat/completions");
        assert!(p_ai.headers.iter().any(|(k, v)| k == "X-Msh-Platform" && v == "CLIProxyAPI"));

        // 2. Strip x-anthropic-billing-header on Claude -> Kimi routes.
        let claude_arr = run(
            &acct_ai,
            Format::Claude,
            json!({
                "system": [
                    {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1; cc_entrypoint=cli"},
                    {"type": "text", "text": "You are helpful."}
                ],
                "messages": [{"role": "user", "content": "hi"}]
            }),
        );
        assert_eq!(claude_arr.url, "https://api.kimi.ai/coding/v1/messages");
        assert_eq!(claude_arr.body["system"], json!([{"type": "text", "text": "You are helpful."}]));
        let claude_str_only = run(
            &acct_com,
            Format::Claude,
            json!({
                "system": "x-anthropic-billing-header: cc_version=2.1",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        );
        assert!(claude_str_only.body.get("system").is_none());

        // 3. Reorder parallel Responses function_call_output items immediately after function_call batch.
        let resp = run(
            &acct_ai,
            Format::Responses,
            json!({
                "input": [
                    {"type": "message", "role": "user", "content": "start"},
                    {"type": "function_call", "call_id": "c1", "name": "a", "arguments": "{}"},
                    {"type": "function_call", "call_id": "c2", "name": "b", "arguments": "{}"},
                    {"type": "function_call_output", "call_id": "c1", "output": "r1"},
                    {"type": "message", "role": "developer", "content": "intervening note"},
                    {"type": "function_call_output", "call_id": "c2", "output": "r2"},
                    {"type": "message", "role": "user", "content": "continue"}
                ]
            }),
        );
        assert_eq!(resp.url, "https://api.kimi.ai/coding/v1/responses");
        let types_and_ids: Vec<(String, String)> = resp.body["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["type"].as_str().unwrap_or_default().to_string(),
                    i["call_id"].as_str().or(i["role"].as_str()).unwrap_or_default().to_string(),
                )
            })
            .collect();
        assert_eq!(
            types_and_ids,
            [
                ("message".into(), "user".into()),
                ("function_call".into(), "c1".into()),
                ("function_call".into(), "c2".into()),
                ("function_call_output".into(), "c1".into()),
                ("function_call_output".into(), "c2".into()),
                ("message".into(), "developer".into()),
                ("message".into(), "user".into()),
            ]
        );

        // 4. Chat reasoning_content backfill (when thinking not disabled).
        let chat = run(
            &acct_com,
            Format::Chat,
            json!({
                "messages": [
                    {"role": "user", "content": "run tools"},
                    {
                        "role": "assistant",
                        "content": "Checking files first.",
                        "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "ls", "arguments": "{}"}}]
                    },
                    {"role": "tool", "tool_call_id": "t1", "content": "ok"},
                    {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{"id": "t2", "type": "function", "function": {"name": "cat", "arguments": "{}"}}]
                    },
                    {"role": "tool", "tool_call_id": "t2", "content": "data"},
                    {
                        "role": "assistant",
                        "reasoning_content": "Already reasoned.",
                        "content": "Done.",
                        "tool_calls": [{"id": "t3", "type": "function", "function": {"name": "fin", "arguments": "{}"}}]
                    },
                    {"role": "assistant", "content": "Final plain reply"}
                ]
            }),
        );
        let msgs = chat.body["messages"].as_array().unwrap();
        assert_eq!(msgs[1]["reasoning_content"], "Checking files first.");
        assert_eq!(msgs[3]["reasoning_content"], "[reasoning unavailable]");
        assert_eq!(msgs[5]["reasoning_content"], "Already reasoned.");
        assert!(msgs[6].get("reasoning_content").is_none());

        // Thinking disabled skips backfill.
        let chat_disabled = run(
            &acct_com,
            Format::Chat,
            json!({
                "thinking": {"type": "disabled"},
                "messages": [{
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "ls", "arguments": "{}"}}]
                }]
            }),
        );
        assert!(chat_disabled.body["messages"][0].get("reasoning_content").is_none());
    }

    #[test]
    fn xai_responses_normalizes_tools_flattens_namespaces_aliases_web_search_and_restores_names() {
        let cfg = Config::parse("auth-dir: /nonexistent\nxai-api-key:\n  - api-key: xai-k\n").unwrap();
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        let headers = HeaderMap::new();
        let target = Target {
            acct: &acct,
            cfg: &cfg,
            client_headers: &headers,
            model: "grok-4.7",
            wire: Format::Responses,
            passthrough: true,
            stream: false,
            count_tokens: false,
            cache_key: None,
            cache_defaults: true,
            provider_session: None,
            siwc: None,
        };

        // Ordinary request produces no restore map (zero overhead).
        let plain = prepare(
            &target,
            json!({
                "input": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {}}}]
            }),
        );
        assert!(plain.tool_restore.is_none());

        // Rich request exercising additional_tools promotion, $ref inlining, untyped root anyOf,
        // non-object root union, codex_app.automation_update guard, collision-safe namespace flattening,
        // and web_search function aliasing + tool_choice / input call rewriting.
        let body = json!({
            "input": [
                {"type": "message", "role": "user", "content": "run"},
                {
                    "type": "additional_tools",
                    "tools": [
                        {
                            "type": "function",
                            "name": "ref_tool",
                            "parameters": {
                                "type": "object",
                                "$defs": { "Q": { "type": "string" } },
                                "properties": { "q": { "$ref": "#/$defs/Q" } }
                            }
                        },
                        { "type": "function", "name": "github__list", "parameters": { "type": "object", "properties": { "dup": { "type": "boolean" } } } }
                    ]
                },
                { "type": "function_call", "call_id": "c1", "namespace": "github", "name": "list", "arguments": "{}" },
                { "type": "function_call", "call_id": "c2", "name": "web_search", "arguments": "{\"q\":\"rust\"}" }
            ],
            "tools": [
                { "type": "function", "name": "github__list", "parameters": { "type": "object", "properties": {} } },
                {
                    "type": "namespace",
                    "name": "github",
                    "tools": [
                        {
                            "type": "function",
                            "name": "list",
                            "parameters": {
                                "anyOf": [
                                    { "properties": { "repo": { "type": "string" } } },
                                    { "type": "object", "properties": { "org": { "type": "string" } } }
                                ]
                            }
                        }
                    ]
                },
                {
                    "type": "namespace",
                    "name": "codex_app",
                    "tools": [
                        {
                            "type": "function",
                            "name": "automation_update",
                            "strict": true,
                            "parameters": { "type": "object", "properties": { "complex": { "anyOf": [{"type": "string"}, {"type": "null"}] } } }
                        }
                    ]
                },
                {
                    "type": "function",
                    "name": "bad_union",
                    "strict": true,
                    "parameters": { "oneOf": [{ "type": "object", "properties": {} }, { "type": "string" }] }
                },
                { "type": "function", "name": "web_search", "parameters": { "type": "object", "properties": { "q": { "type": "string" } } } },
                { "type": "web_search" }
            ],
            "tool_choice": {
                "type": "allowed_tools",
                "mode": "auto",
                "tools": [
                    { "type": "function", "namespace": "github", "name": "list" },
                    { "type": "function", "name": "web_search" },
                    { "type": "web_search" }
                ]
            }
        });

        let prep = prepare(&target, body);
        let restore = prep.tool_restore.as_ref().expect("remapped tools produce restore map");
        // additional_tools removed from input, promoted into tools with first-wins dedup.
        assert!(prep.body["input"].as_array().unwrap().iter().all(|i| i["type"] != "additional_tools"));
        let tools = prep.body["tools"].as_array().unwrap();
        let find = |name: &str| tools.iter().find(|t| t["name"].as_str() == Some(name)).unwrap();

        // Collision-safe namespace flattening: existing top-level github__list stays intact,
        // namespace github.list becomes github__list_2 and has typed root & branches.
        assert!(find("github__list")["parameters"]["properties"].get("dup").is_none());
        let flattened = find("github__list_2");
        assert_eq!(flattened["type"], "function");
        assert_eq!(flattened["parameters"]["type"], "object");
        assert_eq!(flattened["parameters"]["anyOf"][0]["type"], "object");

        // codex_app.automation_update & non-object root union replaced with safe permissive schema.
        let auto = find("codex_app__automation_update");
        assert_eq!(auto["parameters"], json!({"type": "object", "additionalProperties": true}));
        assert_eq!(auto["strict"], false);
        let bad_union = find("bad_union");
        assert_eq!(bad_union["parameters"], json!({"type": "object", "additionalProperties": true}));
        assert_eq!(bad_union["strict"], false);

        // Promoted additional tool had local $ref inlined.
        let ref_tool = find("ref_tool");
        assert_eq!(ref_tool["parameters"]["properties"]["q"]["type"], "string");
        assert!(ref_tool["parameters"].get("$defs").is_none());

        // Client function `web_search` aliased to `clientfn_web_search`; built-in `web_search` untouched.
        assert_eq!(find("clientfn_web_search")["type"], "function");
        assert!(tools.iter().any(|t| t["type"] == "web_search" && t.get("name").is_none()));

        // tool_choice & input function_call items rewritten consistently.
        assert_eq!(prep.body["tool_choice"]["tools"][0], json!({"type": "function", "name": "github__list_2"}));
        assert_eq!(prep.body["tool_choice"]["tools"][1], json!({"type": "function", "name": "clientfn_web_search"}));
        assert_eq!(prep.body["tool_choice"]["tools"][2], json!({"type": "web_search"}));
        assert_eq!(prep.body["input"][1]["name"], "github__list_2");
        assert!(prep.body["input"][1].get("namespace").is_none());
        assert_eq!(prep.body["input"][2]["name"], "clientfn_web_search");

        // Reverse-mapping restores both non-streaming JSON responses and SSE events.
        let mut full = json!({
            "id": "resp_1",
            "output": [
                {"type": "function_call", "call_id": "c1", "name": "github__list_2", "arguments": "{}"},
                {"type": "function_call", "call_id": "c2", "name": "clientfn_web_search", "arguments": "{}"},
                {"type": "function_call", "call_id": "c3", "name": "github__list", "arguments": "{}"}
            ]
        });
        assert!(restore.restore_value(&mut full));
        assert_eq!(full["output"][0]["name"], "list");
        assert_eq!(full["output"][0]["namespace"], "github");
        assert_eq!(full["output"][1]["name"], "web_search");
        assert!(full["output"][1].get("namespace").is_none());
        assert_eq!(full["output"][2]["name"], "github__list");
        assert!(full["output"][2].get("namespace").is_none());

        let mut sse_item = json!({
            "type": "response.output_item.added",
            "item": {"type": "function_call", "call_id": "c1", "name": "github__list_2", "arguments": ""}
        });
        assert!(restore.restore_value(&mut sse_item));
        assert_eq!(sse_item["item"]["name"], "list");
        assert_eq!(sse_item["item"]["namespace"], "github");
    }

    #[test]
    fn antigravity_prepare_salts_session_id_by_account_and_session() {
        let dir = std::env::temp_dir().join(format!("fusebox-ag-session-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a", "b"] {
            std::fs::write(
                dir.join(format!("antigravity-{name}.json")),
                json!({
                    "type": "antigravity",
                    "access_token": format!("tok-{name}"),
                    "refresh_token": "r",
                    "project_id": "proj-1"
                })
                .to_string(),
            )
            .unwrap();
        }
        let cfg = Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let _ = std::fs::remove_dir_all(&dir);
        let a = pool.get("file:antigravity-a.json").unwrap();
        let b = pool.get("file:antigravity-b.json").unwrap();
        let headers = HeaderMap::new();
        let body = json!({"contents": [{"role": "user", "parts": [{"text": "same conversation"}]}]});
        let run = |acct: &Account, sess: Option<&str>, cache: Option<&str>| {
            prepare(
                &Target {
                    acct,
                    cfg: &cfg,
                    client_headers: &headers,
                    model: "gemini-4-neon-high",
                    wire: Format::Gemini,
                    passthrough: true,
                    stream: false,
                    count_tokens: false,
                    cache_key: cache,
                    cache_defaults: true,
                    provider_session: sess,
                    siwc: None,
                },
                body.clone(),
            )
            .body["request"]["sessionId"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let sid_a1 = run(&a, Some("sess-1"), None);
        let sid_a1_again = run(&a, Some("sess-1"), None);
        let sid_b1 = run(&b, Some("sess-1"), None);
        let sid_a2 = run(&a, Some("sess-2"), None);
        let sid_a_cache = run(&a, None, Some("cache-1"));
        assert_eq!(sid_a1, sid_a1_again, "same account & session stays deterministic");
        assert_ne!(sid_a1, sid_b1, "two Google accounts never share the same sessionId");
        assert_ne!(sid_a1, sid_a2, "provider_session salt differentiates sessions");
        assert_ne!(sid_a1, sid_a_cache, "cache_key salt is mixed when provider_session is absent");
    }

    #[test]
    fn cloaking_drops_global_cache_scope_after_narrower_breakpoints() {
        // Unscoped tool breakpoint precedes relocated global system block -> drop scope.
        let mut body = json!({
            "tools": [{"name": "read", "cache_control": {"type": "ephemeral"}}],
            "system": [{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral", "ttl": "1h", "scope": "global"}}],
            "messages": [{"role": "user", "content": "hi"}]
        });
        cloak_body(&mut body, false, true);
        let moved = &body["messages"][0]["content"][0]["cache_control"];
        assert_eq!(moved["type"], "ephemeral");
        assert_eq!(moved["ttl"], "1h");
        assert!(moved.get("scope").is_none(), "scope must drop after narrower breakpoint: {body}");

        // Valid global-first prefix on tools stays global until a narrower breakpoint appears.
        let mut valid = json!({
            "tools": [{"name": "read", "cache_control": {"type": "ephemeral", "scope": "global"}}],
            "system": [{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral", "scope": "global"}}],
            "messages": [{"role": "user", "content": "hi"}]
        });
        cloak_body(&mut valid, false, true);
        assert_eq!(valid["tools"][0]["cache_control"]["scope"], "global");
        // No earlier narrower breakpoint in `tools` or `system` (configured_cache is true),
        // so moved reminder keeps global scope too.
        assert_eq!(valid["messages"][0]["content"][0]["cache_control"]["scope"], "global");

        // When cloak inserts its own unscoped breakpoint on system[1] (cache_defaults: true,
        // no caller breakpoints on identity), a later global message block drops scope.
        let mut after_identity = json!({
            "system": [
                {"type": "text", "text": CC_IDENTITY, "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "caller rules", "cache_control": {"type": "ephemeral", "scope": "global"}}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        cloak_body(&mut after_identity, false, true);
        assert!(after_identity["messages"][0]["content"][0]["cache_control"].get("scope").is_none());

        // A leading `tool_result` with a nested unscoped breakpoint inside `tool_result.content`
        // precedes relocated system reminders and must strip their `scope: "global"`.
        let mut nested = json!({
            "system": [{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral", "scope": "global"}}],
            "messages": [{
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "t1",
                        "content": [{"type": "text", "text": "out", "cache_control": {"type": "ephemeral"}}]
                    },
                    {"type": "text", "text": "next"}
                ]
            }]
        });
        cloak_body(&mut nested, false, true);
        let relocated = &nested["messages"][0]["content"][1]["cache_control"];
        assert_eq!(relocated["type"], "ephemeral");
        assert!(relocated.get("scope").is_none(), "nested tool_result breakpoint must trigger scope drop: {nested}");

        // Post-order evaluation inside a single tool_result: inner unscoped precedes outer global,
        // so outer global loses `scope`; inner global precedes outer unscoped, so inner keeps `scope`.
        let mut inner_narrow_outer_global = json!({
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "t1",
                    "content": [{"type": "text", "text": "out", "cache_control": {"type": "ephemeral"}}],
                    "cache_control": {"type": "ephemeral", "scope": "global"}
                }]
            }]
        });
        normalize_claude_cache_scope(&mut inner_narrow_outer_global);
        assert!(inner_narrow_outer_global["messages"][0]["content"][0]["cache_control"].get("scope").is_none());

        let mut inner_global_outer_narrow = json!({
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "t1",
                    "content": [{"type": "text", "text": "out", "cache_control": {"type": "ephemeral", "scope": "global"}}],
                    "cache_control": {"type": "ephemeral"}
                }]
            }]
        });
        normalize_claude_cache_scope(&mut inner_global_outer_narrow);
        assert_eq!(
            inner_global_outer_narrow["messages"][0]["content"][0]["content"][0]["cache_control"]["scope"],
            "global"
        );
    }

    #[test]
    fn cloaked_mid_session_system_keeps_turn_one_prefix_identical() {
        let turn1_req = crate::formats::chat::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "system", "content": "stable system prompt"},
                {"role": "user", "content": "hello world"}
            ]
        }))
        .unwrap();
        let turn2_req = crate::formats::chat::parse_request(&json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "system", "content": "stable system prompt"},
                {"role": "user", "content": "hello world"},
                {"role": "assistant", "content": "hi there"},
                {"role": "developer", "content": "new mid-session instruction"},
                {"role": "user", "content": "follow up"}
            ]
        }))
        .unwrap();
        let mut body1 = crate::formats::claude::build_request(&turn1_req, "claude-opus-5-5");
        let mut body2 = crate::formats::claude::build_request(&turn2_req, "claude-opus-5-5");
        cloak_body(&mut body1, false, true);
        cloak_body(&mut body2, false, true);

        assert_eq!(body1["system"], body2["system"], "cloaked top-level system prefix must stay identical");
        assert_eq!(body1["messages"][0], body2["messages"][0], "cloaked first user turn must stay byte-identical");
        assert_eq!(body2["messages"][3]["role"], "system");
        assert_eq!(body2["messages"][3]["content"][0]["text"], "new mid-session instruction");
    }

    #[test]
    fn codex_oauth_normalizes_input_audio_only_for_chatgpt_codex_backend() {
        let cfg = Config::default();
        let headers = HeaderMap::new();
        let audio_body = || {
            json!({
                "model": "gpt-6-astra",
                "input": [
                    {
                        "type": "message",
                        "role": "user",
                        "content": [
                            {"type": "input_text", "text": "listen"},
                            {"type": "input_image", "image_url": "data:image/png;base64,QUJD"},
                            {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}},
                            {"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQzAw=="}
                        ]
                    },
                    {
                        "type": "function_call_output",
                        "call_id": "c1",
                        "output": [{"type": "input_audio", "data": "T2dnUw==", "format": "ogg"}]
                    }
                ]
            })
        };

        let run_prepare = |acct: &Account, model: &'static str, siwc: Option<crate::siwc::Route>| {
            let mut t = test_target(acct, &cfg, &headers);
            t.model = model;
            t.wire = Format::Responses;
            t.siwc = siwc;
            prepare(&t, audio_body())
        };

        // 1. Official ChatGPT Codex OAuth rewrites inline input_audio -> sibling audio_url, preserving order.
        let oauth_acct = oauth_account(Provider::Codex);
        let prepared = run_prepare(&oauth_acct, "gpt-6-astra", None);
        let parts = prepared.body["input"][0]["content"].as_array().unwrap();
        assert_eq!(parts[0], json!({"type": "input_text", "text": "listen"}));
        assert_eq!(parts[1]["type"], "input_image");
        assert_eq!(parts[2], json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="}));
        assert_eq!(parts[3], json!({"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQzAw=="}));
        assert_eq!(
            prepared.body["input"][1]["output"][0],
            json!({"type": "input_audio", "audio_url": "data:audio/ogg;base64,T2dnUw=="})
        );

        // 2. Codex OAuth pointing to a custom non-ChatGPT remote base keeps nested input_audio untouched.
        let custom_oauth = oauth_account(Provider::Codex);
        if let crate::accounts::Credential::OAuth(o) = &mut *custom_oauth.cred.write() {
            o.base_url = Some("https://custom-openai.example.com/v1".into());
        }
        let custom_prepared = run_prepare(&custom_oauth, "gpt-6-astra", None);
        assert_eq!(
            custom_prepared.body["input"][0]["content"][2],
            json!({"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}})
        );

        // 3. OpenAI API-key Codex account and Meta Muse keep nested input_audio untouched.
        let key_cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "sk-test".into(), ..Default::default() }],
            meta_api_key: vec![crate::config::KeyEntry { api_key: "meta-key".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = crate::accounts::Pool::default();
        pool.reload(&key_cfg);
        let all = pool.all();
        let api_key_acct = all.iter().find(|a| a.provider == Provider::Codex).unwrap();
        let meta_acct = all.iter().find(|a| a.provider == Provider::Meta).unwrap();

        let api_prepared = run_prepare(api_key_acct, "gpt-6-astra", None);
        assert_eq!(
            api_prepared.body["input"][0]["content"][2],
            json!({"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}})
        );

        let meta_prepared = run_prepare(meta_acct, "muse-spark-1.3", None);
        assert_eq!(
            meta_prepared.body["input"][0]["content"][2],
            json!({"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}})
        );

        // 4. Codex SIWC keeps nested input_audio untouched.
        let siwc_prepared = run_prepare(&oauth_acct, "gpt-6-astra", Some(crate::siwc::Route { keep_effort: false }));
        assert_eq!(
            siwc_prepared.body["input"][0]["content"][2],
            json!({"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}})
        );

        // 5. LazyBody defers `input` on plain Codex OAuth requests but materializes when `input_audio` is present.
        let plain_raw = bytes::Bytes::from(
            json!({"model":"gpt-6-astra","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}]})
                .to_string(),
        );
        let plain_lazy = crate::lazy_json::LazyBody::parse(plain_raw).unwrap();
        assert_eq!(
            deferred_fields(Provider::Codex, true, &cfg, &headers, Format::Responses, &plain_lazy),
            vec!["input"]
        );

        let audio_raw = bytes::Bytes::from(audio_body().to_string());
        let audio_lazy = crate::lazy_json::LazyBody::parse(audio_raw).unwrap();
        assert!(deferred_fields(Provider::Codex, true, &cfg, &headers, Format::Responses, &audio_lazy).is_empty());

        // 6. Single-object tool output, MIME parameters, and multibyte UTF-8 never panic.
        let mut edge_body = json!({
            "input": [{
                "type": "function_call_output",
                "call_id": "c2",
                "output": {"type": "input_audio", "input_audio": {"data": "ééé", "format": "audio/ogg; codecs=opus"}}
            }]
        });
        assert!(normalize_codex_input_audio(&mut edge_body));
        assert_eq!(
            edge_body["input"][0]["output"],
            json!({"type": "input_audio", "audio_url": "data:audio/ogg;base64,ééé"})
        );
    }
}
