//! Provider payloads are partial observations. Never turn a missing number into
//! zero, a balance into dollars, or a feature allowance into an account limit.
use super::*;

fn field<'a>(v: &'a Value, snake: &str, camel: &str) -> &'a Value {
    v.get(snake).or_else(|| v.get(camel)).unwrap_or(&Value::Null)
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok()).filter(|n| n.is_finite())
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

fn reset(v: &Value) -> Option<DateTime<Utc>> {
    for key in ["resets_at", "resetsAt", "reset_at", "resetAt", "reset_time", "resetTime"] {
        let raw = &v[key];
        if let Some(t) = raw.as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok()) {
            return Some(t.with_timezone(&Utc));
        }
        if let Some(n) = number(raw).filter(|n| *n > 0.0)
            && let Some(t) = ts(n as i64)
        {
            return Some(t);
        }
    }
    number(field(v, "reset_after_seconds", "resetAfterSeconds"))
        .or_else(|| number(field(v, "resets_in_seconds", "resetsInSeconds")))
        .filter(|n| *n >= 0.0 && *n < 366.0 * 86_400.0)
        .and_then(|n| Utc::now().checked_add_signed(chrono::Duration::seconds(n as i64)))
}

fn limit(id: &str, name: &str, scope: Scope, raw: &Value) -> Limit {
    let cap = number(&raw["limit"]);
    let used = number(&raw["used"]);
    let remaining = number(&raw["remaining"]);
    let percent = number(field(raw, "remaining_percent", "remainingPercent"))
        .map(|n| 100.0 - n)
        .or_else(|| number(field(raw, "used_percent", "usedPercent")))
        .or_else(|| cap.filter(|n| *n > 0.0).and_then(|c| remaining.map(|r| (1.0 - r / c) * 100.0)))
        .or_else(|| cap.filter(|n| *n > 0.0).and_then(|c| used.map(|u| u / c * 100.0)))
        .or_else(|| (cap == Some(0.0)).then_some(100.0));
    Limit {
        id: id.into(),
        name: name.into(),
        scope,
        used_percent: percent.map(|n| n.clamp(0.0, 100.0)),
        used,
        limit: cap,
        remaining,
        unit: text(&raw["unit"]),
        unlimited: raw["unlimited"].as_bool(),
        enabled: None,
        resets_at: reset(raw),
    }
}

fn rate(v: &Value, id: &str, name: &str, scope: Scope, skip_untimed_account: bool, out: &mut Reading) {
    if !v.is_object() {
        return;
    }
    let reached = field(v, "limit_reached", "limitReached") == true || v["allowed"] == false;
    let account = scope == Scope::Account;
    let mut exhausted_resets = Vec::new();
    let mut exhausted = false;
    for (snake, camel, short) in
        [("primary_window", "primaryWindow", "primary"), ("secondary_window", "secondaryWindow", "secondary")]
    {
        let w = v.get(snake).or_else(|| v.get(camel)).or_else(|| v.get(short)).unwrap_or(&Value::Null);
        if !w.is_object() {
            continue;
        }
        let used = number(field(w, "used_percent", "usedPercent")).or_else(|| reached.then_some(100.0));
        let Some(used) = used else { continue };
        let secs = number(field(w, "limit_window_seconds", "limitWindowSeconds"))
            .or_else(|| number(field(w, "window_minutes", "windowMinutes")).map(|m| m * 60.0))
            .filter(|s| *s >= 1.0 && s.fract() == 0.0 && *s < 366.0 * 86_400.0)
            .map(|s| s as i64);
        let used = if reached && used >= 99.0 { 100.0 } else { used.clamp(0.0, 100.0) };
        let recorded = !account || secs.is_some() || !skip_untimed_account;
        if used >= 100.0 {
            if recorded {
                exhausted = true;
            }
            exhausted_resets.extend(reset(w));
        }
        if account {
            if let Some(s) = secs {
                out.windows.push(Window { name: label(s), used, resets_at: reset(w), model: None });
            } else if !skip_untimed_account {
                let mut l = limit(
                    &format!("{id}:{snake}"),
                    &format!("{name} · {}", snake.trim_end_matches("_window")),
                    scope.clone(),
                    w,
                );
                l.used_percent = Some(used);
                out.limits.push(l);
            }
        } else {
            let mut l = limit(
                &format!("{id}:{snake}"),
                &format!("{name} · {}", secs.map(label).unwrap_or_else(|| snake.trim_end_matches("_window").into())),
                scope.clone(),
                w,
            );
            l.used_percent = Some(used);
            out.limits.push(l);
        }
    }
    // An explicit provider gate matters even without percentages/window lengths.
    // Keep it separate so a later `allowed: true` can clear precisely this gate.
    if reached || v["allowed"] == true || field(v, "limit_reached", "limitReached") == false {
        let mut l = limit(&format!("{id}:gate"), name, scope, v);
        l.used_percent = Some(if reached && !exhausted { 100.0 } else { 0.0 });
        if reached {
            // A known exhausted window supplies the gate's renewal. Do not
            // guess a renewal from a window which still has headroom.
            l.resets_at = exhausted_resets.into_iter().max().or(l.resets_at);
        }
        out.limits.push(l);
    }
}

/// ChatGPT Pro plans currently have no 5-hour limit. Usage then lists a single account
/// window, a week, as `primary_window` with `secondary_window: null`, where plans with
/// the limit list it as a window of its own. So both slots must be there, every window
/// must say how long it is, and none may be shorter than a day; anything less proves nothing.
pub(super) fn codex_no_five_hour(v: &Value) -> bool {
    let rate = field(v, "rate_limit", "rateLimit");
    let mut windows = 0;
    for (snake, camel) in [("primary_window", "primaryWindow"), ("secondary_window", "secondaryWindow")] {
        let Some(w) = rate.get(snake).or_else(|| rate.get(camel)) else { return false };
        if w.is_null() {
            continue;
        }
        match number(field(w, "limit_window_seconds", "limitWindowSeconds")) {
            Some(s) if (86_400.0..366.0 * 86_400.0).contains(&s) && s.fract() == 0.0 => windows += 1,
            _ => return false,
        }
    }
    windows > 0
}

fn codex_rate_object(v: &Value) -> Option<&Value> {
    [v.get("rate_limit"), v.get("rateLimit"), v.get("rate_limits"), v.get("rateLimits")]
        .into_iter()
        .flatten()
        .find(|candidate| candidate.is_object())
}

fn codex_model_candidate(candidate: &str) -> bool {
    let lower = candidate.to_ascii_lowercase();
    (lower.starts_with("gpt-") || lower.starts_with("codex-")) && crate::discovery::valid_model_id(candidate)
}

