use super::*;
use serde_json::json;

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("fusebox-t3-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        // Canonicalize so macOS /var -> /private/var satisfies no-symlink checks.
        Self(fs::canonicalize(&dir).unwrap_or(dir))
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_t3_db(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE orchestration_v2_projection_runs (
            run_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            provider TEXT NOT NULL,
            provider_thread_id TEXT,
            status TEXT NOT NULL,
            requested_at TEXT NOT NULL,
            completed_at TEXT,
            payload_json TEXT NOT NULL,
            provider_instance_id TEXT
         );
         CREATE TABLE orchestration_v2_projection_run_attempts (
            attempt_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT NOT NULL,
            attempt_ordinal INTEGER NOT NULL,
            root_node_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            provider_thread_id TEXT NOT NULL,
            provider_turn_id TEXT,
            status TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            provider_instance_id TEXT
         );
         CREATE TABLE orchestration_v2_projection_provider_turns (
            provider_turn_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            provider_thread_id TEXT NOT NULL,
            node_id TEXT NOT NULL,
            run_attempt_id TEXT,
            ordinal INTEGER NOT NULL,
            status TEXT NOT NULL,
            started_at TEXT,
            completed_at TEXT,
            payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_turn_items (
            turn_item_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT,
            node_id TEXT,
            provider_thread_id TEXT,
            provider_turn_id TEXT,
            parent_item_id TEXT,
            ordinal INTEGER NOT NULL,
            type TEXT NOT NULL,
            status TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            inline_work_output TEXT
         );",
    )
    .unwrap();
    conn
}

fn iso(ms: i64) -> String {
    format_ms_rfc3339(ms)
}

#[allow(clippy::too_many_arguments)]
fn insert_run_and_turn(
    conn: &Connection,
    run_id: &str,
    thread_id: &str,
    provider: &str,
    status: &str,
    started_ms: i64,
    completed_ms: Option<i64>,
    model: Option<&str>,
    sel_model: &str,
    usage: Option<Value>,
) -> String {
    let attempt_id = format!("attempt:{run_id}");
    let turn_id = format!("provider-turn:provider:{provider}:native-turn:{run_id}");
    let run_payload = json!({
        "id": run_id,
        "threadId": thread_id,
        "modelSelection": {"instanceId": provider, "model": sel_model},
        "startedAt": iso(started_ms),
        "completedAt": completed_ms.map(iso),
        "prompt": "SECRET PROMPT THAT MUST NEVER LEAVE",
    });
    conn.execute(
        "INSERT INTO orchestration_v2_projection_runs \
         (run_id,thread_id,ordinal,provider,status,requested_at,completed_at,payload_json,provider_instance_id) \
         VALUES (?1,?2,1,?3,?4,?5,?6,?7,?3)",
        params![run_id, thread_id, provider, status, iso(started_ms), completed_ms.map(iso), run_payload.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_run_attempts \
         (attempt_id,thread_id,run_id,attempt_ordinal,root_node_id,provider,provider_thread_id,provider_turn_id,status,payload_json,provider_instance_id) \
         VALUES (?1,?2,?3,1,'root',?4,'pt',?5,?6,'{}',?4)",
        params![attempt_id, thread_id, run_id, provider, turn_id, status],
    )
    .unwrap();
    let mut turn_payload = json!({"id": turn_id, "status": status, "startedAt": iso(started_ms)});
    if let Some(m) = model {
        turn_payload["model"] = json!(m);
    }
    if let Some(u) = usage {
        turn_payload["turnTokenUsage"] = u;
    }
    conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_turns \
         (provider_turn_id,thread_id,provider_thread_id,node_id,run_attempt_id,ordinal,status,started_at,completed_at,payload_json) \
         VALUES (?1,?2,'pt','root',?3,1,?4,?5,?6,?7)",
        params![
            turn_id,
            thread_id,
            attempt_id,
            status,
            iso(started_ms),
            completed_ms.map(iso),
            turn_payload.to_string()
        ],
    )
    .unwrap();
    turn_id
}

fn insert_item(
    conn: &Connection,
    id: &str,
    thread_id: &str,
    turn_id: &str,
    kind: &str,
    parent: Option<&str>,
    span: (i64, i64),
) {
    let (start_ms, end_ms) = span;
    let payload = json!({"startedAt": iso(start_ms), "completedAt": iso(end_ms), "text": "PRIVATE TEXT"});
    conn.execute(
        "INSERT INTO orchestration_v2_projection_turn_items \
         (turn_item_id,thread_id,provider_turn_id,parent_item_id,ordinal,type,status,updated_at,payload_json) \
         VALUES (?1,?2,?3,?4,1,?5,'completed',?6,?7)",
        params![id, thread_id, turn_id, parent, kind, iso(end_ms), payload.to_string()],
    )
    .unwrap();
}

#[test]
fn parses_active_runs_completed_turns_inclusive_tokens_and_timings() {
    let tmp = TempDir::new();
    let db_path = tmp.0.join("statev2.sqlite");
    let t3 = create_t3_db(&db_path);
    let local = Connection::open_in_memory().unwrap();
    let now = Utc::now().timestamp_millis();

    // 1. An active Antigravity run right now.
    insert_run_and_turn(
        &t3,
        "r-active",
        "thread-secret-a",
        "antigravity",
        "running",
        now - 4_000,
        None,
        None,
        "gemini-4-neon",
        None,
    );

    // 2. A completed multi-step Antigravity turn (inclusive inputTokens = 2501 uncached + 100529 cached).
    let start = now - 20_000;
    let end = now - 3_000;
    let turn_id = insert_run_and_turn(
        &t3,
        "r-done",
        "thread-secret-b",
        "antigravity",
        "completed",
        start,
        Some(end),
        Some("gemini-4-neon-xhigh"),
        "gemini-4-neon",
        Some(json!({
            "usageScope": "main_agent",
            "inputTokens": 103030,
            "cachedInputTokens": 100529,
            "cacheCreationTokens": 0,
            "outputTokens": 1186,
            "reasoningTokens": 751,
            "hasSubagents": false,
            "usageStatus": "complete",
            "models": ["gemini-4-neon-xhigh"]
        })),
    );
    // Reasoning (4s), tool wait (2s), reasoning+assistant overlapping/adjacent (6s) => 10s generation, TTFT 2s.
    insert_item(&t3, "i1", "thread-secret-b", &turn_id, "reasoning", None, (start + 2_000, start + 6_000));
    insert_item(&t3, "i2", "thread-secret-b", &turn_id, "command_execution", None, (start + 6_000, start + 8_000));
    insert_item(&t3, "i3", "thread-secret-b", &turn_id, "reasoning", None, (start + 8_000, start + 12_000));
    insert_item(&t3, "i4", "thread-secret-b", &turn_id, "assistant_message", None, (start + 11_000, start + 14_000));
    // Subagent child item must not affect parent timing.
    insert_item(
        &t3,
        "i5",
        "thread-secret-b",
        &turn_id,
        "assistant_message",
        Some("sub"),
        (start + 14_000, start + 16_000),
    );

    // 3. A Claude turn that must be filtered out when watching only Antigravity.
    insert_run_and_turn(
        &t3,
        "r-claude",
        "thread-claude",
        "claudeAgent",
        "completed",
        now - 10_000,
        Some(now - 5_000),
        Some("claude-opus-5-5"),
        "claude-opus-5-5",
        Some(
            json!({"inputTokens": 500, "cachedInputTokens": 400, "cacheCreationTokens": 0, "outputTokens": 50, "usageStatus": "complete"}),
        ),
    );

    // 4. A failed turn with no model on the turn payload (falls back to run's modelSelection).
    insert_run_and_turn(
        &t3,
        "r-fail",
        "thread-fail",
        "antigravity",
        "failed",
        now - 15_000,
        Some(now - 14_000),
        None,
        "gemini-4-neon",
        Some(json!({"usageStatus": "unavailable"})),
    );

    let providers = parse_providers(&["antigravity".into()]).unwrap();
    let mut reader = T3Reader::new(db_path, providers, false, 3).unwrap();
    // Without an antigravity native root covered, persistent usage is enabled automatically.
    let outcome = reader.poll(&local, &HashSet::new(), false).unwrap();
    T3Reader::record_seen(&local, &outcome.seen_updates).unwrap();

    let report = outcome.report.expect("live report");
    assert!(report.valid());
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains("SECRET PROMPT"), "prompts must never cross boundary");
    assert!(!serialized.contains("PRIVATE TEXT"), "turn items must never cross boundary");
    assert!(!serialized.contains("thread-secret"), "raw thread IDs must be hashed");

    assert_eq!(report.active.len(), 1);
    assert_eq!(report.active[0].provider, "antigravity");
    assert_eq!(report.active[0].model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(report.turns.len(), 2, "failed + completed Antigravity turns; Claude filtered out");

    let failed = &report.turns[0];
    assert_eq!(failed.status, 502);
    assert_eq!(failed.model, "gemini-4-neon");
    assert_eq!(failed.completeness, "missing");
    assert_eq!(failed.stream_ms, None);

    let done = &report.turns[1];
    assert_eq!(done.status, 200);
    assert_eq!(done.model, "gemini-4-neon-xhigh");
    assert_eq!(done.latency_ms, 17_000);
    assert_eq!(done.ttft_ms, Some(2_000));
    assert_eq!(done.stream_ms, Some(10_000), "4s + merged(8..12, 11..14 = 6s) = 10s, tool wait excluded");
    assert_eq!(done.tokens.input, Some(2501), "uncached = 103030 - 100529");
    assert_eq!(done.tokens.cache_read, Some(100529));
    assert_eq!(done.tokens.cache_write, Some(0));
    assert_eq!(done.tokens.output, Some(1186));
    assert_eq!(done.tokens.reasoning, Some(751));
    assert_eq!(done.completeness, "complete");

    // Persistent usage: only the turn with token counts becomes an Observation (not the unavailable failure).
    assert_eq!(outcome.observations.len(), 1);
    assert_eq!(outcome.observations[0].source, "t3_code");
    assert_eq!(outcome.observations[0].provider, "antigravity");
    assert_eq!(outcome.observations[0].tokens.input, Some(2501));

    // Distinct active/ongoing sessions include active thread + completed/failed threads.
    assert_eq!(report.sessions.len(), 1);
    assert_eq!(report.sessions[0].provider, "antigravity");
    assert_eq!(report.sessions[0].sessions_5m, 3);
    assert_eq!(report.sessions[0].ongoing_30m, 3);

    // Polling again without changes emits nothing and never duplicates turns.
    let second = reader.poll(&local, &HashSet::new(), false).unwrap();
    assert!(second.report.is_none());
    assert!(second.observations.is_empty());
}

#[test]
fn skips_persistent_usage_when_native_root_covers_provider_unless_forced() {
    let tmp = TempDir::new();
    let db_path = tmp.0.join("statev2.sqlite");
    let t3 = create_t3_db(&db_path);
    let local = Connection::open_in_memory().unwrap();
    let now = Utc::now().timestamp_millis();

    insert_run_and_turn(
        &t3,
        "r-1",
        "thread-1",
        "antigravity",
        "completed",
        now - 10_000,
        Some(now - 2_000),
        Some("gemini-4-neon-xhigh"),
        "gemini-4-neon",
        Some(json!({
            "inputTokens": 1000,
            "cachedInputTokens": 800,
            "cacheCreationTokens": 0,
            "outputTokens": 100,
            "reasoningTokens": 40,
            "hasSubagents": false,
            "usageStatus": "complete"
        })),
    );

    let covered: HashSet<String> = ["antigravity".to_string()].into_iter().collect();
    let mut reader =
        T3Reader::new(db_path.clone(), parse_providers(&["antigravity".into()]).unwrap(), false, 3).unwrap();
    let outcome = reader.poll(&local, &covered, false).unwrap();
    T3Reader::record_seen(&local, &outcome.seen_updates).unwrap();
    assert_eq!(outcome.report.unwrap().turns.len(), 1, "live turn is still emitted");
    assert!(outcome.observations.is_empty(), "native antigravity root already supplies Usage page");

    // Forcing --t3-usage emits the persistent observation without duplicating the live turn.
    let mut forced = T3Reader::new(db_path, parse_providers(&["antigravity".into()]).unwrap(), true, 3).unwrap();
    let forced_out = forced.poll(&local, &covered, true).unwrap();
    assert!(forced_out.report.unwrap().turns.is_empty(), "live turn already recorded");
    assert_eq!(forced_out.observations.len(), 1, "forced --t3-usage emits persistent observation");
}

#[test]
fn catches_out_of_order_turn_completion_and_subagent_guards() {
    let tmp = TempDir::new();
    let db_path = tmp.0.join("statev2.sqlite");
    let t3 = create_t3_db(&db_path);
    let local = Connection::open_in_memory().unwrap();
    let now = Utc::now().timestamp_millis();

    // Turn A starts first and stays running while Turn B starts and finishes.
    let turn_a = insert_run_and_turn(
        &t3,
        "r-a",
        "thread-a",
        "antigravity",
        "running",
        now - 30_000,
        None,
        None,
        "gemini-4-neon",
        None,
    );
    insert_run_and_turn(
        &t3,
        "r-b",
        "thread-b",
        "antigravity",
        "completed",
        now - 10_000,
        Some(now - 5_000),
        Some("gemini-4-neon-xhigh"),
        "gemini-4-neon",
        Some(json!({
            "inputTokens": 500,
            "cachedInputTokens": 0,
            "cacheCreationTokens": 0,
            "outputTokens": 200,
            "hasSubagents": true,
            "usageStatus": "complete"
        })),
    );
    let mut reader =
        T3Reader::new(db_path.clone(), parse_providers(&["antigravity".into()]).unwrap(), true, 3).unwrap();
    let first = reader.poll(&local, &HashSet::new(), false).unwrap();
    T3Reader::record_seen(&local, &first.seen_updates).unwrap();
    let report1 = first.report.unwrap();
    assert_eq!(report1.active.len(), 1);
    assert_eq!(report1.turns.len(), 1);
    assert_eq!(report1.turns[0].completeness, "partial", "hasSubagents marks main_agent usage partial");
    assert_eq!(report1.turns[0].stream_ms, None, "hasSubagents suppresses output speed timing");

    // Now Turn A finishes (even with an earlier rowid and timestamp near Turn B).
    let done_a = now - 1_000;
    let payload_a = json!({
        "model": "gemini-4-neon-xhigh",
        "turnTokenUsage": {
            "inputTokens": 600,
            "cachedInputTokens": 100,
            "cacheCreationTokens": 0,
            "outputTokens": 300,
            "hasSubagents": false,
            "usageStatus": "complete"
        }
    });
    t3.execute(
        "UPDATE orchestration_v2_projection_runs SET status='completed', completed_at=?2 WHERE run_id='r-a'",
        params!["r-a", iso(done_a)],
    )
    .unwrap();
    t3.execute(
        "UPDATE orchestration_v2_projection_provider_turns SET status='completed', completed_at=?2, payload_json=?3 WHERE provider_turn_id=?1",
        params![turn_a, iso(done_a), payload_a.to_string()],
    )
    .unwrap();

    // Force poll (in tests file mtime resolution can be within the same tick).
    let second = reader.poll(&local, &HashSet::new(), true).unwrap();
    let report2 = second.report.unwrap();
    assert_eq!(report2.active.len(), 0, "no longer active");
    assert_eq!(report2.turns.len(), 1, "Turn A caught immediately via tracked thread");
    assert_eq!(report2.turns[0].tokens.input, Some(500));
    assert_eq!(report2.turns[0].tokens.output, Some(300));
}

#[test]
fn validates_provider_normalization_and_bounds() {
    assert_eq!(normalize_provider("antigravity"), Some("antigravity"));
    assert_eq!(normalize_provider("claudeAgent"), Some("claude"));
    assert_eq!(normalize_provider("codex_27ab8965-8235"), Some("codex"));
    assert_eq!(normalize_provider("muse"), Some("meta"));
    assert_eq!(normalize_provider("unknown"), None);
    assert!(parse_providers(&["antigravity,claude".into()]).unwrap().len() == 2);
    assert!(parse_providers(&["bogus".into()]).is_err());

    let bad = LiveReport {
        source: LiveSource::T3Code,
        reported_at_ms: 100, // before EARLIEST_MS
        active: vec![],
        sessions: vec![],
        turns: vec![],
    };
    assert!(!bad.valid());
}

#[test]
fn separates_active_runs_sessions_and_turns_by_antigravity_instance_id() {
    let tmp = TempDir::new();
    let db_path = tmp.0.join("statev2.sqlite");
    let t3 = create_t3_db(&db_path);
    let local = Connection::open_in_memory().unwrap();
    let now = Utc::now().timestamp_millis();

    insert_run_and_turn(&t3, "r1", "t-a1", "antigravity", "running", now - 3_000, None, None, "gemini-4-neon", None);
    insert_run_and_turn(
        &t3,
        "r2",
        "t-a2",
        "antigravity_work",
        "running",
        now - 2_000,
        None,
        None,
        "gemini-4-carbon",
        None,
    );
    insert_run_and_turn(
        &t3,
        "r3",
        "t-a2-done",
        "antigravity_work",
        "completed",
        now - 10_000,
        Some(now - 1_000),
        Some("gemini-4-carbon-high"),
        "gemini-4-carbon",
        Some(
            json!({"inputTokens": 400, "cachedInputTokens": 100, "cacheCreationTokens": 0, "outputTokens": 50, "usageStatus": "complete"}),
        ),
    );

    let mut reader = T3Reader::new(db_path, parse_providers(&["antigravity".into()]).unwrap(), false, 3).unwrap();
    let out = reader.poll(&local, &HashSet::new(), true).unwrap();
    let report = out.report.expect("report");
    assert!(report.valid());
    assert_eq!(report.active.len(), 2);
    assert_eq!(report.active[0].account_key.as_deref(), Some("antigravity"));
    assert_eq!(report.active[1].account_key.as_deref(), Some("antigravity_work"));
    assert_eq!(report.sessions.len(), 2);
    assert_eq!(report.sessions[0].account_key.as_deref(), Some("antigravity"));
    assert_eq!(report.sessions[0].sessions_5m, 1);
    assert_eq!(report.sessions[1].account_key.as_deref(), Some("antigravity_work"));
    assert_eq!(report.sessions[1].sessions_5m, 2);
    assert_eq!(report.turns.len(), 1);
    assert_eq!(report.turns[0].account_key.as_deref(), Some("antigravity_work"));
    assert_eq!(out.observations[0].account_id.as_deref(), Some("watch:antigravity_work"));
}

#[test]
fn discovers_t3_antigravity_instances_and_reads_agy_email() {
    let tmp = TempDir::new();
    let t3_dir = tmp.0.join("userdata");
    fs::create_dir_all(&t3_dir).unwrap();
    fs::write(
        t3_dir.join("settings.json"),
        json!({
            "providerInstances": {
                "antigravity_beta": {"driver": "antigravity", "displayName": "Beta Account", "enabled": true},
                "antigravity": {"driver": "antigravity", "displayName": "Antigravity", "enabled": true},
                "antigravity_disabled": {"driver": "antigravity", "displayName": "Off", "enabled": false},
                "codex": {"driver": "codex", "enabled": true}
            }
        })
        .to_string(),
    )
    .unwrap();
    let found = discover_antigravity_instances(&t3_dir);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].instance_id, "antigravity", "default instance comes first");
    assert_eq!(found[0].display_name, None, "generic 'Antigravity' displayName omitted");
    assert_eq!(found[0].profile_dir, t3_dir.join("providers/antigravity").join(&found[0].hash));
    assert_eq!(found[0].acp_dir, found[0].profile_dir.join("antigravity-acp"));
    assert_eq!(found[1].instance_id, "antigravity_beta");
    assert_eq!(found[1].display_name.as_deref(), Some("Beta Account"));
    let hashes = t3_instance_hash_map(&t3_dir);
    assert_eq!(hashes.get(&found[0].hash).map(String::as_str), Some("antigravity"));
    assert_eq!(hashes.get(&found[1].hash).map(String::as_str), Some("antigravity_beta"));

    let home = tmp.0.join("usage-home");
    fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
    fs::write(
        home.join(".gemini/antigravity-cli/cli.log"),
        "I1204 17:01:45.123 1 server_oauth.go:221] applyAuthResult: email=first@example.com, authMethod=consumer\n\
         I1204 17:01:45.456 1 server_oauth.go:226] OAuth: authenticated successfully as latest@example.com\n",
    )
    .unwrap();
    assert_eq!(read_agy_email(&home).as_deref(), Some("latest@example.com"));
    assert_eq!(
        read_agy_email_file(&home.join(".gemini/antigravity-cli/cli.log")).as_deref(),
        Some("latest@example.com")
    );
    #[cfg(unix)]
    {
        let link = tmp.0.join("linked.log");
        std::os::unix::fs::symlink(home.join(".gemini/antigravity-cli/cli.log"), &link).unwrap();
        assert_eq!(read_agy_email_file(&link), None);
    }
}

