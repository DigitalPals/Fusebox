use super::*;
use std::io::Write;

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        // Resolved, since symlinked state and import paths are refused (macOS's /var is one).
        let p = std::env::temp_dir().join(format!("fusebox-import-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&p).unwrap();
        Self(fs::canonicalize(&p).unwrap())
    }
    fn store(&self) -> Store {
        Store::open(&self.0.join("usage.sqlite3"), 128, 3650, None).unwrap()
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}
fn meta(provider: &str) -> Value {
    json!({"timestamp":now(),"type":"session_meta","payload":{"id":"synthetic-thread","session_id":"synthetic-root","model_provider":provider,"cwd":"PRIVATE-PROJECT-MARKER"}})
}
fn context() -> Value {
    json!({"timestamp":now(),"type":"turn_context","payload":{"turn_id":"turn-one","model":"gpt-6.1-sol","cwd":"PRIVATE-PROJECT-MARKER","base_instructions":"PRIVATE-PROMPT-MARKER"}})
}
fn usage() -> Value {
    json!({"input_tokens":1000,"cached_input_tokens":600,"cache_write_input_tokens":100,"output_tokens":200,"reasoning_output_tokens":80,"total_tokens":1200})
}
fn modern() -> Value {
    json!({"timestamp":now(),"type":"token_usage_record","payload":{"thread_id":"synthetic-thread","session_id":"synthetic-root","turn_id":"turn-one","response_id":"resp-one","usage":usage(),"thread_token_usage":usage(),"turn_token_usage":usage()}})
}
fn legacy() -> Value {
    json!({"timestamp":now(),"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":usage(),"last_token_usage":usage()},"rate_limits":null}})
}
fn claude(id: &str, output: u64) -> Value {
    json!({"type":"assistant","uuid":"row-one","sessionId":"session-one","requestId":"request-one","timestamp":now(),"cwd":"PRIVATE-PROJECT-MARKER","message":{"id":id,"model":"claude-sonnet-4-6","content":[{"type":"text","text":"PRIVATE-PROMPT-MARKER"}],"usage":{"input_tokens":100,"cache_read_input_tokens":600,"cache_creation_input_tokens":300,"cache_creation":{"ephemeral_5m_input_tokens":200,"ephemeral_1h_input_tokens":100},"output_tokens":output,"service_tier":"standard","inference_geo":"us"}}})
}
fn write_rows(path: &Path, rows: &[Value]) {
    let mut f = fs::File::create(path).unwrap();
    for r in rows {
        writeln!(f, "{}", r).unwrap();
    }
}

#[test]
fn plain_checkpoint_seek_reads_only_prefix_and_new_suffix() {
    struct Counted {
        input: std::io::Cursor<Vec<u8>>,
        read: usize,
    }
    impl Read for Counted {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            let n = self.input.read(bytes)?;
            self.read += n;
            Ok(n)
        }
    }
    impl Seek for Counted {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.input.seek(position)
        }
    }
    let offset = 1 << 20;
    let mut input = Counted { input: std::io::Cursor::new(vec![0; offset + 7]), read: 0 };
    input.read_exact(&mut [0; 4096]).unwrap();
    assert!(seek_checkpoint(&mut input, offset as u64).unwrap());
    let mut tail = Vec::new();
    input.read_to_end(&mut tail).unwrap();
    assert_eq!(tail.len(), 7);
    assert_eq!(input.read, 4096 + 7, "checkpoint history must be sought over without reads");
    assert!(!seek_checkpoint(&mut input, offset as u64 + 8).unwrap(), "past EOF must trigger a reset");
    assert!(!seek_checkpoint(&mut input, MAX_FILE + 2).unwrap(), "the file bound still applies");
}

#[test]
fn seek_and_compressed_resume_preserve_fragments_truncation_rewrites_and_line_bounds() {
    for compressed in [false, true] {
        let dir = TestDir::new();
        let root = Root { id: "test".into(), source: "claude_code".into(), path: dir.0.clone() };
        let path = dir.0.join(if compressed { "history.jsonl.zst" } else { "history.jsonl" });
        let save = |bytes: &[u8]| {
            let bytes = if compressed { zstd::stream::encode_all(bytes, 1).unwrap() } else { bytes.to_vec() };
            fs::write(&path, bytes).unwrap();
        };
        let scan = |checkpoint: Option<&Checkpoint>| {
            let mut remaining = MAX_BYTES;
            read_file(&path, &root, checkpoint, None, &mut remaining).unwrap()
        };
        let line = format!("{}\n", claude("base", 10));
        let mut bytes = line.repeat(40).into_bytes();
        assert!(bytes.len() > 8192, "exercise BufReader lookahead and a full fingerprint");
        save(&bytes);
        let initial = scan(None);
        assert_eq!(initial.checkpoint.offset, bytes.len() as u64);
        let idle = scan(Some(&initial.checkpoint));
        assert!(idle.observations.is_empty());
        assert_eq!(idle.checkpoint.offset, initial.checkpoint.offset);
        assert_eq!(idle.counts.skipped, 0);

        // Resume at a complete-line checkpoint even when a UTF-8 codepoint in
        // the new record is only partly written.
        let mut appended = claude("appended", 20);
        appended["message"]["content"][0]["text"] = json!("é");
        let raw = format!("{appended}\n");
        let split = raw.find('é').unwrap() + 1;
        bytes.extend_from_slice(&raw.as_bytes()[..split]);
        save(&bytes);
        let partial = scan(Some(&idle.checkpoint));
        assert!(partial.observations.is_empty());
        assert_eq!(partial.checkpoint.offset, idle.checkpoint.offset);
        assert_eq!(partial.counts.deferred, 1);
        bytes.extend_from_slice(&raw.as_bytes()[split..]);
        save(&bytes);
        let complete = scan(Some(&partial.checkpoint));
        assert_eq!(complete.observations.len(), 1);
        assert_eq!(complete.observations[0].response_id.as_deref(), Some("appended"));
        assert_eq!(complete.checkpoint.offset, bytes.len() as u64);

        // The prefix remains identical, so only the length/short-skip check
        // detects this truncation and restarts from the beginning.
        bytes = line.repeat(20).into_bytes();
        save(&bytes);
        let truncated = scan(Some(&complete.checkpoint));
        assert_eq!(truncated.checkpoint.offset, bytes.len() as u64);
        assert_eq!(truncated.observations.len(), 1);
        assert_eq!(truncated.counts.duplicate, 19);

        bytes = format!("{}\n", claude("rewritten", 30)).repeat(40).into_bytes();
        save(&bytes);
        let rewritten = scan(Some(&truncated.checkpoint));
        assert_eq!(rewritten.observations[0].response_id.as_deref(), Some("rewritten"));
        bytes.extend(std::iter::repeat_n(b'x', MAX_LINE + 1));
        bytes.push(b'\n');
        bytes.extend_from_slice(format!("{}\n", claude("after-limit", 40)).as_bytes());
        save(&bytes);
        let bounded = scan(Some(&rewritten.checkpoint));
        assert_eq!(bounded.counts.unsupported, 1);
        assert_eq!(bounded.observations.len(), 1);
        assert_eq!(bounded.observations[0].response_id.as_deref(), Some("after-limit"));
        assert_eq!(bounded.checkpoint.offset, bytes.len() as u64);
    }
}

