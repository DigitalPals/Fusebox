//! "This account will likely run out before its limit resets", from the same forecast the
//! dashboard shows. Off by default; its own check every ten minutes, never listed as a fault.
//! Times are the server's local time, as in its other notifications.

use chrono::{Duration as Span, Local};

use super::*;
use crate::attribution::SAME_RESET_SECONDS;
use crate::forecast::limits::Limit;

/// How often the forecast is looked at for this.
pub(super) const EVERY: Duration = Duration::from_secs(10 * 60);
/// How long a forecast has to hold: until the next check, which can be a tick early.
const HOLDS_MINUTES: i64 = 9;
/// Use below this is too little to warn about.
const USED: f64 = 20.0;

/// A limit forecast to run out, not sent yet: since when, and which reset it is about.
pub(super) type Pending = HashMap<String, (DateTime<Utc>, DateTime<Utc>)>;

/// Reset times move by seconds between readings; the window is still the same one.
fn same_reset(a: DateTime<Utc>, b: DateTime<Utc>) -> bool {
    (a - b).num_seconds().abs() < SAME_RESET_SECONDS
}

/// Whether running out comes early enough before the reset to matter.
fn matters(l: &Limit) -> Option<DateTime<Utc>> {
    let margin = match l.name.split_whitespace().next()? {
        "5h" => Span::minutes(15),
        "week" => Span::hours(1),
        _ => return None,
    };
    l.out_at.filter(|out| l.used >= USED && l.resets_at - *out >= margin)
}

impl Push {
    /// What to send now: limits that were forecast to run out at the last check too, once
    /// for each window. What was sent is remembered until a day after its reset. A forecast
    /// that couldn't be read (None) breaks the run: two checks in a row have to agree.
    /// `others` says whether a limit's new work can go to other accounts.
    pub(super) fn runs_out(
        &self,
        accounts: &[AccountView],
        limits: Option<&BTreeMap<String, Vec<Limit>>>,
        others: impl Fn(&AccountView, &Limit) -> bool,
        now: DateTime<Utc>,
    ) -> Vec<Fault> {
        let due = self.due(accounts, limits, now);
        due.into_iter().map(|(a, l, out, key)| warning(a, l, out, key, others(a, l), now)).collect()
    }

    fn due<'a>(
        &self,
        accounts: &'a [AccountView],
        limits: Option<&'a BTreeMap<String, Vec<Limit>>>,
        now: DateTime<Utc>,
    ) -> Vec<(&'a AccountView, &'a Limit, DateTime<Utc>, String)> {
        let mut pending = self.pending.lock();
        let Some(limits) = limits else {
            pending.clear();
            return Vec::new();
        };
        let mut stored = self.stored.lock();
        let before = stored.runs_out.len();
        stored.runs_out.retain(|_, reset| *reset > now - Span::days(1));
        let mut changed = stored.runs_out.len() != before;
        let mut still = Pending::new();
        let mut due = Vec::new();
        for a in accounts.iter().filter(|a| a.serving()) {
            for l in limits.get(&a.id).into_iter().flatten() {
                let Some(out) = matters(l) else { continue };
                let model = l.model.as_deref().map(|m| format!(":{m}")).unwrap_or_default();
                let key = format!("runs-out:{}:{}{model}", a.id, l.name);
                if stored.runs_out.get(&key).is_some_and(|reset| same_reset(*reset, l.resets_at)) {
                    continue;
                }
                let seen = pending.get(&key).filter(|(_, reset)| same_reset(*reset, l.resets_at));
                let since = seen.map_or(now, |(since, _)| *since);
                if now - since < Span::minutes(HOLDS_MINUTES) {
                    still.insert(key, (since, l.resets_at));
                    continue;
                }
                stored.runs_out.insert(key.clone(), l.resets_at);
                changed = true;
                due.push((a, l, out, key));
            }
        }
        *pending = still;
        if changed {
            self.save(&stored);
        }
        due
    }

    /// Whether it is time to look at the forecast again. Switched off, it starts over: a
    /// forecast has to hold for two checks after switching it on.
    pub(super) fn early_due(&self, on: bool) -> bool {
        let mut last = self.early_checked.lock();
        if !on {
            *last = None;
            self.pending.lock().clear();
            return false;
        }
        let due = last.is_none_or(|t| t.elapsed() >= EVERY);
        if due {
            *last = Some(Instant::now());
        }
        due
    }
}