fn codex_normalize_limit_id(raw: &str, keep_codex_model: bool) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    let is_model = if keep_codex_model {
        (lower.starts_with("gpt-") || lower.starts_with("codex-")) && crate::discovery::valid_model_id(&lower)
    } else {
        lower.starts_with("gpt-") && crate::discovery::valid_model_id(&lower)
    };
    if is_model { lower } else { lower.replace('-', "_") }
}

fn codex_additional_limit(
    item: &Value,
    fallback_feature: Option<&str>,
    keep_codex_model: bool,
    index: usize,
    out: &mut Reading,
) {
    if !item.is_object() {
        return;
    }
    let rate_obj = codex_rate_object(item).unwrap_or(item);
    let raw_feature = text(field(item, "metered_feature", "meteredFeature"))
        .or_else(|| text(field(item, "metered_limit_name", "meteredLimitName")))
        .or_else(|| text(field(item, "limit_id", "limitId")))
        .or_else(|| text(field(rate_obj, "metered_feature", "meteredFeature")))
        .or_else(|| text(field(rate_obj, "metered_limit_name", "meteredLimitName")))
        .or_else(|| text(field(rate_obj, "limit_id", "limitId")))
        .or_else(|| fallback_feature.map(str::trim).filter(|s| !s.is_empty()).map(String::from));
    let feature = raw_feature.as_deref().map(|f| codex_normalize_limit_id(f, keep_codex_model));
    let name = text(field(item, "limit_name", "limitName"))
        .or_else(|| text(field(rate_obj, "limit_name", "limitName")))
        .or_else(|| raw_feature.clone())
        .unwrap_or_else(|| format!("Additional allowance {}", index + 1));
    let model_id = text(field(item, "model_id", "modelId")).or_else(|| text(field(rate_obj, "model_id", "modelId")));
    let scope = model_id
        .or_else(|| feature.as_ref().filter(|f| codex_model_candidate(f)).cloned())
        .map(Scope::Model)
        .unwrap_or_else(|| {
            Scope::Feature(feature.clone().unwrap_or_else(|| codex_normalize_limit_id(&name, keep_codex_model)))
        });
    let key = feature.unwrap_or_else(|| codex_normalize_limit_id(&name, keep_codex_model));
    rate(rate_obj, &format!("additional:{key}"), &name, scope, false, out);
}

fn codex_additional_limits(v: &Value, keep_codex_model: bool, out: &mut Reading) {
    let additional = field(v, "additional_rate_limits", "additionalRateLimits");
    if let Some(items) = additional.as_array() {
        for (i, item) in items.iter().enumerate() {
            codex_additional_limit(item, None, keep_codex_model, i, out);
        }
    } else if let Some(map) = additional.as_object() {
        for (i, (key, item)) in map.iter().enumerate() {
            codex_additional_limit(item, Some(key), false, i, out);
        }
    }
}

fn codex_credits(v: &Value, out: &mut Reading) {
    if v.is_object() {
        let mut l = limit("credits", "Account credits", Scope::Credits, v);
        l.remaining = number(&v["balance"]);
        out.limits.push(l);
    }
}

pub(super) fn codex(v: &Value) -> Reading {
    let mut out = Reading {
        plan: text(field(v, "plan_type", "planType")),
        no_five_hour: codex_no_five_hour(v),
        ..Default::default()
    };
    rate(field(v, "rate_limit", "rateLimit"), "codex", "Account allowance", Scope::Account, false, &mut out);
    rate(
        field(v, "code_review_rate_limit", "codeReviewRateLimit"),
        "code_review",
        "Code review",
        Scope::Feature("code_review".into()),
        false,
        &mut out,
    );
    codex_additional_limits(v, true, &mut out);
    let spend = field(field(v, "spend_control", "spendControl"), "individual_limit", "individualLimit");
    if spend.is_object() {
        out.limits.push(limit("individual_spending", "Individual spending limit", Scope::Account, spend));
    }
    codex_credits(&v["credits"], &mut out);
    out
}

/// Parses a WebSocket `codex.rate_limits` event using the same canonical window
/// and limit IDs as `/wham/usage`, without treating partial events as a full refresh.
pub(super) fn codex_event(v: &Value) -> Reading {
    let rl = codex_rate_object(v).unwrap_or(v);
    let mut out = Reading {
        plan: text(field(v, "plan_type", "planType")).or_else(|| text(field(rl, "plan_type", "planType"))),
        ..Default::default()
    };
    let metered_name = text(field(v, "metered_limit_name", "meteredLimitName"))
        .or_else(|| text(field(v, "metered_feature", "meteredFeature")))
        .or_else(|| text(field(v, "limit_id", "limitId")))
        .or_else(|| text(field(rl, "metered_limit_name", "meteredLimitName")))
        .or_else(|| text(field(rl, "metered_feature", "meteredFeature")))
        .or_else(|| text(field(rl, "limit_id", "limitId")))
        .or_else(|| text(field(v, "limit_name", "limitName")))
        .or_else(|| text(field(rl, "limit_name", "limitName")));
    let is_account = metered_name.as_deref().is_none_or(|name| codex_normalize_limit_id(name, false) == "codex");
    if is_account {
        // Untimed WS account windows must not create sticky Scope::Account limits
        // that `/wham/usage` (which writes timed windows) can never clear.
        rate(rl, "codex", "Account allowance", Scope::Account, true, &mut out);
    } else {
        codex_additional_limit(v, metered_name.as_deref(), false, 0, &mut out);
    }
    let code_review = [
        v.get("code_review_rate_limits"),
        v.get("codeReviewRateLimits"),
        v.get("code_review_rate_limit"),
        v.get("codeReviewRateLimit"),
    ]
    .into_iter()
    .flatten()
    .find(|candidate| candidate.is_object());
    if let Some(cr) = code_review {
        rate(cr, "code_review", "Code review", Scope::Feature("code_review".into()), false, &mut out);
    }
    codex_additional_limits(v, false, &mut out);
    let credits = v.get("credits").filter(|c| c.is_object()).or_else(|| rl.get("credits").filter(|c| c.is_object()));
    if let Some(c) = credits {
        codex_credits(c, &mut out);
    }
    out
}

/// A typed limit's use: a number from 0 to 100, or nothing.
fn percent(w: &Value) -> Option<f64> {
    number(&w["percent"]).filter(|p| (0.0..=100.0).contains(p))
}

/// Verified Ultra accounts have no 5-hour limit: usage says `five_hour: null`, and its
/// typed list, which names every account-wide limit, has a valid weekly entry but no
/// session. A null alone is not enough, since plans with the limit report an idle window
/// that way, and a list with any entry it can't classify proves nothing.
pub fn claude_no_five_hour(v: &Value) -> bool {
    let Some(typed) = v["limits"].as_array() else { return false };
    v.get("five_hour").is_some_and(Value::is_null)
        && typed.iter().all(|w| w["kind"].as_str().is_some_and(|k| !k.trim().is_empty()))
        && !typed.iter().any(|w| w["kind"] == "session" || w["group"] == "session")
        && typed.iter().any(|w| w["kind"] == "weekly_all" && percent(w).is_some())
}