async fn count(store: &Store) -> i64 {
    store.call(|c| Ok(c.query_row("SELECT COUNT(*) FROM usage_entries", [], |r| r.get(0))?)).await.unwrap()
}

#[tokio::test]
async fn usage_commands_close_writer_on_success_and_failure() {
    let dir = TestDir::new();
    dir.store().shutdown().await.unwrap();
    let database = dir.0.join("usage.sqlite3");
    run_command(UsageCommand::Status { database: database.clone() }).await.unwrap();
    let reopened = dir.store();
    assert_eq!(reopened.health()["prior_unclosed_sessions"], 0);
    reopened.shutdown().await.unwrap();
    assert!(
        run_command(UsageCommand::Enable { database, source: "invalid-source".into(), root: dir.0.clone() })
            .await
            .is_err()
    );
    let reopened = dir.store();
    assert_eq!(reopened.health()["prior_unclosed_sessions"], 0);
    reopened.shutdown().await.unwrap();
}

#[test]
fn native_categories_and_missing_values() {
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    parse_record("codex", &context(), &mut state).unwrap();
    let o = parse_record("codex", &modern(), &mut state).unwrap().unwrap();
    assert_eq!(o.tokens.input, Some(300));
    assert_eq!(o.tokens.cache_write, Some(100));
    assert_eq!(o.tokens.output, Some(200));
    assert_eq!(o.tokens.reasoning, Some(80));
    assert_eq!(o.account_id, None);
    let mut partial = modern();
    partial["payload"]["usage"].as_object_mut().unwrap().remove("cached_input_tokens");
    partial["payload"]["usage"].as_object_mut().unwrap().remove("reasoning_output_tokens");
    let o = parse_record("codex", &partial, &mut state).unwrap().unwrap();
    assert_eq!(o.tokens.input, None);
    assert_eq!(o.tokens.cache_read, None);
    assert_eq!(o.tokens.reasoning, None);
    assert_eq!(o.completeness, "partial");
    let mut invalid = modern();
    invalid["payload"]["usage"]["cached_input_tokens"] = json!(-1);
    assert!(parse_record("codex", &invalid, &mut state).is_err());
}
#[test]
fn malformed_modern_cannot_suppress_existing_or_future_legacy() {
    let mut invalid = modern();
    invalid["payload"]["usage"]["reasoning_output_tokens"] = json!(201);
    for legacy_first in [true, false] {
        let mut state = Context::default();
        parse_record("codex", &meta("openai"), &mut state).unwrap();
        if legacy_first {
            parse_record("codex", &legacy(), &mut state).unwrap().unwrap();
        }
        let before = serde_json::to_value(&state).unwrap();
        assert!(parse_record("codex", &invalid, &mut state).is_err());
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
        assert!(state.superseded.is_empty());
        if !legacy_first {
            assert!(parse_record("codex", &legacy(), &mut state).unwrap().is_some());
        }
    }
}

#[test]
fn malformed_legacy_does_not_advance_baseline_or_mark_reset() {
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    parse_record("codex", &legacy(), &mut state).unwrap().unwrap();
    let before = serde_json::to_value(&state).unwrap();
    let mut missing_timestamp = legacy();
    missing_timestamp["timestamp"] = json!("invalid");
    missing_timestamp["payload"]["info"]["total_token_usage"] = json!({
        "input_tokens":500,"cached_input_tokens":300,"cache_write_input_tokens":50,
        "output_tokens":100,"reasoning_output_tokens":40
    });
    let mut out_of_bounds_timestamp = missing_timestamp.clone();
    out_of_bounds_timestamp["timestamp"] = json!("2010-01-01T00:00:00Z");
    let mut invalid_subset = legacy();
    invalid_subset["payload"]["info"]["total_token_usage"]["reasoning_output_tokens"] = json!(201);
    let mut invalid_delta = legacy();
    invalid_delta["payload"]["info"]["total_token_usage"]["output_tokens"] = json!(210);
    invalid_delta["payload"]["info"]["total_token_usage"]["reasoning_output_tokens"] = json!(100);
    for row in [missing_timestamp, out_of_bounds_timestamp, invalid_subset, invalid_delta] {
        assert!(parse_record("codex", &row, &mut state).is_err());
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
    }
    let mut next = legacy();
    next["payload"]["info"]["total_token_usage"] = json!({
        "input_tokens":2000,"cached_input_tokens":1200,"cache_write_input_tokens":200,
        "output_tokens":400,"reasoning_output_tokens":160
    });
    let observation = parse_record("codex", &next, &mut state).unwrap().unwrap();
    assert_eq!(observation.tokens, codex_tokens(&usage()));
}

#[test]
fn legacy_reasoning_is_unknown_when_current_or_baseline_is_missing() {
    for explicit_null in [false, true] {
        let mut state = Context::default();
        parse_record("codex", &meta("openai"), &mut state).unwrap();
        let mut row = legacy();
        row["payload"]["info"].as_object_mut().unwrap().remove("last_token_usage");
        if explicit_null {
            row["payload"]["info"]["total_token_usage"]["reasoning_output_tokens"] = Value::Null;
        } else {
            row["payload"]["info"]["total_token_usage"].as_object_mut().unwrap().remove("reasoning_output_tokens");
        }
        assert_eq!(parse_record("codex", &row, &mut state).unwrap().unwrap().tokens.reasoning, None);
        state = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        for (scale, expected) in [(2, None), (3, Some(80)), (4, None)] {
            row["payload"]["info"]["total_token_usage"] = json!({
                "input_tokens":1000*scale,"cached_input_tokens":600*scale,
                "cache_write_input_tokens":100*scale,"output_tokens":200*scale,
                "reasoning_output_tokens":80*scale
            });
            if scale == 4 {
                row["payload"]["info"]["total_token_usage"].as_object_mut().unwrap().remove("reasoning_output_tokens");
            }
            let observed = parse_record("codex", &row, &mut state).unwrap().unwrap();
            assert_eq!(observed.tokens.reasoning, expected);
            assert_eq!(observed.tokens.output, Some(200));
        }
    }
}

#[test]
fn legacy_cache_write_null_is_rejected_but_absence_defaults_zero() {
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    let mut row = legacy();
    row["payload"]["info"].as_object_mut().unwrap().remove("last_token_usage");
    row["payload"]["info"]["total_token_usage"]["cache_write_input_tokens"] = Value::Null;
    let before = serde_json::to_value(&state).unwrap();
    assert!(parse_record("codex", &row, &mut state).is_err());
    assert_eq!(serde_json::to_value(&state).unwrap(), before);
    row["payload"]["info"]["total_token_usage"].as_object_mut().unwrap().remove("cache_write_input_tokens");
    let observed = parse_record("codex", &row, &mut state).unwrap().unwrap();
    assert_eq!(observed.tokens.cache_write, Some(0));
    assert_eq!(observed.tokens.input, Some(400));
    let before = serde_json::to_value(&state).unwrap();
    row["payload"]["info"]["total_token_usage"]["cache_write_input_tokens"] = Value::Null;
    assert!(parse_record("codex", &row, &mut state).is_err());
    assert_eq!(serde_json::to_value(&state).unwrap(), before);
}

