//! Accounts: OAuth credential files + API keys from config, with selection,
//! cooldowns and usage counters.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::config::{Config, ModelAlias, OAuthAlias, Routing};
use crate::ir::Format;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
    Gemini,
    Vertex,
    Antigravity,
    Kimi,
    Xai,
    Meta,
    Devin,
    #[serde(rename = "openai-compat")]
    Compat,
}

pub const PROVIDERS: [Provider; 10] = [
    Provider::Claude,
    Provider::Codex,
    Provider::Gemini,
    Provider::Vertex,
    Provider::Antigravity,
    Provider::Kimi,
    Provider::Xai,
    Provider::Meta,
    Provider::Devin,
    Provider::Compat,
];

/// What Antigravity offered on 21 November 2026, used until an account reports its own
/// list (`fetchAvailableModels`); from then on only the account's list counts.
const ANTIGRAVITY_MODELS: &[&str] = &[
    "claude-opus-5-5-high",
    "claude-opus-5-5-medium",
    "claude-opus-5-5-low",
    "claude-sonnet-5-5-high",
    "claude-sonnet-5-5-medium",
    "claude-sonnet-5-5-low",
    "gemini-4-neon-xhigh",
    "gemini-4-neon-high",
    "gemini-4-neon-medium",
    "gemini-4-neon-low",
    "gemini-4-carbon-high",
    "gemini-4-carbon-medium",
    "gemini-4-carbon-low",
    "gemini-4-hydrogen-xhigh",
    "gemini-4-hydrogen-high",
    "gemini-4-hydrogen-medium",
    "gemini-4-hydrogen-low",
    "gemini-4-argon-high",
    "gemini-4-argon-medium",
    "gemini-4-argon-low",
    "gemini-3.8-flash-high",
    "gemini-3.8-flash-medium",
    "gemini-3.8-flash-low",
    "gemini-3-flash",
    "gemini-3.1-flash-lite",
    "gemini-3.5-flash-lite",
    "gemini-3.1-flash-image",
];

/// Antigravity names Google retired (on 30 November 2026, or before 21 November). Fusebox
/// no longer offers them, but they were never the vendor's own models: a Claude, Codex,
/// Gemini or Vertex account must not claim them by their prefix while an Antigravity
/// account still reports them.
const ANTIGRAVITY_RETIRED: &[&str] = &[
    "claude-opus-4-6-thinking",
    "gpt-oss-120b-medium",
    "claude-opus-5-5-max",
    "claude-sonnet-5-5-max",
    "gemini-3.7-flash-high",
    "gemini-3.6-flash-high",
    "gemini-pro-agent",
    "gemini-3.1-pro-low",
];

const DEVIN_MODELS: &[&str] = &[
    "claude-opus-5-5",
    "claude-fable-5-1",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-sonnet-5",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-sonnet-4-6",
    "gpt-6-astra",
    "gpt-6-1-sol",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5-6-sol",
    "gpt-5-6-terra",
    "gpt-5-6-luna",
    "gemini-3-8-flash",
    "gemini-3-7-flash",
    "gemini-3-1-pro",
    "grok-4-7",
    "grok-4-6",
    "kimi-k3",
    "glm-5-3",
    "glm-5-3-flash",
    "deepseek-v4-pro",
    "deepseek-v4-1-flash",
    "swe-2",
    "swe-1-7",
    "swe-1-7-lightning",
];

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Gemini => "gemini",
            Provider::Vertex => "vertex",
            Provider::Antigravity => "antigravity",
            Provider::Kimi => "kimi",
            Provider::Xai => "xai",
            Provider::Meta => "meta",
            Provider::Devin => "devin",
            Provider::Compat => "openai-compat",
        }
    }

    /// Accepts the canonical name and the aliases people actually type.
    pub fn parse(s: &str) -> Option<Provider> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "anthropic" => Provider::Claude,
            "codex" | "openai" | "chatgpt" => Provider::Codex,
            "gemini" | "aistudio" | "google" => Provider::Gemini,
            "vertex" | "vertex-ai" => Provider::Vertex,
            "antigravity" => Provider::Antigravity,
            "kimi" | "moonshot" => Provider::Kimi,
            "xai" | "grok" => Provider::Xai,
            "meta" | "muse" => Provider::Meta,
            "devin" | "windsurf" | "codeium" => Provider::Devin,
            "compat" | "openai-compat" | "openai-compatibility" => Provider::Compat,
            _ => return None,
        })
    }

    /// Wire formats the upstream accepts, preferred one first. A client whose
    /// format is in this list is passed through; everything else is translated
    /// to the first entry.
    pub fn wires(self) -> &'static [Format] {
        match self {
            Provider::Claude => &[Format::Claude],
            Provider::Codex | Provider::Xai | Provider::Meta => &[Format::Responses],
            Provider::Gemini | Provider::Vertex | Provider::Antigravity => &[Format::Gemini],
            Provider::Kimi => &[Format::Chat, Format::Claude, Format::Responses],
            // Devin speaks its own protobuf dialect, built from the IR.
            Provider::Devin => &[],
            Provider::Compat => &[Format::Chat],
        }
    }

    /// Models this provider serves when routing automatically. Names only an
    /// aggregator knows (`gemini-3.8-flash-high`, `gpt-5-6-sol`) stay with it.
    pub fn serves(self, model: &str) -> bool {
        let aggregator_only = || {
            let known = |list: &[&str]| list.iter().any(|m| m.eq_ignore_ascii_case(model));
            (known(ANTIGRAVITY_MODELS) || known(ANTIGRAVITY_RETIRED) || known(DEVIN_MODELS))
                && !known(self.builtin_models())
        };
        self.family(model) && (matches!(self, Provider::Antigravity | Provider::Devin) || !aggregator_only())
    }

    /// Model-name families this provider can serve (used for explicit `provider/model`).
    pub fn family(self, model: &str) -> bool {
        let m = model.to_ascii_lowercase();
        match self {
            Provider::Claude => m.starts_with("claude-"),
            Provider::Codex => {
                m.starts_with("gpt-")
                    || m.starts_with("codex-")
                    || (m.len() >= 2 && m.starts_with('o') && m.as_bytes()[1].is_ascii_digit())
            }
            Provider::Gemini => m.starts_with("gemini-") || m.starts_with("gemma-"),
            Provider::Vertex => m.starts_with("gemini-") || m.starts_with("imagen-"),
            Provider::Kimi => m.starts_with("kimi-") || m.starts_with("moonshot-"),
            Provider::Xai => m.starts_with("grok-"),
            Provider::Meta => m.starts_with("muse-"),
            Provider::Antigravity | Provider::Devin => {
                self.builtin_models().iter().any(|b| b.eq_ignore_ascii_case(model))
            }
            Provider::Compat => false,
        }
    }

    /// Aggregators (Antigravity, Devin) also serve other vendors' models;
    /// requests prefer the vendor's own provider and overflow to them.
    pub fn first_party(self, model: &str) -> bool {
        !matches!(self, Provider::Antigravity | Provider::Devin)
            || !PROVIDERS
                .iter()
                .any(|p| !matches!(p, Provider::Antigravity | Provider::Devin | Provider::Compat) && p.serves(model))
    }

    pub fn builtin_models(self) -> &'static [&'static str] {
        match self {
            Provider::Claude => &[
                "claude-fable-5-2",
                "claude-fable-5-1",
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "claude-haiku-5-5",
                "claude-opus-5",
                "claude-sonnet-5",
                "claude-opus-4-8",
                "claude-opus-4-7",
                "claude-opus-4-6",
                "claude-sonnet-4-6",
                "claude-haiku-4-5-20251001",
            ],
            Provider::Codex => &[
                "gpt-6.2-astra",
                "gpt-6.2-sol",
                "gpt-6-astra",
                "gpt-6.1-sol",
                "gpt-6.1-terra",
                "gpt-6-sol",
                "gpt-6-luna",
                "gpt-5.6-sol",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
                "gpt-5.5",
                "gpt-image-2",
                "gpt-image-2.5-flare",
                "gpt-image-2.5-sunburst",
            ],
            Provider::Gemini => &[
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-4-hydrogen",
                "gemini-4-argon",
                "gemini-3.8-flash",
                "gemini-3.7-flash",
                "gemini-3.6-flash",
                "gemini-3.1-pro-preview",
                "gemini-3.5-flash-lite",
                "gemini-3.1-flash-image-preview",
                "gemini-3.1-flash-image",
                "gemini-3.1-flash-lite-image",
                "gemini-nano-banana-2.1",
                "gemini-2.5-pro",
                "gemini-2.5-flash",
            ],
            Provider::Vertex => &[
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-4-hydrogen",
                "gemini-4-argon",
                "gemini-3.8-flash",
                "gemini-3.7-flash",
                "gemini-3.1-pro",
                "gemini-3.5-flash-lite",
                "gemini-3.1-flash-image",
                "gemini-2.5-pro",
                "gemini-2.5-flash",
                "imagen-4.0-generate-001",
                "imagen-4.0-ultra-generate-001",
                "imagen-4.0-fast-generate-001",
            ],
            Provider::Antigravity => ANTIGRAVITY_MODELS,
            Provider::Kimi => &[
                "kimi-k3.1-pro",
                "kimi-k3.1-pro-highspeed",
                "kimi-k3",
                "kimi-k3-256k",
                "kimi-k2.8",
                "kimi-k2.8-code",
                "kimi-k2.7-code",
                "kimi-k2.7-code-highspeed",
                "kimi-k2.6",
                "kimi-k2.5",
                "kimi-k2-thinking",
            ],
            Provider::Xai => &[
                "grok-4.7",
                "grok-4.7-build-fast",
                "grok-4.6",
                "grok-build-0.1",
                "grok-4.5",
                "grok-4.3",
                "grok-4.20-0309-reasoning",
                "grok-4.20-0309-non-reasoning",
                "grok-3-mini",
                "grok-imagine-image-2.0",
                "grok-imagine-image-quality",
                "grok-imagine-video-1.5",
                "grok-imagine-video-1.5-lite",
            ],
            Provider::Meta => &[
                "muse-wonder-1.0",
                "muse-wonder-full-1.0",
                "muse-ember-1.0",
                "muse-spark-1.3",
                "muse-spark-1.2",
                "muse-spark-1.1",
            ],
            Provider::Devin => DEVIN_MODELS,
            Provider::Compat => &[],
        }
    }
}

#[derive(Debug, Clone)]
pub enum Credential {
    OAuth(OAuth),
    ApiKey { key: String, base_url: Option<String> },
}

impl Credential {
    /// A stable fingerprint for subscription state; access and refresh tokens
    /// change routinely and must not reset attribution.
    pub(crate) fn identity(&self, provider: Provider) -> String {
        use sha2::{Digest, Sha256};
        let (kind, owner, base_url) = match self {
            Self::OAuth(o) => ("oauth", o.account_id.as_deref().or(o.email.as_deref()), o.base_url.as_deref()),
            Self::ApiKey { key, base_url } => ("api-key", Some(key.as_str()), base_url.as_deref()),
        };
        let bytes = serde_json::to_vec(&(provider, kind, owner, base_url)).unwrap();
        hex::encode(Sha256::digest(bytes))
    }
}

#[derive(Debug, Clone, Default)]
pub struct OAuth {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub email: Option<String>,
    /// ChatGPT account id (Codex) or Anthropic account uuid (Claude).
    pub account_id: Option<String>,
    /// Optional API base override (e.g. a gateway), from `base_url` in the file.
    pub base_url: Option<String>,
    /// Google Cloud project (Antigravity, Vertex).
    pub project_id: Option<String>,
    /// Every other field of the credential file (provider specific extras).
    pub raw: Map<String, Value>,
}

impl OAuth {
    pub fn field(&self, key: &str) -> Option<&str> {
        self.raw.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
    }
}

#[derive(Clone)]
pub struct PendingOAuthSave {
    pub credential: OAuth,
    /// Owner on disk before this rotation; a replacement must never be overwritten.
    pub expected_identity: String,
    pub extra: Vec<(String, Value)>,
    pub retry_at: std::time::Instant,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Counters {
    pub requests: u64,
    pub failures: u64,
    pub cancelled: u64,
    pub usage_missing: u64,
    pub usage_partial: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_tokens: u64,
}

impl Counters {
    pub fn record(&mut self, log: &crate::state::RequestLog) {
        self.requests += 1;
        if log.status == 499 {
            self.cancelled += 1;
        } else if log.status >= 400 {
            self.failures += 1;
        }
        self.usage_missing += u64::from(log.usage_completeness == "missing");
        self.usage_partial += u64::from(log.usage_completeness == "partial");
        self.input_tokens += log.input_tokens;
        self.output_tokens += log.output_tokens;
        self.cache_tokens += log.cache_tokens;
    }
}

/// An account's latest problem, as the dashboard and notifications show it.
#[derive(Debug, Clone)]
struct AccountError {
    id: String,
    message: String,
    /// Temporary upstream failures and pauses stop being current at this deadline.
    until: Option<DateTime<Utc>>,
    /// Set when the problem is only a pause (spent quota or a rate limit): it ends
    /// with that pause instead of waiting for a request to succeed.
    pause: Option<ErrorPause>,
}

#[derive(Debug, Clone)]
struct ErrorPause {
    quota: bool,
    /// The paused model, as the cooldown is keyed ("*" = every model).
    model: String,
}

/// A refusal only the owner can fix, such as a used-up API credit balance. It pauses the
/// whole account until `until`, and requests meanwhile get the provider's answer again.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct Refusal {
    pub until: DateTime<Utc>,
    pub status: u16,
    pub message: String,
    /// The account error shown for it.
    pub reason: String,
}

/// A refresh token the token endpoint refused for good (`invalid_grant`, revoked, ...).
/// Fusebox stops renewing with it and serves while the access token lasts. After that
/// the account is out of rotation, as a disabled one is, until a different refresh token
/// arrives: a sign-in, a new credential file, or a newer copy on disk.
#[derive(Debug, Clone)]
pub struct RefreshHold {
    /// SHA-256 of the refused refresh token, never the token itself.
    refresh: [u8; 32],
    /// SHA-256 of an access token the provider refused too, which ends serving early.
    access_refused: Option<[u8; 32]>,
    /// The token endpoint's answer, as safe to show as `OAuthResponseFailure`'s text.
    pub reason: String,
    /// The account error that says to sign in again; lifting the hold clears only that one.
    pub error_id: Option<String>,
    /// That error was shown again when the account went out of rotation.
    out_reported: bool,
}

pub(crate) fn token_digest(token: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(token.as_bytes()).into()
}

impl RefreshHold {
    pub fn new(refresh_token: &str, reason: String) -> Self {
        Self { refresh: token_digest(refresh_token), access_refused: None, reason, error_id: None, out_reported: false }
    }

    /// The hold is for this credential's refresh token; any other token lifts it.
    pub fn applies(&self, o: &OAuth) -> bool {
        self.refresh == token_digest(&o.refresh_token)
    }

    /// The access token can't serve either: missing, expired or refused.
    pub fn out(&self, o: &OAuth, now: DateTime<Utc>) -> bool {
        o.access_token.is_empty()
            || o.expires_at.is_some_and(|t| t <= now)
            || self.access_refused == Some(token_digest(&o.access_token))
    }

    /// The account error. "sign in again" is what the dashboard, notifications and the
    /// app read as an expired sign-in.
    pub fn error_text(&self) -> String {
        format!("refresh failed: {}; sign in again", self.reason)
    }

    /// What `.cooldowns.state` keeps of it: digests, never tokens.
    fn saved(&self) -> SavedHold {
        SavedHold {
            refresh: hex::encode(self.refresh),
            access_refused: self.access_refused.map(hex::encode),
            reason: self.reason.clone(),
        }
    }

    /// A hold saved before a restart, for the same refresh token.
    fn restored(saved: &SavedHold, o: &OAuth) -> Option<Self> {
        let digest = |hex_digest: &str| -> Option<[u8; 32]> { hex::decode(hex_digest).ok()?.try_into().ok() };
        let refresh = digest(&saved.refresh)?;
        (refresh == token_digest(&o.refresh_token)).then(|| Self {
            refresh,
            access_refused: saved.access_refused.as_deref().and_then(digest),
            reason: saved.reason.clone(),
            error_id: None,
            out_reported: false,
        })
    }
}

/// A refresh hold as `.cooldowns.state` keeps it, so a restart doesn't ask the token
/// endpoint again with a token it refused for good.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
struct SavedHold {
    /// SHA-256 of the refused refresh token, in hex.
    refresh: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    access_refused: Option<String>,
    reason: String,
}

/// The subscription limit behind a pause, as Anthropic's refusal told it.
#[derive(Debug, Clone, Copy)]
pub struct LimitClaim {
    /// The pause this refusal led to. It can end before the limit resets: a pause from
    /// Retry-After is at most six hours long.
    until: DateTime<Utc>,
    /// Anthropic's name for the limit (`five_hour`, `seven_day`, ...).
    claim: &'static str,
    /// When Anthropic says the limit resets.
    resets: DateTime<Utc>,
}

#[derive(Debug, Default)]
pub struct AccountState {
    pub latency: HashMap<(String, crate::latency::Context), crate::latency::Sample>,
    /// Shared across account reloads so in-flight requests remain counted.
    pub active_requests: Arc<AtomicUsize>,
    /// Codex's `x-models-etag` from the latest response: a changed value means its model list changed.
    pub models_etag: Option<String>,
    pub disabled: bool,
    /// Cooldowns keyed by model ("*" = whole account).
    pub cooldowns: HashMap<String, DateTime<Utc>>,
    /// The `cooldowns` deadlines a rate limit set: waits a client may be told. `cool` and
    /// `refuse` share the map, so a deadline counts only while it is the one recorded here.
    pub limit_pauses: HashMap<String, DateTime<Utc>>,
    /// The `cooldowns` deadlines a stalled upstream set (`stall`), kept like `limit_pauses`:
    /// a deadline counts only while it is the one recorded here.
    pub stall_pauses: HashMap<String, DateTime<Utc>>,
    /// The limit Anthropic named when it refused a model, with the pause it led to. Kept
    /// like `limit_pauses`: it counts only while that pause is the one keeping the model away.
    pub limit_claims: HashMap<String, LimitClaim>,
    /// The refusal pausing the whole account, if one does (see [`Refusal`]).
    pub refusal: Option<Refusal>,
    /// Confirmed subscription exhaustion, distinct from temporary rate limits. A
    /// banked reset or a fresh usage poll clears it; sessions move off it.
    pub quota_cooldowns: HashMap<String, DateTime<Utc>>,
    pub quota_epoch: u64,
    /// Fingerprint bound to the quota and attribution under this same lock.
    pub credential_identity: String,
    /// Changes only when the credential's identity changes, so old attempts and
    /// upstream sockets cannot be reused for another subscription.
    pub identity_epoch: u64,
    pub quota_refreshing: bool,
    pub banked_resets: Option<crate::banked_resets::View>,
    /// Unexpired banked resets at the last good inventory read (ID, expiry, count), so
    /// one that expires unused is noticed once.
    pub reset_watch: Vec<(String, DateTime<Utc>, u64)>,
    pub window_starter: Option<crate::window_starter::View>,
    /// Foreground attempts cancel an idle-window preflight or pending send.
    pub window_starter_cancel: Option<Arc<tokio_util::sync::CancellationToken>>,
    pub strikes: u32,
    /// A refresh token the token endpoint refused for good.
    pub refresh_hold: Option<RefreshHold>,
    /// Google holds this Antigravity account out (suspended, or to be verified).
    pub google_hold: Option<crate::antigravity::Hold>,
    /// A watch-only account's latest reading from its collector (see [`crate::watch`]).
    pub watch: Option<crate::watch::View>,
    /// After `invalid_client`, no refresh before this time; and how many came in a row.
    pub refresh_backoff: Option<(DateTime<Utc>, u32)>,
    /// The access token (SHA-256) whose missing refresh token was already reported.
    pub no_refresh_reported: Option<[u8; 32]>,
    last_error: Option<AccountError>,
    pub last_used: Option<DateTime<Utc>>,
    pub counters: Counters,
    /// Subscription usage windows (Claude, ChatGPT).
    pub quota: crate::quota::Quota,
    /// Which clients and sessions used those windows.
    pub attribution: crate::attribution::Attribution,
}

impl AccountState {
    /// Invalidate subscription-specific observations while keeping lifetime
    /// counters and in-flight accounting attached to this configured slot.
    pub(crate) fn update_identity(&mut self, identity: String) -> bool {
        if self.credential_identity == identity {
            return false;
        }
        self.quota_epoch += 1;
        self.identity_epoch += 1;
        self.credential_identity = identity;
        self.quota_refreshing = false;
        self.quota = Default::default();
        self.latency.clear();
        self.cooldowns.clear();
        self.quota_cooldowns.clear();
        self.limit_pauses.clear();
        self.stall_pauses.clear();
        self.limit_claims.clear();
        self.refusal = None;
        self.models_etag = None;
        self.banked_resets = None;
        self.reset_watch.clear();
        self.window_starter = None;
        if let Some(cancel) = self.window_starter_cancel.take() {
            cancel.cancel();
        }
        self.attribution = Default::default();
        self.attribution.dirty = true;
        self.strikes = 0;
        self.refresh_hold = None;
        self.google_hold = None;
        self.watch = None;
        self.refresh_backoff = None;
        self.no_refresh_reported = None;
        self.clear_error();
        true
    }

    /// A quota reading: the windows, and the attribution of whatever rose since the last one.
    pub fn set_quota(&mut self, windows: Vec<crate::quota::Window>, plan: Option<String>) {
        self.attribution.reading(&windows, Utc::now());
        self.quota.set(windows, plan);
    }

    /// The latest problem, unless its temporary-error or pause deadline has passed.
    pub fn last_error(&self, now: DateTime<Utc>) -> Option<&str> {
        let error = self.last_error.as_ref()?;
        error.until.is_none_or(|until| until > now).then_some(error.message.as_str())
    }

    pub fn last_error_id(&self, now: DateTime<Utc>) -> Option<&str> {
        self.last_error(now)?;
        self.last_error.as_ref().map(|error| error.id.as_str())
    }

    /// Records a problem that stays until a request succeeds or the account is reset.
    /// While Google holds the account out, its hold is the error shown: what to do
    /// matters more than a passing failure, and dismissing it must stay possible.
    pub fn set_error(&mut self, message: impl Into<String>) {
        if self.google_hold.is_some() {
            return;
        }
        self.last_error = Some(AccountError {
            id: uuid::Uuid::new_v4().to_string(),
            message: message.into(),
            until: None,
            pause: None,
        });
    }

    /// A recent upstream failure, without requiring another inference to clear it.
    pub fn set_temporary_error(&mut self, message: impl Into<String>, until: DateTime<Utc>) {
        if self.google_hold.is_some() {
            return;
        }
        self.last_error = Some(AccountError {
            id: uuid::Uuid::new_v4().to_string(),
            message: message.into(),
            until: Some(until),
            pause: None,
        });
    }

    /// Clears the error shown. Google's hold, if any, shows again: only dismissing
    /// that one ([`Self::clear_error_if`]) or another way out ends it.
    pub fn clear_error(&mut self) {
        self.last_error = None;
        self.show_google_hold();
    }