/// What a Claude usage reading says of the 5-hour window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FiveHour {
    /// Missing, malformed or ambiguous data.
    Unknown,
    /// The account has no 5-hour limit (a verified Ultra account).
    Absent,
    /// Not started: no use and no renewal time.
    Idle,
    /// Started; renews then.
    Active(DateTime<Utc>),
    /// `five_hour: null` with no typed list, as older readings put it: an idle window
    /// on plans that have one, but on Ultra possibly no window at all.
    Null,
}

/// The `five_hour` block when it is there, else the typed `session` entry. Only explicit
/// data proves a window idle; a zero-percent window with a future reset has started.
pub fn claude_five_hour(v: &Value, now: DateTime<Utc>) -> FiveHour {
    if claude_no_five_hour(v) {
        return FiveHour::Absent;
    }
    let classify = |used: Option<f64>, reset: Option<&Value>| {
        let Some(used) = used else { return FiveHour::Unknown };
        match reset {
            Some(Value::Null) if used == 0.0 => FiveHour::Idle,
            Some(Value::String(s)) => match DateTime::parse_from_rfc3339(s) {
                Ok(at) if at > now => FiveHour::Active(at.with_timezone(&Utc)),
                // An old reset alone cannot prove a fresh window has not begun.
                _ => FiveHour::Unknown,
            },
            _ => FiveHour::Unknown,
        }
    };
    match v.get("five_hour") {
        Some(w) if w.is_object() => {
            let used = w["utilization"].as_f64().filter(|u| u.is_finite() && (0.0..=100.0).contains(u));
            return classify(used, w.get("resets_at"));
        }
        Some(Value::Null) => {}
        _ => return FiveHour::Unknown,
    }
    let Some(typed) = v.get("limits") else { return FiveHour::Null };
    let Some(typed) = typed.as_array() else { return FiveHour::Unknown };
    match typed.iter().find(|w| w["kind"] == "session") {
        Some(w) => classify(percent(w), w.get("resets_at")),
        None => FiveHour::Unknown,
    }
}

pub(super) fn claude(v: &Value) -> Reading {
    let mut out = Reading { no_five_hour: claude_no_five_hour(v), ..Default::default() };
    for (key, name, model) in [
        ("five_hour", "5h", None),
        ("seven_day", "week", None),
        ("seven_day_opus", "week opus", Some("opus")),
        ("seven_day_sonnet", "week sonnet", Some("sonnet")),
        ("seven_day_oauth_apps", "week oauth apps", None),
        ("seven_day_overage_included", "week overage", None),
        ("iguana_necktie", "week fable", Some("fable")),
    ] {
        let w = &v[key];
        if let Some(used) = number(&w["utilization"]) {
            out.windows.push(Window {
                name: name.into(),
                used: used.clamp(0.0, 100.0),
                resets_at: reset(w),
                model: model.map(String::from),
            });
        }
    }
    let cowork = &v["seven_day_cowork"];
    if let Some(used) = number(&cowork["utilization"]) {
        let mut l = limit("cowork", "Weekly Cowork", Scope::Feature("cowork".into()), cowork);
        l.used_percent = Some(used.clamp(0.0, 100.0));
        out.limits.push(l);
    }
    // `is_active` marks the binding limit, the one nearest its end (Fable at 43% beside a
    // 26% week, the session over the weeks), not whether a limit applies: an inactive
    // entry still counts its use and renews at its own time.
    let typed: Vec<_> = v["limits"].as_array().into_iter().flatten().collect();
    let is_fable = |w: &&Value| {
        w["kind"] == "weekly_scoped"
            && field(&w["scope"]["model"], "display_name", "displayName")
                .as_str()
                .is_some_and(|name| matches!(name.to_ascii_lowercase().as_str(), "fable" | "fable 5"))
            && number(&w["percent"]).is_some()
    };
    let fable = typed
        .iter()
        .copied()
        .filter(is_fable)
        .find(|w| w["is_active"] == true)
        .or_else(|| typed.iter().copied().find(is_fable));
    if let Some(w) = fable {
        out.windows.retain(|old| old.model.as_deref() != Some("fable"));
        out.windows.push(Window {
            name: "week fable".into(),
            used: number(&w["percent"]).unwrap().clamp(0.0, 100.0),
            resets_at: reset(w),
            model: Some("fable".into()),
        });
    }
    for w in typed {
        let Some(used) = number(&w["percent"]) else { continue };
        // The account-wide entries repeat `five_hour` and `seven_day`; they stand in only
        // when those are missing.
        let whole = match w["kind"].as_str() {
            Some("session") => Some("5h"),
            Some("weekly_all") => Some("week"),
            _ => None,
        };
        if let Some(name) = whole {
            if !out.windows.iter().any(|old| old.name == name && old.model.is_none()) {
                out.windows.push(Window {
                    name: name.into(),
                    used: used.clamp(0.0, 100.0),
                    resets_at: reset(w),
                    model: None,
                });
            }
            continue;
        }
        let model = &w["scope"]["model"];
        let display = text(field(model, "display_name", "displayName")).unwrap_or_default();
        if w["kind"] == "weekly_scoped" && matches!(display.to_ascii_lowercase().as_str(), "fable" | "fable 5") {
            continue;
        } else {
            let id = text(&model["id"]).or_else(|| text(&model["slug"]));
            let scope = id.clone().map(Scope::Model).unwrap_or_else(|| Scope::Feature(display.clone()));
            let mut l = limit(
                &format!("scoped:{}:{}", w["kind"].as_str().unwrap_or("unknown"), id.as_deref().unwrap_or(&display)),
                &display,
                scope,
                w,
            );
            l.used_percent = Some(used.clamp(0.0, 100.0));
            out.limits.push(l);
        }
    }
    let extra = field(v, "extra_usage", "extraUsage");
    if extra.is_object() {
        let raw = serde_json::json!({"limit": field(extra, "monthly_limit", "monthlyLimit"), "used": field(extra, "used_credits", "usedCredits"), "used_percent": extra["utilization"], "unit": "USD cents"});
        let mut l = limit("extra_usage", "Monthly extra usage", Scope::Overage, &raw);
        l.enabled = field(extra, "is_enabled", "isEnabled").as_bool();
        l.resets_at = reset(extra);
        out.limits.push(l);
    }
    out
}