#[test]
fn legacy_resume_counts_only_last_response_and_prices_generic_cache_writes() {
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    parse_record("codex", &context(), &mut state).unwrap();
    let mut row = legacy();
    row["payload"]["info"]["total_token_usage"] = json!({"input_tokens":500000,"cached_input_tokens":300000,"cache_write_input_tokens":50000,"output_tokens":100000,"reasoning_output_tokens":40000});
    let o = parse_record("codex", &row, &mut state).unwrap().unwrap();
    assert_eq!(o.tokens, codex_tokens(&usage()));
    assert_eq!(o.numeric_metadata["per_request_usage"], 1);
    let snapshot = super::super::pricing::Catalogue::load(None).unwrap().price(&o);
    assert_eq!(snapshot.cost_nanos, Some(2_910_000));
    assert_eq!(snapshot.basis, "t3_current_rate_equivalent");
    assert!(snapshot.partial, "legacy evidence remains an estimate");
    assert!(parse_record("codex", &row, &mut state).unwrap().is_none());
    // A distinct response with identical counts has a larger cumulative total.
    // It must survive even though last_token_usage repeats byte for byte.
    row["payload"]["info"]["total_token_usage"] = json!({"input_tokens":501000,"cached_input_tokens":300600,"cache_write_input_tokens":50100,"output_tokens":100200,"reasoning_output_tokens":40080});
    state = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
    let next = parse_record("codex", &row, &mut state).unwrap().unwrap();
    assert_ne!(o.source_event_id, next.source_event_id);
    assert_eq!(next.tokens, o.tokens);
    assert_eq!(next.numeric_metadata["per_request_usage"], 1);
}

#[test]
fn legacy_gaps_are_unpriced_and_bad_last_usage_cannot_move_baseline() {
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    parse_record("codex", &context(), &mut state).unwrap();
    parse_record("codex", &legacy(), &mut state).unwrap();
    let mut gap = legacy();
    gap["payload"]["info"]["total_token_usage"] = json!({"input_tokens":3000,"cached_input_tokens":1800,"cache_write_input_tokens":300,"output_tokens":600,"reasoning_output_tokens":240});
    let mut invalid = gap.clone();
    invalid["payload"]["info"]["last_token_usage"]["cached_input_tokens"] = json!(-1);
    let before = serde_json::to_value(&state).unwrap();
    assert!(parse_record("codex", &invalid, &mut state).is_err());
    assert_eq!(serde_json::to_value(&state).unwrap(), before);
    let o = parse_record("codex", &gap, &mut state).unwrap().unwrap();
    assert_eq!(o.tokens.total(), Some(2400));
    assert!(!o.numeric_metadata.contains_key("per_request_usage"));
    assert_eq!(
        super::super::pricing::Catalogue::load(None).unwrap().price(&o).basis,
        "cumulative_usage_not_per_request"
    );
}

#[test]
fn codex_speed_switches_survive_checkpoints_and_late_responses() {
    let settings =
        |tier: Value| json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":tier}});
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    parse_record("codex", &settings(json!({"service_tier":"priority"})), &mut state).unwrap();
    parse_record("codex", &context(), &mut state).unwrap();
    state = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
    assert_eq!(
        parse_record("codex", &legacy(), &mut state).unwrap().unwrap().service_tier.as_deref(),
        Some("priority")
    );
    parse_record("codex", &settings(json!({"service_tier":"ultrafast"})), &mut state).unwrap();
    let mut second = context();
    second["payload"]["turn_id"] = json!("turn-two");
    parse_record("codex", &second, &mut state).unwrap();
    let first = parse_record("codex", &modern(), &mut state).unwrap().unwrap();
    assert_eq!(first.service_tier.as_deref(), Some("priority"));
    let mut late = modern();
    late["payload"]["turn_id"] = json!("turn-two");
    assert_eq!(parse_record("codex", &late, &mut state).unwrap().unwrap().service_tier.as_deref(), Some("ultrafast"));
    parse_record("codex", &settings(json!({"model":"gpt-6.1-sol"})), &mut state).unwrap();
    late["payload"].as_object_mut().unwrap().remove("turn_id");
    assert_eq!(parse_record("codex", &late, &mut state).unwrap().unwrap().service_tier.as_deref(), Some("standard"));
}

#[test]
fn codex_requested_speed_survives_an_explicit_default_response_tier() {
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    parse_record("codex", &json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":"priority"}}}), &mut state).unwrap();
    parse_record("codex", &context(), &mut state).unwrap();
    let mut row = modern();
    row["payload"]["service_tier"] = "default".into();
    let o = parse_record("codex", &row, &mut state).unwrap().unwrap();
    assert_eq!(o.service_tier.as_deref(), Some("default"));
    assert_eq!(o.requested_speed(), Some(super::super::types::Speed::Fast));
    o.validate().unwrap();
    let price = super::super::pricing::Catalogue::load(None).unwrap().price(&o);
    assert_eq!(price.tier_multiplier, [2, 1]);
}

#[test]
fn claude_reported_cost_is_allowlisted_and_overrides_the_model_estimate() {
    let mut row = claude("reported", 50);
    row["costUSD"] = json!(0.123456789);
    let o = parse_record("claude_code", &row, &mut Context::default()).unwrap().unwrap();
    o.validate().unwrap();
    let catalogue = super::super::pricing::Catalogue::load(None).unwrap();
    assert_eq!(catalogue.price(&o).cost_nanos, Some(123_456_789));
    let mut custom = catalogue;
    custom.local_override = true;
    assert_ne!(custom.price(&o).cost_nanos, Some(123_456_789));
    for bad in [json!(-1), json!(-0.0000000001), json!("0.1"), json!(1e30)] {
        row["costUSD"] = bad;
        let o = parse_record("claude_code", &row, &mut Context::default()).unwrap().unwrap();
        assert!(!o.numeric_metadata.contains_key("reported_cost_nanos"));
    }
}

#[test]
fn subagent_parent_copies_are_ambiguous_but_response_id_usage_is_kept() {
    let mut m = meta("openai");
    m["payload"]["source"] = json!({"subagent":{"thread_spawn":{"parent_thread_id":"parent"}}});
    let mut state = Context::default();
    parse_record("codex", &m, &mut state).unwrap();
    let mut parent = meta("openai");
    parent["payload"]["id"] = json!("parent");
    parse_record("codex", &parent, &mut state).unwrap();
    assert_eq!(state.thread.as_deref(), Some("synthetic-thread"));
    assert!(parse_record("codex", &legacy(), &mut state).unwrap_err().to_string().starts_with("unsupported"));
    assert!(parse_record("codex", &modern(), &mut state).unwrap().is_some());
}

#[test]
fn claude_native_speed_and_thinking_follow_reported_usage() {
    let mut row = claude("fast", 50);
    row["message"]["model"] = json!("claude-opus-5-5");
    row["message"]["usage"]["speed"] = json!("fast");
    row["message"]["usage"]["output_tokens_details"] = json!({"thinking_tokens":40});
    let o = parse_record("claude_code", &row, &mut Context::default()).unwrap().unwrap();
    assert_eq!(o.service_tier.as_deref(), Some("fast"));
    assert_eq!(o.tokens.reasoning, Some(40));
    assert_eq!(o.tokens.total(), Some(1050));
    row["message"]["usage"]["output_tokens_details"]["thinking_tokens"] = json!(51);
    assert!(parse_record("claude_code", &row, &mut Context::default()).is_err());
}

#[test]
fn counter_reset_disables_ambiguous_legacy_across_restart() {
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    parse_record("codex", &legacy(), &mut state).unwrap().unwrap();
    let baseline = state.cumulative.clone();
    let mut reset = legacy();
    reset["payload"]["info"]["total_token_usage"] = json!({
        "input_tokens":500,"cached_input_tokens":300,"cache_write_input_tokens":50,
        "output_tokens":100,"reasoning_output_tokens":40
    });
    assert!(parse_record("codex", &reset, &mut state).unwrap_err().to_string().starts_with("unsupported"));
    assert_eq!(state.cumulative, baseline);
    state = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
    assert!(parse_record("codex", &legacy(), &mut state).unwrap_err().to_string().starts_with("unsupported"));
    assert!(parse_record("codex", &modern(), &mut state).unwrap().is_some());
}

#[tokio::test]
async fn malformed_modern_does_not_remove_committed_legacy() {
    let dir = TestDir::new();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let file = logs.join("rollout.jsonl");
    write_rows(&file, &[meta("openai"), legacy()]);
    let store = dir.store();
    configure(&store, "codex", logs.to_str().unwrap(), true).await.unwrap();
    scan(&store, None).await.unwrap();
    let mut invalid = modern();
    invalid["payload"]["usage"]["reasoning_output_tokens"] = json!(201);
    writeln!(fs::OpenOptions::new().append(true).open(file).unwrap(), "{}", invalid).unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 1);
    let event = store
        .call(|c| Ok(c.query_row("SELECT source_event_id FROM usage_entries", [], |r| r.get::<_, String>(0))?))
        .await
        .unwrap();
    assert!(event.starts_with("counter:"));
}

