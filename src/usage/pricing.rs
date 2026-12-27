//! Versioned, integer-only price snapshots. Provider subscriptions are never prices.
use super::types::{Observation, Tokens};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;

const ANTIGRAVITY_GEMINI_ALIAS: &str = "antigravity_gemini_price_alias";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Catalogue {
    pub version: String,
    pub verified_at: String,
    pub rates: Vec<Rate>,
    #[serde(default, skip_serializing_if = "Calculation::is_provider")]
    pub calculation: Calculation,
    #[serde(default)]
    pub local_override: bool,
    #[serde(default = "usd")]
    pub currency: String,
    /// Lookup tables built from `rates` on first use. Never serialized, so the stored
    /// and wire JSON stay exactly what they were; a clone starts without one.
    #[serde(skip)]
    index: RateIndex,
}
/// Rates by provider and model, exact and normalized, with their periods parsed once.
/// `price` asked every rate on every call before, normalizing each model name again.
#[derive(Default)]
struct RateIndex(std::sync::OnceLock<Index>);
impl Clone for RateIndex {
    /// A clone may change its rates before use, so it builds its own index.
    fn clone(&self) -> Self {
        Self::default()
    }
}
impl std::fmt::Debug for RateIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RateIndex")
    }
}
type ModelRates = std::collections::HashMap<String, std::collections::HashMap<String, Vec<usize>>>;
struct Index {
    /// Rate positions by provider and model name as listed, in catalogue order.
    exact: ModelRates,
    /// The same by normalized model name.
    normalized: ModelRates,
    /// Per rate: its start (None when unparseable, which never matches) and its end
    /// (None when unparseable; Some(None) when open-ended).
    periods: Vec<(Option<i64>, Option<Option<i64>>)>,
    /// The catalogue's verification day, when it parses.
    verified_at: Option<i64>,
}
impl Index {
    fn build(c: &Catalogue) -> Self {
        let mut exact = ModelRates::new();
        let mut normalized = ModelRates::new();
        for (i, rate) in c.rates.iter().enumerate() {
            for model in &rate.models {
                for (map, key) in [(&mut exact, model.clone()), (&mut normalized, normalize_model(model).into_owned())]
                {
                    let list = map.entry(rate.provider.clone()).or_default().entry(key).or_default();
                    if list.last() != Some(&i) {
                        list.push(i);
                    }
                }
            }
        }
        let periods = c
            .rates
            .iter()
            .map(|r| (r.start().ok(), r.effective_until.as_deref().map(date_ms).transpose().ok()))
            .collect();
        Self { exact, normalized, periods, verified_at: date_ms(&c.verified_at).ok() }
    }
    fn get<'a>(map: &'a ModelRates, provider: &str, model: &str) -> Option<&'a [usize]> {
        map.get(provider).and_then(|m| m.get(model)).map(Vec::as_slice)
    }
}
/// Legacy organization catalogues retain their provider-specific calculation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Calculation {
    #[default]
    Provider,
    T3,
}
impl Calculation {
    fn is_provider(&self) -> bool {
        *self == Self::Provider
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rate {
    pub provider: String,
    pub models: Vec<String>,
    pub effective_from: Option<String>,
    pub effective_until: Option<String>,
    pub source_url: String,
    pub input_nanos_per_token: i64,
    pub cache_read_nanos_per_token: Option<i64>,
    #[serde(default)]
    pub cache_write_nanos_per_token: Option<i64>,
    pub cache_write_5m_nanos_per_token: Option<i64>,
    pub cache_write_1h_nanos_per_token: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_30m_nanos_per_token: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_12h_nanos_per_token: Option<i64>,
    pub output_nanos_per_token: i64,
    #[serde(default)]
    pub tier_multipliers: std::collections::BTreeMap<String, [i64; 2]>,
    #[serde(default)]
    pub threshold_input_tokens: Option<u64>,
    #[serde(default)]
    pub above_threshold_input_nanos_per_token: Option<i64>,
    #[serde(default)]
    pub above_threshold_read_nanos_per_token: Option<i64>,
    #[serde(default)]
    pub above_threshold_write_nanos_per_token: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub above_threshold_write_5m_nanos_per_token: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub above_threshold_write_1h_nanos_per_token: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub above_threshold_write_30m_nanos_per_token: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub above_threshold_write_12h_nanos_per_token: Option<i64>,
    #[serde(default)]
    pub above_threshold_output_nanos_per_token: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub long_context_excluded_tiers: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub cost_nanos: Option<i64>,
    pub catalogue_version: String,
    pub basis: String,
    pub rate: Option<Rate>,
    pub assumptions: Vec<String>,
    pub partial: bool,
    #[serde(default)]
    pub currency: String,
    #[serde(default)]
    pub service_tier: String,
    #[serde(default)]
    pub tier_multiplier: [i64; 2],
    #[serde(default)]
    pub local_override: bool,
    /// Priced through a rate without a start date for an event older than the catalogue.
    #[serde(default)]
    pub backdated: bool,
}
fn usd() -> String {
    "USD".into()
}

/// Per-call server-tool fees, bundled beside the rates but never inside the
/// catalogue: catalogues are stored in the usage database under strict
/// (`deny_unknown_fields`) types, so a fee field there would break older
/// binaries reading them back on rollback. Web fetch carries no per-call
/// fee (its content is billed as tokens); code execution is billed by
/// container time, which a call count cannot price.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerToolFees {
    pub version: String,
    pub verified_at: String,
    pub fees: Vec<ServerToolFee>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerToolFee {
    pub provider: String,
    pub tool: String,
    pub nanos_per_call: i64,
    pub source_url: String,
}
impl ServerToolFees {
    pub fn bundled() -> Option<&'static ServerToolFees> {
        static BUNDLED: std::sync::LazyLock<Option<ServerToolFees>> =
            std::sync::LazyLock::new(|| serde_json::from_str(include_str!("server_tool_fees.json")).ok());
        BUNDLED.as_ref()
    }
    fn per_call(&self, provider: &str, tool: &str) -> Option<i64> {
        self.fees.iter().find(|f| f.provider == provider && f.tool == tool).map(|f| f.nanos_per_call)
    }
}

/// Adds per-call server-tool fees to a token cost. A counted call whose fee
/// is unknown (code execution's time-based pricing, an unlisted provider)
/// marks the snapshot partial and keeps the token cost, never treating the
/// call as free; named-client budgets pick fees up through `cost_nanos`.
fn add_server_tool_fees(o: &Observation, snapshot: &mut Snapshot) {
    let count = |key: &str| o.numeric_metadata.get(key).copied().unwrap_or(0);
    let (searches, fetches, executions) =
        (count("web_search_requests"), count("web_fetch_requests"), count("code_execution_requests"));
    if searches == 0 && fetches == 0 && executions == 0 {
        return;
    }
    if executions > 0 {
        snapshot.assumptions.push("code_execution_time_unpriced".into());
        snapshot.partial = true;
    }
    if searches == 0 {
        return;
    }
    let fee = ServerToolFees::bundled().and_then(|fees| fees.per_call(&o.provider, "web_search"));
    match fee {
        Some(per_call) => {
            if let Some(cost) = snapshot.cost_nanos {
                // An implausible count overflows: keep the token cost, say the fee is missing.
                match i64::try_from(searches)
                    .ok()
                    .and_then(|n| n.checked_mul(per_call))
                    .and_then(|f| cost.checked_add(f))
                {
                    Some(total) => {
                        snapshot.cost_nanos = Some(total);
                        snapshot.assumptions.push("server_tool_fees_included".into());
                    }
                    None => {
                        snapshot.assumptions.push("server_tool_fees_unpriced".into());
                        snapshot.partial = true;
                    }
                }
            } else {
                snapshot.assumptions.push("server_tool_fees_included".into());
            }
        }
        None => {
            snapshot.assumptions.push("server_tool_fees_unpriced".into());
            snapshot.partial = true;
        }
    }
}
impl Catalogue {
    pub fn basis(&self) -> &'static str {
        match self.calculation {
            Calculation::T3 => {
                "T3 Code category-rate equivalent using requested Codex speed and reported Claude speed, long-prompt rates and one-hour Claude cache writes; no region or other cache-lifetime premiums; never subscription bill"
            }
            Calculation::Provider => {
                "API list-price equivalent estimate using the configured tier, context, region and cache-lifetime rules; never subscription bill"
            }
        }
    }
    /// The catalogue built into this release, loaded once.
    pub fn bundled_catalogue() -> Option<&'static Catalogue> {
        static BUNDLED: std::sync::LazyLock<Option<Catalogue>> =
            std::sync::LazyLock::new(|| Catalogue::load(None).ok());
        BUNDLED.as_ref()
    }

    pub fn load(overrides: Option<&Path>) -> Result<Self> {
        let raw = match overrides {
            Some(p) => std::fs::read_to_string(p).context("read pricing catalogue")?,
            None => include_str!("rates-t3.json").to_owned(),
        };
        let mut catalogue: Self = serde_json::from_str(&raw).context("parse pricing catalogue")?;
        if overrides.is_some() {
            use sha2::{Digest, Sha256};
            catalogue.local_override = true;
            catalogue.version =
                format!("local:{}:{}", catalogue.version, &hex::encode(Sha256::digest(raw.as_bytes()))[..16]);
        }
        if catalogue.currency != "USD" {
            bail!("only USD pricing is supported");
        }
        if catalogue.version.is_empty() || catalogue.version.len() > 128 {
            bail!("invalid catalogue version");
        }
        chrono::NaiveDate::parse_from_str(&catalogue.verified_at, "%Y-%m-%d")?;
        for rate in &catalogue.rates {
            let start = rate.start()?;
            if rate.effective_until.as_deref().map(date_ms).transpose()?.is_some_and(|end| end <= start) {
                bail!("invalid pricing effective period");
            }
            if rate.models.is_empty() || rate.provider.is_empty() || !rate.source_url.starts_with("https://") {
                bail!("invalid pricing provenance");
            }
            for n in [
                Some(rate.input_nanos_per_token),
                Some(rate.output_nanos_per_token),
                rate.cache_read_nanos_per_token,
                rate.cache_write_nanos_per_token,
                rate.cache_write_5m_nanos_per_token,
                rate.cache_write_1h_nanos_per_token,
                rate.cache_write_30m_nanos_per_token,
                rate.cache_write_12h_nanos_per_token,
                rate.above_threshold_input_nanos_per_token,
                rate.above_threshold_read_nanos_per_token,
                rate.above_threshold_write_nanos_per_token,
                rate.above_threshold_write_5m_nanos_per_token,
                rate.above_threshold_write_1h_nanos_per_token,
                rate.above_threshold_write_30m_nanos_per_token,
                rate.above_threshold_write_12h_nanos_per_token,
                rate.above_threshold_output_nanos_per_token,
            ]
            .into_iter()
            .flatten()
            {
                if n < 0 {
                    bail!("negative pricing rate");
                }
            }
            if rate
                .tier_multipliers
                .iter()
                .any(|(name, [n, d])| name.is_empty() || *n <= 0 || *d <= 0 || *n > 100 || *d > 100)
            {
                bail!("invalid service tier multiplier");
            }
            if rate.threshold_input_tokens.is_some() != rate.above_threshold_input_nanos_per_token.is_some()
                || rate.threshold_input_tokens.is_some() != rate.above_threshold_output_nanos_per_token.is_some()
                || (rate.threshold_input_tokens.is_none()
                    && (rate.above_threshold_write_5m_nanos_per_token.is_some()
                        || rate.above_threshold_write_1h_nanos_per_token.is_some()
                        || rate.above_threshold_write_30m_nanos_per_token.is_some()
                        || rate.above_threshold_write_12h_nanos_per_token.is_some()
                        || !rate.long_context_excluded_tiers.is_empty()))
            {
                bail!("invalid price threshold");
            }
        }
        for (i, a) in catalogue.rates.iter().enumerate() {
            for b in &catalogue.rates[i + 1..] {
                if a.provider == b.provider
                    && a.models.iter().any(|m| b.models.contains(m))
                    && a.start()? < b.effective_until.as_deref().map(date_ms).transpose()?.unwrap_or(i64::MAX)
                    && b.start()? < a.effective_until.as_deref().map(date_ms).transpose()?.unwrap_or(i64::MAX)
                {
                    bail!("overlapping pricing periods");
                }
            }
        }
        Ok(catalogue)
    }
    fn index(&self) -> Option<&Index> {
        let cached = self.index.0.get_or_init(|| Index::build(self));
        (cached.periods.len() == self.rates.len()).then_some(cached)
    }
    pub fn price(&self, o: &Observation) -> Snapshot {
        self.price_with(o, true)
    }
    /// Only the estimated cost: the same as `price(o).cost_nanos`, without copying
    /// the rate into a snapshot. For the live proxy path, which needs only the number.
    pub fn price_cost_only(&self, o: &Observation) -> Option<i64> {
        self.price_with(o, false).cost_nanos
    }
    fn price_with(&self, o: &Observation, keep_rate: bool) -> Snapshot {
        let mut snapshot = Snapshot {
            cost_nanos: None,
            catalogue_version: self.version.clone(),
            basis: "unknown_model".into(),
            rate: None,
            assumptions: Vec::new(),
            partial: o.completeness != "complete",
            currency: "USD".into(),
            service_tier: o.service_tier.clone().unwrap_or_else(|| "standard (assumed)".into()),
            tier_multiplier: [1, 1],
            local_override: self.local_override,
            backdated: false,
        };
        if self.calculation == Calculation::T3
            && !self.local_override
            && let Some(cost) = o.numeric_metadata.get("reported_cost_nanos").and_then(|n| i64::try_from(*n).ok())
        {
            snapshot.cost_nanos = Some(cost);
            snapshot.basis = "t3_provider_reported".into();
            return snapshot;
        }
        let Some(actual_model) = o.actual_model.as_ref() else {
            return snapshot;
        };
        let (provider, mapped, assumption) = rate_key(&o.provider, actual_model);
        let model = normalize_model(&mapped);
        let rebuilt;
        let index = match self.index() {
            Some(cached) => cached,
            None => {
                rebuilt = Index::build(self);
                &rebuilt
            }
        };
        // A rate for the reported variant beats the alias, including
        // normal display differences in case, whitespace or context suffix.
        let direct = if assumption == Some(ANTIGRAVITY_GEMINI_ALIAS) {
            let name = normalize_model(actual_model);
            Index::get(&index.exact, &o.provider, actual_model)
                .or_else(|| Index::get(&index.exact, provider, actual_model))
                .or_else(|| Index::get(&index.normalized, &o.provider, &name))
                .or_else(|| Index::get(&index.normalized, provider, &name))
        } else {
            None
        };
        let candidates = direct
            .or_else(|| Index::get(&index.exact, provider, &mapped))
            .or_else(|| Index::get(&index.normalized, provider, &model))
            .unwrap_or(&[]);
        let Some(rate) = candidates
            .iter()
            .find(|i| {
                let (start, end) = index.periods[**i];
                start.is_some_and(|s| s <= o.event_at_ms)
                    && end.is_some_and(|end| end.is_none_or(|e| o.event_at_ms < e))
            })
            .map(|i| &self.rates[*i])
        else {
            snapshot.basis = if candidates.is_empty() { "unknown_model" } else { "outside_effective_period" }.into();
            return snapshot;
        };
        if keep_rate {
            snapshot.rate = Some(rate.clone());
        }
        if let Some(assumption) = assumption.filter(|_| direct.is_none()) {
            snapshot.assumptions.push(assumption.into());
            snapshot.partial = true;
        }
        if o.provider == "meta" && model.starts_with("muse-wonder-full") {
            // Subscription-only, so Meta publishes no price; the catalogue uses Wonder's.
            snapshot.assumptions.push("wonder_full_priced_at_wonder_rate".into());
            snapshot.partial = true;
        }
        if o.source == "codex" && o.source_event_id.starts_with("counter:") {
            snapshot.partial = true;
            if o.numeric_metadata.get("per_request_usage") != Some(&1) {
                snapshot.basis = "cumulative_usage_not_per_request".into();
                return snapshot;
            }
        }
        if self.calculation == Calculation::T3 {
            return self.price_t3(o, rate, snapshot);
        }
        if o.service_tier.is_none() || o.service_tier.as_deref() == Some("auto") {
            snapshot.assumptions.push("standard_api_tier_assumed".into());
        }
        if o.inference_geo.is_none() {
            snapshot.assumptions.push("global_standard_region_assumed".into());
        } else if o.provider == "anthropic" && o.inference_geo.as_deref() == Some("not_available") {
            snapshot.assumptions.push("inference_region_unavailable_global_rate_assumed".into());
        }
        if o.actual_model.is_none() {
            snapshot.assumptions.push("requested_model_rate_assumed".into());
        }
        snapshot.partial |= !snapshot.assumptions.is_empty();
        let regional = match o.inference_geo.as_deref() {
            None | Some("global") => false,
            Some("not_available") if o.provider == "anthropic" => false,
            Some("us" | "us-only") => true,
            Some(_) => {
                snapshot.basis = "unsupported_inference_region".into();
                return snapshot;
            }
        };
        let documented_regional_model = if o.provider == "anthropic" {
            model.split('-').nth(2) == Some("5")
                || ["claude-opus-4-6", "claude-opus-4-7", "claude-opus-4-8", "claude-sonnet-4-6"].contains(&&*model)
        } else {
            model.starts_with("gpt-6")
                || model.starts_with("gpt-5.6")
                || model == "gpt-5.5"
                || model.starts_with("gpt-5.4")
        };
        if regional && !documented_regional_model {
            snapshot.basis = "unsupported_regional_model".into();
            return snapshot;
        }
        let tier = o.service_tier.as_deref().unwrap_or("standard");
        let [tier_n, tier_d] = if matches!(tier, "default" | "standard" | "auto") {
            [1, 1]
        } else if let Some(m) = rate.tier_multipliers.get(tier) {
            *m
        } else {
            snapshot.basis = "unsupported_service_tier".into();
            return snapshot;
        };
        snapshot.tier_multiplier = [tier_n, tier_d];
        if o.numeric_metadata.iter().any(|(k, v)| {
            *v > 0
                && matches!(k.as_str(), "audio_input_tokens" | "audio_output_tokens" | "image_tokens" | "tool_tokens")
        }) {
            snapshot.basis = "unsupported_modality_or_tools".into();
            return snapshot;
        }
        if o.tokens.validate().is_err() {
            snapshot.basis = "invalid_tokens".into();
            return snapshot;
        }
        let t = &o.tokens;
        let (Some(input), Some(read), Some(write), Some(_)) = (t.input, t.cache_read, t.cache_write, t.output) else {
            snapshot.basis = "missing_tokens".into();
            return snapshot;
        };
        let Some(total_input) = input.checked_add(read).and_then(|n| n.checked_add(write)) else {
            snapshot.basis = "overflow".into();
            return snapshot;
        };
        let above = rate.threshold_input_tokens.is_some_and(|n| total_input > n);
        if above && rate.long_context_excluded_tiers.iter().any(|t| t == tier) {
            snapshot.basis = "unsupported_service_tier_context".into();
            return snapshot;
        }
        let cost = provider_token_cost(rate, t, above, [tier_n, tier_d], regional);
        snapshot.cost_nanos = cost.ok();
        // Today's rates applied to older usage: a labelled equivalent, never historical spend.
        snapshot.backdated = cost.is_ok()
            && rate.effective_from.is_none()
            && self
                .index()
                .and_then(|i| i.verified_at)
                .or_else(|| date_ms(&self.verified_at).ok())
                .is_some_and(|v| o.event_at_ms < v);
        snapshot.basis = match cost {
            Ok(_) if rate.effective_from.is_some() => "api_rate_estimate",
            Ok(_) => "current_rate_equivalent",
            Err(reason) => reason,
        }
        .into();
        add_server_tool_fees(o, &mut snapshot);
        if self.local_override {
            snapshot.basis = format!("local_override:{}", snapshot.basis);
        }
        snapshot
    }

    /// T3 Code's flat category rates and requested speed. Keep raw returned tier,
    /// region, lifetime counts and final usage revisions on the observation.
    fn price_t3(&self, o: &Observation, rate: &Rate, mut snapshot: Snapshot) -> Snapshot {
        use super::types::Speed;
        let speed = o.speed();
        snapshot.service_tier = speed.as_str().into();
        snapshot.assumptions.push("t3_flat_category_rates".into());
        if rate.source_url
            != "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json"
        {
            snapshot.assumptions.push("published_provider_rate_fallback".into());
        }
        snapshot.assumptions.push(
            if o.provider == "anthropic" {
                "reported_claude_speed"
            } else if o.provider == "meta" {
                "single_speed_model"
            } else if o.requested_speed().is_some() {
                "requested_speed"
            } else {
                "requested_speed_unavailable_returned_tier_used"
            }
            .into(),
        );
        let speed_multiplier = (speed != Speed::Standard).then(|| rate.tier_multipliers.get(speed.as_str())).flatten();
        if speed != Speed::Standard && speed_multiplier.is_none() {
            snapshot.assumptions.push("speed_rate_unavailable_standard_rate_used".into());
        }
        let multiplier = speed_multiplier.copied().unwrap_or([1, 1]);
        snapshot.tier_multiplier = multiplier;
        if o.tokens.validate().is_err() {
            snapshot.basis = "invalid_tokens".into();
            return snapshot;
        }
        if o.numeric_metadata.iter().any(|(k, v)| {
            *v > 0
                && matches!(k.as_str(), "audio_input_tokens" | "audio_output_tokens" | "image_tokens" | "tool_tokens")
        }) {
            snapshot.basis = "unsupported_modality_or_tools".into();
            return snapshot;
        }
        let Some(prompt) = o.tokens.input_total().filter(|_| o.tokens.output.is_some()) else {
            snapshot.basis = "missing_tokens".into();
            return snapshot;
        };
        // A speed without long-prompt pricing keeps its base rates.
        let above = rate.threshold_input_tokens.is_some_and(|n| prompt > n)
            && !(speed_multiplier.is_some() && rate.long_context_excluded_tiers.iter().any(|t| t == speed.as_str()));
        if above {
            snapshot.assumptions.push("t3_long_prompt_rates".into());
        }
        snapshot.cost_nanos = T3Rates::of(rate, above).total(&o.tokens, multiplier);
        snapshot.partial |= !matches!(o.provider.as_str(), "anthropic" | "meta") && o.requested_speed().is_none();
        snapshot.backdated = snapshot.cost_nanos.is_some()
            && rate.effective_from.is_none()
            && self
                .index()
                .and_then(|i| i.verified_at)
                .or_else(|| date_ms(&self.verified_at).ok())
                .is_some_and(|v| o.event_at_ms < v);
        snapshot.basis = if snapshot.cost_nanos.is_some() {
            if rate.effective_from.is_some() { "t3_api_rate_estimate" } else { "t3_current_rate_equivalent" }
        } else {
            "unsupported_rate_or_overflow"
        }
        .into();
        add_server_tool_fees(o, &mut snapshot);
        if self.local_override {
            snapshot.basis = format!("local_override:{}", snapshot.basis);
        }
        snapshot
    }

    #[cfg(test)]
    pub(crate) fn provider_fixture() -> Self {
        serde_json::from_str(include_str!("rates.json")).unwrap()
    }
}

