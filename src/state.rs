use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use tokio::sync::broadcast;

use crate::accounts::Pool;
use crate::config::Config;
use crate::ir::Usage;

pub struct App {
    cfg: ArcSwap<Config>,
    pub cfg_path: PathBuf,
    pub config_write: Mutex<()>,
    /// Startup settings remain separate from hot-reloaded settings.
    pub startup_config: Config,
    pub pool: Pool,
    pub sessions: Arc<crate::affinity::Sessions>,
    pub refresh_tasks: crate::oauth::RefreshTasks,
    pub http: Http,
    pub stats: Stats,
    pub embedding_cache: Mutex<crate::embeddings::Cache>,
    pub usage: Option<crate::usage::store::Store>,
    pub usage_error: Option<String>,
    pub logins: Mutex<HashMap<String, crate::mgmt::Login>>,
    pub reset_quotes: Mutex<HashMap<String, crate::banked_resets::Quote>>,
    pub push: crate::push::Push,
    /// Model lists fetched from Claude and Codex, and removed dashboard additions.
    pub models: crate::discovery::Store,
    #[cfg(test)]
    pub reset_test_origin: Mutex<Option<String>>,
    #[cfg(test)]
    pub window_starter_test_origin: Mutex<Option<String>>,
    /// Turned on for the rest of the process if ChatGPT Codex rejects zstd-compressed requests.
    pub codex_compression_disabled: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub codex_compression_test_origin: Mutex<Option<String>>,
    #[cfg(test)]
    pub codex_compression_calls: std::sync::atomic::AtomicUsize,
    /// `account id + origin` pairs whose Anthropic endpoint refused a gzip-compressed
    /// request: they get uncompressed requests until `claude-request-compression` is
    /// turned on again.
    pub claude_compression_rejected: Mutex<std::collections::HashSet<String>>,
    /// Lets tests compress Claude requests to a local server.
    #[cfg(test)]
    pub claude_compression_test_origin: Mutex<Option<String>>,
    /// Which Claude account made each advisor tool call, for cross-account failover.
    pub advisor_owners: Arc<AdvisorOwners>,
    /// Which Antigravity account emitted each `thoughtSignature` (SHA-256 keyed, 8,192 entries, 24h TTL).
    pub ag_signatures: Arc<SignatureOwners>,
    /// Pool-wide pause deadline for direct-proxy Antigravity accounts after a `TOS_VIOLATION*`
    /// 403 when `antigravity-tos-pause-seconds > 0`.
    pub antigravity_tos_pause_until: Mutex<Option<DateTime<Utc>>>,
    /// Where tests send Claude's account profile reads.
    #[cfg(test)]
    pub claude_profile_test_url: Mutex<Option<String>>,
    /// Where tests send Sign in with ChatGPT's token requests.
    #[cfg(test)]
    pub siwc_token_test_url: Mutex<Option<String>>,
    /// How long a test's refreshes wait for a credential file lock another holder keeps.
    #[cfg(test)]
    pub credential_lock_test_wait: Mutex<Option<std::time::Duration>>,
    pub started: DateTime<Utc>,
    pub live: broadcast::Sender<String>,
    /// Hash of the last model list dashboards were told about.
    pub models_fingerprint: std::sync::atomic::AtomicU64,
    /// The dashboard ticker starts with the first dashboard connection.
    pub live_ticker: std::sync::atomic::AtomicBool,
    /// Ignore our own writes to the auth dir in the file watcher.
    quiet_until: AtomicI64,
    /// Fired when the server starts shutting down, so long-lived sockets can close cleanly.
    pub shutdown: tokio_util::sync::CancellationToken,
    /// Fired when the time requests get to finish at shutdown runs out: those still open
    /// end here, so what they used is recorded before the usage database is saved.
    pub cutoff: tokio_util::sync::CancellationToken,
    /// Named clients' request rates and spend, for their limits.
    pub clients: crate::policy::Clients,
    pub admission: Arc<crate::admission::Admission>,
    /// Wrong management keys per address, for the lockout.
    pub key_guesses: crate::mgmt::Guesses,
    /// Where client keys are used from, and what is connected now.
    pub addresses: Arc<crate::addresses::Addresses>,
    /// Live activity reported by collectors (e.g. T3 Code active runs and turns).
    pub collector_live: crate::watch::CollectorLive,
    /// What usage usually looks like, for the forecast.
    pub forecast: crate::forecast::Cache,
}

/// Which Claude account made each advisor tool call. Advisor blocks are encrypted for
/// that account, so a conversation that moves to another account drops them (see
/// `upstream::strip_foreign_advisor_blocks`). Bounded and least-recently-used first;
/// an entry lives a day past its last use, and the first account to claim an id keeps it.
pub struct AdvisorOwners {
    inner: Mutex<AdvisorInner>,
    limit: usize,
    ttl: Duration,
}

#[derive(Default)]
#[cfg_attr(test, derive(Clone, Debug, PartialEq))]
struct AdvisorInner {
    /// id -> (owner account, expiry, position in `order`)
    entries: HashMap<String, (String, std::time::Instant, u64)>,
    order: std::collections::BTreeMap<u64, String>,
    next: u64,
}

impl Default for AdvisorOwners {
    fn default() -> Self {
        Self::new(4096, Duration::from_secs(24 * 3600))
    }
}

impl AdvisorOwners {
    pub fn new(limit: usize, ttl: Duration) -> Self {
        Self { inner: Mutex::default(), limit: limit.max(1), ttl }
    }

    /// The account that made advisor call `id`, if it is known; a hit keeps it a day longer.
    pub fn lookup(&self, id: &str) -> Option<String> {
        if crate::upstream::is_inspecting() {
            return self.peek(id);
        }
        self.lookup_at(id, std::time::Instant::now())
    }

    /// Inspect live ownership without refreshing or evicting any entry.
    pub fn peek(&self, id: &str) -> Option<String> {
        let inner = self.inner.lock();
        let (owner, expires, _) = inner.entries.get(id)?;
        (std::time::Instant::now() < *expires).then(|| owner.clone())
    }

    pub fn lookup_at(&self, id: &str, now: std::time::Instant) -> Option<String> {
        let mut inner = self.inner.lock();
        let inner = &mut *inner;
        let (owner, expires, position) = inner.entries.get_mut(id)?;
        if now >= *expires {
            let position = *position;
            inner.order.remove(&position);
            inner.entries.remove(id);
            return None;
        }
        *expires = now + self.ttl;
        let owner = owner.clone();
        inner.order.remove(&*position);
        *position = inner.next;
        inner.order.insert(inner.next, id.to_string());
        inner.next += 1;
        Some(owner)
    }

    /// Records that `owner` made advisor call `id`, unless a live entry already says who did.
    pub fn remember(&self, id: &str, owner: &str) {
        self.remember_at(id, owner, std::time::Instant::now());
    }

