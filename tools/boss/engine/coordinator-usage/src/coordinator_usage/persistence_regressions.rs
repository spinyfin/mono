use super::tests::setup_projects_dir;
use super::*;
use std::io::Write;

fn append(path: &Path, id: &str, timestamp: &str, tokens: i64) {
    let value = serde_json::json!({"type":"assistant", "timestamp":timestamp,
        "message":{"id":id,"model":"claude-opus-4-6","usage":{"input_tokens":tokens,
        "output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}});
    writeln!(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap(),
        "{value}"
    )
    .unwrap();
}

#[tokio::test]
async fn missing_subagent_then_restart_and_same_and_later_hour_appends() {
    missing_subagent_appends(true).await;
}

#[tokio::test]
async fn missing_subagent_same_recorder_and_later_hour_appends() {
    missing_subagent_appends(false).await;
}

async fn missing_subagent_appends(restart: bool) {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = tempfile::TempDir::new().unwrap();
    let (working, config, projects) = setup_projects_dir(&dir);
    let parent = projects.join("session.jsonl");
    let subdir = projects.join("session/subagents");
    std::fs::create_dir_all(&subdir).unwrap();
    let sub = subdir.join("agent.jsonl");
    append(&parent, "parent", "2026-11-25T10:05:00Z", 100);
    append(&sub, "subagent", "2026-11-25T10:06:00Z", 700);
    let context = CoordinatorUsageContext::builder()
        .working_directory(working)
        .claude_config_dir(config)
        .now_epoch_s(1795608000)
        .build();
    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    recorder.sync(&db, &context).await.unwrap();
    std::fs::remove_file(&sub).unwrap();
    recorder.sync(&db, &context).await.unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 800);
    assert!(records.iter().all(|r| r.usage_unavailable.is_some()));
    let recorder = if restart {
        CoordinatorUsageRecorder::for_claude_transcripts()
    } else {
        recorder
    };
    append(&parent, "new-same-hour", "2026-11-25T10:30:00Z", 200);
    recorder.sync(&db, &context).await.unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 1000);
    assert!(records.iter().all(|r| r.usage_unavailable.is_some()));
    append(&parent, "new-later-hour", "2026-11-25T11:05:00Z", 300);
    recorder.sync(&db, &context).await.unwrap();
    recorder.sync(&db, &context).await.unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 1300);
    // Only the hour containing the missing subagent carries the gap; the
    // later hour whose capture is complete has no gap.
    assert!(records[0].usage_unavailable.is_some());
    assert_eq!(records[1].usage_unavailable, None);
}

#[tokio::test]
async fn user_only_fallback_retires_when_usage_arrives() {
    for later_hour in [false, true] {
        let (_db_dir, db) = boss_work_db::test_support::open_db();
        let dir = tempfile::TempDir::new().unwrap();
        let (working, config, projects) = setup_projects_dir(&dir);
        let parent = projects.join("session.jsonl");
        std::fs::write(&parent, "{\"type\":\"user\"}\n").unwrap();
        let context = CoordinatorUsageContext::builder()
            .working_directory(working)
            .claude_config_dir(config)
            .now_epoch_s(1795608000)
            .build();
        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        recorder.sync(&db, &context).await.unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, None);
        let ts = system_time_epoch_s(std::fs::metadata(&parent).unwrap().modified().unwrap()).unwrap();
        let ts = ts + if later_hour { HOUR_SECS } else { 0 };
        let timestamp = chrono::DateTime::from_timestamp(ts, 0).unwrap().to_rfc3339();
        append(&parent, "first-usage", &timestamp, 100);
        recorder.sync(&db, &context).await.unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, Some(100));
        assert_eq!(records[0].usage_unavailable, None);
    }
}