#[tokio::test]
async fn sibling_thread_counters_and_supersession_stay_separate() {
    let dir = TestDir::new();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let mut child_a = meta("openai");
    child_a["payload"]["id"] = json!("child-a");
    let mut child_b = meta("openai");
    child_b["payload"]["id"] = json!("child-b");
    write_rows(&logs.join("child-a.jsonl"), &[child_a.clone(), legacy()]);
    let child_b_file = logs.join("child-b.jsonl");
    write_rows(&child_b_file, &[child_b, legacy()]);
    let store = dir.store();
    configure(&store, "codex", logs.to_str().unwrap(), true).await.unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 2);
    let mut expected_a = Context::default();
    parse_record("codex", &child_a, &mut expected_a).unwrap();
    let expected_a = parse_record("codex", &legacy(), &mut expected_a).unwrap().unwrap().source_event_id;
    let mut child_b_modern = modern();
    child_b_modern["payload"]["thread_id"] = json!("child-b");
    writeln!(fs::OpenOptions::new().append(true).open(child_b_file).unwrap(), "{}", child_b_modern).unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 2);
    let events = store
        .call(|c| {
            let mut stmt = c.prepare("SELECT source_event_id FROM usage_entries ORDER BY source_event_id")?;
            Ok(stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    assert!(events.contains(&expected_a));
    assert!(events.contains(&"response:resp-one".to_string()));
}

#[test]
fn older_checkpoint_without_thread_cannot_guess_legacy_identity() {
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    let mut checkpoint = serde_json::to_value(&state).unwrap();
    checkpoint.as_object_mut().unwrap().remove("thread");
    state = serde_json::from_value(checkpoint).unwrap();
    assert!(parse_record("codex", &legacy(), &mut state).unwrap_err().to_string().starts_with("unsupported"));
    assert!(parse_record("codex", &modern(), &mut state).unwrap().is_some());
}
#[test]
fn custom_provider_is_never_upgraded_to_openai() {
    let mut state = Context::default();
    parse_record("codex", &meta("fusebox"), &mut state).unwrap();
    parse_record("codex", &context(), &mut state).unwrap();
    assert_eq!(parse_record("codex", &modern(), &mut state).unwrap().unwrap().provider, "fusebox");
    let mut state = Context::default();
    let mut m = meta("openai");
    m["payload"].as_object_mut().unwrap().remove("model_provider");
    parse_record("codex", &m, &mut state).unwrap();
    assert_eq!(parse_record("codex", &modern(), &mut state).unwrap().unwrap().provider, "unknown");
}
#[test]
fn claude_input_ttl_and_privacy() {
    let o = parse_record("claude_code", &claude("msg-one", 50), &mut Context::default()).unwrap().unwrap();
    assert_eq!(o.tokens.input_total(), Some(1000));
    assert_eq!(o.tokens.write_1h, Some(100));
    assert_eq!(o.inference_geo.as_deref(), Some("us"));
    assert_eq!(o.provider_request_id.as_deref(), Some("request-one"));
    assert_eq!(o.response_id.as_deref(), Some("msg-one"));
    let payload = serde_json::to_string(&o).unwrap();
    assert!(!payload.contains("PRIVATE-"));
}
#[tokio::test]
async fn opt_in_incremental_partial_restart_and_copy() {
    let dir = TestDir::new();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let file = logs.join("rollout.jsonl");
    write_rows(&file, &[meta("openai"), context(), modern(), legacy(), legacy()]);
    let store = dir.store();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 0);
    configure(&store, "codex", logs.to_str().unwrap(), true).await.unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 1);
    let raw = serde_json::to_string(&claude("msg-partial", 75)).unwrap();
    let file2 = logs.join("claude.jsonl");
    fs::write(&file2, &raw[..raw.len() / 2]).unwrap();
    configure(&store, "claude_code", logs.to_str().unwrap(), true).await.unwrap();
    scan(&store, Some("claude_code".into())).await.unwrap();
    assert_eq!(count(&store).await, 1);
    drop(store);
    let store = dir.store();
    let mut f = fs::OpenOptions::new().append(true).open(&file2).unwrap();
    writeln!(f, "{}", &raw[raw.len() / 2..]).unwrap();
    scan(&store, Some("claude_code".into())).await.unwrap();
    assert_eq!(count(&store).await, 2);
    fs::copy(&file, logs.join("copy.jsonl")).unwrap();
    scan(&store, Some("codex".into())).await.unwrap();
    assert_eq!(count(&store).await, 2);
    let payloads = store
        .call(|c| {
            Ok(c.query_row("SELECT GROUP_CONCAT(payload) FROM usage_observations", [], |r| r.get::<_, String>(0))?)
        })
        .await
        .unwrap();
    assert!(!payloads.contains("PRIVATE-"));
    let checkpoints = store
        .call(|c| {
            Ok(c.query_row("SELECT GROUP_CONCAT(context) FROM usage_import_checkpoints", [], |r| {
                r.get::<_, String>(0)
            })?)
        })
        .await
        .unwrap();
    assert!(!checkpoints.contains("PRIVATE-"));
}
#[tokio::test]
async fn legacy_first_then_modern_supersedes_even_across_scan() {
    let dir = TestDir::new();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let file = logs.join("rollout.jsonl");
    write_rows(&file, &[meta("openai"), context(), legacy()]);
    let store = dir.store();
    configure(&store, "codex", logs.to_str().unwrap(), true).await.unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 1);
    let mut f = fs::OpenOptions::new().append(true).open(file).unwrap();
    writeln!(f, "{}", modern()).unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 1);
    let sources = store
        .call(|c| {
            Ok(c.query_row("SELECT GROUP_CONCAT(source_event_id) FROM usage_entries", [], |r| r.get::<_, String>(0))?)
        })
        .await
        .unwrap();
    assert!(sources.contains("response:resp-one"));
    assert!(!sources.contains("counter:"));
}
#[tokio::test]
async fn rotation_compression_and_plain_sibling_dedupe() {
    let dir = TestDir::new();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let file = logs.join("rollout.jsonl");
    write_rows(&file, &[meta("openai"), context(), modern()]);
    let compressed = zstd::stream::encode_all(fs::File::open(&file).unwrap(), 1).unwrap();
    fs::write(logs.join("rollout.jsonl.zst"), compressed).unwrap();
    let store = dir.store();
    configure(&store, "codex", logs.to_str().unwrap(), true).await.unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 1);
    fs::remove_file(&file).unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 1);
    let mut second = modern();
    second["payload"]["response_id"] = json!("resp-two");
    write_rows(&file, &[meta("openai"), context(), second]);
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 2);
}
#[tokio::test]
async fn revisions_and_ambiguous_forks() {
    let dir = TestDir::new();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let file = logs.join("claude.jsonl");
    write_rows(&file, &[claude("msg-one", 10), claude("msg-one", 50)]);
    let store = dir.store();
    configure(&store, "claude_code", logs.to_str().unwrap(), true).await.unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 1);
    let output =
        store.call(|c| Ok(c.query_row("SELECT output FROM usage_entries", [], |r| r.get::<_, u64>(0))?)).await.unwrap();
    assert_eq!(output, 50);
    let mut m = meta("openai");
    m["payload"]["forked_from_id"] = json!("parent-thread");
    let mut state = Context::default();
    parse_record("codex", &m, &mut state).unwrap();
    assert!(parse_record("codex", &legacy(), &mut state).unwrap_err().to_string().contains("unsupported"));
}
#[tokio::test]
async fn backfill_bypasses_watermark_only_with_explicit_consent() {
    let dir = TestDir::new();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let file = logs.join("claude.jsonl");
    let mut row = claude("msg-old", 50);
    let old = chrono::Utc::now() - chrono::Duration::days(5);
    row["timestamp"] = json!(old.to_rfc3339());
    write_rows(&file, &[row]);
    let store = dir.store();
    store.purge(chrono::Utc::now().timestamp_millis() - 86400000).await.unwrap();
    configure(&store, "claude_code", logs.to_str().unwrap(), true).await.unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 0);
    backfill(&store, Some("claude_code".into())).await.unwrap();
    assert_eq!(count(&store).await, 1);
    let watermark = store
        .call(|c| {
            Ok(c.query_row("SELECT CAST(value AS INTEGER) FROM usage_meta WHERE key='purge_before_ms'", [], |r| {
                r.get::<_, i64>(0)
            })?)
        })
        .await
        .unwrap();
    assert!(watermark > old.timestamp_millis());
}
#[cfg(unix)]
#[tokio::test]
async fn symlinks_are_not_scanned() {
    let dir = TestDir::new();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let outside = dir.0.join("outside.jsonl");
    write_rows(&outside, &[claude("msg-one", 50)]);
    std::os::unix::fs::symlink(&outside, logs.join("linked.jsonl")).unwrap();
    let store = dir.store();
    configure(&store, "claude_code", logs.to_str().unwrap(), true).await.unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 0);
    let linked = dir.0.join("root-link");
    std::os::unix::fs::symlink(&logs, &linked).unwrap();
    assert!(configure(&store, "claude_code", linked.to_str().unwrap(), true).await.is_err());
}