/// The notifications due now, from the forecast.
pub(super) async fn check(app: &App, accounts: &[AccountView]) -> Vec<Fault> {
    if !app.push.early_due(enabled(&app.cfg().notifications, Event::RunsOutEarly)) {
        return Vec::new();
    }
    let now = Utc::now();
    let limits = crate::forecast::current_limits(app, &subjects(app, accounts), now).await;
    if let Err(e) = &limits {
        tracing::debug!("no forecast to check: {e:#}");
    }
    app.push.runs_out(accounts, limits.as_ref().ok(), |a, l| others_can_take(app, a, l), now)
}

/// Whether the work a limit stops can go to the provider's other accounts, by the models
/// its window was used for.
fn others_can_take(app: &App, a: &AccountView, l: &Limit) -> bool {
    let Some(account) = app.pool.get(&a.id) else { return false };
    if account.provider == Provider::Antigravity && app.antigravity_tos_paused_until().is_some() {
        return false;
    }
    let (covers, used): (Vec<String>, Vec<String>) = {
        let st = account.state.lock();
        let window = st.quota.scoped_windows().into_iter().find(|(w, _)| w.name == l.name && w.model == l.model);
        let share = st.attribution.current.iter().find(|s| s.name == l.name && s.model == l.model);
        (
            window.map(|(_, covers)| covers).unwrap_or_default(),
            share.map(|s| s.models.keys().cloned().collect()).unwrap_or_default(),
        )
    };
    let counts = |model: &str| crate::attribution::counts(l.model.as_deref(), &covers, Some(model));
    app.pool.others_can_take(&account, counts, &used)
}

/// "Fri 02:40", with the date when the weekday alone could be read as an earlier one.
fn moment(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let (at, today) = (at.with_timezone(&Local), now.with_timezone(&Local).date_naive());
    let far = (at.date_naive() - today).num_days() >= 6;
    at.format(if far { "%a %-d %b %H:%M" } else { "%a %H:%M" }).to_string()
}

