//! For whoever runs Fusebox: `/readyz` says whether it can take requests, and
//! `/metrics` exposes its counters to Prometheus (with the dashboard's authentication).

use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde_json::json;

use crate::accounts::Availability;
use crate::state::App;
pub mod performance;

/// `0.4.0 (1a2b3c4)`, or `0.4.0` when the commit isn't known (see build.rs).
pub const VERSION: &str = env!("FUSEBOX_VERSION");

/// Shared by client status, readiness and metrics. Call before locking account state.
pub(crate) fn availability(app: &App, acct: &crate::accounts::Account) -> Availability {
    let local = acct.availability();
    if local == Availability::Ready
        && acct.provider == crate::accounts::Provider::Antigravity
        && app.antigravity_tos_paused_until().is_some()
    {
        return Availability::Paused;
    }
    local
}

fn account_ready(app: &App, acct: &crate::accounts::Account) -> bool {
    availability(app, acct) == Availability::Ready
}

/// Short fixed reason for a 503 `/readyz` response, without account identifiers,
/// model names or internal error details.
fn readyz_reason(total: usize, ready: usize, usage_ok: bool) -> Option<&'static str> {
    match (total == 0, ready > 0, usage_ok) {
        (_, true, true) => None,
        (true, false, false) => Some("no accounts configured and usage database unavailable"),
        (false, false, false) => Some("no ready accounts and usage database unavailable"),
        (_, true, false) => Some("usage database unavailable"),
        (true, false, true) => Some("no accounts configured"),
        (false, false, true) => Some("no ready accounts"),
    }
}