/// The legacy provider calculation includes regional and lifetime-specific rates.
/// Tool fees are independent of the tier, so keep them out of both comparisons.
fn provider_token_cost(
    rate: &Rate,
    t: &Tokens,
    above: bool,
    multiplier: [i64; 2],
    regional: bool,
) -> Result<i64, &'static str> {
    let [tier_n, tier_d] = multiplier;
    let (Some(input), Some(read), Some(write), Some(output)) = (t.input, t.cache_read, t.cache_write, t.output) else {
        return Err("missing_tokens");
    };
    let input_rate = if above {
        rate.above_threshold_input_nanos_per_token.ok_or("unsupported_rate_or_overflow")?
    } else {
        rate.input_nanos_per_token
    };
    let output_rate = if above {
        rate.above_threshold_output_nanos_per_token.ok_or("unsupported_rate_or_overflow")?
    } else {
        rate.output_nanos_per_token
    };
    let read_rate = if above { rate.above_threshold_read_nanos_per_token } else { rate.cache_read_nanos_per_token };
    let write_rate = if above { rate.above_threshold_write_nanos_per_token } else { rate.cache_write_nanos_per_token };
    let lifetime_rates = [
        (
            t.write_5m,
            if above { rate.above_threshold_write_5m_nanos_per_token } else { rate.cache_write_5m_nanos_per_token },
        ),
        (
            t.write_1h,
            if above { rate.above_threshold_write_1h_nanos_per_token } else { rate.cache_write_1h_nanos_per_token },
        ),
        (
            t.write_30m,
            if above { rate.above_threshold_write_30m_nanos_per_token } else { rate.cache_write_30m_nanos_per_token },
        ),
        (
            t.write_12h,
            if above { rate.above_threshold_write_12h_nanos_per_token } else { rate.cache_write_12h_nanos_per_token },
        ),
    ];
    // Lifetime-specific rates take precedence over legacy generic write rates.
    // Generic-only custom catalogues retain their historical interpretation.
    let lifetime_pricing = rate.cache_write_30m_nanos_per_token.is_some()
        || rate.cache_write_12h_nanos_per_token.is_some()
        || rate.above_threshold_write_30m_nanos_per_token.is_some()
        || rate.above_threshold_write_12h_nanos_per_token.is_some()
        || write_rate.is_none();
    let known_writes = lifetime_rates.iter().try_fold(0_u64, |n, (tokens, _)| n.checked_add(tokens.unwrap_or(0)));
    let cost = (|| -> Option<i64> {
        let mul = |n: u64, r: i64| i64::try_from(n).ok()?.checked_mul(r);
        let mut sum = mul(input, input_rate)?.checked_add(mul(output, output_rate)?)?;
        if read > 0 {
            sum = sum.checked_add(mul(read, read_rate?)?)?;
        }
        if write > 0 && !lifetime_pricing && write_rate.is_some() {
            sum = sum.checked_add(mul(write, write_rate?)?)?;
        } else if write > 0 {
            if known_writes != Some(write) {
                return None;
            }
            for (tokens, rate) in lifetime_rates {
                if let Some(tokens) = tokens.filter(|n| *n > 0) {
                    sum = sum.checked_add(mul(tokens, rate?)?)?;
                }
            }
        }
        let numerator = tier_n.checked_mul(if regional { 11 } else { 1 })?;
        let denominator = tier_d.checked_mul(if regional { 10 } else { 1 })?;
        sum.checked_mul(numerator)?.checked_add(denominator / 2)?.checked_div(denominator)
    })();
    cost.ok_or(if write > 0 && lifetime_pricing && known_writes != Some(write) {
        "unknown_cache_write_ttl"
    } else {
        "unsupported_rate_or_overflow"
    })
}