    /// Shows Google's hold as the account's error, with the ID that dismisses it.
    fn show_google_hold(&mut self) {
        let Some(text) = self.google_hold.as_ref().map(|h| h.error_text()) else { return };
        let id = uuid::Uuid::new_v4().to_string();
        self.last_error = Some(AccountError { id: id.clone(), message: text, until: None, pause: None });
        if let Some(hold) = self.google_hold.as_mut() {
            hold.error_id = Some(id);
        }
    }

    /// Google's hold is over (a new sign-in, verified, or its owner said so): it and the
    /// error telling of it go.
    pub fn end_google_hold(&mut self) {
        let Some(hold) = self.google_hold.take() else { return };
        if hold.error_id.is_some() && self.last_error.as_ref().map(|e| &e.id) == hold.error_id.as_ref() {
            self.last_error = None;
        }
    }

    /// A held account just went out of rotation: show its sign-in error again, once, in
    /// case a request or the user cleared it while the account still served.
    pub fn report_held_out(&mut self) {
        let now = Utc::now();
        let Some(hold) = &self.refresh_hold else { return };
        if hold.out_reported {
            return;
        }
        if hold.error_id.is_none() || hold.error_id.as_deref() != self.last_error_id(now) {
            let text = hold.error_text();
            self.set_error(text);
        }
        let id = self.last_error_id(now).map(String::from);
        if let Some(hold) = self.refresh_hold.as_mut() {
            hold.error_id = id;
            hold.out_reported = true;
        }
    }

    /// Dismiss the displayed occurrence without losing a newer failure, including
    /// a repeated failure with the same message. An already-cleared error is OK.
    pub fn clear_error_if(&mut self, id: &str) -> bool {
        // Dismissing Google's hold is the owner saying the account may serve again.
        if self.google_hold.as_ref().is_some_and(|h| h.error_id.as_deref() == Some(id)) {
            self.end_google_hold();
            return true;
        }
        if self.last_error.as_ref().is_some_and(|error| error.id != id) {
            return false;
        }
        self.clear_error();
        true
    }

    /// The refusal pausing the whole account now: still running, and still the account-wide pause.
    fn live_refusal(&self, now: DateTime<Utc>) -> Option<&Refusal> {
        self.refusal.as_ref().filter(|r| r.until > now && self.cooldowns.get("*") == Some(&r.until))
    }

    fn pause_error(&mut self, message: &str, quota: bool, model: &str, until: DateTime<Utc>) {
        if self.google_hold.is_some() {
            return;
        }
        let pause = Some(ErrorPause { quota, model: model.to_string() });
        self.last_error = Some(AccountError {
            id: uuid::Uuid::new_v4().to_string(),
            message: message.to_string(),
            until: Some(until),
            pause,
        });
    }

    /// Ends a spent-quota error early once nothing keeps that model paused for quota,
    /// as when a usage reading or a banked reset shows the allowance is back.
    pub fn settle_quota_error(&mut self, now: DateTime<Utc>) {
        let Some(p) = self.last_error.as_ref().and_then(|e| e.pause.as_ref()).filter(|p| p.quota) else { return };
        let key = p.model.to_ascii_lowercase();
        let paused = [key.as_str(), "*"].iter().any(|m| self.quota_cooldowns.get(*m).is_some_and(|t| *t > now));
        let spent = self.quota.exhausted(if key == "*" { "" } else { &key });
        if !paused && !spent {
            self.clear_error();
        }
    }

    /// Clears routing-only pauses, holds, and inference errors when an account becomes watch-only.
    fn clear_for_watch(&mut self, has_problem: bool) {
        self.cooldowns.clear();
        self.quota_cooldowns.clear();
        self.limit_pauses.clear();
        self.stall_pauses.clear();
        self.limit_claims.clear();
        self.refresh_hold = None;
        self.refresh_backoff = None;
        self.end_google_hold();
        self.refusal = None;
        self.strikes = 0;
        if !has_problem {
            self.clear_error();
        }
    }

    /// What pauses the account, per model ("*" = every model): until when, and why
    /// (`rate_limit`, spent subscription `quota`, a quota check, `checking`, or `credit`,
    /// an API key whose prepaid credit ran out).
    pub fn pauses(&self, now: DateTime<Utc>) -> BTreeMap<String, (DateTime<Utc>, &'static str)> {
        let mut pauses: BTreeMap<String, (DateTime<Utc>, &'static str)> =
            self.cooldowns.iter().filter(|(_, t)| **t > now).map(|(k, t)| (k.clone(), (*t, "rate_limit"))).collect();
        for (model, deadline) in &self.quota_cooldowns {
            if *deadline > now && pauses.get(model).is_none_or(|(t, _)| deadline > t) {
                pauses.insert(model.clone(), (*deadline, "quota"));
            }
        }
        if let Some(r) = self.live_refusal(now)
            && pauses.get("*").is_some_and(|(t, _)| *t == r.until)
        {
            pauses.insert("*".into(), (r.until, "credit"));
        }
        if self.quota_refreshing {
            pauses.insert("*".into(), (now + chrono::Duration::seconds(30), "checking"));
        }
        // A used-up usage window blocks every model until it resets.
        if let Some(t) = self
            .quota
            .exhausted_until("")
            .or_else(|| self.quota.exhausted("").then(|| now + chrono::Duration::minutes(5)))
            && !self.quota_refreshing
            && pauses.get("*").is_none_or(|(existing, _)| t > *existing)
        {
            pauses.insert("*".into(), (t, "quota"));
        }
        pauses
    }
}

/// Counts an actual request attempt, including streaming, until completion or cancellation.
pub struct RequestLoad(Arc<AtomicUsize>);

impl RequestLoad {
    pub fn new(account: &Account) -> Self {
        let state = account.state.lock();
        if let Some(cancel) = &state.window_starter_cancel {
            cancel.cancel();
        }
        let active = state.active_requests.clone();
        active.fetch_add(1, Ordering::Relaxed);
        Self(active)
    }
}

impl Drop for RequestLoad {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct Account {
    pub id: String,
    pub provider: Provider,
    pub label: String,
    pub path: Option<PathBuf>,
    /// Display name of the openai-compatibility group.
    pub group: Option<String>,
    /// Public model name -> upstream model name. Empty = provider default families.
    pub models: Vec<ModelAlias>,
    pub headers: BTreeMap<String, String>,
    pub proxy_url: Option<String>,
    pub cred: Arc<RwLock<Credential>>,
    /// Shared by config-only replacements so an in-flight refresh publishes its
    /// identity epoch to the currently selected Account allocation as well.
    pub state: Arc<Mutex<AccountState>>,
    pub refresh_lock: Arc<tokio::sync::Mutex<()>>,
    /// Rotated credentials that still need saving. Shared with in-flight users
    /// across account/config reloads, as are the credentials and refresh lock.
    pub pending_oauth_save: Arc<Mutex<Option<PendingOAuthSave>>>,
    /// Stable per-account device id for Claude cloaking.
    pub device_id: String,
    pub session_id: String,
    /// Models the upstream lists for this account (Antigravity, Claude and Codex sign-ins).
    pub discovered: RwLock<Vec<String>>,
    /// Models the provider answered 404 for on this account (Antigravity), until when:
    /// they don't route here until its model list is read again or the time passes.
    pub unoffered: RwLock<HashMap<String, DateTime<Utc>>>,
    /// Models added from the dashboard (`extra-models`) until Fusebox knows them.
    pub extra: Vec<String>,
    /// Clients reach this account as `prefix/model`.
    pub prefix: Option<String>,
    /// Model patterns this account must not serve.
    pub excluded: Vec<String>,
    /// OAuth model renames (config `oauth-model-alias` + the file's `model_aliases`).
    pub aliases: Vec<OAuthAlias>,
    /// Higher goes first; lower priorities only take over (the file's or key's `priority`).
    pub priority: i32,
    /// The billing day set by hand (the file's `billing`), for subscriptions whose
    /// provider gives no date.
    pub billing: Option<crate::quota::Billing>,
    /// The usage collector whose reading of this account's quota it shows (the file's
    /// `quota_collector`): a watch-only account, which never routes and has no sign-in
    /// here. See [`crate::watch`].
    pub watch: Option<String>,
}

/// `gemini-3-8-flash` -> `gemini-3.8-flash`, `gpt-6-1-sol` -> `gpt-6.1-sol`
/// (single digits joined by a hyphen are a version number).
fn dot_versions(m: &str) -> String {
    let b = m.as_bytes();
    let mut out = String::with_capacity(m.len());
    for (i, c) in m.char_indices() {
        let digit = |j: usize| b.get(j).is_some_and(|c| c.is_ascii_digit());
        let lone = |j: usize| digit(j) && !digit(j.wrapping_sub(1)) && !digit(j + 1);
        // Only between two single digits, so dates (20251001) are left alone.
        if c == '-' && i > 0 && lone(i - 1) && lone(i + 1) && (i < 2 || b[i - 2] == b'-') {
            out.push('.');
        } else {
            out.push(c);
        }
    }
    out
}

/// `*` wildcard match, case-insensitive (`gemini-2.5-*`, `*-preview`, `*flash*`).
pub fn wildcard(pattern: &str, s: &str) -> bool {
    let pattern = pattern.trim();
    if !pattern.contains('*') {
        return pattern.eq_ignore_ascii_case(s);
    }
    let mut rest = s.as_bytes();
    let mut parts = pattern.split('*').enumerate().peekable();
    while let Some((i, part)) = parts.next() {
        let part = part.as_bytes();
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            if !rest.get(..part.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(part)) {
                return false;
            }
            rest = &rest[part.len()..];
        } else if parts.peek().is_none() {
            return rest
                .get(rest.len().saturating_sub(part.len())..)
                .is_some_and(|suffix| suffix.len() == part.len() && suffix.eq_ignore_ascii_case(part));
        } else {
            let Some(at) = rest.windows(part.len()).position(|window| window.eq_ignore_ascii_case(part)) else {
                return false;
            };
            rest = &rest[at + part.len()..];
        }
    }
    true
}

impl Account {
    pub fn first_party(&self, model: &str) -> bool {
        !self.models.is_empty() || self.provider.first_party(model)
    }

    pub fn is_oauth(&self) -> bool {
        matches!(*self.cred.read(), Credential::OAuth(_))
    }

    /// Wonder Full is a Muse Code subscription offering, not a pay-as-you-go
    /// Model API model. Explicit model mappings can describe other entitlements.
    fn default_model_allowed(&self, model: &str) -> bool {
        self.provider != Provider::Meta
            || !model.to_ascii_lowercase().starts_with("muse-wonder-full")
            || self.is_oauth()
    }

    /// Upstream model name if this account can serve `model`.
    pub fn resolve(&self, model: &str) -> Option<String> {
        self.resolve_with(model, false)
    }

    fn excludes(&self, upstream: &str) -> bool {
        self.excluded.iter().any(|p| wildcard(p, upstream))
    }

    /// `forced`: the client named this provider explicitly, so any model of its family goes.
    pub fn resolve_with(&self, model: &str, forced: bool) -> Option<String> {
        self.resolve_inner(model, forced).filter(|m| !self.excludes(m) && !self.is_unoffered(m))
    }

    fn is_unoffered(&self, upstream: &str) -> bool {
        let unoffered = self.unoffered.read();
        !unoffered.is_empty()
            && unoffered.iter().any(|(m, until)| m.eq_ignore_ascii_case(upstream) && *until > Utc::now())
    }

    fn resolve_inner(&self, model: &str, forced: bool) -> Option<String> {
        if !self.models.is_empty() {
            return self.models.iter().find(|m| m.public().eq_ignore_ascii_case(model)).map(|m| m.name.clone());
        }
        if let Some(a) = self.aliases.iter().find(|a| a.alias.eq_ignore_ascii_case(model)) {
            return Some(a.name.clone());
        }
        // Renamed without `fork`: the original name is gone.
        if self.aliases.iter().any(|a| a.name.eq_ignore_ascii_case(model) && !a.fork) {
            return None;
        }
        if !self.default_model_allowed(model) {
            return None;
        }
        let aggregator = matches!(self.provider, Provider::Antigravity | Provider::Devin);
        let builtin = if forced {
            aggregator || self.provider.family(model)
        } else {
            !self.lists_own_models() && self.provider.serves(model)
        };
        let known = builtin
            || self.discovered.read().iter().any(|m| m.eq_ignore_ascii_case(model))
            || self.extra.iter().any(|m| m.eq_ignore_ascii_case(model));
        known.then(|| self.upstream_name(model))
    }

    /// An Antigravity account that reported its models serves only those (and `extra-models`):
    /// Google offers each account its own list and refuses the rest with a 404. Until it
    /// reports, the built-in list stands in.
    pub fn lists_own_models(&self) -> bool {
        self.provider == Provider::Antigravity && !self.discovered.read().is_empty()
    }

    /// Kimi Code exposes `k3`, `kimi-for-coding`, ... while clients use `kimi-*` names.
    fn upstream_name(&self, model: &str) -> String {
        if self.provider != Provider::Kimi || self.custom_base() {
            return model.to_string();
        }
        let base = model.trim().to_ascii_lowercase();
        let base = base.trim_end_matches("[1m]");
        match base {
            "kimi-k2.8" | "kimi-k2.8-code" | "kimi-k2.7-code" | "kimi-for-coding" => "kimi-for-coding".into(),
            "kimi-k2.7-code-highspeed" | "kimi-for-coding-highspeed" => "kimi-for-coding-highspeed".into(),
            other => other.strip_prefix("kimi-").unwrap_or(other).to_string(),
        }
    }

    /// True when an API key points at a non-default endpoint.
    fn custom_base(&self) -> bool {
        match &*self.cred.read() {
            Credential::ApiKey { base_url, .. } => base_url.as_ref().is_some_and(|b| !b.trim().is_empty()),
            Credential::OAuth(_) => false,
        }
    }

    /// Whether `model` is one of `public_models()`, without building the list. The
    /// list keeps the first spelling of each name, so only that entry decides.
    pub fn lists(&self, model: &str) -> bool {
        let same = |m: &str| m.eq_ignore_ascii_case(model);
        if !self.models.is_empty() {
            return self.models.iter().any(|m| same(m.public()) && !self.excludes(&m.name));
        }
        let shown = |m: &str| {
            self.default_model_allowed(m)
                && !self.excludes(m)
                && !self.aliases.iter().any(|a| a.name.eq_ignore_ascii_case(m) && !a.fork)
        };
        let builtin: &[&str] = if self.lists_own_models() { &[] } else { self.provider.builtin_models() };
        let first = match builtin.iter().find(|m| same(m)) {
            Some(m) => Some(shown(m)),
            None => match self.discovered.read().iter().find(|m| same(m)) {
                Some(m) => Some(shown(m)),
                None => self.extra.iter().find(|m| same(m)).map(|m| shown(m)),
            },
        };
        first == Some(true) || self.aliases.iter().any(|a| same(&a.alias) && !self.excludes(&a.name))
    }

    pub fn public_models(&self) -> Vec<String> {
        if !self.models.is_empty() {
            return self.models.iter().filter(|m| !self.excludes(&m.name)).map(|m| m.public().to_string()).collect();
        }
        let builtin: &[&str] = if self.lists_own_models() { &[] } else { self.provider.builtin_models() };
        let mut out: Vec<String> = builtin.iter().map(|s| s.to_string()).collect();
        for m in self.discovered.read().iter().chain(&self.extra) {
            if !out.iter().any(|o| o.eq_ignore_ascii_case(m)) {
                out.push(m.clone());
            }
        }
        out.retain(|m| {
            self.default_model_allowed(m)
                && !self.excludes(m)
                && !self.aliases.iter().any(|a| a.name.eq_ignore_ascii_case(m) && !a.fork)
        });
        for a in &self.aliases {
            if !self.excludes(&a.name) && !out.iter().any(|o| o.eq_ignore_ascii_case(&a.alias)) {
                out.push(a.alias.clone());
            }
        }
        out
    }

    pub fn cooling_until(&self, model: &str) -> Option<DateTime<Utc>> {
        let quota_model = self.resolve(model).unwrap_or_else(|| model.to_string());
        let key = model.to_ascii_lowercase();
        let up_key = quota_model.to_ascii_lowercase();
        let st = self.state.lock();
        let now = Utc::now();
        if st.quota_refreshing {
            return Some(now + chrono::Duration::seconds(30));
        }
        // A used-up quota window counts as a cooldown, so we don't wait for the 429.
        let spent = st
            .quota
            .exhausted_until(&quota_model)
            .or_else(|| st.quota.exhausted(&quota_model).then(|| Utc::now() + chrono::Duration::minutes(5)));
        [
            st.cooldowns.get("*"),
            st.cooldowns.get(&key),
            st.cooldowns.get(&up_key),
            st.quota_cooldowns.get("*"),
            st.quota_cooldowns.get(&key),
            st.quota_cooldowns.get(&up_key),
            spent.as_ref(),
        ]
        .into_iter()
        .flatten()
        .filter(|t| **t > now)
        .max()
        .copied()
    }

    pub fn exhausted_until(&self, model: &str) -> Option<DateTime<Utc>> {
        let quota_model = self.resolve(model).unwrap_or_else(|| model.to_string());
        let key = model.to_ascii_lowercase();
        let up_key = quota_model.to_ascii_lowercase();
        let st = self.state.lock();
        let spent = st
            .quota
            .exhausted_until(&quota_model)
            .or_else(|| st.quota.exhausted(&quota_model).then(|| Utc::now() + chrono::Duration::minutes(5)));
        [st.quota_cooldowns.get("*"), st.quota_cooldowns.get(&key), st.quota_cooldowns.get(&up_key), spent.as_ref()]
            .into_iter()
            .flatten()
            .filter(|t| **t > Utc::now())
            .max()
            .copied()
    }

    fn model_key(&self, model: &str) -> String {
        if model == "*" {
            return "*".into();
        }
        self.resolve(model).unwrap_or_else(|| model.to_string()).to_ascii_lowercase()
    }

    /// Remembers the limit Anthropic named, and its reset, when it refused `model` and that
    /// paused it until `until`.
    pub fn name_limit(&self, model: &str, until: DateTime<Utc>, claim: &'static str, resets: DateTime<Utc>) {
        let mut st = self.state.lock();
        let now = Utc::now();
        let key = self.model_key(model);
        st.limit_claims.retain(|_, named| named.until > now);
        st.limit_claims.insert(key, LimitClaim { until, claim, resets });
    }

    /// Which of Anthropic's limits keeps `model` off this Claude subscription until
    /// `until`, by Anthropic's name for it, and when it resets: the one its refusal named,
    /// else the used-up window of a usage reading, when that window's reset is what the
    /// pause waits for. None when neither names a subscription limit (a burst rate limit,
    /// a quota check, spent quota known only from an error text), and for API keys, which
    /// have no such limits. The reset is never before `until`: the account is away till then.
    pub fn spent_limit(&self, model: &str, until: DateTime<Utc>) -> Option<(&'static str, DateTime<Utc>)> {
        if self.provider != Provider::Claude || !self.is_oauth() {
            return None;
        }
        let quota_model = self.resolve(model).unwrap_or_else(|| model.to_string());
        let key = model.to_ascii_lowercase();
        let up_key = quota_model.to_ascii_lowercase();
        let named = {
            let st = self.state.lock();
            st.limit_claims
                .get(&key)
                .or_else(|| st.limit_claims.get(&up_key))
                .copied()
                .filter(|named| named.until == until)
        };
        if let Some(named) = named {
            return Some((named.claim, named.resets.max(until)));
        }
        self.exhausted_until(model).filter(|spent| *spent >= until)?;
        self.state.lock().quota.spent_window(&quota_model).filter(|(_, resets)| *resets >= until)
    }

    /// Records confirmed quota exhaustion, unless a banked reset is being applied.
    pub fn exhaust(&self, model: &str, until: DateTime<Utc>, reason: &str) {
        let epoch = self.quota_epoch();
        self.cool_quota(model, until, reason, epoch);
    }

    /// Pauses the account (or one model) for a problem that stays shown until a
    /// request succeeds, such as a sign-in or permission problem (stalls use `stall`).
    pub fn cool(&self, model: Option<&str>, until: DateTime<Utc>, reason: &str) {
        let key = model.map_or_else(|| "*".to_string(), |m| self.model_key(m));
        let mut st = self.state.lock();
        let now = Utc::now();
        if until <= now || st.cooldowns.get(&key).copied().filter(|t| *t > now).is_none_or(|e| until >= e) {
            st.cooldowns.insert(key.clone(), until);
            st.limit_pauses.remove(&key);
            st.stall_pauses.remove(&key);
        }
        st.set_error(reason);
    }

    /// Keeps `upstream` off an account its provider says doesn't offer it, until its
    /// model list is read again ([`Self::offers_again`]) or `until`, even when a client
    /// names the provider. Not a pause and not a fault of the account: it routes as before
    /// for every other model, and the error clears itself.
    pub fn not_offered(&self, upstream: &str, until: DateTime<Utc>, reason: &str) {
        let mut unoffered = self.unoffered.write();
        let now = Utc::now();
        unoffered.retain(|_, t| *t > now);
        unoffered.insert(upstream.to_string(), until);
        drop(unoffered);
        self.state.lock().set_temporary_error(reason, now + chrono::Duration::minutes(10));
    }

    /// A fresh model list says what the account offers now; earlier 404s are answered.
    pub fn offers_again(&self) {
        self.unoffered.write().clear();
    }

    /// Pauses a model whose upstream sent nothing before the first-token deadline, so its
    /// next requests go to another account. The error stays until a request succeeds.
    pub fn stall(&self, model: &str, until: DateTime<Utc>, reason: &str) {
        let key = self.model_key(model);
        let mut st = self.state.lock();
        let now = Utc::now();
        st.stall_pauses.retain(|_, t| *t > now);
        if until <= now || st.cooldowns.get(&key).copied().filter(|t| *t > now).is_none_or(|e| until >= e) {
            st.cooldowns.insert(key.clone(), until);
            st.limit_pauses.remove(&key);
            st.stall_pauses.insert(key, until);
        }
        st.set_error(reason);
    }

    /// Pauses a model for a rate limit; the error ends with the pause.
    pub fn rate_limit(&self, model: &str, until: DateTime<Utc>, reason: &str) {
        let key = self.model_key(model);
        let mut st = self.state.lock();
        let now = Utc::now();
        st.limit_pauses.retain(|_, t| *t > now);
        let existing = st.cooldowns.get(&key).copied().filter(|t| *t > now);
        let effective = if until <= now || existing.is_none_or(|e| until >= e) {
            st.cooldowns.insert(key.clone(), until);
            st.limit_pauses.insert(key.clone(), until);
            st.stall_pauses.remove(&key);
            st.limit_claims.remove(&key);
            until
        } else {
            existing.unwrap()
        };
        st.pause_error(reason, false, &key, effective);
    }