fn warning(a: &AccountView, l: &Limit, out: DateTime<Utc>, key: String, others: bool, now: DateTime<Utc>) -> Fault {
    let title = faults::window_title(&l.name);
    let limit = match l.model.as_deref() {
        Some(model) => format!("{} {title}", faults::capitalized(model)),
        // "week oauth apps" is a weekly limit beside the normal one.
        None => match l.name.split_once(' ') {
            Some((_, which)) => format!("{which} {title}"),
            None => title.to_string(),
        },
    };
    let detail = format!("About {}, before it resets {}.", moment(out, now), moment(l.resets_at, now));
    let then =
        if others { format!(" New work then goes to your other {} accounts.", a.group_name) } else { String::new() };
    Fault {
        key,
        event: Event::RunsOutEarly,
        provider: a.provider.clone(),
        provider_name: a.provider_name.clone(),
        title: format!("{}: {limit} limit will likely run out", a.label),
        body: format!("{} · a{}{then}", a.provider_name, &detail[1..]),
        summary: format!("{} limit will likely run out", faults::capitalized(&limit)),
        detail: Some(detail),
        path: a.path(),
        kind: "runs_out_early",
        level: "warn",
        account: Some(a.id.clone()),
        label: Some(a.label.clone()),
        until: Some(l.resets_at),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp() -> Temp {
        let p = std::env::temp_dir().join(format!("runs-out-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        Temp(p)
    }

    fn account(id: &str) -> AccountView {
        AccountView {
            id: id.into(),
            provider: "claude".into(),
            provider_name: "Claude".into(),
            group_name: "Claude".into(),
            label: format!("{id}@example.com"),
            ..Default::default()
        }
    }

    fn limit(name: &str, used: f64, out: Option<DateTime<Utc>>, resets_at: DateTime<Utc>) -> Limit {
        Limit {
            name: name.into(),
            model: None,
            resets_at,
            used,
            left: 0.0,
            low: 0.0,
            high: 0.0,
            out_at: out,
            ahead: vec![],
            readings: vec![],
        }
    }

    /// Other accounts can take the work.
    fn yes(_: &AccountView, _: &Limit) -> bool {
        true
    }

    fn of(id: &str, limits: Vec<Limit>) -> BTreeMap<String, Vec<Limit>> {
        BTreeMap::from([(id.to_string(), limits)])
    }

    #[test]
    fn a_forecast_that_holds_is_sent_once_for_each_window_and_not_again_after_a_restart() {
        let temp = temp();
        let push = Push::load(&temp.0);
        let now = Utc::now();
        let (out, reset) = (now + Span::hours(30), now + Span::hours(60));
        let accounts = [account("ops"), account("spare")];
        let week = |jitter: i64| of("ops", vec![limit("week", 60.0, Some(out), reset + Span::seconds(jitter))]);
        assert!(push.runs_out(&accounts, Some(&week(0)), yes, now).is_empty(), "one check is not enough");
        assert!(push.runs_out(&accounts, Some(&week(1)), yes, now + Span::minutes(1)).is_empty(), "nor two in a row");
        let sent = push.runs_out(&accounts, Some(&week(2)), yes, now + Span::minutes(10));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].title, "ops@example.com: weekly limit will likely run out");
        let local = |t: DateTime<Utc>| t.with_timezone(&Local).format("%a %H:%M").to_string();
        assert_eq!(
            sent[0].body,
            format!(
                "Claude · about {}, before it resets {}. New work then goes to your other Claude accounts.",
                local(out),
                local(reset + Span::seconds(2))
            )
        );
        assert_eq!((sent[0].path.as_str(), sent[0].event), ("#/accounts/ops", Event::RunsOutEarly));
        assert!(push.runs_out(&accounts, Some(&week(-3)), yes, now + Span::minutes(20)).is_empty(), "already sent");
        let push = Push::load(&temp.0);
        for minutes in [30, 40, 50] {
            assert!(
                push.runs_out(&accounts, Some(&week(0)), yes, now + Span::minutes(minutes)).is_empty(),
                "nor after a restart"
            );
        }
        // The next week is another window.
        let later = now + Span::days(5);
        let next = of("ops", vec![limit("week", 60.0, Some(later + Span::hours(1)), reset + Span::days(7))]);
        assert!(push.runs_out(&accounts, Some(&next), yes, later).is_empty());
        assert_eq!(push.runs_out(&accounts, Some(&next), yes, later + Span::minutes(10)).len(), 1);
        assert_eq!(push.stored.lock().runs_out.len(), 1, "the finished week is forgotten");
    }

    #[test]
    fn a_forecast_that_comes_and_goes_or_barely_matters_is_not_sent() {
        let temp = temp();
        let push = Push::load(&temp.0);
        let now = Utc::now();
        let accounts = [account("ops")];
        let at = |minutes: i64| now + Span::minutes(minutes);
        let week = |used, out| of("ops", vec![limit("week", used, out, at(6000))]);
        // Gone at every other check.
        for (minute, out) in [(0, Some(at(900))), (10, None), (20, Some(at(900))), (30, None)] {
            assert!(push.runs_out(&accounts, Some(&week(60.0, out)), yes, at(minute)).is_empty());
        }
        // Little used yet, or out only just before the reset; daily windows are left out.
        let twice = |limits: Vec<Limit>| {
            let temp = self::temp();
            let push = Push::load(&temp.0);
            push.runs_out(&accounts, Some(&of("ops", limits.clone())), yes, now);
            push.runs_out(&accounts, Some(&of("ops", limits)), yes, at(10)).len()
        };
        assert_eq!(twice(vec![limit("week", 19.0, Some(at(900)), at(6000))]), 0);
        assert_eq!(twice(vec![limit("week", 60.0, Some(at(5941)), at(6000))]), 0);
        assert_eq!(twice(vec![limit("week", 60.0, Some(at(5940)), at(6000))]), 1);
        assert_eq!(twice(vec![limit("5h", 60.0, Some(at(106)), at(120))]), 0);
        assert_eq!(twice(vec![limit("5h", 60.0, Some(at(105)), at(120))]), 1);
        assert_eq!(twice(vec![limit("day", 60.0, Some(at(105)), at(1000))]), 0);
        // One notification for each limit of an account.
        let fable = Limit { model: Some("fable".into()), ..limit("week", 60.0, Some(at(900)), at(6000)) };
        assert_eq!(twice(vec![fable.clone(), limit("week", 60.0, Some(at(900)), at(6000))]), 2);
        let title = warning(&accounts[0], &fable, at(900), "k".into(), false, now);
        assert_eq!(title.title, "ops@example.com: Fable weekly limit will likely run out");
        let apps = limit("week oauth apps", 60.0, Some(at(900)), at(6000));
        let apps = warning(&accounts[0], &apps, at(900), "k".into(), false, now);
        assert_eq!(apps.title, "ops@example.com: oauth apps weekly limit will likely run out");
        assert!(title.body.ends_with('.') && !title.body.contains("New work"), "{}", title.body);
    }

    #[test]
    fn a_check_that_couldnt_read_the_forecast_starts_over() {
        let temp = temp();
        let push = Push::load(&temp.0);
        let now = Utc::now();
        let accounts = [account("ops")];
        let at = |minutes: i64| now + Span::minutes(minutes);
        let week = of("ops", vec![limit("week", 60.0, Some(at(900)), at(6000))]);
        assert!(push.runs_out(&accounts, Some(&week), yes, now).is_empty());
        assert!(push.runs_out(&accounts, None, yes, at(10)).is_empty());
        assert!(push.runs_out(&accounts, Some(&week), yes, at(20)).is_empty(), "the first of two again");
        assert_eq!(push.runs_out(&accounts, Some(&week), yes, at(30)).len(), 1);
    }

    #[tokio::test]
    async fn a_failed_read_clears_what_was_pending() {
        let temp = temp();
        let mut cfg = crate::config::Config { auth_dir: temp.0.to_string_lossy().into(), ..Default::default() };
        cfg.notifications.runs_out_early = true;
        // Usage tracking is off, so there is no forecast to read.
        let app = App::new(cfg, temp.0.join("config.yaml"));
        app.push.pending.lock().insert("runs-out:ops:week".into(), (Utc::now(), Utc::now()));
        assert!(check(&app, &[account("ops")]).await.is_empty());
        assert!(app.push.pending.lock().is_empty());
    }

    /// Claude sign-ins ops and b, each with additions to its file.
    fn pair(ops: Value, b: Value, force_model_prefix: bool) -> (Temp, Arc<App>) {
        let temp = temp();
        for (id, more) in [("ops", ops), ("b", b)] {
            let mut file = json!({"type": "claude", "access_token": format!("t-{id}"), "refresh_token": "r",
                "email": format!("{id}@example.com"), "expired": "2099-01-01T00:00:00Z"});
            file.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            std::fs::write(temp.0.join(format!("{id}.json")), file.to_string()).unwrap();
        }
        let auth_dir = temp.0.to_string_lossy().into();
        let cfg = crate::config::Config { auth_dir, force_model_prefix, ..Default::default() };
        let app = App::new(cfg, temp.0.join("config.yaml"));
        assert_eq!(app.pool.all().len(), 2);
        (temp, app)
    }

    fn named(app: &App, id: &str) -> Arc<crate::accounts::Account> {
        app.pool.all().into_iter().find(|a| a.label == format!("{id}@example.com")).unwrap()
    }

    /// Whether the warning about ops' week, or its week of one model, says others take over.
    fn says(app: &App, model: Option<&str>) -> bool {
        let accounts = views(app);
        let ops = accounts.iter().find(|a| a.label == "ops@example.com").unwrap();
        let name = model.map_or("week".into(), |m| format!("week {m}"));
        let l = Limit { model: model.map(String::from), ..limit(&name, 60.0, None, Utc::now() + Span::days(2)) };
        let body = warning(ops, &l, Utc::now(), "k".into(), others_can_take(app, ops, &l), Utc::now()).body;
        body.contains("New work then goes to your other Claude accounts.")
    }

    fn week_at(used: f64, name: &str, model: Option<&str>) -> crate::quota::Window {
        let resets_at = Some(Utc::now() + Span::days(2));
        crate::quota::Window { name: name.into(), used, resets_at, model: model.map(String::from) }
    }

    #[test]
    fn others_are_mentioned_when_ready() {
        let (_temp, app) = pair(json!({}), json!({}), false);
        assert!(says(&app, None) && says(&app, Some("fable")));
        let b = named(&app, "b");
        b.state.lock().disabled = true;
        assert!(!says(&app, None), "switched off");
        b.state.lock().disabled = false;
        b.state.lock().quota.windows = vec![week_at(100.0, "week fable", Some("fable"))];
        assert!(!says(&app, Some("fable")) && says(&app, Some("opus")), "its own Fable week is used up");
        b.state.lock().quota.windows = vec![week_at(100.0, "5h", None)];
        assert!(!says(&app, None) && !says(&app, Some("fable")), "out of quota");
        b.state.lock().quota.windows.clear();
        b.state.lock().cooldowns.insert("*".into(), Utc::now() + Span::hours(1));
        assert!(!says(&app, None), "paused");
        let (_temp, app) = pair(json!({}), json!({"type": "codex"}), false);
        assert!(!says(&app, None), "another provider's");
    }

    #[test]
    fn others_are_mentioned_when_they_serve_the_same_models() {
        let (_temp, app) = pair(json!({}), json!({"excluded_models": ["*fable*"]}), false);
        assert!(!says(&app, Some("fable")) && says(&app, Some("opus")));
        assert!(!says(&app, None), "nothing known of its use: every model counts");
        let ops = named(&app, "ops");
        let used = |model: &str| {
            let at = Utc::now();
            let attempt = crate::attribution::Use {
                at: at - Span::minutes(1),
                cost: Some(1.0),
                tokens: 1.0,
                client: "c".into(),
                session: None,
                model: Some(model.into()),
            };
            let mut st = ops.state.lock();
            st.attribution = Default::default();
            st.attribution.reading(&[week_at(10.0, "week", None)], at - Span::minutes(2));
            st.attribution.record(attempt);
            st.attribution.reading(&[week_at(20.0, "week", None)], at);
        };
        used("claude-opus-5-5");
        assert!(says(&app, None), "the week went to Opus, which b has");
        used("claude-fable-5-2");
        assert!(!says(&app, None));
    }

    #[test]
    fn others_are_mentioned_when_clients_reach_them_the_same_way() {
        let team = || json!({"prefix": "team"});
        for (ops, b, force, reached) in [
            // Plain model names skip an account behind a prefix when the config says so.
            (json!({}), team(), true, false),
            (json!({}), team(), false, true),
            // Clients that ask for team/… only reach accounts that share the prefix.
            (team(), json!({}), false, false),
            (team(), json!({}), true, false),
            (team(), json!({"prefix": "other"}), true, false),
            (team(), team(), false, true),
            (team(), team(), true, true),
        ] {
            let (_temp, app) = pair(ops.clone(), b.clone(), force);
            assert_eq!(says(&app, None), reached, "{ops} {b} {force}");
        }
    }

    #[test]
    fn a_moment_a_week_away_has_its_date() {
        let now = Utc::now();
        assert!(moment(now + Span::days(7), now).split(' ').count() == 4, "its weekday alone could be today's");
        assert!(moment(now + Span::days(2), now).split(' ').count() == 2);
    }

    #[test]
    fn it_is_off_by_default_never_in_the_badge_and_starts_over_when_switched_on() {
        assert!(!enabled(&Notifications::default(), Event::RunsOutEarly));
        assert!(enabled(&Notifications { runs_out_early: true, ..Default::default() }, Event::RunsOutEarly));
        let temp = temp();
        let push = Push::load(&temp.0);
        assert!(!push.early_due(false));
        assert!(push.early_due(true), "the first check comes at once");
        assert!(!push.early_due(true), "the next one ten minutes later");
        let now = Utc::now();
        let week = of("ops", vec![limit("week", 60.0, Some(now + Span::hours(3)), now + Span::hours(60))]);
        push.runs_out(&[account("ops")], Some(&week), yes, now);
        assert_eq!(push.pending.lock().len(), 1);
        assert!(!push.early_due(false));
        assert!(push.pending.lock().is_empty());
        assert!(push.early_due(true));
        let sent = warning(&account("ops"), &week["ops"][0], now, "k".into(), false, now);
        assert_eq!(faults::badge(&[]), 0);
        assert_ne!(sent.event, Event::Quiet);
        // What an older release wrote loads, and it ignores what this one adds.
        let stored: Stored = serde_json::from_str(r#"{"notified":["signin:a"],"active":true}"#).unwrap();
        assert!(stored.runs_out.is_empty() && stored.active);
    }
}
