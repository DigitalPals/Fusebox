//! Capabilities follow the resolved upstream route, including aliases/prefixes.
//! Shared names and fallback groups advertise only what every route guarantees.
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::accounts::{Account, Only, Provider};
use crate::discovery::{AccountSnapshot, Freshness, RouteEntry};
use crate::state::App;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Capabilities {
    #[serde(skip_serializing_if = "Option::is_none", alias = "context-window")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "max-output-tokens")]
    pub max_output_tokens: Option<u64>,
    /// None means unknown, rather than text-only or no image support.
    #[serde(skip_serializing_if = "Option::is_none", alias = "input-modalities")]
    pub input_modalities: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "output-modalities")]
    pub output_modalities: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "tool-calling")]
    pub tool_calling: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "reasoning-efforts")]
    pub reasoning_efforts: Option<Vec<String>>,
}

impl Capabilities {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.context_window != Some(0) && self.max_output_tokens != Some(0),
            "Model token limits must be positive"
        );
        for list in [&self.input_modalities, &self.output_modalities, &self.reasoning_efforts].into_iter().flatten() {
            anyhow::ensure!(
                list.len() <= 32 && list.iter().all(|s| !s.trim().is_empty() && s.len() <= 64),
                "Invalid model capability list"
            );
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    fn overlay(&mut self, other: &Self) {
        if other.context_window.is_some() {
            self.context_window = other.context_window;
        }
        if other.max_output_tokens.is_some() {
            self.max_output_tokens = other.max_output_tokens;
        }
        if other.input_modalities.is_some() {
            self.input_modalities.clone_from(&other.input_modalities);
        }
        if other.output_modalities.is_some() {
            self.output_modalities.clone_from(&other.output_modalities);
        }
        if other.tool_calling.is_some() {
            self.tool_calling = other.tool_calling;
        }
        if other.reasoning_efforts.is_some() {
            self.reasoning_efforts.clone_from(&other.reasoning_efforts);
        }
    }
}

fn positive(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.parse().ok()).filter(|n| *n > 0)
}

fn strings(v: &Value) -> Option<Vec<String>> {
    let a = v.as_array()?;
    a.iter().map(|s| s.as_str().map(|s| s.to_ascii_lowercase())).collect()
}

pub fn claude(v: &Value) -> Capabilities {
    let caps = &v["capabilities"];
    let mut modalities = strings(&v["input_modalities"]);
    if modalities.is_none() {
        // A definite no is useful too; absent support stays unknown.
        if let Some(image) =
            caps["image_input"]["supported"].as_bool().or_else(|| caps["vision"]["supported"].as_bool())
        {
            modalities = Some(if image { vec!["text".into(), "image".into()] } else { vec!["text".into()] });
        }
    }
    let efforts = caps["effort"]
        .as_object()
        .filter(|_| caps["effort"]["supported"] == true)
        .map(|e| e.iter().filter(|(_, v)| v["supported"] == true).map(|(k, _)| k.clone()).collect());
    Capabilities {
        context_window: positive(&v["max_input_tokens"]).or_else(|| positive(&v["context_window"])),
        max_output_tokens: positive(&v["max_tokens"]).or_else(|| positive(&v["max_output_tokens"])),
        input_modalities: modalities,
        output_modalities: strings(&v["output_modalities"]),
        tool_calling: caps["tool_use"]["supported"].as_bool(),
        reasoning_efforts: efforts,
    }
}

pub fn codex(v: &Value) -> Capabilities {
    Capabilities {
        context_window: positive(&v["context_window"]),
        max_output_tokens: positive(&v["max_output_tokens"]),
        input_modalities: strings(&v["input_modalities"]),
        output_modalities: strings(&v["output_modalities"]),
        tool_calling: v["supports_tool_calls"].as_bool(),
        reasoning_efforts: v["supported_reasoning_levels"]
            .as_array()
            .map(|levels| levels.iter().filter_map(|l| l["effort"].as_str().map(String::from)).collect()),
    }
}