#[test]
fn clips_long_display_names_and_reads_real_agy_log_directory() {
    let tmp = TempDir::new();
    let t3_dir = tmp.0.join("userdata");
    fs::create_dir_all(&t3_dir).unwrap();
    let long_name = "A".repeat(220);
    fs::write(
        t3_dir.join("settings.json"),
        json!({
            "providerInstances": {
                "antigravity_long": {"driver": "antigravity", "displayName": long_name, "enabled": true}
            }
        })
        .to_string(),
    )
    .unwrap();
    let found = discover_antigravity_instances(&t3_dir);
    assert_eq!(found.len(), 1);
    let label = found[0].display_name.as_deref().expect("clipped label present");
    assert!(label.len() <= MAX_ACCOUNT_LABEL);
    assert!(valid_account_label(label));

    // Real agy puts rotated files in log/cli-*.log and points cli.log -> log/cli-*.log.
    let home = tmp.0.join("usage-home");
    let log_dir = home.join(".gemini/antigravity-cli/log");
    fs::create_dir_all(&log_dir).unwrap();
    fs::write(
        log_dir.join("cli-20261204_100000.log"),
        "I1204 10:00:00.000 1 server_oauth.go:226] OAuth: authenticated successfully as older@example.com\n",
    )
    .unwrap();
    fs::write(
        log_dir.join("cli-20261204_170000.log"),
        "I1204 17:00:00.000 1 server_oauth.go:226] OAuth: authenticated successfully as newer@example.com\n",
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(log_dir.join("cli-20261204_170000.log"), home.join(".gemini/antigravity-cli/cli.log"))
        .unwrap();
    assert_eq!(read_agy_email(&home).as_deref(), Some("newer@example.com"));
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_for_t3_dir_settings_logs_and_sqlite_sidecars() {
    let tmp = TempDir::new();
    let outside = tmp.0.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let outside_settings = outside.join("settings.json");
    fs::write(
        &outside_settings,
        json!({"providerInstances": {"antigravity": {"driver": "antigravity", "enabled": true}}}).to_string(),
    )
    .unwrap();

    // Symlinked t3_dir is rejected.
    let link_dir = tmp.0.join("link-userdata");
    std::os::unix::fs::symlink(&outside, &link_dir).unwrap();
    assert!(validate_no_symlink_dir(&link_dir).is_err());
    assert!(discover_antigravity_instances(&link_dir).is_empty());

    // Symlinked settings.json inside a real t3_dir is rejected.
    let real_dir = tmp.0.join("real-userdata");
    fs::create_dir_all(&real_dir).unwrap();
    std::os::unix::fs::symlink(&outside_settings, real_dir.join("settings.json")).unwrap();
    assert!(discover_antigravity_instances(&real_dir).is_empty());

    // Symlinked cli.log pointing outside usage-home is ignored (does not spoof email).
    let outside_log = outside.join("spoof.log");
    fs::write(
        &outside_log,
        "I1204 17:00:00.000 1 server_oauth.go:226] OAuth: authenticated successfully as spoof@evil.example\n",
    )
    .unwrap();
    let home = tmp.0.join("usage-home");
    fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
    std::os::unix::fs::symlink(&outside_log, home.join(".gemini/antigravity-cli/cli.log")).unwrap();
    assert_eq!(read_agy_email(&home), None);

    // Symlinked SQLite -wal sidecar is rejected before opening SQLite.
    let db = real_dir.join("statev2.sqlite");
    drop(create_t3_db(&db));
    let fake_wal = outside.join("fake.wal");
    fs::write(&fake_wal, b"").unwrap();
    std::os::unix::fs::symlink(&fake_wal, format!("{}-wal", db.display())).unwrap();
    let providers: BTreeSet<String> = ["antigravity".to_string()].into_iter().collect();
    let mut reader = T3Reader::new(db, providers, false, 3).unwrap();
    let local = Connection::open_in_memory().unwrap();
    assert!(reader.poll(&local, &HashSet::new(), true).is_err());
}

#[test]
fn canonical_session_dedup_heartbeat_while_sessions_exist_and_per_instance_coverage() {
    let now = Utc::now().timestamp_millis();
    // Canonical session keys: None and Some("antigravity") collide and must be rejected.
    let dup_sessions = LiveReport {
        source: LiveSource::T3Code,
        reported_at_ms: now,
        active: vec![],
        sessions: vec![
            LiveProviderSessions { provider: "antigravity".into(), account_key: None, sessions_5m: 1, ongoing_30m: 1 },
            LiveProviderSessions {
                provider: "antigravity".into(),
                account_key: Some("antigravity".into()),
                sessions_5m: 2,
                ongoing_30m: 2,
            },
        ],
        turns: vec![],
    };
    assert!(!dup_sessions.valid());

    // Per-instance native coverage: covering "antigravity:antigravity" leaves "antigravity_work" enabled,
    // and heartbeat keeps firing while recent sessions exist even after active runs finish.
    let tmp = TempDir::new();
    let db = tmp.0.join("statev2.sqlite");
    let conn = create_t3_db(&db);
    insert_run_and_turn(
        &conn,
        "r-def",
        "t-def",
        "antigravity",
        "completed",
        now - 10_000,
        Some(now - 5_000),
        Some("gemini-4-neon"),
        "gemini-4-neon",
        Some(json!({"inputTokens": 100, "outputTokens": 50})),
    );
    insert_run_and_turn(
        &conn,
        "r-work",
        "t-work",
        "antigravity_work",
        "completed",
        now - 9_000,
        Some(now - 4_000),
        Some("gemini-4-neon"),
        "gemini-4-neon",
        Some(json!({"inputTokens": 200, "outputTokens": 80})),
    );
    drop(conn);

    let local = Connection::open_in_memory().unwrap();
    let providers: BTreeSet<String> = ["antigravity".to_string()].into_iter().collect();
    let mut reader = T3Reader::new(db, providers, false, 3).unwrap();
    let covered: HashSet<String> = ["antigravity:antigravity".to_string()].into_iter().collect();
    let first = reader.poll(&local, &covered, true).unwrap();
    assert_eq!(first.observations.len(), 1, "only uncovered antigravity_work emits t3_code usage");
    assert_eq!(first.observations[0].account_id.as_deref(), Some("watch:antigravity_work"));
    assert!(first.report.as_ref().is_some_and(|r| r.active.is_empty() && !r.sessions.is_empty()));
    T3Reader::record_seen(&local, &first.seen_updates).unwrap();

    // Simulate >20s passing with unchanged DB file: heartbeat must still fire because sessions are non-empty.
    reader.last_report_at = Some(Instant::now() - Duration::from_secs(25));
    let hb = reader.poll(&local, &covered, false).unwrap();
    assert!(hb.report.is_some(), "heartbeat must keep recent 5m/30m session counts alive");
}
