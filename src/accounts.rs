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
    // Cognition
    "swe-2-1",
    "swe-2-1-lightning",
    "swe-2-1-priority",
    "swe-2",
    "swe-2-lightning",
    "swe-2-flash",
    "swe-2-flash-lightning",
    "swe-1-7",
    "swe-1-6",
    // Anthropic
    "claude-fable-5-2",
    "claude-fable-5-1",
    "claude-5-fable",
    "claude-opus-5-6",
    "claude-opus-5-5",
    "claude-sonnet-5-6",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-opus-5",
    "claude-sonnet-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-opus-4-6",
    "claude-opus-4-6-1m",
    "claude-sonnet-4-6",
    "claude-sonnet-4-6-1m",
    // OpenAI
    "gpt-6-3-astra",
    "gpt-6-2-astra",
    "gpt-6-astra",
    "gpt-6-2-sol",
    "gpt-6-1-sol",
    "gpt-6-1-terra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5-6-sol",
    "gpt-5-6-terra",
    "gpt-5-6-luna",
    "gpt-5-5",
    "gpt-5-4",
    "gpt-5-4-mini",
    // Google
    "gemini-helium",
    "gemini-4-neon",
    "gemini-4-hydrogen",
    "gemini-4-carbon",
    "gemini-4-argon",
    "gemini-3-8-flash",
    "gemini-3-7-flash",
    "gemini-3-6-flash",
    "gemini-3-5-flash",
    // xAI
    "grok-4-7",
    "grok-4-6",
    // Moonshot
    "kimi-k3-1-pro",
    "kimi-k3",
    "kimi-k2-7",
    "kimi-k2-6",
    // Zhipu
    "glm-5-3",
    "glm-5-3-flash",
    "glm-5-2",
    "glm-5-2-1m",
    // DeepSeek
    "deepseek-v4-pro",
    "deepseek-v4-flash",
    "deepseek-v4-1-flash-1214",
    "deepseek-v4-1-flash-1017",
    // Nvidia
    "nemotron-3-5-super",
    "nemotron-3-5-lightning",
    "nemotron-3-ultra",
    // Meta / Devin
    "muse-wonder-1-0",
    "ergo-1-0",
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
            let known = |list: &[&str], name: &str| list.iter().any(|m| m.eq_ignore_ascii_case(name));
            let is_aggregator_model = |name: &str| {
                (known(ANTIGRAVITY_MODELS, name) || known(ANTIGRAVITY_RETIRED, name) || known(DEVIN_MODELS, name))
                    && !known(self.builtin_models(), name)
            };
            if is_aggregator_model(model) {
                return true;
            }
            // Anthropic uses hyphenated Claude IDs (never dotted `4.6` or `-1m` suffixes);
            // dotted spellings of aggregator-only Claude names (e.g. `claude-opus-4.6-1m`)
            // must stay off Provider::Claude too.
            if self == Provider::Claude {
                let lower = model.to_ascii_lowercase();
                let h = hyphen_versions(&lower);
                if crate::antigravity::claude_5_6_variant(&lower) || (h != lower && is_aggregator_model(&h)) {
                    return true;
                }
            }
            false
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
                crate::formats::claude::OPUS_5_6,
                "claude-opus-5-5",
                crate::formats::claude::SONNET_5_6,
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
                "gpt-6.3-astra",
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
                "gpt-image-2.5",
                "gpt-image-2.5-flare",
                "gpt-image-2.5-sunburst",
                "gpt-image-2.6",
                "gpt-image-2.6-flare",
                "gpt-image-2.6-sunburst",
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
                "gemini-nano-banana-3",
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
                "gemini-nano-banana-3",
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
                "muse-ember-1.1",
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
            Self::OAuth(o) => {
                if let Some(collector) = o.field(WATCH_FIELD) {
                    let key = crate::usage::t3::canonical_watch_key(o.field(WATCH_ACCOUNT_FIELD));
                    let watch_owner = format!("{collector}:{key}");
                    let bytes = serde_json::to_vec(&(provider, "watch", watch_owner, o.base_url.as_deref())).unwrap();
                    return hex::encode(Sha256::digest(bytes));
                }
                ("oauth", o.account_id.as_deref().or(o.email.as_deref()), o.base_url.as_deref())
            }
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
    /// The pause this error describes. A stall may stay visible after its deadline.
    pause: Option<ErrorPause>,
    /// Its place in the account's order (`AccountState::order`): that of the attempt that
    /// failed, so an older attempt can neither clear nor replace it.
    order: u64,
}

#[derive(Debug, Clone)]
struct ErrorPause {
    deadline: DateTime<Utc>,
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
    /// Anthropic Trust & Safety account hold / restriction: hold out of rotation at once
    /// without waiting for the access token to expire, and avoid misleading "sign in again" wording.
    pub account_on_hold: bool,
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
        Self {
            refresh: token_digest(refresh_token),
            access_refused: None,
            account_on_hold: false,
            reason,
            error_id: None,
            out_reported: false,
        }
    }

    pub fn new_account_on_hold(refresh_token: &str, access_token: &str, reason: String) -> Self {
        Self {
            refresh: token_digest(refresh_token),
            access_refused: (!access_token.is_empty()).then(|| token_digest(access_token)),
            account_on_hold: true,
            reason,
            error_id: None,
            out_reported: true,
        }
    }

    /// The hold is for this credential's refresh token; any other token lifts it.
    pub fn applies(&self, o: &OAuth) -> bool {
        self.refresh == token_digest(&o.refresh_token)
    }

    /// The access token can't serve either: restricted account hold, missing, expired or refused.
    pub fn out(&self, o: &OAuth, now: DateTime<Utc>) -> bool {
        self.account_on_hold
            || o.access_token.is_empty()
            || o.expires_at.is_some_and(|t| t <= now)
            || self.access_refused == Some(token_digest(&o.access_token))
    }

    /// The account error. "sign in again" is what the dashboard, notifications and the
    /// app read as an expired sign-in; `account_on_hold` keeps a distinct restriction message.
    pub fn error_text(&self) -> String {
        if self.account_on_hold {
            format!(
                "refresh failed: Claude account is on hold ({}); check claude.ai and reconnect once cleared",
                self.reason
            )
        } else {
            format!("refresh failed: {}; sign in again", self.reason)
        }
    }

    /// The error returned by `refresh_gate` when the account is out of rotation.
    pub fn gate_message(&self) -> String {
        if self.account_on_hold {
            format!("Claude account is on hold ({}); check claude.ai and reconnect once cleared", self.reason)
        } else {
            format!("{}; sign in again", self.reason)
        }
    }

    /// What `.cooldowns.state` keeps of it: digests, never tokens.
    fn saved(&self) -> SavedHold {
        SavedHold {
            refresh: hex::encode(self.refresh),
            access_refused: self.access_refused.map(hex::encode),
            account_on_hold: self.account_on_hold,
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
            account_on_hold: saved.account_on_hold,
            reason: saved.reason.clone(),
            error_id: None,
            out_reported: saved.account_on_hold,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    account_on_hold: bool,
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

/// Captured once per upstream attempt. Polls supersede readings, but only a reset, a
/// different credential or a recovery ([`PauseMark`]) supersedes an explicit refusal.
#[derive(Clone, Copy, Default)]
pub struct AttemptEpoch {
    pub quota: u64,
    reset: u64,
    /// When it was sent, in the account's order (`AccountState::order`).
    order: u64,
}

/// Which attempts a model's latest pause outdates. Answers to requests sent together
/// arrive in any order, so one sent before a pause can bring its own refusal after the
/// pause has ended and the model serves again.
#[derive(Debug, Clone, Copy, Default)]
struct PauseMark {
    /// The last attempt sent before the pause ended.
    sent: u64,
    /// The same, once an attempt sent after the pause succeeded: refusals of attempts up
    /// to this one are old news.
    recovered: Option<u64>,
}

/// Puts a wait on `key`, unless a longer one already runs there: that one stays and is returned.
fn keep_longest(pauses: &mut HashMap<String, DateTime<Utc>>, key: &str, until: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let running = pauses.get(key).copied().filter(|t| *t > until && *t > Utc::now());
    if running.is_none() {
        pauses.insert(key.to_string(), until);
    }
    running
}

#[derive(Debug, Default)]
pub struct AccountState {
    pub latency: HashMap<(String, crate::latency::Context), crate::latency::Sample>,
    /// Shared across account reloads so in-flight requests remain counted.
    pub active_requests: Arc<AtomicUsize>,
    /// Slots for `max-concurrent-per-account`; shared across reloads like `active_requests`,
    /// so a changed limit applies to the requests already running.
    pub concurrency: Arc<ConcurrencyGate>,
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
    /// Counts this account's attempts and errors, in the order they came. It never falls.
    order: u64,
    /// For each paused model ("*" = whole account), which attempts its pause outdates.
    pause_marks: HashMap<String, PauseMark>,
    pub quota_epoch: u64,
    pub reset_epoch: u64,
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
    /// `order` at the last strike: attempts sent before it neither add one nor clear it.
    struck: u64,
    /// A refresh token the token endpoint refused for good.
    pub refresh_hold: Option<RefreshHold>,
    /// Sign in with ChatGPT's own renewal state, kept apart from `refresh_hold` so either
    /// grant's trouble leaves the other serving (see [`crate::siwc`]).
    pub siwc: crate::siwc::State,
    /// Rises whenever the Sign in with ChatGPT grant or its switch changes in memory (a
    /// renewal, bind, unbind, switch or reload), and never falls: an upstream socket
    /// opened on an older grant is not reused.
    pub siwc_generation: u64,
    /// Google holds this Antigravity account out (suspended, or to be verified).
    pub google_hold: Option<crate::antigravity::Hold>,
    /// A watch-only account's latest reading from its collector (see [`crate::watch`]).
    pub watch: Option<crate::watch::View>,
    /// When a newly issued short-lived token is worth renewing again.
    pub(crate) refresh_delay: Option<crate::oauth::RefreshDelay>,
    /// After `invalid_client`, no refresh before this time; and how many came in a row.
    pub refresh_backoff: Option<(DateTime<Utc>, u32)>,
    /// The access token (SHA-256) whose missing refresh token was already reported.
    pub no_refresh_reported: Option<[u8; 32]>,
    /// Reading a Claude sign-in's account uuid from its profile: not again before this,
    /// and how many reads failed in a row (`oauth::backfill_claude_account_uuid`).
    pub account_uuid_backoff: Option<(std::time::Instant, u32)>,
    pub account_uuid_in_flight: bool,
    last_error: Option<AccountError>,
    pub last_used: Option<DateTime<Utc>>,
    pub counters: Counters,
    /// Subscription usage windows (Claude, ChatGPT).
    pub quota: crate::quota::Quota,
    /// Which clients and sessions used those windows.
    pub attribution: crate::attribution::Attribution,
}

impl AccountState {
    pub fn end_pause(&mut self) {
        self.quota_epoch += 1;
        self.reset_epoch += 1;
        self.cooldowns.clear();
        self.quota_cooldowns.clear();
        self.pause_marks.clear();
        self.limit_pauses.clear();
        self.limit_claims.clear();
        self.stall_pauses.clear();
        self.refusal = None;
        self.strikes = 0;
        self.clear_error();
    }

    /// Invalidate subscription-specific observations while keeping lifetime
    /// counters and in-flight accounting attached to this configured slot.
    pub(crate) fn update_identity(&mut self, identity: String) -> bool {
        if self.credential_identity == identity {
            return false;
        }
        self.quota_epoch += 1;
        self.reset_epoch += 1;
        self.identity_epoch += 1;
        self.credential_identity = identity;
        self.quota_refreshing = false;
        self.quota = Default::default();
        self.latency.clear();
        self.cooldowns.clear();
        self.quota_cooldowns.clear();
        self.pause_marks.clear();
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
        self.siwc = Default::default();
        self.siwc_generation += 1;
        self.google_hold = None;
        self.watch = None;
        self.refresh_delay = None;
        self.refresh_backoff = None;
        self.account_uuid_backoff = None;
        self.account_uuid_in_flight = false;
        self.no_refresh_reported = None;
        self.clear_error();
        true
    }

    /// The same sign-in, now also known by its provider account id where only its email
    /// named it: its identity moves, but nothing learned about the account is dropped.
    /// Prepared requests still change (`identity_epoch`): they carry the id.
    pub(crate) fn rebind_identity(&mut self, identity: String) {
        if self.credential_identity != identity {
            self.credential_identity = identity;
            self.identity_epoch += 1;
            self.account_uuid_backoff = None;
            self.account_uuid_in_flight = false;
        }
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
    /// While Google or Anthropic (`account_on_hold`) holds the account out, that hold is
    /// the error shown: what to do matters more than a passing failure.
    pub fn set_error(&mut self, message: impl Into<String>) {
        self.order += 1;
        self.show_error(self.order, message.into(), None, None);
    }

    /// A recent upstream failure, without requiring another inference to clear it.
    #[cfg(test)]
    pub fn set_temporary_error(&mut self, message: impl Into<String>, until: DateTime<Utc>) {
        self.order += 1;
        self.show_error(self.order, message.into(), Some(until), None);
    }

    fn show_error(&mut self, order: u64, message: String, until: Option<DateTime<Utc>>, pause: Option<ErrorPause>) {
        if self.google_hold.is_some() || self.refresh_hold.as_ref().is_some_and(|h| h.account_on_hold) {
            return;
        }
        self.last_error = Some(AccountError { id: uuid::Uuid::new_v4().to_string(), message, until, pause, order });
    }

    /// Shows a failed attempt's error, unless a newer attempt's error is current. That one
    /// makes way only for a longer pause covering the same model, including an account-wide pause.
    fn show_failure(
        &mut self,
        epoch: AttemptEpoch,
        message: String,
        until: Option<DateTime<Utc>>,
        pause: Option<ErrorPause>,
    ) {
        let now = Utc::now();
        let current = self.last_error.as_ref().filter(|e| e.until.is_none_or(|t| t > now));
        if let Some(newer) = current.filter(|e| e.order > epoch.order) {
            let prolonged = newer.pause.as_ref().zip(pause.as_ref()).is_some_and(|(previous, next)| {
                next.deadline > previous.deadline
                    && (previous.model == next.model || previous.model == "*" || next.model == "*")
            });
            if !prolonged {
                return;
            }
        }
        self.show_error(epoch.order, message, until, pause);
    }

    /// Quota readings can clear a quota pause early, so keep the two kinds
    /// independently. Only the longest active wait supplies the displayed error.
    fn show_pause(&mut self, epoch: AttemptEpoch, key: &str, until: DateTime<Utc>, message: &str, limit: Option<bool>) {
        let now = Utc::now();
        let longest = [key, "*"]
            .into_iter()
            .flat_map(|k| [self.cooldowns.get(k), self.quota_cooldowns.get(k)])
            .flatten()
            .copied()
            .filter(|t| *t > now)
            .max()
            .unwrap_or(until);
        if longest > until && self.last_error(now).is_some() {
            return;
        }
        // If that error was dismissed, an unrelated new refusal can only
        // explain its own pause. In particular a 15s burst limit cannot borrow
        // a weekly quota deadline, which a later quota reading could clear.
        let quota = limit == Some(true);
        let matching = if quota { &self.quota_cooldowns } else { &self.cooldowns };
        let deadline = matching.get(key).copied().unwrap_or(until);
        let pause = ErrorPause { deadline, quota, model: key.to_string() };
        self.show_failure(epoch, message.to_string(), limit.map(|_| deadline), Some(pause));
    }

    /// Notes that `key` is paused now: every attempt sent so far was sent before it ends.
    fn mark_pause(&mut self, key: &str) {
        let order = self.order;
        self.pause_marks.entry(key.to_string()).or_default().sent = order;
    }

    /// Pauses `key`, for whatever is not spent quota. Returns the longer wait that already
    /// ran there, which then stays in force with its kind.
    fn pause(&mut self, key: &str, until: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.mark_pause(key);
        let kept = keep_longest(&mut self.cooldowns, key, until);
        if kept.is_none() {
            self.limit_pauses.remove(key);
            self.stall_pauses.remove(key);
        }
        kept
    }

    /// Pauses `key` for spent quota, as [`Self::pause`] does for the rest.
    fn pause_quota(&mut self, key: &str, until: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.mark_pause(key);
        keep_longest(&mut self.quota_cooldowns, key, until)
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
        self.order += 1;
        self.last_error =
            Some(AccountError { id: id.clone(), message: text, until: None, pause: None, order: self.order });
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

    /// Ends a spent-quota error early once nothing keeps that model paused for quota,
    /// as when a usage reading or a banked reset shows the allowance is back.
    pub fn settle_quota_error(&mut self, now: DateTime<Utc>) {
        let Some(p) = self.last_error.as_ref().and_then(|e| e.pause.as_ref()).filter(|p| p.quota) else { return };
        let paused = [p.model.as_str(), "*"].iter().any(|m| self.quota_cooldowns.get(*m).is_some_and(|t| *t > now));
        let spent = self.quota.exhausted(if p.model == "*" { "" } else { &p.model });
        if !paused && !spent {
            self.last_error = None;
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
            && !pauses.contains_key("*")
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

/// The requests in flight on one account, over HTTP and WebSocket, for
/// `max-concurrent-per-account`. Every request takes a slot, limited or not, so a limit
/// set later counts the requests already running.
#[derive(Default)]
pub struct ConcurrencyGate {
    active: AtomicUsize,
    freed: tokio::sync::Notify,
}

impl std::fmt::Debug for ConcurrencyGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConcurrencyGate").field("active", &self.active()).finish()
    }
}

impl ConcurrencyGate {
    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    /// A slot now, if fewer than `limit` are taken (0 is unlimited).
    pub fn try_acquire(self: &Arc<Self>, limit: usize) -> Option<ConcurrencyPermit> {
        let mut current = self.active.load(Ordering::Acquire);
        loop {
            if limit > 0 && current >= limit {
                return None;
            }
            match self.active.compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(ConcurrencyPermit(self.clone())),
                Err(now) => current = now,
            }
        }
    }

    /// A slot as soon as one is free, or `None` after `wait`. Dropping the future (the
    /// client left) gives up its place without taking a slot.
    pub async fn acquire(self: &Arc<Self>, limit: usize, wait: std::time::Duration) -> Option<ConcurrencyPermit> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            // Registered before the check, so a slot freed in between still wakes it.
            freed.as_mut().enable();
            if let Some(permit) = self.try_acquire(limit) {
                return Some(permit);
            }
            if tokio::time::timeout_at(deadline, freed).await.is_err() {
                return self.try_acquire(limit);
            }
        }
    }
}

/// One request's slot on an account, given back when dropped: when the request ends,
/// fails, is cancelled or its stream is dropped.
pub struct ConcurrencyPermit(Arc<ConcurrencyGate>);

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
        self.0.freed.notify_waiters();
    }
}