/// Meta's subscription snapshot: a short window (300 minutes today) and a weekly
/// one, each a verbatim used percent (over 100 is valid) and an epoch-seconds
/// reset. Stream frames carry it as `subscription`; a key mint may carry it as
/// `subs_usage` (on 3 November 2026 Meta's mint sent none). The tier id (the
/// frame's `tier`, the mint's `subs_tier_id`) is an opaque number, never a plan;
/// the tier's name lives in the account file (see `Account::meta_plan_name`).
pub(super) fn meta(v: &Value) -> Reading {
    let snap = [&v["subscription"], &v["subs_usage"], v]
        .into_iter()
        .find(|s| s["window"].is_object() || s["weekly"].is_object());
    let tier = text(&v["subscription"]["tier"]).or_else(|| text(&v["subs_tier_id"]));
    let subscription_active = v["is_subs_active"].as_bool();
    let mut out = Reading { tier, subscription_active, ..Default::default() };
    let Some(snap) = snap else { return out };
    let window = &snap["window"];
    let mins = number(&window["window_duration_mins"]).filter(|m| *m >= 1.0 && m.fract() == 0.0 && *m < 366.0 * 1440.0);
    if let (Some(used), Some(mins)) = (number(&window["used_percent"]), mins) {
        out.windows.push(Window {
            name: label(mins as i64 * 60),
            used: used.clamp(0.0, 100.0),
            resets_at: reset(window),
            model: None,
        });
    }
    let weekly = &snap["weekly"];
    if let Some(used) = number(&weekly["used_percent"]) {
        out.windows.push(Window {
            name: "week".into(),
            used: used.clamp(0.0, 100.0),
            resets_at: reset(weekly),
            model: None,
        });
    }
    out
}

/// The models one Antigravity quota bucket meters, from its `bucketId` prefix (as Google
/// labels them and T3 Code reads them): Gemini Argon and Carbon have quotas of their own
/// when Google sends them, other `gemini-` buckets meter the rest of Gemini, and `3p-`
/// buckets meter Claude and GPT. The name is the group the bucket is drawn under.
fn antigravity_family(bucket_id: &str) -> Option<(&'static str, Vec<String>)> {
    let id = bucket_id.to_ascii_lowercase();
    if id.starts_with("gemini-argon-") {
        Some(("Gemini Argon", vec!["gemini-*argon*".into()]))
    } else if id.starts_with("gemini-carbon-") {
        Some(("Gemini Carbon", vec!["gemini-*carbon*".into()]))
    } else if id.starts_with("gemini-") {
        Some(("Gemini Models", vec!["gemini-".into()]))
    } else if id.starts_with("3p-") {
        Some(("Claude and GPT models", vec!["claude-".into(), "gpt-".into()]))
    } else {
        None
    }
}

/// Antigravity's `retrieveUserQuotaSummary`: groups of buckets (`{groups: [{displayName,
/// buckets}]}`), or the buckets alone (`{buckets}`). Each bucket is a window
/// (`remainingFraction`, `resetTime`, `window`) of the models its `bucketId` names. A
/// disabled bucket is kept, marked so, and limits nothing.
/// A bucket's `remainingFraction`: a number, or a percentage in text.
fn antigravity_remaining(bucket: &Value) -> Option<f64> {
    let raw = field(bucket, "remaining_fraction", "remainingFraction");
    number(raw).or_else(|| {
        raw.as_str()?.trim().strip_suffix('%')?.trim().parse::<f64>().ok().filter(|n| n.is_finite()).map(|n| n / 100.0)
    })
}

/// Tolerance around `now + window` when deciding whether an untouched Antigravity bucket's
/// `resetTime` is Google's placeholder rather than an active window renewal.
const ANTIGRAVITY_PLACEHOLDER_TOLERANCE_SECS: i64 = 15 * 60;

/// How long an Antigravity quota bucket window lasts, from its `window` label or `bucketId`.
fn antigravity_window_seconds(window: &str, bucket_id: Option<&str>) -> Option<i64> {
    fn parse_token(raw: &str) -> Option<i64> {
        let s = raw.trim().to_ascii_lowercase();
        match s.as_str() {
            "weekly" | "week" => Some(7 * 86_400),
            "daily" | "day" => Some(86_400),
            _ => {
                if let Some(h) = s.strip_suffix('h').and_then(|n| n.parse::<i64>().ok()).filter(|n| *n > 0) {
                    h.checked_mul(3600)
                } else if let Some(d) = s.strip_suffix('d').and_then(|n| n.parse::<i64>().ok()).filter(|n| *n > 0) {
                    d.checked_mul(86_400)
                } else if let Some(m) = s.strip_suffix('m').and_then(|n| n.parse::<i64>().ok()).filter(|n| *n > 0) {
                    m.checked_mul(60)
                } else {
                    None
                }
            }
        }
    }
    if let Some(secs) = parse_token(window) {
        return Some(secs);
    }
    let lower = window.to_ascii_lowercase();
    if lower.contains("weekly") {
        return Some(7 * 86_400);
    }
    if lower.contains("daily") {
        return Some(86_400);
    }
    if lower.contains("five hour") || lower.contains("5-hour") || lower.contains("5 hour") {
        return Some(5 * 3600);
    }
    bucket_id.and_then(|id| id.rsplit('-').next()).and_then(parse_token)
}