/// Ready means it can answer: the usage database (when on) works and at least one
/// enabled account can route a model right now. Liveness stays `/healthz`.
pub async fn readyz(State(app): State<Arc<App>>) -> Response {
    let accounts = app.pool.all();
    let mut counts = std::collections::BTreeMap::new();
    for account in &accounts {
        *counts.entry(availability(&app, account)).or_insert(0usize) += 1;
    }
    let ready = counts.remove(&Availability::Ready).unwrap_or_default();
    let usage = match (&app.usage, &app.usage_error) {
        (Some(store), _) => {
            let state = store.health()["state"].as_str().unwrap_or("unknown").to_string();
            if state == "stopped" { "error".to_string() } else { state }
        }
        (None, Some(_)) => "error".into(),
        (None, None) => "off".into(),
    };
    let usage_ok = usage != "error";
    let ok = ready > 0 && usage_ok;
    let status = if ok { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    let mut body = json!({
        "status": if ok { "ready" } else { "unavailable" },
        "accounts": { "ready": ready, "total": accounts.len() },
        "usage": usage,
    });
    if let Some(reason) = readyz_reason(accounts.len(), ready, usage_ok) {
        body["reason"] = json!(reason);
        body["not_ready"] = json!(counts);
    }
    (status, axum::Json(body)).into_response()
}

/// Prometheus label values escape backslashes, quotes and newlines.
fn label(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

pub async fn metrics(State(app): State<Arc<App>>) -> Response {
    let mut out = String::new();
    let now = Utc::now();
    let mut metric = |name: &str, kind: &str, help: &str, rows: Vec<(String, f64)>| {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
        for (labels, value) in rows {
            let _ = if labels.is_empty() {
                writeln!(out, "{name} {value}")
            } else {
                writeln!(out, "{name}{{{labels}}} {value}")
            };
        }
    };
    let commit = env!("FUSEBOX_COMMIT");
    metric(
        "fusebox_build_info",
        "gauge",
        "The running version.",
        vec![(format!("version=\"{}\",commit=\"{commit}\"", env!("CARGO_PKG_VERSION")), 1.0)],
    );
    metric(
        "fusebox_uptime_seconds",
        "gauge",
        "Seconds since start.",
        vec![(String::new(), (now - app.started).num_seconds() as f64)],
    );
    let totals = app.stats.totals.lock().clone();
    metric(
        "fusebox_requests_total",
        "counter",
        "Requests since start, by outcome.",
        vec![
            ("outcome=\"ok\"".into(), totals.ok as f64),
            ("outcome=\"failed\"".into(), totals.failed as f64),
            ("outcome=\"cancelled\"".into(), totals.cancelled as f64),
        ],
    );
    metric(
        "fusebox_private_events_dropped_total",
        "counter",
        "Private Responses events (Codex's and Meta's) left out for clients that aren't Codex, by client program.",
        crate::proxy::private_dropped()
            .into_iter()
            .map(|(client, n)| (format!("client=\"{}\"", label(client)), n as f64))
            .collect(),
    );
    metric(
        "fusebox_requests_in_flight",
        "gauge",
        "Requests being answered now.",
        vec![(String::new(), app.stats.active.load(Ordering::Relaxed) as f64)],
    );
    metric(
        "fusebox_tokens_total",
        "counter",
        "Tokens since start: input (with cache writes), output and cache reads.",
        vec![
            ("kind=\"input\"".into(), totals.input_tokens as f64),
            ("kind=\"output\"".into(), totals.output_tokens as f64),
            ("kind=\"cached\"".into(), totals.cache_tokens as f64),
        ],
    );
    let mut ready = Vec::new();
    let mut in_flight = Vec::new();
    let mut requests = Vec::new();
    let mut failures = Vec::new();
    let mut used = Vec::new();
    let mut resets = Vec::new();
    for a in app.pool.all() {
        let id =
            format!("account=\"{}\",provider=\"{}\",label=\"{}\"", label(&a.id), a.provider.as_str(), label(&a.label));
        // Before the state lock, which `account_ready` takes too.
        let up = account_ready(&app, &a);
        let st = a.state.lock();
        ready.push((id.clone(), f64::from(u8::from(up))));
        in_flight.push((id.clone(), st.active_requests.load(Ordering::Relaxed) as f64));
        requests.push((id.clone(), st.counters.requests as f64));
        failures.push((id.clone(), st.counters.failures as f64));
        for w in st.quota.windows.iter().filter(|w| w.resets_at.is_none_or(|t| t > now)) {
            let window = match &w.model {
                Some(m) => format!("{}:{m}", w.name),
                None => w.name.clone(),
            };
            let wl = format!("{id},window=\"{}\"", label(&window));
            used.push((wl.clone(), w.used));
            if let Some(t) = w.resets_at {
                resets.push((wl, t.timestamp() as f64));
            }
        }
    }
    metric("fusebox_account_ready", "gauge", "1 when the account can take requests.", ready);
    metric("fusebox_account_in_flight", "gauge", "Requests on the account now.", in_flight);
    metric("fusebox_account_requests_total", "counter", "Requests the account answered since start.", requests);
    metric("fusebox_account_failures_total", "counter", "Failed requests on the account since start.", failures);
    metric("fusebox_account_quota_used_percent", "gauge", "Subscription usage window, percent used.", used);
    metric("fusebox_account_quota_resets_timestamp_seconds", "gauge", "When a usage window resets.", resets);
    // Dismissing a fault in the dashboard hides it there, not from monitoring.
    let faults = crate::push::every_fault(&app);
    let mut kinds = std::collections::BTreeMap::<String, usize>::new();
    for f in faults.as_array().into_iter().flatten() {
        *kinds.entry(f["kind"].as_str().unwrap_or("other").to_string()).or_default() += 1;
    }
    metric(
        "fusebox_faults",
        "gauge",
        "What has tripped, as the dashboard's faults button lists it, dismissed or not.",
        kinds.into_iter().map(|(k, n)| (format!("kind=\"{}\"", label(&k)), n as f64)).collect(),
    );
    let cfg = app.cfg();
    let (hits, misses, entries, bytes) = app.embedding_cache.lock().stats(&cfg.embeddings);
    metric(
        "fusebox_embedding_cache_lookups_total",
        "counter",
        "Exact embedding result cache lookups since start.",
        vec![("result=\"hit\"".into(), hits as f64), ("result=\"miss\"".into(), misses as f64)],
    );
    metric(
        "fusebox_embedding_cache_entries",
        "gauge",
        "Exact embedding results retained.",
        vec![(String::new(), entries as f64)],
    );
    metric(
        "fusebox_embedding_cache_bytes",
        "gauge",
        "Serialized bytes of retained embedding results.",
        vec![(String::new(), bytes as f64)],
    );
    let clients: Vec<_> = cfg.named_clients.iter().map(|c| (c.id.clone(), app.clients.spend(&c.id))).collect();
    metric(
        "fusebox_client_tokens_today",
        "gauge",
        "A named client's counted tokens today (cache reads excluded).",
        clients.iter().map(|(id, s)| (format!("client=\"{}\"", label(id)), s.tokens_today as f64)).collect(),
    );
    metric(
        "fusebox_client_spend_month_usd",
        "gauge",
        "A named client's estimated spend this month at API list prices.",
        clients.iter().map(|(id, s)| (format!("client=\"{}\"", label(id)), s.usd_month)).collect(),
    );
    if let Some(store) = &app.usage {
        let health = store.health();
        metric(
            "fusebox_usage_store_healthy",
            "gauge",
            "1 when the usage database writes cleanly.",
            vec![(String::new(), f64::from(u8::from(health["state"] == "healthy")))],
        );
        metric(
            "fusebox_usage_dropped_total",
            "counter",
            "Usage observations dropped by this writer.",
            vec![(String::new(), health["dropped"].as_f64().unwrap_or(0.0))],
        );
    }
    app.stats.performance.lock().render(&mut out);
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], out).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_values_are_escaped() {
        assert_eq!(label("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }

    #[test]
    fn readyz_reason_returns_short_fixed_messages_only_when_unavailable() {
        assert_eq!(readyz_reason(2, 1, true), None);
        assert_eq!(readyz_reason(0, 0, true), Some("no accounts configured"));
        assert_eq!(readyz_reason(2, 0, true), Some("no ready accounts"));
        assert_eq!(readyz_reason(2, 2, false), Some("usage database unavailable"));
        assert_eq!(readyz_reason(0, 0, false), Some("no accounts configured and usage database unavailable"));
        assert_eq!(readyz_reason(2, 0, false), Some("no ready accounts and usage database unavailable"));
    }

    #[test]
    fn account_ready_respects_antigravity_global_tos_pause_and_holds() {
        let dir = std::env::temp_dir().join(format!("fusebox-metrics-ready-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("antigravity-a.json"),
            json!({
                "type": "antigravity",
                "access_token": "tok-a",
                "refresh_token": "ref-a",
                "project_id": "p"
            })
            .to_string(),
        )
        .unwrap();
        let cfg = crate::config::Config {
            auth_dir: dir.to_string_lossy().into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "codex-k".into(), ..Default::default() }],
            ..Default::default()
        };
        let app = App::new(cfg, dir.join("config.yaml"));
        let ag = app.pool.get("file:antigravity-a.json").unwrap();
        let codex = app.pool.all().into_iter().find(|a| a.provider == crate::accounts::Provider::Codex).unwrap();

        assert!(account_ready(&app, &ag));
        assert!(account_ready(&app, &codex));

        // Pool-wide Antigravity TOS pause takes direct Antigravity accounts offline without affecting Codex.
        app.arm_antigravity_tos_pause(3600);
        assert!(!account_ready(&app, &ag));
        assert!(account_ready(&app, &codex));

        ag.state.lock().disabled = true;
        assert!(availability(&app, &ag) == Availability::Disabled);
        ag.state.lock().disabled = false;

        // Clearing the global pause restores Antigravity readiness.
        *app.antigravity_tos_pause_until.lock() = None;
        assert!(account_ready(&app, &ag));

        // Per-account Google hold also makes Antigravity unready until released.
        ag.hold_for_google(crate::antigravity::Hold {
            kind: crate::antigravity::HoldKind::Verify,
            message: "verify".into(),
            link: None,
            link_text: None,
            since: Utc::now(),
            error_id: None,
        });
        assert!(!account_ready(&app, &ag));
        ag.release_google_hold();
        assert!(account_ready(&app, &ag));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