    /// Pauses the whole account for a refusal only its owner can fix, such as a used-up
    /// API credit balance. Requests meanwhile get the provider's answer (`refusal`); the
    /// error ends with the pause.
    pub fn refuse(&self, until: DateTime<Utc>, reason: &str, status: u16, message: &str) {
        let mut st = self.state.lock();
        let now = Utc::now();
        let existing = st.cooldowns.get("*").copied().filter(|t| *t > now);
        let effective = if until <= now || existing.is_none_or(|e| until >= e) {
            st.cooldowns.insert("*".into(), until);
            st.limit_pauses.remove("*");
            st.stall_pauses.remove("*");
            st.refusal = Some(Refusal { until, status, message: message.to_string(), reason: reason.to_string() });
            until
        } else {
            existing.unwrap()
        };
        st.pause_error(reason, false, "*", effective);
    }

    /// The refusal pausing the whole account, while it does: status and message. It is kept
    /// apart from the account error, so clearing or replacing that changes no answer.
    pub fn refusal(&self) -> Option<(u16, String)> {
        let st = self.state.lock();
        st.live_refusal(Utc::now()).map(|r| (r.status, r.message.clone()))
    }

    /// Whether only rate limits, spent quota or a quota check keep `model` off this account,
    /// so its return is a wait a client may be told. A sign-in or permission pause (`cool`)
    /// is not one, nor is a refusal or a stalled upstream (`stall`). All share `cooldowns` with rate limits:
    /// a rate limit is the deadline `rate_limit` recorded in `limit_pauses`.
    pub fn paused_by_limit(&self, model: &str) -> bool {
        let quota_model = self.resolve(model).unwrap_or_else(|| model.to_string());
        let key = model.to_ascii_lowercase();
        let up_key = quota_model.to_ascii_lowercase();
        let st = self.state.lock();
        let now = Utc::now();
        ["*", key.as_str(), up_key.as_str()]
            .into_iter()
            .all(|k| st.cooldowns.get(k).is_none_or(|t| *t <= now || st.limit_pauses.get(k) == Some(t)))
    }

    /// Whether a stalled upstream (`stall`) keeps `model` off this account, with nothing
    /// but rate limits or spent quota besides: a short wait that is no rate limit.
    pub fn paused_by_stall(&self, model: &str) -> bool {
        let quota_model = self.resolve(model).unwrap_or_else(|| model.to_string());
        let key = model.to_ascii_lowercase();
        let up_key = quota_model.to_ascii_lowercase();
        let st = self.state.lock();
        let now = Utc::now();
        let live = |k: &str| st.cooldowns.get(k).filter(|t| **t > now);
        let stalled = |k: &str| live(k).is_some_and(|t| st.stall_pauses.get(k) == Some(t));
        let limited = |k: &str| live(k).is_some_and(|t| st.limit_pauses.get(k) == Some(t));
        let keys = ["*", key.as_str(), up_key.as_str()];
        keys.iter().any(|k| stalled(k)) && keys.iter().all(|k| live(k).is_none() || stalled(k) || limited(k))
    }

    pub fn quota_epoch(&self) -> u64 {
        self.state.lock().quota_epoch
    }

    pub fn cool_quota(&self, model: &str, until: DateTime<Utc>, reason: &str, epoch: u64) {
        let key = self.model_key(model);
        let mut st = self.state.lock();
        let now = Utc::now();
        if st.quota_epoch == epoch && !st.quota_refreshing {
            let existing = st.quota_cooldowns.get(&key).copied().filter(|t| *t > now);
            let effective = if until <= now || existing.is_none_or(|e| until >= e) {
                st.quota_cooldowns.insert(key.clone(), until);
                until
            } else {
                existing.unwrap()
            };
            st.pause_error(reason, true, &key, effective);
        }
    }

    pub fn record_ok(&self) {
        let mut st = self.state.lock();
        st.strikes = 0;
        // Serving on until the access token expires doesn't end the need to sign in again.
        let holding = st.refresh_hold.as_ref().filter(|hold| match &*self.cred.read() {
            Credential::OAuth(o) => hold.applies(o),
            Credential::ApiKey { .. } => false,
        });
        if holding.is_none_or(|hold| hold.error_id.as_deref() != st.last_error_id(Utc::now())) {
            st.clear_error();
        }
    }

    /// Google holds this account out, and why (see [`crate::antigravity::Hold`]).
    pub fn google_hold(&self) -> Option<crate::antigravity::Hold> {
        self.state.lock().google_hold.clone()
    }

    /// Takes the account out of rotation for Google's reason, with an error that says
    /// what to do. A new sign-in, dismissing the error or (for a verification) Google's
    /// own `loadCodeAssist` ends it; a request that was already running when it came
    /// doesn't. The first verification check waits its full interval from now.
    pub fn hold_for_google(&self, hold: crate::antigravity::Hold) {
        let mut st = self.state.lock();
        st.google_hold = Some(hold);
        st.show_google_hold();
        st.quota.plan_checked_at = Some(Utc::now());
    }

    pub fn release_google_hold(&self) {
        self.state.lock().end_google_hold();
    }

    /// Out of rotation until its owner acts: its refresh token was refused for good and its
    /// access token can't serve any more (see [`RefreshHold`]), or Google holds it out.
    pub fn held_out(&self) -> bool {
        let st = self.state.lock();
        if st.google_hold.is_some() {
            return true;
        }
        let Some(hold) = &st.refresh_hold else { return false };
        match &*self.cred.read() {
            Credential::OAuth(o) => hold.applies(o) && hold.out(o, Utc::now()),
            Credential::ApiKey { .. } => false,
        }
    }

    /// The provider refused the access token of an account whose refresh token it refused
    /// too, so the account goes out of rotation now rather than when the token expires.
    pub fn refuse_access(&self) -> bool {
        let mut st = self.state.lock();
        let cred = self.cred.read();
        let (Some(hold), Credential::OAuth(o)) = (st.refresh_hold.as_mut(), &*cred) else { return false };
        if !hold.applies(o) {
            return false;
        }
        hold.access_refused = Some(token_digest(&o.access_token));
        drop(cred);
        st.report_held_out();
        true
    }

    pub fn snapshot(&self) -> Value {
        let st = self.state.lock();
        let now = Utc::now();
        let pauses = st.pauses(now);
        let cooldowns: BTreeMap<&str, String> = pauses.iter().map(|(k, (t, _))| (k.as_str(), t.to_rfc3339())).collect();
        let kinds: BTreeMap<&str, &str> = pauses.iter().map(|(k, (_, kind))| (k.as_str(), *kind)).collect();
        let (kind, expires, email) = match &*self.cred.read() {
            Credential::OAuth(o) if o.raw.contains_key("service_account") => ("service-account", None, o.email.clone()),
            Credential::OAuth(o) => ("oauth", o.expires_at.map(|t| t.to_rfc3339()), o.email.clone()),
            Credential::ApiKey { .. } => ("api-key", None, None),
        };
        let mut out = serde_json::json!({
            "id": self.id,
            "provider": self.provider,
            "label": self.label,
            "email": email,
            "kind": kind,
            "group": self.group,
            "file": self.path.as_ref().and_then(|p| p.file_name()).map(|f| f.to_string_lossy().to_string()),
            // A watch-only account is out of rotation by design, not switched off: it
            // shows like any other, with what its collector read.
            "disabled": st.disabled && self.watch.is_none(),
            "watch": self.watch.as_ref().map(|collector| crate::watch::snapshot(collector, st.watch.as_ref())),
            "cooldowns": cooldowns,
            "cooldown_kinds": kinds,
            "quota_reset_unknown": st.quota.reset_unknown(""),
            "last_error": st.last_error(now),
            "last_error_id": st.last_error_id(now),
            "last_error_until": st.last_error.as_ref().and_then(|e| e.until).filter(|t| *t > now),
            "last_used": st.last_used.map(|t| t.to_rfc3339()),
            "expires_at": expires,
            "counters": st.counters,
            "priority": self.priority,
            "quota": st.quota,
            "banked_resets": st.banked_resets,
            "google_hold": st.google_hold,
            "window_starter": st.window_starter,
            "models": self.public_models(),
            "takes_billing": self.takes_billing(),
            "billing": self.billing.as_ref().map(|b| serde_json::json!({
                "date": b.date,
                "period": b.period,
                "ends": b.ends,
                "plan_changed": b.plan_changed(st.quota.plan.as_deref()),
            })),
        });
        // A billing day set by hand shows as the renewal wherever the provider's would.
        if st.quota.renewal.is_none()
            && let Some(r) = self.renewal(&st.quota)
        {
            out["quota"]["renewal"] = serde_json::to_value(r).unwrap_or(Value::Null);
        }
        if self.provider == Provider::Meta
            && let Some(name) = self.meta_plan_name(&st.quota)
        {
            out["quota"]["plan_name"] = name.into();
        }
        out
    }

    /// The Meta tier's name as the account file saved it from a mint, without Meta's
    /// "Muse Code " product prefix ("Max Usage"). Meta's later mints name no tier, so
    /// the saved name stands until a mint or stream frame reports a different tier id:
    /// then it is hidden rather than shown for a tier the account left.
    pub fn meta_plan_name(&self, quota: &crate::quota::Quota) -> Option<String> {
        let cred = self.cred.read();
        let Credential::OAuth(o) = &*cred else { return None };
        let name = o.field("subs_tier_name")?;
        if let (Some(saved), Some(seen)) = (o.field("subs_tier_id"), quota.meta_tier.as_deref())
            && saved != seen
        {
            return None;
        }
        let short = name.strip_prefix("Muse Code ").map(str::trim).filter(|s| !s.is_empty());
        Some(short.unwrap_or(name).to_string())
    }

    /// When the subscription charges next: the provider's date, else the day set by hand.
    pub fn renewal(&self, quota: &crate::quota::Quota) -> Option<crate::quota::Renewal> {
        quota.renewal.clone().or_else(|| self.billing.as_ref().map(|b| b.renewal(quota.plan.as_deref())))
    }

    /// Sign-ins whose provider gives no billing date, so one can be set by hand. ChatGPT
    /// gives its own.
    pub fn takes_billing(&self) -> bool {
        self.path.is_some()
            && matches!(self.provider, Provider::Claude | Provider::Meta)
            && matches!(&*self.cred.read(), Credential::OAuth(o) if !o.raw.contains_key("service_account"))
    }
}

// --------------------------------------------------------------------- loading

fn parse_time(v: &Value) -> Option<DateTime<Utc>> {
    match v {
        Value::String(s) => DateTime::parse_from_rfc3339(s).ok().map(|t| t.with_timezone(&Utc)),
        Value::Number(n) => {
            let n = n.as_i64()?;
            let secs = if n > 10_000_000_000 { n / 1000 } else { n };
            DateTime::from_timestamp(secs, 0)
        }
        _ => None,
    }
}

pub fn file_provider(kind: &str) -> Option<Provider> {
    let k = kind.trim().to_ascii_lowercase();
    if k.starts_with("kimi") {
        return Some(Provider::Kimi);
    }
    match k.as_str() {
        "gemini" | "gemini-cli" | "aistudio" | "compat" | "openai-compat" => None,
        other => Provider::parse(other),
    }
}

pub fn read_oauth_file(path: &Path) -> Option<(Provider, OAuth, bool, Map<String, Value>)> {
    let text = std::fs::read_to_string(path).ok()?;
    let map: Map<String, Value> = serde_json::from_str(&text).ok()?;
    let provider = file_provider(map.get("type").and_then(Value::as_str)?)?;
    let s = |k: &str| map.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let mut access = s("access_token");
    if provider == Provider::Meta {
        // Meta requests use the API key minted from the device token.
        access = s("api_key").or(access).filter(|t| !t.starts_with("dca:"));
    }
    if provider == Provider::Devin {
        access = s("session_token").or_else(|| s("api_key")).or(access);
    }
    let mut oauth = OAuth {
        access_token: access.unwrap_or_default(),
        refresh_token: s("refresh_token").unwrap_or_default(),
        expires_at: map.get("expired").or_else(|| map.get("expires_at")).and_then(parse_time),
        email: s("email").or_else(|| s("client_email")),
        account_id: s("account_id").or_else(|| s("account_uuid")),
        base_url: s("base_url"),
        project_id: s("project_id")
            .or_else(|| map.get("service_account").and_then(|v| v["project_id"].as_str()).map(String::from)),
        raw: map.clone(),
    };
    // A watch-only account has no sign-in here: whatever tokens its file still holds are
    // never loaded, so nothing can send them.
    if map.contains_key(WATCH_FIELD) {
        oauth.access_token.clear();
        oauth.refresh_token.clear();
        oauth.expires_at = None;
        for key in TOKEN_FIELDS {
            oauth.raw.remove(*key);
        }
    }
    let disabled = map.get("disabled").and_then(Value::as_bool).unwrap_or(false);
    Some((provider, oauth, disabled, map))
}

/// The credential-file field that makes an account watch-only: the ID of the usage
/// collector whose reading of the account's quota it shows (see [`crate::watch`]).
pub const WATCH_FIELD: &str = "quota_collector";

/// Credential-file fields that carry a sign-in. A watch-only file keeps none.
pub const TOKEN_FIELDS: &[&str] =
    &["access_token", "refresh_token", "expired", "expires_at", "api_key", "session_token", "id_token"];

/// A credential file's watch-only collector, or why the field can't be used (a problem
/// that keeps the account off). Only Antigravity accounts can be watch-only.
fn file_watch(provider: Provider, map: &Map<String, Value>, name: &str) -> (Option<String>, Option<String>) {
    let Some(value) = map.get(WATCH_FIELD) else { return (None, None) };
    if provider != Provider::Antigravity {
        return (None, Some(format!("{WATCH_FIELD} in {name} works only for Antigravity accounts")));
    }
    match value.as_str().and_then(|s| uuid::Uuid::parse_str(s.trim()).ok()) {
        Some(id) => (Some(id.to_string()), None),
        None => (None, Some(format!("{WATCH_FIELD} in {name} is not a collector ID"))),
    }
}

/// Makes a credential file watch-only for a collector, removing its sign-in and its
/// off switch in the same write; or (`None`) ends that, leaving the account switched off
/// until someone signs in to it again.
pub fn set_file_watch(path: &Path, collector: Option<&str>) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let mut map: Map<String, Value> = serde_json::from_str(&text).map_err(std::io::Error::other)?;
    match collector {
        Some(id) => {
            for key in TOKEN_FIELDS {
                map.remove(*key);
            }
            map.remove("disabled");
            map.insert(WATCH_FIELD.into(), id.into());
        }
        None => {
            map.remove(WATCH_FIELD);
            map.insert("disabled".into(), Value::Bool(true));
        }
    }
    write_credential(path, &map)
}

/// Writes a new watch-only Antigravity credential file. It must not exist yet.
pub fn create_watch_file(path: &Path, collector: &str, name: &str) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "that account file already exists"));
    }
    let mut map = Map::new();
    map.insert("type".into(), Provider::Antigravity.as_str().into());
    map.insert("user_name".into(), name.into());
    map.insert(WATCH_FIELD.into(), collector.into());
    write_credential(path, &map)
}

/// Writes refreshed tokens back into the credential file, keeping unknown fields.
pub fn write_oauth_file(path: &Path, provider: Provider, o: &OAuth, extra: &[(&str, Value)]) -> std::io::Result<()> {
    write_oauth_file_inner(path, provider, o, extra, false)
}

/// Why a sign-in to a watch-only Antigravity account is refused.
pub const WATCH_ONLY_SIGN_IN: &str = "This Antigravity account is watch-only, so Fusebox keeps no Google sign-in for it. Use Stop watching on the account first if Fusebox should use it.";

/// Whether a watch-only Antigravity account in `dir` is the Google account `o` signs in
/// to: the same email in any case, or the same identity. A file can differ from a fresh
/// sign-in (an email's case, a base URL, an account id) and still be that account.
pub fn watches_google_account(dir: &Path, o: &OAuth) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    let exact = Credential::OAuth(o.clone()).identity(Provider::Antigravity);
    let email = o.email.as_deref().map(str::trim).filter(|e| !e.is_empty());
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
        .filter_map(|path| read_oauth_file(&path))
        .any(|(provider, file, _, map)| {
            provider == Provider::Antigravity
                && map.contains_key(WATCH_FIELD)
                && (file.email.as_deref().zip(email).is_some_and(|(a, b)| a.trim().eq_ignore_ascii_case(b))
                    || Credential::OAuth(file).identity(provider) == exact)
        })
}

/// Writes an interactive sign-in to a credential file in one atomic write.
/// Refuses a watch-only Antigravity file ([`WATCH_ONLY_SIGN_IN`]): it stays watch-only
/// and keeps no sign-in. On any other file it removes a stray `quota_collector` marker,
/// and removes `"disabled"` only when the file had that marker or no sign-in tokens
/// (after **Stop watching**), preserving an operator's disable switch on an ordinary
/// credentialed account.
pub fn write_sign_in_file(path: &Path, provider: Provider, o: &OAuth, extra: &[(&str, Value)]) -> std::io::Result<()> {
    write_oauth_file_inner(path, provider, o, extra, true)
}

fn write_oauth_file_inner(
    path: &Path,
    provider: Provider,
    o: &OAuth,
    extra: &[(&str, Value)],
    sign_in: bool,
) -> std::io::Result<()> {
    // The file owns operator settings, including their removal. Overlaying it on
    // stale raw metadata would resurrect fields such as `disabled` or `priority`.
    let mut map = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Map<String, Value>>(&t).ok())
        .unwrap_or_else(|| o.raw.clone());
    if sign_in {
        // Google bans proxied Antigravity use: a watch-only account never gets a sign-in
        // here, and a sign-in never makes it serve requests.
        if provider == Provider::Antigravity && map.contains_key(WATCH_FIELD) {
            return Err(std::io::Error::other(WATCH_ONLY_SIGN_IN));
        }
        // On other providers the marker is a mistake that only keeps the account off.
        let was_watch = map.remove(WATCH_FIELD).is_some();
        let lacked_tokens =
            !TOKEN_FIELDS.iter().any(|k| map.get(*k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()));
        if was_watch || lacked_tokens {
            map.remove("disabled");
        }
    }
    map.insert("type".into(), provider.as_str().into());
    map.insert("access_token".into(), o.access_token.clone().into());
    map.insert("refresh_token".into(), o.refresh_token.clone().into());
    if let Some(e) = &o.email {
        map.insert("email".into(), e.clone().into());
    }
    if let Some(t) = o.expires_at {
        map.insert("expired".into(), t.to_rfc3339().into());
    }
    if let Some(a) = &o.account_id {
        let key = if provider == Provider::Claude { "account_uuid" } else { "account_id" };
        map.insert(key.into(), a.clone().into());
    }
    if let Some(p) = &o.project_id {
        map.insert("project_id".into(), p.clone().into());
    }
    if let Some(b) = &o.base_url {
        map.insert("base_url".into(), b.clone().into());
    }
    if provider == Provider::Meta {
        map.insert("api_key".into(), o.access_token.clone().into());
    }
    if provider == Provider::Devin {
        map.insert("api_key".into(), o.access_token.clone().into());
        map.insert("session_token".into(), o.access_token.clone().into());
        map.remove("access_token");
    }
    if o.refresh_token.is_empty() {
        map.remove("refresh_token");
    }
    map.insert("last_refresh".into(), Utc::now().to_rfc3339().into());
    for (k, v) in extra {
        map.insert((*k).into(), v.clone());
    }
    write_credential(path, &map)
}

/// Credential files are replaced atomically and are never readable by others, not
/// even while they are being written.
fn write_credential(path: &Path, map: &Map<String, Value>) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(map)?;
    crate::files::write_private_via(path, &path.with_extension("json.tmp"), &bytes).map_err(std::io::Error::other)
}

/// Sets or removes one top-level field of a credential file, keeping everything else.
pub fn set_file_field(path: &Path, key: &str, value: Option<Value>) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let mut map: Map<String, Value> = serde_json::from_str(&text).map_err(std::io::Error::other)?;
    match value {
        Some(v) => map.insert(key.into(), v),
        None => map.remove(key),
    };
    write_credential(path, &map)
}

pub fn set_file_disabled(path: &Path, disabled: bool) -> std::io::Result<()> {
    set_file_field(path, "disabled", disabled.then_some(Value::Bool(true)))
}

/// `sk-ant…f3e2`: whole characters, so keys that aren't ASCII can't split one.
fn mask(key: &str) -> String {
    let k: Vec<char> = key.trim().chars().collect();
    let take = |r: std::ops::Range<usize>| k[r].iter().collect::<String>();
    if k.len() <= 10 {
        return format!("{}…", take(0..k.len().min(3)));
    }
    format!("{}…{}", take(0..6), take(k.len() - 4..k.len()))
}

/// The account id an API key gets (`claude:1a2b3c4d5e`), for finding it again.
#[cfg(test)]
pub fn key_account_id(prefix: &str, key: &str) -> String {
    key_id(prefix, key)
}

/// Descriptor of a configured API-key entry (or keyless compat endpoint) used to assign
/// stable, order-independent account IDs.
pub struct KeyEntryId<'a> {
    pub provider_prefix: &'a str,
    pub api_key: Option<&'a str>,
    pub base_url: Option<&'a str>,
    pub model_prefix: Option<&'a str>,
}

/// Where an API-key entry sends its key: a short hash of its base URL and model prefix.
fn key_scope(e: &KeyEntryId<'_>) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(e.base_url.unwrap_or_default().trim().as_bytes());
    h.update(b"\0");
    h.update(e.model_prefix.unwrap_or_default().trim().trim_matches('/').as_bytes());
    hex::encode(h.finalize())[..6].to_string()
}

/// Assigns `(assigned_id, legacy_id)` for every entry in `entries`, and returns which scope
/// ([`key_scope`]) holds each legacy ID now, to be kept and passed in next time as `holders`.
///
/// Entries sharing a key share the legacy ID (`provider:hash`, or `compat-name:nokey`) that
/// earlier versions gave them all. One scope holds it: the one in `holders`, or, the first
/// time a key is seen, the entry with neither base URL nor prefix, else the smallest
/// `(base_url, prefix)`. Other scopes get `legacy-<scope>`. So an entry's ID depends on its
/// own key, base URL and prefix only: reordering, adding or deleting other entries never
/// moves an ID (with its history and its on/off switch) to another entry, and a scope whose
/// entry was deleted keeps its claim, so a later copy doesn't take its place. Copies with
/// the same scope too (the same key sent to the same place) are told apart by their order
/// in the file: `#2`, `#3`, ...
pub fn assign_key_ids(
    entries: &[KeyEntryId<'_>],
    holders: &BTreeMap<String, String>,
) -> (Vec<(String, String)>, BTreeMap<String, String>) {
    let mut out = vec![(String::new(), String::new()); entries.len()];
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, e) in entries.iter().enumerate() {
        let legacy = match e.api_key {
            Some(k) => key_id(e.provider_prefix, k),
            None => format!("{}:nokey", e.provider_prefix),
        };
        groups.entry(legacy).or_default().push(idx);
    }
    let mut kept = BTreeMap::new();
    for (legacy, indices) in groups {
        let holder = holders.get(&legacy).cloned().unwrap_or_else(|| {
            let norm = |idx: usize| {
                let e = &entries[idx];
                let base = e.base_url.unwrap_or_default().trim();
                let pfx = e.model_prefix.unwrap_or_default().trim().trim_matches('/');
                (!(base.is_empty() && pfx.is_empty()), base, pfx)
            };
            let first = indices.iter().copied().min_by(|&a, &b| norm(a).cmp(&norm(b))).unwrap();
            key_scope(&entries[first])
        });
        let mut copies: HashMap<String, usize> = HashMap::new();
        for idx in indices {
            let scope = key_scope(&entries[idx]);
            let n = copies.entry(scope.clone()).or_insert(0);
            *n += 1;
            let id = if scope == holder { legacy.clone() } else { format!("{legacy}-{scope}") };
            out[idx] = (if *n == 1 { id } else { format!("{id}#{n}") }, legacy.clone());
        }
        kept.insert(legacy, holder);
    }
    (out, kept)
}