pub(crate) type CodexVersion = (u32, u32, u32);

pub(crate) fn codex_version(s: &str) -> Option<CodexVersion> {
    let s = s.trim();
    let core = s.strip_prefix(['v', 'V']).unwrap_or(s).split(['-', '+']).next()?;
    crate::clients::parse(core)
}

/// Apply compatibility to the caller's copy, leaving discovery and other clients alone.
pub(crate) fn filter_codex_levels(template: &mut Value, version: Option<CodexVersion>) {
    let messages = &template["model_messages"];
    let persistent = version.is_none_or(|v| v >= (0, 177, 0))
        && messages["persistent_instructions"].as_str().is_some_and(|s| !s.trim().is_empty())
        && messages["persistent_turn_budget"]["budget_seconds"].as_u64().is_some_and(|n| n > 0);
    let supported = |level: &str| match level {
        "persistent" => persistent,
        "max" | "ultra" => version.is_none_or(|v| v >= (0, 144, 0)),
        _ => true,
    };
    let replace_default = template["default_reasoning_level"].as_str().is_some_and(|s| !supported(s));
    let Some(levels) = template.get_mut("supported_reasoning_levels").and_then(Value::as_array_mut) else {
        return;
    };
    fn effort(level: &Value) -> Option<&str> {
        level["effort"].as_str().or_else(|| level.as_str())
    }
    levels.retain(|level| effort(level).is_none_or(supported));
    if replace_default {
        let fallback = ["high", "medium"]
            .into_iter()
            .find(|&s| levels.iter().any(|l| effort(l) == Some(s)))
            .or_else(|| levels.iter().find_map(effort));
        if let Some(level) = fallback {
            template["default_reasoning_level"] = level.into();
        } else if let Some(obj) = template.as_object_mut() {
            obj.remove("default_reasoning_level");
        }
    }
}

static EMPTY_CAPS: Capabilities = Capabilities {
    context_window: None,
    max_output_tokens: None,
    input_modalities: None,
    output_modalities: None,
    tool_calling: None,
    reasoning_efforts: None,
};

fn intersect<'a>(mut lists: impl Iterator<Item = Option<&'a [String]>>) -> Option<Vec<String>> {
    let mut result = lists.next()??.to_vec();
    for list in lists {
        let list = list?;
        result.retain(|s| list.contains(s));
    }
    Some(result)
}

fn minimum(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    let mut values = values;
    let mut min = values.next()??;
    for value in values {
        min = min.min(value?);
    }
    Some(min)
}

fn combine_refs(caps: &[&Capabilities]) -> Capabilities {
    Capabilities {
        context_window: minimum(caps.iter().map(|c| c.context_window)),
        max_output_tokens: minimum(caps.iter().map(|c| c.max_output_tokens)),
        input_modalities: intersect(caps.iter().map(|c| c.input_modalities.as_deref())),
        output_modalities: intersect(caps.iter().map(|c| c.output_modalities.as_deref())),
        tool_calling: if caps.iter().any(|c| c.tool_calling == Some(false)) {
            Some(false)
        } else if !caps.is_empty() && caps.iter().all(|c| c.tool_calling == Some(true)) {
            Some(true)
        } else {
            None
        },
        reasoning_efforts: intersect(caps.iter().map(|c| c.reasoning_efforts.as_deref())),
    }
}

fn combine(caps: &[Capabilities]) -> Capabilities {
    let refs: Vec<&Capabilities> = caps.iter().collect();
    combine_refs(&refs)
}

fn combine_routes(routes: &[RouteEntry]) -> Capabilities {
    let refs: Vec<&Capabilities> =
        routes.iter().map(|(_, m)| m.as_ref().map_or(&EMPTY_CAPS, |(l, _)| &l.capabilities)).collect();
    combine_refs(&refs)
}