#[tokio::test]
async fn recreated_spawn_placeholder_retires_without_transcript_append() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = tempfile::TempDir::new().unwrap();
    let (working, config, projects) = setup_projects_dir(&dir);
    let parent = projects.join("session.jsonl");
    append(&parent, "first", "2026-11-25T10:05:00Z", 100);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let context = CoordinatorUsageContext::builder()
        .working_directory(working)
        .claude_config_dir(config)
        .live_record(super::tests::live_record("recover-token", "opus", now - 60))
        .now_epoch_s(now)
        .build();
    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    recorder.sync(&db, &context).await.unwrap();
    let hidden = projects.with_extension("hidden");
    std::fs::rename(&projects, &hidden).unwrap();
    recorder.sync(&db, &context).await.unwrap();
    assert_eq!(db.cost_records_for_window(0, i64::MAX).unwrap().len(), 2);
    std::fs::rename(&hidden, &projects).unwrap();
    recorder.sync(&db, &context).await.unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].input_tokens, Some(100));
    assert_eq!(records[0].usage_unavailable, None);
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_parent_then_readable_again_keeps_counts_and_clears_gap() {
    use std::os::unix::fs::PermissionsExt;

    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = tempfile::TempDir::new().unwrap();
    let (working, config, projects) = setup_projects_dir(&dir);
    let parent = projects.join("sess-transient.jsonl");
    append(&parent, "m1", "2026-11-25T10:05:00Z", 150);
    let context = CoordinatorUsageContext::builder()
        .working_directory(working)
        .claude_config_dir(config)
        .now_epoch_s(1795608000)
        .build();
    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    recorder.sync(&db, &context).await.unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].input_tokens, Some(150));
    assert_eq!(records[0].usage_unavailable, None);

    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&parent).is_ok() {
        return; // running with privileges that ignore file modes
    }
    recorder.sync(&db, &context).await.unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].input_tokens, Some(150));
    assert!(
        records[0]
            .usage_unavailable
            .as_deref()
            .is_some_and(|r| r.contains("unreadable"))
    );

    // Once readable again, the transient gap clears and counts are kept.
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o600)).unwrap();
    recorder.sync(&db, &context).await.unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].input_tokens, Some(150));
    assert_eq!(records[0].usage_unavailable, None);
}

#[tokio::test]
async fn handoff_preserves_outgoing_session_launched_model_and_spawn_token() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = tempfile::TempDir::new().unwrap();
    let (working, config, projects) = setup_projects_dir(&dir);
    let outgoing = projects.join("sess-old.jsonl");
    append(&outgoing, "m1", "2026-11-25T10:05:00Z", 200);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    let ctx1 = CoordinatorUsageContext::builder()
        .working_directory(working.clone())
        .claude_config_dir(config.clone())
        .live_record(tests::live_record("tok-old", "opus", now - 600))
        .now_epoch_s(now)
        .build();
    recorder.sync(&db, &ctx1).await.unwrap();

    // Handoff to a new coordinator session while the outgoing transcript remains on disk.
    let ctx2 = CoordinatorUsageContext::builder()
        .working_directory(working)
        .claude_config_dir(config)
        .live_record(tests::live_record("tok-new", "sonnet", now + 600))
        .now_epoch_s(now + 605)
        .build();
    recorder.sync(&db, &ctx2).await.unwrap();

    let usage = db.usage_records_for_window(0, i64::MAX).unwrap();
    let old_run = usage
        .runs
        .iter()
        .find(|r| r.execution_id.ends_with("sess-old"))
        .expect("outgoing session slice");
    assert_eq!(old_run.execution_status, "completed");
    assert_eq!(old_run.execution_model.as_deref(), Some("opus"));

    let spawn_token: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT spawn_token FROM coordinator_usage_slices WHERE session_id = 'sess-old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(spawn_token.as_deref(), Some("tok-old"));
}

#[tokio::test]
async fn prunes_facts_and_capture_state_for_completed_unlisted_sessions_while_keeping_slices() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = tempfile::TempDir::new().unwrap();
    let (working, config, projects) = setup_projects_dir(&dir);
    let old_path = projects.join("sess-pruned.jsonl");
    append(&old_path, "m1", "2026-11-25T10:05:00Z", 300);
    let context = CoordinatorUsageContext::builder()
        .working_directory(working)
        .claude_config_dir(config)
        .now_epoch_s(1795608000)
        .build();
    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    recorder.sync(&db, &context).await.unwrap();

    let facts_before: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM coordinator_usage_facts WHERE session_id = 'sess-pruned'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(facts_before, 1);

    // Claude Code cleans up the old transcript file.
    std::fs::remove_file(&old_path).unwrap();
    recorder.sync(&db, &context).await.unwrap();

    let conn = db.connect().unwrap();
    let facts_after: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM coordinator_usage_facts WHERE session_id = 'sess-pruned'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let state_after: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM coordinator_usage_capture_state WHERE session_id = 'sess-pruned'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);
    assert_eq!(facts_after, 0, "facts for unlisted completed session must be pruned");
    assert_eq!(
        state_after, 0,
        "capture state for unlisted completed session must be pruned"
    );

    let slices = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(slices.len(), 1, "durable coordinator_usage_slices must survive pruning");
    assert_eq!(slices[0].input_tokens, Some(300));
}

