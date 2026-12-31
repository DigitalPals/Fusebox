//! Requests sent together are answered in any order: what a late answer may still change
//! of its account's pauses and error.
use super::*;
use crate::config::KeyEntry;
use crate::state::App;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Json, State};
use axum::response::{IntoResponse, Response};
use chrono::Duration;
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite;

const MODEL: &str = "claude-sonnet-5-6";

fn accounts<const N: usize>(names: [&str; N]) -> [Arc<Account>; N] {
    let keys = names.map(|name| KeyEntry { api_key: name.into(), ..Default::default() });
    let pool = Pool::default();
    pool.reload(&Config { auth_dir: "/nonexistent".into(), claude_api_key: keys.to_vec(), ..Default::default() });
    pool.all().try_into().unwrap_or_else(|_| panic!("one account for each key"))
}

fn account() -> Arc<Account> {
    let [account] = accounts(["one"]);
    account
}

fn in_seconds(seconds: i64) -> DateTime<Utc> {
    Utc::now() + Duration::seconds(seconds)
}

impl Account {
    /// Lets every pause of the account run out now.
    pub(crate) fn expire_pauses_for_test(&self) {
        let st = &mut *self.state.lock();
        for until in st.cooldowns.values_mut().chain(st.quota_cooldowns.values_mut()) {
            *until = in_seconds(-1);
        }
        if let Some(error) = st.last_error.as_mut()
            && error.until.is_some()
        {
            error.until = Some(in_seconds(-1));
        }
    }
}

fn error(account: &Account) -> Option<String> {
    account.state.lock().last_error(Utc::now()).map(String::from)
}

/// Every way a failed attempt pauses its model.
type Refuse = fn(&Account, AttemptEpoch, &str, DateTime<Utc>);
const REFUSALS: [(&str, Refuse); 4] = [
    ("rate limit", |a, e, m, t| a.rate_limit_for(e, m, t, "429: slow down")),
    ("quota", |a, e, m, t| a.exhaust_for(e, m, t, "subscription quota exhausted")),
    ("stall", |a, e, m, t| a.stall_for(e, m, t, "upstream sent nothing")),
    ("overload", |a, e, m, t| a.cool_for(e, m, t, "503: embeddings")),
];

#[test]
fn the_longest_wait_survives_overlapping_refusals() {
    for (kind, refuse) in REFUSALS {
        for (first_answer, second_answer) in [(600, 30), (30, 600)] {
            for older_is_late in [true, false] {
                let account = account();
                let (older, newer) = (account.attempt_epoch(), account.attempt_epoch());
                let (first, second) = if older_is_late { (newer, older) } else { (older, newer) };
                let (soon, late) = (in_seconds(first_answer), in_seconds(second_answer));
                refuse(&account, first, MODEL, soon);
                refuse(&account, second, MODEL, late);
                let case = format!("{kind}: {first_answer} then {second_answer}, older late: {older_is_late}");
                assert_eq!(account.cooling_until(MODEL), Some(soon.max(late)), "{case}");
                let st = account.state.lock();
                let shown = st.last_error.as_ref().expect("the pause has its error");
                if matches!(kind, "rate limit" | "quota") {
                    assert_eq!(shown.until, Some(soon.max(late)), "{case}: the error lasts as long as the pause");
                }
            }
        }
    }
}

#[test]
fn a_shorter_pause_of_another_kind_leaves_the_longer_ones_kind_alone() {
    let account = account();
    let [limited, stalled, overloaded] = [(); 3].map(|()| account.attempt_epoch());
    let until = in_seconds(600);
    account.rate_limit_for(limited, MODEL, until, "429: weekly");
    account.stall_for(stalled, MODEL, in_seconds(120), "upstream sent nothing");
    account.cool_for(overloaded, MODEL, in_seconds(30), "503: embeddings");
    assert_eq!(account.cooling_until(MODEL), Some(until));
    assert!(account.paused_by_limit(MODEL), "still a wait a client may be told");
    assert!(!account.paused_by_stall(MODEL));
    assert_eq!(error(&account).as_deref(), Some("429: weekly"));
    // The longest one brings its own kind.
    account.stall_for(account.attempt_epoch(), MODEL, in_seconds(900), "upstream sent nothing");
    assert!(account.paused_by_stall(MODEL) && !account.paused_by_limit(MODEL));
}

