use super::*;
use serde_json::json;
use std::io::Write;

fn report_for(db: &WorkDb) -> boss_protocol::TokenUsageRowsReport {
    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(0)
        .until_epoch_s(i64::MAX)
        .generated_at_epoch_s(1_795_700_000)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(86_400)
        .build();
    boss_usage_report::build_usage_rows_report(&query, &records, None)
}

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
    let (_db_dir, db) = boss_work_db::test_support::open_db();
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
    assert_eq!(child.peak_context_tokens, Some(0));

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
    let (_db_dir, db) = boss_work_db::test_support::open_db();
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
    let projects = claude_projects_dir(context.claude_config_dir.as_ref().unwrap(), temp.path());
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
    let (_db_dir, db) = boss_work_db::test_support::open_db();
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
    let projects = claude_projects_dir(context.claude_config_dir.as_ref().unwrap(), temp.path());
    std::fs::create_dir_all(projects).unwrap();
    let (_db_dir, db) = boss_work_db::test_support::open_db();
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

#[tokio::test]
async fn unknown_to_measured_retires_standin_and_lifecycle_only_stays_unmeasured() {
    let (_temp, generation, context) = fixture();
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let recorder = CoordinatorUsageRecorder::for_provider_transcripts();

    // No rollout yet: stand-in slice marks the session unmeasured.
    recorder.sync(&db, &context).await.unwrap();
    let initial = report_for(&db);
    assert_eq!(initial.overall.runs_unmeasured, 1);
    assert_eq!(initial.overall.runs_measured, 0);

    // Lifecycle event only (compaction in hour 10, no token counts yet): still
    // reads as unmeasured rather than event-only, while keeping compactions known.
    let root = rollout(&generation, "root", "gpt-6.2-sol");
    append(
        &root,
        json!({"timestamp":"2026-11-25T10:05:00Z","type":"event_msg","payload":{"type":"context_compacted"}}),
    );
    recorder.sync(&db, &context).await.unwrap();
    let lifecycle_only = report_for(&db);
    assert_eq!(lifecycle_only.overall.runs_unmeasured, 1);
    assert_eq!(lifecycle_only.overall.runs_measured, 0);
    let ctx = lifecycle_only.coordinator_context.as_ref().unwrap();
    assert_eq!(ctx.compactions, Some(1));
    assert_eq!(ctx.inbound_turns, Some(0));

    // Token usage arrives in a later hour (hour 11): stand-in is retired,
    // hour-10 compaction becomes event-only, and no unmeasured row remains.
    append(&root, usage("2026-11-25T11:01:00Z", 100, 60, 10, 100));
    recorder.sync(&db, &context).await.unwrap();
    let measured = report_for(&db);
    assert_eq!(measured.overall.runs_unmeasured, 0);
    assert_eq!(measured.coverage.runs_unmeasured, 0);
    assert_eq!(measured.overall.runs_measured, 1);
    let ctx = measured.coordinator_context.as_ref().unwrap();
    assert_eq!(ctx.peak_context_tokens, Some(100));
    assert_eq!(ctx.compactions, Some(1));
    assert_eq!(ctx.inbound_turns, Some(0));
}

#[tokio::test]
async fn child_sessions_in_shared_and_separate_buckets_preserve_root_context() {
    let (_temp, generation, context) = fixture();
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let root = rollout(&generation, "root", "gpt-6.2-sol");
    let shared_child = rollout(&generation, "child-shared", "gpt-6.2-sol");
    let separate_child = rollout(&generation, "child-separate", "gpt-6.1-terra");

    append(&root, usage("2026-11-25T10:01:00Z", 150, 50, 20, 150));
    append(
        &root,
        json!({"timestamp":"2026-11-25T10:02:00Z","type":"event_msg","payload":{"type":"context_compacted"}}),
    );
    // Child in the same (hour, model) bucket with larger context and a compaction.
    append(&shared_child, usage("2026-11-25T10:03:00Z", 900, 400, 90, 900));
    append(
        &shared_child,
        json!({"timestamp":"2026-11-25T10:04:00Z","type":"event_msg","payload":{"type":"context_compacted"}}),
    );
    // Child in a separate (hour, model) bucket plus a lifecycle event in another hour.
    append(&separate_child, usage("2026-11-25T10:05:00Z", 800, 300, 80, 800));
    append(
        &separate_child,
        json!({"timestamp":"2026-11-25T11:05:00Z","type":"event_msg","payload":{"type":"context_compacted"}}),
    );

    let recorder = CoordinatorUsageRecorder::for_provider_transcripts();
    recorder.sync(&db, &context).await.unwrap();

    let report = report_for(&db);
    assert_eq!(report.overall.runs_unmeasured, 0);
    assert_eq!(report.coverage.runs_unmeasured, 0);
    let ctx = report.coordinator_context.as_ref().unwrap();
    assert_eq!(ctx.peak_context_tokens, Some(150));
    assert_eq!(ctx.compactions, Some(1));
    assert_eq!(ctx.inbound_turns, Some(0));
}