/// Only aggregate counts of these states may appear on public health checks.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Availability {
    Ready,
    Disabled,
    SignIn,
    Paused,
    NoModels,
    WatchOnly,
}

#[derive(PartialEq)]
enum PauseKind {
    Limit,
    Stall,
    Other,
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
    /// Optional per-instance account key within the watch collector (`quota_account`, e.g.
    /// `"antigravity_<uuid>"` from T3 Code). `None` and `"antigravity"` denote the default instance.
    pub watch_account: Option<String>,
    /// Requests it may have in flight at once (the file's `max_concurrent`, a key's
    /// `max-concurrent`), instead of `max-concurrent-per-account`; 0 is unlimited.
    pub max_concurrent: Option<usize>,
}

/// `gemini-3-8-flash` -> `gemini-3.8-flash`, `gpt-6-1-sol` -> `gpt-6.1-sol`,
/// `kimi-k3-1-pro` -> `kimi-k3.1-pro` (single digits joined by a hyphen are a version number).
fn dot_versions(m: &str) -> String {
    let b = m.as_bytes();
    let mut out = String::with_capacity(m.len());
    for (i, c) in m.char_indices() {
        let digit = |j: usize| b.get(j).is_some_and(|c| c.is_ascii_digit());
        let major_ok = i > 0
            && digit(i - 1)
            && !digit(i.wrapping_sub(2))
            && (i < 2 || b[i - 2] == b'-' || (i >= 3 && b[i - 3] == b'-' && b[i - 2].is_ascii_alphabetic()));
        let minor_ok = digit(i + 1) && b.get(i + 2).is_none_or(|c| *c == b'-');
        // Only between two single digits, so dates (20251001) and `1m` suffixes are left alone.
        if c == '-' && major_ok && minor_ok {
            out.push('.');
        } else {
            out.push(c);
        }
    }
    out
}

