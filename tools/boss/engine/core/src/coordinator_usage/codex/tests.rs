use super::*;
use serde_json::json;
use std::io::Write;

fn append(path: &Path, value: Value) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{value}").unwrap();
}

fn rollout(generation: &Generation, session: &str, model: &str) -> PathBuf {
    let directory = generation.dir().join("codex-home/sessions/2026/11/25");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(format!("rollout-{session}.jsonl"));
    append(&path, json!({"type":"session_meta","payload":{"id":session}}));
    append(&path, json!({"type":"turn_context","payload":{"model":model}}));
    path
}

fn usage(ts: &str, input: i64, cached: i64, output: i64, context: i64) -> Value {
    json!({"timestamp":ts,"type":"event_msg","payload":{"type":"token_count","info":{
        "total_token_usage":{"input_tokens":input,"cached_input_tokens":cached,"output_tokens":output,"cache_write_input_tokens":0},
        "last_token_usage":{"input_tokens":context,"cached_input_tokens":cached,"output_tokens":output,"cache_write_input_tokens":0},"model_context_window":400000
    }}})
}

fn fixture() -> (tempfile::TempDir, Generation, CoordinatorUsageContext) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("chat");
    let generation = GenerationStore::new(&root).create().unwrap();
    for (seq, dir, rpc) in [
        (1, Direction::ToAgent, json!({"id":2,"method":"session/new"})),
        (2, Direction::FromAgent, json!({"id":2,"result":{"sessionId":"root"}})),
        // ACP carries overlapping counts; accounting must never consume them.
        (
            3,
            Direction::FromAgent,
            json!({"id":3,"result":{"stopReason":"end_turn","usage":{"inputTokens":999999}}}),
        ),
    ] {
        append(
            &generation.wire_path(),
            serde_json::to_value(WireRecord {
                seq,
                ts_ms: 1_795_600_801_000,
                dir,
                line: rpc.to_string(),
                invalid: None,
            })
            .unwrap(),
        );
    }
    let context = CoordinatorUsageContext::builder()
        .working_directory(temp.path().to_owned())
        .claude_config_dir(temp.path().join("claude"))
        .chat_store_root(root)
        .live_record(
            CoordinatorTmuxRecord::builder()
                .driver(CoordinatorDriver::Codex)
                .session_name("coordinator")
                .spawn_token("codex-launch")
                .spawn_state("created")
                .model("gpt-6.2-sol")
                .chat_generation_id(generation.id())
                .spawned_at(1_795_600_800)
                .build(),
        )
        .now_epoch_s(1_795_600_801)
        .build();
    (temp, generation, context)
}