#[test]
fn the_longer_pause_across_quota_and_other_failures_supplies_the_error_and_kind() {
    for quota_first in [true, false] {
        for quota_longer in [true, false] {
            for (name, other) in REFUSALS.into_iter().filter(|(name, _)| *name != "quota") {
                let account = account();
                let (early, late) = (in_seconds(30), in_seconds(600));
                let (quota, rest) = if quota_longer { (late, early) } else { (early, late) };
                let (older, newer) = (account.attempt_epoch(), account.attempt_epoch());
                if quota_first {
                    account.exhaust_for(older, MODEL, quota, "spent");
                    account.name_limit_for(older, MODEL, quota, "seven_day", quota);
                    other(&account, newer, MODEL, rest);
                } else {
                    other(&account, newer, MODEL, rest);
                    account.exhaust_for(older, MODEL, quota, "spent");
                    account.name_limit_for(older, MODEL, quota, "seven_day", quota);
                }
                assert_eq!(account.cooling_until(MODEL), Some(late), "{name}");
                assert_eq!(account.paused_by_limit(MODEL), quota_longer || name == "rate limit");
                assert_eq!(account.paused_by_stall(MODEL), !quota_longer && name == "stall");
                assert_eq!(error(&account).as_deref() == Some("spent"), quota_longer, "{name}");
                if quota_longer {
                    assert_eq!(account.snapshot()["last_error_until"], json!(quota));
                    assert_eq!(account.state.lock().limit_claims[MODEL].claim, "seven_day");
                }
            }
        }
    }
    for refused_first in [false, true] {
        let account = account();
        let (older, newer) = (account.attempt_epoch(), account.attempt_epoch());
        let credit = in_seconds(1800);
        let refuse = || account.refuse_for(older, credit, "out of credit", 400, "top up");
        if refused_first {
            refuse();
        }
        account.exhaust_for(newer, MODEL, in_seconds(30), "spent");
        if !refused_first {
            refuse();
        }
        assert_eq!(error(&account).as_deref(), Some("out of credit"));
        assert_eq!(account.snapshot()["last_error_until"], json!(credit));
        assert!(!account.paused_by_limit(MODEL));
    }
}

#[test]
fn a_new_rate_error_cannot_inherit_a_dismissed_quota_deadline() {
    let account = account();
    let (burst, weekly) = (in_seconds(15), in_seconds(6000));
    let [first, second] = [(); 2].map(|()| account.attempt_epoch());
    account.exhaust_for(first, MODEL, weekly, "spent");
    account.state.lock().clear_error();
    account.rate_limit_for(second, MODEL, burst, "429: slow down");
    assert_eq!(account.snapshot()["last_error_until"], json!(burst));
    assert_eq!(account.cooling_until(MODEL), Some(weekly));
    assert_eq!(account.state.lock().last_error(burst), None);
}

#[test]
fn a_quota_check_never_makes_a_permission_block_or_stall_a_rate_limit() {
    let account = account();
    account.handle_auth_failure(403, None, in_seconds(600), "forbidden", false);
    account.state.lock().quota_refreshing = true;
    assert!(!account.paused_by_limit(MODEL));
    assert!(!account.paused_by_stall(MODEL));
    {
        let mut st = account.state.lock();
        st.quota_refreshing = false;
        st.end_pause();
    }
    let until = in_seconds(90);
    account.stall(MODEL, until, "stalled");
    account.state.lock().quota_refreshing = true;
    assert_eq!(account.cooling_until(MODEL), Some(until));
    assert!(!account.paused_by_limit(MODEL));
    assert!(account.paused_by_stall(MODEL));
}

#[test]
fn a_dismissed_pause_error_shows_again_for_as_long_as_the_pause() {
    let account = account();
    let [first, second] = [(); 2].map(|()| account.attempt_epoch());
    let until = in_seconds(600);
    account.rate_limit_for(first, MODEL, until, "429: first");
    account.state.lock().clear_error();
    account.rate_limit_for(second, MODEL, in_seconds(30), "429: second");
    let snapshot = account.snapshot();
    assert_eq!(snapshot["last_error"], "429: second");
    assert_eq!(snapshot["last_error_until"], json!(until));
}