#[tokio::test]
async fn inbound_turns_count_only_delivered_engine_intents_not_user_turns() {
    let (_temp, generation, context) = fixture();
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let root = rollout(&generation, "root", "gpt-6.2-sol");
    append(
        &root,
        json!({"timestamp":"2026-11-25T10:00:30Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t-user","turn_trigger":"user"}}),
    );
    append(&root, usage("2026-11-25T10:01:00Z", 100, 60, 10, 100));

    for record in [
        json!({"seq":1,"ts_ms":1_795_600_810_000u64,"type":"queued","intent_id":1,"origin":"operator","text":"typed by user"}),
        json!({"seq":2,"ts_ms":1_795_600_811_000u64,"type":"sent","intent_id":1,"request_id":1}),
        json!({"seq":3,"ts_ms":1_795_600_820_000u64,"type":"queued","intent_id":2,"origin":"engine","text":"engine brief"}),
        json!({"seq":4,"ts_ms":1_795_600_821_000u64,"type":"sent","intent_id":2,"request_id":2}),
        json!({"seq":5,"ts_ms":1_795_600_830_000u64,"type":"queued","intent_id":3,"origin":"engine_control","text":"handoff"}),
        json!({"seq":6,"ts_ms":1_795_600_831_000u64,"type":"sent","intent_id":3,"request_id":3}),
        json!({"seq":7,"ts_ms":1_795_600_840_000u64,"type":"queued","intent_id":4,"origin":"engine","text":"never sent"}),
        json!({"seq":8,"ts_ms":1_795_600_841_000u64,"type":"withdrawn","intent_id":4,"reason":"other"}),
    ] {
        append(&generation.intent_path(), record);
    }

    let recorder = CoordinatorUsageRecorder::for_provider_transcripts();
    recorder.sync(&db, &context).await.unwrap();

    let report = report_for(&db);
    assert_eq!(report.overall.runs_unmeasured, 0);
    let ctx = report.coordinator_context.as_ref().unwrap();
    assert_eq!(ctx.inbound_turns, Some(2));
}

#[tokio::test]
async fn missing_rollout_and_transient_listing_errors_only_dirty_on_change() {
    let (_temp, generation, context) = fixture();
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let source = CodexSource::default();

    // Transient listing error: `codex-home` is a regular file instead of a dir.
    let home = generation.dir().join("codex-home");
    std::fs::write(&home, "not a directory").unwrap();
    let first = source.collect(&context).await;
    assert_eq!(first.snapshots.len(), 1);
    assert!(first.snapshots[0].capture_gap.is_some());
    db.upsert_coordinator_session_usage(&first.snapshots[0]).unwrap();
    source.acknowledge(&[first.snapshots[0].session_id.clone()]).await;

    // Repeated poll with the same listing error does not re-emit a snapshot.
    let second = source.collect(&context).await;
    assert!(second.snapshots.is_empty());

    // Once the transient error clears, the gap is cleared and measured usage lands.
    std::fs::remove_file(&home).unwrap();
    let root = rollout(&generation, "root", "gpt-6.2-sol");
    append(&root, usage("2026-11-25T10:01:00Z", 100, 60, 10, 100));
    let recovered = source.collect(&context).await;
    assert_eq!(recovered.snapshots.len(), 1);
    assert_eq!(recovered.snapshots[0].capture_gap, None);
    db.upsert_coordinator_session_usage(&recovered.snapshots[0]).unwrap();
    source.acknowledge(&[recovered.snapshots[0].session_id.clone()]).await;
    let rows = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert!(rows.iter().all(|r| r.usage_unavailable.is_none()));

    // Removing the rollout sets the permanent lost-data gap once, not on every poll.
    std::fs::remove_file(&root).unwrap();
    let disappeared = source.collect(&context).await;
    assert_eq!(disappeared.snapshots.len(), 1);
    assert!(disappeared.snapshots[0].capture_gap.is_some());
    source.acknowledge(&[disappeared.snapshots[0].session_id.clone()]).await;
    let steady = source.collect(&context).await;
    assert!(steady.snapshots.is_empty());
}