#[test]
fn explicit_unmatched_turn_is_unknown() {
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    parse_record("codex", &context(), &mut state).unwrap();
    let mut second = context();
    second["payload"]["turn_id"] = json!("turn-two");
    second["payload"]["model"] = json!("gpt-6-astra");
    parse_record("codex", &second, &mut state).unwrap();
    let mut record = modern();
    record["payload"]["turn_id"] = json!("unknown-turn");
    assert!(parse_record("codex", &record, &mut state).unwrap().unwrap().actual_model.is_none());
}
#[tokio::test]
async fn imported_claude_history_is_priced_on_its_original_local_date() {
    let dir = TestDir::new();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    // 00:30 CEST on 30 March in Amsterdam, the night after the spring DST change.
    let mut row = claude("msg-history", 50);
    row["timestamp"] = json!("2026-03-29T22:30:00Z");
    write_rows(&logs.join("claude.jsonl"), &[row]);
    let store = dir.store();
    configure(&store, "claude_code", logs.to_str().unwrap(), true).await.unwrap();
    scan(&store, None).await.unwrap();
    let q = store::Query {
        start: Some("2026-03-27".into()),
        end: Some("2026-04-01".into()),
        timezone: Some("Europe/Amsterdam".into()),
        ..Default::default()
    };
    let summary = store.reference_summary(q).await.unwrap();
    let day = summary["trend"].as_array().unwrap().iter().find(|d| d["source"] == "claude_code").unwrap();
    assert_eq!(day["date"], "2026-03-30");
    assert_eq!(day["unpriced"], 0, "{day}");
    assert!(day["estimated_cost_nanos"].as_i64().unwrap() > 0);
    store.shutdown().await.unwrap();
}

#[test]
fn optional_reasoning_deduplicates_in_either_order_and_checkpoint_format() {
    for modern_first in [false, true] {
        for missing_modern in [false, true] {
            for old_checkpoint in [false, true] {
                let mut m = modern();
                let mut l = legacy();
                if missing_modern {
                    m["payload"]["thread_token_usage"].as_object_mut().unwrap().remove("reasoning_output_tokens");
                } else {
                    l["payload"]["info"]["total_token_usage"]
                        .as_object_mut()
                        .unwrap()
                        .remove("reasoning_output_tokens");
                }
                let mut state = Context::default();
                parse_record("codex", &meta("openai"), &mut state).unwrap();
                parse_record("codex", &context(), &mut state).unwrap();
                let first = parse_record("codex", if modern_first { &m } else { &l }, &mut state).unwrap().unwrap();
                let mut saved = serde_json::to_value(&state).unwrap();
                if old_checkpoint {
                    saved.as_object_mut().unwrap().remove("legacy_totals");
                }
                state = serde_json::from_value(saved).unwrap();
                let second = parse_record("codex", if modern_first { &l } else { &m }, &mut state).unwrap();
                if modern_first {
                    assert!(second.is_none());
                    assert_eq!(state.superseded.len(), 1);
                } else {
                    assert_eq!(second.unwrap().source_event_id, "response:resp-one");
                    assert_eq!(state.superseded, vec![first.source_event_id]);
                }
            }
        }
    }
    // A positive disagreement is evidence of different cumulative snapshots.
    let mut state = Context::default();
    parse_record("codex", &meta("openai"), &mut state).unwrap();
    parse_record("codex", &modern(), &mut state).unwrap();
    let mut l = legacy();
    l["payload"]["info"]["total_token_usage"]["reasoning_output_tokens"] = json!(81);
    assert!(parse_record("codex", &l, &mut state).unwrap().is_some());
    assert!(state.superseded.is_empty());
}