#[test]
fn a_refusal_sent_before_a_confirmed_recovery_pauses_nothing() {
    for (pause, pause_with) in REFUSALS {
        for (late, refuse) in REFUSALS {
            let account = account();
            let [older, paused] = [(); 2].map(|()| account.attempt_epoch());
            pause_with(&account, paused, MODEL, in_seconds(30));
            account.expire_pauses_for_test();
            account.record_ok_for(account.attempt_epoch(), MODEL);
            refuse(&account, older, MODEL, in_seconds(600));
            assert_eq!(account.cooling_until(MODEL), None, "{late} sent before a {pause}");
            assert_eq!(error(&account), None, "{late} sent before a {pause}");
            // One sent since the pause ended is news, and an older one adds nothing to it.
            let until = in_seconds(60);
            refuse(&account, account.attempt_epoch(), MODEL, until);
            refuse(&account, older, MODEL, in_seconds(600));
            assert_eq!(account.cooling_until(MODEL), Some(until), "fresh {late} after a {pause}");
        }
    }
}

#[test]
fn only_a_success_sent_after_the_pause_confirms_the_recovery() {
    let late = in_seconds(600);
    // The end of a short pause alone doesn't show the account is back: the longer wait counts.
    let account = account();
    let [older, before] = [(); 2].map(|()| account.attempt_epoch());
    account.rate_limit_for(before, MODEL, in_seconds(1), "429: slow down");
    account.expire_pauses_for_test();
    account.rate_limit_for(older, MODEL, late, "429: weekly");
    assert_eq!(account.cooling_until(MODEL), Some(late));

    // Nor does the success of a request sent before the pause, or into it.
    let account = self::account();
    let [older, success, paused] = [(); 3].map(|()| account.attempt_epoch());
    account.rate_limit_for(paused, MODEL, in_seconds(30), "429: slow down");
    let into_the_pause = account.attempt_epoch();
    account.expire_pauses_for_test();
    account.record_ok_for(success, MODEL);
    account.record_ok_for(into_the_pause, MODEL);
    account.rate_limit_for(older, MODEL, late, "429: weekly");
    assert_eq!(account.cooling_until(MODEL), Some(late));

    // A refusal of a request sent into the pause is as old as the pause.
    let account = self::account();
    account.rate_limit(MODEL, in_seconds(30), "429: slow down");
    let into_the_pause = account.attempt_epoch();
    account.expire_pauses_for_test();
    account.record_ok_for(account.attempt_epoch(), MODEL);
    account.rate_limit_for(into_the_pause, MODEL, late, "429: weekly");
    assert_eq!(account.cooling_until(MODEL), None);

    // Without a pause between them, a newer success doesn't make a refusal old.
    let account = self::account();
    let [older, success] = [(); 2].map(|()| account.attempt_epoch());
    account.record_ok_for(success, MODEL);
    account.exhaust_for(older, MODEL, late, "subscription quota exhausted");
    assert_eq!(account.cooling_until(MODEL), Some(late));
}

#[test]
fn a_recovery_counts_for_the_model_that_answered() {
    let other = "claude-opus-5-6";
    let late = in_seconds(600);
    let account = account();
    let [older, paused] = [(); 2].map(|()| account.attempt_epoch());
    account.rate_limit_for(paused, MODEL, in_seconds(30), "429: slow down");
    account.rate_limit_for(paused, other, in_seconds(30), "429: slow down");
    account.expire_pauses_for_test();
    account.record_ok_for(account.attempt_epoch(), MODEL);
    account.rate_limit_for(older, other, late, "429: weekly");
    account.rate_limit_for(older, MODEL, late, "429: weekly");
    assert_eq!((account.cooling_until(other), account.cooling_until(MODEL)), (Some(late), None));

    // The same after a pause of the whole account, which is over for the account too.
    let account = self::account();
    let [older, paused] = [(); 2].map(|()| account.attempt_epoch());
    account.refuse_for(paused, in_seconds(1800), "API credit balance too low", 400, "too low");
    account.expire_pauses_for_test();
    account.record_ok_for(account.attempt_epoch(), MODEL);
    account.refuse_for(older, in_seconds(1800), "API credit balance too low", 400, "too low");
    assert_eq!((account.refusal(), account.cooling_until("*")), (None, None));
    account.rate_limit_for(older, MODEL, late, "429: weekly");
    account.rate_limit_for(older, other, late, "429: weekly");
    assert_eq!((account.cooling_until(other), account.cooling_until(MODEL)), (Some(late), None));
}