#[tokio::test]
async fn hourly_model_usage_survives_replay_reconnect_and_provider_rotation() {
    let (_temp, generation, mut context) = fixture();
    let (_db_dir, db) = crate::test_support::open_db();
    let root = rollout(&generation, "root", "gpt-6.2-sol");
    let child = rollout(&generation, "child", "gpt-6.1-terra");
    let first = usage("2026-11-25T10:01:00Z", 100, 60, 10, 100);
    append(&root, first.clone());
    append(&child, usage("2026-11-25T10:02:00Z", 500, 300, 50, 500));
    let recorder = CoordinatorUsageRecorder::for_provider_transcripts();
    recorder.sync(&db, &context).await.unwrap();
    assert_eq!(recorder.observed_context_tokens_for("codex-launch"), Some(100));
    assert_eq!(recorder.observed_context_tokens_for("different-launch"), None);
    append(&root, first);
    // Same counters at a new timestamp are a rate-limit refresh, not a call.
    append(&root, usage("2026-11-25T10:03:00Z", 100, 60, 10, 100));
    append(
        &root,
        json!({"type":"token_usage_record","payload":{"response_id":"overlapping","usage":{"input_tokens":100}}}),
    );
    append(
        &root,
        json!({"type":"turn_context","payload":{"model":"gpt-6.2-astra"}}),
    );
    let mut second = usage("2026-11-25T11:01:00Z", 180, 100, 30, 80);
    second["payload"]["info"]["last_token_usage"]["cached_input_tokens"] = json!(40);
    second["payload"]["info"]["last_token_usage"]["output_tokens"] = json!(20);
    append(&root, second);
    recorder.sync(&db, &context).await.unwrap();
    let before = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(before.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 680);
    assert_eq!(before.iter().filter_map(|r| r.output_tokens).sum::<i64>(), 80);
    assert_eq!(before.iter().filter_map(|r| r.cache_read_tokens).sum::<i64>(), 400);
    assert!(before.iter().all(|r| r.cache_creation_tokens.is_none()));
    assert!(before.iter().all(|r| r.driver.slug() == Some("codex")));
    let astra = before
        .iter()
        .find(|r| r.run_model.as_deref() == Some("gpt-6.2-astra"))
        .unwrap();
    assert_eq!(astra.input_tokens, Some(80));
    assert_eq!(astra.run_created_at_epoch_s, 1_795_604_400);
    assert_eq!(astra.peak_context_tokens, Some(80));
    let child = before
        .iter()
        .find(|r| r.run_model.as_deref() == Some("gpt-6.1-terra"))
        .unwrap();
    assert_eq!(child.peak_context_tokens, None);

    let restarted = CoordinatorUsageRecorder::for_provider_transcripts();
    restarted.sync(&db, &context).await.unwrap();
    assert_eq!(restarted.observed_context_tokens_for("codex-launch"), Some(80));
    let after = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(after.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 680);
    context.live_record = None;
    restarted.sync(&db, &context).await.unwrap();
    assert_eq!(restarted.observed_context_tokens_for("codex-launch"), None);
    let after = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert!(after.iter().all(|r| r.run_status == "completed"));
    assert_eq!(after.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 680);
}

#[tokio::test]
async fn unavailable_then_measured_and_missing_rollout_retains_known_usage() {
    let (_temp, generation, context) = fixture();
    let (_db_dir, db) = crate::test_support::open_db();
    let recorder = CoordinatorUsageRecorder::for_provider_transcripts();
    recorder.sync(&db, &context).await.unwrap();
    let unknown = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert!(
        unknown
            .iter()
            .all(|r| r.input_tokens.is_none() && r.usage_unavailable.is_some())
    );
    assert!(unknown.iter().all(|r| r.driver.slug() == Some("codex")));
    let root = rollout(&generation, "root", "gpt-6.2-sol");
    append(&root, usage("2026-11-25T10:01:00Z", 100, 60, 10, 100));
    recorder.sync(&db, &context).await.unwrap();
    let measured = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(measured.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 100);
    assert!(measured.iter().all(|r| r.usage_unavailable.is_none()));
    std::fs::remove_file(root).unwrap();
    recorder.sync(&db, &context).await.unwrap();
    let missing = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(missing.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 100);
    assert!(missing.iter().all(|r| r.usage_unavailable.is_some()));
}

#[tokio::test]
async fn codex_does_not_claim_a_claude_transcript_or_another_generations_context() {
    let (temp, generation, mut context) = fixture();
    let projects = transcript_projects_dir_in_config(context.claude_config_dir.as_ref().unwrap(), temp.path());
    std::fs::create_dir_all(&projects).unwrap();
    append(
        &projects.join("old-claude.jsonl"),
        json!({"type":"assistant","timestamp":"2026-11-25T10:01:00Z",
        "message":{"id":"old","model":"claude-opus-4-6","usage":{"input_tokens":7,"output_tokens":1}}}),
    );
    let root = rollout(&generation, "root", "gpt-6.2-sol");
    append(&root, usage("2026-11-25T10:01:00Z", 100, 60, 10, 100));
    let source = ClaudeTranscriptCoordinatorUsageSource::new();
    let collection = source.collect(&context).await;
    let claude = collection
        .snapshots
        .iter()
        .find(|s| s.session_id == "old-claude")
        .unwrap();
    assert_eq!(claude.spawn_token, None);
    let next = GenerationStore::new(context.chat_store_root.clone().unwrap())
        .create()
        .unwrap();
    context.live_record.as_mut().unwrap().chat_generation_id = Some(next.id().into());
    assert!(source.collect(&context).await.live_context.is_none());
}