fn key_id(prefix: &str, key: &str) -> String {
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(key.as_bytes());
    format!("{prefix}:{}", &hex::encode(h)[..10])
}

fn random_hex(n: usize) -> String {
    let bytes: Vec<u8> = (0..n).map(|_| rand::random::<u8>()).collect();
    hex::encode(bytes)
}

struct Spec {
    id: String,
    legacy_id: Option<String>,
    provider: Provider,
    label: String,
    path: Option<PathBuf>,
    group: Option<String>,
    models: Vec<ModelAlias>,
    headers: BTreeMap<String, String>,
    proxy_url: Option<String>,
    cred: Credential,
    disabled: bool,
    device_id: Option<String>,
    prefix: Option<String>,
    excluded: Vec<String>,
    aliases: Vec<OAuthAlias>,
    extra: Vec<String>,
    priority: i32,
    billing: Option<crate::quota::Billing>,
    /// Why this account can't be used as it is (a credential file's invalid proxy).
    problem: Option<String>,
    /// The collector a watch-only account takes its quota from.
    watch: Option<String>,
}

/// Config sections keyed by provider name (`claude`, `codex`, `aistudio`, ...).
fn for_provider<T: Clone>(map: &BTreeMap<String, Vec<T>>, p: Provider) -> Vec<T> {
    map.iter()
        .filter(|(k, _)| Provider::parse(k) == Some(p) || (k.as_str() == "aistudio" && p == Provider::Gemini))
        .flat_map(|(_, v)| v.clone())
        .collect()
}

fn nonempty(s: &Option<String>) -> Option<String> {
    s.as_ref().map(|s| s.trim().trim_matches('/').to_string()).filter(|s| !s.is_empty())
}

fn oauth_spec(
    cfg: &Config,
    path: PathBuf,
    provider: Provider,
    oauth: OAuth,
    disabled: bool,
    map: &Map<String, Value>,
) -> Spec {
    let name = path.file_name().unwrap().to_string_lossy().to_string();
    let device_id = map
        .get("claude_device_ids")
        .and_then(|v| v.get(0))
        .and_then(Value::as_str)
        .filter(|s| s.len() == 64)
        .map(String::from);
    let mut aliases = for_provider(&cfg.oauth_model_alias, provider);
    let file_aliases = map.get("model_aliases").or_else(|| map.get("model-aliases"));
    if let Some(list) = file_aliases.and_then(|v| serde_json::from_value::<Vec<OAuthAlias>>(v.clone()).ok()) {
        // Per-account aliases take precedence over global ones.
        aliases.retain(|a| !list.iter().any(|l| l.alias.eq_ignore_ascii_case(&a.alias)));
        aliases.splice(0..0, list);
    }
    aliases.retain(|a| !a.name.is_empty() && !a.alias.is_empty());
    let mut excluded = for_provider(&cfg.oauth_excluded_models, provider);
    if let Some(list) = map.get("excluded_models").and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok()) {
        excluded.extend(list);
    }
    let prefix = nonempty(&map.get("prefix").and_then(Value::as_str).map(String::from));
    let proxy_url = map.get("proxy_url").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
    let problem = proxy_url.as_deref().and_then(|p| crate::config::check_proxy_url(p).err()).map(|e| {
        tracing::error!("{name}: invalid proxy_url, so the account is off until it is fixed: {e}");
        format!("proxy_url in {name} is invalid: {e}")
    });
    let (watch, watch_problem) = file_watch(provider, map, &name);
    if let Some(problem) = &watch_problem {
        tracing::error!("{problem}, so the account is off until it is fixed");
    }
    let problem = problem.or(watch_problem);
    let priority =
        map.get("priority").and_then(Value::as_i64).map(|p| p.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
    Spec {
        prefix,
        excluded,
        aliases,
        priority: priority.unwrap_or(0),
        billing: map.get("billing").and_then(|v| serde_json::from_value(v.clone()).ok()),
        problem,
        watch,
        extra: for_provider(&cfg.extra_models, provider),
        id: format!("file:{name}"),
        legacy_id: None,
        provider,
        label: oauth
            .email
            .clone()
            .or_else(|| oauth.field("user_name").map(String::from))
            .unwrap_or_else(|| name.trim_end_matches(".json").to_string()),
        path: Some(path),
        group: None,
        models: vec![],
        headers: BTreeMap::new(),
        proxy_url,
        cred: Credential::OAuth(oauth),
        disabled,
        device_id,
    }
}

/// The accounts the config and the auth directory describe, and the error when that
/// directory exists but can't be read (no files are collected then). A missing directory
/// simply has no files.
fn collect(
    cfg: &Config,
    holders: &BTreeMap<String, String>,
) -> (Vec<Spec>, Option<std::io::Error>, BTreeMap<String, String>) {
    let mut specs = Vec::new();
    let dir = cfg.auth_dir();
    // Only a missing directory has no accounts. An error part-way through the listing is
    // as unreadable as one at the start: the entries read so far are not all of them.
    let (mut files, unreadable): (Vec<PathBuf>, _) = match std::fs::read_dir(&dir) {
        Ok(rd) => match rd.map(|e| e.map(|e| e.path())).collect::<Result<Vec<_>, _>>() {
            Ok(files) => (files, None),
            Err(e) => (vec![], Some(e)),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (vec![], None),
        Err(e) => (vec![], Some(e)),
    };
    files.sort();
    for path in files {
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some((provider, oauth, disabled, map)) = read_oauth_file(&path) else { continue };
        specs.push(oauth_spec(cfg, path, provider, oauth, disabled, &map));
    }
    let keys = [
        (Provider::Claude, &cfg.claude_api_key),
        (Provider::Codex, &cfg.codex_api_key),
        (Provider::Gemini, &cfg.gemini_api_key),
        (Provider::Vertex, &cfg.vertex_api_key),
        (Provider::Kimi, &cfg.kimi_api_key),
        (Provider::Xai, &cfg.xai_api_key),
        (Provider::Meta, &cfg.meta_api_key),
    ];
    let mut compat_prefixes: Vec<String> = Vec::new();
    for c in cfg.openai_compatibility.iter().filter(|c| !c.disabled) {
        compat_prefixes.push(format!("compat-{}", c.name));
    }
    let mut key_descriptors: Vec<KeyEntryId<'_>> = Vec::new();
    for (provider, entries) in keys {
        for e in entries.iter().filter(|e| !e.api_key.trim().is_empty()) {
            key_descriptors.push(KeyEntryId {
                provider_prefix: provider.as_str(),
                api_key: Some(&e.api_key),
                base_url: e.base_url.as_deref(),
                model_prefix: e.prefix.as_deref(),
            });
        }
    }
    let active_compat: Vec<_> = cfg.openai_compatibility.iter().filter(|c| !c.disabled).collect();
    for (c, compat_prefix) in active_compat.iter().zip(compat_prefixes.iter()) {
        for k in c.api_keys.iter().filter(|k| !k.trim().is_empty()) {
            key_descriptors.push(KeyEntryId {
                provider_prefix: compat_prefix.as_str(),
                api_key: Some(k.as_str()),
                base_url: Some(c.base_url.as_str()),
                model_prefix: c.prefix.as_deref(),
            });
        }
        if c.api_keys.iter().all(|k| k.trim().is_empty()) && !c.base_url.is_empty() {
            key_descriptors.push(KeyEntryId {
                provider_prefix: compat_prefix.as_str(),
                api_key: None,
                base_url: Some(c.base_url.as_str()),
                model_prefix: c.prefix.as_deref(),
            });
        }
    }
    let (assigned_ids, holders) = assign_key_ids(&key_descriptors, holders);
    let mut assigned_ids = assigned_ids.into_iter();
    for (provider, entries) in keys {
        for e in entries.iter().filter(|e| !e.api_key.trim().is_empty()) {
            let (id, legacy) = assigned_ids.next().unwrap();
            specs.push(Spec {
                id,
                legacy_id: Some(legacy),
                provider,
                label: e.label.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| mask(&e.api_key)),
                path: None,
                group: None,
                models: e.models.clone(),
                headers: e.headers.clone(),
                proxy_url: e.proxy_url.clone(),
                cred: Credential::ApiKey { key: e.api_key.trim().to_string(), base_url: e.base_url.clone() },
                disabled: false,
                device_id: None,
                prefix: nonempty(&e.prefix),
                excluded: e.excluded_models.clone(),
                aliases: vec![],
                extra: for_provider(&cfg.extra_models, provider),
                priority: e.priority,
                billing: None,
                problem: None,
                watch: None,
            });
        }
    }
    for c in active_compat {
        for k in c.api_keys.iter().filter(|k| !k.trim().is_empty()) {
            let (id, legacy) = assigned_ids.next().unwrap();
            specs.push(Spec {
                id,
                legacy_id: Some(legacy),
                provider: Provider::Compat,
                label: format!("{} {}", c.name, mask(k)),
                path: None,
                group: Some(c.name.clone()),
                models: c.models.clone(),
                headers: c.headers.clone(),
                proxy_url: c.proxy_url.clone(),
                cred: Credential::ApiKey { key: k.trim().to_string(), base_url: Some(c.base_url.clone()) },
                disabled: false,
                device_id: None,
                prefix: nonempty(&c.prefix),
                excluded: c.excluded_models.clone(),
                aliases: vec![],
                extra: vec![],
                priority: c.priority,
                billing: None,
                problem: None,
                watch: None,
            });
        }
        // Keyless local endpoints (Ollama, LM Studio, ...)
        if c.api_keys.iter().all(|k| k.trim().is_empty()) && !c.base_url.is_empty() {
            let (id, legacy) = assigned_ids.next().unwrap();
            specs.push(Spec {
                id,
                legacy_id: Some(legacy),
                provider: Provider::Compat,
                label: c.name.clone(),
                path: None,
                group: Some(c.name.clone()),
                models: c.models.clone(),
                headers: c.headers.clone(),
                proxy_url: c.proxy_url.clone(),
                cred: Credential::ApiKey { key: String::new(), base_url: Some(c.base_url.clone()) },
                disabled: false,
                device_id: None,
                prefix: nonempty(&c.prefix),
                excluded: c.excluded_models.clone(),
                aliases: vec![],
                extra: vec![],
                priority: c.priority,
                billing: None,
                problem: None,
                watch: None,
            });
        }
    }
    (specs, unreadable, holders)
}

// ------------------------------------------------------------------------ pool

#[derive(Default)]
pub struct Pool {
    accounts: RwLock<Vec<Arc<Account>>>,
    cursor: Mutex<HashMap<String, usize>>,
    /// Serializes reloads and API-key switches; these have no credential file in
    /// which to store their disabled flag. Only account IDs go to disk, never keys.
    disabled_keys: Mutex<Option<DisabledKeys>>,
    /// `force-model-prefix`: unprefixed names skip accounts that have a prefix.
    force_prefix: std::sync::atomic::AtomicBool,
    /// The auth directory could not be read at the last reload (warned once).
    auth_unreadable: std::sync::atomic::AtomicBool,
}

/// The switched-off API-key accounts, as a JSON array of account IDs: the format every
/// version reads, so a rollback keeps them off. Each copy of a duplicated key is listed
/// with its key's legacy ID too, which versions before per-copy IDs gave all copies.
const DISABLED_KEYS_FILE: &str = ".disabled-api-keys.state";
/// What older versions don't know, beside it ([`KeyState`]).
const KEY_STATE_FILE: &str = ".api-key-accounts.state";

struct DisabledKeys {
    path: PathBuf,
    ids: BTreeSet<String>,
    /// False while `ids` is an array from a version without per-copy IDs (or one it changed
    /// since): a legacy ID there switches every copy of its key off, so a disabled key never
    /// comes back into rotation.
    migrated: bool,
    /// Which scope of each key holds its legacy ID ([`assign_key_ids`]). Only keys listed
    /// more than once (`duplicated`) are saved: a key listed once holds it anyway, and
    /// installs without copies never get the side file.
    holders: BTreeMap<String, String>,
    duplicated: BTreeSet<String>,
    /// Each API-key account's legacy ID, from the last reload.
    legacy_of: HashMap<String, String>,
}

/// The per-copy state, in [`KEY_STATE_FILE`]. `written` is the array this version last
/// wrote to [`DISABLED_KEYS_FILE`]: when that file says something else, an older version
/// changed it, and it wins.
#[derive(serde::Serialize, serde::Deserialize)]
struct KeyState {
    version: u8,
    disabled: BTreeSet<String>,
    written: BTreeSet<String>,
    #[serde(default)]
    holders: BTreeMap<String, String>,
}

/// The object an unreleased build wrote in place of the array; read, never written.
#[derive(serde::Deserialize)]
struct DisabledKeysV2 {
    ids: BTreeSet<String>,
}