fn capabilities_from_routes(cfg: &crate::config::Config, public: &str, routes: &[RouteEntry]) -> Capabilities {
    let mut caps = combine_routes(routes);
    if let Some(overrides) = cfg.model_capabilities.get(public) {
        caps.overlay(overrides);
    }
    caps
}

fn shared_codex_template(routes: &[RouteEntry]) -> Option<&Value> {
    let mut best: Option<(&Value, Freshness, &str)> = None;
    for (provider, entry) in routes {
        if *provider != Provider::Codex {
            return None;
        }
        let Some((listed, freshness)) = entry else {
            continue;
        };
        let Some(raw) = listed.codex.as_ref() else {
            continue;
        };
        let slug = raw["slug"].as_str()?;
        if let Some((_, best_freshness, best_slug)) = best {
            if !best_slug.eq_ignore_ascii_case(slug) {
                return None;
            }
            if *freshness > best_freshness {
                best = Some((raw, *freshness, slug));
            }
        } else {
            best = Some((raw, *freshness, slug));
        }
    }
    best.map(|(raw, _, _)| raw)
}

fn codex_template_from_routes(cfg: &crate::config::Config, public: &str, routes: &[RouteEntry]) -> Option<Value> {
    let mut template = shared_codex_template(routes)?.clone();
    template["slug"] = public.into();
    template["upgrade"] = Value::Null;
    let caps = capabilities_from_routes(cfg, public, routes);
    if let Some(n) = caps.context_window {
        template["context_window"] = n.into();
    }
    if let Some(modalities) = caps.input_modalities {
        template["input_modalities"] = serde_json::json!(modalities);
    }
    Some(template)
}

fn routes(app: &App, public: &str) -> Vec<RouteEntry> {
    let (only, model) = app.pool.route(public);
    let matched: Vec<(Arc<Account>, String)> = app
        .pool
        .all()
        .into_iter()
        .filter(|a| !a.state.lock().disabled)
        .filter_map(|a| {
            let canonical = app.pool.resolve_account(&a, &model, only.as_ref())?;
            Some((a, canonical))
        })
        .collect();
    if matched.is_empty() {
        return Vec::new();
    }
    app.models.listed_batch(&matched)
}

fn direct(app: &App, cfg: &crate::config::Config, public: &str) -> Capabilities {
    let routes = routes(app, public);
    capabilities_from_routes(cfg, public, &routes)
}

pub fn capabilities(app: &App, public: &str) -> Capabilities {
    let cfg = app.cfg();
    let mut caps = match cfg.model_groups.get(public) {
        Some(group) => combine(&group.models.iter().map(|id| direct(app, &cfg, id)).collect::<Vec<_>>()),
        None => direct(app, &cfg, public),
    };
    if let Some(overrides) = cfg.model_capabilities.get(public) {
        caps.overlay(overrides);
    }
    caps
}

/// Preserve the provider's complete Codex template. Inventing a sparse template
/// can silently drop tools/instructions. Mixed routes cannot share one template.
#[cfg_attr(not(test), allow(dead_code))]
pub fn codex_template(app: &App, public: &str) -> Option<Value> {
    let cfg = app.cfg();
    if cfg.model_groups.contains_key(public) {
        return None;
    }
    let routes = routes(app, public);
    codex_template_from_routes(&cfg, public, &routes)
}

/// Reusable snapshot of enabled accounts and their discovered `Arc<Listed>` entries
/// so `/api/models` and Codex catalogs compute metadata in a single pass.
pub(crate) struct CatalogSnapshot {
    cfg: Arc<crate::config::Config>,
    accounts: Vec<Arc<Account>>,
    listed: Vec<AccountSnapshot>,
}

impl CatalogSnapshot {
    pub(crate) fn new(app: &App) -> Self {
        let cfg = app.cfg();
        let accounts: Vec<Arc<Account>> = app.pool.all().into_iter().filter(|a| !a.state.lock().disabled).collect();
        let listed = app.models.snapshot_for(&accounts);
        Self { cfg, accounts, listed }
    }