#[tokio::test]
async fn non_usage_transcript_lines_do_not_trigger_db_writes() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = tempfile::TempDir::new().unwrap();
    let (working, config, projects) = setup_projects_dir(&dir);
    let parent = projects.join("sess-quiet.jsonl");
    append(&parent, "m1", "2026-11-25T10:05:00Z", 100);
    let context = CoordinatorUsageContext::builder()
        .working_directory(working)
        .claude_config_dir(config)
        .now_epoch_s(1795608000)
        .build();
    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    assert_eq!(recorder.sync(&db, &context).await.unwrap(), 1);

    // Appending user and tool_result lines must not trigger a slice write.
    let mut file = std::fs::OpenOptions::new().append(true).open(&parent).unwrap();
    writeln!(
        file,
        r#"{{"type":"user","timestamp":"2026-11-25T10:06:00Z","message":{{"role":"user","content":"hi"}}}}"#
    )
    .unwrap();
    writeln!(file, r#"{{"type":"progress","timestamp":"2026-11-25T10:06:01Z"}}"#).unwrap();
    drop(file);

    assert_eq!(recorder.sync(&db, &context).await.unwrap(), 0);
}

#[tokio::test]
async fn gapped_streaming_chunks_and_closing_duration_stay_in_original_hour() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = tempfile::TempDir::new().unwrap();
    let (working, config, projects) = setup_projects_dir(&dir);
    let parent = projects.join("session.jsonl");
    append(&parent, "message", "2026-11-25T10:59:59Z", 100);
    let context = CoordinatorUsageContext::builder()
        .working_directory(working)
        .claude_config_dir(config)
        .now_epoch_s(1795608000)
        .build();
    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &context)
        .await
        .unwrap();
    // A truncated source after restart contains only the later chunk.
    std::fs::write(&parent, "").unwrap();
    append(&parent, "message", "2026-11-25T11:00:01Z", 200);
    let duration = serde_json::json!({"type":"system","subtype":"turn_duration",
        "uuid":"duration","timestamp":"2026-11-25T11:00:02Z","durationMs":4000});
    writeln!(
        std::fs::OpenOptions::new().append(true).open(&parent).unwrap(),
        "{duration}"
    )
    .unwrap();
    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    recorder.sync(&db, &context).await.unwrap();
    let rows = db.cost_records_for_window(1795600800, 1795604400).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].input_tokens, Some(200));
    assert_eq!(rows[0].agent_active_ms, Some(4000));
    assert!(db.cost_records_for_window(1795604400, 1795608000).unwrap().is_empty());
    append(&parent, "next", "2026-11-25T11:59:59Z", 300);
    recorder.sync(&db, &context).await.unwrap();
    let duration = serde_json::json!({"type":"system","subtype":"turn_duration",
        "uuid":"next-duration","timestamp":"2026-11-25T12:00:02Z","durationMs":5000});
    writeln!(
        std::fs::OpenOptions::new().append(true).open(&parent).unwrap(),
        "{duration}"
    )
    .unwrap();
    recorder.sync(&db, &context).await.unwrap();
    let rows = db.cost_records_for_window(1795604400, 1795608000).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].agent_active_ms, Some(5000));
    assert!(db.cost_records_for_window(1795608000, i64::MAX).unwrap().is_empty());
}