#[tokio::test]
async fn collect_captures_main_and_secondary_pins_context_to_main_and_tags_secondary_placeholder() {
    let (temp, main_generation, mut context) = fixture();
    let main_root = rollout(&main_generation, "root", "gpt-6.2-sol");
    append(&main_root, usage("2026-11-25T10:01:00Z", 120, 60, 10, 120));

    let sec_root_dir = temp.path().join("secondary-chat");
    let sec_generation = GenerationStore::new(&sec_root_dir).create().unwrap();
    for (seq, dir, rpc) in [
        (1, Direction::ToAgent, json!({"id":2,"method":"session/new"})),
        (
            2,
            Direction::FromAgent,
            json!({"id":2,"result":{"sessionId":"sec-root"}}),
        ),
    ] {
        append(
            &sec_generation.wire_path(),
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
    let sec_rollout = rollout(&sec_generation, "sec-root", "gpt-6.2-sol");
    append(&sec_rollout, usage("2026-11-25T10:02:00Z", 450, 200, 30, 450));

    let sec_record = CoordinatorTmuxRecord::builder()
        .driver(CoordinatorDriver::Codex)
        .session_name("boss-coordinator-dev_sec")
        .spawn_token("codex-secondary-launch")
        .spawn_state("created")
        .model("gpt-6.2-sol")
        .chat_generation_id(sec_generation.id())
        .spawned_at(1_795_600_800)
        .build();
    context.secondary_sources.push(
        InteractiveUsageSource::builder()
            .working_directory(temp.path().join("secondary-work"))
            .chat_store_root(sec_root_dir.clone())
            .live_record(sec_record.clone())
            .build(),
    );

    let source = CodexSource::default();
    let both = source.collect(&context).await;
    let main_id = format!("codex:{}", main_generation.id());
    let sec_id = format!("codex:{}", sec_generation.id());
    assert!(both.snapshots.iter().any(|s| s.session_id == main_id));
    assert!(both.snapshots.iter().any(|s| s.session_id == sec_id));
    assert!(
        both.listed_session_ids
            .as_deref()
            .is_some_and(|ids| ids.contains(&main_id) && ids.contains(&sec_id)),
        "complete listing must include both main and secondary sessions"
    );
    let live_ctx = both.live_context.expect("main live context must be reported");
    assert_eq!(live_ctx.spawn_token, "codex-launch");
    assert_eq!(live_ctx.observed_context_tokens, 120);

    // Replace the secondary store root with a regular file so listing its
    // generations fails while main emits a fresh snapshot in the same call.
    append(&main_root, usage("2026-11-25T10:03:00Z", 200, 100, 20, 80));
    std::fs::remove_dir_all(&sec_root_dir).unwrap();
    std::fs::write(&sec_root_dir, "not a directory").unwrap();

    let degraded = source.collect(&context).await;
    assert_eq!(
        degraded.listed_session_ids, None,
        "a failed secondary generation listing must mark listing incomplete"
    );
    let main_snap = degraded
        .snapshots
        .iter()
        .find(|s| s.session_id == main_id)
        .expect("main snapshot must still be emitted");
    assert_eq!(
        main_snap.spawn_token.as_deref(),
        Some("codex-launch"),
        "main snapshot must not be altered by the secondary placeholder"
    );
    assert!(
        main_snap.facts.as_ref().is_some_and(|facts| !facts.is_empty()),
        "main snapshot facts must remain intact"
    );
    let placeholder = degraded
        .snapshots
        .iter()
        .find(|s| s.spawn_token.as_deref() == Some("codex-secondary-launch"))
        .expect("unlistable secondary must emit an unmeasured placeholder");
    assert_eq!(placeholder.slices.len(), 1);
    assert_eq!(placeholder.slices[0].driver.as_deref(), Some("codex"));
    assert_eq!(placeholder.slices[0].source, SOURCE);
    assert!(
        placeholder.slices[0]
            .usage_unavailable
            .as_deref()
            .is_some_and(|msg| msg.contains("Codex generations could not be listed")),
        "unexpected unavailable reason: {:?}",
        placeholder.slices[0].usage_unavailable
    );
}