    pub(crate) fn cfg(&self) -> &crate::config::Config {
        &self.cfg
    }

    fn routes_for(&self, app: &App, only: Option<&Only>, model: &str) -> Vec<RouteEntry> {
        self.accounts
            .iter()
            .zip(&self.listed)
            .filter_map(|(a, models)| {
                let canonical = app.pool.resolve_account(a, model, only)?;
                let listed = models.as_ref().and_then(|(list, freshness)| {
                    let found = list.iter().find(|m| m.id.eq_ignore_ascii_case(&canonical)).cloned()?;
                    Some((found, *freshness))
                });
                Some((a.provider, listed))
            })
            .collect()
    }

    fn direct(&self, app: &App, public: &str) -> Capabilities {
        let (only, model) = app.pool.route(public);
        let routes = self.routes_for(app, only.as_ref(), &model);
        capabilities_from_routes(&self.cfg, public, &routes)
    }

    fn group_capabilities(&self, app: &App, public: &str, group: &crate::config::ModelGroup) -> Capabilities {
        let member_caps: Vec<Capabilities> = group.models.iter().map(|id| self.direct(app, id)).collect();
        let mut caps = combine(&member_caps);
        if let Some(overrides) = self.cfg.model_capabilities.get(public) {
            caps.overlay(overrides);
        }
        caps
    }

    pub(crate) fn capabilities(&self, app: &App, public: &str) -> Capabilities {
        match self.cfg.model_groups.get(public) {
            Some(group) => self.group_capabilities(app, public, group),
            None => self.direct(app, public),
        }
    }

    /// Computes `(capabilities, has_codex_template)` in a single pass using the
    /// already-split `(only, model)` from `app.pool.route(public)`.
    pub(crate) fn describe(&self, app: &App, public: &str, only: Option<&Only>, model: &str) -> (Capabilities, bool) {
        if let Some(group) = self.cfg.model_groups.get(public) {
            return (self.group_capabilities(app, public, group), false);
        }
        let routes = self.routes_for(app, only, model);
        let caps = capabilities_from_routes(&self.cfg, public, &routes);
        let has_codex = shared_codex_template(&routes).is_some();
        (caps, has_codex)
    }