#[tokio::test]
async fn upgraded_parser_repairs_stored_duplicate_and_resumes_once() {
    for modern_first in [false, true] {
        let dir = TestDir::new();
        let logs = dir.0.join("logs");
        fs::create_dir(&logs).unwrap();
        let file = logs.join("rollout.jsonl");
        let m = modern();
        let mut l = legacy();
        l["payload"]["info"]["total_token_usage"].as_object_mut().unwrap().remove("reasoning_output_tokens");
        let mut state = Context::default();
        parse_record("codex", &meta("openai"), &mut state).unwrap();
        parse_record("codex", &context(), &mut state).unwrap();
        let fallback = parse_record("codex", &l, &mut state).unwrap().unwrap();
        let response = parse_record("codex", &m, &mut state).unwrap().unwrap();
        let store = dir.store();
        store.call(move |c| store::insert_batch(c, &[fallback, response])).await.unwrap();
        assert_eq!(count(&store).await, 2);
        let rows =
            if modern_first { vec![meta("openai"), context(), m, l] } else { vec![meta("openai"), context(), l, m] };
        write_rows(&file, &rows);
        configure(&store, "codex", logs.to_str().unwrap(), true).await.unwrap();
        scan(&store, None).await.unwrap();
        assert_eq!(count(&store).await, 1);
        store.call(|c| {
            c.execute("UPDATE usage_import_checkpoints SET context=json_remove(context,'$.parser_version','$.legacy_totals')", [])?;
            Ok(())
        }).await.unwrap();
        let repaired = scan(&store, None).await.unwrap();
        assert_eq!(count(&store).await, 1);
        assert!(repaired["scans"][0]["report"]["counts"]["duplicate"].as_u64().unwrap() >= 1);
        let resumed = scan(&store, None).await.unwrap();
        assert_eq!(resumed["scans"][0]["report"]["counts"]["duplicate"], 0);
        assert_eq!(resumed["scans"][0]["report"]["counts"]["imported"], 0);
        store.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn antigravity_transcripts_import_prune_deduplicate_and_price() {
    let dir = TestDir::new();
    let brain = dir.0.join("PRIVATE-ANTIGRAVITY-BRAIN");
    let conv_id = "431d189b-1084-4dd9-a0e9-f0f108ab59b7";
    let conv = brain.join(conv_id);
    let logs = conv.join(".system_generated").join("logs");
    let steps = conv.join(".system_generated").join("steps").join("1");
    let scratch = conv.join("scratch").join("nested");
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(&steps).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    // Noise in pruned subtrees and sibling transcript_full.jsonl must be ignored.
    write_rows(
        &steps.join("transcript.jsonl"),
        &[
            json!({"step_index":99,"type":"PLANNER_RESPONSE","status":"DONE","created_at":now(),"model":"gemini-4-neon-xhigh","input_tokens":1,"cache_read_tokens":0,"output_tokens":1}),
        ],
    );
    write_rows(
        &scratch.join("transcript.jsonl"),
        &[
            json!({"step_index":98,"type":"PLANNER_RESPONSE","status":"DONE","created_at":now(),"model":"gemini-4-neon-xhigh","input_tokens":1,"cache_read_tokens":0,"output_tokens":1}),
        ],
    );
    let gemini_row = json!({
        "step_index": 1,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": now(),
        "model": "gemini-4-neon-xhigh",
        "input_tokens": 10_000,
        "cache_read_tokens": 40_000,
        "output_tokens": 2_000,
        "thinking": "PRIVATE-PROMPT-MARKER",
        "tool_calls": [{"name": "read_file", "args": {"Path": "PRIVATE-PROJECT-MARKER"}}]
    });
    let claude_row = json!({
        "step_index": 5,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": now(),
        "model": "claude-opus-5-5-high",
        "input_tokens": 5_000,
        "cache_read_tokens": 20_000,
        "output_tokens": 500
    });
    let error_with_usage = json!({
        "step_index": 9,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "ERROR",
        "created_at": now(),
        "model": "gemini-4-neon-xhigh",
        "input_tokens": 2_000,
        "cache_read_tokens": 10_000,
        "output_tokens": 300,
        "error": "PRIVATE-ERROR-MARKER"
    });
    let error_zero = json!({
        "step_index": 10,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "ERROR",
        "created_at": now(),
        "model": "gemini-4-neon-xhigh",
        "input_tokens": 0,
        "cache_read_tokens": 0,
        "output_tokens": 0
    });
    let rows = vec![
        json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":now(),"content":"PRIVATE-PROMPT-MARKER"}),
        gemini_row.clone(),
        claude_row.clone(),
        error_with_usage.clone(),
        error_zero,
        json!({"step_index":11,"type":"PLANNER_RESPONSE","status":"RUNNING","created_at":now(),"model":"gemini-4-neon-xhigh","input_tokens":10,"cache_read_tokens":0,"output_tokens":1}),
        json!({"step_index":12,"type":"PLANNER_RESPONSE","status":"DONE","created_at":now(),"model":"gemini-4-neon-xhigh","input_tokens":-1,"cache_read_tokens":0,"output_tokens":1}),
    ];
    let transcript = logs.join("transcript.jsonl");
    write_rows(&transcript, &rows);
    // Exact sibling copy that Antigravity writes beside transcript.jsonl.
    write_rows(&logs.join("transcript_full.jsonl"), &[gemini_row.clone(), claude_row.clone()]);

    // A non-UUID flat folder must still import safely without leaking its folder name.
    let flat = brain.join("PRIVATE-NON-UUID-FOLDER");
    fs::create_dir_all(&flat).unwrap();
    write_rows(
        &flat.join("transcript.jsonl"),
        &[
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":now(),"model":"gemini-3.8-flash-low","input_tokens":1000,"cache_read_tokens":500,"output_tokens":100}),
        ],
    );

    let store = dir.store();
    configure(&store, "antigravity", brain.to_str().unwrap(), true).await.unwrap();
    let first = scan(&store, Some("antigravity".into())).await.unwrap();
    assert_eq!(first["scans"][0]["report"]["counts"]["imported"], 4, "{first}");
    assert_eq!(first["scans"][0]["report"]["counts"]["failed"], 1, "{first}");
    assert_eq!(count(&store).await, 4);

    // Copying the same UUID conversation into a backup folder deduplicates by step:<uuid>:<step>.
    let copy_logs = dir.0.join("backup").join(conv_id).join(".system_generated").join("logs");
    fs::create_dir_all(&copy_logs).unwrap();
    fs::copy(&transcript, copy_logs.join("transcript.jsonl")).unwrap();
    configure(&store, "antigravity", dir.0.join("backup").to_str().unwrap(), true).await.unwrap();
    scan(&store, Some("antigravity".into())).await.unwrap();
    assert_eq!(count(&store).await, 4);

    // Appending a new step resumes from checkpoint and adds only the new row.
    let mut file = fs::OpenOptions::new().append(true).open(&transcript).unwrap();
    writeln!(
        file,
        "{}",
        json!({"step_index":15,"type":"PLANNER_RESPONSE","status":"DONE","created_at":now(),"model":"gemini-4-neon-high","input_tokens":4000,"cache_read_tokens":50000,"output_tokens":400})
    )
    .unwrap();
    let second = scan(&store, Some("antigravity".into())).await.unwrap();
    let imported: u64 =
        second["scans"].as_array().unwrap().iter().map(|s| s["report"]["counts"]["imported"].as_u64().unwrap()).sum();
    assert_eq!(imported, 1, "{second}");
    assert_eq!(count(&store).await, 5);

    // Verify pricing, session identity, completeness, and absence of any private markers.
    let details =
        store.details(store::Query { source: Some("antigravity".into()), ..Default::default() }).await.unwrap();
    let items = details["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert!(
        items
            .iter()
            .all(|i| i["provider"] == "antigravity" && i["estimated_cost_nanos"].as_i64().is_some_and(|c| c > 0))
    );
    assert!(
        items.iter().any(|i| i["source_event_id"] == format!("step:{conv_id}:1") && i["completeness"] == "complete")
    );
    assert!(
        items.iter().any(|i| i["source_event_id"] == format!("step:{conv_id}:9") && i["completeness"] == "partial")
    );
    assert!(items.iter().any(|i| i["actual_model"] == "claude-opus-5-5-high"));
    let dumped = details.to_string();
    for secret in [
        "PRIVATE-PROMPT-MARKER",
        "PRIVATE-PROJECT-MARKER",
        "PRIVATE-ERROR-MARKER",
        "PRIVATE-NON-UUID-FOLDER",
        "PRIVATE-ANTIGRAVITY-BRAIN",
    ] {
        assert!(!dumped.contains(secret), "{secret}");
    }
    store.shutdown().await.unwrap();
}

/// An observation as plain values, without the time it was read.
fn observed(o: &Observation) -> Value {
    let mut value = serde_json::to_value(o).unwrap();
    value.as_object_mut().unwrap().remove("ingested_at_ms");
    value
}

/// What a scan of one file found, without the stat it records, as plain values.
fn outcome(file: &ParsedFile) -> Value {
    let mut context = serde_json::to_value(&file.checkpoint.context).unwrap();
    context.as_object_mut().unwrap().remove("stat");
    json!({
        "id": file.id,
        "expected": file.expected,
        "offset": file.checkpoint.offset,
        "prefix_len": file.checkpoint.prefix_len,
        "fingerprint": file.checkpoint.fingerprint,
        "context": context,
        "observations": file.observations.iter().map(observed).collect::<Vec<_>>(),
        "counts": serde_json::to_value(&file.counts).unwrap(),
    })
}

fn opened() -> usize {
    OPENED_FOR_TEST.with(std::cell::Cell::get)
}

#[test]
fn a_settled_unchanged_history_is_not_opened_and_any_change_is_read_as_before() {
    for compressed in [false, true] {
        let dir = TestDir::new();
        let root = Root { id: "test".into(), source: "claude_code".into(), path: dir.0.clone() };
        let path = dir.0.join(if compressed { "history.jsonl.zst" } else { "history.jsonl" });
        let save = |bytes: &[u8]| {
            let bytes = if compressed { zstd::stream::encode_all(bytes, 1).unwrap() } else { bytes.to_vec() };
            fs::write(&path, bytes).unwrap();
            // Past the file system's clock tick, so the next write gets a newer time.
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let scan = |checkpoint: Option<&Checkpoint>| {
            let mut remaining = MAX_BYTES;
            read_file(&path, &root, checkpoint, None, &mut remaining).unwrap()
        };
        // The scan as it was before stats: the same checkpoint without one.
        let unstated = |checkpoint: &Checkpoint| {
            let mut plain = checkpoint.clone();
            plain.context.stat = None;
            plain
        };
        let rows = |ids: &[&str]| ids.iter().map(|id| format!("{}\n", claude(id, 10))).collect::<String>();
        let mut bytes = rows(&["aaaa", "bbbb", "cccc"]).into_bytes();
        save(&bytes);

        // A file written just now hasn't settled: nothing is recorded.
        SETTLED_FOR_TEST.with(|s| s.set(None));
        let fresh = scan(None);
        assert_eq!(fresh.observations.len(), 3);
        assert_eq!(fresh.checkpoint.context.stat, None, "a fresh file is always read");

        // Once settled, a scan that finds nothing records the stat (a one-time change).
        SETTLED_FOR_TEST.with(|s| s.set(Some(0)));
        let recorded = scan(Some(&fresh.checkpoint));
        assert!(recorded.checkpoint.context.stat.is_some());
        assert!(recorded.observations.is_empty() && recorded.counts.is_empty());
        assert!(!recorded.unchanged, "the new stat is written once");

        // (a) Unchanged: not opened, and the same outcome as reading it.
        let before = opened();
        let skipped = scan(Some(&recorded.checkpoint));
        assert_eq!(opened(), before, "an unchanged settled file is not opened");
        assert!(skipped.unchanged);
        assert_eq!(skipped.checkpoint.context.stat, recorded.checkpoint.context.stat);
        assert_eq!(outcome(&skipped), outcome(&scan(Some(&unstated(&recorded.checkpoint)))));

        // A different watch tag, parser or a missing stat reads the file as before.
        let before = opened();
        let mut tagged = recorded.checkpoint.clone();
        tagged.context.watch_tag = Some("watch:other".into());
        scan(Some(&tagged));
        let mut older = recorded.checkpoint.clone();
        older.context.parser_version = "native-older".into();
        scan(Some(&older));
        assert_eq!(opened(), before + 2);

        // (b) The same size with other content (inside and past the fingerprinted prefix).
        for (from, to) in [("aaaa", "zzzz"), ("cccc", "yyyy")] {
            let state = scan(Some(&unstated(&recorded.checkpoint)));
            let text = String::from_utf8(bytes.clone()).unwrap().replacen(from, to, 1);
            assert_eq!(text.len(), bytes.len());
            save(text.as_bytes());
            let before = opened();
            let changed = scan(Some(&recorded.checkpoint));
            assert_eq!(opened(), before + 1, "a rewritten file is read");
            assert_eq!(outcome(&changed), outcome(&scan(Some(&unstated(&recorded.checkpoint)))));
            assert_eq!(state.checkpoint.offset, recorded.checkpoint.offset);
            save(&bytes);
        }

        // (c) Appended: read, with the new rows.
        let settled = scan(Some(&unstated(&recorded.checkpoint)));
        assert!(settled.checkpoint.context.stat.is_some());
        bytes.extend_from_slice(rows(&["dddd"]).as_bytes());
        save(&bytes);
        let appended = scan(Some(&settled.checkpoint));
        assert_eq!(appended.observations.len(), 1);
        assert_eq!(appended.observations[0].response_id.as_deref(), Some("dddd"));
        assert_eq!(outcome(&appended), outcome(&scan(Some(&unstated(&settled.checkpoint)))));

        // A trailing fragment is never recorded: the next scan opens the file again.
        let mut partial = bytes.clone();
        partial.extend_from_slice(&rows(&["eeee"]).as_bytes()[..20]);
        save(&partial);
        let fragment = scan(Some(&appended.checkpoint));
        assert_eq!(fragment.counts.deferred, 1);
        assert_eq!(fragment.checkpoint.context.stat, None);
        save(&bytes);

        // (d) Truncated: read from the start again, as before.
        let settled = scan(Some(&appended.checkpoint));
        let short = rows(&["aaaa"]).into_bytes();
        save(&short);
        let truncated = scan(Some(&settled.checkpoint));
        assert_eq!(truncated.checkpoint.offset, short.len() as u64);
        assert_eq!(outcome(&truncated), outcome(&scan(Some(&unstated(&settled.checkpoint)))));

        // (e) Replaced by a new file with the same content: read as before.
        let settled = scan(Some(&truncated.checkpoint));
        fs::remove_file(&path).unwrap();
        save(&short);
        let before = opened();
        let replaced = scan(Some(&settled.checkpoint));
        assert_eq!(opened(), before + 1);
        assert_eq!(outcome(&replaced), outcome(&scan(Some(&unstated(&settled.checkpoint)))));
        SETTLED_FOR_TEST.with(|s| s.set(None));
    }
}

#[test]
fn claude_rows_parse_exactly_as_a_full_parse_does() {
    let good = claude("msg-good", 42).to_string();
    let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
    let mut lines: Vec<Vec<u8>> = vec![
        good.clone().into_bytes(),
        // Malformed or odd JSON.
        b"".to_vec(),
        b"{".to_vec(),
        b"not json".to_vec(),
        b"[]".to_vec(),
        b"null".to_vec(),
        b"\"assistant\"".to_vec(),
        format!("{good} trailing").into_bytes(),
        format!("{good}\n").into_bytes(),
        b"{\"type\":\"assistant\",\"message\":\"text\"}".to_vec(),
        b"{\"type\":\"assistant\",\"message\":null}".to_vec(),
        b"{\"type\":\"assistant\",\"message\":[1,2]}".to_vec(),
        b"{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}".to_vec(),
        // A failure inside the skipped text fails the row, as the full parse does.
        good.replace("PRIVATE-PROMPT-MARKER", "bad \\x escape").into_bytes(),
        good.replace("PRIVATE-PROMPT-MARKER", "lone \\ud800 surrogate").into_bytes(),
        good.replace("PRIVATE-PROMPT-MARKER", "tab\there").into_bytes(),
        good.replace("\"PRIVATE-PROMPT-MARKER\"", "1e400").into_bytes(),
        good.replace("\"PRIVATE-PROMPT-MARKER\"", "-0").into_bytes(),
        good.replace("\"PRIVATE-PROMPT-MARKER\"", "18446744073709551616").into_bytes(),
        good.replace("\"PRIVATE-PROMPT-MARKER\"", &deep).into_bytes(),
        good.replace("\"PRIVATE-PROMPT-MARKER\"", "{\"$serde_json::private::RawValue\":\"[1]\"}").into_bytes(),
        good.replace("\"PRIVATE-PROMPT-MARKER\"", "{\"$serde_json::private::RawValue\":5}").into_bytes(),
        good.replacen(
            "{\"type\":\"assistant\"",
            "{\"$serde_json::private::RawValue\":\"{}\",\"type\":\"assistant\"",
            1,
        )
        .into_bytes(),
        // Duplicate fields: the last one counts, as in a `Value`.
        good.replacen("{\"type\":\"assistant\"", "{\"type\":\"user\",\"type\":\"assistant\"", 1).into_bytes(),
        good.replacen("\"message\":{", "\"message\":{\"id\":\"first-id\",", 1).into_bytes(),
        good.replacen("\"message\":{", "\"message\":\"gone\",\"message\":{", 1).into_bytes(),
        // Unusual shapes of the read fields.
        good.replace("\"output_tokens\":42", "\"output_tokens\":-1").into_bytes(),
        good.replace("\"output_tokens\":42", "\"output_tokens\":4.5").into_bytes(),
        good.replace("\"requestId\":\"request-one\"", "\"requestId\":7").into_bytes(),
        good.replace("\"type\":\"assistant\"", "\"type\":\"assistant\",\"costUSD\":0.25").into_bytes(),
    ];
    let mut invalid_utf8 = good.clone().into_bytes();
    let at = good.find("PRIVATE").unwrap();
    invalid_utf8[at] = 0xff;
    lines.push(invalid_utf8);
    let deeper = format!("{}1{}", "[".repeat(120), "]".repeat(120));
    lines.push(good.replace("\"PRIVATE-PROMPT-MARKER\"", &deeper).into_bytes());
    for line in &lines {
        let full = serde_json::from_slice::<Value>(line);
        let fast = parse_line("claude_code", line);
        assert_eq!(fast.is_ok(), full.is_ok(), "{}", String::from_utf8_lossy(line));
        let (Ok(fast), Ok(full)) = (fast, full) else { continue };
        let parsed = |v: &Value| {
            parse_record("claude_code", v, &mut Context::default())
                .map(|o| o.as_ref().map(observed))
                .map_err(|e| e.to_string())
        };
        assert_eq!(parsed(&fast), parsed(&full), "{}", String::from_utf8_lossy(line));
    }
    // Other sources keep the full parse.
    assert_eq!(parse_line("codex", good.as_bytes()).unwrap(), serde_json::from_str::<Value>(&good).unwrap());
}

#[tokio::test]
async fn malformed_and_settled_histories_count_alike_through_a_scan() {
    let dir = TestDir::new();
    let logs = dir.0.join("logs");
    fs::create_dir(&logs).unwrap();
    let rows = [
        claude("first", 10).to_string(),
        "{not json".to_string(),
        claude("second", 20).to_string().replace("PRIVATE-PROMPT-MARKER", "bad \\x escape"),
        "[1,2,3]".to_string(),
        claude("third", 30).to_string(),
    ];
    for name in ["a.jsonl", "b.jsonl"] {
        fs::write(logs.join(name), rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
    }
    let store = dir.store();
    configure(&store, "claude_code", logs.to_str().unwrap(), true).await.unwrap();
    let report = scan(&store, Some("claude_code".into())).await.unwrap();
    let counts = &report["scans"][0]["report"]["counts"];
    assert_eq!(counts["imported"], json!(2), "{report}");
    assert_eq!(counts["failed"], json!(4), "{report}");
    assert_eq!(counts["skipped"], json!(2), "{report}");
    assert_eq!(count(&store).await, 2);
    // Idle rescans change nothing, in one commit.
    for _ in 0..2 {
        let report = scan(&store, Some("claude_code".into())).await.unwrap();
        let counts = &report["scans"][0]["report"]["counts"];
        assert_eq!(counts["imported"], json!(0), "{report}");
        assert_eq!(counts["failed"], json!(0), "{report}");
    }
    assert_eq!(count(&store).await, 2);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn codex_archive_is_opt_in_and_counts_only_new_responses_after_a_move() {
    let dir = TestDir::new();
    let (active, archive) = (dir.0.join("sessions"), dir.0.join("archived_sessions"));
    for root in [&active, &archive] {
        fs::create_dir(root).unwrap();
    }
    let store = dir.store();
    let status = status(&store).await.unwrap();
    let candidates: Vec<_> =
        status["candidates"].as_array().unwrap().iter().filter(|v| v["source"] == "codex").collect();
    assert_eq!(candidates.len(), 2);
    for (candidate, kind) in candidates.iter().zip(["sessions", "archived_sessions"]) {
        assert_eq!(candidate["kind"], kind);
        assert_eq!(candidate["scanned"], false);
        if let Some(path) = candidate["root"].as_str() {
            assert!(Path::new(path).ends_with(kind));
        }
    }
    let file = active.join("rollout.jsonl");
    write_rows(&file, &[meta("openai"), context(), modern()]);
    configure(&store, "codex", active.to_str().unwrap(), true).await.unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 1);
    let mut second = modern();
    second["payload"]["response_id"] = "resp-two".into();
    writeln!(fs::OpenOptions::new().append(true).open(&file).unwrap(), "{second}").unwrap();
    fs::rename(&file, archive.join("rollout.jsonl")).unwrap();
    scan(&store, None).await.unwrap();
    assert_eq!(count(&store).await, 1);
    configure(&store, "codex", archive.to_str().unwrap(), true).await.unwrap();
    for _ in 0..2 {
        scan(&store, None).await.unwrap();
        assert_eq!(count(&store).await, 2);
    }
}