#[test]
fn malformed_usage_is_unknown_and_replayed_totals_do_not_move_hours() {
    let mut rollout = Rollout::new(PathBuf::from("unused"));
    rollout.ingest(&json!({"type":"session_meta","payload":{"id":"root"}}));
    rollout.ingest(&usage("2026-11-25T10:01:00Z", 100, 60, 10, 100));
    rollout.ingest(&usage("2026-11-25T11:01:00Z", 100, 60, 10, 100));
    let fact = rollout.facts.values().next().unwrap();
    assert_eq!(fact.bucket_start_epoch_s, 1_795_600_800);
    let mut malformed = usage("2026-11-25T11:02:00Z", 200, 100, 20, 100);
    malformed["payload"]["info"]["total_token_usage"]["input_tokens"] = Value::Null;
    rollout.ingest(&malformed);
    assert!(rollout.gap.as_deref().unwrap().contains("omitted token counters"));
    assert_eq!(rollout.facts.values().filter_map(|f| f.input_tokens).sum::<i64>(), 100);
}

#[tokio::test]
async fn a_truncated_prefix_after_restart_does_not_turn_cumulative_history_into_new_spend() {
    let (_temp, generation, context) = fixture();
    let (_db_dir, db) = crate::test_support::open_db();
    let root = rollout(&generation, "root", "gpt-6.2-sol");
    append(&root, usage("2026-11-25T10:01:00Z", 100, 60, 10, 100));
    let mut second = usage("2026-11-25T11:01:00Z", 180, 100, 30, 80);
    second["payload"]["info"]["last_token_usage"]["cached_input_tokens"] = json!(40);
    second["payload"]["info"]["last_token_usage"]["output_tokens"] = json!(20);
    append(&root, second.clone());
    CoordinatorUsageRecorder::for_provider_transcripts()
        .sync(&db, &context)
        .await
        .unwrap();
    std::fs::write(&root, "").unwrap();
    rollout(&generation, "root", "gpt-6.2-sol");
    append(&root, second);
    CoordinatorUsageRecorder::for_provider_transcripts()
        .sync(&db, &context)
        .await
        .unwrap();
    let rows = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(rows.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 180);
    assert_eq!(rows.iter().filter_map(|r| r.output_tokens).sum::<i64>(), 30);
}

#[tokio::test]
async fn kill_switch_preserves_active_usage_and_fact_identity_across_restart() {
    let (temp, generation, mut context) = fixture();
    let projects = transcript_projects_dir_in_config(context.claude_config_dir.as_ref().unwrap(), temp.path());
    std::fs::create_dir_all(projects).unwrap();
    let (_db_dir, db) = crate::test_support::open_db();
    let root = rollout(&generation, "root", "gpt-6.2-sol");
    append(&root, usage("2026-11-25T10:01:00Z", 100, 60, 10, 100));
    let recorder = CoordinatorUsageRecorder::for_provider_transcripts();
    recorder.sync(&db, &context).await.unwrap();
    append(&root, usage("2026-11-25T11:01:00Z", 200, 120, 20, 100));
    context.codex_capture_enabled = false;
    recorder.sync(&db, &context).await.unwrap();
    let restarted = CoordinatorUsageRecorder::for_provider_transcripts();
    restarted.sync(&db, &context).await.unwrap();
    let rows = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(rows.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 100);
    assert!(rows.iter().all(|r| r.run_status == "active"));
    context.codex_capture_enabled = true;
    restarted.sync(&db, &context).await.unwrap();
    let rows = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(rows.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 200);
    assert!(rows.iter().all(|r| r.usage_unavailable.is_none()));
}