impl DisabledKeys {
    fn load(path: PathBuf) -> Self {
        let state_path = path.with_file_name(KEY_STATE_FILE);
        let state = std::fs::read(&state_path).ok().and_then(|b| serde_json::from_slice::<KeyState>(&b).ok());
        let (array, exact) = match std::fs::read(&path) {
            Ok(bytes) => {
                if let Ok(array) = serde_json::from_slice::<BTreeSet<String>>(&bytes) {
                    (array, None)
                } else if let Ok(v2) = serde_json::from_slice::<DisabledKeysV2>(&bytes) {
                    (BTreeSet::new(), Some(v2.ids))
                } else {
                    tracing::warn!("could not read disabled API-key accounts: invalid JSON");
                    (BTreeSet::new(), None)
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (BTreeSet::new(), None),
            Err(e) => {
                tracing::warn!("could not read disabled API-key accounts: {e}");
                (BTreeSet::new(), None)
            }
        };
        let holders = state.as_ref().map(|s| s.holders.clone()).unwrap_or_default();
        let (ids, migrated) = match (state, exact) {
            (_, Some(ids)) => (ids, true),
            (Some(state), None) if state.written == array => (state.disabled, true),
            (_, None) => {
                let migrated = array.is_empty();
                (array, migrated)
            }
        };
        let duplicated = holders.keys().cloned().collect();
        Self { path, ids, migrated, holders, duplicated, legacy_of: HashMap::new() }
    }

    /// The holders worth saving: those of keys listed more than once.
    fn saved_holders(&self) -> BTreeMap<String, String> {
        self.holders.iter().filter(|(k, _)| self.duplicated.contains(*k)).map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    /// Saves `ids` in both files: the side file first, so when the array can't be written
    /// the two disagree and the array, still as it was, is read as before.
    fn save(&mut self, ids: BTreeSet<String>) -> std::io::Result<()> {
        let written = self.old_format(&ids);
        let state =
            KeyState { version: 2, disabled: ids.clone(), written: written.clone(), holders: self.saved_holders() };
        let state_path = self.path.with_file_name(KEY_STATE_FILE);
        crate::files::write_private(&state_path, &serde_json::to_vec(&state)?).map_err(std::io::Error::other)?;
        crate::files::write_private(&self.path, &serde_json::to_vec(&written)?).map_err(std::io::Error::other)?;
        self.ids = ids;
        self.migrated = true;
        Ok(())
    }

    /// The array older versions read: every disabled ID, with its key's legacy ID.
    fn old_format(&self, ids: &BTreeSet<String>) -> BTreeSet<String> {
        ids.iter().flat_map(|id| [Some(id.clone()), self.legacy_of.get(id).cloned()]).flatten().collect()
    }
}

/// Restricts a request to some accounts (`provider/model` or `prefix/model`).
#[derive(Debug, Clone, PartialEq)]
pub enum Only {
    Provider(Provider),
    Prefix(String),
}

pub enum Pick {
    Ok(Arc<Account>, String),
    /// Every candidate is cooling down; earliest availability.
    Cooling(DateTime<Utc>),
    None,
}

struct SmartQuotaScore {
    five_hour_remaining: Option<f64>,
    weekly_remaining: Option<f64>,
    weekly_reset: Option<DateTime<Utc>>,
    banked_reset_expiry: Option<DateTime<Utc>>,
    load: usize,
    weight: f64,
}

impl SmartQuotaScore {
    /// Reserves protect sessions already using an account, not idle allowance.
    /// An idle account may admit a session below either reserve; that assignment
    /// counts immediately, so subsequent new sessions protect its remaining quota.
    fn needs_reserve(&self, five_hour_reserve: f64) -> bool {
        self.load > 0
            && (self.five_hour_remaining.is_some_and(|left| left < five_hour_reserve)
                || self.weekly_remaining.is_some_and(|left| left < SMART_WEEKLY_RESERVE))
    }
}

impl Pool {
    pub fn set_key_disabled(&self, id: &str, disabled: bool) -> std::io::Result<()> {
        let mut saved = self.disabled_keys.lock();
        let saved = saved.as_mut().ok_or_else(|| std::io::Error::other("account state is not loaded"))?;
        let account = self.get(id).ok_or_else(|| std::io::Error::other("unknown account"))?;
        let mut ids = saved.ids.clone();
        if disabled {
            ids.insert(id.to_string());
        } else {
            ids.remove(id);
        }
        saved.save(ids)?;
        account.state.lock().disabled = disabled;
        Ok(())
    }

    /// Which scope holds each duplicated key's legacy ID, for [`assign_key_ids`].
    pub fn key_holders(&self) -> BTreeMap<String, String> {
        self.disabled_keys.lock().as_ref().map(|saved| saved.holders.clone()).unwrap_or_default()
    }

    /// After an API-key entry was deleted from the config: its own on/off switch goes, and
    /// the copies whose IDs moved (`old`, `new`) take theirs along. Call before the reload.
    pub fn key_deleted(&self, deleted: &str, moved: &[(String, String)]) -> std::io::Result<()> {
        let mut saved = self.disabled_keys.lock();
        let Some(saved) = saved.as_mut() else { return Ok(()) };
        let mut ids = saved.ids.clone();
        ids.remove(deleted);
        let off: Vec<bool> = moved.iter().map(|(old, _)| ids.remove(old)).collect();
        for ((_, new), off) in moved.iter().zip(off) {
            if off {
                ids.insert(new.clone());
            }
        }
        if ids == saved.ids {
            return Ok(());
        }
        saved.save(ids)
    }

    /// Resolve a pinned account without replacing it with a different provider.
    /// Whether an account other than `except` could take `model` now: switched on, not
    /// held out for a sign-in, and not paused for it.
    pub fn another_can_serve(&self, model: &str, except: &str, only: Option<&Only>) -> bool {
        self.all().iter().any(|a| {
            if a.id == except {
                return false;
            }
            let disabled = a.state.lock().disabled;
            !disabled
                && !a.held_out()
                && self.resolve_account(a, model, only).is_some()
                && a.cooling_until(model).is_none()
        })
    }

    pub fn resolve_account(&self, a: &Account, model: &str, only: Option<&Only>) -> Option<String> {
        let allowed = match only {
            Some(Only::Provider(p)) => *p == a.provider,
            Some(Only::Prefix(x)) => a.prefix.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(x)),
            None => !(self.force_prefix.load(std::sync::atomic::Ordering::Relaxed) && a.prefix.is_some()),
        };
        allowed.then(|| a.resolve_with(model, matches!(only, Some(Only::Provider(_))))).flatten()
    }
    pub fn reload(&self, cfg: &Config) {
        // Hold through publication so a switch cannot be overwritten by a reload
        // that collected an older disabled flag. Concurrent reloads serialize too.
        let mut disabled_keys = self.disabled_keys.lock();
        let path = cfg.auth_dir().join(DISABLED_KEYS_FILE);
        if disabled_keys.as_ref().is_none_or(|saved| saved.path != path) {
            *disabled_keys = Some(DisabledKeys::load(path));
        }
        let disabled_keys = disabled_keys.as_mut().unwrap();
        self.force_prefix.store(cfg.force_model_prefix, std::sync::atomic::Ordering::Relaxed);
        let (specs, unreadable, holders) = collect(cfg, &disabled_keys.holders);
        disabled_keys.legacy_of = specs.iter().filter_map(|s| Some((s.id.clone(), s.legacy_id.clone()?))).collect();
        let saved_before = disabled_keys.saved_holders();
        let mut copies: HashMap<&str, usize> = HashMap::new();
        for legacy in specs.iter().filter_map(|s| s.legacy_id.as_deref()) {
            *copies.entry(legacy).or_default() += 1;
        }
        disabled_keys.duplicated = copies.into_iter().filter(|(_, n)| *n > 1).map(|(k, _)| k.to_string()).collect();
        disabled_keys.holders = holders;
        let mut ids = disabled_keys.ids.clone();
        if !disabled_keys.migrated {
            for s in &specs {
                if let Some(legacy) = &s.legacy_id
                    && disabled_keys.ids.contains(legacy)
                {
                    ids.insert(s.id.clone());
                }
            }
        }
        if !disabled_keys.migrated || disabled_keys.saved_holders() != saved_before || ids != disabled_keys.ids {
            if let Err(e) = disabled_keys.save(ids.clone()) {
                tracing::warn!("could not save the API-key accounts' state: {e}");
                // Still applies now; the files are written at the next change.
                disabled_keys.ids = ids;
            }
        }
        // An unreadable directory says nothing about its files: keep their accounts, with
        // their sessions, cooldowns and quota, until it can be read again.
        let kept: Vec<Arc<Account>> = match &unreadable {
            Some(_) => self.accounts.read().iter().filter(|a| a.path.is_some()).cloned().collect(),
            None => vec![],
        };
        let was_unreadable = self.auth_unreadable.swap(unreadable.is_some(), std::sync::atomic::Ordering::Relaxed);
        if let Some(e) = &unreadable
            && !was_unreadable
        {
            tracing::warn!("cannot read the auth directory, so its accounts stay as they were: {e}");
        }
        for s in &specs {
            // `claude/<model>` would otherwise pick any Claude account.
            if let Some(prefix) = s.prefix.as_deref().filter(|p| Provider::parse(p).is_some()) {
                tracing::warn!(
                    "{}: model prefix \"{prefix}\" is a provider name, so {prefix}/<model> only reaches this account; choose another prefix",
                    s.label
                );
            }
        }
        let old: HashMap<String, Arc<Account>> =
            self.accounts.read().iter().map(|a| (a.id.clone(), a.clone())).collect();
        let mut next = kept;
        next.reserve(specs.len());
        for mut s in specs {
            if s.path.is_none() {
                s.disabled |= disabled_keys.ids.contains(&s.id);
            }
            let mut identity_changed = false;
            if let Some(prev) = old.get(&s.id) {
                // Never replace a successfully rotated token with its older disk
                // copy. A shared refresh lock also prevents a changed config from
                // starting a second refresh while the old Account is in flight.
                let guard = prev.refresh_lock.try_lock();
                let pending = prev.pending_oauth_save.lock();
                if let Some(path) = &s.path {
                    // Collection happened before taking the refresh lock; reread
                    // here in case a refresh or management edit completed while
                    // files were scanned. A deleted file must not be republished,
                    // which would also revalidate its stale request allocations.
                    // Only a file missing from a directory that is still there was
                    // deleted: `exists()` is also false when the directory can't be read,
                    // and Windows reports NotFound when the directory is gone or isn't one.
                    if let Some((provider, oauth, disabled, map)) = read_oauth_file(path) {
                        s = oauth_spec(cfg, path.clone(), provider, oauth, disabled, &map);
                    } else if std::fs::metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                        && path.parent().is_some_and(|dir| std::fs::metadata(dir).is_ok_and(|m| m.is_dir()))
                    {
                        continue;
                    }
                }
                let current = prev.cred.read().clone();
                let current_identity = current.identity(prev.provider);
                let disk_identity = s.cred.identity(s.provider);
                let older_copy = disk_identity == current_identity
                    || pending.as_ref().is_some_and(|save| save.expected_identity == disk_identity);
                // A watch-only file's credential is the blank one it loads as: tokens rotated in
                // memory must not outlive the sign-in the file gave up.
                if (guard.is_err() || pending.is_some()) && older_copy && s.watch.is_none() {
                    s.cred = current.clone();
                }
                let identity = s.cred.identity(s.provider);
                identity_changed = current_identity != identity || prev.state.lock().credential_identity != identity;
                let cred_updated = !identity_changed && ((guard.is_ok() && pending.is_none()) || s.watch.is_some());
                if cred_updated {
                    *prev.cred.write() = s.cred.clone();
                    if s.watch.is_none()
                        && let (Credential::OAuth(old_o), Credential::OAuth(new_o)) = (&current, &s.cred)
                        && (old_o.access_token != new_o.access_token || old_o.refresh_token != new_o.refresh_token)
                    {
                        // External token update for the same account lifts holds/errors tied to the old grant.
                        let mut st = prev.state.lock();
                        if st.refresh_hold.as_ref().is_some_and(|h| !h.applies(new_o)) {
                            st.refresh_hold = None;
                        }
                        st.refresh_backoff = None;
                        if st
                            .last_error(Utc::now())
                            .is_some_and(|e| crate::push::signin_error(e) || crate::oauth::refresh_failure(e))
                        {
                            st.clear_error();
                        }
                    }
                }
                if identity_changed {
                    prev.state.lock().update_identity(identity);
                }
                // Keep counters and cooldowns; refresh credentials from disk/config.
                let same_shape = !identity_changed
                    && prev.provider == s.provider
                    && prev.label == s.label
                    && prev.path == s.path
                    && prev.group == s.group
                    && prev.models.iter().map(|m| (&m.name, &m.alias)).eq(s.models.iter().map(|m| (&m.name, &m.alias)))
                    && prev.headers == s.headers
                    && prev.proxy_url == s.proxy_url
                    && prev.prefix == s.prefix
                    && prev.excluded == s.excluded
                    && prev.aliases == s.aliases
                    && prev.extra == s.extra
                    && prev.priority == s.priority
                    && prev.billing == s.billing
                    && prev.watch == s.watch;
                if same_shape {
                    let mut st = prev.state.lock();
                    // Watch-only accounts never route: out of rotation like a disabled one.
                    st.disabled = s.disabled || s.problem.is_some() || s.watch.is_some();
                    if s.watch.is_some() {
                        st.clear_for_watch(s.problem.is_some());
                    }
                    if let Some(problem) = &s.problem {
                        st.set_error(problem.clone());
                    }
                    drop(st);
                    next.push(prev.clone());
                    continue;
                }
            }
            let previous_identity = old.get(&s.id).filter(|_| !identity_changed);
            let discovered = previous_identity.map(|p| p.discovered.read().clone()).unwrap_or_default();
            let unoffered = previous_identity.map(|p| p.unoffered.read().clone()).unwrap_or_default();
            let mut state = old
                .get(&s.id)
                .map(|p| {
                    let st = p.state.lock();
                    AccountState {
                        active_requests: st.active_requests.clone(),
                        cooldowns: st.cooldowns.clone(),
                        quota_cooldowns: st.quota_cooldowns.clone(),
                        limit_pauses: st.limit_pauses.clone(),
                        stall_pauses: st.stall_pauses.clone(),
                        limit_claims: st.limit_claims.clone(),
                        refusal: st.refusal.clone(),
                        refresh_hold: st.refresh_hold.clone(),
                        google_hold: st.google_hold.clone(),
                        quota_epoch: st.quota_epoch,
                        identity_epoch: st.identity_epoch,
                        models_etag: st.models_etag.clone(),
                        quota_refreshing: st.quota_refreshing,
                        banked_resets: st.banked_resets.clone(),
                        reset_watch: st.reset_watch.clone(),
                        strikes: st.strikes,
                        last_error: st.last_error.clone(),
                        last_used: st.last_used,
                        counters: st.counters.clone(),
                        latency: st.latency.clone(),
                        quota: st.quota.clone(),
                        window_starter: st.window_starter.clone(),
                        window_starter_cancel: st.window_starter_cancel.clone(),
                        attribution: st.attribution.clone(),
                        watch: if s.watch.is_some() { st.watch.clone() } else { None },
                        ..Default::default()
                    }
                })
                .unwrap_or_default();
            state.disabled = s.disabled || s.problem.is_some() || s.watch.is_some();
            state.credential_identity = s.cred.identity(s.provider);
            if s.watch.is_some() {
                state.clear_for_watch(s.problem.is_some());
            }
            if let Some(problem) = &s.problem {
                state.set_error(problem.clone());
            }
            // Config changes keep one coherent state for both current and
            // in-flight users. A real replacement gets a separate state below.
            if let Some(prev) = previous_identity {
                let mut shared = prev.state.lock();
                shared.disabled = state.disabled;
                if s.watch.is_some() {
                    shared.clear_for_watch(s.problem.is_some());
                } else {
                    shared.watch = None;
                }
                if let Some(problem) = &s.problem {
                    shared.set_error(problem.clone());
                }
            }
            let cred = previous_identity.map(|prev| prev.cred.clone()).unwrap_or_else(|| Arc::new(RwLock::new(s.cred)));
            let refresh_lock = previous_identity.map(|prev| prev.refresh_lock.clone()).unwrap_or_default();
            let pending_oauth_save = previous_identity.map(|prev| prev.pending_oauth_save.clone()).unwrap_or_default();
            let device_id = previous_identity.map(|prev| prev.device_id.clone()).unwrap_or_else(|| {
                // A copied credential file can carry the previous owner's device
                // id. Accept an explicitly different device, otherwise rotate it.
                s.device_id
                    .filter(|device| old.get(&s.id).is_none_or(|prev| *device != prev.device_id))
                    .unwrap_or_else(|| random_hex(32))
            });
            if identity_changed && s.provider == Provider::Claude {
                let devices = serde_json::json!([device_id]);
                if let Credential::OAuth(oauth) = &mut *cred.write() {
                    oauth.raw.insert("claude_device_ids".into(), devices.clone());
                }
                // Keep a regenerated device after restart too: a copied auth
                // file must not restore the previous identity's imported id.
                if let Some(path) = &s.path
                    && set_file_field(path, "claude_device_ids", Some(devices)).is_err()
                {
                    state.set_error("saving replacement account device failed");
                }
            }
            let session_id = previous_identity
                .map(|prev| prev.session_id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            next.push(Arc::new(Account {
                id: s.id,
                provider: s.provider,
                label: s.label,
                path: s.path,
                group: s.group,
                models: s.models,
                headers: s.headers,
                proxy_url: s.proxy_url,
                cred,
                state: previous_identity.map(|prev| prev.state.clone()).unwrap_or_else(|| Arc::new(Mutex::new(state))),
                refresh_lock,
                pending_oauth_save,
                device_id,
                session_id,
                discovered: RwLock::new(discovered),
                unoffered: RwLock::new(unoffered),
                extra: s.extra,
                prefix: s.prefix,
                excluded: s.excluded,
                aliases: s.aliases,
                priority: s.priority,
                billing: s.billing,
                watch: s.watch,
            }));
        }
        // Another program (CLIProxyAPI itself) may be rewriting a credential file
        // right now; keep the account rather than dropping it for a moment.
        for (id, prev) in &old {
            if let Some(p) = &prev.path
                && p.exists()
                && !next.iter().any(|a| a.id == *id)
                && read_oauth_file(p).is_none()
            {
                next.push(prev.clone());
            }
        }
        *self.accounts.write() = next;
    }

    /// The model name some account actually serves, for names that are close:
    /// `gemini-3-8-flash` -> `gemini-3.8-flash`, `google-gemini-...`, `-preview`,
    /// and tiered providers (Antigravity) -> `...-high`.
    pub fn canonical(&self, model: &str, only: Option<&Only>) -> String {
        let force = self.force_prefix.load(std::sync::atomic::Ordering::Relaxed);
        let accounts = self.accounts.read();
        let usable: Vec<&Arc<Account>> = accounts
            .iter()
            .filter(|a| match only {
                Some(Only::Provider(p)) => *p == a.provider,
                Some(Only::Prefix(x)) => a.prefix.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(x)),
                None => !(force && a.prefix.is_some()),
            })
            .filter(|a| !a.state.lock().disabled)
            .collect();
        // A listed model beats one that only matches a family (`gpt-*` takes anything).
        let known = |m: &str| usable.iter().any(|a| a.lists(m));
        let forced = matches!(only, Some(Only::Provider(_)));
        let served = |m: &str| usable.iter().any(|a| a.resolve_with(m, forced).is_some());
        if known(model) {
            return model.to_string();
        }
        let mut bases = vec![model.to_ascii_lowercase()];
        for strip in ["google-", "google/", "models/", "anthropic/", "openai/"] {
            if let Some(rest) = bases[0].strip_prefix(strip) {
                bases.push(rest.to_string());
            }
        }
        for b in bases.clone() {
            bases.push(dot_versions(&b));
        }
        for b in bases.clone() {
            if let Some(rest) = b.strip_suffix("-preview") {
                bases.push(rest.to_string());
            }
        }
        let candidates: Vec<String> =
            bases.iter().flat_map(|b| ["", "-high", "-medium", "-low"].map(|t| format!("{b}{t}"))).collect();
        if let Some(c) = candidates.iter().find(|c| known(c)) {
            return c.clone();
        }
        if served(model) {
            return model.to_string();
        }
        candidates.into_iter().find(|c| served(c)).unwrap_or_else(|| model.to_string())
    }

    pub fn all(&self) -> Vec<Arc<Account>> {
        self.accounts.read().clone()
    }

    /// True when this release or a provider's own model list already has `model`,
    /// so an `extra-models` entry for it is no longer needed.
    pub fn knows(&self, provider: Provider, model: &str) -> bool {
        let same =
            |m: &str| m.eq_ignore_ascii_case(model) || dot_versions(m).eq_ignore_ascii_case(&dot_versions(model));
        let builtin = provider.builtin_models().iter().any(|m| same(m));
        let accounts = self.accounts.read();
        let mut mine = accounts.iter().filter(|a| a.provider == provider && a.watch.is_none()).peekable();
        // Each Antigravity account serves its own list once it has one (see
        // `Account::lists_own_models`): a model is known only when every account serves
        // it without `extra-models`, so one added for an account that lacks it stays.
        if provider == Provider::Antigravity && mine.peek().is_some() {
            return mine.all(|a| {
                let listed = a.discovered.read();
                if listed.is_empty() { builtin } else { listed.iter().any(|m| same(m)) }
            });
        }
        builtin || mine.any(|a| a.discovered.read().iter().any(|m| same(m)))
    }

    pub fn get(&self, id: &str) -> Option<Arc<Account>> {
        self.accounts.read().iter().find(|a| a.id == id).cloned()
    }

    /// Public models served by at least one enabled account (prefixed ones as `prefix/model`).
    pub fn models(&self) -> Vec<(String, Provider)> {
        let force = self.force_prefix.load(std::sync::atomic::Ordering::Relaxed);
        let mut seen = std::collections::BTreeMap::new();
        for a in self.accounts.read().iter() {
            if a.state.lock().disabled {
                continue;
            }
            for m in a.public_models() {
                if let Some(p) = &a.prefix {
                    seen.entry(format!("{p}/{m}")).or_insert(a.provider);
                    if force {
                        continue;
                    }
                }
                seen.entry(m).or_insert(a.provider);
            }
        }
        seen.into_iter().collect()
    }

    /// Splits an optional `provider/` prefix off a model name (`antigravity/claude-sonnet-5-5`).
    /// Names that some account serves verbatim (`openai/gpt-oss` on OpenRouter) are left alone.
    pub fn route(&self, model: &str) -> (Option<Only>, String) {
        if let Some((prefix, rest)) = model.split_once('/')
            && !rest.is_empty()
        {
            let accounts = self.accounts.read();
            if accounts.iter().any(|a| a.prefix.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(prefix))) {
                return (Some(Only::Prefix(prefix.to_string())), rest.to_string());
            }
            if let Some(p) = Provider::parse(prefix)
                && !accounts.iter().any(|a| a.resolve(model).is_some())
            {
                return (Some(Only::Provider(p)), rest.to_string());
            }
        }
        (None, model.to_string())
    }

    pub fn pick(
        &self,
        model: &str,
        exclude: &[String],
        cfg: &Config,
        pinned: Option<&str>,
        only: Option<&Only>,
        session_load: &HashMap<String, usize>,
    ) -> Pick {
        self.pick_with_context(model, exclude, cfg, pinned, only, session_load, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pick_with_context(
        &self,
        model: &str,
        exclude: &[String],
        cfg: &Config,
        pinned: Option<&str>,
        only: Option<&Only>,
        session_load: &HashMap<String, usize>,
        context: Option<&crate::latency::Context>,
    ) -> Pick {
        let force = self.force_prefix.load(std::sync::atomic::Ordering::Relaxed);
        let accounts = self.accounts.read();
        let mut candidates: Vec<(&Arc<Account>, String)> = Vec::new();
        let mut earliest: Option<DateTime<Utc>> = None;
        for a in accounts.iter() {
            let allowed = match only {
                Some(Only::Provider(p)) => *p == a.provider,
                Some(Only::Prefix(x)) => a.prefix.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(x)),
                None => !(force && a.prefix.is_some()),
            };
            if !allowed || exclude.contains(&a.id) || a.state.lock().disabled || a.held_out() {
                continue;
            }
            let forced = matches!(only, Some(Only::Provider(_)));
            let Some(upstream) = a.resolve_with(model, forced) else { continue };
            if let Some(until) = a.cooling_until(model) {
                earliest = Some(earliest.map_or(until, |e| e.min(until)));
                continue;
            }
            candidates.push((a, upstream));
        }
        if candidates.is_empty() {
            return earliest.map(Pick::Cooling).unwrap_or(Pick::None);
        }
        if let Some(pin) = pinned
            && let Some((a, m)) = candidates.iter().find(|(a, _)| a.id == pin)
        {
            return Pick::Ok((*a).clone(), m.clone());
        }
        // Higher priorities go first; lower ones only take over when none of them is ready.
        let top = candidates.iter().map(|(a, _)| a.priority).max().unwrap_or(0);
        candidates.retain(|(a, _)| a.priority == top);
        // Prefer the model vendor for new assignments, while preserving existing overflow pins.
        if candidates.iter().any(|(a, _)| a.first_party(model)) {
            candidates.retain(|(a, _)| a.first_party(model));
        }
        let idx = self.choose(&candidates, model, cfg, session_load, true, context);
        let (a, m) = &candidates[idx];
        Pick::Ok((*a).clone(), m.clone())
    }

    /// Which candidate the routing strategy takes. `advance` moves the turn-taking
    /// cursor; without it this only reports who is next.
    fn choose(
        &self,
        candidates: &[(&Arc<Account>, String)],
        model: &str,
        cfg: &Config,
        session_load: &HashMap<String, usize>,
        advance: bool,
        context: Option<&crate::latency::Context>,
    ) -> usize {
        let take_turn = |count: usize| {
            let mut cur = self.cursor.lock();
            let c = cur.entry(model.to_ascii_lowercase()).or_insert(0);
            let turn = *c % count;
            if advance {
                *c = c.wrapping_add(1);
            }
            turn
        };
        match cfg.routing {
            Routing::FillFirst => 0,
            Routing::SmartQuota => {
                let scores: Vec<_> = candidates.iter().map(|(a, up)| smart_score(a, up, cfg, session_load)).collect();
                let reserve = f64::from(cfg.five_hour_reserve_percent);
                let needs_reserve = |s: &SmartQuotaScore| s.needs_reserve(reserve);
                // This is an admission preference, not a cooldown: never refuse usable
                // accounts merely because all of them need their reserve.
                let protect = scores.iter().any(|s| !needs_reserve(s));
                let eligible = |s: &SmartQuotaScore| !protect || !needs_reserve(s);
                let banked = scores.iter().filter(|s| eligible(s)).filter_map(|s| s.banked_reset_expiry).min();
                // Drain the earliest eligible week. If every account needs its reserve,
                // fall back to quota/load rather than refusing available allowance.
                // Missing five-hour data must not suppress known weekly reset priority.
                let earliest_reset = if protect {
                    scores.iter().filter(|s| eligible(s)).filter_map(|s| s.weekly_reset).min()
                } else {
                    None
                };
                // Renewals within one hour compete on quota and load. A session count alone
                // cannot send new work to an account that renews days later.
                let preferred = |s: &SmartQuotaScore| {
                    eligible(s)
                        && if let Some(first) = banked {
                            s.banked_reset_expiry.is_some_and(|expiry| expiry <= first + chrono::Duration::hours(1))
                        } else {
                            earliest_reset.is_none_or(|first| {
                                s.weekly_reset.is_some_and(|reset| reset <= first + chrono::Duration::hours(1))
                            })
                        }
                };
                let best = scores.iter().filter(|s| preferred(s)).map(|s| s.weight).fold(0.0, f64::max);
                let tied: Vec<_> =
                    (0..scores.len()).filter(|&i| preferred(&scores[i]) && scores[i].weight >= best - 1e-9).collect();
                if cfg.latency_routing
                    && let Some(context) = context
                {
                    let estimates: Option<Vec<_>> = tied
                        .iter()
                        .map(|&i| {
                            let (account, model) = &candidates[i];
                            account
                                .state
                                .lock()
                                .latency
                                .get(&(model.clone(), context.clone()))
                                .and_then(|s| s.estimate())
                                .map(|ms| (i, ms))
                        })
                        .collect();
                    if let Some(estimates) = estimates
                        && let Some((i, _)) = estimates.into_iter().min_by(|a, b| a.1.total_cmp(&b.1))
                    {
                        return i;
                    }
                }
                tied[take_turn(tied.len())]
            }
            Routing::LeastUsed => {
                // Most headroom in its tightest usage window; near-ties take turns.
                let scores: Vec<f64> = candidates.iter().map(|(a, up)| least_used_score(a, up)).collect();
                let best = scores.iter().copied().fold(f64::INFINITY, f64::min);
                let tied: Vec<usize> = (0..candidates.len()).filter(|i| scores[*i] <= best + 2.0).collect();
                tied[take_turn(tied.len())]
            }
            Routing::RoundRobin => take_turn(candidates.len()),
        }
    }

    /// Every account that can serve `model`, in the order new sessions would try them:
    /// the strategy's pick first, then the other ready accounts, aggregator fallbacks,
    /// accounts cooling down, those waiting for a sign-in, and disabled ones. Read-only:
    /// no turn is taken.
    pub fn route_order(
        &self,
        model: &str,
        cfg: &Config,
        only: Option<&Only>,
        session_load: &HashMap<String, usize>,
    ) -> Vec<RouteStep> {
        let accounts = self.accounts.read();
        let mut ready: Vec<(&Arc<Account>, String)> = Vec::new();
        let mut rest: Vec<RouteStep> = Vec::new();
        for a in accounts.iter() {
            let Some(upstream) = self.resolve_account(a, model, only) else { continue };
            if a.state.lock().disabled {
                rest.push(RouteStep::new(a, upstream, "disabled", None));
            } else if a.google_hold().is_some() {
                rest.push(RouteStep::new(a, upstream, "held", None));
            } else if a.held_out() {
                rest.push(RouteStep::new(a, upstream, "signin", None));
            } else if let Some(until) = a.cooling_until(model) {
                rest.push(RouteStep::new(a, upstream, "cooling", Some(until)));
            } else {
                ready.push((a, upstream));
            }
        }
        // Accounts below the highest ready priority only take over, like aggregators.
        let top = ready.iter().map(|(a, _)| a.priority).max().unwrap_or(0);
        let (ready, mut lower): (Vec<_>, Vec<_>) = ready.into_iter().partition(|(a, _)| a.priority == top);
        lower.sort_by_key(|(a, _)| std::cmp::Reverse(a.priority));
        let vendor = ready.iter().any(|(a, _)| a.first_party(model));
        let (first, overflow): (Vec<_>, Vec<_>) = ready.into_iter().partition(|(a, _)| !vendor || a.first_party(model));
        let mut steps = Vec::new();
        if !first.is_empty() {
            let next = self.choose(&first, model, cfg, session_load, false, None);
            let mut order: Vec<usize> = (0..first.len()).filter(|&i| i != next).collect();
            if cfg.routing == Routing::SmartQuota {
                // Accounts keeping a reserve come last, then the earliest weekly renewal;
                // quota and load order the rest.
                let reserve = f64::from(cfg.five_hour_reserve_percent);
                let scores: Vec<_> = first.iter().map(|(a, up)| smart_score(a, up, cfg, session_load)).collect();
                let renewal = |s: &SmartQuotaScore| s.weekly_reset.unwrap_or(DateTime::<Utc>::MAX_UTC);
                let banked = |s: &SmartQuotaScore| s.banked_reset_expiry.unwrap_or(DateTime::<Utc>::MAX_UTC);
                order.sort_by(|&x, &y| {
                    let (a, b) = (&scores[x], &scores[y]);
                    a.needs_reserve(reserve)
                        .cmp(&b.needs_reserve(reserve))
                        .then(banked(a).cmp(&banked(b)))
                        .then(renewal(a).cmp(&renewal(b)))
                        .then(b.weight.total_cmp(&a.weight))
                });
            } else {
                let rank = |i: usize| -> f64 {
                    let (a, up) = &first[i];
                    match cfg.routing {
                        Routing::LeastUsed => -least_used_score(a, up),
                        // Turns continue from the next account, wrapping around.
                        Routing::RoundRobin => -(((i + first.len() - next) % first.len()) as f64),
                        Routing::FillFirst | Routing::SmartQuota => -(i as f64),
                    }
                };
                order.sort_by(|&x, &y| rank(y).total_cmp(&rank(x)));
            }
            for i in std::iter::once(next).chain(order) {
                let (a, up) = &first[i];
                let mut step = RouteStep::new(a, up.clone(), "ready", None);
                step.next = i == next;
                step.banked_reset_expires_at = crate::banked_resets::priority_expiry(a, up, cfg);
                steps.push(step);
            }
        }
        for (a, up) in overflow.into_iter().chain(lower) {
            let mut step = RouteStep::new(a, up, "ready", None);
            step.fallback = true;
            steps.push(step);
        }
        rest.sort_by_key(|s| (s.state == "disabled", s.state == "signin" || s.state == "held", s.until));
        steps.extend(rest);
        steps
    }
}

/// Where cooldowns are kept between runs, in the auth directory.
pub const COOLDOWNS_FILE: &str = ".cooldowns.state";

/// Rate-limit cooldowns and confirmed quota exhaustion per account and model, so a
/// restart doesn't send requests straight back to an account that is sitting out.
#[derive(Debug, Default, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct Cooldowns(BTreeMap<String, AccountCooldowns>);

#[derive(Debug, Default, Clone, PartialEq, Serialize, serde::Deserialize)]
struct AccountCooldowns {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    rate: BTreeMap<String, DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    quota: BTreeMap<String, DateTime<Utc>>,
    /// Which `rate` entries rate limits set, so they stay waits a client may be told.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    limits: BTreeMap<String, DateTime<Utc>>,
    /// A refusal pausing the whole account, given to requests again until it ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refusal: Option<Refusal>,
    /// A refresh token refused for good, kept until a sign-in replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hold: Option<SavedHold>,
}

impl Cooldowns {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        crate::files::write_private(path, &serde_json::to_vec(self)?)
    }
}

impl Pool {
    /// Every cooldown that hasn't run out yet.
    pub fn cooldowns(&self) -> Cooldowns {
        let now = Utc::now();
        let live = |m: &HashMap<String, DateTime<Utc>>| -> BTreeMap<String, DateTime<Utc>> {
            m.iter().filter(|(_, t)| **t > now).map(|(k, t)| (k.clone(), *t)).collect()
        };
        let mut out = BTreeMap::new();
        for a in self.accounts.read().iter() {
            let st = a.state.lock();
            let rate = live(&st.cooldowns);
            let limits = st
                .limit_pauses
                .iter()
                .filter(|(k, t)| rate.get(*k) == Some(*t))
                .map(|(k, t)| (k.clone(), *t))
                .collect();
            let refusal = st.live_refusal(now).cloned();
            let hold = match (&st.refresh_hold, &*a.cred.read()) {
                (Some(hold), Credential::OAuth(o)) if hold.applies(o) => Some(hold.saved()),
                _ => None,
            };
            let entry = AccountCooldowns { rate, quota: live(&st.quota_cooldowns), limits, refusal, hold };
            if !entry.rate.is_empty() || !entry.quota.is_empty() || entry.hold.is_some() {
                out.insert(a.id.clone(), entry);
            }
        }
        Cooldowns(out)
    }