#[test]
fn coordinator_cost_records_carry_launched_model_into_top_run_caveats() {
    let (_dir, db) = boss_work_db::test_support::open_db();
    db.upsert_coordinator_session_usage(
        &CoordinatorSessionSnapshot::builder()
            .session_id("inferred")
            .slices(vec![
                CoordinatorUsageSlice::builder()
                    .session_id("inferred")
                    .source("claude_transcript")
                    .driver("claude")
                    .launched_model("opus")
                    .bucket_start_epoch_s(3_600)
                    .first_event_at(3_610)
                    .last_event_at(3_900)
                    .input_tokens(10)
                    .output_tokens(0)
                    .cache_creation_tokens(0)
                    .cache_read_tokens(0)
                    .build(),
            ])
            .build(),
    )
    .unwrap();
    db.upsert_coordinator_session_usage(
        &CoordinatorSessionSnapshot::builder()
            .session_id("synth")
            .slices(vec![
                CoordinatorUsageSlice::builder()
                    .session_id("synth")
                    .source("claude_transcript")
                    .driver("claude")
                    .launched_model("sonnet")
                    .bucket_start_epoch_s(3_600)
                    .first_event_at(3_610)
                    .last_event_at(3_900)
                    .model(boss_run_cost_capture::SYNTHETIC_MODEL)
                    .input_tokens(5)
                    .output_tokens(0)
                    .cache_creation_tokens(0)
                    .cache_read_tokens(0)
                    .build(),
            ])
            .build(),
    )
    .unwrap();

    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 2);
    let by_session = |suffix: &str| records.iter().find(|r| r.execution_id.ends_with(suffix)).unwrap();
    assert_eq!(by_session("inferred").model, None);
    assert_eq!(by_session("inferred").execution_model.as_deref(), Some("opus"));
    assert_eq!(
        by_session("synth").model.as_deref(),
        Some(boss_run_cost_capture::SYNTHETIC_MODEL)
    );
    assert_eq!(by_session("synth").execution_model.as_deref(), Some("sonnet"));

    let top = boss_cost_report::build_top_cost_report(0, i64::MAX, 10, &records, false, 0);
    let detail = |suffix: &str, code: &str| {
        top.rows
            .iter()
            .find(|r| r.execution_id.ends_with(suffix))
            .unwrap()
            .caveats
            .iter()
            .find(|c| c.code == code)
            .and_then(|c| c.detail.clone())
    };
    assert_eq!(detail("inferred", "model_from_launch_tuple").as_deref(), Some("opus"));
    assert_eq!(detail("synth", "synthetic_model").as_deref(), Some("sonnet"));
}

#[tokio::test]
async fn historical_usage_slices_are_never_relabeled_when_configured_settings_change() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = tempfile::TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = super::tests::setup_projects_dir(&dir);

    let settings = boss_engine_settings::SettingsStore::new(dir.path().join("settings.toml"));
    settings
        .set_string(boss_engine_settings::COORDINATOR_MODEL_SETTING, "opus")
        .unwrap();

    // First generation runs on opus and writes transcript usage.
    let sess1_path = projects_dir.join("sess-opus.jsonl");
    std::fs::write(
        &sess1_path,
        concat!(
            r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"msg-opus-1","model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":25,"cache_creation_input_tokens":0,"cache_read_input_tokens":500}}}"#,
            "\n",
        ),
    )
    .unwrap();

    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    let ctx1 = CoordinatorUsageContext::builder()
        .working_directory(working_dir.clone())
        .claude_config_dir(claude_config.clone())
        .live_record(super::tests::live_record("tok-opus", "opus", 1_795_514_000))
        .now_epoch_s(1_795_520_000)
        .build();
    assert_eq!(recorder.sync(&db, &ctx1).await.unwrap(), 1);

    // User changes configured settings to sonnet and a new generation starts on sonnet.
    settings
        .set_string(boss_engine_settings::COORDINATOR_MODEL_SETTING, "sonnet")
        .unwrap();
    let sess2_path = projects_dir.join("sess-sonnet.jsonl");
    std::fs::write(
        &sess2_path,
        concat!(
            r#"{"type":"assistant","timestamp":"2026-11-25T11:05:00Z","message":{"id":"msg-sonnet-1","model":"claude-sonnet-4-5","usage":{"input_tokens":200,"output_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":800}}}"#,
            "\n",
        ),
    )
    .unwrap();

    let ctx2 = CoordinatorUsageContext::builder()
        .working_directory(working_dir)
        .claude_config_dir(claude_config)
        .live_record(super::tests::live_record("tok-sonnet", "sonnet", 1_795_604_400))
        .now_epoch_s(1_795_608_000)
        .build();
    assert_eq!(recorder.sync(&db, &ctx2).await.unwrap(), 1);

    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 2);
    let opus_row = records
        .iter()
        .find(|r| r.model.as_deref() == Some("claude-opus-4-6"))
        .expect("historical opus slice must retain claude-opus-4-6");
    assert_eq!(opus_row.input_tokens, Some(100));
    assert_eq!(opus_row.execution_model.as_deref(), Some("opus"));

    let sonnet_row = records
        .iter()
        .find(|r| r.model.as_deref() == Some("claude-sonnet-4-5"))
        .expect("new sonnet slice must be recorded under claude-sonnet-4-5");
    assert_eq!(sonnet_row.input_tokens, Some(200));
    assert_eq!(sonnet_row.execution_model.as_deref(), Some("sonnet"));
}
