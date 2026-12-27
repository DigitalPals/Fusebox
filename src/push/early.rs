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
    /// for each window. What was sent is remembered until a day after its reset.
    pub(super) fn runs_out(
        &self,
        accounts: &[AccountView],
        limits: &BTreeMap<String, Vec<Limit>>,
        now: DateTime<Utc>,
    ) -> Vec<Fault> {
        let mut pending = self.pending.lock();
        let mut stored = self.stored.lock();
        let before = stored.runs_out.len();
        stored.runs_out.retain(|_, reset| *reset > now - Span::days(1));
        let mut changed = stored.runs_out.len() != before;
        let mut still = Pending::new();
        let mut send = Vec::new();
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
                send.push(warning(a, accounts, l, out, key, now));
            }
        }
        *pending = still;
        if changed {
            self.save(&stored);
        }
        send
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
    match crate::forecast::current_limits(app, &subjects(app, accounts), now).await {
        Ok(limits) => app.push.runs_out(accounts, &limits, now),
        Err(e) => {
            tracing::debug!("no forecast to check: {e:#}");
            Vec::new()
        }
    }
}

/// "Fri 02:40", with the date when the weekday alone could be read as an earlier one.
fn moment(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let (at, today) = (at.with_timezone(&Local), now.with_timezone(&Local).date_naive());
    let far = (at.date_naive() - today).num_days() >= 6;
    at.format(if far { "%a %-d %b %H:%M" } else { "%a %H:%M" }).to_string()
}

fn warning(
    a: &AccountView,
    accounts: &[AccountView],
    l: &Limit,
    out: DateTime<Utc>,
    key: String,
    now: DateTime<Utc>,
) -> Fault {
    let title = faults::window_title(&l.name);
    let limit = match l.model.as_deref() {
        Some(model) => format!("{} {title}", faults::capitalized(model)),
        None => title.to_string(),
    };
    let others = accounts.iter().any(|o| o.id != a.id && o.provider == a.provider && o.ready());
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
        assert!(push.runs_out(&accounts, &week(0), now).is_empty(), "one check is not enough");
        assert!(push.runs_out(&accounts, &week(1), now + Span::minutes(1)).is_empty(), "nor two in a row");
        let sent = push.runs_out(&accounts, &week(2), now + Span::minutes(10));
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
        assert!(push.runs_out(&accounts, &week(-3), now + Span::minutes(20)).is_empty(), "already sent");
        let push = Push::load(&temp.0);
        for minutes in [30, 40, 50] {
            assert!(push.runs_out(&accounts, &week(0), now + Span::minutes(minutes)).is_empty(), "nor after a restart");
        }
        // The next week is another window.
        let later = now + Span::days(5);
        let next = of("ops", vec![limit("week", 60.0, Some(later + Span::hours(1)), reset + Span::days(7))]);
        assert!(push.runs_out(&accounts, &next, later).is_empty());
        assert_eq!(push.runs_out(&accounts, &next, later + Span::minutes(10)).len(), 1);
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
            assert!(push.runs_out(&accounts, &week(60.0, out), at(minute)).is_empty());
        }
        // Little used yet, or out only just before the reset; daily windows are left out.
        let twice = |limits: Vec<Limit>| {
            let temp = self::temp();
            let push = Push::load(&temp.0);
            push.runs_out(&accounts, &of("ops", limits.clone()), now);
            push.runs_out(&accounts, &of("ops", limits), at(10)).len()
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
        let title = warning(&accounts[0], &accounts, &fable, at(900), "k".into(), now);
        assert_eq!(title.title, "ops@example.com: Fable weekly limit will likely run out");
        assert!(title.body.ends_with('.') && !title.body.contains("New work"), "{}", title.body);
    }

    #[test]
    fn only_another_account_that_can_take_requests_is_mentioned() {
        let now = Utc::now();
        let l = limit("week", 60.0, None, now + Span::days(2));
        let body = |other: AccountView| {
            warning(&account("ops"), &[account("ops"), other], &l, now + Span::days(1), "k".into(), now).body
        };
        assert!(body(account("b")).contains("other Claude accounts"));
        let mut paused = account("b");
        paused.pauses.insert("*".into(), (now + Span::hours(2), "quota"));
        let off = AccountView { disabled: true, ..account("b") };
        let out = AccountView { last_error: Some("invalid_grant".into()), ..account("b") };
        let codex = AccountView { provider: "codex".into(), ..account("b") };
        for other in [paused, off, out, codex] {
            assert!(!body(other).contains("New work"));
        }
        // A reset a week away has its date: its weekday alone could be today's.
        assert!(moment(now + Span::days(7), now).split(' ').count() == 4);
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
        push.runs_out(&[account("ops")], &week, now);
        assert_eq!(push.pending.lock().len(), 1);
        assert!(!push.early_due(false));
        assert!(push.pending.lock().is_empty());
        assert!(push.early_due(true));
        let sent = warning(&account("ops"), &[], &week["ops"][0], now, "k".into(), now);
        assert_eq!(faults::badge(&[]), 0);
        assert_ne!(sent.event, Event::Quiet);
        // What an older release wrote loads, and it ignores what this one adds.
        let stored: Stored = serde_json::from_str(r#"{"notified":["signin:a"],"active":true}"#).unwrap();
        assert!(stored.runs_out.is_empty() && stored.active);
    }
}