/// Inverse of [`dot_versions`]: `gpt-5.5` -> `gpt-5-5`, `kimi-k3.1-pro` -> `kimi-k3-1-pro`.
fn hyphen_versions(m: &str) -> String {
    let b = m.as_bytes();
    let mut out = String::with_capacity(m.len());
    for (i, c) in m.char_indices() {
        let digit = |j: usize| b.get(j).is_some_and(|c| c.is_ascii_digit());
        let major_ok = i > 0
            && digit(i - 1)
            && !digit(i.wrapping_sub(2))
            && (i < 2 || b[i - 2] == b'-' || (i >= 3 && b[i - 3] == b'-' && b[i - 2].is_ascii_alphabetic()));
        let minor_ok = digit(i + 1) && b.get(i + 2).is_none_or(|c| *c == b'-');
        if c == '.' && major_ok && minor_ok {
            out.push('-');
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

    /// Requests it may have in flight at once; 0 is unlimited.
    pub fn concurrency_limit(&self, cfg: &Config) -> usize {
        self.max_concurrent.unwrap_or(cfg.max_concurrent_per_account)
    }

    /// Its slots for in-flight requests.
    pub fn concurrency(&self) -> Arc<ConcurrencyGate> {
        self.state.lock().concurrency.clone()
    }

    /// Every slot is taken: another request would wait for one.
    pub fn at_capacity(&self, cfg: &Config) -> bool {
        let limit = self.concurrency_limit(cfg);
        limit > 0 && self.state.lock().concurrency.active() >= limit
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

    /// The models it serves, by the names its provider knows.
    pub fn upstream_models(&self) -> Vec<String> {
        self.public_models().iter().filter_map(|m| self.resolve(m)).collect()
    }

    fn matches_cooldown_key(&self, key: &str, model: &str) -> bool {
        key == "*"
            || key == model
            || (self.provider == Provider::Devin
                && key != "*"
                && model != "*"
                && hyphen_versions(&key.to_ascii_lowercase()) == hyphen_versions(&model.to_ascii_lowercase()))
    }

    fn cooling_until_locked(
        &self,
        st: &AccountState,
        now: DateTime<Utc>,
        model: &str,
        quota_model: &str,
    ) -> Option<DateTime<Utc>> {
        if st.quota_refreshing {
            // A quota reset cannot end a permission block or a stall. Keep
            // longer independent waits when comparing accounts in the pool.
            let check = now + chrono::Duration::seconds(30);
            return Some(self.non_limit_pause(st, model, now).map_or(check, |(until, _)| until.max(check)));
        }
        // A used-up quota window counts as a cooldown, so we don't wait for the 429.
        let spent = st
            .quota
            .exhausted_until(quota_model)
            .or_else(|| st.quota.exhausted(quota_model).then(|| now + chrono::Duration::minutes(5)));
        let family_cooldown = (self.provider == Provider::Antigravity && self.watch.is_none())
            .then(|| {
                st.quota_cooldowns
                    .iter()
                    .filter(|(k, t)| **t > now && crate::antigravity::same_quota_family(quota_model, k))
                    .map(|(_, t)| *t)
                    .max()
            })
            .flatten();
        let matching = |map: &HashMap<String, DateTime<Utc>>| {
            map.iter().filter(|(k, t)| **t > now && self.matches_cooldown_key(k, model)).map(|(_, t)| *t).max()
        };
        [matching(&st.cooldowns), matching(&st.quota_cooldowns), spent, family_cooldown]
            .into_iter()
            .flatten()
            .filter(|t| *t > now)
            .max()
    }

    pub fn cooling_until(&self, model: &str) -> Option<DateTime<Utc>> {
        let quota_model = self.resolve(model).unwrap_or_else(|| model.to_string());
        let st = self.state.lock();
        self.cooling_until_locked(&st, Utc::now(), model, &quota_model)
    }

    /// Local availability, before pool-wide holds. Resolve outside the state
    /// lock, in the same order as cooling_until, and stop at the first usable model.
    pub(crate) fn availability(&self) -> Availability {
        if self.watch.is_some() {
            return Availability::WatchOnly;
        }
        let now = Utc::now();
        {
            let st = self.state.lock();
            if st.disabled {
                return Availability::Disabled;
            }
            if self.held_out_locked(&st, now) {
                return Availability::SignIn;
            }
            if st.pauses(now).contains_key("*") {
                return Availability::Paused;
            }
        }
        let mut reason = Availability::NoModels;
        for model in self.public_models() {
            let Some(upstream) = self.resolve(&model) else { continue };
            if self.cooling_until_locked(&self.state.lock(), now, &model, &upstream).is_none() {
                return Availability::Ready;
            }
            reason = Availability::Paused;
        }
        reason
    }

    pub fn exhausted_until(&self, model: &str) -> Option<DateTime<Utc>> {
        let quota_model = self.resolve(model).unwrap_or_else(|| model.to_string());
        let st = self.state.lock();
        let now = Utc::now();
        let spent = st
            .quota
            .exhausted_until(&quota_model)
            .or_else(|| st.quota.exhausted(&quota_model).then(|| now + chrono::Duration::minutes(5)));
        let family_cooldown = (self.provider == Provider::Antigravity && self.watch.is_none())
            .then(|| {
                st.quota_cooldowns
                    .iter()
                    .filter(|(k, t)| **t > now && crate::antigravity::same_quota_family(&quota_model, k))
                    .map(|(_, t)| *t)
                    .max()
            })
            .flatten();
        let quota_match = st
            .quota_cooldowns
            .iter()
            .filter(|(k, t)| **t > now && self.matches_cooldown_key(k, model))
            .map(|(_, t)| *t)
            .max();
        [quota_match, spent, family_cooldown].into_iter().flatten().filter(|t| *t > now).max()
    }

    /// Remembers the limit Anthropic named, and its reset, when it refused `model` and that
    /// paused it until `until`.
    pub fn name_limit_for(
        &self,
        epoch: AttemptEpoch,
        model: &str,
        until: DateTime<Utc>,
        claim: &'static str,
        resets: DateTime<Utc>,
    ) {
        let Some(mut st) = self.quota_attempt_state(epoch, model) else { return };
        let now = Utc::now();
        st.limit_claims.retain(|_, named| named.until > now);
        // The limit behind a longer pause still running is the one to tell of, and of two
        // behind the same pause the one that resets last.
        let running = |t: DateTime<Utc>| [&st.cooldowns, &st.quota_cooldowns].iter().any(|m| m.get(model) == Some(&t));
        if st
            .limit_claims
            .get(model)
            .is_some_and(|named| (named.until, named.resets) > (until, resets) && running(named.until))
        {
            return;
        }
        st.limit_claims.insert(model.to_string(), LimitClaim { until, claim, resets });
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
        let named = self.state.lock().limit_claims.get(model).copied().filter(|named| named.until == until);
        if let Some(named) = named {
            return Some((named.claim, named.resets.max(until)));
        }
        self.exhausted_until(model).filter(|spent| *spent >= until)?;
        let quota_model = self.resolve(model).unwrap_or_else(|| model.to_string());
        self.state.lock().quota.spent_window(&quota_model).filter(|(_, resets)| *resets >= until)
    }

    #[cfg(test)]
    pub fn exhaust(&self, model: &str, until: DateTime<Utc>, reason: &str) {
        self.exhaust_for(self.attempt_epoch(), model, until, reason);
    }

    #[cfg(test)]
    pub fn record_ok(&self) {
        self.record_ok_for(self.attempt_epoch(), "*");
    }

    #[cfg(test)]
    pub fn name_limit(&self, model: &str, until: DateTime<Utc>, claim: &'static str, resets: DateTime<Utc>) {
        self.name_limit_for(self.attempt_epoch(), model, until, claim, resets);
    }

    #[cfg(test)]
    pub fn rate_limit(&self, model: &str, until: DateTime<Utc>, reason: &str) {
        self.rate_limit_for(self.attempt_epoch(), model, until, reason);
    }

    #[cfg(test)]
    pub fn stall(&self, model: &str, until: DateTime<Utc>, reason: &str) {
        self.stall_for(self.attempt_epoch(), model, until, reason);
    }

    #[cfg(test)]
    pub fn refuse(&self, until: DateTime<Utc>, reason: &str, status: u16, message: &str) {
        self.refuse_for(self.attempt_epoch(), until, reason, status, message);
    }

    pub fn attempt_epoch(&self) -> AttemptEpoch {
        let now = Utc::now();
        let mut st = self.state.lock();
        let st = &mut *st;
        st.order += 1;
        // Sent into a running pause (after waiting for a slot, say): before it ended, too.
        for (key, mark) in &mut st.pause_marks {
            if [&st.cooldowns, &st.quota_cooldowns].iter().any(|m| m.get(key).is_some_and(|t| *t > now)) {
                mark.sent = st.order;
            }
        }
        AttemptEpoch { quota: st.quota_epoch, reset: st.reset_epoch, order: st.order }
    }

    /// Check and write under the same lock as the reset. This does not gate
    /// usage accounting or credential rejection, both of which must still run.
    fn attempt_state(&self, epoch: AttemptEpoch) -> Option<parking_lot::MutexGuard<'_, AccountState>> {
        let st = self.state.lock();
        (st.reset_epoch == epoch.reset).then_some(st)
    }

    /// A late failure still belongs in the request log, but cannot
    /// replace the error of a newer attempt after a reset.
    pub fn attempt_error(&self, epoch: AttemptEpoch, message: impl Into<String>, until: Option<DateTime<Utc>>) {
        let Some(mut st) = self.attempt_state(epoch) else { return };
        st.show_failure(epoch, message.into(), until, None);
    }

    /// Whether the attempt was sent before a pause on `key` that has ended, with an attempt
    /// sent since then served: its own refusal says nothing about the account now. Without
    /// that success nothing shows the account is back, and a refusal still counts.
    fn outdated(&self, st: &AccountState, epoch: AttemptEpoch, key: &str) -> bool {
        st.pause_marks.iter().any(|(paused, mark)| {
            mark.recovered.is_some_and(|sent| epoch.order <= sent)
                && (paused == key || (paused != "*" && self.matches_cooldown_key(paused, key)))
        })
    }

    /// [`Self::attempt_state`] for an attempt that may still pause `key`.
    fn pausing_attempt_state(
        &self,
        epoch: AttemptEpoch,
        key: &str,
    ) -> Option<parking_lot::MutexGuard<'_, AccountState>> {
        self.attempt_state(epoch).filter(|st| !self.outdated(st, epoch, key) && !self.account_on_hold_locked(st))
    }

    /// During a banked claim, an attempt already waiting for a slot can
    /// start. Its quota is uncertain, but unrelated refusals still count.
    fn quota_attempt_state(
        &self,
        epoch: AttemptEpoch,
        model: &str,
    ) -> Option<parking_lot::MutexGuard<'_, AccountState>> {
        self.pausing_attempt_state(epoch, model).filter(|st| !st.quota_refreshing)
    }

    /// Counts a refusal that named no wait, and returns how many came in a row. Requests
    /// already under way at the last one failed along with it: a burst counts once.
    pub fn strike(&self, epoch: AttemptEpoch, model: &str) -> Option<u32> {
        let mut st = self.pausing_attempt_state(epoch, model)?;
        if st.strikes == 0 || epoch.order > st.struck {
            st.strikes = st.strikes.saturating_add(1);
            st.struck = st.order;
        }
        Some(st.strikes)
    }

    /// Pauses a model for spent quota. As with every pause here, a longer one already
    /// running on it stays.
    pub fn exhaust_for(&self, epoch: AttemptEpoch, model: &str, until: DateTime<Utc>, reason: &str) {
        let Some(mut st) = self.quota_attempt_state(epoch, model) else { return };
        st.pause_quota(model, until);
        st.show_pause(epoch, model, until, reason, Some(true));
    }

    /// Cools `model` and every sibling model sharing its Antigravity quota family on this
    /// direct-proxy account (`gemini-*argon*`, `gemini-*carbon*`, other `gemini-*`, or `3p-*`
    /// Claude/GPT). Falls back to cooling only `model` when no family applies.
    pub fn exhaust_antigravity_family(&self, epoch: AttemptEpoch, model: &str, until: DateTime<Utc>, reason: &str) {
        if self.provider != Provider::Antigravity
            || self.watch.is_some()
            || crate::antigravity::quota_family(model).is_none()
        {
            self.exhaust_for(epoch, model, until, reason);
            return;
        }
        let mut siblings: Vec<String> = vec![model.to_string()];
        if let Some(resolved) = self.resolve(model)
            && !siblings.iter().any(|s| s.eq_ignore_ascii_case(&resolved))
        {
            siblings.push(resolved);
        }
        for candidate in self
            .public_models()
            .into_iter()
            .chain(self.discovered.read().iter().cloned())
            .chain(self.provider.builtin_models().iter().map(|s| (*s).to_string()))
        {
            if crate::antigravity::same_quota_family(model, &candidate)
                && !siblings.iter().any(|s| s.eq_ignore_ascii_case(&candidate))
            {
                siblings.push(candidate);
            }
        }
        let Some(mut st) = self.quota_attempt_state(epoch, model) else { return };
        st.pause_quota(model, until);
        for sibling in &siblings[1..] {
            st.pause_quota(sibling, until);
        }
        st.show_pause(epoch, model, until, reason, Some(true));
    }

    /// Pauses the account (or one model) for a problem that stays shown until a
    /// request succeeds, such as a sign-in or permission problem (stalls use `stall`).
    pub fn cool(&self, model: Option<&str>, until: DateTime<Utc>, reason: &str) {
        let mut st = self.state.lock();
        if self.account_on_hold_locked(&st) {
            return;
        }
        st.pause(model.unwrap_or("*"), until);
        st.set_error(reason);
    }

    pub fn cool_for(&self, epoch: AttemptEpoch, model: &str, until: DateTime<Utc>, reason: &str) {
        let Some(mut st) = self.pausing_attempt_state(epoch, model) else { return };
        st.pause(model, until);
        st.show_pause(epoch, model, until, reason, None);
    }

    /// Keeps `upstream` off an account its provider says doesn't offer it, until its
    /// model list is read again ([`Self::offers_again`]) or `until`, even when a client
    /// names the provider. Not a pause and not a fault of the account: it routes as before
    /// for every other model, and the error clears itself.
    pub fn not_offered(&self, epoch: AttemptEpoch, upstream: &str, until: DateTime<Utc>, reason: &str) {
        let mut unoffered = self.unoffered.write();
        let now = Utc::now();
        unoffered.retain(|_, t| *t > now);
        unoffered.insert(upstream.to_string(), until);
        drop(unoffered);
        self.attempt_error(epoch, reason, Some(now + chrono::Duration::minutes(10)));
    }

    /// A fresh model list says what the account offers now; earlier 404s are answered.
    pub fn offers_again(&self) {
        self.unoffered.write().clear();
    }

    /// Pauses a model whose upstream sent nothing before the first-token deadline, so its
    /// next requests go to another account. The error stays until a request succeeds.
    pub fn stall_for(&self, epoch: AttemptEpoch, model: &str, until: DateTime<Utc>, reason: &str) {
        let Some(mut st) = self.pausing_attempt_state(epoch, model) else { return };
        let now = Utc::now();
        st.stall_pauses.retain(|_, t| *t > now);
        let kept = st.pause(model, until);
        if kept.is_none() {
            st.stall_pauses.insert(model.to_string(), until);
        }
        st.show_pause(epoch, model, until, reason, None);
    }

    /// Pauses a model for a rate limit; the error ends with the pause.
    pub fn rate_limit_for(&self, epoch: AttemptEpoch, model: &str, until: DateTime<Utc>, reason: &str) {
        let Some(mut st) = self.pausing_attempt_state(epoch, model) else { return };
        let now = Utc::now();
        st.limit_pauses.retain(|_, t| *t > now);
        let kept = st.pause(model, until);
        if kept.is_none() {
            st.limit_pauses.insert(model.to_string(), until);
            if !st.limit_claims.get(model).is_some_and(|claim| {
                claim.until >= until && claim.until > now && st.quota_cooldowns.get(model) == Some(&claim.until)
            }) {
                st.limit_claims.remove(model);
            }
        }
        st.show_pause(epoch, model, until, reason, Some(false));
    }

    /// Pauses the whole account for a refusal only its owner can fix, such as a used-up
    /// API credit balance. Requests meanwhile get the provider's answer (`refusal`); the
    /// error ends with the pause.
    pub fn refuse_for(&self, epoch: AttemptEpoch, until: DateTime<Utc>, reason: &str, status: u16, message: &str) {
        let Some(mut st) = self.pausing_attempt_state(epoch, "*") else { return };
        let kept = st.pause("*", until);
        if kept.is_none() {
            st.refusal = Some(Refusal { until, status, message: message.to_string(), reason: reason.to_string() });
        }
        st.show_pause(epoch, "*", until, reason, Some(false));
    }

    /// The refusal pausing the whole account, while it does: status and message. It is kept
    /// apart from the account error, so clearing or replacing that changes no answer.
    pub fn refusal(&self) -> Option<(u16, String)> {
        let st = self.state.lock();
        st.live_refusal(Utc::now()).map(|r| (r.status, r.message.clone()))
    }

    fn non_limit_pause(
        &self,
        st: &AccountState,
        model: &str,
        now: DateTime<Utc>,
    ) -> Option<(DateTime<Utc>, PauseKind)> {
        st.cooldowns
            .iter()
            .filter_map(|(key, deadline)| {
                if *deadline <= now
                    || !self.matches_cooldown_key(key, model)
                    || st.limit_pauses.get(key) == Some(deadline)
                {
                    return None;
                }
                let kind = if st.stall_pauses.get(key) == Some(deadline) { PauseKind::Stall } else { PauseKind::Other };
                Some((*deadline, kind))
            })
            .max_by_key(|(until, kind)| (*until, *kind == PauseKind::Other))
    }

    /// The longest wait supplies the reason. A quota check uses a synthetic
    /// wait, so it must not change an independent block into a rate limit.
    fn governing_pause(&self, model: &str) -> PauseKind {
        let quota_model = self.resolve(model).unwrap_or_else(|| model.to_owned());
        let st = self.state.lock();
        let now = Utc::now();
        if let Some((deadline, kind)) = self.non_limit_pause(&st, model, now)
            && (st.quota_refreshing || self.cooling_until_locked(&st, now, model, &quota_model) == Some(deadline))
        {
            return kind;
        }
        PauseKind::Limit
    }

    pub fn paused_by_limit(&self, model: &str) -> bool {
        self.governing_pause(model) == PauseKind::Limit
    }

    pub fn paused_by_stall(&self, model: &str) -> bool {
        self.governing_pause(model) == PauseKind::Stall
    }

    pub fn quota_epoch(&self) -> u64 {
        self.state.lock().quota_epoch
    }

    /// An attempt on `model` succeeded. That ends the strikes and the error of the attempts
    /// sent before it, never those of a newer one, and shows that a pause which ended
    /// before it was sent is really over. It ends no pause itself.
    pub fn record_ok_for(&self, epoch: AttemptEpoch, model: &str) {
        // Antigravity's families share their quota, so one of a family speaks for all.
        let family = (self.provider == Provider::Antigravity && self.watch.is_none())
            .then(|| self.resolve(model).unwrap_or_else(|| model.to_string()));
        let Some(mut st) = self.attempt_state(epoch) else { return };
        let mut recovered = None;
        for (key, mark) in &mut st.pause_marks {
            if mark.sent < epoch.order
                && (self.matches_cooldown_key(key, model)
                    || family.as_ref().is_some_and(|own| crate::antigravity::same_quota_family(own, key)))
            {
                mark.recovered = mark.recovered.max(Some(mark.sent));
                recovered = recovered.max(Some(mark.sent));
            }
        }
        // A pause of the whole account is over for this model, not yet for the others.
        if recovered.is_some() && st.pause_marks.get(model).is_none_or(|mark| mark.recovered < recovered) {
            st.pause_marks.entry(model.to_string()).or_default().recovered = recovered;
        }
        if epoch.order > st.struck {
            st.strikes = 0;
        }
        if st.last_error.as_ref().is_some_and(|error| error.order > epoch.order) {
            return;
        }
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

    /// [`Self::held_out`] for one caller. A non-Codex caller on a Codex sign-in with Sign in
    /// with ChatGPT on is served by the grant, never by the outer ChatGPT sign-in, so the
    /// outer sign-in's refresh hold doesn't keep it away while the grant can serve. Google's
    /// hold still does; a native Codex client is held out exactly as before.
    pub fn held_out_for(&self, codex_client: bool) -> bool {
        if !codex_client && crate::siwc::account_enabled(self) && crate::siwc::unready(self).is_none() {
            return self.state.lock().google_hold.is_some();
        }
        self.held_out()
    }

    fn account_on_hold_locked(&self, st: &AccountState) -> bool {
        let Some(hold) = st.refresh_hold.as_ref().filter(|h| h.account_on_hold) else { return false };
        matches!(&*self.cred.read(), Credential::OAuth(o) if hold.applies(o))
    }

    /// Anthropic put this Claude OAuth account on hold / restricted it on refresh.
    pub fn is_account_on_hold(&self) -> bool {
        let st = self.state.lock();
        self.account_on_hold_locked(&st)
    }

    fn held_out_locked(&self, st: &AccountState, now: DateTime<Utc>) -> bool {
        if st.google_hold.is_some() {
            return true;
        }
        let Some(hold) = &st.refresh_hold else { return false };
        match &*self.cred.read() {
            Credential::OAuth(o) => hold.applies(o) && hold.out(o, now),
            Credential::ApiKey { .. } => false,
        }
    }

    /// Out of rotation until its owner acts: its refresh token was refused for good and its
    /// access token can't serve any more (see [`RefreshHold`]), or Google holds it out.
    pub fn held_out(&self) -> bool {
        let st = self.state.lock();
        self.held_out_locked(&st, Utc::now())
    }

    /// The provider refused the access token of an account whose refresh token it refused
    /// too, so the account goes out of rotation now rather than when the token expires.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn refuse_access(&self) -> bool {
        self.refuse_access_for(None)
    }

    /// Same as [`Self::refuse_access`], but ignores stale 401s for an access token that has
    /// already been replaced by a newer token on this account.
    pub fn refuse_access_for(&self, sent: Option<&str>) -> bool {
        let mut st = self.state.lock();
        let cred = self.cred.read();
        let (Some(hold), Credential::OAuth(o)) = (st.refresh_hold.as_mut(), &*cred) else { return false };
        if !hold.applies(o) {
            return false;
        }
        if let Some(sent) = sent.filter(|s| !s.is_empty())
            && !o.access_token.is_empty()
            && token_digest(sent) != token_digest(&o.access_token)
        {
            return false;
        }
        hold.access_refused = Some(token_digest(&o.access_token));
        drop(cred);
        st.report_held_out();
        true
    }

    /// True when `sent` is a non-empty token that no longer matches the account's current
    /// OAuth access token (another request or reload already rotated it).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn access_token_rotated(&self, sent: Option<&str>) -> bool {
        let Some(sent) = sent.filter(|s| !s.is_empty()) else { return false };
        matches!(&*self.cred.read(), Credential::OAuth(o)
            if !o.access_token.is_empty() && token_digest(sent) != token_digest(&o.access_token))
    }

    /// Atomically applies a 401/403 refusal against the current credential under one lock
    /// acquisition: ignores stale 401s for an already-replaced OAuth token, marks a matching
    /// held token refused (when `allow_refuse` is true) instead of cooling, and otherwise
    /// cools the account until `cool_until`.
    pub fn handle_auth_failure(
        &self,
        status: u16,
        sent: Option<&str>,
        cool_until: DateTime<Utc>,
        reason: &str,
        allow_refuse: bool,
    ) -> bool {
        let mut st = self.state.lock();
        let cred = self.cred.read();
        if let Credential::OAuth(o) = &*cred {
            // An active `account_on_hold` already keeps the account out of rotation;
            // neither 401 nor 403 may overwrite its restriction error with a cooldown.
            if let Some(hold) = st.refresh_hold.as_ref()
                && hold.account_on_hold
                && hold.applies(o)
            {
                return true;
            }
            if status == 401 {
                if let Some(sent) = sent.filter(|s| !s.is_empty())
                    && !o.access_token.is_empty()
                    && token_digest(sent) != token_digest(&o.access_token)
                {
                    return false;
                }
                if allow_refuse
                    && let Some(hold) = st.refresh_hold.as_mut()
                    && hold.applies(o)
                {
                    hold.access_refused = Some(token_digest(&o.access_token));
                    drop(cred);
                    st.report_held_out();
                    return true;
                }
            }
        }
        drop(cred);
        // A longer pause stays, but it is the credential that is refused now: not a wait a
        // client may be told, nor the provider's answer about credit.
        st.pause("*", cool_until);
        st.limit_pauses.remove("*");
        st.refusal = None;
        st.set_error(reason);
        true
    }

    pub fn snapshot(&self) -> Value {
        let st = self.state.lock();
        let now = Utc::now();
        let pauses = st.pauses(now);
        let cooldowns: BTreeMap<&str, String> = pauses.iter().map(|(k, (t, _))| (k.as_str(), t.to_rfc3339())).collect();
        let kinds: BTreeMap<&str, &str> = pauses.iter().map(|(k, (_, kind))| (k.as_str(), *kind)).collect();
        let mut token_refresh = Value::Null;
        let (kind, expires, email, account_on_hold) = match &*self.cred.read() {
            Credential::OAuth(o) if o.raw.contains_key("service_account") => {
                ("service-account", None, o.email.clone(), false)
            }
            Credential::OAuth(o) => {
                // A watch-only account has no sign-in here to renew.
                if self.watch.is_none() {
                    token_refresh = crate::oauth::renewal_view(self.provider, &st, o, now);
                }
                (
                    "oauth",
                    o.expires_at.map(|t| t.to_rfc3339()),
                    o.email.clone(),
                    st.refresh_hold.as_ref().is_some_and(|h| h.account_on_hold && h.applies(o)),
                )
            }
            Credential::ApiKey { .. } => ("api-key", None, None, false),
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
            "watch": self.watch.as_ref().map(|collector| crate::watch::snapshot(collector, self.watch_account.as_deref(), st.watch.as_ref())),
            "cooldowns": cooldowns,
            "cooldown_kinds": kinds,
            "quota_reset_unknown": st.quota.reset_unknown(""),
            "last_error": st.last_error(now),
            "last_error_id": st.last_error_id(now),
            "last_error_until": st.last_error.as_ref().and_then(|e| e.until).filter(|t| *t > now),
            "last_used": st.last_used.map(|t| t.to_rfc3339()),
            "expires_at": expires,
            "token_refresh": token_refresh,
            "counters": st.counters,
            "priority": self.priority,
            "quota": st.quota,
            "banked_resets": st.banked_resets,
            "google_hold": st.google_hold,
            "account_on_hold": account_on_hold,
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
        drop(st);
        // Only Codex sign-ins with Sign in with ChatGPT get the entry; never a token.
        if let Some(siwc) = crate::siwc::snapshot(self) {
            out["siwc"] = siwc;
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

pub(crate) fn parse_time(v: &Value) -> Option<DateTime<Utc>> {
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
/// Optional per-instance account key within a collector (e.g. a T3 Code `providerInstanceId`).
pub const WATCH_ACCOUNT_FIELD: &str = "quota_account";
/// Reported identity (e.g. Google email from `agy`'s log or T3 Code `displayName`), stored
/// separately so explicit operator display names are preserved and identity stays stable.
pub const WATCH_LABEL_FIELD: &str = "quota_label";

/// Credential-file fields that carry a sign-in. A watch-only file keeps none.
pub const TOKEN_FIELDS: &[&str] =
    &["access_token", "refresh_token", "expired", "expires_at", "api_key", "session_token", "id_token"];

/// A credential file's watch-only collector (and optional account key), or why the field
/// can't be used (a problem that keeps the account off). Only Antigravity accounts can be watch-only.
fn file_watch(
    provider: Provider,
    map: &Map<String, Value>,
    name: &str,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(value) = map.get(WATCH_FIELD) else { return (None, None, None) };
    if provider != Provider::Antigravity {
        return (None, None, Some(format!("{WATCH_FIELD} in {name} works only for Antigravity accounts")));
    }
    let Some(id) = value.as_str().and_then(|s| uuid::Uuid::parse_str(s.trim()).ok()) else {
        return (None, None, Some(format!("{WATCH_FIELD} in {name} is not a collector ID")));
    };
    let account_key = match map.get(WATCH_ACCOUNT_FIELD) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if crate::usage::t3::valid_account_key(s.trim()) => {
            let trimmed = s.trim();
            (trimmed != "antigravity").then(|| trimmed.to_string())
        }
        Some(_) => {
            return (None, None, Some(format!("{WATCH_ACCOUNT_FIELD} in {name} is not a valid account key")));
        }
    };
    (Some(id.to_string()), account_key, None)
}

/// Makes a credential file watch-only for a collector (and optional account key), removing its
/// sign-in and its off switch in the same write; or (`None`) ends that, leaving the account
/// switched off until someone signs in to it again.
pub fn set_file_watch(path: &Path, collector: Option<&str>, account_key: Option<&str>) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let mut map: Map<String, Value> = serde_json::from_str(&text).map_err(std::io::Error::other)?;
    match collector {
        Some(id) => {
            for key in TOKEN_FIELDS {
                map.remove(*key);
            }
            map.remove("disabled");
            map.remove(WATCH_LABEL_FIELD);
            map.insert(WATCH_FIELD.into(), id.into());
            match account_key.map(str::trim).filter(|k| !k.is_empty() && *k != "antigravity") {
                Some(key) => {
                    map.insert(WATCH_ACCOUNT_FIELD.into(), key.into());
                }
                None => {
                    map.remove(WATCH_ACCOUNT_FIELD);
                }
            }
        }
        None => {
            map.remove(WATCH_FIELD);
            map.remove(WATCH_ACCOUNT_FIELD);
            map.remove(WATCH_LABEL_FIELD);
            map.insert("disabled".into(), Value::Bool(true));
        }
    }
    write_credential(path, &map)
}

/// Writes a new watch-only Antigravity credential file atomically without replacing an existing target.
pub fn create_watch_file(
    path: &Path,
    collector: &str,
    account_key: Option<&str>,
    default_name: &str,
    reported_label: Option<&str>,
) -> std::io::Result<()> {
    let mut map = Map::new();
    map.insert("type".into(), Provider::Antigravity.as_str().into());
    if let Some(label) = reported_label.map(str::trim).filter(|s| !s.is_empty()) {
        map.insert(WATCH_LABEL_FIELD.into(), label.into());
    } else {
        map.insert("user_name".into(), default_name.into());
    }
    map.insert(WATCH_FIELD.into(), collector.into());
    if let Some(key) = account_key.map(str::trim).filter(|k| !k.is_empty() && *k != "antigravity") {
        map.insert(WATCH_ACCOUNT_FIELD.into(), key.into());
    }
    let bytes = serde_json::to_vec_pretty(&map)?;
    crate::files::write_private_new(path, &bytes)
}

/// Syncs a watch-only credential file's reported identity (`quota_label`) only if the file
/// still exists and still watches `(expected_collector, expected_key)`. Never overwrites
/// explicit operator display names (`user_name`) or `email`. Returns `true` when changed.
pub fn update_watch_identity(
    path: &Path,
    expected_collector: &str,
    expected_key: &str,
    reported_label: &str,
) -> std::io::Result<bool> {
    let reported = reported_label.trim();
    if reported.is_empty() {
        return Ok(false);
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut map: Map<String, Value> = serde_json::from_str(&text).map_err(std::io::Error::other)?;
    let actual_collector = map.get(WATCH_FIELD).and_then(Value::as_str).map(str::trim);
    let actual_key = crate::usage::t3::canonical_watch_key(map.get(WATCH_ACCOUNT_FIELD).and_then(Value::as_str));
    if actual_collector != Some(expected_collector) || actual_key != expected_key {
        return Ok(false);
    }
    if map.get(WATCH_LABEL_FIELD).and_then(Value::as_str) == Some(reported) {
        return Ok(false);
    }
    map.insert(WATCH_LABEL_FIELD.into(), reported.into());
    write_credential(path, &map)?;
    Ok(true)
}

/// Writes refreshed tokens back into the credential file, keeping unknown fields.
pub fn write_oauth_file(path: &Path, provider: Provider, o: &OAuth, extra: &[(&str, Value)]) -> std::io::Result<()> {
    // The file owns operator settings, including their removal. Overlaying it on
    // stale raw metadata would resurrect fields such as `disabled` or `priority`.
    let mut map = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Map<String, Value>>(&t).ok())
        .unwrap_or_else(|| o.raw.clone());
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
pub(crate) fn write_credential(path: &Path, map: &Map<String, Value>) -> std::io::Result<()> {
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
pub fn key_account_id(prefix: &str, key: &str) -> String {
    key_id(prefix, key)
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
    watch_account: Option<String>,
    max_concurrent: Option<usize>,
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

/// The accounts the config and the auth directory describe, and the error when that
/// directory exists but can't be read (no files are collected then). A missing directory
/// simply has no files.
fn collect(cfg: &Config) -> (Vec<Spec>, Option<std::io::Error>) {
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
        if let Some(list) =
            map.get("excluded_models").and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        {
            excluded.extend(list);
        }
        let prefix = nonempty(&map.get("prefix").and_then(Value::as_str).map(String::from));
        let proxy_url = map.get("proxy_url").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
        let problem = proxy_url.as_deref().and_then(|p| crate::config::check_proxy_url(p).err()).map(|e| {
            tracing::error!("{name}: invalid proxy_url, so the account is off until it is fixed: {e}");
            format!("proxy_url in {name} is invalid: {e}")
        });
        let (watch, watch_account, watch_problem) = file_watch(provider, &map, &name);
        if let Some(problem) = &watch_problem {
            tracing::error!("{problem}, so the account is off until it is fixed");
        }
        let problem = problem.or(watch_problem);
        let priority =
            map.get("priority").and_then(Value::as_i64).map(|p| p.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
        let max_concurrent =
            map.get("max_concurrent").and_then(Value::as_u64).map(|n| n.min(usize::MAX as u64) as usize);
        let is_watch = watch.is_some();
        specs.push(Spec {
            max_concurrent,
            prefix,
            excluded,
            aliases,
            priority: priority.unwrap_or(0),
            billing: map.get("billing").and_then(|v| serde_json::from_value(v.clone()).ok()),
            problem,
            watch,
            watch_account,
            extra: for_provider(&cfg.extra_models, provider),
            id: format!("file:{name}"),
            provider,
            label: if is_watch {
                let user_name = oauth.field("user_name");
                let explicit_name = user_name.filter(|u| !u.starts_with("Antigravity ("));
                explicit_name
                    .or_else(|| oauth.field(WATCH_LABEL_FIELD))
                    .or(oauth.email.as_deref())
                    .or(user_name)
                    .map(String::from)
                    .unwrap_or_else(|| name.trim_end_matches(".json").to_string())
            } else {
                oauth
                    .email
                    .clone()
                    .or_else(|| oauth.field("user_name").map(String::from))
                    .unwrap_or_else(|| name.trim_end_matches(".json").to_string())
            },
            path: Some(path),
            group: None,
            models: vec![],
            headers: BTreeMap::new(),
            proxy_url,
            cred: Credential::OAuth(oauth),
            disabled,
            device_id,
        });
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
    for (provider, entries) in keys {
        for e in entries.iter().filter(|e| !e.api_key.trim().is_empty()) {
            specs.push(Spec {
                id: key_id(provider.as_str(), &e.api_key),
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
                watch_account: None,
                max_concurrent: e.max_concurrent,
            });
        }
    }
    for c in cfg.openai_compatibility.iter().filter(|c| !c.disabled) {
        for k in c.api_keys.iter().filter(|k| !k.trim().is_empty()) {
            specs.push(Spec {
                id: key_id(&format!("compat-{}", c.name), k),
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
                watch_account: None,
                max_concurrent: c.max_concurrent,
            });
        }
        // Keyless local endpoints (Ollama, LM Studio, ...)
        if c.api_keys.iter().all(|k| k.trim().is_empty()) && !c.base_url.is_empty() {
            specs.push(Spec {
                id: format!("compat-{}:nokey", c.name),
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
                watch_account: None,
                max_concurrent: c.max_concurrent,
            });
        }
    }
    (specs, unreadable)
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

const DISABLED_KEYS_FILE: &str = ".disabled-api-keys.state";

struct DisabledKeys {
    path: PathBuf,
    ids: BTreeSet<String>,
}

impl DisabledKeys {
    fn load(path: PathBuf) -> Self {
        let ids = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                tracing::warn!("could not read disabled API-key accounts: {e}");
                BTreeSet::new()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
            Err(e) => {
                tracing::warn!("could not read disabled API-key accounts: {e}");
                BTreeSet::new()
            }
        };
        Self { path, ids }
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
        crate::files::write_private(&saved.path, &serde_json::to_vec(&ids)?).map_err(std::io::Error::other)?;
        saved.ids = ids;
        account.state.lock().disabled = disabled;
        Ok(())
    }

    /// Resolve a pinned account without replacing it with a different provider.
    /// Whether an account other than `except` could take `model` now: switched on, not
    /// held out for a sign-in, and not paused for it.
    #[cfg(test)]
    pub fn another_can_serve(&self, model: &str, except: &str, only: Option<&Only>) -> bool {
        self.another_can_serve_for(model, except, only, true)
    }

    /// [`Self::another_can_serve`] for one caller (see [`Account::held_out_for`]).
    pub fn another_can_serve_for(&self, model: &str, except: &str, only: Option<&Only>, codex_client: bool) -> bool {
        self.all().iter().any(|a| {
            if a.id == except {
                return false;
            }
            let disabled = a.state.lock().disabled;
            !disabled
                && !a.held_out_for(codex_client)
                && self.resolve_account(a, model, only).is_some()
                && a.cooling_until(model).is_none()
        })
    }

    /// Whether new work of `from` that a limit counts can go to its provider's other accounts
    /// now, each way clients reach `from` (its plain model names, its prefix). By the models
    /// the limit was `used` for, or every one it counts when none is known.
    pub fn others_can_take(&self, from: &Account, counts: impl Fn(&str) -> bool, used: &[String]) -> bool {
        let named: Vec<(String, String)> =
            from.public_models().into_iter().filter_map(|m| from.resolve(&m).map(|upstream| (m, upstream))).collect();
        let listed = |of: &dyn Fn(&str) -> bool| -> Vec<String> {
            named.iter().filter(|(_, upstream)| of(upstream)).map(|(m, _)| m.clone()).collect()
        };
        let mut wanted = Vec::new();
        for model in used.iter().filter(|m| counts(m)) {
            let known = listed(&|upstream| upstream.eq_ignore_ascii_case(model));
            wanted.extend(if known.is_empty() { vec![model.clone()] } else { known });
        }
        if wanted.is_empty() {
            wanted = listed(&counts);
        }
        let forced = self.force_prefix.load(std::sync::atomic::Ordering::Relaxed);
        let plain = (from.prefix.is_none() || !forced).then_some(None);
        let ways: Vec<Option<Only>> =
            plain.into_iter().chain(from.prefix.clone().map(|p| Some(Only::Prefix(p)))).collect();
        let others: Vec<Arc<Account>> = self
            .all()
            .into_iter()
            .filter(|a| a.id != from.id && a.provider == from.provider && a.group == from.group)
            .filter(|a| !a.state.lock().disabled && !a.held_out())
            .collect();
        !wanted.is_empty()
            && wanted.iter().all(|model| {
                ways.iter().all(|only| {
                    others.iter().any(|a| {
                        self.resolve_account(a, model, only.as_ref()).is_some() && a.cooling_until(model).is_none()
                    })
                })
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
        let disabled_keys = disabled_keys.as_ref().unwrap();
        self.force_prefix.store(cfg.force_model_prefix, std::sync::atomic::Ordering::Relaxed);
        let (specs, unreadable) = collect(cfg);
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
                        s.cred = Credential::OAuth(oauth);
                        s.disabled = disabled;
                        // The file may have become watch-only (or stopped being) since it was collected.
                        let name = path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
                        let (watch, watch_account, watch_problem) = file_watch(provider, &map, &name);
                        s.watch = watch;
                        s.watch_account = watch_account;
                        if watch_problem.is_some() {
                            s.problem = watch_problem;
                        }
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
                    s.cred = current;
                }
                let identity = s.cred.identity(s.provider);
                identity_changed = current_identity != identity || prev.state.lock().credential_identity != identity;
                if !identity_changed && ((guard.is_ok() && pending.is_none()) || s.watch.is_some()) {
                    let mut st = prev.state.lock();
                    // A renewed Sign in with ChatGPT grant not saved yet is newer than the file's.
                    let siwc_pending = st.siwc.pending_save.is_some();
                    let mut cred = prev.cred.write();
                    if let Credential::OAuth(o) = &mut s.cred {
                        crate::siwc::carry(&cred, o, false, siwc_pending);
                    }
                    let siwc_changed = crate::siwc::differs(&cred, &s.cred);
                    *cred = s.cred.clone();
                    if st.refresh_hold.as_ref().is_some_and(|h| match &*cred {
                        Credential::OAuth(o) => !h.applies(o),
                        Credential::ApiKey { .. } => true,
                    }) && let Some(id) = st.refresh_hold.take().and_then(|h| h.error_id)
                    {
                        st.clear_error_if(&id);
                    }
                    drop(cred);
                    if siwc_changed {
                        st.siwc_generation += 1;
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
                    && prev.watch == s.watch
                    && prev.watch_account == s.watch_account
                    && prev.max_concurrent == s.max_concurrent;
                if same_shape {
                    let mut st = prev.state.lock();
                    // Watch-only accounts never route: out of rotation like a disabled one.
                    st.disabled = s.disabled || s.problem.is_some() || s.watch.is_some();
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
                        concurrency: st.concurrency.clone(),
                        cooldowns: st.cooldowns.clone(),
                        quota_cooldowns: st.quota_cooldowns.clone(),
                        order: st.order,
                        quota_epoch: st.quota_epoch,
                        reset_epoch: st.reset_epoch,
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
                        watch: st.watch.clone(),
                        ..Default::default()
                    }
                })
                .unwrap_or_default();
            state.disabled = s.disabled || s.problem.is_some() || s.watch.is_some();
            state.credential_identity = s.cred.identity(s.provider);
            if let Some(problem) = &s.problem {
                state.set_error(problem.clone());
            }
            // Config changes keep one coherent state for both current and
            // in-flight users. A real replacement gets a separate state below.
            if let Some(prev) = previous_identity {
                let mut shared = prev.state.lock();
                shared.disabled = state.disabled;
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
                watch_account: s.watch_account,
                max_concurrent: s.max_concurrent,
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
        let is_aggregator = |a: &&Arc<Account>| matches!(a.provider, Provider::Antigravity | Provider::Devin);
        let known = |m: &str| usable.iter().any(|a| a.lists(m));
        let forced = matches!(only, Some(Only::Provider(_)));
        let served = |m: &str| usable.iter().any(|a| a.resolve_with(m, forced).is_some());
        let vendor_served = |m: &str| usable.iter().any(|a| !is_aggregator(a) && a.resolve_with(m, forced).is_some());
        if known(model) {
            return model.to_string();
        }
        // A configured dotted alias wins above. Otherwise use Anthropic's API spelling.
        let model = if model.eq_ignore_ascii_case("claude-opus-5.6") {
            crate::formats::claude::OPUS_5_6
        } else if model.eq_ignore_ascii_case("claude-sonnet-5.6") {
            crate::formats::claude::SONNET_5_6
        } else {
            model
        };
        let mut bases = vec![model.to_ascii_lowercase()];
        for strip in ["google-", "google/", "models/", "anthropic/", "openai/"] {
            if let Some(rest) = bases[0].strip_prefix(strip) {
                bases.push(rest.to_string());
            }
        }
        let mut dotted = Vec::new();
        for b in &bases {
            let d = dot_versions(b);
            if d != *b {
                dotted.push(d);
            }
        }
        bases.extend(dotted);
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
        if vendor_served(model) {
            return model.to_string();
        }
        // First-party vendor family fallback runs before aggregator fallback so prefixed vendor
        // names (`models/gemini-3.5-flash`) stay on the vendor rather than Devin. Never synthesize
        // effort suffixes or dot-rewrite Claude names.
        let orig_lower = model.to_ascii_lowercase();
        let valid_family_candidate = |c: &String| !(c != &orig_lower && c.starts_with("claude-") && c.contains('.'));
        if let Some(c) = bases.iter().find(|c| valid_family_candidate(c) && vendor_served(c)) {
            return c.clone();
        }
        if served(model) {
            return model.to_string();
        }
        bases.into_iter().find(|c| valid_family_candidate(c) && served(c)).unwrap_or_else(|| model.to_string())
    }

    pub fn all(&self) -> Vec<Arc<Account>> {
        self.accounts.read().clone()
    }

    /// True when this release or a provider's own model list already has `model`,
    /// so an `extra-models` entry for it is no longer needed.
    pub fn knows(&self, provider: Provider, model: &str) -> bool {
        // Aggregators (Devin, Antigravity) serve only exact catalog names — never a family
        // wildcard — so a hyphenated Devin builtin (`gpt-5-5`) must not prune an explicit
        // dotted `extra-models` entry (`gpt-5.5`) used for vendor overflow or dotted clients.
        let exact_only = matches!(provider, Provider::Devin | Provider::Antigravity);
        let same = |m: &str| {
            m.eq_ignore_ascii_case(model) || (!exact_only && dot_versions(m).eq_ignore_ascii_case(&dot_versions(model)))
        };
        let builtin = provider.builtin_models().iter().any(|m| same(m));
        let accounts = self.accounts.read();
        let mut mine = accounts.iter().filter(|a| a.provider == provider).peekable();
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

    #[cfg(test)]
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

    #[cfg(test)]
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
        self.pick_for_caller(model, exclude, cfg, pinned, only, session_load, context, true)
    }

    /// [`Self::pick_with_context`] for one caller: whether it is a native Codex client
    /// decides which of a Sign in with ChatGPT account's holds keep it away
    /// (see [`Account::held_out_for`]).
    #[allow(clippy::too_many_arguments)]
    pub fn pick_for_caller(
        &self,
        model: &str,
        exclude: &[String],
        cfg: &Config,
        pinned: Option<&str>,
        only: Option<&Only>,
        session_load: &HashMap<String, usize>,
        context: Option<&crate::latency::Context>,
        codex_client: bool,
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
            if !allowed || exclude.contains(&a.id) || a.state.lock().disabled || a.held_out_for(codex_client) {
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
        // An account with every request slot taken would make this request wait: another
        // with a free slot goes first, whatever its priority. With all full, it waits.
        if candidates.len() > 1 {
            let full: Vec<bool> = candidates.iter().map(|(a, _)| a.at_capacity(cfg)).collect();
            if full.contains(&true) && full.contains(&false) {
                let mut full = full.into_iter();
                candidates.retain(|_| !full.next().unwrap_or(false));
            }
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
                let scores: Vec<f64> = candidates.iter().map(|(a, _)| least_used_score(a, model)).collect();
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
        self.route_order_for(model, cfg, only, session_load, true)
    }

    /// [`Self::route_order`] for one caller (see [`Account::held_out_for`]).
    pub fn route_order_for(
        &self,
        model: &str,
        cfg: &Config,
        only: Option<&Only>,
        session_load: &HashMap<String, usize>,
        codex_client: bool,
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
            } else if a.is_account_on_hold() {
                rest.push(RouteStep::new(a, upstream, "account_on_hold", None));
            } else if a.held_out_for(codex_client) {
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
                    let (a, _) = &first[i];
                    match cfg.routing {
                        Routing::LeastUsed => -least_used_score(a, model),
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
        rest.sort_by_key(|s| {
            (s.state == "disabled", matches!(s.state, "signin" | "held" | "account_on_hold"), s.until)
        });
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
                let slot = into.entry(model.clone()).or_insert(*until);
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
                    if *until > now && st.cooldowns.get(model) == Some(until) {
                        st.limit_pauses.insert(model.clone(), *until);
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
                        st.order += 1;
                        let (order, pause) =
                            (st.order, ErrorPause { deadline: r.until, quota: false, model: "*".into() });
                        st.show_error(order, r.reason.clone(), Some(r.until), Some(pause));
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
    /// "ready", "cooling", "signin" (held out until a sign-in), "account_on_hold" (Anthropic
    /// holds the account out), "held" (Google holds the account out) or "disabled".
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
#[path = "pause_order_tests.rs"]
mod pause_order_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrency_slots_queue_release_when_dropped_and_time_out() {
        use std::time::Duration;
        let gate = Arc::new(ConcurrencyGate::default());
        let first = gate.try_acquire(2).unwrap();
        let second = gate.try_acquire(2).unwrap();
        assert!(gate.try_acquire(2).is_none());
        // Unlimited still counts, so a limit set later sees the requests already running.
        let unlimited = gate.try_acquire(0).unwrap();
        assert_eq!(gate.active(), 3);
        drop(unlimited);
        // A waiting request takes the first slot given back.
        let waiter = tokio::spawn({
            let gate = gate.clone();
            async move { gate.acquire(2, Duration::from_secs(10)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        drop(first);
        let third = tokio::time::timeout(Duration::from_secs(5), waiter).await.unwrap().unwrap().expect("a slot");
        assert_eq!(gate.active(), 2);
        // With none given back, the wait ends without one.
        let started = tokio::time::Instant::now();
        assert!(gate.acquire(2, Duration::from_millis(50)).await.is_none());
        assert!(started.elapsed() >= Duration::from_millis(50));
        // A client that leaves gives up its place and takes nothing.
        let abandoned = tokio::spawn({
            let gate = gate.clone();
            async move { gate.acquire(2, Duration::from_secs(30)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        abandoned.abort();
        assert!(matches!(abandoned.await, Err(e) if e.is_cancelled()));
        assert_eq!(gate.active(), 2);
        drop((second, third));
        assert_eq!(gate.active(), 0);
        // Many waiters for one slot each get it in turn.
        let held = gate.try_acquire(1).unwrap();
        let waiters: Vec<_> = (0..4)
            .map(|_| {
                let gate = gate.clone();
                tokio::spawn(async move {
                    let slot = gate.acquire(1, Duration::from_secs(10)).await.expect("a slot");
                    assert_eq!(gate.active(), 1);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    drop(slot);
                })
            })
            .collect();
        drop(held);
        for waiter in waiters {
            tokio::time::timeout(Duration::from_secs(5), waiter).await.unwrap().unwrap();
        }
        assert_eq!(gate.active(), 0);
    }

    #[test]
    fn credential_files_set_their_own_concurrency_limit() {
        let dir = std::env::temp_dir().join(format!("fusebox-max-concurrent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |limit: Option<u64>| {
            let mut value = serde_json::json!({"type": "codex", "access_token": "t", "email": "c@example.invalid"});
            if let Some(limit) = limit {
                value["max_concurrent"] = limit.into();
            }
            value.to_string()
        };
        std::fs::write(dir.join("codex-a.json"), file(Some(2))).unwrap();
        std::fs::write(dir.join("codex-b.json"), file(None)).unwrap();
        let cfg =
            Config { auth_dir: dir.to_string_lossy().into(), max_concurrent_per_account: 6, ..Default::default() };
        let pool = Pool::default();
        pool.reload(&cfg);
        let _ = std::fs::remove_dir_all(&dir);
        let limit = |id: &str| pool.get(id).unwrap().concurrency_limit(&cfg);
        assert_eq!((limit("file:codex-a.json"), limit("file:codex-b.json")), (2, 6));
    }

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
        // Reading the future error does not advance the account's clock. A
        // shorter rate limit only takes over after the quota has really expired.
        acct.rate_limit(model, now + chrono::Duration::seconds(15), "429: slow down");
        assert_eq!(at(now).as_deref(), Some("subscription quota exhausted: try again later"));
        acct.expire_pauses_for_test();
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
    fn claude_5_6_is_listed_once_and_effort_variants_stay_on_antigravity() {
        let dir = std::env::temp_dir().join(format!("fusebox-opus-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cred = serde_json::json!({"type":"antigravity","access_token":"t","project_id":"p"});
        std::fs::write(dir.join("antigravity-a.json"), cred.to_string()).unwrap();
        let cfg = Config {
            auth_dir: dir.to_string_lossy().into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "k".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        std::fs::remove_dir_all(dir).unwrap();
        for (base, dotted, high) in [
            ("claude-opus-5-6", "claude-opus-5.6", "claude-opus-5-6-high"),
            ("claude-sonnet-5-6", "claude-sonnet-5.6", "claude-sonnet-5-6-high"),
        ] {
            let claude = pool.all().into_iter().find(|a| a.provider == Provider::Claude).unwrap();
            let google = pool.get("file:antigravity-a.json").unwrap();
            assert!(pool.models().contains(&(base.into(), Provider::Claude)));
            assert!(!pool.models().iter().any(|(id, _)| id == high));
            assert_eq!(claude.resolve(base).as_deref(), Some(base));
            assert!(claude.resolve(high).is_none());
            assert!(google.resolve(high).is_none());
            google.discovered.write().push(high.into());
            assert_eq!(pool.canonical(base, None), base);
            assert_eq!(pool.canonical(dotted, None), base);
            assert_eq!(pool.canonical(base, Some(&Only::Provider(Provider::Antigravity))), high);
            assert_eq!(google.resolve(high).as_deref(), Some(high));
            claude.discovered.write().push(base.into());
            assert_eq!(claude.public_models().iter().filter(|id| *id == base).count(), 1);
        }
    }

    #[test]
    fn close_model_names_resolve() {
        assert_eq!(dot_versions("gemini-3-8-flash"), "gemini-3.8-flash");
        assert_eq!(dot_versions("gpt-6-1-sol"), "gpt-6.1-sol");
        assert_eq!(dot_versions("claude-haiku-4-5-20251001"), "claude-haiku-4.5-20251001");
        assert_eq!(dot_versions("claude-opus-4-6-1m"), "claude-opus-4.6-1m");
        assert_eq!(dot_versions("kimi-k3-1-pro"), "kimi-k3.1-pro");
        assert_eq!(dot_versions("kimi-k2-6"), "kimi-k2.6");
        assert_eq!(dot_versions("deepseek-v4-1-flash-1017"), "deepseek-v4.1-flash-1017");
        assert_eq!(dot_versions("gpt-5.5"), "gpt-5.5");
        assert_eq!(hyphen_versions("gpt-5.5"), "gpt-5-5");
        assert_eq!(hyphen_versions("kimi-k3.1-pro"), "kimi-k3-1-pro");
        assert_eq!(hyphen_versions("claude-opus-4.6"), "claude-opus-4-6");
        assert_eq!(hyphen_versions("muse-wonder-1.0"), "muse-wonder-1-0");
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "k".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        assert_eq!(pool.canonical("gpt-6-1-sol", None), "gpt-6.1-sol");
        assert_eq!(pool.canonical("gpt-6-1-terra", None), "gpt-6.1-terra");
        assert_eq!(pool.canonical("gpt-6-3-astra", None), "gpt-6.3-astra");
        assert_eq!(pool.canonical("openai/gpt-6-3-astra", None), "gpt-6.3-astra");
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
            (Provider::Codex, "gpt-6.3-astra"),
            (Provider::Codex, "gpt-6.2-astra"),
            (Provider::Codex, "gpt-6.2-sol"),
            (Provider::Codex, "gpt-image-2.5"),
            (Provider::Codex, "gpt-image-2.5-sunburst"),
            (Provider::Codex, "gpt-image-2.5-flare"),
            (Provider::Codex, "gpt-image-2.6"),
            (Provider::Codex, "gpt-image-2.6-sunburst"),
            (Provider::Codex, "gpt-image-2.6-flare"),
            (Provider::Claude, "claude-haiku-5-5"),
            (Provider::Gemini, "gemini-4-argon"),
            (Provider::Vertex, "gemini-4-argon"),
            (Provider::Gemini, "gemini-4-neon"),
            (Provider::Gemini, "gemini-4-carbon"),
            (Provider::Gemini, "gemini-4-hydrogen"),
            (Provider::Vertex, "gemini-4-neon"),
            (Provider::Vertex, "gemini-4-carbon"),
            (Provider::Vertex, "gemini-4-hydrogen"),
            (Provider::Gemini, "gemini-nano-banana-3"),
            (Provider::Vertex, "gemini-nano-banana-3"),
            (Provider::Meta, "muse-ember-1.1"),
            (Provider::Kimi, "kimi-k3.1-pro"),
            (Provider::Kimi, "kimi-k3.1-pro-highspeed"),
            (Provider::Xai, "grok-imagine-video-1.5-lite"),
            (Provider::Devin, "gpt-6-1-sol"),
            (Provider::Devin, "gpt-6-3-astra"),
            (Provider::Devin, "gpt-6-2-astra"),
            (Provider::Devin, "gpt-6-2-sol"),
            (Provider::Devin, "gpt-6-1-terra"),
            (Provider::Devin, "claude-opus-5-6"),
            (Provider::Devin, "claude-sonnet-5-6"),
            (Provider::Devin, "gemini-helium"),
            (Provider::Devin, "deepseek-v4-1-flash-1214"),
            (Provider::Devin, "claude-haiku-5-5"),
            (Provider::Devin, "claude-fable-5-2"),
            (Provider::Devin, "claude-opus-4-6-1m"),
            (Provider::Devin, "gemini-4-neon"),
            (Provider::Devin, "gemini-4-carbon"),
            (Provider::Devin, "kimi-k3-1-pro"),
            (Provider::Devin, "muse-wonder-1-0"),
            (Provider::Devin, "ergo-1-0"),
            (Provider::Devin, "swe-2-1"),
            (Provider::Devin, "swe-2-1-lightning"),
            (Provider::Devin, "swe-2-1-priority"),
            (Provider::Devin, "nemotron-3-5-lightning"),
            (Provider::Devin, "deepseek-v4-1-flash-1017"),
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
        assert!(!Provider::Codex.serves("gpt-6-3-astra"));
        assert!(!Provider::Kimi.serves("kimi-k3-1-pro"));
        assert!(!Provider::Meta.serves("muse-wonder-1-0"));
        assert!(!Provider::Claude.serves("claude-opus-4-6-1m"));
        assert!(!Provider::Codex.serves("gemini-4-argon-high"));
        assert!(!Provider::Gemini.serves("gemini-4-argon-high"));
        assert!(!Provider::Gemini.serves("gemini-4-neon-xhigh"));
        assert!(!Provider::Vertex.serves("gemini-4-hydrogen-xhigh"));
        assert!(!Provider::Claude.serves("claude-sonnet-5-5-max"), "retired from Antigravity, never Anthropic's");
        assert!(!Provider::Antigravity.serves("claude-sonnet-5-5-max"));
        assert!(!Provider::Gemini.serves("gemini-3.1-pro-low"));
        assert!(!Provider::Antigravity.family("gpt-6.1-terra"));
        assert!(!Provider::Devin.family("gpt-6.1-terra"));
        assert!(!Provider::Devin.first_party("claude-opus-5-6"));
        assert!(!Provider::Devin.first_party("claude-sonnet-5-6"));
        assert!(!Provider::Gemini.serves("gemini-helium"));
        assert!(!Provider::Devin.first_party("claude-haiku-5-5"));
        assert!(!Provider::Devin.first_party("claude-fable-5-2"));
        assert!(!Provider::Devin.first_party("gemini-4-neon"));
        assert!(Provider::Devin.first_party("swe-2-1"));
        assert!(Provider::Devin.first_party("ergo-1-0"));
        assert!(Provider::Devin.first_party("gpt-6-3-astra"));
        assert!(Provider::Devin.first_party("muse-wonder-1-0"));
        assert!(!Provider::Gemini.builtin_models().contains(&"gemini-omni-1.2-flash"));
        assert!(!Provider::Vertex.builtin_models().contains(&"gemini-omni-1.2-flash"));
    }

    #[test]
    fn canonical_handles_devin_dotted_spellings_kimi_hyphens_and_never_invents_effort_suffixes() {
        use crate::config::KeyEntry;
        // 1. Codex-only pool: hyphenated `gpt-5-4` maps to `gpt-5.4`, never `gpt-5-4-high`.
        let codex_cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![KeyEntry { api_key: "k".into(), ..Default::default() }],
            ..Default::default()
        };
        let codex_pool = Pool::default();
        codex_pool.reload(&codex_cfg);
        assert_eq!(codex_pool.canonical("gpt-5-4", None), "gpt-5.4");
        assert_eq!(codex_pool.canonical("gpt-5-4-mini", None), "gpt-5.4-mini");

        // 2. Kimi-only pool: hyphenated Kimi IDs canonicalize to dotted Kimi listings.
        let kimi_cfg = Config {
            auth_dir: "/nonexistent".into(),
            kimi_api_key: vec![KeyEntry { api_key: "k".into(), ..Default::default() }],
            ..Default::default()
        };
        let kimi_pool = Pool::default();
        kimi_pool.reload(&kimi_cfg);
        assert_eq!(kimi_pool.canonical("kimi-k3-1-pro", None), "kimi-k3.1-pro");
        assert_eq!(kimi_pool.canonical("kimi-k3-1-pro", Some(&Only::Provider(Provider::Kimi))), "kimi-k3.1-pro");
        assert_eq!(kimi_pool.canonical("kimi-k2-6", None), "kimi-k2.6");
        assert!(kimi_pool.knows(Provider::Kimi, "kimi-k3-1-pro"));

        // 3. Claude-only pool: Devin-only `claude-opus-4-6-1m` and its dotted spelling
        //    `claude-opus-4.6-1m` both stay unroutable (no synthetic `-high` or `.6`).
        let claude_cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![KeyEntry { api_key: "k".into(), ..Default::default() }],
            ..Default::default()
        };
        let claude_pool = Pool::default();
        claude_pool.reload(&claude_cfg);
        assert_eq!(claude_pool.canonical("claude-opus-4-6-1m", None), "claude-opus-4-6-1m");
        assert!(claude_pool.all()[0].resolve("claude-opus-4-6-1m").is_none());
        assert_eq!(claude_pool.canonical("claude-opus-4.6-1m", None), "claude-opus-4.6-1m");
        assert!(claude_pool.all()[0].resolve("claude-opus-4.6-1m").is_none());

        // 4. Devin-only pool: `knows(Devin, ...)` matches exact catalog names so explicit
        //    dotted `extra-models` entries are never pruned away, and per-account exclusions
        //    and non-fork aliases are enforced per candidate during selection.
        let dir = std::env::temp_dir().join(format!("fusebox-devin-canon-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("devin-a.json"),
            r#"{"type":"devin","session_token":"tok","email":"a@example.invalid"}"#,
        )
        .unwrap();
        let mut devin_cfg = Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
        devin_cfg.extra_models.insert("devin".into(), vec!["gpt-5.5".into()]);
        let devin_pool = Pool::default();
        devin_pool.reload(&devin_cfg);
        assert!(devin_pool.knows(Provider::Devin, "gpt-5-5"));
        assert!(devin_pool.knows(Provider::Devin, "kimi-k3-1-pro"));
        assert!(!devin_pool.knows(Provider::Devin, "gpt-5.5"));
        assert!(!devin_pool.knows(Provider::Devin, "kimi-k3.1-pro"));
        assert_eq!(devin_pool.canonical("gpt-5.5", None), "gpt-5.5");
        assert!(matches!(devin_pool.pick("gpt-5.5", &[], &devin_cfg, None, None, &HashMap::new()), Pick::Ok(..)));

        // Two Devin accounts with `extra-models: {devin: [gpt-5.5]}` where `devin-b` excludes
        // `gpt-5.5`: `pick()` selects `devin-a` and never selects `devin-b`.
        let dir2 = std::env::temp_dir().join(format!("fusebox-devin-two-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(
            dir2.join("devin-a.json"),
            r#"{"type":"devin","session_token":"tok-a","email":"a@example.invalid"}"#,
        )
        .unwrap();
        std::fs::write(
            dir2.join("devin-b.json"),
            r#"{"type":"devin","session_token":"tok-b","email":"b@example.invalid","excluded_models":["gpt-5.5"]}"#,
        )
        .unwrap();
        let mut two_cfg = Config { auth_dir: dir2.to_string_lossy().into(), ..Default::default() };
        two_cfg.extra_models.insert("devin".into(), vec!["gpt-5.5".into()]);
        let two_pool = Pool::default();
        two_pool.reload(&two_cfg);
        let _ = std::fs::remove_dir_all(&dir2);
        assert_eq!(two_pool.canonical("gpt-5.5", None), "gpt-5.5");
        let Pick::Ok(picked_a, picked_model) = two_pool.pick("gpt-5.5", &[], &two_cfg, None, None, &HashMap::new())
        else {
            panic!("expected permitted Devin account devin-a to serve gpt-5.5");
        };
        assert_eq!((picked_a.id.as_str(), picked_model.as_str()), ("file:devin-a.json", "gpt-5.5"));
        assert!(matches!(
            two_pool.pick("gpt-5.5", std::slice::from_ref(&picked_a.id), &two_cfg, None, None, &HashMap::new()),
            Pick::None
        ));

        // 5. Codex + Claude + Gemini + Devin pool:
        //    - dotted `gpt-5.4` routes to Codex; `models/gemini-3.5-flash` routes to Gemini.
        //    - dotted `claude-opus-4.6-1m` stays off Anthropic.
        //    - explicit `devin/gpt-5.5` stays on Devin (and `devin::model_uid` maps dots to hyphens).
        //    - without `extra-models`, Devin never shadows Codex's dotted models.
        //    - with `extra-models: {devin: [gpt-5.5]}`, pruning keeps it and Devin takes overflow
        //      when Codex cools down, while sharing cooldowns across `gpt-5-5` and `gpt-5.5`.
        let both_cfg = Config {
            auth_dir: dir.to_string_lossy().into(),
            codex_api_key: vec![KeyEntry { api_key: "k-codex".into(), ..Default::default() }],
            claude_api_key: vec![KeyEntry { api_key: "k-claude".into(), ..Default::default() }],
            gemini_api_key: vec![KeyEntry { api_key: "k-gemini".into(), ..Default::default() }],
            ..Default::default()
        };
        let both_pool = Pool::default();
        both_pool.reload(&both_cfg);
        assert_eq!(both_pool.canonical("gpt-5.4", None), "gpt-5.4");
        assert_eq!(both_pool.canonical("models/gemini-3.5-flash", None), "gemini-3.5-flash");
        assert_eq!(both_pool.canonical("claude-opus-4.6-1m", None), "claude-opus-4.6-1m");
        assert!(matches!(
            both_pool.pick("claude-opus-4.6-1m", &[], &both_cfg, None, None, &HashMap::new()),
            Pick::None
        ));
        assert_eq!(both_pool.canonical("gpt-5.5", Some(&Only::Provider(Provider::Devin))), "gpt-5.5");
        let devin_acct = both_pool.all().into_iter().find(|a| a.provider == Provider::Devin).unwrap();
        assert!(devin_acct.resolve("gpt-5.5").is_none());
        assert!(devin_acct.resolve("gpt-6.3-astra").is_none());

        let mut overflow_cfg = both_cfg;
        overflow_cfg.extra_models.insert("devin".into(), vec!["gpt-5.5".into()]);
        let overflow_pool = Pool::default();
        overflow_pool.reload(&overflow_cfg);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!overflow_pool.knows(Provider::Devin, "gpt-5.5"));
        let Pick::Ok(first, first_model) =
            overflow_pool.pick("gpt-5.5", &[], &overflow_cfg, None, None, &HashMap::new())
        else {
            panic!("expected Codex for gpt-5.5");
        };
        assert_eq!((first.provider, first_model.as_str()), (Provider::Codex, "gpt-5.5"));
        first.cool(Some("gpt-5.5"), Utc::now() + chrono::Duration::minutes(5), "429");
        let Pick::Ok(fallback, fallback_model) =
            overflow_pool.pick("gpt-5.5", &[], &overflow_cfg, None, None, &HashMap::new())
        else {
            panic!("expected Devin overflow when Codex is cooling down");
        };
        assert_eq!((fallback.provider, fallback_model.as_str()), (Provider::Devin, "gpt-5.5"));

        // Equivalent Devin spellings (`gpt-5-5` and `gpt-5.5`) share cooldowns and rate-limit state.
        let until = Utc::now() + chrono::Duration::minutes(5);
        fallback.rate_limit("gpt-5-5", until, "429");
        assert_eq!(fallback.cooling_until("gpt-5.5"), Some(until));
        assert!(fallback.paused_by_limit("gpt-5.5"));
        assert!(matches!(
            overflow_pool.pick("gpt-5.5", &[], &overflow_cfg, None, None, &HashMap::new()),
            Pick::Cooling(_)
        ));
        fallback.exhaust("gpt-5-5", until, "quota");
        assert_eq!(fallback.exhausted_until("gpt-5.5"), Some(until));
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
            watch_account: None,
            max_concurrent: None,
        };
        let renamed = acct(vec![a(false)]);
        assert_eq!(renamed.resolve("opus").as_deref(), Some("claude-opus-5-5"));
        assert!(renamed.resolve("claude-opus-5-5").is_none());
        assert!(renamed.public_models().contains(&"opus".to_string()));
        let forked = acct(vec![a(true)]);
        assert_eq!(forked.resolve("claude-opus-5-5").as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn handle_auth_failure_atomically_guards_stale_tokens_holds_and_cooldowns() {
        let make_oauth = |access: &str, refresh: &str| Account {
            id: "oauth-1".into(),
            provider: Provider::Codex,
            label: "oauth".into(),
            path: None,
            group: None,
            models: vec![],
            headers: BTreeMap::new(),
            proxy_url: None,
            cred: Arc::new(RwLock::new(Credential::OAuth(OAuth {
                access_token: access.into(),
                refresh_token: refresh.into(),
                ..Default::default()
            }))),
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
            aliases: vec![],
            priority: 0,
            billing: None,
            watch: None,
            watch_account: None,
            max_concurrent: None,
        };
        let until = Utc::now() + chrono::Duration::minutes(10);

        // 1. Stale 401 after rotation: neither cooled nor held out.
        let a = make_oauth("tok-new", "ref-1");
        a.state.lock().refresh_hold = Some(RefreshHold::new("ref-1", "invalid_grant".into()));
        a.handle_auth_failure(401, Some("tok-old"), until, "401: stale", true);
        assert!(a.cooling_until("gpt-6-astra").is_none());
        assert!(!a.held_out());

        // 2. Current-token 401 with refresh hold and allow_refuse=true: held out, not cooled.
        a.handle_auth_failure(401, Some("tok-new"), until, "401: revoked", true);
        assert!(a.held_out());
        assert!(a.cooling_until("gpt-6-astra").is_none());

        // 3. Current-token 401 with refresh hold and allow_refuse=false: cooled, not held out.
        let b = make_oauth("tok-cur", "ref-1");
        b.state.lock().refresh_hold = Some(RefreshHold::new("ref-1", "invalid_grant".into()));
        b.handle_auth_failure(401, Some("tok-cur"), until, "401: revoked", false);
        assert!(!b.held_out());
        assert!(b.cooling_until("gpt-6-astra").is_some());

        // 4. Current-token 403: cooled.
        let c = make_oauth("tok-cur", "ref-1");
        c.handle_auth_failure(403, Some("tok-cur"), until, "403: forbidden", true);
        assert!(c.cooling_until("gpt-6-astra").is_some());

        // 5. API-key account: cooled on 401.
        let api = make_oauth("unused", "");
        *api.cred.write() = Credential::ApiKey { key: "k".into(), base_url: None };
        api.handle_auth_failure(401, None, until, "401: bad key", true);
        assert!(api.cooling_until("gpt-6-astra").is_some());

        // 6. Active `account_on_hold`: concurrent errors (403, quota exhaust, rate limit,
        //    refusal, stall, streaming errors) neither cool nor overwrite the restriction error.
        let held = make_oauth("tok-cur", "ref-1");
        let hold = RefreshHold::new_account_on_hold(
            "ref-1",
            "tok-cur",
            "OAuth endpoint returned HTTP 400 (account_on_hold)".into(),
        );
        let original_err = hold.error_text();
        {
            let mut st = held.state.lock();
            st.set_error(original_err.clone());
            st.refresh_hold = Some(hold);
        }
        held.handle_auth_failure(403, Some("tok-cur"), until, "403: permission_error", true);
        held.exhaust("claude-fable-5-2", until, "Fable weekly limit reached");
        held.rate_limit("claude-opus-5-5", until, "429: limited");
        held.cool(Some("claude-opus-5-5"), until, "500: error");
        held.stall("claude-opus-5-5", until, "stalled");
        held.refuse(until, "credit", 402, "credit");
        held.state.lock().set_temporary_error("502: stream failed", until);
        held.state.lock().set_error("500: stream failed");
        assert!(held.is_account_on_hold());
        assert!(held.held_out());
        assert!(held.cooling_until("claude-opus-5-5").is_none());
        assert!(held.cooling_until("claude-fable-5-2").is_none());
        assert!(held.refusal().is_none());
        assert_eq!(held.state.lock().last_error(Utc::now()), Some(original_err.as_str()));

        // 7. Same-account file reload with a rotated refresh token clears the stale hold
        //    and its error atomically, allowing subsequent errors (like an invalid proxy URL) to show.
        let dir = std::env::temp_dir().join(format!("fusebox-reload-hold-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("claude-reload.json");
        let write = |refresh: &str, proxy: Option<&str>| {
            let mut body = serde_json::json!({
                "type": "claude",
                "email": "reload@example.com",
                "access_token": "tok-1",
                "refresh_token": refresh,
                "expired": (Utc::now() + chrono::Duration::hours(2)).to_rfc3339()
            });
            if let Some(p) = proxy {
                body["proxy_url"] = p.into();
            }
            std::fs::write(&file, body.to_string()).unwrap();
        };
        write("ref-1", None);
        let cfg = Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
        let pool = Pool::default();
        pool.reload(&cfg);
        let acct = pool.all().pop().unwrap();
        let mut hold = RefreshHold::new_account_on_hold(
            "ref-1",
            "tok-1",
            "OAuth endpoint returned HTTP 400 (account_on_hold)".into(),
        );
        {
            let mut st = acct.state.lock();
            st.set_error(hold.error_text());
            hold.error_id = st.last_error_id(Utc::now()).map(String::from);
            st.refresh_hold = Some(hold);
        }
        assert!(acct.is_account_on_hold());
        // Rotate refresh token on disk (same email/identity) with an invalid proxy_url.
        write("ref-2", Some("not a valid proxy url"));
        pool.reload(&cfg);
        let reloaded = pool.all().pop().unwrap();
        assert!(!reloaded.is_account_on_hold(), "reload must clear stale hold");
        assert!(reloaded.state.lock().refresh_hold.is_none());
        assert!(
            reloaded.state.lock().last_error(Utc::now()).is_some_and(|e| !e.contains("account_on_hold")),
            "reload must allow new config/proxy errors to be displayed: {:?}",
            reloaded.state.lock().last_error(Utc::now())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn has_available_model_tracks_models_pauses_unoffered_and_model_scoped_quota() {
        let dir = std::env::temp_dir().join(format!("fusebox-avail-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let until = Utc::now() + chrono::Duration::minutes(10);

        // 1. Compat account with no models is never ready.
        let pool = Pool::default();
        pool.reload(&Config {
            auth_dir: dir.to_string_lossy().into(),
            openai_compatibility: vec![crate::config::CompatEntry {
                name: "empty".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert!(pool.all()[0].availability() != Availability::Ready);

        // 2. Two models: pausing one keeps it ready; pausing both makes it unready; unpausing one restores it.
        pool.reload(&Config {
            auth_dir: dir.to_string_lossy().into(),
            openai_compatibility: vec![crate::config::CompatEntry {
                name: "pair".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                models: vec![
                    ModelAlias { name: "m-a".into(), alias: None },
                    ModelAlias { name: "m-b".into(), alias: None },
                ],
                ..Default::default()
            }],
            ..Default::default()
        });
        let compat = pool.all().pop().unwrap();
        assert!(compat.availability() == Availability::Ready);
        compat.rate_limit("m-a", until, "429");
        assert!(compat.availability() == Availability::Ready, "m-b is still routable");
        compat.rate_limit("m-b", until, "429");
        assert!(compat.availability() != Availability::Ready, "all models paused means not ready");
        compat.state.lock().cooldowns.remove("m-a");
        assert!(compat.availability() == Availability::Ready, "unpausing one model restores readiness");

        // 3. Marking all public models unoffered (404) makes it unready until offers_again().
        compat.not_offered(compat.attempt_epoch(), "m-a", until, "404");
        compat.not_offered(compat.attempt_epoch(), "m-b", until, "404");
        assert!(compat.availability() != Availability::Ready);
        compat.offers_again();
        assert!(compat.availability() == Availability::Ready);

        // 4. Disabled and full-account pause ("*") make it unready.
        compat.state.lock().disabled = true;
        assert!(compat.availability() != Availability::Ready);
        compat.state.lock().disabled = false;
        compat.cool(None, until, "403");
        assert!(compat.availability() != Availability::Ready);
        compat.state.lock().cooldowns.clear();
        assert!(compat.availability() == Availability::Ready);

        // 5. Model-scoped quota window exhausting the only served model family makes it unready.
        pool.reload(&Config {
            auth_dir: dir.to_string_lossy().into(),
            claude_api_key: vec![crate::config::KeyEntry {
                api_key: "claude-opus-only".into(),
                models: vec![ModelAlias { name: "claude-opus-5-5".into(), alias: None }],
                ..Default::default()
            }],
            ..Default::default()
        });
        let claude = pool.all().pop().unwrap();
        assert!(claude.availability() == Availability::Ready);
        claude.state.lock().set_quota(
            vec![crate::quota::Window {
                name: "week".into(),
                used: 100.0,
                resets_at: Some(until),
                model: Some("sonnet".into()),
            }],
            None,
        );
        assert!(claude.availability() == Availability::Ready, "sonnet window does not block opus model");
        claude.state.lock().set_quota(
            vec![crate::quota::Window {
                name: "week".into(),
                used: 100.0,
                resets_at: Some(until),
                model: Some("opus".into()),
            }],
            None,
        );
        assert!(claude.availability() != Availability::Ready, "exhausted opus window blocks opus-only account");
        claude.state.lock().set_quota(
            vec![crate::quota::Window {
                name: "week".into(),
                used: 50.0,
                resets_at: Some(until),
                model: Some("opus".into()),
            }],
            None,
        );
        assert!(claude.availability() == Availability::Ready, "clearing opus exhaustion restores availability");

        // 6. Antigravity family quota cooldowns and model-family Limits respect resolved families.
        std::fs::write(
            dir.join("antigravity-a.json"),
            serde_json::json!({
                "type": "antigravity",
                "access_token": "tok",
                "refresh_token": "ref",
                "project_id": "p"
            })
            .to_string(),
        )
        .unwrap();
        pool.reload(&Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() });
        let ag = pool.get("file:antigravity-a.json").unwrap();
        *ag.discovered.write() = vec!["gemini-4-neon-high".into(), "gemini-4-neon-low".into()];
        assert!(ag.availability() == Availability::Ready);
        ag.exhaust_antigravity_family(ag.attempt_epoch(), "gemini-4-neon-high", until, "quota spent");
        assert!(ag.availability() != Availability::Ready, "family quota cooldown covers sibling gemini-4-neon-low");
        // Adding a model in another quota family makes the account routable again.
        ag.discovered.write().push("claude-opus-5-5-high".into());
        assert!(ag.availability() == Availability::Ready);
        // Exhausting that family via a scoped Limit makes the whole account unready again.
        ag.state.lock().quota.limits.push(crate::quota::Limit {
            id: "antigravity:3p".into(),
            name: "Claude and GPT · week".into(),
            scope: crate::quota::Scope::ModelFamilies(vec!["claude-".into()]),
            used_percent: Some(100.0),
            used: None,
            limit: None,
            remaining: None,
            unit: None,
            unlimited: None,
            enabled: Some(true),
            resets_at: Some(until),
        });
        assert!(ag.availability() != Availability::Ready);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