/// Per-token rates for one T3 estimate, with T3 Code 0.1.11's fallbacks: a missing
/// cache rate is the input rate, a missing one-hour write rate is the write rate,
/// and a missing long-prompt cache rate keeps the base rate's ratio to input.
struct T3Rates {
    input: i128,
    read: i128,
    write: i128,
    write_1h: i128,
    output: i128,
}
impl T3Rates {
    fn total(&self, tokens: &Tokens, multiplier: [i64; 2]) -> Option<i64> {
        let (input, read, write, output) = (tokens.input?, tokens.cache_read?, tokens.cache_write?, tokens.output?);
        // Claude reports one-hour cache writes; T3 prices them at their own rate.
        let one_hour = tokens.write_1h.unwrap_or(0).min(write);
        let costs = [
            (input, self.input),
            (read, self.read),
            (write - one_hour, self.write),
            (one_hour, self.write_1h),
            (output, self.output),
        ];
        let sum = costs
            .into_iter()
            .try_fold(0_i128, |total, (tokens, price)| total.checked_add(i128::from(tokens).checked_mul(price)?));
        let [n, d] = multiplier.map(i128::from);
        sum.and_then(|sum| sum.checked_mul(n)?.checked_add(d / 2)?.checked_div(d))
            .and_then(|cost| i64::try_from(cost).ok())
    }

    fn of(rate: &Rate, above: bool) -> Self {
        let input = i128::from(rate.input_nanos_per_token);
        let read = rate.cache_read_nanos_per_token.map_or(input, i128::from);
        let write = rate.cache_write_nanos_per_token.map_or(input, i128::from);
        let base = Self {
            input,
            read,
            write,
            write_1h: rate.cache_write_1h_nanos_per_token.map_or(write, i128::from),
            output: i128::from(rate.output_nanos_per_token),
        };
        let (Some(above_input), Some(above_output), true) =
            (rate.above_threshold_input_nanos_per_token, rate.above_threshold_output_nanos_per_token, above)
        else {
            return base;
        };
        let above_input = i128::from(above_input);
        let scaled = |n: i128, fallback: i128| {
            if base.input > 0 { (n * above_input + base.input / 2) / base.input } else { fallback }
        };
        let write =
            rate.above_threshold_write_nanos_per_token.map_or_else(|| scaled(base.write, above_input), i128::from);
        Self {
            input: above_input,
            read: rate.above_threshold_read_nanos_per_token.map_or_else(|| scaled(base.read, above_input), i128::from),
            write,
            write_1h: rate
                .above_threshold_write_1h_nanos_per_token
                .map_or_else(|| scaled(base.write_1h, write), i128::from),
            output: i128::from(above_output),
        }
    }
}

/// Compare the same call using its saved rate card, even if the configured
/// catalogue has since changed. Neither comparison alters the accounting total.
#[derive(Default, Debug, PartialEq)]
pub(super) struct Comparisons {
    pub cache_savings: Option<i64>,
    pub speed_premium: Option<i64>,
}

impl Snapshot {
    pub(super) fn t3_rates(&self) -> bool {
        self.assumptions.iter().any(|a| a == "t3_flat_category_rates")
    }