    /// Every account's attribution worth saving, and whether any changed since the last call.
    pub fn attributions(&self) -> (crate::attribution::Saved, bool) {
        let mut changed = false;
        let mut out = BTreeMap::new();
        for a in self.accounts.read().iter() {
            let mut st = a.state.lock();
            changed |= std::mem::take(&mut st.attribution.dirty);
            if !st.attribution.current.is_empty() || !st.attribution.previous.is_empty() {
                out.insert(
                    a.id.clone(),
                    crate::attribution::SavedAccount {
                        identity: Some(st.credential_identity.clone()),
                        attribution: st.attribution.for_disk(),
                    },
                );
            }
        }
        (crate::attribution::Saved(out), changed)
    }

    pub fn restore_attributions(&self, saved: crate::attribution::Saved) {
        let mut saved = saved.0;
        for a in self.accounts.read().iter() {
            if let Some(saved) = saved.remove(&a.id) {
                let mut st = a.state.lock();
                if saved.identity.as_ref().is_none_or(|old| old == &st.credential_identity) {
                    st.attribution = saved.attribution;
                    st.attribution.dirty |= saved.identity.is_none();
                } else {
                    // Also remove the stale entry from the next state-file save.
                    st.attribution.dirty = true;
                }
            }
        }
    }

    /// Puts saved cooldowns back, keeping whichever of two deadlines is later.
    pub fn restore_cooldowns(&self, saved: &Cooldowns) {
        let now = Utc::now();
        let merge = |into: &mut HashMap<String, DateTime<Utc>>, from: &BTreeMap<String, DateTime<Utc>>| {
            for (model, until) in from.iter().filter(|(_, t)| **t > now) {
                let slot = into.entry(model.to_ascii_lowercase()).or_insert(*until);
                *slot = (*slot).max(*until);
            }
        };
        for a in self.accounts.read().iter() {
            if let Some(c) = saved.0.get(&a.id) {
                let mut st = a.state.lock();
                merge(&mut st.cooldowns, &c.rate);
                merge(&mut st.quota_cooldowns, &c.quota);
                // Their kinds, while the merged deadline is still theirs.
                for (model, until) in &c.limits {
                    let key = model.to_ascii_lowercase();
                    if *until > now && st.cooldowns.get(&key) == Some(until) {
                        st.limit_pauses.insert(key, *until);
                    }
                }
                // A sign-in since then brought another refresh token, which lifts it.
                let restored = match (&c.hold, &*a.cred.read()) {
                    (Some(saved), Credential::OAuth(o)) => RefreshHold::restored(saved, o),
                    _ => None,
                };
                if let Some(mut hold) = restored
                    && st.refresh_hold.is_none()
                {
                    st.set_error(hold.error_text());
                    hold.error_id = st.last_error_id(now).map(String::from);
                    st.refresh_hold = Some(hold);
                }
                if let Some(r) = c.refusal.as_ref().filter(|r| r.until > now && st.cooldowns.get("*") == Some(&r.until))
                {
                    if st.last_error.is_none() {
                        st.pause_error(&r.reason, false, "*", r.until);
                    }
                    st.refusal = Some(r.clone());
                }
            }
        }
    }
}

/// One account in a model's route order, for the dashboard.
#[derive(Debug, Clone, Serialize)]
pub struct RouteStep {
    pub account: String,
    pub upstream: String,
    /// "ready", "cooling", "signin" (held out until a sign-in), "held" (Google holds the
    /// account out) or "disabled".
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
    /// An aggregator that only takes over when the vendor's own accounts can't.
    pub fallback: bool,
    /// The account the next new session would use.
    pub next: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub banked_reset_expires_at: Option<DateTime<Utc>>,
}

impl RouteStep {
    fn new(a: &Account, upstream: String, state: &'static str, until: Option<DateTime<Utc>>) -> Self {
        Self {
            account: a.id.clone(),
            upstream,
            state,
            until,
            fallback: false,
            next: false,
            banked_reset_expires_at: None,
        }
    }
}

/// Weekly quota (percent left) that smart routing keeps for sessions already on an account.
const SMART_WEEKLY_RESERVE: f64 = 5.0;

/// Smart quota balancing: what reserves and reset priority need, plus the weight that
/// breaks ties between accounts renewing within an hour of each other.
fn smart_score(a: &Account, upstream: &str, cfg: &Config, session_load: &HashMap<String, usize>) -> SmartQuotaScore {
    let banked_reset_expiry = crate::banked_resets::priority_expiry(a, upstream, cfg);
    let st = a.state.lock();
    let remaining = st.quota.five_hour_remaining(upstream);
    // A busy session is already represented by its in-flight request;
    // take the larger count instead of charging that work twice.
    let load = session_load.get(&a.id).copied().unwrap_or(0).max(st.active_requests.load(Ordering::Relaxed));
    // Use known weekly/model-specific headroom when no 5-hour window is
    // reported. The reserve still applies only to real 5-hour data.
    let headroom = remaining.or_else(|| st.quota.remaining(upstream)).unwrap_or(crate::quota::UNKNOWN);
    let headroom = st.quota.limit_remaining(upstream).map_or(headroom, |limit| headroom.min(limit));
    let weekly_remaining = st.quota.weekly_remaining(upstream);
    let weekly = weekly_remaining.map_or(1.0, |left| (left / SMART_WEEKLY_RESERVE).min(1.0));
    SmartQuotaScore {
        five_hour_remaining: remaining,
        weekly_remaining,
        weekly_reset: st.quota.weekly_reset(upstream),
        banked_reset_expiry,
        load,
        weight: headroom * weekly / (1.0 + load as f64),
    }
}

/// Least used: use of the tightest window (lower is better).
fn least_used_score(a: &Account, model: &str) -> f64 {
    a.state.lock().quota.pressure(model).unwrap_or(crate::quota::UNKNOWN)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AuthDirectory(PathBuf);

    impl AuthDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("fusebox-account-identity-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, owner: &str, token: &str, device: Option<&str>) {
            let mut value = serde_json::json!({
                "type": "claude", "account_uuid": owner, "email": "fake@example.test",
                "access_token": token, "refresh_token": "FAKE_REFRESH",
            });
            if let Some(device) = device {
                value["claude_device_ids"] = serde_json::json!([device]);
            }
            std::fs::write(self.0.join("same-filename.json"), value.to_string()).unwrap();
        }
    }

    impl Drop for AuthDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn reload_during_account_file_edit(removed: bool) {
        let directory = AuthDirectory::new();
        directory.write("owner", "access", None);
        let sentinel = directory.0.join("a-sentinel.json");
        std::fs::write(&sentinel, r#"{"type":"codex","access_token":"sentinel"}"#).unwrap();
        let cfg = Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() };
        let pool = Arc::new(Pool::default());
        pool.reload(&cfg);
        let original = pool.get("file:same-filename.json").unwrap();
        let first = pool.get("file:a-sentinel.json").unwrap();
        let pending = original.pending_oauth_save.lock();
        set_file_disabled(&sentinel, true).unwrap();
        let reloading = std::thread::spawn({
            let pool = pool.clone();
            move || pool.reload(&cfg)
        });
        // Applying the first account proves collection has finished. The reload
        // then waits for this account's file writer before publishing its snapshot.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !first.state.lock().disabled && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let collected = first.state.lock().disabled;
        let path = original.path.as_ref().unwrap();
        if removed {
            std::fs::remove_file(path).unwrap();
            let mut state = original.state.lock();
            state.disabled = true;
            state.update_identity(String::new());
        } else {
            set_file_disabled(path, true).unwrap();
            original.state.lock().disabled = true;
        }
        drop(pending);
        reloading.join().unwrap();
        assert!(collected, "reload must have collected the old file before its edit");
        if removed {
            assert!(pool.get(&original.id).is_none(), "a collected file that was deleted must not return");
            let Credential::OAuth(credential) = original.cred.read().clone() else { unreachable!() };
            assert!(!crate::oauth::publish_refreshed(&original, credential, vec![]));
            assert!(!path.exists(), "a delayed reload must not revalidate the removed allocation");
        } else {
            assert!(pool.get(&original.id).unwrap().state.lock().disabled, "reload must keep the newer switch setting");
        }
    }

    #[test]
    fn a_delayed_reload_does_not_restore_a_deleted_account() {
        reload_during_account_file_edit(true);
    }

    /// The auth path replaced by a regular file: listing it fails with ENOTDIR, which
    /// says nothing about the accounts' files. Only an empty or missing directory does.
    #[test]
    fn an_unreadable_auth_directory_keeps_its_accounts_until_they_are_removed() {
        let directory = AuthDirectory::new();
        directory.write("owner", "access", None);
        std::fs::write(directory.0.join("codex.json"), r#"{"type":"codex","access_token":"FAKE_CODEX"}"#).unwrap();
        let cfg = Config {
            auth_dir: directory.0.to_string_lossy().into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "FAKE_KEY".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let ids = |pool: &Pool| pool.all().iter().map(|a| a.id.clone()).collect::<BTreeSet<_>>();
        let before = ids(&pool);
        assert_eq!(before.len(), 3);
        let claude = pool.get("file:same-filename.json").unwrap();
        claude.rate_limit("claude-opus-5-5", Utc::now() + chrono::Duration::hours(1), "429: limited");
        let moved = directory.0.with_extension("moved");
        std::fs::rename(&directory.0, &moved).unwrap();
        std::fs::write(&directory.0, "not a directory").unwrap();
        pool.reload(&cfg);
        assert_eq!(ids(&pool), before);
        assert!(Arc::ptr_eq(&claude, &pool.get(&claude.id).unwrap()), "same account, sessions and state");
        assert!(claude.cooling_until("claude-opus-5-5").is_some());
        assert!(pool.cooldowns().0.contains_key(&claude.id), "saved cooldowns keep it too");
        std::fs::remove_file(&directory.0).unwrap();
        std::fs::rename(&moved, &directory.0).unwrap();
        pool.reload(&cfg);
        assert_eq!(ids(&pool), before);
        assert!(claude.cooling_until("claude-opus-5-5").is_some());
        // `rm *.json`: an empty directory has no file accounts.
        for name in ["same-filename.json", "codex.json"] {
            std::fs::remove_file(directory.0.join(name)).unwrap();
        }
        pool.reload(&cfg);
        assert_eq!(pool.all().iter().filter(|a| a.path.is_some()).count(), 0);
        assert_eq!(pool.all().len(), 1, "the configured key stays");
        // `rm -rf`: neither has a missing one.
        directory.write("owner", "access", None);
        pool.reload(&cfg);
        assert_eq!(pool.all().len(), 2);
        std::fs::remove_dir_all(&directory.0).unwrap();
        pool.reload(&cfg);
        assert_eq!(pool.all().iter().filter(|a| a.path.is_some()).count(), 0);
    }

    /// Collection read the file; then the directory became unreadable. `exists()` is
    /// false then, but the file was not deleted.
    #[test]
    fn a_reload_keeps_an_account_whose_directory_turns_unreadable_meanwhile() {
        let directory = AuthDirectory::new();
        directory.write("owner", "access", None);
        let sentinel = directory.0.join("a-sentinel.json");
        std::fs::write(&sentinel, r#"{"type":"codex","access_token":"sentinel"}"#).unwrap();
        let cfg = Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() };
        let pool = Arc::new(Pool::default());
        pool.reload(&cfg);
        let original = pool.get("file:same-filename.json").unwrap();
        let first = pool.get("file:a-sentinel.json").unwrap();
        let pending = original.pending_oauth_save.lock();
        set_file_disabled(&sentinel, true).unwrap();
        let reloading = std::thread::spawn({
            let pool = pool.clone();
            move || pool.reload(&cfg)
        });
        // As in `reload_during_account_file_edit`: the reload has collected both files
        // and now waits for this account's writer.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !first.state.lock().disabled && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(first.state.lock().disabled);
        let moved = directory.0.with_extension("moved");
        std::fs::rename(&directory.0, &moved).unwrap();
        std::fs::write(&directory.0, "not a directory").unwrap();
        drop(pending);
        reloading.join().unwrap();
        let kept = pool.get(&original.id).is_some();
        std::fs::remove_file(&directory.0).unwrap();
        std::fs::rename(&moved, &directory.0).unwrap();
        assert!(kept, "only NotFound means the file was deleted");
    }

    #[test]
    fn a_delayed_reload_does_not_undo_a_file_account_switch() {
        reload_during_account_file_edit(false);
    }

    #[test]
    fn same_filename_identity_replacement_rotates_devices_and_sessions_but_keeps_accounting() {
        let directory = AuthDirectory::new();
        let imported_device = "a".repeat(64);
        directory.write("fake-owner-a", "FAKE_ACCESS_A", Some(&imported_device));
        let cfg = Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() };
        let pool = Pool::default();
        pool.reload(&cfg);
        let original = pool.all().pop().unwrap();
        let identity = original.state.lock().credential_identity.clone();
        original.state.lock().counters.requests = 17;
        original.discovered.write().push("claude-fake-model".into());
        let load = RequestLoad::new(&original);
        let epoch = original.state.lock().identity_epoch;
        directory.write("fake-owner-b", "FAKE_ACCESS_B", Some(&imported_device));
        pool.reload(&cfg);
        let replacement = pool.all().pop().unwrap();
        assert_eq!(replacement.id, original.id);
        assert!(!Arc::ptr_eq(&original, &replacement));
        assert!(!Arc::ptr_eq(&original.cred, &replacement.cred));
        assert!(!Arc::ptr_eq(&original.refresh_lock, &replacement.refresh_lock));
        assert_ne!(replacement.device_id, original.device_id);
        assert_ne!(replacement.session_id, original.session_id);
        assert_eq!(replacement.device_id.len(), 64);
        assert_eq!(replacement.state.lock().identity_epoch, epoch + 1);
        assert_eq!(original.state.lock().identity_epoch, epoch + 1, "old sessions are invalidated");
        assert_ne!(replacement.state.lock().credential_identity, identity);
        assert_eq!(replacement.state.lock().counters.requests, 17);
        assert_eq!(replacement.state.lock().active_requests.load(Ordering::Relaxed), 1);
        assert!(replacement.discovered.read().is_empty());
        let Credential::OAuth(new) = replacement.cred.read().clone() else { unreachable!() };
        assert_eq!(new.access_token, "FAKE_ACCESS_B");
        let Credential::OAuth(old) = original.cred.read().clone() else { unreachable!() };
        assert_eq!(old.access_token, "FAKE_ACCESS_A", "old work cannot refresh the replacement's credentials");
        drop(load);
        assert_eq!(replacement.state.lock().active_requests.load(Ordering::Relaxed), 0);
        pool.reload(&cfg);
        assert!(Arc::ptr_eq(&replacement, &pool.all()[0]));
        let fresh_pool = Pool::default();
        fresh_pool.reload(&cfg);
        assert_eq!(fresh_pool.all()[0].device_id, replacement.device_id, "restart retains the replacement's device");
    }

    #[test]
    fn token_and_configuration_reload_preserve_account_device_session_and_epoch() {
        let directory = AuthDirectory::new();
        directory.write("fake-owner", "FAKE_ACCESS_OLD", None);
        let mut cfg = Config { auth_dir: directory.0.to_string_lossy().into(), ..Default::default() };
        let pool = Pool::default();
        pool.reload(&cfg);
        let original = pool.all().pop().unwrap();
        let epoch = original.state.lock().identity_epoch;
        directory.write("fake-owner", "FAKE_ACCESS_NEW", None);
        pool.reload(&cfg);
        assert!(Arc::ptr_eq(&original, &pool.all()[0]));
        cfg.oauth_excluded_models.insert("claude".into(), vec!["claude-excluded".into()]);
        pool.reload(&cfg);
        let updated = pool.all().pop().unwrap();
        assert!(!Arc::ptr_eq(&original, &updated));
        assert!(Arc::ptr_eq(&original.cred, &updated.cred));
        assert_eq!(updated.device_id, original.device_id);
        assert_eq!(updated.session_id, original.session_id);
        assert_eq!(updated.state.lock().identity_epoch, epoch);
        let Credential::OAuth(credential) = updated.cred.read().clone() else { unreachable!() };
        assert_eq!(credential.access_token, "FAKE_ACCESS_NEW");
    }

    #[test]
    fn errors_that_explain_a_pause_end_with_it() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "one".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let acct = &pool.all()[0];
        let (model, now) = ("claude-sonnet-5-5", Utc::now());
        let at = |t: DateTime<Utc>| acct.state.lock().last_error(t).map(String::from);
        let later = now + chrono::Duration::hours(1);
        acct.exhaust(model, later, "subscription quota exhausted: try again later");
        assert_eq!(acct.snapshot()["last_error"], "subscription quota exhausted: try again later");
        assert_eq!(at(later), None, "the error ends when the limit renews");
        acct.rate_limit(model, now + chrono::Duration::seconds(15), "429: slow down");
        assert_eq!(at(now).as_deref(), Some("429: slow down"));
        assert_eq!(at(now + chrono::Duration::seconds(15)), None);
        let until = now + chrono::Duration::seconds(30);
        let cooldowns = acct.snapshot()["cooldowns"].clone();
        acct.state.lock().set_temporary_error("529: Overloaded", until);
        assert_eq!(at(now).as_deref(), Some("529: Overloaded"));
        assert_eq!(acct.snapshot()["last_error_until"], serde_json::json!(until));
        assert_eq!(at(until), None, "an idle account does not need another inference to clear an overload");
        assert_eq!(acct.snapshot()["cooldowns"], cooldowns, "the error deadline does not change routing pauses");
        acct.state.lock().set_temporary_error("529: Overloaded", now - chrono::Duration::seconds(1));
        assert_eq!(acct.snapshot()["last_error"], Value::Null);
        assert_eq!(acct.snapshot()["last_error_until"], Value::Null);
        // Problems that may need attention stay until a request succeeds.
        acct.cool(None, now + chrono::Duration::minutes(10), "403: forbidden");
        assert_eq!(at(later).as_deref(), Some("403: forbidden"));
        acct.state.lock().set_error("500: upstream exploded");
        assert_eq!(at(later).as_deref(), Some("500: upstream exploded"));
        acct.record_ok();
        assert_eq!(acct.snapshot()["last_error"], Value::Null);
    }

    #[test]
    fn route_order_lists_every_account_without_taking_a_turn() {
        let model = "claude-sonnet-4-6";
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: ["one", "two", "three"]
                .map(|key| crate::config::KeyEntry { api_key: key.into(), ..Default::default() })
                .to_vec(),
            routing: Routing::RoundRobin,
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let ids: Vec<String> = pool.all().iter().map(|a| a.id.clone()).collect();
        let order = |pool: &Pool| -> Vec<(String, &'static str, bool)> {
            pool.route_order(model, &cfg, None, &HashMap::new())
                .into_iter()
                .map(|s| (s.account, s.state, s.next))
                .collect()
        };
        let ready = |i: usize, next| (ids[i].clone(), "ready", next);
        assert_eq!(order(&pool), [ready(0, true), ready(1, false), ready(2, false)]);
        // Looking doesn't take the turn; picking does, and the order follows it.
        assert_eq!(order(&pool), [ready(0, true), ready(1, false), ready(2, false)]);
        assert!(matches!(pool.pick(model, &[], &cfg, None, None, &HashMap::new()), Pick::Ok(a, _) if a.id == ids[0]));
        assert_eq!(order(&pool), [ready(1, true), ready(2, false), ready(0, false)]);
        // Cooling accounts follow the ready ones; disabled accounts come last.
        pool.get(&ids[2]).unwrap().state.lock().disabled = true;
        pool.get(&ids[0]).unwrap().cool(Some(model), Utc::now() + chrono::Duration::minutes(5), "429");
        assert_eq!(
            order(&pool),
            [ready(1, true), (ids[0].clone(), "cooling", false), (ids[2].clone(), "disabled", false)]
        );
    }