/// Untouched Antigravity buckets (`remainingFraction >= 1.0`, no description) often carry a
/// placeholder `resetTime` of `now + window` (or the Unix epoch), which would skew pace marks
/// and show misleading countdowns on windows that have not started yet.
fn antigravity_placeholder_reset(
    bucket: &Value,
    remaining: f64,
    window_secs: Option<i64>,
    resets_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> bool {
    if remaining < 1.0 || text(&bucket["description"]).is_some() {
        return false;
    }
    if resets_at.timestamp() <= 0 {
        return true;
    }
    let Some(secs) = window_secs else {
        return false;
    };
    let Some(expected) = now.checked_add_signed(chrono::Duration::seconds(secs)) else {
        return false;
    };
    (resets_at - expected).num_seconds().abs() <= ANTIGRAVITY_PLACEHOLDER_TOLERANCE_SECS
}

pub(super) fn antigravity(v: &Value) -> Reading {
    antigravity_at(v, Utc::now())
}

fn antigravity_at(v: &Value, now: DateTime<Utc>) -> Reading {
    let mut out = Reading { replaces_limits: Some("antigravity:"), ..Default::default() };
    let top = serde_json::json!([{ "buckets": v["buckets"] }]);
    let groups = match v["groups"].as_array() {
        Some(groups) if !groups.is_empty() => groups,
        _ => top.as_array().expect("an array"),
    };
    // Argon and Carbon buckets that limit their models take them out of the general
    // Gemini one; a disabled or unread one leaves them to it.
    let mut own: Vec<&str> = groups
        .iter()
        .filter(|g| field(g, "model_ids", "modelIds").as_array().is_none_or(|ids| ids.is_empty()))
        .flat_map(|g| g["buckets"].as_array().into_iter().flatten())
        .filter(|b| b["disabled"].as_bool() != Some(true) && antigravity_remaining(b).is_some())
        .filter_map(|b| text(field(b, "bucket_id", "bucketId")))
        .filter_map(|id| match antigravity_family(&id)?.0 {
            "Gemini Argon" => Some("argon"),
            "Gemini Carbon" => Some("carbon"),
            _ => None,
        })
        .collect();
    own.sort_unstable();
    own.dedup();
    for (i, group) in groups.iter().enumerate() {
        let named = text(field(group, "display_name", "displayName"));
        let models: Vec<String> =
            field(group, "model_ids", "modelIds").as_array().into_iter().flatten().filter_map(text).collect();
        // The provider's two documented group labels; an unknown group without a bucket
        // ID or model IDs remains informative.
        let group_scope = |name: &str| {
            if !models.is_empty() {
                return Scope::Models(models.clone());
            }
            match name.to_ascii_lowercase().as_str() {
                "gemini models" => Scope::ModelFamilies(vec!["gemini-".into()]),
                "claude and gpt models" => Scope::ModelFamilies(vec!["claude-".into(), "gpt-".into()]),
                _ => Scope::Feature(name.to_string()),
            }
        };
        let group_id = text(&group["id"]).or_else(|| named.clone()).unwrap_or_else(|| format!("group-{}", i + 1));
        for (j, bucket) in group["buckets"].as_array().into_iter().flatten().enumerate() {
            let remaining = antigravity_remaining(bucket);
            let disabled = bucket["disabled"].as_bool() == Some(true);
            if remaining.is_none() && !disabled {
                continue;
            }
            let window = text(&bucket["window"])
                .or_else(|| text(field(bucket, "display_name", "displayName")))
                .unwrap_or_else(|| format!("Window {}", j + 1));
            let bucket_id = text(field(bucket, "bucket_id", "bucketId")).or_else(|| text(&bucket["id"]));
            let family = bucket_id.as_deref().and_then(antigravity_family).filter(|_| models.is_empty());
            let (name, scope) = match family {
                Some((family, mut patterns)) => {
                    if family == "Gemini Models" {
                        patterns.extend(own.iter().map(|f| format!("!gemini-*{f}*")));
                    }
                    // A family of its own is drawn under its own name; the rest keep the group's.
                    let name = match family {
                        "Gemini Argon" | "Gemini Carbon" => family.to_string(),
                        _ => named.clone().unwrap_or_else(|| family.to_string()),
                    };
                    (name, Scope::ModelFamilies(patterns))
                }
                None => {
                    let name = named.clone().unwrap_or_else(|| format!("Quota group {}", i + 1));
                    let scope = group_scope(&name);
                    (name, scope)
                }
            };
            let id = bucket_id.as_deref().unwrap_or(&window);
            let mut l = limit(&format!("antigravity:{group_id}:{id}"), &format!("{name} · {window}"), scope, bucket);
            l.used_percent = remaining.map(|r| (100.0 - r * 100.0).clamp(0.0, 100.0));
            if let (Some(r), Some(resets_at)) = (remaining, l.resets_at)
                && antigravity_placeholder_reset(
                    bucket,
                    r,
                    antigravity_window_seconds(&window, bucket_id.as_deref()),
                    resets_at,
                    now,
                )
            {
                l.resets_at = None;
            }
            if disabled {
                l.enabled = Some(false);
            }
            out.limits.push(l);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn business_spending_alone_routes_and_partial_headers_cannot_erase_it() {
        let mut st = crate::accounts::AccountState::default();
        usage(
            &mut st,
            Provider::Codex,
            &json!({"spend_control":{"individual_limit":{
                "limit":"10", "used":"10", "remaining":"0", "remaining_percent":"0", "unit":"credits", "reset_at":2_000_000_000
            }}}),
        );
        assert!(st.quota.exhausted("gpt-test"));
        assert!(st.quota.refreshed_at.is_some());
        assert_eq!(st.quota.limits[0].unit.as_deref(), Some("credits"));
        st.quota_cooldowns.insert("gpt-test".into(), Utc::now() + chrono::Duration::hours(1));
        authoritative(&mut st, vec![Window { name: "5h".into(), used: 0.0, resets_at: None, model: None }], None);
        assert!(st.quota.exhausted("gpt-test"));
        assert!(!st.quota_cooldowns.is_empty());
        usage(
            &mut st,
            Provider::Codex,
            &json!({"rate_limit":{"primary_window":{"limit_window_seconds":18000,"used_percent":0}},"spend_control":{"individual_limit":{"limit":10,"remaining_percent":70}}}),
        );
        assert!(!st.quota.exhausted("gpt-test"));
        assert!(st.quota_cooldowns.is_empty());
    }

    #[test]
    fn financial_numbers_preserve_zero_unknown_and_provider_units() {
        let read = codex(
            &json!({"spend_control":{"individual_limit":{"limit":"0","used":"0"}},"credits":{"balance":null,"unlimited":false}}),
        );
        assert_eq!(read.limits[0].used, Some(0.0));
        assert_eq!(read.limits[0].used_percent, Some(100.0));
        assert_eq!(read.limits[0].unit, None);
        assert_eq!(read.limits[1].remaining, None);
        assert_eq!(read.limits[1].unlimited, Some(false));
        let mut q = crate::accounts::AccountState::default();
        usage(&mut q, Provider::Codex, &json!({"credits":{"balance":0}}));
        assert!(!q.quota.exhausted("any"), "empty extra credits do not spend the base subscription");
        assert_eq!(q.quota.pressure("any"), None);
        let read = codex(
            &json!({"spend_control":{"individual_limit":{"limit":20,"remaining":5,"used_percent":"30","remaining_percent":"0"}}}),
        );
        assert_eq!(read.limits[0].used_percent, Some(100.0), "explicit zero takes precedence");
    }

    #[test]
    fn feature_and_model_limits_remain_independent_and_months_are_not_weeks() {
        let mut st = crate::accounts::AccountState::default();
        usage(
            &mut st,
            Provider::Codex,
            &json!({"rateLimit":{"primaryWindow":{"limitWindowSeconds":2_592_000,"usedPercent":"20","resetAfterSeconds":3600}},
            "codeReviewRateLimit":{"allowed":false},"additionalRateLimits":[{"meteredFeature":"fast","modelId":"gpt-fast","rateLimit":{"primaryWindow":{"usedPercent":100,"limitWindowSeconds":18000}}}]}),
        );
        assert_eq!(st.quota.windows[0].name, "30d");
        assert!(st.quota.windows[0].resets_at.is_some());
        assert!(!st.quota.exhausted("gpt-normal"));
        assert!(st.quota.exhausted("gpt-fast"));
        usage(&mut st, Provider::Codex, &json!({"rate_limit":{"allowed":false}}));
        assert!(st.quota.exhausted("gpt-normal"));
        usage(&mut st, Provider::Codex, &json!({"rate_limit":{"allowed":true}}));
        assert!(!st.quota.exhausted("gpt-normal"));
    }

    #[test]
    fn claude_current_model_limit_wins_and_paid_overages_do_not_block_chat() {
        let mut st = crate::accounts::AccountState::default();
        usage(
            &mut st,
            Provider::Claude,
            &json!({"iguana_necktie":{"utilization":100},
            "limits":[{"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable 5"}},"percent":20,"is_active":true}],
            "seven_day_cowork":{"utilization":100},"extra_usage":{"is_enabled":true,"monthly_limit":1000,"used_credits":1000}}),
        );
        assert_eq!(st.quota.pressure("claude-fable-5"), Some(20.0));
        assert!(!st.quota.exhausted("claude-sonnet"));
        assert!(!st.quota.exhausted("claude-fable-5"));
        assert_eq!(st.quota.limits[1].unit.as_deref(), Some("USD cents"));
    }

    #[test]
    fn independent_group_windows_do_not_hide_weekly_exhaustion() {
        let mut st = crate::accounts::AccountState::default();
        usage(
            &mut st,
            Provider::Antigravity,
            &json!({"groups":[{"id":"g","displayName":"Coding","modelIds":["model-a","model-b"],"buckets":[
                {"window":"5h","remainingFraction":1,"resetTime":"2099-01-01T00:00:00Z"},
                {"window":"weekly","remainingFraction":0,"resetTime":"2099-01-03T00:00:00Z"}
            ]}]}),
        );
        assert!(st.quota.exhausted("model-a"));
        assert!(st.quota.exhausted("model-b"));
        assert!(!st.quota.exhausted("model-c"));
        assert_eq!(st.quota.exhausted_until("model-a").unwrap().to_rfc3339(), "2099-01-03T00:00:00+00:00");
        usage(
            &mut st,
            Provider::Antigravity,
            &json!({"groups":[{"displayName":"Gemini models","buckets":[{"window":"weekly","remainingFraction":"0%"}]}]}),
        );
        assert!(st.quota.exhausted("gemini-pro"));
        assert!(!st.quota.exhausted("claude-sonnet"));
    }

    #[test]
    fn antigravity_buckets_limit_the_models_their_ids_name() {
        let mut st = crate::accounts::AccountState::default();
        usage(
            &mut st,
            Provider::Antigravity,
            &json!({"groups":[
                {"displayName":"Gemini Models","buckets":[
                    {"bucketId":"gemini-5h","window":"5h","remainingFraction":0.9,"resetTime":"2099-01-01T00:00:00Z"},
                    {"bucketId":"gemini-carbon-weekly","window":"weekly","remainingFraction":0,"resetTime":"2099-01-03T00:00:00Z"},
                    {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.5}]},
                {"displayName":"Claude and GPT models","buckets":[
                    {"bucketId":"3p-weekly","window":"weekly","remainingFraction":1},
                    {"bucketId":"3p-5h","window":"5h","disabled":true,"remainingFraction":0}]}]}),
        );
        let q = &st.quota;
        let ids: Vec<&str> = q.limits.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "antigravity:Gemini Models:gemini-5h",
                "antigravity:Gemini Models:gemini-carbon-weekly",
                "antigravity:Gemini Models:gemini-weekly",
                "antigravity:Claude and GPT models:3p-weekly",
                "antigravity:Claude and GPT models:3p-5h"
            ]
        );
        assert_eq!(q.limits[1].name, "Gemini Carbon · weekly");
        assert_eq!(q.limits[2].name, "Gemini Models · weekly");
        // A spent Carbon quota stops Carbon only; the general Gemini one no longer covers it.
        assert!(q.exhausted("gemini-4-carbon-high"));
        assert!(!q.exhausted("gemini-4-neon-high"));
        assert_eq!(q.pressure("gemini-4-neon-high"), Some(50.0));
        assert_eq!(q.pressure("gemini-4-carbon-low"), Some(100.0));
        // A disabled bucket is shown as such and limits nothing.
        assert_eq!(q.limits[4].enabled, Some(false));
        assert!(!q.exhausted("claude-opus-5-5-high"));
        assert_eq!(q.pressure("claude-opus-5-5-high"), Some(0.0));

        // Buckets without groups, labelled by their IDs alone.
        let mut st = crate::accounts::AccountState::default();
        usage(
            &mut st,
            Provider::Antigravity,
            &json!({"buckets":[
                {"bucketId":"gemini-argon-weekly","window":"weekly","remainingFraction":"0%"},
                {"bucketId":"3p-weekly","window":"weekly","remainingFraction":0.25}]}),
        );
        let q = &st.quota;
        assert_eq!(q.limits[0].name, "Gemini Argon · weekly");
        assert_eq!(q.limits[1].name, "Claude and GPT models · weekly");
        assert!(q.exhausted("gemini-4-argon-high"));
        assert!(!q.exhausted("gemini-4-neon-high"), "no general Gemini bucket was sent");
        assert_eq!(q.pressure("gpt-oss-120b-medium"), Some(75.0));
    }

    #[test]
    fn model_families_take_prefixes_patterns_and_exclusions() {
        let fam =
            |p: &[&str], m: &str| crate::quota::in_families(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>(), m);
        assert!(fam(&["gemini-"], "Gemini-4-Neon-High"));
        assert!(fam(&["gemini-*carbon*"], "gemini-4-carbon-low"));
        assert!(!fam(&["gemini-*carbon*"], "gemini-4-neon-low"));
        assert!(!fam(&["gemini-", "!gemini-*carbon*"], "gemini-4-carbon-low"));
        assert!(fam(&["gemini-", "!gemini-*carbon*"], "gemini-3-flash"));
        assert!(!fam(&["!gemini-*carbon*"], "claude-opus-5-5"), "exclusions alone cover nothing");
        assert!(fam(&["=gemini-3-flash"], "Gemini-3-Flash"));
        assert!(!fam(&["=gemini-3-flash"], "gemini-3-flash-lite"), "`=` is one model exactly");
    }

    #[test]
    fn antigravity_summaries_replace_their_limits_and_disabled_families_stay_covered() {
        let mut st = crate::accounts::AccountState::default();
        let read = |st: &mut crate::accounts::AccountState, buckets: Value| {
            usage(st, Provider::Antigravity, &json!({"groups":[{"displayName":"Gemini Models","buckets":buckets}]}));
        };
        read(&mut st, json!([{"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.1}]));
        st.quota
            .limits
            .push(crate::quota::Limit { id: crate::quota::GOOGLE_CREDITS.into(), ..st.quota.limits[0].clone() });
        assert!(st.quota.pressure("gemini-4-carbon-high").is_some_and(|p| p > 89.0));
        // A Carbon bucket arrives: the general one changes scope and replaces itself.
        read(
            &mut st,
            json!([
                {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.9},
                {"bucketId":"gemini-carbon-5h","window":"5h","remainingFraction":1},
                {"bucketId":"gemini-carbon-weekly","window":"weekly","remainingFraction":1}]),
        );
        let ids: Vec<&str> = st.quota.limits.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "antigravity:credits",
                "antigravity:Gemini Models:gemini-weekly",
                "antigravity:Gemini Models:gemini-carbon-5h",
                "antigravity:Gemini Models:gemini-carbon-weekly"
            ],
            "one each, and the credit balance from its own read stays"
        );
        let general = &st.quota.limits[1];
        assert_eq!(
            general.scope,
            crate::quota::Scope::ModelFamilies(vec!["gemini-".into(), "!gemini-*carbon*".into()]),
            "named once"
        );
        // A disabled Carbon bucket limits nothing, so the general one keeps Carbon.
        read(
            &mut st,
            json!([
                {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0},
                {"bucketId":"gemini-carbon-weekly","window":"weekly","remainingFraction":1,"disabled":true}]),
        );
        assert!(st.quota.exhausted("gemini-4-carbon-high"));
        assert!(st.quota.exhausted("gemini-4-neon-high"));
        assert_eq!(st.quota.limits.len(), 3);
    }

    #[test]
    fn active_typed_scopes_win_and_inactive_scopes_still_count() {
        let mut st = crate::accounts::AccountState::default();
        usage(
            &mut st,
            Provider::Claude,
            &json!({"limits":[
                {"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable"}},"percent":100,"is_active":true},
                {"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable"}},"percent":0},
                {"kind":"weekly_scoped","scope":{"model":{"id":"claude-custom"}},"percent":100,"is_active":true}
            ]}),
        );
        assert!(st.quota.exhausted("claude-fable-5"));
        assert!(st.quota.exhausted("claude-custom"));
        // Not the binding limit is no exemption: a used-up scope still blocks its models.
        usage(
            &mut st,
            Provider::Claude,
            &json!({"limits":[
                {"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable"}},"percent":100,"is_active":false},
                {"kind":"weekly_scoped","scope":{"model":{"id":"claude-custom"}},"percent":100,"is_active":false}
            ]}),
        );
        assert!(st.quota.exhausted("claude-fable-5"));
        assert!(st.quota.exhausted("claude-custom"));
        assert!(!st.quota.exhausted("claude-opus-5-5"));
        usage(
            &mut st,
            Provider::Codex,
            &json!({"additional_rate_limits":[{"metered_feature":"gpt-fast","rate_limit":{"primary_window":{"used_percent":100}}}]}),
        );
        assert!(st.quota.exhausted("gpt-fast"));
        assert!(!st.quota.exhausted("gpt-normal"));
    }

    /// An Ultra account's usage on 2026-11-09 (trimmed, renewals moved to 2099): the
    /// week binds, so Fable is inactive, yet it has its own use and renewal.
    #[test]
    fn an_inactive_fable_limit_keeps_its_use_and_renewal() {
        let reading = claude(&json!({
            "five_hour": null,
            "seven_day": { "utilization": 25.0, "resets_at": "2099-11-11T16:00:00.078457+00:00" },
            "iguana_necktie": null,
            "limits": [
                { "kind": "weekly_all", "group": "weekly", "percent": 25, "severity": "normal",
                  "resets_at": "2099-11-11T16:00:00.078457+00:00", "scope": null, "is_active": true },
                { "kind": "weekly_scoped", "group": "weekly", "percent": 61, "severity": "normal",
                  "resets_at": "2099-11-11T16:00:00.078621+00:00",
                  "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null }, "is_active": false },
            ],
            "weekly_scoped_shares": [{ "limit_index": 1, "used_percent_of_weekly": 30, "allowance_percent_of_weekly": 50 }],
        }));
        let fable = reading.windows.iter().find(|w| w.model.as_deref() == Some("fable")).expect("a Fable window");
        assert_eq!(fable.name, "week fable");
        assert_eq!(fable.used, 61.0);
        assert_eq!(fable.resets_at.unwrap().to_rfc3339(), "2099-11-11T16:00:00.078621+00:00");
        assert!(reading.limits.is_empty(), "Fable is a window, not a limit");
        let mut st = crate::accounts::AccountState::default();
        st.set_quota(reading.windows, None);
        assert_eq!(st.quota.pressure("claude-fable-5-2"), Some(61.0), "Fable requests meet the tighter Fable week");
        assert_eq!(st.quota.pressure("claude-opus-5-5"), Some(25.0));
    }

    /// A real `response.subscription_usage` frame as Meta sent it on 2026-11-03,
    /// with the reset stamps moved to 2100 so the windows stay live.
    fn meta_frame() -> Value {
        json!({"type": "response.subscription_usage", "subscription": {
            "tier": "28367280949604159",
            "weekly": { "resets_at": 4102444800i64, "used_percent": 1 },
            "window": { "resets_at": 4102444800i64, "used_percent": 3, "window_duration_mins": 300 },
        }})
    }

    #[test]
    fn meta_frames_and_mints_read_as_five_hour_and_weekly_windows() {
        let mut st = crate::accounts::AccountState::default();
        usage(&mut st, Provider::Meta, &meta_frame());
        assert_eq!(st.quota.plan, None, "a tier id is not a plan anyone can read");
        assert_eq!(st.quota.meta_tier.as_deref(), Some("28367280949604159"));
        assert_eq!(st.quota.five_hour_remaining("muse-wonder-1.0"), Some(97.0));
        assert_eq!(st.quota.weekly_remaining("muse-wonder-1.0"), Some(99.0));
        assert_eq!(st.quota.weekly_reset("muse-wonder-1.0"), ts(4102444800));
        assert!(st.quota.refreshed_at.is_some(), "a full reading is a refresh");

        // The mint carries the same snapshot under `subs_usage`, plus tier names.
        let mut st = crate::accounts::AccountState::default();
        usage(
            &mut st,
            Provider::Meta,
            &json!({"api_key": "k", "is_subs_active": true,
            "subs_tier_id": "tier-9", "subs_tier_name": "Power Usage",
            "subs_usage": {
                "window": { "resets_at": 4102444800i64, "used_percent": 40, "window_duration_mins": 300 },
                "weekly": { "resets_at": 4102444800i64, "used_percent": 130 },
            }}),
        );
        assert_eq!(st.quota.plan, None);
        assert_eq!(st.quota.plan_name, None, "the tier name is kept in the account file");
        assert_eq!(st.quota.meta_tier.as_deref(), Some("tier-9"));
        assert_eq!(st.quota.five_hour_remaining("muse-spark-1.3"), Some(60.0));
        assert!(st.quota.exhausted("muse-spark-1.3"), "over-100 weekly use still exhausts");
    }

    #[test]
    fn only_a_meta_mint_says_whether_the_subscription_is_active() {
        let mut st = crate::accounts::AccountState::default();
        let lapsed = json!({"api_key": "k", "is_subs_active": false, "subs_tier_id": "28367280949604159", "subs_tier_name": null});
        usage(&mut st, Provider::Meta, &lapsed);
        assert!(st.quota.subscription_inactive);
        assert_eq!(serde_json::to_value(&st.quota).unwrap()["subscription_inactive"], true);
        // Meta kept sending usage frames while the subscription had lapsed.
        usage(&mut st, Provider::Meta, &meta_frame());
        assert!(st.quota.subscription_inactive);
        // The mint after renewing on 2026-11-04: active, named, with its usage.
        usage(
            &mut st,
            Provider::Meta,
            &json!({"api_key": "k", "is_subs_active": true, "subs_tier_id": "28367280949604159",
            "subs_tier_name": "Muse Code Max Usage", "subs_usage": {
                "window": {"used_percent": 14, "window_duration_mins": 300, "resets_at": 4102444800i64},
                "weekly": {"used_percent": 8, "resets_at": 4102444800i64}, "tier": "28367280949604159"}}),
        );
        assert!(!st.quota.subscription_inactive);
        assert!(serde_json::to_value(&st.quota).unwrap().get("subscription_inactive").is_none());
        assert_eq!(st.quota.weekly_remaining("muse-spark-1.3"), Some(92.0));
        // A mint that does not say keeps what the last one said.
        usage(&mut st, Provider::Meta, &lapsed);
        usage(&mut st, Provider::Meta, &json!({"api_key": "k"}));
        assert!(st.quota.subscription_inactive);
    }

    #[test]
    fn meta_readings_without_a_subscription_or_a_duration_stay_unknown() {
        // The mint as Meta answered on 3 November 2026: no `subs_usage`, a tier id and
        // a null tier name. No windows, no plan, and no refresh claim.
        let mut st = crate::accounts::AccountState::default();
        usage(
            &mut st,
            Provider::Meta,
            &json!({"api_key": "k", "is_subs_active": false, "subs_tier_id": "28367280949604159", "subs_tier_name": null}),
        );
        assert!(st.quota.windows.is_empty());
        assert!(st.quota.refreshed_at.is_none());
        assert_eq!((st.quota.plan.as_deref(), st.quota.plan_name.as_deref()), (None, None));
        assert!(st.quota.subscription_inactive, "that mint came while the subscription had lapsed");

        // A window that does not say how long it is cannot be named or routed on.
        let mut st = crate::accounts::AccountState::default();
        usage(
            &mut st,
            Provider::Meta,
            &json!({"subscription": {
                "window": { "resets_at": 4102444800i64, "used_percent": 90 },
                "weekly": { "resets_at": 4102444800i64, "used_percent": 10 },
            }}),
        );
        assert_eq!(st.quota.five_hour_remaining("muse-wonder-1.0"), None);
        assert_eq!(st.quota.weekly_remaining("muse-wonder-1.0"), Some(90.0));
    }

    #[test]
    fn antigravity_drops_placeholder_reset_time_for_untouched_buckets_only() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let at = |secs: i64| (now + chrono::Duration::seconds(secs)).to_rfc3339();
        let reading = antigravity_at(
            &json!({
                "groups": [
                    {
                        "displayName": "Gemini Models",
                        "description": "Models within this group: Gemini 4 Neon",
                        "buckets": [
                            // Untouched 5h at exact now + 5h: drop placeholder resetTime.
                            { "bucketId": "gemini-5h", "window": "5h", "remainingFraction": 1.0, "resetTime": at(5 * 3600) },
                            // Untouched weekly at now + 7d - 10m (within 15m tolerance) with empty description: drop.
                            { "bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": "100%", "description": "  ", "resetTime": at(7 * 86_400 - 600) },
                            // Untouched 5h with epoch sentinel: drop.
                            { "bucketId": "gemini-argon-5h", "window": "5h", "remainingFraction": 1, "resetTime": "1970-01-01T00:00:00Z" },
                            // Untouched 5h named only by display text + bucketId, +10m skew: drop.
                            { "bucketId": "gemini-carbon-5h", "displayName": "Five Hour Limit Remaining", "remainingFraction": 1.0, "resetTime": at(5 * 3600 + 600) }
                        ]
                    },
                    {
                        "displayName": "Claude and GPT models",
                        "buckets": [
                            // Used bucket even right at now + 5h: MUST keep resetTime.
                            { "bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.99, "resetTime": at(5 * 3600) },
                            // Exhausted weekly bucket: MUST keep resetTime.
                            { "bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.0, "resetTime": at(3 * 86_400) }
                        ]
                    },
                    {
                        "id": "extra",
                        "displayName": "Extra",
                        "buckets": [
                            // Explicit non-empty bucket description keeps resetTime even at remainingFraction == 1.0.
                            { "bucketId": "with-desc", "window": "5h", "remainingFraction": 1.0, "description": "Resets in 5h", "resetTime": at(5 * 3600) },
                            // Already-running window (now + 3h, outside 15m of now + 5h) keeps resetTime.
                            { "bucketId": "in-progress", "window": "5h", "remainingFraction": 1.0, "resetTime": at(3 * 3600) }
                        ]
                    }
                ]
            }),
            now,
        );
        let find = |suffix: &str| reading.limits.iter().find(|l| l.id.ends_with(suffix)).unwrap();

        assert_eq!(find("gemini-5h").used_percent, Some(0.0));
        assert_eq!(find("gemini-5h").resets_at, None);
        assert_eq!(find("gemini-weekly").resets_at, None);
        assert_eq!(find("gemini-argon-5h").resets_at, None);
        assert_eq!(find("gemini-carbon-5h").resets_at, None);

        assert_eq!(find("3p-5h").resets_at, Some(now + chrono::Duration::seconds(5 * 3600)));
        assert_eq!(find("3p-weekly").resets_at, Some(now + chrono::Duration::seconds(3 * 86_400)));
        assert_eq!(find("with-desc").resets_at, Some(now + chrono::Duration::seconds(5 * 3600)));
        assert_eq!(find("in-progress").resets_at, Some(now + chrono::Duration::seconds(3 * 3600)));
    }
}