    /// Resolves a model's Codex catalog template using the already-locked snapshot.
    pub(crate) fn codex_template(&self, app: &App, public: &str) -> Option<Value> {
        if self.cfg.model_groups.contains_key(public) {
            return None;
        }
        let (only, model) = app.pool.route(public);
        let routes = self.routes_for(app, only.as_ref(), &model);
        codex_template_from_routes(&self.cfg, public, &routes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::Listed;
    use serde_json::json;

    #[test]
    fn discovery_keeps_reported_limits_without_guessing_missing_capabilities() {
        let caps = claude(
            &json!({"max_input_tokens":200000,"max_tokens":64000,"capabilities":{"image_input":{"supported":true},"tool_use":{"supported":false}}}),
        );
        assert_eq!(caps.context_window, Some(200000));
        assert_eq!(caps.max_output_tokens, Some(64000));
        assert!(caps.input_modalities.unwrap().contains(&"image".into()));
        assert_eq!(caps.tool_calling, Some(false));
        assert!(codex(&json!({})).is_empty());
    }

    #[test]
    fn shared_routes_use_smallest_limits_and_common_capabilities() {
        let a = codex(&json!({"context_window":500000,"input_modalities":["text","image"]}));
        let b = codex(&json!({"context_window":128000,"input_modalities":["text"]}));
        let caps = combine(&[a.clone(), b]);
        assert_eq!(caps.context_window, Some(128000));
        assert_eq!(caps.input_modalities, Some(vec!["text".into()]));
        assert!(combine(&[a, Capabilities::default()]).is_empty(), "an unreported route is unknown");
    }

    #[test]
    fn shared_codex_template_handles_partial_discovery_and_prefers_freshest_version() {
        let old_tpl = json!({"slug":"gpt-6.3-astra","context_window":272000,"version_tag":"old"});
        let new_tpl = json!({"slug":"gpt-6.3-astra","context_window":272000,"version_tag":"new"});
        let other_tpl = json!({"slug":"gpt-6-astra","context_window":272000});
        let make =
            |slug: &str, tpl: Value| Arc::new(Listed { id: slug.into(), codex: Some(tpl), ..Default::default() });
        let t1 = chrono::DateTime::from_timestamp(1_700_000_000, 0);
        let t2 = chrono::DateTime::from_timestamp(1_700_000_100, 0);

        // Codex OAuth + OpenAI API key (no discovery entry) keeps the Codex template.
        let routes = vec![
            (Provider::Codex, Some((make("gpt-6.3-astra", new_tpl.clone()), (Some((0, 177, 1)), t2)))),
            (Provider::Codex, None),
        ];
        assert_eq!(shared_codex_template(&routes), Some(&new_tpl));

        // Two Codex accounts at different discovery versions pick the newer client_version.
        let routes = vec![
            (Provider::Codex, Some((make("gpt-6.3-astra", old_tpl.clone()), (Some((0, 166, 0)), t2)))),
            (Provider::Codex, Some((make("gpt-6.3-astra", new_tpl.clone()), (Some((0, 177, 1)), t1)))),
        ];
        assert_eq!(shared_codex_template(&routes), Some(&new_tpl));

        // Two different upstream Codex models behind one alias cannot share one template.
        let routes = vec![
            (Provider::Codex, Some((make("gpt-6.3-astra", new_tpl.clone()), (Some((0, 177, 1)), t2)))),
            (Provider::Codex, Some((make("gpt-6-astra", other_tpl), (Some((0, 177, 1)), t2)))),
        ];
        assert_eq!(shared_codex_template(&routes), None);

        // Mixing in a non-Codex provider refuses a Codex template.
        let routes = vec![
            (Provider::Codex, Some((make("gpt-6.3-astra", new_tpl), (Some((0, 177, 1)), t2)))),
            (Provider::Claude, None),
        ];
        assert_eq!(shared_codex_template(&routes), None);
    }

    #[test]
    fn codex_and_devin_pool_preserves_codex_templates_and_capabilities_for_dotted_models() {
        let dir = std::env::temp_dir().join(format!("fusebox-catalog-codex-devin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("codex-a.json"),
            r#"{"type":"codex","access_token":"tok","email":"c@example.invalid","account_id":"acct-1"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("devin-a.json"),
            r#"{"type":"devin","session_token":"tok","email":"d@example.invalid"}"#,
        )
        .unwrap();
        let cfg = crate::config::Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
        let app = App::new(cfg, dir.join("config.yaml"));
        let _ = std::fs::remove_dir_all(&dir);

        let codex_acct = app.pool.all().into_iter().find(|a| a.provider == Provider::Codex).unwrap();
        let make_entry = |slug: &str| Listed {
            id: slug.into(),
            capabilities: codex(&json!({"context_window": 1_050_000, "input_modalities": ["text", "image"]})),
            codex: Some(json!({"slug": slug, "context_window": 1_050_000})),
            ..Default::default()
        };
        app.models
            .record_versioned(
                &codex_acct,
                chrono::Utc::now(),
                Ok((vec![make_entry("gpt-6.3-astra"), make_entry("gpt-5.5")], None, Some("0.177.1".into()))),
            )
            .unwrap();

        let snap = CatalogSnapshot::new(&app);
        for slug in ["gpt-6.3-astra", "gpt-5.5"] {
            assert!(codex_template(&app, slug).is_some(), "{slug}: codex_template must survive Devin in pool");
            assert!(snap.codex_template(&app, slug).is_some(), "{slug}: snapshot codex_template must survive");
            assert_eq!(capabilities(&app, slug).context_window, Some(1_050_000), "{slug}: caps must not be wiped");
        }
    }
}