    #[test]
    fn smart_quota_prefers_earlier_renewals_and_respects_availability() {
        use crate::quota::{Quota, Window};
        use chrono::Duration;
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: ["early", "middle", "late"]
                .map(|key| crate::config::KeyEntry { api_key: key.into(), ..Default::default() })
                .to_vec(),
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let accounts = pool.accounts.read().clone();
        let now = Utc::now();
        for (account, (hours, used)) in accounts.iter().zip([(82, 33.0), (104, 71.0), (129, 16.0)]) {
            account.state.lock().quota = Quota {
                windows: vec![
                    Window { name: "week".into(), used, resets_at: Some(now + Duration::hours(hours)), model: None },
                    Window { name: "5h".into(), used: 0.0, resets_at: Some(now + Duration::hours(1)), model: None },
                ],
                updated_at: Some(now),
                ..Default::default()
            };
        }
        let pick = |routing, exclude: &[String], pinned| match pool.pick(
            "claude-sonnet-4-6",
            exclude,
            &Config { routing, ..cfg.clone() },
            pinned,
            None,
            &HashMap::new(),
        ) {
            Pick::Ok(a, _) => a.id.clone(),
            _ => panic!("expected available account"),
        };
        let strategy = Routing::SmartQuota;
        assert_eq!(pick(Routing::LeastUsed, &[], None), accounts[2].id);
        for _ in 0..4 {
            assert_eq!(pick(strategy, &[], None), accounts[0].id);
        }
        assert_eq!(pick(strategy, &[], Some(accounts[2].id.as_str())), accounts[2].id);
        assert_eq!(pick(strategy, &[accounts[0].id.clone()], None), accounts[1].id);
        accounts[0].state.lock().disabled = true;
        assert_eq!(pick(strategy, &[], None), accounts[1].id);
        accounts[0].state.lock().disabled = false;
        // A 5-hour limit blocks selection even when the weekly reset is earliest.
        accounts[0].state.lock().quota.windows[1].used = 100.0;
        assert_eq!(pick(strategy, &[], None), accounts[1].id);
        accounts[0].state.lock().quota.windows[1].used = 0.0;
        accounts[0].state.lock().quota.windows[0].used = 100.0;
        assert_eq!(pick(strategy, &[], None), accounts[1].id);
        accounts[0].state.lock().quota.windows[0].used = 33.0;
        // Past and unknown weekly resets must not beat a known future reset.
        accounts[0].state.lock().quota.windows[0].resets_at = Some(now - Duration::hours(1));
        accounts[2].state.lock().quota.windows[0].resets_at = None;
        assert_eq!(pick(strategy, &[], None), accounts[1].id);
        // Equal dates break ties by 5-hour headroom.
        accounts[1].state.lock().quota.windows[1].used = 10.0;
        accounts[0].state.lock().quota.windows[0].resets_at = Some(now + Duration::hours(104));
        assert_eq!(pick(strategy, &[], None), accounts[0].id);
        // Without weekly dates, use 5-hour headroom instead.
        accounts[0].state.lock().quota.windows[1].used = 20.0;
        for account in &accounts {
            account.state.lock().quota.windows[0].resets_at = None;
        }
        assert_eq!(pick(strategy, &[], None), accounts[2].id);
    }

    #[test]
    fn smart_quota_protects_busy_accounts_nearly_out_of_their_week() {
        use crate::quota::{Quota, Window};
        use chrono::Duration;
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: ["a", "b"]
                .map(|key| crate::config::KeyEntry { api_key: key.into(), ..Default::default() })
                .to_vec(),
            routing: Routing::SmartQuota,
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let accounts = pool.accounts.read().clone();
        let now = Utc::now();
        // An earlier renewal must not spend the reserve of an existing session.
        for (account, (days, used)) in accounts.iter().zip([(2, 98.0), (6, 0.0)]) {
            account.state.lock().quota = Quota {
                windows: vec![
                    Window { name: "week".into(), used, resets_at: Some(now + Duration::days(days)), model: None },
                    Window { name: "5h".into(), used: 0.0, resets_at: Some(now + Duration::hours(1)), model: None },
                ],
                updated_at: Some(now),
                ..Default::default()
            };
        }
        let load = HashMap::from([(accounts[0].id.clone(), 1)]);
        for _ in 0..4 {
            match pool.pick("claude-sonnet-4-6", &[], &cfg, None, None, &load) {
                Pick::Ok(a, _) => assert_eq!(a.id, accounts[1].id),
                _ => panic!("expected available account"),
            }
        }
    }

    #[test]
    fn smart_quota_packs_earlier_renewals_until_quota_is_low() {
        use crate::quota::{Quota, Window};
        use chrono::Duration;
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: ["early", "middle", "late"]
                .map(|key| crate::config::KeyEntry { api_key: key.into(), ..Default::default() })
                .to_vec(),
            routing: Routing::SmartQuota,
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let accounts = pool.all();
        let now = Utc::now();
        for (account, (hours, left)) in accounts.iter().zip([(57, 60.0), (79, 16.0), (104, 84.0)]) {
            account.state.lock().quota = Quota {
                windows: vec![
                    Window { name: "5h".into(), used: 0.0, resets_at: Some(now + Duration::hours(4)), model: None },
                    Window {
                        name: "week".into(),
                        used: 100.0 - left,
                        resets_at: Some(now + Duration::hours(hours)),
                        model: None,
                    },
                ],
                updated_at: Some(now),
                ..Default::default()
            };
        }
        let load =
            HashMap::from([(accounts[0].id.clone(), 30), (accounts[1].id.clone(), 1), (accounts[2].id.clone(), 1)]);
        let pick = || match pool.pick("claude-opus-5-5", &[], &cfg, None, None, &load) {
            Pick::Ok(a, _) => a.id.clone(),
            _ => panic!("expected available account"),
        };
        assert_eq!(pick(), accounts[0].id); // even many sessions do not outweigh an earlier reset
        let five_hour = accounts[0].state.lock().quota.windows[0].clone();
        for a in &accounts {
            a.state.lock().quota.windows.remove(0);
        }
        assert_eq!(pick(), accounts[0].id); // weekly-only quota keeps the same reset priority
        for a in &accounts {
            a.state.lock().quota.windows.insert(0, five_hour.clone());
        }
        accounts[0].state.lock().quota.windows[0].used = 70.0;
        accounts[0].state.lock().quota.windows[1].used = 95.0;
        assert_eq!(pick(), accounts[0].id); // exactly the reserves is still healthy
        accounts[0].state.lock().quota.windows[0].used = 71.0;
        assert_eq!(pick(), accounts[1].id); // the middle renewal is next despite only 16% of its week left
        let order: Vec<_> =
            pool.route_order("claude-opus-5-5", &cfg, None, &load).into_iter().map(|s| s.account).collect();
        assert_eq!(order, [accounts[1].id.clone(), accounts[2].id.clone(), accounts[0].id.clone()]); // accounts keeping a reserve are listed last
        accounts[0].state.lock().quota.windows[0].used = 0.0;
        accounts[0].state.lock().quota.windows[1].used = 96.0;
        assert_eq!(pick(), accounts[1].id); // protect the early account's remaining weekly quota
        accounts[1].state.lock().quota.windows[1].used = 96.0;
        assert_eq!(pick(), accounts[2].id); // the latest renewal is last
        for a in &accounts {
            a.state.lock().quota.windows[1].used = 96.0;
        }
        assert_ne!(pick(), accounts[0].id); // all low: quota and load decide, without refusing requests
    }

    #[test]
    fn smart_quota_uses_load_for_close_or_unknown_renewals() {
        use crate::quota::{Quota, Window};
        use chrono::Duration;
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: ["a", "b"]
                .map(|key| crate::config::KeyEntry { api_key: key.into(), ..Default::default() })
                .to_vec(),
            routing: Routing::SmartQuota,
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let accounts = pool.all();
        let now = Utc::now();
        for (a, minutes) in accounts.iter().zip([0, 30]) {
            a.state.lock().quota = Quota {
                windows: vec![
                    Window { name: "5h".into(), used: 0.0, resets_at: Some(now + Duration::hours(4)), model: None },
                    Window {
                        name: "week".into(),
                        used: 20.0,
                        resets_at: Some(now + Duration::days(2) + Duration::minutes(minutes)),
                        model: None,
                    },
                ],
                updated_at: Some(now),
                ..Default::default()
            };
        }
        let load = HashMap::from([(accounts[0].id.clone(), 1)]);
        let pick = || match pool.pick("claude-opus-5-5", &[], &cfg, None, None, &load) {
            Pick::Ok(a, _) => a.id.clone(),
            _ => panic!("expected available account"),
        };
        assert_eq!(pick(), accounts[1].id); // half an hour is a close tie
        accounts[1].state.lock().quota.windows[1].resets_at = Some(now + Duration::days(2) + Duration::hours(1));
        assert_eq!(pick(), accounts[1].id); // the one-hour boundary is included
        accounts[1].state.lock().quota.windows[1].resets_at =
            Some(now + Duration::days(2) + Duration::hours(1) + Duration::seconds(1));
        assert_eq!(pick(), accounts[0].id); // beyond the tie, reset priority wins
        accounts[1].state.lock().quota.windows[1].resets_at = None;
        assert_eq!(pick(), accounts[0].id); // unknown renewal cannot outrank a known healthy reset
        accounts[0].state.lock().quota.windows[1].resets_at = Some(now - Duration::seconds(1));
        assert_eq!(pick(), accounts[1].id); // without a future renewal, load still spreads work
    }