    pub(super) fn comparisons(&self, tokens: &Tokens, regional: bool) -> Comparisons {
        let (Some(rate), Some(_), Some(prompt)) = (&self.rate, self.cost_nanos, tokens.input_total()) else {
            return Comparisons::default();
        };
        let [n, d] = self.tier_multiplier;
        if n <= 0 || d <= 0 || self.assumptions.iter().any(|a| a == "speed_rate_unavailable_standard_rate_used") {
            return Comparisons::default();
        }
        let t3 = self.t3_rates();
        let regional = regional && !t3;
        let long = rate.threshold_input_tokens.is_some_and(|limit| prompt > limit);
        // The standard comparison can cross the threshold even if the
        // actual speed was excluded from long-context rates.
        let above = if t3 { self.assumptions.iter().any(|a| a == "t3_long_prompt_rates") } else { long };
        let actual = T3Rates::of(rate, above);
        // Pricing falls back to the input rate when no read rate exists.
        // That fallback is not evidence that reading the cache saved $0.
        let read_known = (above && rate.above_threshold_read_nanos_per_token.is_some())
            || ((!above || t3) && rate.cache_read_nanos_per_token.is_some());
        let cache_savings = (|| {
            if !read_known {
                return None;
            }
            let diff = actual.input.checked_sub(actual.read)?;
            let numerator = i128::from(n) * if regional { 11 } else { 1 };
            let denominator = i128::from(d) * if regional { 10 } else { 1 };
            let value = diff.checked_mul(i128::from(tokens.cache_read?))?.checked_mul(numerator)?;
            let rounded = value.checked_abs()?.checked_add(denominator / 2)? / denominator;
            i64::try_from(rounded * value.signum()).ok()
        })();
        let speed_premium = match self.service_tier.as_str() {
            "standard" | "default" | "standard (assumed)" | "auto" => Some(0),
            "fast" | "priority" | "ultrafast" if read_known || tokens.cache_read == Some(0) => (|| {
                let (paid, standard) = if t3 {
                    (actual.total(tokens, [n, d])?, T3Rates::of(rate, long).total(tokens, [1, 1])?)
                } else {
                    (
                        provider_token_cost(rate, tokens, above, [n, d], regional).ok()?,
                        provider_token_cost(rate, tokens, long, [1, 1], regional).ok()?,
                    )
                };
                paid.checked_sub(standard)
            })(),
            _ => None,
        };
        Comparisons { cache_savings, speed_premium }
    }
}

/// The rate card that prices a record: the model's maker and the name it sells it under.
/// Google's models cost Google's list price whichever Google service ran them (AI Studio,
/// Vertex or Antigravity). Antigravity also serves Anthropic's models, and names each
/// variant by its effort (`gemini-4-neon-xhigh`, `claude-opus-5-5-max`,
/// `claude-opus-4-6-thinking`), which the price does not depend on. Claude there reports
/// its usage the Gemini way, without cache writes, so it is an estimate at Anthropic's rate.
fn rate_key<'a>(provider: &'a str, model: &str) -> (&'a str, String, Option<&'static str>) {
    match provider {
        "gemini" | "vertex" => ("google", model.to_owned(), None),
        "antigravity" => {
            let name = normalize_model(model);
            // T3's Antigravity reader uses these exact names as price aliases.
            // Never strip effort suffixes to manufacture a match for another ID.
            let alias = match name.as_ref() {
                "gemini-4-neon-b" | "gemini-4-neon-h" | "gemini-pro-orchestrator-neon" => Some("gemini-4-neon"),
                "gemini-pro-orchestrator-argon" => Some("gemini-4-argon"),
                "gemini-pro-orchestrator" => Some("gemini-4-carbon"),
                _ => None,
            };
            if let Some(alias) = alias {
                return ("google", alias.into(), Some(ANTIGRAVITY_GEMINI_ALIAS));
            }
            let base = ["-thinking", "-xhigh", "-high", "-medium", "-low", "-max"]
                .iter()
                .find_map(|effort| name.strip_suffix(effort))
                .unwrap_or(&name);
            if base.starts_with("gemini-") {
                ("google", base.to_owned(), None)
            } else if base.starts_with("claude-") {
                ("anthropic", base.to_owned(), Some("antigravity_claude_priced_at_anthropic_rate"))
            } else {
                (provider, model.to_owned(), None)
            }
        }
        _ => (provider, model.to_owned(), None),
    }
}