    pub fn remember_at(&self, id: &str, owner: &str, now: std::time::Instant) {
        let id = id.trim();
        if id.is_empty() || owner.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        let inner = &mut *inner;
        if let Some((_, expires, position)) = inner.entries.get(id) {
            if now < *expires {
                return;
            }
            let position = *position;
            inner.order.remove(&position);
        }
        let position = inner.next;
        inner.next += 1;
        inner.entries.insert(id.to_string(), (owner.to_string(), now + self.ttl, position));
        inner.order.insert(position, id.to_string());
        while inner.entries.len() > self.limit {
            let Some((_, oldest)) = inner.order.pop_first() else { break };
            inner.entries.remove(&oldest);
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Which Antigravity account emitted each `thoughtSignature`, keyed by `SHA-256(signature)` so
/// raw cryptographic signatures are never stored in memory. Bounded LRU with 24h TTL.
pub struct SignatureOwners {
    inner: Mutex<SignatureInner>,
    limit: usize,
    ttl: Duration,
}

#[derive(Default)]
#[cfg_attr(test, derive(Clone, Debug, PartialEq))]
struct SignatureInner {
    /// SHA-256(signature) -> (owner account id, expiry, position in `order`)
    entries: HashMap<[u8; 32], (String, std::time::Instant, u64)>,
    order: std::collections::BTreeMap<u64, [u8; 32]>,
    next: u64,
}

impl Default for SignatureOwners {
    fn default() -> Self {
        Self::new(8192, Duration::from_secs(24 * 3600))
    }
}

impl SignatureOwners {
    pub fn new(limit: usize, ttl: Duration) -> Self {
        Self { inner: Mutex::default(), limit: limit.max(1), ttl }
    }

    fn key(signature: &str) -> Option<[u8; 32]> {
        let sig = signature.trim();
        if sig.is_empty() || sig == crate::antigravity::SKIP_THOUGHT_SIGNATURE {
            return None;
        }
        Some(<sha2::Sha256 as sha2::Digest>::digest(sig.as_bytes()).into())
    }

    /// Returns the account that emitted `signature`, if known; a hit refreshes its TTL and LRU rank.
    pub fn lookup(&self, signature: &str) -> Option<String> {
        if crate::upstream::is_inspecting() {
            return self.peek(signature);
        }
        self.lookup_at(signature, std::time::Instant::now())
    }

    /// Inspect live ownership without refreshing or evicting any entry.
    pub fn peek(&self, signature: &str) -> Option<String> {
        let inner = self.inner.lock();
        let (owner, expires, _) = inner.entries.get(&Self::key(signature)?)?;
        (std::time::Instant::now() < *expires).then(|| owner.clone())
    }

    pub fn lookup_at(&self, signature: &str, now: std::time::Instant) -> Option<String> {
        let key = Self::key(signature)?;
        let mut inner = self.inner.lock();
        let inner = &mut *inner;
        let (owner, expires, position) = inner.entries.get_mut(&key)?;
        if now >= *expires {
            let position = *position;
            inner.order.remove(&position);
            inner.entries.remove(&key);
            return None;
        }
        *expires = now + self.ttl;
        let owner = owner.clone();
        inner.order.remove(&*position);
        *position = inner.next;
        inner.order.insert(inner.next, key);
        inner.next += 1;
        Some(owner)
    }

    /// Records that `owner` emitted `signature`, unless a live entry already recorded an owner.
    pub fn remember(&self, signature: &str, owner: &str) {
        self.remember_at(signature, owner, std::time::Instant::now());
    }

    pub fn remember_at(&self, signature: &str, owner: &str, now: std::time::Instant) {
        let Some(key) = Self::key(signature) else { return };
        if owner.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        let inner = &mut *inner;
        if let Some((_, expires, position)) = inner.entries.get(&key) {
            if now < *expires {
                return;
            }
            let position = *position;
            inner.order.remove(&position);
        }
        let position = inner.next;
        inner.next += 1;
        inner.entries.insert(key, (owner.to_string(), now + self.ttl, position));
        inner.order.insert(position, key);
        while inner.entries.len() > self.limit {
            let Some((_, oldest)) = inner.order.pop_first() else { break };
            inner.entries.remove(&oldest);
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl App {
    pub fn new(cfg: Config, cfg_path: PathBuf) -> Arc<Self> {
        let pool = Pool::default();
        pool.reload(&cfg);
        pool.restore_cooldowns(&crate::accounts::Cooldowns::load(
            &cfg.auth_dir().join(crate::accounts::COOLDOWNS_FILE),
        ));
        pool.restore_attributions(crate::attribution::Saved::load(&cfg.auth_dir().join(crate::attribution::FILE)));
        crate::quota::Saved::load(&cfg.auth_dir().join(crate::quota::SAVED_FILE)).restore(&pool);
        let (live, _) = broadcast::channel(512);
        let sessions = Arc::new(crate::affinity::Sessions::load(&cfg.auth_dir(), cfg.session_affinity_idle_seconds));
        let push = crate::push::Push::load(&cfg.auth_dir());
        let addresses = Arc::new(crate::addresses::Addresses::load(&cfg.auth_dir()));
        let models = crate::discovery::Store::load(&cfg.auth_dir());
        models.apply(&pool);
        // Tests opt in with an explicit isolated database; never touch a user's default DB.
        let usage_enabled = cfg.usage.enabled && (!cfg!(test) || cfg.usage.database.is_some());
        let (usage, usage_error) = if usage_enabled {
            match crate::usage::store::Store::open_configured(
                &crate::usage::database_path(&cfg, &cfg_path),
                cfg.usage.queue_capacity,
                crate::usage::store::RetentionPolicy {
                    retention_days: cfg.usage.retention_days,
                    totals_retention_days: cfg.usage.totals_retention_days,
                    max_bytes: cfg.usage.max_database_mb.saturating_mul(1_000_000),
                    min_retention_days: cfg.usage.min_retention_days,
                },
                cfg.usage.pricing_overrides.as_deref().map(std::path::Path::new),
            ) {
                Ok(store) => (Some(store), None),
                Err(_) => {
                    tracing::error!("usage database unavailable; proxy remains available with an analytics gap");
                    (
                        None,
                        Some("Usage database unavailable; check file access, disk space and migration version".into()),
                    )
                }
            }
        } else {
            (None, None)
        };
        // Read the system's TLS roots now, not on the first request's worker thread.
        crate::tls::warm();
        let clients = crate::policy::Clients::new(usage.clone());
        crate::clients::configure(&cfg.client_identities);
        Arc::new(Self {
            usage,
            usage_error,
            http: Http::new(&cfg.proxy_url),
            startup_config: cfg.clone(),
            cfg: ArcSwap::from_pointee(cfg),
            cfg_path,
            config_write: Mutex::new(()),
            pool,
            sessions,
            refresh_tasks: Default::default(),
            stats: Stats::default(),
            embedding_cache: Default::default(),
            logins: Mutex::new(HashMap::new()),
            reset_quotes: Mutex::new(HashMap::new()),
            push,
            models,
            #[cfg(test)]
            reset_test_origin: Mutex::new(None),
            #[cfg(test)]
            window_starter_test_origin: Mutex::new(None),
            codex_compression_disabled: Default::default(),
            #[cfg(test)]
            codex_compression_test_origin: Mutex::new(None),
            #[cfg(test)]
            codex_compression_calls: Default::default(),
            claude_compression_rejected: Default::default(),
            #[cfg(test)]
            claude_compression_test_origin: Mutex::new(None),
            advisor_owners: Default::default(),
            ag_signatures: Default::default(),
            antigravity_tos_pause_until: Mutex::new(None),
            #[cfg(test)]
            claude_profile_test_url: Mutex::new(None),
            #[cfg(test)]
            siwc_token_test_url: Mutex::new(None),
            #[cfg(test)]
            credential_lock_test_wait: Mutex::new(None),
            started: Utc::now(),
            live,
            models_fingerprint: Default::default(),
            live_ticker: Default::default(),
            quiet_until: AtomicI64::new(0),
            shutdown: Default::default(),
            cutoff: Default::default(),
            clients,
            admission: Default::default(),
            key_guesses: Default::default(),
            addresses,
            collector_live: Default::default(),
            forecast: Default::default(),
        })
    }

    pub fn cfg(&self) -> Arc<Config> {
        self.cfg.load_full()
    }

    pub fn set_config(&self, cfg: Config) {
        let prev = self.cfg();
        let reset_embedding_cache = prev.embeddings != cfg.embeddings;
        let reenable_compression = !prev.codex_request_compression && cfg.codex_request_compression;
        let reenable_claude_compression = !prev.claude_request_compression && cfg.claude_request_compression;
        let clear_ag_tos_pause = cfg.antigravity_tos_pause_seconds == 0;
        crate::clients::configure(&cfg.client_identities);
        self.http.set_default_proxy(&cfg.proxy_url);
        self.pool.reload(&cfg);
        self.models.apply(&self.pool);
        self.retain_account_pools();
        self.cfg.store(Arc::new(cfg));
        if reset_embedding_cache {
            self.embedding_cache.lock().clear();
        }
        if reenable_compression {
            self.codex_compression_disabled.store(false, Ordering::Relaxed);
        }
        if reenable_claude_compression {
            self.claude_compression_rejected.lock().clear();
        }
        if clear_ag_tos_pause {
            *self.antigravity_tos_pause_until.lock() = None;
        }
        self.broadcast("accounts", serde_json::Value::Null);
    }

    /// Arms the pool-wide Antigravity direct-proxy TOS pause until `now + seconds`,
    /// extending any shorter existing deadline. Returns `None` when disabled (`seconds == 0`).
    pub fn arm_antigravity_tos_pause(&self, seconds: u64) -> Option<DateTime<Utc>> {
        if seconds == 0 {
            return None;
        }
        let deadline = Utc::now().checked_add_signed(chrono::Duration::seconds(seconds.min(30 * 86_400) as i64))?;
        let mut guard = self.antigravity_tos_pause_until.lock();
        let next = guard.map_or(deadline, |prev| prev.max(deadline));
        *guard = Some(next);
        Some(next)
    }

    /// Active pool-wide pause deadline for direct-proxy Antigravity accounts, clearing
    /// expired deadlines automatically.
    pub fn antigravity_tos_paused_until(&self) -> Option<DateTime<Utc>> {
        let now = Utc::now();
        let mut guard = self.antigravity_tos_pause_until.lock();
        match *guard {
            Some(until) if until > now => Some(until),
            Some(_) => {
                *guard = None;
                None
            }
            None => None,
        }
    }

    pub fn reload_accounts(&self) {
        self.pool.reload(&self.cfg());
        self.models.apply(&self.pool);
        self.retain_account_pools();
        self.broadcast("accounts", serde_json::Value::Null);
    }

    fn retain_account_pools(&self) {
        self.http.retain_accounts(&self.pool.all());
    }

    pub fn suppress_reload(&self) {
        self.quiet_until.store(Utc::now().timestamp() + 3, Ordering::Relaxed);
    }

    pub fn reload_suppressed(&self) -> bool {
        Utc::now().timestamp() < self.quiet_until.load(Ordering::Relaxed)
    }

    pub fn broadcast(&self, kind: &str, data: impl Serialize) {
        /// `{"type":…,"data":…}`, written straight from `data` instead of through a `Value` tree.
        #[derive(Serialize)]
        struct Message<'a, T> {
            r#type: &'a str,
            data: T,
        }
        if self.live.receiver_count() > 0 {
            let msg = serde_json::to_string(&Message { r#type: kind, data }).expect("live messages serialize");
            let _ = self.live.send(msg);
            // Every path that changes the model list (config, sign-ins, discovery)
            // already announces account changes; tell dashboards about models only
            // when the list they read actually changed.
            if kind == "accounts" {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                crate::mgmt::model_list(self).to_string().hash(&mut hasher);
                let fingerprint = hasher.finish();
                if self.models_fingerprint.swap(fingerprint, Ordering::Relaxed) != fingerprint {
                    let _ = self.live.send(r#"{"type":"models","data":null}"#.to_string());
                }
            }
        }
    }
}

// ------------------------------------------------------------------------ http

pub struct Http {
    default_proxy: Mutex<String>,
    /// Read on every upstream request; written only when a new pool is built.
    clients: RwLock<HashMap<ClientPool, reqwest::Client>>,
    account_tls: Mutex<HashMap<AccountPool, Arc<crate::tls::AccountTls>>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct AccountPool {
    id: String,
    identity: String,
    epoch: u64,
}

impl AccountPool {
    fn new(acct: &crate::accounts::Account) -> Self {
        // An invalidated old allocation still holds its original credentials.
        // Read separately: snapshot/publication take state before credentials.
        let identity = acct.cred.read().identity(acct.provider);
        let epoch = acct.state.lock().identity_epoch;
        Self { id: acct.id.clone(), identity, epoch }
    }
}

#[derive(PartialEq, Eq, Hash)]
struct ClientPool {
    proxy: String,
    account: Option<AccountPool>,
    http1: bool,
    reset: bool,
    control: bool,
}

/// How long a TCP connection may be silent before the OS checks it is still alive,
/// then how often it asks and how many unanswered checks close it. A connection
/// dropped by a NAT or load balancer is found in about a minute instead of waiting
/// for the next request to hang until the read timeout.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_RETRIES: u32 = 3;

impl Http {
    fn new(proxy: &str) -> Self {
        Self {
            default_proxy: Mutex::new(proxy.to_string()),
            clients: RwLock::new(HashMap::new()),
            account_tls: Mutex::new(HashMap::new()),
        }
    }

    fn set_default_proxy(&self, proxy: &str) {
        *self.default_proxy.lock() = proxy.to_string();
    }

    /// Client for the given proxy (falls back to the configured default).
    pub fn client(&self, proxy: Option<&str>) -> reqwest::Client {
        self.build(proxy, Sharing::Shared, false, false)
    }

    /// Short, bounded requests for credentials, discovery and usage data.
    pub fn control(&self, proxy: Option<&str>) -> reqwest::Client {
        self.build(proxy, Sharing::Shared, false, true)
    }

    pub fn control_for_account(&self, acct: &crate::accounts::Account) -> reqwest::Client {
        self.build(acct.proxy_url.as_deref(), Sharing::for_account(acct), false, true)
    }

    /// Spending requests must never follow redirects or retry in the HTTP layer.
    #[cfg(test)]
    pub fn for_reset(&self, proxy: Option<&str>) -> reqwest::Client {
        self.build(proxy, Sharing::Shared, true, false)
    }

    pub fn reset_for_account(&self, acct: &crate::accounts::Account) -> reqwest::Client {
        self.build(acct.proxy_url.as_deref(), Sharing::for_account(acct), true, false)
    }

    /// Each signed-in subscription gets its own connections, as its own CLI would:
    /// requests for different accounts never share one HTTP/2 connection. Antigravity
    /// accounts use HTTP/1.1, as the IDE does; Google's backend treats shared HTTP/2
    /// connections less kindly. Meta subscriptions use HTTP/1.1 too, and close idle
    /// connections after a minute, before Meta's edge drops them. API keys share a
    /// pool per proxy.
    pub fn for_account(&self, acct: &crate::accounts::Account) -> reqwest::Client {
        self.build(acct.proxy_url.as_deref(), Sharing::for_account(acct), false, false)
    }

    /// WebSocket TLS uses the same account-owned tickets as its HTTP clients.
    pub fn websocket_tls_for_account(&self, acct: &crate::accounts::Account) -> Arc<rustls::ClientConfig> {
        self.tls_for_account(&AccountPool::new(acct)).websocket()
    }

    fn tls_for_account(&self, account: &AccountPool) -> Arc<crate::tls::AccountTls> {
        let mut stores = self.account_tls.lock();
        stores.retain(|key, _| key.id != account.id || key == account);
        stores.entry(account.clone()).or_insert_with(|| Arc::new(crate::tls::AccountTls::new())).clone()
    }

    /// Drop removed accounts and obsolete identities, including TLS tickets.
    pub fn retain_accounts(&self, accounts: &[Arc<crate::accounts::Account>]) {
        let default_proxy = self.default_proxy.lock().clone();
        let current: HashMap<_, _> = accounts
            .iter()
            .map(|a| {
                let proxy = a.proxy_url.as_deref().filter(|p| !p.is_empty()).unwrap_or(&default_proxy).to_string();
                (AccountPool::new(a), proxy)
            })
            .collect();
        self.clients.write().retain(|key, _| {
            key.account.as_ref().is_none_or(|a| current.get(a).is_some_and(|proxy| proxy == &key.proxy))
        });
        self.account_tls.lock().retain(|key, _| current.contains_key(key));
    }

    fn build(&self, proxy: Option<&str>, pool: Sharing, reset: bool, control: bool) -> reqwest::Client {
        let proxy =
            proxy.filter(|p| !p.is_empty()).map(String::from).unwrap_or_else(|| self.default_proxy.lock().clone());
        let account = match pool {
            Sharing::Shared => None,
            Sharing::Account(acct) | Sharing::Http1(acct, _) => Some(AccountPool::new(acct)),
        };
        let (http1, idle) = pool.transport();
        let key = ClientPool { proxy: proxy.clone(), account, http1, reset, control };
        if let Some(c) = self.clients.read().get(&key) {
            return c.clone();
        }
        let mut clients = self.clients.write();
        // Another request may have built it between the two locks.
        if let Some(c) = clients.get(&key) {
            return c.clone();
        }
        if let Some(account) = &key.account {
            clients.retain(|key, _| key.account.as_ref().is_none_or(|old| old.id != account.id || old == account));
        }
        let tls = match &key.account {
            Some(account) => self.tls_for_account(account).http(http1),
            None => crate::tls::http(http1),
        };
        let mut b = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(600))
            .pool_idle_timeout(idle)
            .tcp_keepalive(KEEPALIVE_IDLE)
            .tcp_keepalive_interval(KEEPALIVE_INTERVAL)
            .tcp_keepalive_retries(KEEPALIVE_RETRIES);
        if control {
            b = b
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(30))
                .timeout(Duration::from_secs(30));
        }
        if reset {
            b = b.retry(reqwest::retry::never());
        }
        if proxy == "direct" || proxy == "none" {
            // CLIProxyAPI's spelling for "no proxy, not even the default one".
            b = b.no_proxy();
        } else if !proxy.is_empty() {
            match crate::config::check_proxy_url(&proxy)
                .and_then(|_| reqwest::Proxy::all(&proxy).map_err(|e| e.to_string()))
            {
                Ok(p) => b = b.proxy(p),
                Err(e) => {
                    // Never fall back to a direct connection: send everything to an
                    // address that can't resolve, so each request fails and says why.
                    tracing::error!("unusable proxy, so requests through it fail: {e}");
                    b = b.proxy(reqwest::Proxy::all("http://invalid-proxy-url.invalid:9").expect("static proxy"));
                }
            }
        }
        if http1 {
            b = b.http1_only();
        }
        let c = b.build().expect("http client");
        clients.insert(key, c.clone());
        c
    }
}

/// Which connection pool a client draws from.
#[derive(Clone, Copy)]
enum Sharing<'a> {
    Shared,
    /// One account's own HTTP/2-capable pool.
    Account(&'a crate::accounts::Account),
    /// One account's own HTTP/1.1 pool, and how long an idle connection stays open.
    Http1(&'a crate::accounts::Account, Duration),
}

/// How long an idle pooled connection stays open, unless its provider needs another time.
const POOL_IDLE: Duration = Duration::from_secs(90);
/// Antigravity's IDE keeps its HTTP/1.1 connections open for a long time.
const ANTIGRAVITY_POOL_IDLE: Duration = Duration::from_secs(200);
/// Meta's edge closes idle connections sooner, so a reused one would fail mid-request.
const META_POOL_IDLE: Duration = Duration::from_secs(60);

impl<'a> Sharing<'a> {
    fn for_account(acct: &'a crate::accounts::Account) -> Self {
        match acct.provider {
            crate::accounts::Provider::Antigravity => Self::Http1(acct, ANTIGRAVITY_POOL_IDLE),
            crate::accounts::Provider::Meta if acct.is_oauth() => Self::Http1(acct, META_POOL_IDLE),
            _ if acct.is_oauth() => Self::Account(acct),
            _ => Self::Shared,
        }
    }

    /// Whether the pool speaks only HTTP/1.1, and how long its idle connections stay open.
    fn transport(self) -> (bool, Duration) {
        match self {
            Self::Http1(_, idle) => (true, idle),
            Self::Shared | Self::Account(_) => (false, POOL_IDLE),
        }
    }
}

// ----------------------------------------------------------------------- stats

#[derive(Debug, Clone, Serialize)]
pub struct RoutingAttempt {
    pub provider: &'static str,
    pub started_at: DateTime<Utc>,
    pub elapsed_ms: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub attempt_id: Option<String>,
    pub account_id: String,
    pub model: Option<String>,
    pub account: String,
    pub reason: &'static str,
    pub previous_account: Option<String>,
    /// Only fixed public host names or "custom". No part of a configured URL
    /// (which can include a tenant name or a credential) is retained.
    pub destination: Option<&'static str>,
    pub transport: Option<&'static str>,
    pub status: Option<u16>,
    pub failure: Option<&'static str>,
}

impl RoutingAttempt {
    pub fn new(account: &crate::accounts::Account, model: &str) -> Self {
        // A custom route can use a path as a model. Only keep plain model IDs.
        let plain = (1..=128).contains(&model.len())
            && model.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_' | b':'));
        Self {
            provider: account.provider.as_str(),
            started_at: Utc::now(),
            elapsed_ms: None,
            ttft_ms: None,
            attempt_id: None,
            account_id: account.id.clone(),
            model: plain.then(|| model.to_owned()),
            account: account.label.clone(),
            reason: "",
            previous_account: None,
            destination: None,
            transport: None,
            status: None,
            failure: None,
        }
    }

    pub fn selected(selection: &crate::affinity::Selected) -> Self {
        Self {
            reason: selection.reason,
            previous_account: selection.previous_account.clone(),
            ..Self::new(&selection.account, &selection.model)
        }
    }

    pub fn destination(url: &str) -> &'static str {
        const PUBLIC: &[&str] = &[
            "api.anthropic.com",
            "api.openai.com",
            "chatgpt.com",
            "chat.openai.com",
            "generativelanguage.googleapis.com",
            "aiplatform.googleapis.com",
            "daily-cloudcode-pa.googleapis.com",
            "cloudcode-pa.googleapis.com",
            "api.kimi.com",
            "api.kimi.ai",
            "api.meta.ai",
            "api.x.ai",
            "cli-chat-proxy.grok.com",
            "server.codeium.com",
        ];
        let Ok(parsed) = url::Url::parse(url) else { return "custom" };
        let Some(host) = parsed.host_str() else { return "custom" };
        if host.ends_with("-aiplatform.googleapis.com")
            || (host.starts_with("aiplatform.") && host.ends_with(".rep.googleapis.com"))
        {
            return "aiplatform.googleapis.com";
        }
        PUBLIC.iter().copied().find(|h| *h == host).unwrap_or("custom")
    }
}

/// A snapshot of this request's eligible pool, never sent to callers.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Unavailable {
    /// A pool can be blocked before any attempt identifies the provider.
    pub provider: Option<&'static str>,
    pub counts: std::collections::BTreeMap<&'static str, usize>,
    pub earliest_retry: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RequestLog {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<Unavailable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    pub id: u64,
    pub ts: DateTime<Utc>,
    pub client: &'static str,
    /// The client program, when its User-Agent names one (Claude Code, Codex, an SDK).
    pub client_app: Option<&'static str>,
    /// Where the request came from; see `source`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::source::Source>,
    /// The client key's usage id (a named client's id, or a shared key's hash) and the
    /// name it goes by.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_label: Option<String>,
    pub provider: String,
    pub model: String,
    pub account: String,
    /// Id of the account that answered (empty when none was tried).
    pub account_id: String,
    /// Client-scoped fingerprint; never the client's raw session ID or API key.
    pub session_id: Option<String>,
    pub session_source: Option<&'static str>,
    pub routing_strategy: crate::config::Routing,
    pub routing_reason: Option<&'static str>,
    pub routing_warning: Option<&'static str>,
    pub routing_attempts: Vec<RoutingAttempt>,
    /// Requested and effective cache controls; contains no prompt text or keys.
    pub cache_policy: Option<crate::cache::Policy>,
    /// Sanitized provider-reported cache outcome; absence is not a cache hit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_diagnostics: Option<crate::cache::Diagnostics>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub control_downgrades: Vec<&'static str>,
    pub status: u16,
    pub latency_ms: u64,
    pub ttft_ms: Option<u64>,
    /// The speed tier the call ran at (`fast`, `ultrafast`); standard is left out.
    #[serde(skip_serializing_if = "is_standard")]
    pub speed: &'static str,
    /// Streaming time after the first content, when it measures output speed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_ms: Option<u64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_tokens: u64,
    /// Whether provider usage is final, an observed lower bound, or absent.
    pub usage_completeness: &'static str,
    pub failure_kind: Option<&'static str>,
    pub stream: bool,
    pub transport: &'static str,
    pub attempts: u32,
    /// Planned provider chunks are distinct from account retries.
    pub chunks: u32,
    pub error: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Totals {
    pub requests: u64,
    pub ok: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub usage_missing: u64,
    pub usage_partial: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_tokens: u64,
}

fn is_standard(speed: &&'static str) -> bool {
    *speed == "standard"
}

/// One model's timed output in a minute, at one speed tier.
#[derive(Debug, Clone, Serialize)]
pub struct ModelSpeed {
    pub model: String,
    pub speed: &'static str,
    pub output: u64,
    pub stream_ms: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Bucket {
    pub minute: i64,
    pub requests: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub usage_missing: u64,
    pub usage_partial: u64,
    pub tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_tokens: u64,
    /// Output tokens and streaming time of the calls whose speed is measurable.
    pub timed_output: u64,
    pub stream_ms: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub speeds: Vec<ModelSpeed>,
}

impl Bucket {
    fn add(&mut self, log: &RequestLog) {
        self.requests += 1;
        if log.status == 499 {
            self.cancelled += 1;
        } else if log.status >= 400 {
            self.failed += 1;
        }
        self.usage_missing += u64::from(log.usage_completeness == "missing");
        self.usage_partial += u64::from(log.usage_completeness == "partial");
        self.tokens += log.input_tokens + log.output_tokens + log.cache_tokens;
        self.input_tokens += log.input_tokens;
        self.output_tokens += log.output_tokens;
        self.cache_tokens += log.cache_tokens;
        if let Some(ms) = log.stream_ms {
            self.timed_output += log.output_tokens;
            self.stream_ms += ms;
            match self.speeds.iter_mut().find(|s| s.model == log.model && s.speed == log.speed) {
                Some(s) => {
                    s.output += log.output_tokens;
                    s.stream_ms += ms;
                }
                None => self.speeds.push(ModelSpeed {
                    model: log.model.clone(),
                    speed: log.speed,
                    output: log.output_tokens,
                    stream_ms: ms,
                }),
            }
        }
    }
}

/// Adds a request to the minute it belongs to, keeping the last hour.
fn add_to_minute(series: &mut VecDeque<Bucket>, log: &RequestLog) {
    let minute = log.ts.timestamp() / 60;
    let cutoff = Utc::now().timestamp() / 60 - MINUTES as i64 + 1;
    series.retain(|b| b.minute >= cutoff);
    if minute < cutoff {
        return;
    }
    let index = series.partition_point(|b| b.minute < minute);
    if series.get(index).is_none_or(|b| b.minute != minute) {
        series.insert(index, Bucket { minute, ..Default::default() });
    }
    series[index].add(log);
}

/// The last 60 minutes, oldest first, with empty minutes filled in. The series is
/// kept sorted by minute, so one forward pass fills the hour.
fn last_hour(series: &VecDeque<Bucket>) -> Vec<Bucket> {
    let now = Utc::now().timestamp() / 60;
    let mut stored = series.iter().peekable();
    (now - MINUTES as i64 + 1..=now)
        .map(|m| {
            while stored.next_if(|b| b.minute < m).is_some() {}
            match stored.next_if(|b| b.minute == m) {
                Some(b) => b.clone(),
                None => Bucket { minute: m, ..Default::default() },
            }
        })
        .collect()
}

#[derive(Default)]
pub struct Stats {
    pub performance: Mutex<crate::metrics::performance::Performance>,
    pub totals: Mutex<Totals>,
    pub recent: Mutex<RecentRequests>,
    pub series: Mutex<VecDeque<Bucket>>,
    /// The same minutes per account id.
    accounts: Mutex<HashMap<String, VecDeque<Bucket>>>,
    pub active: std::sync::atomic::AtomicU64,
    next_id: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
pub struct RecentRequests(VecDeque<(RequestLog, Option<Arc<str>>)>);

impl RecentRequests {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &RequestLog> + ExactSizeIterator {
        self.0.iter().map(|(log, _)| log)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(test)]
    pub fn front(&self) -> Option<&RequestLog> {
        self.0.front().map(|(log, _)| log)
    }

    #[cfg(test)]
    pub fn back(&self) -> Option<&RequestLog> {
        self.0.back().map(|(log, _)| log)
    }
}

#[cfg(test)]
impl std::ops::Index<usize> for RecentRequests {
    type Output = RequestLog;

    fn index(&self, index: usize) -> &RequestLog {
        &self.0[index].0
    }
}

enum LoggedJson {
    Cached(Arc<str>),
    Pending(Box<RequestLog>),
}

const RECENT: usize = 300;
const MINUTES: usize = 60;

impl Stats {
    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn record(&self, log: &RequestLog) {
        {
            let mut t = self.totals.lock();
            t.requests += 1;
            if log.status == 499 {
                t.cancelled += 1
            } else if log.status < 400 {
                t.ok += 1
            } else {
                t.failed += 1
            }
            t.usage_missing += u64::from(log.usage_completeness == "missing");
            t.usage_partial += u64::from(log.usage_completeness == "partial");
            t.input_tokens += log.input_tokens;
            t.output_tokens += log.output_tokens;
            t.cache_tokens += log.cache_tokens;
        }
        add_to_minute(&mut self.series.lock(), log);
        if !log.account_id.is_empty() {
            let mut accounts = self.accounts.lock();
            // Forget accounts that have been quiet for an hour (or were removed).
            let cutoff = Utc::now().timestamp() / 60 - MINUTES as i64;
            accounts.retain(|_, s| s.back().is_some_and(|b| b.minute > cutoff));
            add_to_minute(accounts.entry(log.account_id.clone()).or_default(), log);
        }
        let mut r = self.recent.lock();
        r.0.push_back((log.clone(), None));
        while r.len() > RECENT {
            r.0.pop_front();
        }
    }

    pub fn recent_json(&self, limit: usize) -> serde_json::Result<Vec<u8>> {
        let snapshot: Vec<_> = self
            .recent
            .lock()
            .0
            .iter()
            .rev()
            .take(limit)
            .map(|(log, cached)| match cached {
                Some(json) => LoggedJson::Cached(json.clone()),
                None => LoggedJson::Pending(Box::new(log.clone())),
            })
            .collect();

        let mut updates = Vec::new();
        let mut len = 2 + snapshot.len().saturating_sub(1);
        let rows: Vec<Arc<str>> = snapshot
            .into_iter()
            .map(|row| {
                let json = match row {
                    LoggedJson::Cached(json) => json,
                    LoggedJson::Pending(log) => {
                        let json: Arc<str> = serde_json::to_string(&log)?.into();
                        updates.push((log.id, json.clone()));
                        json
                    }
                };
                len += json.len();
                Ok(json)
            })
            .collect::<serde_json::Result<_>>()?;

        if !updates.is_empty() {
            // Records are ordered by completion, so request ids aren't necessarily
            // consecutive or ordered. Some rows may already have left the ring.
            let updates: HashMap<_, _> = updates.into_iter().collect();
            for (log, cached) in &mut self.recent.lock().0 {
                if cached.is_none()
                    && let Some(json) = updates.get(&log.id)
                {
                    *cached = Some(json.clone());
                }
            }
        }

        let mut body = Vec::with_capacity(len);
        body.push(b'[');
        for (index, json) in rows.iter().enumerate() {
            if index != 0 {
                body.push(b',');
            }
            body.extend_from_slice(json.as_bytes());
        }
        body.push(b']');
        Ok(body)
    }

    pub fn series(&self) -> Vec<Bucket> {
        last_hour(&self.series.lock())
    }

    /// One account's last 60 minutes.
    pub fn account_series(&self, id: &str) -> Vec<Bucket> {
        last_hour(self.accounts.lock().get(id).unwrap_or(&VecDeque::new()))
    }

    /// Failed requests on one account in the last hour, without building the series.
    pub fn account_failures(&self, id: &str) -> u64 {
        let cutoff = Utc::now().timestamp() / 60 - MINUTES as i64 + 1;
        self.accounts.lock().get(id).map_or(0, |s| s.iter().filter(|b| b.minute >= cutoff).map(|b| b.failed).sum())
    }
}

pub fn usage_tokens(u: &Usage) -> (u64, u64, u64) {
    (u.input + u.cache_write, u.output, u.cache_read)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inspecting_live_and_expired_owners_preserves_entries_ttls_and_lru_order() {
        use serde_json::{Value, json};
        for (provider, request) in [
            (
                "claude",
                json!({"format":"messages","body":{"model":"claude-sonnet-4-6","max_tokens":10,"messages":[
                {"role":"user","content":"start"},
                {"role":"assistant","content":[
                    {"type":"server_tool_use","id":"srvtoolu_live","name":"advisor","input":{}},
                    {"type":"server_tool_use","id":"srvtoolu_old","name":"advisor","input":{}},
                    {"type":"text","text":"ok"}]},
                {"role":"user","content":"continue"}]}}),
            ),
            (
                "antigravity",
                json!({"format":"gemini","model":"gemini-4-neon-high","body":{"contents":[
                {"role":"model","parts":[{"thought":true,"text":"foreign","thoughtSignature":"live"},
                    {"thought":true,"text":"old","thoughtSignature":"old"},{"text":"ok"}]},
                {"role":"user","parts":[{"text":"continue"}]}]}}),
            ),
        ] {
            let dir = std::env::temp_dir().join(format!("fusebox-inspect-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("acct.json"),
                json!({"type":provider,"access_token":"fake","project_id":"p"}).to_string(),
            )
            .unwrap();
            let app = App::new(
                Config {
                    auth_dir: dir.to_string_lossy().into(),
                    management_key: "test-key".into(),
                    ..Default::default()
                },
                dir.join("config.yaml"),
            );
            std::fs::remove_dir_all(&dir).unwrap();
            let now = std::time::Instant::now();
            let expired = now - Duration::from_secs(90_000);
            for (key, time) in [("live", now), ("old", expired), ("other", now)] {
                app.advisor_owners.remember_at(&format!("srvtoolu_{key}"), "other", time);
                app.ag_signatures.remember_at(key, "other", time);
            }
            let advisors = app.advisor_owners.inner.lock().clone();
            let signatures = app.ag_signatures.inner.lock().clone();
            let proxy = crate::routing_tests::serve(crate::server::router(app.clone())).await;
            let shown: Value = reqwest::Client::new()
                .post(format!("{}/api/inspect", proxy.url))
                .bearer_auth("test-key")
                .json(&request)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(shown["account"]["provider"], provider, "{shown}");
            assert!(shown["request"]["body"].is_object(), "{shown}");
            let sent = shown["request"]["body"].to_string();
            assert!(!sent.contains("srvtoolu_live") && !sent.contains("foreign"), "{sent}");
            assert_eq!(*app.advisor_owners.inner.lock(), advisors);
            assert_eq!(*app.ag_signatures.inner.lock(), signatures);
            assert_eq!(app.advisor_owners.peek("srvtoolu_old"), None);
            assert_eq!(app.ag_signatures.peek("old"), None);
        }
    }

    #[test]
    fn advisor_owners_are_bounded_first_claimed_and_kept_a_day_past_their_last_use() {
        let owners = AdvisorOwners::new(3, Duration::from_secs(60));
        let start = std::time::Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        owners.remember_at("a", "account-1", at(0));
        // The first account to claim an id keeps it while the entry lives.
        owners.remember_at("a", "account-2", at(1));
        assert_eq!(owners.lookup_at("a", at(2)).as_deref(), Some("account-1"));
        // A lookup keeps it longer: 60 s past the lookup at 50, not past the claim at 0.
        assert_eq!(owners.lookup_at("a", at(50)).as_deref(), Some("account-1"));
        assert_eq!(owners.lookup_at("a", at(100)).as_deref(), Some("account-1"));
        // Unused past its life, it is gone, and the next claim wins.
        assert_eq!(owners.lookup_at("a", at(161)), None);
        owners.remember_at("a", "account-2", at(162));
        assert_eq!(owners.lookup_at("a", at(163)).as_deref(), Some("account-2"));
        // Bounded: the least recently used goes first.
        owners.remember_at("b", "account-1", at(164));
        owners.remember_at("c", "account-1", at(165));
        assert_eq!(owners.lookup_at("a", at(166)).as_deref(), Some("account-2"));
        owners.remember_at("d", "account-1", at(167));
        assert_eq!(owners.len(), 3);
        assert_eq!(owners.lookup_at("b", at(168)), None, "b was used least recently");
        assert!(owners.lookup_at("a", at(168)).is_some() && owners.lookup_at("c", at(168)).is_some());
        // Blank ids and owners are not recorded.
        owners.remember_at(" ", "account-1", at(169));
        owners.remember_at("e", "", at(169));
        assert_eq!(owners.lookup_at("e", at(170)), None);
        // The default holds 4,096 ids for a day.
        let default = AdvisorOwners::default();
        assert_eq!((default.limit, default.ttl), (4096, Duration::from_secs(24 * 3600)));
        assert!(default.is_empty());
    }

    #[test]
    fn turning_claude_request_compression_on_again_clears_refused_endpoints() {
        let cfg = Config { auth_dir: "/nonexistent".into(), claude_request_compression: true, ..Default::default() };
        let app = App::new(cfg.clone(), "/nonexistent/config.yaml".into());
        app.claude_compression_rejected.lock().insert("account\nhttps://api.anthropic.com".into());
        app.set_config(cfg.clone());
        assert_eq!(app.claude_compression_rejected.lock().len(), 1, "a reload alone keeps it");
        app.set_config(Config { claude_request_compression: false, ..cfg.clone() });
        app.set_config(cfg);
        assert!(app.claude_compression_rejected.lock().is_empty());
    }

    fn log(minute: i64, tokens: u64) -> RequestLog {
        RequestLog {
            id: 0,
            ts: DateTime::from_timestamp(minute * 60, 0).unwrap(),
            client: "responses",
            client_app: None,
            client_version: None,
            unavailable: None,
            source: None,
            key: None,
            key_label: None,
            provider: "codex".into(),
            model: "test".into(),
            account: "test".into(),
            account_id: "account".into(),
            session_id: None,
            session_source: None,
            routing_strategy: crate::config::Routing::RoundRobin,
            routing_reason: None,
            routing_warning: None,
            routing_attempts: vec![],
            cache_policy: None,
            cache_diagnostics: None,
            control_downgrades: Vec::new(),
            status: 200,
            latency_ms: 0,
            ttft_ms: None,
            speed: "standard",
            stream_ms: None,
            input_tokens: tokens,
            output_tokens: 2,
            cache_tokens: 3,
            usage_completeness: "complete",
            failure_kind: None,
            stream: true,
            transport: "http",
            attempts: 1,
            chunks: 0,
            error: None,
        }
    }

    #[test]
    fn recent_json_caches_only_requested_rows_in_completion_order() {
        let stats = Stats::default();
        for id in (1..=4).rev() {
            let mut item = log(1, id);
            item.id = id;
            item.error = Some("quotes: \" and unicode —".into());
            stats.record(&item);
        }
        let expected = |limit| {
            let recent = stats.recent.lock();
            serde_json::to_vec(&recent.iter().rev().take(limit).collect::<Vec<_>>()).unwrap()
        };
        assert_eq!(stats.recent_json(0).unwrap(), b"[]");
        assert_eq!(stats.recent_json(2).unwrap(), expected(2));
        let cached = stats.recent.lock().0[3].1.clone().unwrap();
        assert!(stats.recent.lock().0[1].1.is_none());
        assert_eq!(stats.recent_json(8).unwrap(), expected(8));
        assert!(Arc::ptr_eq(&cached, stats.recent.lock().0[3].1.as_ref().unwrap()));

        let mut item = log(1, 42);
        item.id = 42;
        stats.record(&item);
        assert!(stats.recent.lock().0.back().unwrap().1.is_none());
        assert_eq!(stats.recent_json(8).unwrap(), expected(8));
    }

    #[test]
    fn subscriptions_get_their_own_pools_and_removed_accounts_close_them() {
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: ["one", "two", "three"]
                .map(|key| crate::config::KeyEntry { api_key: key.into(), ..Default::default() })
                .to_vec(),
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let accounts = pool.all();
        for a in &accounts[..2] {
            *a.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
                access_token: "token".into(),
                ..Default::default()
            });
        }
        let http = Http::new("");
        let count = || http.clients.read().len();
        http.for_account(&accounts[0]);
        http.for_account(&accounts[1]);
        assert_eq!(count(), 2, "each subscription has its own pool");
        http.for_account(&accounts[2]);
        http.client(None);
        assert_eq!(count(), 3, "API keys share the default pool");
        http.for_account(&accounts[0]);
        http.control_for_account(&accounts[0]);
        assert_eq!(count(), 4, "pools are reused; control requests belong to the account");
        assert_eq!(http.account_tls.lock().len(), 2);
        http.retain_accounts(&accounts[1..]);
        assert_eq!(count(), 2);
        assert!(http.clients.read().keys().all(|k| k.account.as_ref().is_none_or(|a| a.id != accounts[0].id)));
        assert_eq!(http.account_tls.lock().len(), 1);
        http.retain_accounts(&[]);
        assert_eq!(count(), 1, "shared pools are never pruned");
        assert!(http.account_tls.lock().is_empty());
    }

    #[test]
    fn meta_and_antigravity_accounts_get_http1_pools_with_their_own_idle_times() {
        let dir = std::env::temp_dir().join(format!("fusebox-pool-shape-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, cred) in [
            (
                "meta-a.json",
                serde_json::json!({"type": "meta", "auth_kind": "oauth", "api_key": "test-only",
                    "base_url": "https://api.meta.ai/v1", "email": "m@example.invalid"}),
            ),
            (
                "antigravity-a.json",
                serde_json::json!({"type": "antigravity", "access_token": "t", "email": "a@example.invalid",
                    "project_id": "p"}),
            ),
        ] {
            std::fs::write(dir.join(name), cred.to_string()).unwrap();
        }
        let cfg = Config {
            auth_dir: dir.to_string_lossy().into(),
            claude_api_key: ["oauth", "key"]
                .map(|key| crate::config::KeyEntry { api_key: key.into(), ..Default::default() })
                .to_vec(),
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let _ = std::fs::remove_dir_all(&dir);
        let accounts = pool.all();
        let find = |pred: &dyn Fn(&crate::accounts::Account) -> bool| accounts.iter().find(|a| pred(a)).unwrap();
        let meta = find(&|a| a.provider == crate::accounts::Provider::Meta);
        let antigravity = find(&|a| a.provider == crate::accounts::Provider::Antigravity);
        let claude: Vec<_> = accounts.iter().filter(|a| a.provider == crate::accounts::Provider::Claude).collect();
        *claude[0].cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
            access_token: "token".into(),
            ..Default::default()
        });
        assert!(meta.is_oauth(), "the Meta sign-in is a subscription");
        let shape = |acct: &crate::accounts::Account| {
            let sharing = Sharing::for_account(acct);
            (matches!(sharing, Sharing::Shared), sharing.transport())
        };
        assert_eq!(shape(meta), (false, (true, Duration::from_secs(60))), "Meta: own HTTP/1.1 pool, 60 s idle");
        assert_eq!(shape(antigravity), (false, (true, Duration::from_secs(200))), "Antigravity keeps 200 s");
        assert_eq!(shape(claude[0]), (false, (false, Duration::from_secs(90))), "other subscriptions keep 90 s");
        assert_eq!(shape(claude[1]), (true, (false, Duration::from_secs(90))), "API keys share a pool");

        let http = Http::new("direct");
        http.for_account(meta);
        http.for_account(antigravity);
        http.for_account(claude[0]);
        let keys = http.clients.read();
        let http1_of = |acct: &crate::accounts::Account| {
            keys.keys().find(|k| k.account.as_ref().is_some_and(|a| a.id == acct.id)).map(|k| k.http1)
        };
        assert_eq!(http1_of(meta), Some(true));
        assert_eq!(http1_of(antigravity), Some(true));
        assert_eq!(http1_of(claude[0]), Some(false));
        drop(keys);
        assert_eq!(http.account_tls.lock().len(), 3, "each subscription keeps its own TLS tickets");
    }

    #[tokio::test]
    async fn provider_clients_never_follow_307_with_credentials_or_request_bodies() {
        use std::sync::atomic::AtomicUsize;
        let redirected = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new()
            .route(
                "/start",
                axum::routing::post({
                    let attempts = attempts.clone();
                    move |headers: axum::http::HeaderMap, body: String| {
                        let attempts = attempts.clone();
                        async move {
                            assert_eq!(headers["authorization"], "Bearer FAKE_ACCESS_MARKER");
                            assert_eq!(headers["x-api-key"], "FAKE_KEY_MARKER");
                            assert!(body.contains("FAKE_PROMPT_OR_REFRESH_MARKER"));
                            attempts.fetch_add(1, Ordering::Relaxed);
                            (
                                axum::http::StatusCode::TEMPORARY_REDIRECT,
                                [("location", "/target?secret=FAKE_REDIRECT_TARGET_MARKER")],
                            )
                        }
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/start", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            claude_api_key: vec![crate::config::KeyEntry { api_key: "fake".into(), ..Default::default() }],
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let account = pool.all().pop().unwrap();
        *account.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
            access_token: "fake".into(),
            account_id: Some("fake-account".into()),
            ..Default::default()
        });
        let http = Http::new("direct");
        let clients = [
            http.client(None),
            http.control(None),
            http.for_reset(None),
            http.for_account(&account),
            http.control_for_account(&account),
            http.reset_for_account(&account),
        ];
        for client in &clients {
            let response = client
                .post(&endpoint)
                .bearer_auth("FAKE_ACCESS_MARKER")
                .header("x-api-key", "FAKE_KEY_MARKER")
                .body("FAKE_PROMPT_OR_REFRESH_MARKER")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        }
        assert_eq!(attempts.load(Ordering::Relaxed), clients.len());
        assert_eq!(redirected.load(Ordering::Relaxed), 0);
        server.abort();
    }

    #[tokio::test]
    async fn account_connections_and_tls_survive_rotation_but_expire_on_identity_change() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let router = axum::Router::new().route(
            "/",
            axum::routing::get(
                |axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>| async move {
                    peer.to_string()
                },
            ),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap()
        });
        let cfg = Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: ["one", "two"]
                .map(|key| crate::config::KeyEntry { api_key: key.into(), ..Default::default() })
                .to_vec(),
            ..Default::default()
        };
        let pool = Pool::default();
        pool.reload(&cfg);
        let accounts = pool.all();
        for (i, account) in accounts.iter().enumerate() {
            crate::oauth::publish_refreshed(
                account,
                crate::accounts::OAuth {
                    access_token: "FAKE_ACCESS".into(),
                    account_id: Some(format!("fake-workspace-{i}")),
                    ..Default::default()
                },
                vec![],
            );
        }
        let http = Http::new("direct");
        let peer = |client: reqwest::Client| {
            let endpoint = endpoint.clone();
            async move { client.get(endpoint).send().await.unwrap().text().await.unwrap() }
        };
        let inference = peer(http.for_account(&accounts[0])).await;
        let control = peer(http.control_for_account(&accounts[0])).await;
        let second = peer(http.for_account(&accounts[1])).await;
        let second_control = peer(http.control_for_account(&accounts[1])).await;
        assert_ne!(inference, second);
        assert_ne!(control, second_control);
        let tls = http.websocket_tls_for_account(&accounts[0]);
        assert!(!Arc::ptr_eq(&tls, &http.websocket_tls_for_account(&accounts[1])));
        let crate::accounts::Credential::OAuth(mut credential) = accounts[0].cred.read().clone() else {
            unreachable!()
        };
        credential.access_token = "FAKE_ROTATED_ACCESS".into();
        crate::oauth::publish_refreshed(&accounts[0], credential.clone(), vec![]);
        assert_eq!(inference, peer(http.for_account(&accounts[0])).await);
        assert_eq!(control, peer(http.control_for_account(&accounts[0])).await);
        assert!(Arc::ptr_eq(&tls, &http.websocket_tls_for_account(&accounts[0])));
        credential.account_id = Some("different-workspace".into());
        crate::oauth::publish_refreshed(&accounts[0], credential, vec![]);
        assert_ne!(inference, peer(http.for_account(&accounts[0])).await);
        assert_ne!(control, peer(http.control_for_account(&accounts[0])).await);
        assert!(!Arc::ptr_eq(&tls, &http.websocket_tls_for_account(&accounts[0])));
        assert_eq!(http.clients.read().len(), 4, "obsolete identity pools were removed");
        assert_eq!(http.account_tls.lock().len(), 2);
        server.abort();
    }

    #[test]
    fn account_reload_prunes_replaced_and_removed_pools_without_pruning_token_rotations() {
        struct Directory(PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let directory =
            Directory(std::env::temp_dir().join(format!("fusebox-transport-reload-{}", uuid::Uuid::new_v4())));
        std::fs::create_dir_all(&directory.0).unwrap();
        let path = directory.0.join("same-account.json");
        let write = |workspace: &str, access: &str| {
            std::fs::write(
                &path,
                serde_json::json!({"type":"codex", "account_id":workspace, "access_token":access}).to_string(),
            )
            .unwrap();
        };
        write("fake-workspace-a", "FAKE_ACCESS_A");
        let mut cfg =
            Config { auth_dir: directory.0.to_string_lossy().into(), proxy_url: "direct".into(), ..Default::default() };
        let app = App::new(cfg.clone(), directory.0.join("config.yaml"));
        let account = app.pool.all().pop().unwrap();
        app.http.for_account(&account);
        app.http.control_for_account(&account);
        app.http.reset_for_account(&account);
        let tls = app.http.websocket_tls_for_account(&account);
        write("fake-workspace-a", "FAKE_ROTATED_ACCESS_A");
        app.reload_accounts();
        assert_eq!(app.http.clients.read().len(), 3);
        assert!(Arc::ptr_eq(&tls, &app.http.websocket_tls_for_account(&app.pool.all()[0])));
        cfg.oauth_excluded_models.insert("codex".into(), vec!["unused-model".into()]);
        app.set_config(cfg);
        assert_eq!(app.http.clients.read().len(), 3);
        assert!(Arc::ptr_eq(&tls, &app.http.websocket_tls_for_account(&app.pool.all()[0])));
        write("fake-workspace-b", "FAKE_ACCESS_B");
        app.reload_accounts();
        assert!(app.http.clients.read().is_empty());
        assert!(app.http.account_tls.lock().is_empty());
        let replacement = app.pool.all().pop().unwrap();
        assert_ne!(AccountPool::new(&account).identity, AccountPool::new(&replacement).identity);
        assert_ne!(
            app.sessions.provider_session(Some("replacement-race"), &account, 1800),
            app.sessions.provider_session(Some("replacement-race"), &replacement, 1800)
        );
        let invalidated_tls = app.http.websocket_tls_for_account(&account);
        assert!(!Arc::ptr_eq(&invalidated_tls, &app.http.websocket_tls_for_account(&replacement)));
        assert!(!Arc::ptr_eq(&tls, &app.http.websocket_tls_for_account(&replacement)));
        app.http.control_for_account(&replacement);
        std::fs::remove_file(&path).unwrap();
        app.reload_accounts();
        assert!(app.http.clients.read().is_empty());
        assert!(app.http.account_tls.lock().is_empty());
    }

    #[test]
    fn concurrent_streams_finishing_out_of_order_share_their_start_minute() {
        let now = Utc::now().timestamp() / 60;
        let stats = Stats::default();
        for (minute, tokens) in [(now - 2, 100), (now, 200), (now - 2, 300), (now - 1, 400), (now - 2, 500)] {
            stats.record(&log(minute, tokens));
        }
        let series = stats.series();
        assert_eq!(series.iter().map(|b| b.requests).sum::<u64>(), 5);
        assert_eq!(series.iter().map(|b| b.input_tokens).sum::<u64>(), 1500);
        let first = series.iter().find(|b| b.minute == now - 2).unwrap();
        assert_eq!((first.requests, first.input_tokens, first.tokens), (3, 900, 915));
        assert_eq!(stats.series.lock().len(), 3);
        assert!(series.windows(2).all(|b| b[0].minute < b[1].minute));
        assert_eq!(stats.account_series("account").iter().map(|b| b.input_tokens).sum::<u64>(), 1500);
    }

    #[test]
    fn each_minute_sums_measurable_output_speed_per_model_and_tier() {
        let now = Utc::now().timestamp() / 60;
        let stats = Stats::default();
        let timed = |model: &str, speed: &'static str, output: u64, stream_ms: Option<u64>| RequestLog {
            model: model.into(),
            speed,
            output_tokens: output,
            stream_ms,
            ..log(now, 0)
        };
        stats.record(&timed("gpt-6.1-sol", "fast", 1200, Some(10_000)));
        stats.record(&timed("gpt-6.1-sol", "standard", 700, Some(10_000)));
        stats.record(&timed("gpt-6.1-sol", "fast", 300, Some(2_000)));
        stats.record(&timed("claude-opus-5-5", "standard", 900, None));
        let minute = stats.series().into_iter().find(|b| b.minute == now).unwrap();
        assert_eq!((minute.timed_output, minute.stream_ms, minute.output_tokens), (2200, 22_000, 3100));
        let speeds: Vec<_> = minute.speeds.iter().map(|s| (s.model.as_str(), s.speed, s.output, s.stream_ms)).collect();
        assert_eq!(speeds, [("gpt-6.1-sol", "fast", 1500, 12_000), ("gpt-6.1-sol", "standard", 700, 10_000)]);
        let json = serde_json::to_value(timed("m", "standard", 1, None)).unwrap();
        assert!(json.get("speed").is_none() && json.get("stream_ms").is_none(), "standard and untimed stay out");
        assert_eq!(serde_json::to_value(timed("m", "fast", 1, Some(60))).unwrap()["speed"], "fast");
    }

    #[test]
    fn a_late_completion_does_not_evict_the_current_hour() {
        let now = Utc::now().timestamp() / 60;
        let stats = Stats::default();
        for ago in (0..MINUTES as i64).rev() {
            stats.record(&log(now - ago, 10));
        }
        stats.record(&log(now - 65, 1000));
        let series = stats.series();
        assert_eq!(series.iter().map(|b| b.requests).sum::<u64>(), 60);
        assert_eq!(series.iter().map(|b| b.input_tokens).sum::<u64>(), 600);
        assert_eq!(stats.account_series("account").iter().map(|b| b.requests).sum::<u64>(), 60);
        assert_eq!(stats.totals.lock().input_tokens, 1600);
    }

    #[test]
    fn cancellations_and_usage_coverage_are_independent_of_failures() {
        let now = Utc::now().timestamp() / 60;
        let stats = Stats::default();
        let mut account = crate::accounts::Counters::default();
        // Missing usage is unknown even on a successful request; a reported zero
        // is complete and must not become unknown just because the client left.
        for (status, completeness, input, output, cache) in [
            (200, "complete", 100, 20, 30),
            (200, "missing", 0, 0, 0),
            (499, "missing", 0, 0, 0),
            (499, "partial", 10, 2, 3),
            (499, "complete", 0, 0, 0),
            (502, "missing", 0, 0, 0),
            (502, "partial", 5, 1, 2),
        ] {
            let mut request = log(now, input);
            request.status = status;
            request.usage_completeness = completeness;
            request.output_tokens = output;
            request.cache_tokens = cache;
            stats.record(&request);
            account.record(&request);
        }
        let totals = stats.totals.lock();
        assert_eq!((totals.requests, totals.ok, totals.failed, totals.cancelled), (7, 2, 2, 3));
        assert_eq!((totals.usage_missing, totals.usage_partial), (3, 2));
        assert_eq!((totals.input_tokens, totals.output_tokens, totals.cache_tokens), (115, 23, 35));
        assert_eq!((account.requests, account.failures, account.cancelled), (7, 2, 3));
        assert_eq!((account.usage_missing, account.usage_partial), (3, 2));
        assert_eq!((account.input_tokens, account.output_tokens, account.cache_tokens), (115, 23, 35));
        for series in [stats.series(), stats.account_series("account")] {
            let bucket = series.iter().find(|b| b.minute == now).unwrap();
            assert_eq!((bucket.requests, bucket.failed, bucket.cancelled), (7, 2, 3));
            assert_eq!((bucket.usage_missing, bucket.usage_partial, bucket.tokens), (3, 2, 173));
        }
    }

    #[test]
    fn signature_owners_lru_ttl_and_tos_pause_helpers() {
        let owners = SignatureOwners::new(2, Duration::from_secs(60));
        assert!(owners.is_empty());
        let t0 = std::time::Instant::now();
        // Sentinel and empty signatures are never stored.
        owners.remember_at("", "ag-a", t0);
        owners.remember_at(crate::antigravity::SKIP_THOUGHT_SIGNATURE, "ag-a", t0);
        assert!(owners.is_empty());

        owners.remember_at("sig-1", "ag-a", t0);
        owners.remember_at("sig-2", "ag-b", t0);
        assert_eq!(owners.len(), 2);
        // First owner wins while live; touching sig-1 refreshes LRU so sig-2 is evicted.
        owners.remember_at("sig-1", "ag-other", t0 + Duration::from_secs(1));
        assert_eq!(owners.lookup_at("sig-1", t0 + Duration::from_secs(2)).as_deref(), Some("ag-a"));
        owners.remember_at("sig-3", "ag-c", t0 + Duration::from_secs(3));
        assert_eq!(owners.len(), 2);
        assert_eq!(owners.lookup_at("sig-2", t0 + Duration::from_secs(4)), None);
        assert_eq!(owners.lookup_at("sig-1", t0 + Duration::from_secs(4)).as_deref(), Some("ag-a"));
        // TTL expiry clears stale entries.
        assert_eq!(owners.lookup_at("sig-1", t0 + Duration::from_secs(100)), None);
    }
}