    #[test]
    fn request_load_survives_account_reload_and_is_released() {
        let mut cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "a".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let old = pool.all()[0].clone();
        let request = RequestLoad::new(&old);
        cfg.codex_api_key[0].headers.insert("test-header".into(), "value".into());
        pool.reload(&cfg); // changed shape replaces the Arc<Account>
        let new = pool.all()[0].clone();
        assert!(!Arc::ptr_eq(&old, &new));
        assert_eq!(new.state.lock().active_requests.load(Ordering::Relaxed), 1);
        drop(request);
        assert_eq!(new.state.lock().active_requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn aggregator_names_stay_with_aggregators() {
        assert!(Provider::Gemini.serves("gemini-3.8-flash"));
        assert!(!Provider::Gemini.serves("gemini-3.8-flash-high"));
        assert!(!Provider::Vertex.serves("gemini-pro-agent"));
        assert!(Provider::Antigravity.serves("gemini-3.8-flash-high"));
        assert!(!Provider::Codex.serves("gpt-5-6-sol"));
        assert!(Provider::Devin.serves("gpt-5-6-sol"));
        // Shared names belong to the vendor first.
        assert!(Provider::Claude.serves("claude-sonnet-4-6"));
        assert!(!Provider::Antigravity.first_party("claude-sonnet-4-6"));
        assert!(Provider::Antigravity.first_party("gemini-3.8-flash-high"));
        assert!(Provider::Kimi.serves("kimi-k3") && !Provider::Devin.first_party("kimi-k3"));
    }

    #[test]
    fn retired_antigravity_models_stay_off_the_list_and_off_vendor_accounts() {
        let dir = std::env::temp_dir().join(format!("fusebox-antigravity-retired-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cred =
            serde_json::json!({"type":"antigravity","access_token":"t","email":"a@example.invalid","project_id":"p"});
        std::fs::write(dir.join("antigravity-a.json"), cred.to_string()).unwrap();
        let key = |k: &str| vec![crate::config::KeyEntry { api_key: k.into(), ..Default::default() }];
        let cfg = Config {
            auth_dir: dir.to_string_lossy().into(),
            claude_api_key: key("claude"),
            codex_api_key: key("codex"),
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let _ = std::fs::remove_dir_all(&dir);
        let retired = ["claude-opus-4-6-thinking", "claude-sonnet-4-6", "gpt-oss-120b-medium"];
        let names: Vec<String> = pool.models().into_iter().map(|(m, _)| m).collect();
        let antigravity_names: Vec<String> =
            pool.models().into_iter().filter(|(_, p)| *p == Provider::Antigravity).map(|(m, _)| m).collect();
        for model in retired {
            assert!(!ANTIGRAVITY_MODELS.contains(&model), "{model}");
            assert!(!antigravity_names.contains(&model.to_string()), "{model}");
        }
        assert!(!names.iter().any(|m| m == "gpt-oss-120b-medium" || m == "claude-opus-4-6-thinking"), "{names:?}");
        let picked = |model: &str| match pool.pick(model, &[], &cfg, None, None, &HashMap::new()) {
            Pick::Ok(a, _) => Some(a.provider),
            _ => None,
        };
        // Not the vendor's models, though the names look like theirs.
        assert_eq!(picked("claude-opus-4-6-thinking"), None);
        assert_eq!(picked("gpt-oss-120b-medium"), None);
        // An account that still reports them keeps serving them until Google turns them off.
        let antigravity = pool.all().into_iter().find(|a| a.provider == Provider::Antigravity).unwrap();
        antigravity.discovered.write().extend(retired.map(String::from));
        assert_eq!(picked("claude-opus-4-6-thinking"), Some(Provider::Antigravity));
        assert_eq!(picked("gpt-oss-120b-medium"), Some(Provider::Antigravity));
        // Sonnet 4.6 is also Anthropic's own model, so the vendor answers first.
        assert_eq!(picked("claude-sonnet-4-6"), Some(Provider::Claude));
    }

    #[test]
    fn provider_prefix_routing() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "k".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let claude = Only::Provider(Provider::Claude);
        assert_eq!(pool.route("claude/claude-opus-5-5"), (Some(claude.clone()), "claude-opus-5-5".into()));
        assert_eq!(pool.route("moonshotai/kimi-k3"), (None, "moonshotai/kimi-k3".into()));
        assert!(matches!(pool.pick("claude-opus-5-5", &[], &cfg, None, Some(&claude), &HashMap::new()), Pick::Ok(..)));
        let codex = Only::Provider(Provider::Codex);
        assert!(matches!(pool.pick("claude-opus-5-5", &[], &cfg, None, Some(&codex), &HashMap::new()), Pick::None));
    }

    #[test]
    fn added_models_are_served_and_listed_until_fusebox_knows_them() {
        let text = r#"
auth-dir: /nonexistent
claude-api-key:
  - api-key: k
extra-models:
  claude: [mythos-1, claude-opus-5-5]
  codex: [gpt-7]
"#;
        let cfg = Config::parse(text).unwrap();
        let pool = Pool::default();
        pool.reload(&cfg);
        // Even a name outside the claude-* family reaches the provider it was added for.
        assert!(matches!(pool.pick("mythos-1", &[], &cfg, None, None, &HashMap::new()), Pick::Ok(..)));
        assert!(matches!(pool.pick("gpt-7", &[], &cfg, None, None, &HashMap::new()), Pick::None));
        let models: Vec<String> = pool.models().into_iter().map(|(m, _)| m).collect();
        assert!(models.contains(&"mythos-1".to_string()) && !models.contains(&"gpt-7".to_string()));
        assert!(pool.knows(Provider::Claude, "claude-opus-5-5") && pool.knows(Provider::Claude, "CLAUDE-OPUS-5.5"));
        assert!(!pool.knows(Provider::Claude, "mythos-1") && !pool.knows(Provider::Codex, "mythos-1"));
        pool.all()[0].discovered.write().push("mythos-1".into());
        assert!(pool.knows(Provider::Claude, "mythos-1"));
    }

    #[test]
    fn listing_checks_agree_with_the_public_model_lists() {
        let text = r#"
auth-dir: /nonexistent
claude-api-key:
  - api-key: k
codex-api-key:
  - api-key: k2
    excluded-models: [gpt-6-*]
openai-compatibility:
  - name: local
    base-url: http://127.0.0.1:1/v1
    models:
      - name: qwen3-coder:30b
        alias: qwen
      - name: hidden-model
    excluded-models: [hidden-*]
extra-models:
  claude: [mythos-1, CLAUDE-OPUS-5-5]
oauth-model-alias:
  claude:
    - name: claude-sonnet-5-5
      alias: sonnet
"#;
        let cfg = Config::parse(text).unwrap();
        let pool = Pool::default();
        pool.reload(&cfg);
        pool.all()[0].discovered.write().extend(["Claude-Opus-5-5".to_string(), "discovered-1".to_string()]);
        for acct in pool.all() {
            let listed = acct.public_models();
            let mut names: Vec<String> = listed.clone();
            names.extend(listed.iter().map(|m| m.to_ascii_uppercase()));
            names.extend(
                ["sonnet", "claude-sonnet-5-5", "gpt-6-astra", "qwen", "hidden-model", "mythos-1", "nothing", ""]
                    .map(String::from),
            );
            for name in names {
                assert_eq!(
                    acct.lists(&name),
                    listed.iter().any(|m| m.eq_ignore_ascii_case(&name)),
                    "{} lists {name}",
                    acct.label
                );
            }
        }
    }

    #[test]
    fn bare_gemini_4_names_reach_antigravity_at_its_default_effort() {
        let dir = std::env::temp_dir().join(format!("fusebox-antigravity-gemini4-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cred =
            serde_json::json!({"type":"antigravity","access_token":"t","email":"a@example.invalid","project_id":"p"});
        std::fs::write(dir.join("antigravity-a.json"), cred.to_string()).unwrap();
        let pool = Pool::default();
        pool.reload(&Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() });
        let _ = std::fs::remove_dir_all(&dir);
        // Neon, Carbon and Hydrogen default to High in Antigravity; Extra is asked for by name.
        for (asked, upstream) in [
            ("gemini-4-neon", "gemini-4-neon-high"),
            ("gemini-4-carbon", "gemini-4-carbon-high"),
            ("gemini-4-hydrogen", "gemini-4-hydrogen-high"),
            ("google/gemini-4-neon", "gemini-4-neon-high"),
            ("gemini-4-neon-xhigh", "gemini-4-neon-xhigh"),
            ("gemini-4-hydrogen-low", "gemini-4-hydrogen-low"),
        ] {
            assert_eq!(pool.canonical(asked, None), upstream, "{asked}");
        }
        let names: Vec<String> = pool.models().into_iter().map(|(m, _)| m).collect();
        assert!(names.iter().any(|m| m == "gemini-4-neon-xhigh"), "{names:?}");
    }

    #[test]
    fn an_antigravity_accounts_own_list_decides_what_it_serves() {
        let dir = std::env::temp_dir().join(format!("fusebox-antigravity-own-list-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cred =
            serde_json::json!({"type":"antigravity","access_token":"t","email":"a@example.invalid","project_id":"p"});
        std::fs::write(dir.join("antigravity-a.json"), cred.to_string()).unwrap();
        let pool = Pool::default();
        pool.reload(&Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() });
        let _ = std::fs::remove_dir_all(&dir);
        let acct = pool.all()[0].clone();
        // Until the account reports, the built-in list stands in; Google's retired names are gone.
        assert!(!acct.lists_own_models());
        assert!(acct.resolve("gemini-4-neon-low").is_some());
        assert!(acct.resolve("gemini-3.8-flash-low").is_some());
        assert!(acct.resolve("gemini-3.1-pro-low").is_none());
        // Google once answered a bare Gemini 3.1 Pro with the retired `-low` (a 404).
        assert_eq!(pool.canonical("gemini-3.1-pro", None), "gemini-3.1-pro");
        *acct.discovered.write() = vec!["gemini-4-neon-high".into(), "gemini-pro-orchestrator".into()];
        assert!(acct.lists_own_models());
        assert!(acct.resolve("gemini-4-neon-high").is_some());
        assert!(acct.resolve("gemini-4-neon-low").is_none(), "built in, but not offered to this account");
        assert!(acct.resolve("gemini-pro-orchestrator").is_some());
        assert_eq!(acct.public_models(), ["gemini-4-neon-high", "gemini-pro-orchestrator"]);
        assert!(!acct.lists("gemini-4-neon-low") && acct.lists("gemini-4-neon-high"));
        assert_eq!(pool.canonical("gemini-4-neon", None), "gemini-4-neon-high");
        // Named with its provider, a model still goes: the client chose it.
        assert!(acct.resolve_with("gemini-4-neon-low", true).is_some());
        // Fusebox knows a model only when the account serves it without `extra-models`:
        // one added for it stays added, though built in.
        assert!(!pool.knows(Provider::Antigravity, "gemini-4-neon-low"));
        assert!(pool.knows(Provider::Antigravity, "gemini-pro-orchestrator"));
        acct.discovered.write().clear();
        assert!(pool.knows(Provider::Antigravity, "gemini-4-neon-low"));
        assert!(!pool.knows(Provider::Antigravity, "gemini-pro-orchestrator"));
    }

    #[test]
    fn close_model_names_resolve() {
        assert_eq!(dot_versions("gemini-3-8-flash"), "gemini-3.8-flash");
        assert_eq!(dot_versions("gpt-6-1-sol"), "gpt-6.1-sol");
        assert_eq!(dot_versions("claude-haiku-4-5-20251001"), "claude-haiku-4.5-20251001");
        assert_eq!(dot_versions("gpt-5.5"), "gpt-5.5");
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "k".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        assert_eq!(pool.canonical("gpt-6-1-sol", None), "gpt-6.1-sol");
        assert_eq!(pool.canonical("gpt-6-1-terra", None), "gpt-6.1-terra");
        assert_eq!(pool.canonical("gpt-6-2-sol", None), "gpt-6.2-sol");
        assert_eq!(pool.canonical("openai/gpt-6-2-astra", None), "gpt-6.2-astra");
        assert_eq!(pool.canonical("openai/gpt-6-astra", None), "gpt-6-astra");
        assert_eq!(pool.canonical("nothing-like-it", None), "nothing-like-it");
    }

    #[test]
    fn wonder_full_defaults_to_subscription_accounts_and_respects_explicit_models() {
        let mut cfg = Config::parse("auth-dir: /nonexistent\nmeta-api-key:\n  - api-key: synthetic-meta\n").unwrap();
        let pool = Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        assert!(acct.lists("muse-wonder-1.0"));
        assert!(acct.resolve("muse-wonder-1.0").is_some());
        assert!(!acct.lists("muse-wonder-full-1.0"));
        assert!(!acct.public_models().iter().any(|m| m == "muse-wonder-full-1.0"));
        assert!(acct.resolve_with("muse-wonder-full-1.0", true).is_none());
        // Canonicalization probes effort suffixes for aggregator models. Those
        // probes must not turn a denied Full request into a synthetic model ID.
        assert_eq!(pool.canonical("muse-wonder-full-1.0", None), "muse-wonder-full-1.0");
        assert!(acct.resolve("muse-wonder-full-1.0-high").is_none());
        assert!(matches!(pool.pick("muse-wonder-full-1.0", &[], &cfg, None, None, &HashMap::new()), Pick::None));

        *acct.cred.write() =
            Credential::OAuth(OAuth { access_token: "synthetic-subscription".into(), ..Default::default() });
        assert!(acct.lists("MUSE-WONDER-FULL-1.0"));
        assert!(acct.public_models().iter().any(|m| m == "muse-wonder-full-1.0"));
        assert!(matches!(pool.pick("muse-wonder-full-1.0", &[], &cfg, None, None, &HashMap::new()), Pick::Ok(..)));

        cfg.meta_api_key[0].models.push(ModelAlias { name: "muse-wonder-full-1.0".into(), alias: None });
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        assert!(!acct.is_oauth());
        assert!(acct.lists("muse-wonder-full-1.0"));
        assert!(acct.resolve("muse-wonder-full-1.0").is_some());
    }

    #[test]
    fn new_provider_models_keep_aggregator_variants_on_their_provider() {
        for (provider, model) in [
            (Provider::Codex, "gpt-6.1-terra"),
            (Provider::Codex, "gpt-6.2-astra"),
            (Provider::Codex, "gpt-6.2-sol"),
            (Provider::Codex, "gpt-image-2.5-sunburst"),
            (Provider::Codex, "gpt-image-2.5-flare"),
            (Provider::Claude, "claude-haiku-5-5"),
            (Provider::Gemini, "gemini-4-argon"),
            (Provider::Vertex, "gemini-4-argon"),
            (Provider::Gemini, "gemini-4-neon"),
            (Provider::Gemini, "gemini-4-carbon"),
            (Provider::Gemini, "gemini-4-hydrogen"),
            (Provider::Vertex, "gemini-4-neon"),
            (Provider::Vertex, "gemini-4-carbon"),
            (Provider::Vertex, "gemini-4-hydrogen"),
            (Provider::Kimi, "kimi-k3.1-pro"),
            (Provider::Kimi, "kimi-k3.1-pro-highspeed"),
            (Provider::Xai, "grok-imagine-video-1.5-lite"),
            (Provider::Devin, "gpt-6-1-sol"),
            (Provider::Devin, "claude-haiku-5-5"),
            (Provider::Antigravity, "gemini-4-argon-high"),
            (Provider::Antigravity, "claude-sonnet-5-5-high"),
            (Provider::Antigravity, "gemini-3.8-flash-low"),
            (Provider::Antigravity, "gemini-4-neon-xhigh"),
            (Provider::Antigravity, "gemini-4-carbon-low"),
            (Provider::Antigravity, "gemini-4-hydrogen-xhigh"),
        ] {
            assert!(provider.serves(model), "{} serves {model}", provider.as_str());
        }
        assert!(!Provider::Codex.serves("gpt-6-1-sol"));
        assert!(!Provider::Codex.serves("gemini-4-argon-high"));
        assert!(!Provider::Gemini.serves("gemini-4-argon-high"));
        assert!(!Provider::Gemini.serves("gemini-4-neon-xhigh"));
        assert!(!Provider::Vertex.serves("gemini-4-hydrogen-xhigh"));
        assert!(!Provider::Claude.serves("claude-sonnet-5-5-max"), "retired from Antigravity, never Anthropic's");
        assert!(!Provider::Antigravity.serves("claude-sonnet-5-5-max"));
        assert!(!Provider::Gemini.serves("gemini-3.1-pro-low"));
        assert!(!Provider::Antigravity.family("gpt-6.1-terra"));
        assert!(!Provider::Devin.family("gpt-6.1-terra"));
        assert!(!Provider::Devin.first_party("claude-haiku-5-5"));
    }

    #[test]
    fn wildcard_boundaries_preserve_ascii_case_and_unicode() {
        for (pattern, value, expected) in [
            ("", "", true),
            ("  ", "", true),
            ("*", "", true),
            ("***", "anything", true),
            ("abc*", "ab", false),
            ("*abc", "bc", false),
            ("a*b", "ab", true),
            ("a*a", "a", false),
            ("a**B*", "aB", true),
            ("*ab*ab", "ab", false),
            ("*ab*ab", "abab", true),
            ("  GPT-*SOL  ", "gpt-6.1-sol", true),
            ("gpt-*", " gpt-sol", false),
            ("*é*B", "AéB", true),
            ("*É*", "aéb", false),
            ("*🦀b", "a🦀B", true),
        ] {
            assert_eq!(wildcard(pattern, value), expected, "{pattern:?} vs {value:?}");
        }
    }

    #[test]
    fn wildcard_matches_reference_for_small_patterns() {
        fn reference(pattern: &str, value: &str) -> bool {
            let (pattern, value) = (pattern.trim().to_ascii_lowercase(), value.to_ascii_lowercase());
            let parts: Vec<_> = pattern.split('*').collect();
            if parts.len() == 1 {
                return pattern == value;
            }
            let mut rest = value.as_str();
            for (i, part) in parts.iter().enumerate() {
                if part.is_empty() {
                    continue;
                }
                if i == 0 {
                    let Some(next) = rest.strip_prefix(part) else { return false };
                    rest = next;
                } else if i + 1 == parts.len() {
                    return rest.ends_with(part);
                } else {
                    let Some(at) = rest.find(part) else { return false };
                    rest = &rest[at + part.len()..];
                }
            }
            true
        }
        fn words(depth: usize) -> Vec<String> {
            let mut result = vec![String::new()];
            let mut level = vec![String::new()];
            for _ in 0..depth {
                level =
                    level.iter().flat_map(|prefix| ["a", "B", "é", "*", " "].map(|c| format!("{prefix}{c}"))).collect();
                result.extend(level.iter().cloned());
            }
            result
        }
        let values = words(3);
        for pattern in words(4) {
            for value in &values {
                assert_eq!(wildcard(&pattern, value), reference(&pattern, value), "{pattern:?} vs {value:?}");
            }
        }
    }

    #[test]
    fn prefixes_exclusions_and_aliases() {
        assert!(wildcard("gemini-2.5-*", "gemini-2.5-pro"));
        assert!(wildcard("*-preview", "gemini-3-pro-preview"));
        assert!(wildcard("*flash*", "gemini-2.5-flash-lite"));
        assert!(!wildcard("*flash*", "gemini-2.5-pro"));
        assert!(wildcard("claude-opus-5-5", "CLAUDE-OPUS-5-5"));

        let text = r#"
auth-dir: /nonexistent
force-model-prefix: true
claude-api-key:
  - api-key: team-key
    prefix: team
  - api-key: plain-key
    excluded-models: ["claude-opus-*"]
"#;
        let cfg = Config::parse(text).unwrap();
        let pool = Pool::default();
        pool.reload(&cfg);
        let team = Only::Prefix("team".into());
        assert_eq!(pool.route("team/claude-opus-5-5"), (Some(team.clone()), "claude-opus-5-5".into()));
        let Pick::Ok(a, _) = pool.pick("claude-opus-5-5", &[], &cfg, None, Some(&team), &HashMap::new()) else {
            panic!()
        };
        assert_eq!(a.prefix.as_deref(), Some("team"));
        // Unprefixed: the team key is reserved and the plain key excludes opus.
        assert!(matches!(pool.pick("claude-opus-5-5", &[], &cfg, None, None, &HashMap::new()), Pick::None));
        assert!(matches!(pool.pick("claude-sonnet-5-5", &[], &cfg, None, None, &HashMap::new()), Pick::Ok(..)));
        let models: Vec<String> = pool.models().into_iter().map(|(m, _)| m).collect();
        assert!(models.contains(&"team/claude-opus-5-5".to_string()));
        assert!(!models.contains(&"claude-opus-5-5".to_string()));
    }

    #[test]
    fn oauth_aliases_rename_models() {
        let a = |fork| crate::config::OAuthAlias { name: "claude-opus-5-5".into(), alias: "opus".into(), fork };
        let acct = |aliases| Account {
            id: "x".into(),
            provider: Provider::Claude,
            label: "x".into(),
            path: None,
            group: None,
            models: vec![],
            headers: BTreeMap::new(),
            proxy_url: None,
            cred: Arc::new(RwLock::new(Credential::ApiKey { key: "k".into(), base_url: None })),
            state: Arc::new(Mutex::new(AccountState::default())),
            refresh_lock: Arc::default(),
            pending_oauth_save: Arc::default(),
            device_id: String::new(),
            session_id: String::new(),
            discovered: RwLock::new(vec![]),
            unoffered: RwLock::default(),
            extra: vec![],
            prefix: None,
            excluded: vec![],
            aliases,
            priority: 0,
            billing: None,
            watch: None,
        };
        let renamed = acct(vec![a(false)]);
        assert_eq!(renamed.resolve("opus").as_deref(), Some("claude-opus-5-5"));
        assert!(renamed.resolve("claude-opus-5-5").is_none());
        assert!(renamed.public_models().contains(&"opus".to_string()));
        let forked = acct(vec![a(true)]);
        assert_eq!(forked.resolve("claude-opus-5-5").as_deref(), Some("claude-opus-5-5"));
    }

    fn test_google_hold() -> crate::antigravity::Hold {
        crate::antigravity::Hold {
            kind: crate::antigravity::HoldKind::Verify,
            message: "verify your account".into(),
            link: None,
            link_text: None,
            since: Utc::now(),
            error_id: None,
        }
    }

    #[test]
    fn duplicate_api_keys_get_order_independent_ids_and_carry_over_legacy_disabled_state() {
        use crate::config::KeyEntry;
        let dir = std::env::temp_dir().join(format!("fusebox-dup-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = key_account_id("claude", "sk-dup");
        // Simulate a legacy `.disabled-api-keys.state` JSON array written by main.
        std::fs::write(dir.join(DISABLED_KEYS_FILE), serde_json::to_vec(&[&legacy]).unwrap()).unwrap();

        let plain = KeyEntry { api_key: "sk-dup".into(), label: Some("plain".into()), ..Default::default() };
        let url_a = KeyEntry {
            api_key: "sk-dup".into(),
            base_url: Some("https://a.example".into()),
            label: Some("url-a".into()),
            ..Default::default()
        };
        let url_b = KeyEntry {
            api_key: "sk-dup".into(),
            base_url: Some("https://b.example".into()),
            label: Some("url-b".into()),
            ..Default::default()
        };
        let cfg1 = Config {
            auth_dir: dir.to_string_lossy().into(),
            claude_api_key: vec![url_b.clone(), url_a.clone(), plain.clone()],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg1);
        let id_of = |p: &Pool, label: &str| p.all().into_iter().find(|a| a.label == label).unwrap().id.clone();
        let plain_id = id_of(&pool, "plain");
        let a_id = id_of(&pool, "url-a");
        let b_id = id_of(&pool, "url-b");
        // Plain entry always holds the legacy ID regardless of config order.
        assert_eq!(plain_id, legacy);
        assert_ne!(a_id, legacy);
        assert_ne!(b_id, legacy);
        assert_ne!(a_id, b_id);
        // Every split duplicate stayed disabled across the upgrade from the legacy state file.
        for id in [&plain_id, &a_id, &b_id] {
            assert!(pool.get(id).unwrap().state.lock().disabled, "{id} must stay disabled after legacy upgrade");
        }
        // Re-enabling one copy leaves the other two disabled across a restart and config reorder.
        pool.set_key_disabled(&a_id, false).unwrap();
        let cfg_reordered = Config {
            auth_dir: dir.to_string_lossy().into(),
            claude_api_key: vec![plain, url_b, url_a],
            ..Default::default()
        };
        let restarted = Pool::default();
        restarted.reload(&cfg_reordered);
        assert_eq!(id_of(&restarted, "plain"), plain_id);
        assert_eq!(id_of(&restarted, "url-a"), a_id);
        assert_eq!(id_of(&restarted, "url-b"), b_id);
        assert!(restarted.get(&plain_id).unwrap().state.lock().disabled);
        assert!(!restarted.get(&a_id).unwrap().state.lock().disabled);
        assert!(restarted.get(&b_id).unwrap().state.lock().disabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// How the version on main read `.disabled-api-keys.state` (before per-copy IDs): a JSON
    /// array of IDs, anything else read as empty. Every copy of a key had the legacy ID.
    fn read_like_main(dir: &Path) -> BTreeSet<String> {
        let bytes = std::fs::read(dir.join(DISABLED_KEYS_FILE)).unwrap();
        serde_json::from_slice(&bytes).unwrap_or_else(|_| BTreeSet::new())
    }

    fn key_cfg(dir: &Path, keys: Vec<crate::config::KeyEntry>) -> Config {
        Config { auth_dir: dir.to_string_lossy().into(), claude_api_key: keys, ..Default::default() }
    }

    fn key_entry(key: &str, base: Option<&str>, label: &str) -> crate::config::KeyEntry {
        crate::config::KeyEntry {
            api_key: key.into(),
            base_url: base.map(String::from),
            label: Some(label.into()),
            ..Default::default()
        }
    }

    fn label_id(pool: &Pool, label: &str) -> String {
        pool.all().into_iter().find(|a| a.label == label).unwrap().id.clone()
    }

    fn is_off(pool: &Pool, label: &str) -> bool {
        pool.all().into_iter().find(|a| a.label == label).unwrap().state.lock().disabled
    }

    #[test]
    fn switched_off_keys_stay_off_for_the_version_before_after_a_rollback() {
        let dir = std::env::temp_dir().join(format!("fusebox-keys-rollback-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let solo = key_account_id("claude", "sk-solo");
        let dup = key_account_id("claude", "sk-dup");
        let cfg = key_cfg(
            &dir,
            vec![
                key_entry("sk-solo", None, "solo"),
                key_entry("sk-dup", None, "plain"),
                key_entry("sk-dup", Some("https://a.example"), "url-a"),
            ],
        );
        let pool = Pool::default();
        pool.reload(&cfg);
        pool.set_key_disabled(&solo, true).unwrap();
        pool.set_key_disabled(&label_id(&pool, "url-a"), true).unwrap();
        // The file stays a plain array that main reads: the solo key, and the copy under the
        // legacy ID main gave both copies, so neither serves after a rollback.
        let old = read_like_main(&dir);
        assert!(old.contains(&solo), "{old:?}");
        assert!(old.contains(&dup), "a disabled copy must stay off on main: {old:?}");
        // This version still reads each copy's own switch.
        let restarted = Pool::default();
        restarted.reload(&cfg);
        assert!(is_off(&restarted, "solo") && is_off(&restarted, "url-a"));
        assert!(!is_off(&restarted, "plain"), "only the copy that was switched off is off");

        // Back on main, someone switches the duplicated key on again: main wins.
        std::fs::write(dir.join(DISABLED_KEYS_FILE), serde_json::to_vec(&[&solo]).unwrap()).unwrap();
        let after_main = Pool::default();
        after_main.reload(&cfg);
        assert!(is_off(&after_main, "solo"));
        assert!(!is_off(&after_main, "plain") && !is_off(&after_main, "url-a"));
        // ... or switches it off: every copy is off, as it was on main.
        std::fs::write(dir.join(DISABLED_KEYS_FILE), serde_json::to_vec(&[&dup]).unwrap()).unwrap();
        let off_on_main = Pool::default();
        off_on_main.reload(&cfg);
        assert!(is_off(&off_on_main, "plain") && is_off(&off_on_main, "url-a"));
        assert!(!is_off(&off_on_main, "solo"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn duplicate_key_copies_keep_their_ids_and_switches_when_copies_come_and_go() {
        let dir = std::env::temp_dir().join(format!("fusebox-keys-stable-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = key_account_id("claude", "sk-dup");
        let url_a = key_entry("sk-dup", Some("https://a.example"), "url-a");
        let plain = key_entry("sk-dup", None, "plain");
        let url_b = key_entry("sk-dup", Some("https://b.example"), "url-b");
        let pool = Pool::default();
        pool.reload(&key_cfg(&dir, vec![url_a.clone()]));
        assert_eq!(label_id(&pool, "url-a"), legacy, "a key listed once keeps the ID it always had");
        pool.set_key_disabled(&legacy, true).unwrap();

        // Adding a plain copy takes neither the ID nor the switch of the one already there.
        pool.reload(&key_cfg(&dir, vec![url_a.clone(), plain.clone()]));
        assert_eq!(label_id(&pool, "url-a"), legacy);
        assert!(is_off(&pool, "url-a"));
        assert!(!is_off(&pool, "plain"));
        let plain_id = label_id(&pool, "plain");

        // Nor after a restart, with the copies the other way round and a third one added.
        let restarted = Pool::default();
        restarted.reload(&key_cfg(&dir, vec![url_b.clone(), plain.clone(), url_a.clone()]));
        assert_eq!(label_id(&restarted, "url-a"), legacy);
        assert_eq!(label_id(&restarted, "plain"), plain_id);
        assert!(is_off(&restarted, "url-a") && !is_off(&restarted, "plain") && !is_off(&restarted, "url-b"));
        let b_id = label_id(&restarted, "url-b");

        // Deleting the copy that held the legacy ID moves no other copy's ID.
        restarted.reload(&key_cfg(&dir, vec![url_b.clone(), plain.clone()]));
        assert_eq!(label_id(&restarted, "plain"), plain_id);
        assert_eq!(label_id(&restarted, "url-b"), b_id);
        assert!(!is_off(&restarted, "plain") && !is_off(&restarted, "url-b"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cooldowns_keep_longest_deadline_update_error_and_resolve_aliases() {
        use crate::config::{KeyEntry, ModelAlias};
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![KeyEntry {
                api_key: "sk-1".into(),
                models: vec![ModelAlias { name: "gpt-6.1-sol".into(), alias: Some("fast-sol".into()) }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        let now = Utc::now();
        let long = now + chrono::Duration::minutes(30);
        let short = now + chrono::Duration::minutes(2);

        // Refusal at 30m must not be shortened by a 2m cool, while the newer error is still recorded.
        acct.refuse(long, "low credit", 400, "empty");
        acct.cool(None, short, "401: token refresh failed");
        assert_eq!(acct.cooling_until("gpt-6.1-sol"), Some(long));
        assert_eq!(acct.refusal(), Some((400, "empty".into())));
        assert_eq!(acct.state.lock().last_error(now), Some("401: token refresh failed"));

        // Case-insensitive and alias-resolved model cooldowns keep the longer deadline and update the error.
        acct.state.lock().cooldowns.clear();
        acct.rate_limit("fast-sol", long, "429 initial");
        assert_eq!(acct.cooling_until("gpt-6.1-sol"), Some(long), "alias 429 must pause the resolved model");
        assert_eq!(acct.cooling_until("GPT-6.1-SOL"), Some(long));
        acct.rate_limit("gpt-6.1-sol", short, "429 newer detail");
        assert_eq!(acct.cooling_until("gpt-6.1-sol"), Some(long));
        assert_eq!(acct.state.lock().last_error(now), Some("429 newer detail"));

        // Shorter stall keeps the longer pause and still updates the account error.
        acct.stall("fast-sol", short, "stalled after 120s");
        assert_eq!(acct.cooling_until("gpt-6.1-sol"), Some(long));
        assert_eq!(acct.state.lock().last_error(now), Some("stalled after 120s"));

        // Shorter cool_quota keeps the longer quota pause and still records the newer message.
        let epoch = acct.quota_epoch();
        acct.cool_quota("fast-sol", long, "quota old", epoch);
        acct.cool_quota("gpt-6.1-sol", short, "quota newer", epoch);
        assert_eq!(acct.exhausted_until("gpt-6.1-sol"), Some(long));
        assert_eq!(acct.state.lock().last_error(now), Some("quota newer"));

        // Exhausted quota window longer than a short "*" cooldown wins in pauses().
        acct.state.lock().cooldowns.clear();
        acct.state.lock().quota_cooldowns.clear();
        acct.cool(None, short, "brief");
        acct.state.lock().quota.set(
            vec![crate::quota::Window { name: "5h".into(), used: 100.0, resets_at: Some(long), model: None }],
            None,
        );
        let pauses = acct.state.lock().pauses(now);
        assert_eq!(pauses.get("*"), Some(&(long, "quota")));

        // Google hold banner must not be overwritten by pause_error and returns on settle_quota_error.
        acct.hold_for_google(test_google_hold());
        let hold_err = acct.state.lock().last_error(now).unwrap().to_string();
        acct.rate_limit("gpt-6.1-sol", long, "429");
        assert_eq!(acct.state.lock().last_error(now), Some(hold_err.as_str()));
    }

    #[test]
    fn least_used_resolves_alias_and_knows_ignores_watch_only_accounts() {
        use crate::config::KeyEntry;
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("fusebox-acct-lu-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cid = uuid::Uuid::new_v4().to_string();
        std::fs::write(
            dir.join("watch.json"),
            json!({"type":"antigravity","email":"w@example.com","quota_collector":cid}).to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("real.json"),
            json!({"type":"antigravity","email":"r@example.com","access_token":"tok"}).to_string(),
        )
        .unwrap();
        let cfg = Config {
            auth_dir: dir.to_string_lossy().into(),
            routing: Routing::LeastUsed,
            claude_api_key: vec![
                KeyEntry {
                    api_key: "sk-a".into(),
                    label: Some("a".into()),
                    models: vec![crate::config::ModelAlias {
                        name: "claude-opus-5-5".into(),
                        alias: Some("coding".into()),
                    }],
                    ..Default::default()
                },
                KeyEntry {
                    api_key: "sk-b".into(),
                    label: Some("b".into()),
                    models: vec![crate::config::ModelAlias {
                        name: "claude-opus-5-5".into(),
                        alias: Some("coding".into()),
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let a = pool.all().into_iter().find(|x| x.label == "a").unwrap();
        let b = pool.all().into_iter().find(|x| x.label == "b").unwrap();
        let future = Utc::now() + chrono::Duration::hours(2);
        a.state.lock().quota.set(
            vec![crate::quota::Window {
                name: "week opus".into(),
                used: 90.0,
                resets_at: Some(future),
                model: Some("opus".into()),
            }],
            None,
        );
        b.state.lock().quota.set(
            vec![crate::quota::Window {
                name: "week opus".into(),
                used: 10.0,
                resets_at: Some(future),
                model: Some("opus".into()),
            }],
            None,
        );
        let Pick::Ok(picked, _) = pool.pick("coding", &[], &cfg, None, None, &HashMap::new()) else { panic!() };
        assert_eq!(picked.id, b.id, "LeastUsed must check resolved upstream model's scoped window");
        let order = pool.route_order("coding", &cfg, None, &HashMap::new());
        assert_eq!(order[0].account, b.id);

        // Watch-only Antigravity account must not block Pool::knows when all real accounts discovered the model.
        let real = pool.all().into_iter().find(|x| x.provider == Provider::Antigravity && x.watch.is_none()).unwrap();
        *real.discovered.write() = vec!["gemini-9-pro".into()];
        assert!(pool.knows(Provider::Antigravity, "gemini-9-pro"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_clears_holds_on_external_token_update_and_clears_routing_state_on_watch_transition() {
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("fusebox-reload-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ag.json");
        std::fs::write(
            &path,
            json!({"type":"antigravity","email":"u@example.com","access_token":"t1","refresh_token":"r1"}).to_string(),
        )
        .unwrap();
        let cfg = Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
        let pool = Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        acct.state.lock().refresh_hold = Some(RefreshHold::new("r1", "invalid_grant".into()));
        acct.state.lock().set_error("refresh token revoked; sign in again");
        // External CLI writes a fresh refresh token for the same account.
        std::fs::write(
            &path,
            json!({"type":"antigravity","email":"u@example.com","access_token":"t2","refresh_token":"r2"}).to_string(),
        )
        .unwrap();
        pool.reload(&cfg);
        let acct = pool.all().remove(0);
        assert!(acct.state.lock().refresh_hold.is_none());
        assert!(acct.state.lock().last_error(Utc::now()).is_none());

        // Switching to watch-only clears cooldowns and google_hold.
        acct.rate_limit("gemini-3-pro", Utc::now() + chrono::Duration::minutes(10), "429");
        acct.hold_for_google(test_google_hold());
        let cid = uuid::Uuid::new_v4().to_string();
        set_file_watch(&path, Some(&cid)).unwrap();
        pool.reload(&cfg);
        let watched = pool.all().remove(0);
        assert!(watched.watch.is_some());
        assert!(watched.state.lock().cooldowns.is_empty());
        assert!(watched.google_hold().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