fn normalize_model(model: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = model.trim();
    // Most names are already normal: lowercase, trimmed, without a `[…]` suffix.
    if trimmed.len() == model.len() && !model.contains('[') && !model.bytes().any(|b| b.is_ascii_uppercase()) {
        return std::borrow::Cow::Borrowed(model);
    }
    let lower = trimmed.to_ascii_lowercase();
    std::borrow::Cow::Owned(lower.split('[').next().unwrap_or(&lower).trim().to_owned())
}
impl Rate {
    /// A rate without `effective_from` has no start date and applies to any earlier event.
    fn start(&self) -> Result<i64> {
        self.effective_from.as_deref().map(date_ms).transpose().map(|s| s.unwrap_or(i64::MIN))
    }
}
pub fn date_ms(s: &str) -> Result<i64> {
    Ok(chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")?.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis())
}

/// Bundled provenance; configured override provenance is also returned by Store queries.
pub fn catalogue_info() -> serde_json::Value {
    // The bundled catalogue never changes while running: build its description once.
    static INFO: std::sync::LazyLock<serde_json::Value> = std::sync::LazyLock::new(catalogue_info_uncached);
    INFO.clone()
}
fn catalogue_info_uncached() -> serde_json::Value {
    match Catalogue::load(None) {
        Ok(c) => {
            serde_json::json!({"version":c.version,"verified_at":c.verified_at,"calculation":c.calculation,"currency":"USD","unit":"integer nanodollars","rate_count":c.rates.len(),"effective_dates":"null effective_from means no start date: usage older than the catalogue is priced at today's published rates, labelled a current-rate equivalent (backdated), and is not what was actually paid at the time; rates with an explicit effective_from leave earlier events unpriced","basis":c.basis(),"sources":c.rates.iter().map(|r|r.source_url.clone()).collect::<std::collections::BTreeSet<_>>(),"server_tool_fees":ServerToolFees::bundled().map(|f| serde_json::json!({"version":f.version,"verified_at":f.verified_at,"fees":f.fees.iter().map(|fee| serde_json::json!({"provider":fee.provider,"tool":fee.tool,"usd_per_call":fee.nanos_per_call as f64 / 1e9,"source":fee.source_url})).collect::<Vec<_>>()}))})
        }
        Err(e) => serde_json::json!({"error":e.to_string()}),
    }
}

#[cfg(test)]
mod t3_tests {
    use super::*;
    use crate::usage::types::Tokens;
    use serde_json::Value;

    #[test]
    fn matches_fixtures_evaluated_by_the_installed_t3_pricer() {
        let catalogue = Catalogue::load(None).unwrap();
        let fixture: Value = serde_json::from_str(include_str!("../../tests/fixtures/usage/t3-pricing.json")).unwrap();
        for case in fixture["cases"].as_array().unwrap() {
            let provider = case["provider"].as_str().unwrap();
            let source = if case["reported_cost_nanos"].is_u64() { "claude_code" } else { "proxy" };
            let mut o =
                Observation::new(source, case["id"].as_str().unwrap().into(), provider, date_ms("2026-10-30").unwrap());
            o.actual_model = Some(case["model"].as_str().unwrap().into());
            let returned_tier = case["returned_tier"]
                .as_str()
                .unwrap_or_else(|| if provider == "anthropic" { case["speed"].as_str().unwrap() } else { "default" });
            o.service_tier = Some(returned_tier.into());
            o.set_requested_speed(case["speed"].as_str());
            // T3 intentionally ignores these premiums; retaining the raw fields
            // must not alter category costs or add reasoning to output twice.
            o.inference_geo = Some("us".into());
            o.completeness = "complete".into();
            o.tokens = Tokens {
                input: case["tokens"][0].as_u64(),
                cache_read: case["tokens"][1].as_u64(),
                cache_write: case["tokens"][2].as_u64(),
                output: case["tokens"][3].as_u64(),
                // Claude splits its writes by lifetime; T3 prices the one-hour part on its own.
                write_5m: case["write_1h"].as_u64().map(|h| case["tokens"][2].as_u64().unwrap() - h),
                write_1h: case["write_1h"].as_u64(),
                write_12h: if provider == "openai" { case["tokens"][2].as_u64() } else { None },
                reasoning: case["tokens"][3].as_u64(),
                ..Default::default()
            };
            if let Some(cost) = case["reported_cost_nanos"].as_u64() {
                o.numeric_metadata.insert("reported_cost_nanos".into(), cost);
            }
            o.validate().unwrap();
            let price = catalogue.price(&o);
            assert_eq!(price.cost_nanos, case["expected_nanos"].as_i64(), "{}", case["id"]);
            assert_eq!(o.service_tier.as_deref(), Some(returned_tier));
        }
    }

    #[test]
    fn missing_usage_stays_unknown_and_legacy_speed_is_labelled() {
        let catalogue = Catalogue::load(None).unwrap();
        let mut o = Observation::new("proxy", "disconnected".into(), "openai", date_ms("2026-10-30").unwrap());
        o.actual_model = Some("gpt-6.1-sol".into());
        o.status = Some(499);
        o.set_requested_speed(Some("priority"));
        assert_eq!(catalogue.price(&o).cost_nanos, None);
        assert_eq!(catalogue.price(&o).basis, "missing_tokens");
        o.tokens = Tokens {
            input: Some(198),
            cache_read: Some(200320),
            cache_write: Some(0),
            output: Some(735),
            ..Default::default()
        };
        o.completeness = "complete".into();
        o.service_tier = Some("default".into());
        assert_eq!(catalogue.price(&o).cost_nanos, Some(55_556_000));
        o.numeric_metadata.remove("requested_speed");
        let price = catalogue.price(&o);
        assert_eq!(price.cost_nanos, Some(27_778_000));
        assert!(price.partial);
        assert!(price.assumptions.iter().any(|a| a == "requested_speed_unavailable_returned_tier_used"));
    }
}

#[cfg(test)]
mod meta_t3_tests {
    use super::*;
    use crate::usage::types::Tokens;

    fn muse(model: &str, tokens: [Option<u64>; 4]) -> Snapshot {
        let mut o = Observation::new("proxy", "muse".into(), "meta", date_ms("2026-11-04").unwrap());
        o.actual_model = Some(model.into());
        o.completeness = if tokens.iter().all(Option::is_some) { "complete" } else { "partial" }.into();
        let [input, cache_read, cache_write, output] = tokens;
        o.tokens = Tokens { input, cache_read, cache_write, output, reasoning: Some(0), ..Default::default() };
        Catalogue::load(None).unwrap().price(&o)
    }

    #[test]
    fn muse_models_price_at_meta_rates_with_wonder_full_labelled_an_estimate() {
        // Token counts from production Muse Code requests on 2026-11-04.
        let spark = muse("muse-spark-1.3", [Some(3048), Some(15217), Some(0), Some(431)]);
        assert_eq!(spark.cost_nanos, Some(3048 * 1250 + 15217 * 150 + 431 * 4250));
        assert_eq!(spark.basis, "t3_current_rate_equivalent");
        assert!(!spark.partial, "{:?}", spark.assumptions);
        assert!(spark.assumptions.contains(&"single_speed_model".into()));
        for model in ["muse-spark-1.1", "muse-spark-1.2"] {
            assert_eq!(muse(model, [Some(3048), Some(15217), Some(0), Some(431)]).cost_nanos, spark.cost_nanos);
        }
        let contributor = muse("muse-spark-1.3-contributor", [Some(3048), Some(15217), Some(0), Some(431)]);
        assert_eq!(contributor.cost_nanos, Some(3048 * 100 + 15217 * 2 + 431 * 200));

        let tokens = [Some(457), Some(129_524), Some(0), Some(390)];
        let full = muse("muse-wonder-full-1.0", tokens);
        assert_eq!(full.cost_nanos, Some(457 * 4000 + 129_524 * 200 + 390 * 20_000));
        assert_eq!(full.cost_nanos, muse("muse-wonder-1.0", tokens).cost_nanos);
        assert!(full.partial && full.assumptions.contains(&"wonder_full_priced_at_wonder_rate".into()));
        assert!(!muse("muse-wonder-1.0", tokens).partial);
        assert_eq!(muse("muse-wonder-full-1.0-contributor", tokens).basis, "unknown_model");

        // Requests stored before cache writes were counted have no input; they stay unpriced.
        let old = muse("muse-wonder-full-1.0", [None, Some(129_524), None, Some(390)]);
        assert_eq!((old.cost_nanos, old.basis.as_str()), (None, "missing_tokens"));
    }

    /// Muse Ember at Meta's published rates: $0.10 input, $0.004 cached input and $0.50
    /// output per million tokens, three times that once a request's input, cached input
    /// included, is above 200,000 tokens, as T3 Code 0.1.11 prices it.
    #[test]
    fn muse_ember_prices_at_metas_rates() {
        let ember = muse("muse-ember-1.0", [Some(3048), Some(15_217), Some(0), Some(431)]);
        assert_eq!(ember.cost_nanos, Some(3048 * 100 + 15_217 * 4 + 431 * 500));
        assert!(!ember.partial, "{:?}", ember.assumptions);
        assert!(!ember.assumptions.contains(&"t3_long_prompt_rates".into()));
        let edge = muse("muse-ember-1.0", [Some(50_000), Some(150_000), Some(0), Some(431)]);
        assert_eq!(edge.cost_nanos, Some(50_000 * 100 + 150_000 * 4 + 431 * 500));
        let long = muse("muse-ember-1.0", [Some(50_000), Some(150_001), Some(0), Some(431)]);
        assert_eq!(long.cost_nanos, Some(50_000 * 300 + 150_001 * 12 + 431 * 1500));
        assert!(long.assumptions.contains(&"t3_long_prompt_rates".into()));

        // Muse Ember 1.1 is flat across the full 1M context window: $0.07 / $0.002 / $0.35.
        let ember11 = muse("muse-ember-1.1", [Some(50_000), Some(200_000), Some(0), Some(431)]);
        assert_eq!(ember11.cost_nanos, Some(50_000 * 70 + 200_000 * 2 + 431 * 350));
        assert!(!ember11.partial, "{:?}", ember11.assumptions);
        assert!(!ember11.assumptions.contains(&"t3_long_prompt_rates".into()));
    }
}

#[cfg(test)]
mod tier_tests {
    use super::*;
    use crate::usage::types::Tokens;
    fn event(provider: &str, model: &str) -> Observation {
        let mut o = Observation::new("proxy", "pricing-test".into(), provider, date_ms("2026-10-07").unwrap());
        o.actual_model = Some(model.into());
        o.inference_geo = Some("global".into());
        o.completeness = "complete".into();
        o.tokens = Tokens {
            input: Some(1000),
            cache_read: Some(200),
            cache_write: Some(100),
            write_5m: Some(50),
            write_1h: Some(50),
            output: Some(100),
            reasoning: Some(60),
            ..Default::default()
        };
        if provider == "openai" {
            o.tokens.write_5m = None;
            o.tokens.write_1h = None;
            o.tokens.write_30m = Some(100);
            o.tokens.write_12h = Some(0);
        }
        o
    }
    #[test]
    fn savings_use_saved_rates_and_compare_each_speed_without_tool_fees() {
        let c = Catalogue::load(None).unwrap();
        let mut o = event("openai", "gpt-6.1-sol");
        o.numeric_metadata.insert("web_search_requests".into(), 5);
        o.service_tier = Some("default".into());
        let base = 1000 * 2000 + 200 * 100 + 100 * 2500 + 100 * 10_000;
        for (tier, factor) in [("standard", 1), ("priority", 2), ("ultrafast", 6)] {
            o.set_requested_speed(Some(tier));
            let saved = c.price(&o);
            assert_eq!(saved.cost_nanos, Some(base * factor + 50_000_000));
            let details = saved.comparisons(&o.tokens, false);
            assert_eq!(details.cache_savings, Some(200 * 1900 * factor));
            assert_eq!(details.speed_premium, Some(base * (factor - 1)));
        }
        // gpt-5.4 Fast uses base rates after 272k, while standard doubles
        // its prompt rates and raises the output price by 50%.
        o.actual_model = Some("gpt-5.4".into());
        o.set_requested_speed(Some("fast"));
        o.tokens.input = Some(271_701);
        let details = c.price(&o).comparisons(&o.tokens, false);
        assert_eq!(details.cache_savings, Some(200 * (2500 - 250) * 2));
        assert_eq!(details.speed_premium, Some(100 * (30_000 - 22_500)));
        o.set_requested_speed(Some("standard"));
        assert_eq!(c.price(&o).comparisons(&o.tokens, false).cache_savings, Some(200 * (5000 - 500)));
    }

    #[test]
    fn comparisons_respect_region_lifetime_and_missing_rates() {
        let mut c = Catalogue::provider_fixture();
        c.local_override = true;
        let mut o = event("openai", "gpt-6.1-sol");
        o.service_tier = Some("priority".into());
        o.inference_geo = Some("us".into());
        o.tokens.write_30m = Some(0);
        o.tokens.write_12h = Some(100);
        let saved = c.price(&o);
        let details = saved.comparisons(&o.tokens, true);
        assert_eq!(details.cache_savings, Some(200 * 1900 * 2 * 11 / 10));
        assert_eq!(details.speed_premium, Some((1000 * 2000 + 200 * 100 + 100 * 5000 + 100 * 10_000) * 11 / 10));

        for tier in [None, Some("auto".to_owned())] {
            o.service_tier = tier;
            let standard = c.price(&o);
            assert_eq!(standard.comparisons(&o.tokens, true).speed_premium, Some(0));
        }

        let mut t3 = Catalogue::load(None).unwrap();
        let rate = t3.rates.iter_mut().find(|r| r.models.iter().any(|m| m == "gpt-6.1-sol")).unwrap();
        rate.cache_read_nanos_per_token = None;
        o.set_requested_speed(Some("standard"));
        let missing = t3.price(&o);
        assert!(missing.cost_nanos.is_some());
        assert_eq!(missing.comparisons(&o.tokens, false), Comparisons { cache_savings: None, speed_premium: Some(0) });
        o.set_requested_speed(Some("ultrafast"));
        o.actual_model = Some("gpt-6.3-astra".into());
        assert_eq!(t3.price(&o).comparisons(&o.tokens, false), Comparisons::default());
        o.numeric_metadata.insert("reported_cost_nanos".into(), 500);
        assert_eq!(t3.price(&o).comparisons(&o.tokens, false), Comparisons::default());
        // A cheap cache can make savings too large for a signed API amount.
        let mut extreme = saved;
        extreme.rate.as_mut().unwrap().input_nanos_per_token = i64::MAX;
        assert_eq!(extreme.comparisons(&o.tokens, true).cache_savings, None);
        assert_eq!(extreme.comparisons(&o.tokens, true).speed_premium, None);
    }

    #[test]
    fn wonder_standard_prices_cache_reads_without_a_context_premium_and_full_as_an_estimate() {
        let c = Catalogue::provider_fixture();
        let mut o = event("meta", "muse-wonder-1.0");
        o.service_tier = Some("standard".into());
        o.tokens.cache_write = Some(0);
        o.tokens.write_5m = None;
        o.tokens.write_1h = None;
        assert_eq!(c.price(&o).cost_nanos, Some(6_040_000));
        o.tokens.input = Some(1_000_000);
        assert_eq!(c.price(&o).cost_nanos, Some(4_002_040_000));
        let wonder = c.price(&o);
        assert!(!wonder.partial && wonder.assumptions.is_empty());
        o.actual_model = Some("muse-wonder-full-1.0".into());
        let full = c.price(&o);
        assert_eq!(full.cost_nanos, wonder.cost_nanos);
        assert!(full.partial && full.assumptions.contains(&"wonder_full_priced_at_wonder_rate".into()));
        for model in ["muse-wonder-1.0-contributor", "muse-wonder-full-1.0-contributor"] {
            o.actual_model = Some(model.into());
            assert_eq!(c.price(&o).basis, "unknown_model");
            assert!(c.price(&o).cost_nanos.is_none());
        }
    }

    /// Meta bills a Muse Ember request of more than 200,000 input tokens, cached ones
    /// included, at three times the rates, in full.
    #[test]
    fn ember_costs_three_times_as_much_past_200k_input_tokens_on_the_rate_card() {
        let c = Catalogue::provider_fixture();
        let mut o = event("meta", "muse-ember-1.0");
        o.service_tier = Some("standard".into());
        o.tokens.cache_write = Some(0);
        o.tokens.write_5m = None;
        o.tokens.write_1h = None;
        o.tokens.output = Some(431);
        (o.tokens.input, o.tokens.cache_read) = (Some(50_000), Some(150_000));
        assert_eq!(c.price(&o).cost_nanos, Some(50_000 * 100 + 150_000 * 4 + 431 * 500));
        assert!(c.price(&o).assumptions.is_empty());
        o.tokens.cache_read = Some(150_001);
        assert_eq!(c.price(&o).cost_nanos, Some(50_000 * 300 + 150_001 * 12 + 431 * 1500));

        o.actual_model = Some("muse-ember-1.1".into());
        assert_eq!(c.price(&o).cost_nanos, Some(50_000 * 70 + 150_001 * 2 + 431 * 350));
        assert!(c.price(&o).assumptions.is_empty());
    }

    #[test]
    fn server_tool_fees_join_the_token_cost_and_unpriced_calls_stay_partial() {
        let c = Catalogue::provider_fixture();
        let mut o = event("openai", "gpt-6.1-terra");
        o.service_tier = Some("standard".into());
        let tokens_only = c.price(&o).cost_nanos.unwrap();
        // Two searches at $10 per 1,000 calls add exactly 20,000,000 nanos;
        // a web fetch carries no per-call fee.
        o.numeric_metadata.insert("web_search_requests".into(), 2);
        o.numeric_metadata.insert("web_fetch_requests".into(), 1);
        let priced = c.price(&o);
        assert_eq!(priced.cost_nanos, Some(tokens_only + 20_000_000));
        assert!(priced.assumptions.contains(&"server_tool_fees_included".into()));
        // Code execution is billed by container time: counted, never free.
        o.numeric_metadata.insert("code_execution_requests".into(), 1);
        let priced = c.price(&o);
        assert_eq!(priced.cost_nanos, Some(tokens_only + 20_000_000));
        assert!(priced.partial && priced.assumptions.contains(&"code_execution_time_unpriced".into()));
        // A count so large the fee overflows keeps the token cost and is partial.
        o.numeric_metadata.remove("code_execution_requests");
        o.numeric_metadata.insert("web_search_requests".into(), 1_000_000_000_000);
        let priced = c.price(&o);
        assert_eq!(priced.cost_nanos, Some(tokens_only), "the token cost survives");
        assert!(priced.partial && priced.assumptions.contains(&"server_tool_fees_unpriced".into()));
        o.numeric_metadata.insert("web_search_requests".into(), 2);
        // A bundled fee table decodes, and the strict catalogue types keep
        // accepting a catalogue document without any fee fields in it.
        let fees = ServerToolFees::bundled().unwrap();
        assert_eq!(fees.per_call("anthropic", "web_search"), Some(10_000_000));
        assert!(serde_json::from_str::<Catalogue>(include_str!("rates.json")).is_ok());
        // Anthropic search counts price on a Claude model too.
        let mut o = event("anthropic", "claude-sonnet-4-6");
        let tokens_only = c.price(&o).cost_nanos;
        o.numeric_metadata.insert("web_search_requests".into(), 1);
        assert_eq!(c.price(&o).cost_nanos, tokens_only.map(|n| n + 10_000_000));
    }

    #[test]
    fn terra_prices_cache_lifetimes_tiers_and_context_boundaries() {
        let c = Catalogue::provider_fixture();
        let mut o = event("openai", "gpt-6.1-terra");
        o.service_tier = Some("standard".into());
        assert_eq!(c.price(&o).cost_nanos, Some(1_635_000));
        for (tier, expected) in [("batch", 817_500), ("flex", 817_500), ("fast", 3_270_000), ("priority", 3_270_000)] {
            o.service_tier = Some(tier.into());
            assert_eq!(c.price(&o).cost_nanos, Some(expected), "{tier}");
        }
        o.service_tier = Some("ultrafast".into());
        assert_eq!(c.price(&o).basis, "unsupported_service_tier");
        o.service_tier = Some("standard".into());
        o.tokens.input = Some(271700); // Inclusive prompt = exactly 272K.
        assert_eq!(c.price(&o).cost_nanos, Some(272_335_000));
        o.tokens.input = Some(271701);
        assert_eq!(c.price(&o).cost_nanos, Some(544_422_000));
        o.tokens.write_30m = Some(0);
        o.tokens.write_12h = Some(100);
        assert_eq!(c.price(&o).cost_nanos, Some(544_672_000));
        o.inference_geo = Some("us".into());
        assert_eq!(c.price(&o).cost_nanos, Some(599_139_200));
    }

    #[test]
    fn haiku55_threshold_includes_cache_reads_and_both_write_lifetimes() {
        let c = Catalogue::provider_fixture();
        let mut o = event("anthropic", "claude-haiku-5-5");
        o.service_tier = Some("standard".into());
        o.tokens.input = Some(99700); // Cache reads/writes bring the prompt to 100K.
        assert_eq!(c.price(&o).cost_nanos, Some(10_038_250));
        o.tokens.input = Some(99701);
        assert_eq!(c.price(&o).cost_nanos, Some(50_191_750));
        o.service_tier = Some("batch".into());
        assert_eq!(c.price(&o).cost_nanos, Some(25_095_875));
        o.inference_geo = Some("us".into());
        assert_eq!(c.price(&o).cost_nanos, Some(27_605_463));
    }

    #[test]
    fn tier_context_and_region_are_exact() {
        let c = Catalogue::provider_fixture();
        let mut o = event("openai", "gpt-6.1-sol");
        o.service_tier = Some("standard".into());
        assert_eq!(c.price(&o).cost_nanos, Some(3_270_000));
        o.service_tier = Some("flex".into());
        assert_eq!(c.price(&o).cost_nanos, Some(1_635_000));
        o.service_tier = Some("priority".into());
        assert_eq!(c.price(&o).cost_nanos, Some(6_540_000));
        o.tokens.input = Some(272001);
        assert_eq!(c.price(&o).cost_nanos, Some(2_180_088_000));
        o.inference_geo = Some("us".into());
        assert_eq!(c.price(&o).cost_nanos, Some(2_398_096_800));
    }
    #[test]
    fn anthropic_batch_and_ttl_subsets() {
        let c = Catalogue::provider_fixture();
        let mut o = event("anthropic", "claude-sonnet-5-5");
        o.service_tier = Some("batch".into());
        assert_eq!(c.price(&o).cost_nanos, Some(1_672_500));
        o.service_tier = Some("priority".into());
        assert_eq!(c.price(&o).cost_nanos, None);
        o.actual_model = None;
        o.requested_model = Some("claude-sonnet-5-5".into());
        assert_eq!(c.price(&o).basis, "unknown_model");
    }
    #[test]
    fn sonnet_cache_discount_is_model_specific() {
        let c = Catalogue::provider_fixture();
        let mut o = event("anthropic", "claude-sonnet-5-5");
        o.service_tier = Some("standard".into());
        o.tokens = Tokens {
            input: Some(0),
            cache_read: Some(1_000_000),
            cache_write: Some(0),
            output: Some(0),
            ..Default::default()
        };
        assert_eq!(c.price(&o).cost_nanos, Some(100_000_000));
        o.actual_model = Some("claude-sonnet-5".into());
        assert_eq!(c.price(&o).cost_nanos, Some(200_000_000));
    }
    #[test]
    fn sonnet_5_6_matches_5_5_including_cache_reads_and_both_write_lifetimes() {
        let provider = Catalogue::provider_fixture();
        let t3 = Catalogue::load(None).unwrap();
        let cost = 1000 * 2000 + 200 * 100 + 50 * 2500 + 50 * 4000 + 100 * 10_000;
        for model in ["claude-sonnet-5-5", "claude-sonnet-5-6"] {
            let mut o = event("anthropic", model);
            o.event_at_ms = date_ms("2026-12-21").unwrap();
            o.service_tier = Some("standard".into());
            for catalogue in [&provider, &t3] {
                assert_eq!(catalogue.price(&o).cost_nanos, Some(cost));
                assert_eq!(catalogue.price_cost_only(&o), Some(cost));
            }
            o.service_tier = Some("batch".into());
            assert_eq!(provider.price(&o).cost_nanos, Some(cost / 2));
            assert_eq!(t3.price(&o).cost_nanos, Some(cost));
            o.service_tier = Some("fast".into());
            assert_eq!(provider.price(&o).basis, "unsupported_service_tier");
        }
    }

    #[test]
    fn opus_5_6_prices_both_cache_lifetimes_without_a_fast_premium() {
        let provider = Catalogue::provider_fixture();
        let t3 = Catalogue::load(None).unwrap();
        let mut o = event("anthropic", "claude-opus-5-6");
        o.event_at_ms = date_ms("2026-12-21").unwrap();
        o.service_tier = Some("standard".into());
        let cost = 1000 * 4000 + 200 * 200 + 50 * 5000 + 50 * 8000 + 100 * 20_000;
        for catalogue in [&provider, &t3] {
            assert_eq!(catalogue.price(&o).cost_nanos, Some(cost));
            assert_eq!(catalogue.price_cost_only(&o), Some(cost));
        }
        o.service_tier = Some("batch".into());
        assert_eq!(provider.price(&o).cost_nanos, Some(cost / 2));
        o.service_tier = Some("fast".into());
        assert_eq!(provider.price(&o).basis, "unsupported_service_tier");
        assert_eq!(t3.price(&o).cost_nanos, Some(cost));
    }

    #[test]
    fn fable_and_mythos_5_2_cost_less_than_5_1_and_fast_doubles_them() {
        // 1,000 input, 200 cache reads, 50 five-minute and 50 one-hour writes, 100 output.
        let provider = Catalogue::provider_fixture();
        let t3 = Catalogue::load(None).unwrap();
        let standard = 1000 * 8000 + 200 * 200 + 50 * 10_000 + 50 * 16_000 + 100 * 40_000;
        // T3 prices one-hour writes at their own rate too, but has no Batch discount.
        let t3_standard = standard;
        for model in ["claude-fable-5-2", "claude-mythos-5-2"] {
            let mut o = event("anthropic", model);
            for (tier, cost, t3_cost) in [
                ("standard", standard, t3_standard),
                ("fast", standard * 2, t3_standard * 2),
                ("batch", standard / 2, t3_standard),
            ] {
                o.service_tier = Some(tier.into());
                assert_eq!(provider.price(&o).cost_nanos, Some(cost), "{model} {tier}");
                let snapshot = t3.price(&o);
                assert_eq!(snapshot.cost_nanos, Some(t3_cost), "{model} {tier}");
                assert!(!snapshot.assumptions.contains(&"speed_rate_unavailable_standard_rate_used".into()));
            }
            o.inference_geo = Some("us".into());
            o.service_tier = Some("standard".into());
            assert_eq!(provider.price(&o).cost_nanos, Some(standard * 11 / 10), "{model}");
        }
        let mut o = event("anthropic", "claude-fable-5-1");
        o.service_tier = Some("standard".into());
        assert_eq!(
            provider.price(&o).cost_nanos,
            Some(1000 * 10_000 + 200 * 250 + 50 * 12_500 + 50 * 20_000 + 100 * 50_000)
        );
    }
    #[test]
    fn antigravity_price_aliases_leave_history_and_custom_rates_intact() {
        let c = Catalogue::load(None).unwrap();
        let priced = |model: &str| {
            let mut o = event("antigravity", model);
            o.event_at_ms = date_ms("2026-12-15").unwrap();
            o
        };
        for (alias, base) in [
            ("gemini-4-neon-b", "gemini-4-neon"),
            ("gemini-4-neon-h", "gemini-4-neon"),
            ("gemini-pro-orchestrator-neon", "gemini-4-neon"),
            ("gemini-pro-orchestrator-argon", "gemini-4-argon"),
            ("gemini-pro-orchestrator", "gemini-4-carbon"),
        ] {
            let o = priced(alias);
            let price = c.price(&o);
            assert!(price.cost_nanos.is_some() && price.partial);
            assert_eq!(price.cost_nanos, c.price(&priced(base)).cost_nanos);
            assert!(price.assumptions.iter().any(|a| a == "antigravity_gemini_price_alias"));
            assert_eq!(o.actual_model.as_deref(), Some(alias));
        }
        for provider in ["antigravity", "google"] {
            let mut custom = c.clone();
            custom.local_override = true;
            let mut rate = c.price(&priced("gemini-4-neon")).rate.unwrap();
            rate.provider = provider.into();
            rate.models = vec!["gemini-4-neon-b".into()];
            rate.input_nanos_per_token = 12345;
            custom.rates.push(rate);
            for id in ["gemini-4-neon-b", " Gemini-4-Neon-B ", "gemini-4-neon-b[1m]"] {
                let price = custom.price(&priced(id));
                assert_eq!(price.rate.unwrap().input_nanos_per_token, 12345);
                assert!(!price.assumptions.iter().any(|a| a == "antigravity_gemini_price_alias"));
            }
        }
        assert_eq!(c.price(&priced("gemini-4-neon-z")).basis, "unknown_model");
        assert_eq!(c.price(&event("gemini", "gemini-4-neon-b")).basis, "unknown_model");
    }

    /// Google's list price applies whichever Google service ran the model. Antigravity's
    /// effort-named variants cost what the model costs, and its Claude models are
    /// estimates at Anthropic's rates.
    #[test]
    fn google_models_cost_googles_price_on_ai_studio_vertex_and_antigravity() {
        let provider = Catalogue::provider_fixture();
        let t3 = Catalogue::load(None).unwrap();
        let google = |service: &str, model: &str, day: &str| {
            let mut o = event(service, model);
            o.event_at_ms = date_ms(day).unwrap();
            o.service_tier = Some("standard".into());
            // Gemini reports no cache writes; its thinking is part of the output.
            o.tokens = Tokens {
                input: Some(10_000),
                cache_read: Some(40_000),
                cache_write: Some(0),
                output: Some(2_000),
                reasoning: Some(500),
                ..Default::default()
            };
            o
        };
        let cost = |input: i64, read: i64, output: i64| 10_000 * input + 40_000 * read + 2_000 * output;
        for (model, antigravity, day, (input, read, output)) in [
            ("gemini-4-neon", "gemini-4-neon-xhigh", "2026-11-20", (3000, 150, 15_000)),
            ("gemini-4-hydrogen", "gemini-4-hydrogen-low", "2026-11-20", (1500, 75, 7500)),
            // Carbon and Argon double on 1 December 2026, the Flash models on 1 January 2027.
            ("gemini-4-carbon", "gemini-4-carbon-medium", "2026-11-30", (2000, 100, 10_000)),
            ("gemini-4-carbon", "gemini-4-carbon-high", "2026-12-01", (4000, 200, 20_000)),
            ("gemini-4-argon", "gemini-4-argon-high", "2026-11-30", (2000, 100, 10_000)),
            ("gemini-4-argon", "gemini-4-argon-low", "2026-12-01", (4000, 200, 20_000)),
            ("gemini-3.8-flash", "gemini-3.8-flash-high", "2026-12-31", (750, 75, 3750)),
            ("gemini-3.8-flash", "gemini-3.8-flash-high", "2027-01-01", (1500, 150, 7500)),
            ("gemini-3.7-flash", "gemini-3.7-flash-high", "2026-12-31", (750, 75, 3750)),
            ("gemini-3.7-flash", "gemini-3.7-flash-high", "2027-01-01", (1500, 150, 7500)),
            ("gemini-3.5-flash-lite", "gemini-3.5-flash-lite", "2026-11-20", (300, 30, 2500)),
        ] {
            for (service, name) in [("gemini", model), ("vertex", model), ("antigravity", antigravity)] {
                let o = google(service, name, day);
                for catalogue in [&provider, &t3] {
                    let price = catalogue.price(&o);
                    assert_eq!(price.cost_nanos, Some(cost(input, read, output)), "{service} {name} {day}");
                    assert_eq!(price.rate.unwrap().provider, "google");
                }
            }
        }
        // Batch and Flex halve every category and Priority is 1.8 times, on the rate card.
        let mut o = google("gemini", "gemini-4-neon", "2026-11-20");
        for (tier, times) in [("batch", [1, 2]), ("flex", [1, 2]), ("priority", [9, 5])] {
            o.service_tier = Some(tier.into());
            assert_eq!(provider.price(&o).cost_nanos, Some(cost(3000, 150, 15_000) * times[0] / times[1]), "{tier}");
        }
        // Flash-Lite's Flex and Priority cache reads break the ratio, so only Batch is priced.
        let mut o = google("gemini", "gemini-3.5-flash-lite", "2026-11-20");
        o.service_tier = Some("flex".into());
        assert_eq!(provider.price(&o).basis, "unsupported_service_tier");
        // 3.1 Pro costs more for a prompt of more than 200,000 tokens, cached ones included.
        for (service, name) in [("gemini", "gemini-3.1-pro-preview"), ("antigravity", "gemini-3.1-pro-low")] {
            let mut o = google(service, name, "2026-11-20");
            o.tokens.input = Some(160_000);
            assert_eq!(provider.price(&o).cost_nanos, Some(cost(2000, 200, 12_000) + 150_000 * 2000), "{name}");
            assert_eq!(t3.price(&o).cost_nanos, Some(cost(2000, 200, 12_000) + 150_000 * 2000), "{name}");
            o.tokens.input = Some(160_001);
            let above = 160_001 * 4000 + 40_000 * 400 + 2_000 * 18_000;
            assert_eq!(provider.price(&o).cost_nanos, Some(above), "{name}");
            assert_eq!(t3.price(&o).cost_nanos, Some(above), "{name}");
        }
        // Claude on Antigravity is an estimate at Anthropic's price for the same model.
        for (antigravity, anthropic) in [
            ("claude-opus-5-5", "claude-opus-5-5"),
            ("claude-opus-5-5-max", "claude-opus-5-5"),
            ("claude-opus-4-6-thinking", "claude-opus-4-6"),
        ] {
            let resold = google("antigravity", antigravity, "2026-11-20");
            let direct = google("anthropic", anthropic, "2026-11-20");
            for catalogue in [&provider, &t3] {
                let price = catalogue.price(&resold);
                assert!(price.cost_nanos.is_some(), "{antigravity}");
                assert_eq!(price.cost_nanos, catalogue.price(&direct).cost_nanos, "{antigravity}");
                assert!(price.partial);
                assert!(price.assumptions.contains(&"antigravity_claude_priced_at_anthropic_rate".into()));
            }
        }
        // No guessed prices: models without a published rate, and other makers' names on Google.
        for (service, name) in [
            ("antigravity", "gpt-oss-120b-medium"),
            ("antigravity", "gemini-pro-agent"),
            ("antigravity", "gemini-3-flash"),
            ("gemini", "claude-opus-5-5"),
            ("vertex", "gemini-2.5-pro"),
        ] {
            let o = google(service, name, "2026-11-20");
            for catalogue in [&provider, &t3] {
                assert_eq!(catalogue.price(&o).basis, "unknown_model", "{service} {name}");
            }
        }
    }
    #[test]
    fn astra_63_prices_fast_cache_and_long_prompts_without_ultrafast() {
        let provider = Catalogue::provider_fixture();
        let t3 = Catalogue::load(None).unwrap();
        let mut o = event("openai", "gpt-6.3-astra");
        o.event_at_ms = date_ms("2026-12-11").unwrap();
        let standard = 1000 * 8000 + 200 * 400 + 100 * 10_000 + 100 * 40_000;
        for tier in ["ultrafast", "flex"] {
            o.service_tier = Some(tier.into());
            assert_eq!(provider.price(&o).basis, "unsupported_service_tier");
        }
        o.service_tier = Some("batch".into());
        assert_eq!(provider.price(&o).cost_nanos, Some(standard / 2));
        for (tier, factor) in [("standard", 1), ("fast", 2), ("priority", 2)] {
            o.service_tier = Some(tier.into());
            for catalogue in [&provider, &t3] {
                o.tokens.input = Some(1000);
                assert_eq!(catalogue.price(&o).cost_nanos, Some(standard * factor));
                o.tokens.input = Some(271_700);
                assert_eq!(catalogue.price(&o).cost_nanos, Some((standard + 270_700 * 8000) * factor));
                o.tokens.input = Some(271_701);
                let long = 271_701 * 16_000 + 200 * 800 + 100 * 20_000 + 100 * 60_000;
                assert_eq!(catalogue.price(&o).cost_nanos, Some(long * factor));
                assert!(!catalogue.price(&o).rate.unwrap().tier_multipliers.contains_key("ultrafast"));
            }
        }
        o.service_tier = Some("standard".into());
        o.tokens.write_30m = Some(0);
        o.tokens.write_12h = Some(100);
        assert_eq!(provider.price(&o).cost_nanos, Some(271_701 * 16_000 + 200 * 800 + 100 * 40_000 + 100 * 60_000));
    }

    #[test]
    fn gpt_6_2_prices_and_ultrafast_triples_until_march_2027_then_goes_to_six_times() {
        // 1,000 input, 200 cache reads, 100 thirty-minute writes, 100 output.
        let provider = Catalogue::provider_fixture();
        let t3 = Catalogue::load(None).unwrap();
        for (model, input, read, write, output) in
            [("gpt-6.2-astra", 8000, 400, 10_000, 40_000), ("gpt-6.2-sol", 2000, 100, 2500, 10_000)]
        {
            let standard = 1000 * input + 200 * read + 100 * write + 100 * output;
            let mut o = event("openai", model);
            for (tier, cost) in [("standard", standard), ("batch", standard / 2), ("fast", standard * 2)] {
                o.service_tier = Some(tier.into());
                assert_eq!(provider.price(&o).cost_nanos, Some(cost), "{model} {tier}");
            }
            // Flex is not offered for GPT-6.2.
            o.service_tier = Some("flex".into());
            assert_eq!(provider.price(&o).basis, "unsupported_service_tier", "{model}");
            o.service_tier = Some("ultrafast".into());
            for (day, times) in [("2026-11-18", 3), ("2027-02-28", 3), ("2027-03-01", 6)] {
                o.event_at_ms = date_ms(day).unwrap();
                assert_eq!(provider.price(&o).cost_nanos, Some(standard * times), "{model} {day}");
                let snapshot = t3.price(&o);
                assert_eq!(snapshot.cost_nanos, Some(standard * times), "{model} {day}");
            }
            // Past 272K input tokens, cached and written ones included, input and
            // cache double and output is one and a half times.
            o.service_tier = Some("standard".into());
            o.tokens.input = Some(271_700);
            assert_eq!(provider.price(&o).cost_nanos, Some(standard + 270_700 * input), "{model}");
            assert_eq!(t3.price(&o).cost_nanos, Some(standard + 270_700 * input), "{model}");
            o.tokens.input = Some(271_701);
            let long = 271_701 * input * 2 + 200 * read * 2 + 100 * write * 2 + 100 * output * 3 / 2;
            assert_eq!(provider.price(&o).cost_nanos, Some(long), "{model}");
            // T3 too, and its long-prompt rates have their own Ultrafast price.
            assert_eq!(t3.price(&o).cost_nanos, Some(long), "{model}");
            o.service_tier = Some("ultrafast".into());
            assert_eq!(t3.price(&o).cost_nanos, Some(long * 6), "{model}");
        }
    }
    #[test]
    fn haiku_threshold_prices_each_cache_ttl_and_includes_cached_input() {
        let c = Catalogue::provider_fixture();
        let mut o = event("anthropic", "claude-haiku-5-5");
        o.service_tier = Some("standard".into());
        o.tokens = Tokens {
            input: Some(99_000),
            cache_read: Some(500),
            cache_write: Some(500),
            write_5m: Some(200),
            write_1h: Some(300),
            output: Some(100),
            ..Default::default()
        };
        assert_eq!(c.price(&o).cost_nanos, Some(10_040_000));
        o.tokens.input = Some(99_001);
        assert_eq!(c.price(&o).cost_nanos, Some(50_200_500));
        o.inference_geo = Some("us".into());
        assert_eq!(c.price(&o).cost_nanos, Some(55_220_550));
        o.service_tier = Some("batch".into());
        assert_eq!(c.price(&o).cost_nanos, Some(27_610_275));
        o.tokens.write_1h = None;
        assert_eq!(c.price(&o).basis, "unknown_cache_write_ttl");
    }
    #[test]
    fn published_speed_multipliers_and_context_restrictions_are_model_specific() {
        let c = Catalogue::provider_fixture();
        let mut o = event("openai", "gpt-6.1-sol");
        o.service_tier = Some("ultrafast".into());
        assert_eq!(c.price(&o).cost_nanos, Some(19_620_000));
        o.tokens.cache_write = Some(0);
        o.tokens.write_5m = None;
        o.tokens.write_1h = None;
        o.tokens.write_30m = None;
        o.tokens.write_12h = None;
        o.actual_model = Some("gpt-5.5".into());
        o.service_tier = Some("fast".into());
        assert_eq!(c.price(&o).cost_nanos, Some(20_250_000));
        o.tokens.input = Some(272_001);
        assert_eq!(c.price(&o).basis, "unsupported_service_tier_context");
        o.service_tier = Some("flex".into());
        assert!(c.price(&o).cost_nanos.is_some());
        o.actual_model = Some("gpt-5-mini".into());
        o.tokens.input = Some(1_000);
        o.service_tier = Some("priority".into());
        assert_eq!(c.price(&o).cost_nanos, Some(819_000));
    }
    #[test]
    fn display_aliases_match_without_guessing_unknown_models_or_losing_exact_overrides() {
        let mut c = Catalogue::provider_fixture();
        let mut o = event("anthropic", "  CLAUDE-SONNET-5-5 [1M]  ");
        o.service_tier = Some("standard".into());
        let alias = c.price(&o).cost_nanos;
        o.actual_model = Some("claude-sonnet-5-5".into());
        assert_eq!(alias, c.price(&o).cost_nanos);
        let mut custom = c.rates.iter().find(|r| r.models.contains(&"claude-sonnet-5-5".into())).unwrap().clone();
        custom.models = vec!["CLAUDE-SONNET-5-5".into()];
        custom.input_nanos_per_token = 10_000;
        c.rates.push(custom);
        o.actual_model = Some("CLAUDE-SONNET-5-5".into());
        assert_eq!(c.price(&o).cost_nanos, alias.map(|n| n + 8_000_000));
        o.actual_model = Some("claude-sonnet-5-5-unknown".into());
        assert_eq!(c.price(&o).basis, "unknown_model");
    }
    #[test]
    fn unavailable_claude_region_is_an_explicit_global_estimate() {
        let c = Catalogue::provider_fixture();
        let mut o = event("anthropic", "claude-opus-5-5");
        o.service_tier = Some("standard".into());
        let global = c.price(&o).cost_nanos.unwrap();
        o.inference_geo = Some("not_available".into());
        let assumed = c.price(&o);
        assert_eq!(assumed.cost_nanos, Some(global));
        assert!(assumed.partial);
        assert!(assumed.assumptions.contains(&"inference_region_unavailable_global_rate_assumed".into()));
        o.service_tier = Some("fast".into());
        assert_eq!(c.price(&o).cost_nanos, Some(global * 2));
        o.service_tier = Some("batch+fast".into());
        assert_eq!(c.price(&o).basis, "unsupported_service_tier");
        o.inference_geo = Some("unknown_region".into());
        assert_eq!(c.price(&o).basis, "unsupported_inference_region");
    }
    #[test]
    fn override_is_distinct_and_historical_boundary_is_exclusive() {
        let mut c = Catalogue::provider_fixture();
        let rate = c.rates.iter_mut().find(|r| r.models.contains(&"gpt-6.1-sol".into())).unwrap();
        rate.effective_from = Some("2025-01-01".into());
        rate.effective_until = Some("2026-10-07".into());
        let path = std::env::temp_dir().join(format!("fusebox-rates-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&path, serde_json::to_vec(&c).unwrap()).unwrap();
        let c = Catalogue::load(Some(&path)).unwrap();
        std::fs::remove_file(path).unwrap();
        let mut o = event("openai", "gpt-6.1-sol");
        assert_eq!(c.price(&o).basis, "outside_effective_period");
        o.event_at_ms -= 1;
        let p = c.price(&o);
        assert!(p.cost_nanos.is_some());
        assert!(p.local_override);
        assert!(p.catalogue_version.starts_with("local:"));
        assert!(p.basis.starts_with("local_override:"));
    }
    #[test]
    fn no_start_rate_backdates_older_events_without_partial() {
        let c = Catalogue::provider_fixture();
        let mut o = event("anthropic", "claude-sonnet-4-6");
        o.service_tier = Some("standard".into());
        o.event_at_ms = date_ms("2025-01-01").unwrap();
        let p = c.price(&o);
        assert!(p.cost_nanos.is_some(), "{}", p.basis);
        assert_eq!(p.basis, "current_rate_equivalent");
        assert_eq!(serde_json::to_value(&p).unwrap()["backdated"], true);
        assert!(p.assumptions.is_empty() && !p.partial);
        o.event_at_ms = date_ms(&c.verified_at).unwrap();
        let p = c.price(&o);
        assert_eq!((p.cost_nanos.is_some(), p.basis.as_str()), (true, "current_rate_equivalent"));
        assert_eq!(serde_json::to_value(&p).unwrap()["backdated"], false);
    }
    #[test]
    fn explicit_start_rate_keeps_older_events_unpriced() {
        let mut c = Catalogue::provider_fixture();
        let rate = c.rates.iter_mut().find(|r| r.models.contains(&"claude-sonnet-4-6".into())).unwrap();
        rate.effective_from = Some("2026-01-01".into());
        let mut o = event("anthropic", "claude-sonnet-4-6");
        o.service_tier = Some("standard".into());
        o.event_at_ms = date_ms("2026-01-01").unwrap() - 1;
        let p = c.price(&o);
        assert_eq!((p.cost_nanos, p.basis.as_str()), (None, "outside_effective_period"));
        o.event_at_ms += 1;
        let p = c.price(&o);
        assert_eq!(p.basis, "api_rate_estimate");
        assert_ne!(serde_json::to_value(&p).unwrap()["backdated"], true);
    }
}