#[test]
fn a_family_that_shares_its_quota_recovers_together() {
    let directory = std::env::temp_dir().join(format!("fusebox-pause-family-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let credential = json!({"type":"antigravity","access_token":"tok","refresh_token":"ref","project_id":"p"});
    std::fs::write(directory.join("antigravity-a.json"), credential.to_string()).unwrap();
    let pool = Pool::default();
    pool.reload(&Config { auth_dir: directory.to_string_lossy().into(), ..Default::default() });
    let account = pool.get("file:antigravity-a.json").unwrap();
    let (high, low, claude) = ("gemini-4-neon-high", "gemini-4-neon-low", "claude-opus-5-5-high");
    *account.discovered.write() = [high, low, claude].map(String::from).to_vec();
    let [older, paused] = [(); 2].map(|()| account.attempt_epoch());
    account.exhaust_antigravity_family(paused, high, in_seconds(30), "quota spent");
    let longer = in_seconds(60);
    account.exhaust_antigravity_family(paused, low, longer, "quota spent");
    account.exhaust_antigravity_family(paused, high, in_seconds(45), "quota spent");
    assert_eq!((account.cooling_until(high), account.cooling_until(low)), (Some(longer), Some(longer)));
    account.expire_pauses_for_test();
    account.record_ok_for(account.attempt_epoch(), low);
    account.exhaust_antigravity_family(older, high, in_seconds(600), "quota spent");
    assert_eq!((account.cooling_until(high), account.cooling_until(low)), (None, None));
    account.exhaust_antigravity_family(older, claude, in_seconds(600), "quota spent");
    assert!(account.cooling_until(claude).is_some(), "another family's quota is its own");
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn an_older_answer_neither_clears_nor_replaces_a_newer_error() {
    let account = account();
    let [older, busy] = [(); 2].map(|()| account.attempt_epoch());
    account.attempt_error(busy, "429: Codex is at capacity", Some(in_seconds(30)));
    let shown = account.snapshot()["last_error_id"].clone();
    account.record_ok_for(older, MODEL);
    account.attempt_error(older, "500: upstream exploded", None);
    assert_eq!(account.snapshot()["last_error_id"], shown);
    // Its pause counts, but the newer error stays the one shown.
    account.rate_limit_for(older, MODEL, in_seconds(600), "429: slow down");
    assert!(account.cooling_until(MODEL).is_some());
    assert_eq!(account.snapshot()["last_error_id"], shown);
    // Once that error has passed, the older failure is the latest known.
    account.state.lock().last_error.as_mut().unwrap().until = Some(in_seconds(-1));
    account.attempt_error(older, "500: upstream exploded", None);
    assert_eq!(error(&account).as_deref(), Some("500: upstream exploded"));
    // An account's own error, such as a failed renewal, is no older than the requests under way.
    let under_way = account.attempt_epoch();
    account.state.lock().set_error("refresh failed: 503");
    account.record_ok_for(under_way, MODEL);
    assert_eq!(error(&account).as_deref(), Some("refresh failed: 503"));
    account.record_ok_for(account.attempt_epoch(), MODEL);
    assert_eq!(error(&account), None);
}

#[test]
fn a_reset_and_a_refused_token_count_whatever_the_order() {
    let account = account();
    let older = account.attempt_epoch();
    account.exhaust(MODEL, in_seconds(600), "subscription quota exhausted");
    account.state.lock().end_pause();
    for (kind, refuse) in REFUSALS {
        refuse(&account, older, MODEL, in_seconds(600));
        assert_eq!((account.cooling_until(MODEL), error(&account)), (None, None), "{kind} from before the reset");
    }
    let until = in_seconds(30);
    account.rate_limit(MODEL, until, "429: slow down");
    assert_eq!(account.cooling_until(MODEL), Some(until), "a new refusal counts");

    // A refused credential pauses the account at once, beside an active pause and after a
    // recovery. It shortens no longer pause, and is no wait a client may be told.
    let credit = in_seconds(1800);
    account.refuse(credit, "API credit balance too low", 400, "too low");
    assert!(account.handle_auth_failure(401, None, in_seconds(600), "401: unauthorized", false));
    assert_eq!(account.cooling_until("*"), Some(credit));
    assert_eq!((account.refusal(), account.paused_by_limit(MODEL)), (None, false));
    assert_eq!(error(&account).as_deref(), Some("401: unauthorized"));
    account.expire_pauses_for_test();
    account.record_ok();
    let again = in_seconds(600);
    assert!(account.handle_auth_failure(401, None, again, "401: unauthorized", false));
    assert_eq!(account.cooling_until(MODEL), Some(again));
}

#[test]
fn a_burst_of_refusals_without_a_wait_counts_once() {
    let account = account();
    let burst = [(); 5].map(|()| account.attempt_epoch());
    for epoch in burst {
        assert_eq!(account.strike(epoch, MODEL), Some(1));
    }
    let next = account.attempt_epoch();
    assert_eq!(account.strike(next, MODEL), Some(2));
    // A success from before the last strike doesn't end the row; a later one does.
    account.record_ok_for(burst[0], MODEL);
    assert_eq!(account.strike(account.attempt_epoch(), MODEL), Some(3));
    account.record_ok();
    assert_eq!(account.strike(account.attempt_epoch(), MODEL), Some(1));
    account.state.lock().end_pause();
    assert_eq!(account.strike(next, MODEL), None, "nothing from before a reset counts");
}

#[test]
fn a_reload_keeps_the_order() {
    let config = |priority| Config {
        auth_dir: "/nonexistent".into(),
        claude_api_key: vec![KeyEntry { api_key: "one".into(), priority, ..Default::default() }],
        ..Default::default()
    };
    let pool = Pool::default();
    pool.reload(&config(0));
    let before = pool.all().remove(0);
    let [older, paused] = [(); 2].map(|()| before.attempt_epoch());
    before.rate_limit_for(paused, MODEL, in_seconds(30), "429: slow down");
    pool.reload(&config(5));
    let after = pool.all().remove(0);
    assert!(!Arc::ptr_eq(&before, &after));
    after.expire_pauses_for_test();
    after.record_ok_for(after.attempt_epoch(), MODEL);
    before.rate_limit_for(older, MODEL, in_seconds(600), "429: weekly");
    assert_eq!(after.cooling_until(MODEL), None);
}

#[test]
fn the_limit_told_is_the_one_behind_the_longest_wait() {
    let directory = std::env::temp_dir().join(format!("fusebox-pause-claim-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("claude.json"), json!({"type":"claude","access_token":"tok"}).to_string()).unwrap();
    let pool = Pool::default();
    pool.reload(&Config { auth_dir: directory.to_string_lossy().into(), ..Default::default() });
    let account = pool.all().remove(0);
    let [older, newer] = [(); 2].map(|()| account.attempt_epoch());
    let (weekly, five_hour) = (in_seconds(6000), in_seconds(600));
    account.rate_limit_for(newer, MODEL, weekly, "429: weekly");
    account.name_limit_for(newer, MODEL, weekly, "seven_day", weekly);
    account.rate_limit_for(older, MODEL, five_hour, "429: five hours");
    account.name_limit_for(older, MODEL, five_hour, "five_hour", five_hour);
    assert_eq!(account.spent_limit(MODEL, weekly), Some(("seven_day", weekly)));
    // Nor does it take over the longer pause it left in force.
    account.name_limit_for(older, MODEL, weekly, "five_hour", five_hour);
    assert_eq!(account.spent_limit(MODEL, weekly), Some(("seven_day", weekly)));
    // Once that pause is gone, a new refusal names its own limit.
    account.state.lock().cooldowns.clear();
    account.rate_limit(MODEL, five_hour, "429: five hours");
    account.name_limit(MODEL, five_hour, "five_hour", five_hour);
    assert_eq!(account.spent_limit(MODEL, five_hour), Some(("five_hour", five_hour)));
    let _ = std::fs::remove_dir_all(directory);
}

/// A provider that answers by the words in the request: `quota600` or `rate600` refuses
/// for that many seconds, `refused` rejects the token, anything else succeeds. A `held`
/// request is answered on `release`; streams and sockets send its first text before that.
#[derive(Default)]
struct Script {
    held: Notify,
    release: Notify,
}

struct Ask {
    held: bool,
    refused: bool,
    limit: Option<(bool, i64)>,
}

impl Ask {
    fn of(body: &Value) -> Self {
        let text = body.to_string();
        let words: Vec<&str> = text.split(|c: char| !c.is_ascii_alphanumeric()).collect();
        let limit = words.iter().find_map(|word| {
            let of = |kind: &str| word.strip_prefix(kind).and_then(|seconds| seconds.parse().ok());
            of("quota").map(|seconds| (true, seconds)).or_else(|| of("rate").map(|seconds| (false, seconds)))
        });
        Self { held: words.contains(&"held"), refused: words.contains(&"refused"), limit }
    }

    fn error(&self) -> Option<(u16, Value)> {
        if self.refused {
            return Some((401, json!({"code":"invalid_api_key","message":"token refused"})));
        }
        self.limit.map(|(quota, seconds)| {
            let error = if quota {
                json!({"type":"usage_limit_reached","code":"usage_limit_reached","message":"usage limit reached",
                    "resets_in_seconds":seconds})
            } else {
                json!({"type":"rate_limit_error","message":"slow down"})
            };
            (429, error)
        })
    }

    fn completed() -> Value {
        json!({"type":"response.completed","response":{"id":"resp","object":"response","status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"fine"}]}],
            "usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}}})
    }
}

const TEXT: &str = r#"{"type":"response.output_text.delta","output_index":0,"delta":"start"}"#;

async fn answer(State(provider): State<Arc<Script>>, Json(body): Json<Value>) -> Response {
    let ask = Ask::of(&body);
    let sse = body["stream"] == true;
    if sse && ask.held {
        // Refused once the answer is under way.
        let (_, error) = ask.error().expect("a held stream ends in a refusal");
        let failed = json!({"type":"response.failed","response":{"status":"failed","error":error}});
        let first = futures::stream::once(async { Ok::<_, std::convert::Infallible>(format!("data: {TEXT}\n\n")) });
        let last = futures::stream::once(async move {
            provider.held.notify_one();
            provider.release.notified().await;
            Ok(format!("data: {failed}\n\n"))
        });
        let body = axum::body::Body::from_stream(first.chain(last));
        return ([("content-type", "text/event-stream")], body).into_response();
    }
    if ask.held {
        provider.held.notify_one();
        provider.release.notified().await;
    }
    if let Some((status, error)) = ask.error() {
        if sse {
            let failed = json!({"type":"response.failed","response":{"status":"failed","error":error}});
            return ([("content-type", "text/event-stream")], format!("data: {failed}\n\n")).into_response();
        }
        let status = axum::http::StatusCode::from_u16(status).unwrap();
        let mut response = (status, Json(json!({"type":"error","error":error}))).into_response();
        if let Some((false, seconds)) = ask.limit {
            response.headers_mut().insert("retry-after", seconds.into());
        }
        return response;
    }
    if sse {
        let events = format!("data: {TEXT}\n\ndata: {}\n\n", Ask::completed());
        return ([("content-type", "text/event-stream")], events).into_response();
    }
    if body.get("messages").is_some() {
        return Json(json!({"id":"msg","type":"message","role":"assistant","model":MODEL,"stop_reason":"end_turn",
            "content":[{"type":"text","text":"fine"}],"usage":{"input_tokens":2,"output_tokens":1}}))
        .into_response();
    }
    Json(Ask::completed()["response"].clone()).into_response()
}

async fn answer_socket(State(provider): State<Arc<Script>>, upgrade: WebSocketUpgrade) -> Response {
    async fn turns(provider: Arc<Script>, mut socket: WebSocket) -> Option<()> {
        loop {
            let Message::Text(text) = socket.next().await?.ok()? else { continue };
            let ask = Ask::of(&serde_json::from_str(&text).unwrap());
            socket.send(Message::Text(TEXT.into())).await.ok()?;
            if ask.held {
                provider.held.notify_one();
                provider.release.notified().await;
            }
            let last = match ask.error() {
                Some((status, error)) => {
                    let mut frame = json!({"type":"error","status":status,"error":error});
                    if let Some((false, seconds)) = ask.limit {
                        frame["headers"] = json!({"retry-after":seconds.to_string()});
                    }
                    frame
                }
                None => Ask::completed(),
            };
            socket.send(Message::Text(last.to_string().into())).await.ok()?;
        }
    }
    upgrade.on_upgrade(|socket| async move { turns(provider, socket).await.unwrap_or_default() })
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Transport {
    Responses,
    Messages,
    Stream,
    Socket,
}

/// Fusebox with one account at the scripted provider.
struct Overlap {
    transport: Transport,
    provider: Arc<Script>,
    account: Arc<Account>,
    proxy: String,
    servers: [tokio::task::JoinHandle<()>; 2],
}

impl Drop for Overlap {
    fn drop(&mut self) {
        self.servers.iter().for_each(tokio::task::JoinHandle::abort);
    }
}

impl Overlap {
    async fn new(transport: Transport) -> Self {
        async fn serve(router: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let service = router.into_make_service_with_connect_info::<std::net::SocketAddr>();
            (url, tokio::spawn(async move { axum::serve(listener, service).await.unwrap() }))
        }
        let provider = Arc::new(Script::default());
        let router = axum::Router::new()
            .route("/responses", axum::routing::post(answer).get(answer_socket))
            .route("/v1/messages", axum::routing::post(answer))
            .with_state(provider.clone());
        let (base, upstream) = serve(router).await;
        let key = vec![KeyEntry { api_key: "loopback".into(), base_url: Some(base.clone()), ..Default::default() }];
        let mut cfg = Config { auth_dir: "/nonexistent".into(), ..Default::default() };
        if transport == Transport::Messages {
            cfg.claude_api_key = key;
        } else {
            cfg.codex_api_key = key;
        }
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let account = app.pool.all().remove(0);
        if transport == Transport::Socket {
            let signed_in = OAuth { access_token: "loopback".into(), base_url: Some(base), ..Default::default() };
            *account.cred.write() = Credential::OAuth(signed_in);
            let identity = account.cred.read().identity(account.provider);
            account.state.lock().credential_identity = identity;
        }
        let (proxy, fusebox) = serve(crate::server::router(app)).await;
        Self { transport, provider, account, proxy, servers: [upstream, fusebox] }
    }

    fn model(&self) -> &'static str {
        if self.transport == Transport::Messages { MODEL } else { "gpt-6.1-sol" }
    }

    /// Sends one request and reads its answer to the end.
    fn ask(&self, words: &str) -> tokio::task::JoinHandle<String> {
        let (transport, model, proxy) = (self.transport, self.model(), self.proxy.clone());
        let words = words.to_string();
        tokio::spawn(async move {
            if transport == Transport::Socket {
                let url = format!("{}/v1/responses", proxy.replace("http://", "ws://"));
                let mut socket = tokio_tungstenite::connect_async(url).await.unwrap().0;
                let create = json!({"type":"response.create","model":model,"input":words});
                socket.send(tungstenite::Message::Text(create.to_string().into())).await.unwrap();
                while let Some(Ok(frame)) = socket.next().await {
                    let tungstenite::Message::Text(text) = frame else { continue };
                    let kind = serde_json::from_str::<Value>(&text).unwrap()["type"].clone();
                    if ["error", "response.failed", "response.completed"].iter().any(|end| kind == *end) {
                        return text.to_string();
                    }
                }
                panic!("the socket closed in the middle of a turn");
            }
            let (path, body) = if transport == Transport::Messages {
                let messages = json!([{"role":"user","content":words}]);
                ("messages", json!({"model":model,"max_tokens":16,"messages":messages}))
            } else {
                ("responses", json!({"model":model,"input":words,"stream":transport == Transport::Stream}))
            };
            let request = reqwest::Client::new().post(format!("{proxy}/v1/{path}")).json(&body);
            request.send().await.unwrap().text().await.unwrap()
        })
    }

    /// Runs `during` while a held request waits for its answer, then lets it finish.
    async fn late(&self, words: &str, during: impl AsyncFnOnce()) {
        let held = self.ask(&format!("held {words}"));
        self.provider.held.notified().await;
        during().await;
        self.settled(1).await;
        self.provider.release.notify_one();
        held.await.unwrap();
        self.settled(0).await;
    }

    /// An answer can reach the client just before Fusebox has finished with its request.
    async fn settled(&self, under_way: usize) {
        let active = self.account.state.lock().active_requests.clone();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while active.load(std::sync::atomic::Ordering::Relaxed) != under_way {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the other requests finish");
    }

    fn wait(&self) -> Option<i64> {
        self.account.cooling_until(self.model()).map(|until| (until - Utc::now()).num_seconds())
    }
}

/// The refusals each transport can bring late. A stream under way is only ever cut off
/// for spent quota.
const LATE: [(Transport, &[&str]); 4] = [
    (Transport::Responses, &["quota", "rate"]),
    (Transport::Messages, &["rate"]),
    (Transport::Stream, &["quota"]),
    (Transport::Socket, &["quota", "rate"]),
];

#[tokio::test]
async fn a_late_answer_never_shortens_the_wait_on_any_transport() {
    for (transport, kinds) in LATE {
        for kind in kinds {
            for (late, quick) in [(30, 600), (600, 30)] {
                let overlap = Overlap::new(transport).await;
                let first = async || {
                    overlap.ask(&format!("{kind}{quick}")).await.unwrap();
                    let wait = overlap.wait().expect("the quick refusal pauses the model");
                    assert!((quick - 5..=quick).contains(&wait), "{transport:?} {kind}: {wait}");
                };
                overlap.late(&format!("{kind}{late}"), first).await;
                let wait = overlap.wait().expect("the model stays paused");
                assert!((595..=600).contains(&wait), "{transport:?} {kind}{late} after {kind}{quick}: {wait}");
            }
        }
    }
}

#[tokio::test]
async fn a_late_refusal_cannot_undo_a_recovery_on_any_transport() {
    for (transport, kinds) in LATE {
        for kind in kinds {
            let overlap = Overlap::new(transport).await;
            let recovery = async || {
                overlap.ask(&format!("{kind}30")).await.unwrap();
                assert!(overlap.wait().is_some());
                overlap.account.expire_pauses_for_test();
                let answer = overlap.ask("hello").await.unwrap();
                assert!(answer.contains("fine"), "{transport:?} {kind}: {answer}");
            };
            overlap.late(&format!("{kind}600"), recovery).await;
            assert_eq!(overlap.wait(), None, "{transport:?} {kind}");
            assert_eq!(error(&overlap.account), None, "{transport:?} {kind}");
            assert!(overlap.ask("hello").await.unwrap().contains("fine"), "{transport:?} {kind}");
            // A refusal of a new request pauses it as ever.
            overlap.ask(&format!("{kind}60")).await.unwrap();
            assert!(overlap.wait().is_some_and(|wait| wait > 50), "{transport:?} {kind}");
        }
    }
}

#[tokio::test]
async fn other_failures_leave_a_quota_wait_alone_but_a_refused_token_still_counts() {
    let overlap = Overlap::new(Transport::Responses).await;
    let spent = async || {
        overlap.ask("quota30").await.unwrap();
    };
    overlap.late("refused", spent).await;
    let account = &overlap.account;
    let whole = account.state.lock().cooldowns.get("*").copied().expect("the account sits out");
    assert!(whole > in_seconds(500));
    assert!(error(account).is_some_and(|error| error.starts_with("401:")), "{:?}", error(account));

    let account = self::account();
    let mut busy = reqwest::header::HeaderMap::new();
    busy.insert("retry-after", "3600".parse().unwrap());
    let until = in_seconds(30);
    account.exhaust(MODEL, until, "subscription quota exhausted");
    let capacity = r#"{"error":{"message":"Codex is at capacity, please try again later"}}"#;
    crate::proxy::mark_quota_exhausted(&account, account.attempt_epoch(), MODEL, &busy, capacity);
    assert_eq!(account.cooling_until(MODEL), Some(until));
    assert!(!crate::proxy::names_a_limit(503) && crate::proxy::names_a_limit(429));
}

#[test]
fn a_dry_pool_waits_for_the_account_that_is_back_first() {
    let keys = ["one", "two"].map(|key| KeyEntry { api_key: key.into(), ..Default::default() });
    let cfg = Config { auth_dir: "/nonexistent".into(), claude_api_key: keys.to_vec(), ..Default::default() };
    let app = App::new(cfg, "/nonexistent/config.yaml".into());
    let [long, short] = <[Arc<Account>; 2]>::try_from(app.pool.all()).unwrap_or_else(|_| panic!("two accounts"));
    let [older, newer] = [(); 2].map(|()| long.attempt_epoch());
    long.rate_limit_for(newer, MODEL, in_seconds(600), "429: weekly");
    long.rate_limit_for(older, MODEL, in_seconds(10), "429: slow down");
    short.rate_limit(MODEL, in_seconds(40), "429: slow down");
    let scope = crate::proxy::LimitScope::default();
    let format = crate::ir::Format::Claude;
    let refused = crate::formats::error_body(format, 429, "slow down");
    let (status, mut body) = crate::proxy::no_account_left(&app, format, MODEL, &scope, 429, refused, true);
    let wait = crate::proxy::take_retry_after(&mut body).expect("a short wait is told");
    assert!(status == 429 && (38..=40).contains(&wait), "the other account's 40 s, not {wait}");
}
