use super::*;
use serde_json::json;
use std::io::Write;

fn owner() -> BgCoordinatorRecord {
    BgCoordinatorRecord::builder()
        .spawn_token("launch-token")
        .generation_id("generation")
        .model("opus")
        .started_at(3600)
        .build()
}

fn append(dir: &Path, seq: i64, rpc: Value) {
    let count = std::fs::read_to_string(dir.join("wire.jsonl"))
        .unwrap_or_default()
        .lines()
        .count()
        + 1;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("wire.jsonl"))
        .unwrap();
    writeln!(
        file,
        "{}",
        json!({"seq":count,"ts_ms":seq*1000,"dir":"from_agent","line":rpc.to_string()})
    )
    .unwrap();
}

fn result(id: &str, models: Value) -> Value {
    json!({"method":"session/update","params":{"sessionId":"claude-session","update":{
        "sessionUpdate":"usage_update","used":900000,"size":1000000,
        "_meta":{USAGE_META:{"resultId":id,"rounds":1,"models":models}}
    }}})
}

fn counters(input: i64) -> Value {
    json!({"inputTokens":input,"outputTokens":10,"cacheCreationInputTokens":20,"cacheReadInputTokens":30})
}

fn next_increment() -> Value {
    json!({
        "opus":{"inputTokens":50,"outputTokens":0,"cacheCreationInputTokens":0,"cacheReadInputTokens":0},
        "haiku":{"inputTokens":0,"outputTokens":0,"cacheCreationInputTokens":0,"cacheReadInputTokens":0}
    })
}

#[tokio::test]
async fn driver_results_survive_replay_retirement_and_transcript_retention_without_double_counting() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let temp = tempfile::tempdir().unwrap();
    let bg_dir = temp.path().join("bg-coordinator");
    let generations_dir = temp.path().join("bg-coordinator-chat");
    let dir = generations_dir.join("generation");
    std::fs::create_dir_all(&dir).unwrap();
    write_owner(&dir, &owner()).unwrap();
    append(&dir, 3601, json!({"id":2,"result":{"sessionId":"claude-session"}}));
    let config = temp.path().join("claude");
    let context = CoordinatorUsageContext::builder()
        .bg_working_directory(bg_dir.clone())
        .bg_generations_dir(generations_dir.clone())
        .bg_retired_record(
            CoordinatorTmuxRecord::builder()
                .session_name("boss-bg-coordinator")
                .spawn_token("launch-token")
                .spawn_state("created")
                .model("opus")
                .spawned_at(3600)
                .build(),
        )
        .claude_config_dir(config.clone())
        .now_epoch_s(8000)
        .build();
    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    recorder.sync(&db, &context).await.unwrap();
    let before = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(before.len(), 1);

    assert!(before[0].usage_unavailable.is_none());
    assert_eq!(before[0].input_tokens, Some(0));
    append(
        &dir,
        3602,
        result("first", json!({"opus":counters(100),"haiku":counters(40)})),
    );
    append(&dir, 7201, result("second", next_increment()));
    append(&dir, 7202, result("second", next_increment()));
    recorder.sync(&db, &context).await.unwrap();
    // Persist before retention, repeat the read, and simulate an engine restart.
    persist_retired(&db, &generations_dir, &owner()).await.unwrap();
    recorder.sync(&db, &context).await.unwrap();
    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &context)
        .await
        .unwrap();
    let rows = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(rows.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 190);
    assert_eq!(rows.iter().filter_map(|r| r.output_tokens).sum::<i64>(), 20);
    assert!(rows.iter().all(|r| r.usage_unavailable.is_none()));

    // Earlier journal lines can disappear after their facts were persisted.
    // Replaying a surviving result must retain the same increment, not treat
    // its cumulative reading as entirely new spend.
    std::fs::write(dir.join("wire.jsonl"), "").unwrap();
    append(&dir, 3601, json!({"id":2,"result":{"sessionId":"claude-session"}}));
    append(&dir, 7201, result("second", next_increment()));
    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &context)
        .await
        .unwrap();
    let replay = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(replay.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 190);

    // A Claude transcript can outlive the engine journal. Its message facts must
    // never be added to the already persisted, fuller driver accounting.
    std::fs::remove_dir_all(&dir).unwrap();
    let projects = claude_projects_dir(&config, &bg_dir);
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(
        projects.join("claude-session.jsonl"),
        concat!(
            "{\"type\":\"assistant\",\"timestamp\":\"2026-12-11T10:00:00Z\",\"message\":{\"id\":\"m1\",",
            "\"model\":\"opus\",\"usage\":{\"input_tokens\":150,\"output_tokens\":10}}}\n"
        ),
    )
    .unwrap();
    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &context)
        .await
        .unwrap();
    let rows = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(rows.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 190);
    assert!(
        rows.iter().all(|r| r.usage_unavailable.is_none()),
        "retention must not recreate a launch placeholder"
    );
}

#[tokio::test]
async fn absent_usage_and_missing_classes_stay_unknown_without_using_context_as_spend() {
    let temp = tempfile::tempdir().unwrap();
    let mut capture = Capture::new(temp.path(), owner());
    let missing = capture.snapshot(false, None);
    assert!(missing.facts.as_ref().unwrap()["usage-status"].input_tokens.is_none());
    let missing_reason = missing.facts.as_ref().unwrap()["usage-status"]
        .usage_unavailable
        .as_ref()
        .unwrap();
    assert!(missing_reason.contains("no established driver session"));
    assert!(
        !missing_reason.contains("usage unknown"),
        "journal-capture reasons must not repeat the app's 'usage unknown' clause: {missing_reason}"
    );
    append(temp.path(), 3601, json!({"result":{"sessionId":"claude-session"}}));
    append(temp.path(), 3602, result("a", json!({"opus":counters(100)})));
    append(temp.path(), 3603, result("b", json!({"opus":{"outputTokens":5}})));
    append(
        temp.path(),
        3604,
        result("c", json!({"opus":{"inputTokens":50,"outputTokens":5}})),
    );
    append(temp.path(), 7201, result("reset", json!({"opus":counters(25)})));
    capture.poll().await;
    let snapshot = capture.snapshot(false, None);
    let facts = snapshot.facts.unwrap();
    assert_eq!(facts.values().filter_map(|f| f.input_tokens).sum::<i64>(), 175);
    assert_eq!(facts.values().filter_map(|f| f.output_tokens).sum::<i64>(), 30);
    assert_eq!(facts["acp:b:opus"].input_tokens, None);
    assert_eq!(facts["acp:a:opus"].peak_context_tokens, Some(900000));
    assert!(facts.values().all(|f| f.inbound_turns.is_none()));
    let request =
        json!({"seq":1,"ts_ms":1,"dir":"to_agent","line":json!({"id":99,"method":"session/prompt"}).to_string()});
    let mut unfinished = Capture::new(temp.path(), owner());
    unfinished.apply(&serde_json::from_value(request).unwrap());
    assert!(
        unfinished
            .snapshot(false, None)
            .capture_gap
            .unwrap()
            .contains("unfinished driver prompt")
    );
}

#[tokio::test]
async fn corrupt_journal_keeps_known_usage_and_pending_writes_retry() {
    let temp = tempfile::tempdir().unwrap();
    let bg_dir = temp.path().join("bg-coordinator");
    let generations_dir = temp.path().join("bg-coordinator-chat");
    let dir = generations_dir.join("generation");
    std::fs::create_dir_all(&dir).unwrap();
    write_owner(&dir, &owner()).unwrap();
    append(&dir, 3601, json!({"result":{"sessionId":"claude-session"}}));
    append(&dir, 3602, result("a", json!({"opus":counters(100)})));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("wire.jsonl"))
        .unwrap();
    writeln!(file, "bad json").unwrap();
    let source = JournalSource::default();
    let context = CoordinatorUsageContext::builder()
        .bg_working_directory(bg_dir)
        .bg_generations_dir(generations_dir)
        .now_epoch_s(8000)
        .build();
    let first = source.collect(&context).await.collection.snapshots;
    assert!(first[0].capture_gap.is_some());
    assert_eq!(first[0].facts.as_ref().unwrap()["acp:a:opus"].input_tokens, Some(100));
    assert_eq!(source.collect(&context).await.collection.snapshots, first);
    source.acknowledge(&["claude-session".into()]).await;
    assert!(source.collect(&context).await.collection.snapshots.is_empty());
}

fn apply(capture: &mut Capture, seq: u64, dir: Direction, rpc: Value) {
    capture.apply(&WireRecord {
        seq,
        ts_ms: seq * 1000,
        dir,
        line: rpc.to_string(),
        invalid: None,
    });
}

#[tokio::test]
async fn context_and_resolution_facts_survive_retirement_and_restart_without_usage() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let temp = tempfile::tempdir().unwrap();
    let generations_dir = temp.path().join("bg-coordinator-chat");
    let dir = generations_dir.join("generation");
    std::fs::create_dir_all(&dir).unwrap();
    write_owner(&dir, &owner()).unwrap();
    append(&dir, 3601, json!({"result":{"sessionId":"claude-session"}}));
    let request = WireRecord {
        seq: 2,
        ts_ms: 3602000,
        dir: Direction::ToAgent,
        line: json!({"id":3,"method":"session/prompt"}).to_string(),
        invalid: None,
    };
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("wire.jsonl"))
        .unwrap();
    writeln!(file, "{}", serde_json::to_string(&request).unwrap()).unwrap();
    drop(file);
    let event = BgResolvedGatekeeperEvent {
        event_id: "resolved".into(),
        spawn_token: "launch-token".into(),
        resolved_at_epoch_s: 3602,
    };
    let mut capture = Capture::new(&dir, owner());
    capture.poll().await;
    db.upsert_coordinator_session_usage(&capture.snapshot(false, Some(std::slice::from_ref(&event))))
        .unwrap();
    // Retirement without a new event query must preserve previously stored facts.
    persist_retired(&db, &generations_dir, &owner()).await.unwrap();
    let mut restarted = Capture::new(&dir, owner());
    restarted.poll().await;
    db.upsert_coordinator_session_usage(&restarted.snapshot(false, Some(&[])))
        .unwrap();
    let rows = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(rows.iter().map(|r| r.inbound_turns).sum::<Option<i64>>(), Some(1));
    assert!(rows.iter().any(|r| r.usage_unavailable.is_some()));
    assert!(rows.iter().all(|r| r.input_tokens.is_none()));

    append(&dir, 3603, result("a", json!({"opus":counters(100)})));
    for seq in [3604, 3605] {
        append(
            &dir,
            seq,
            json!({"method":"session/update","params":{"sessionId":"claude-session","update":{
                "sessionUpdate":"tool_call_update","toolCallId":"compact-1","name":"compact","status":"completed"
            }}}),
        );
    }
    restarted.poll().await;
    db.upsert_coordinator_session_usage(&restarted.snapshot(false, Some(&[])))
        .unwrap();
    persist_retired(&db, &generations_dir, &owner()).await.unwrap();
    assert_eq!(db.bg_coordinator_peak_context("launch-token").unwrap(), 900000);
    let rows = db.usage_records_for_window(0, i64::MAX).unwrap().runs;
    assert_eq!(rows.iter().filter_map(|r| r.compactions).sum::<i64>(), 1);
    assert_eq!(rows.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 100);
}

#[tokio::test]
async fn intact_idle_launches_are_zero_but_incomplete_or_corrupt_journals_are_unknown() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("wire.jsonl"), "").unwrap();
    let mut capture = Capture::new(temp.path(), owner());
    capture.poll().await;
    assert_eq!(
        capture.snapshot(false, None).facts.unwrap()["usage-status"].input_tokens,
        Some(0)
    );
    append(temp.path(), 1, json!({"result":{"sessionId":"claude-session"}}));
    capture.poll().await;
    assert_eq!(
        capture.snapshot(false, None).facts.unwrap()["usage-status"].input_tokens,
        Some(0)
    );
    apply(
        &mut capture,
        2,
        Direction::ToAgent,
        json!({"id":7,"method":"session/prompt"}),
    );
    apply(
        &mut capture,
        3,
        Direction::FromAgent,
        json!({"id":7,"method":"session/request_permission"}),
    );
    assert!(
        capture
            .snapshot(false, None)
            .capture_gap
            .unwrap()
            .contains("unfinished")
    );
    apply(
        &mut capture,
        4,
        Direction::FromAgent,
        json!({"id":7,"error":{"code":-1}}),
    );
    assert!(capture.snapshot(false, None).capture_gap.unwrap().contains("failed"));
    assert!(
        capture.snapshot(false, None).facts.unwrap()["usage-status"]
            .usage_unavailable
            .is_some()
    );

    std::fs::write(temp.path().join("wire.jsonl"), "{\"seq\":").unwrap();
    let mut torn = Capture::new(temp.path(), owner());
    torn.poll().await;
    assert!(
        torn.snapshot(false, None).facts.unwrap()["usage-status"]
            .usage_unavailable
            .is_some()
    );
    std::fs::write(temp.path().join("wire.jsonl"), "{}\n").unwrap();
    let mut corrupt = Capture::new(temp.path(), owner());
    corrupt.poll().await;
    assert!(corrupt.snapshot(false, None).capture_gap.is_some());
}

#[tokio::test]
async fn isolated_launch_hour_keeps_known_inbound_totals() {
    for measured in [false, true] {
        let (_db_dir, db) = boss_work_db::test_support::open_db();
        let temp = tempfile::tempdir().unwrap();
        append(temp.path(), 7201, json!({"result":{"sessionId":"claude-session"}}));
        if measured {
            append(temp.path(), 7202, result("later", json!({"opus":counters(100)})));
        }
        let mut capture = Capture::new(temp.path(), owner());
        capture.poll().await;
        db.upsert_coordinator_session_usage(&capture.snapshot(false, Some(&[])))
            .unwrap();
        let records = db.usage_records_for_window(0, i64::MAX).unwrap();
        assert!(records.runs.iter().any(|r| r.run_created_at_epoch_s == 3600));
        assert!(records.runs.iter().all(|r| r.inbound_turns == Some(0)));
        let query = boss_usage_report::UsageRowsQuery::builder()
            .since_epoch_s(0)
            .until_epoch_s(10800)
            .generated_at_epoch_s(10800)
            .capture_start_epoch_s(0)
            .retention_max_age_secs(86400)
            .build();
        let report = boss_usage_report::build_usage_rows_report(&query, &records, None);
        assert_eq!(report.bg_coordinator_context.unwrap().inbound_turns, Some(0));
        let session = &report.taskless[0];
        assert_eq!(session.coordinator_context.as_ref().unwrap().inbound_turns, Some(0));
        assert!(session.coordinator_days.iter().all(|day| day.inbound_turns == Some(0)));
    }
}

#[tokio::test]
async fn missing_torn_and_gapped_journals_do_not_claim_zero_compactions() {
    let temp = tempfile::tempdir().unwrap();
    let mut capture = Capture::new(temp.path(), owner());
    capture.poll().await;
    assert_eq!(
        capture.snapshot(false, Some(&[])).facts.unwrap()["usage-status"].compactions,
        None
    );
    std::fs::write(temp.path().join("wire.jsonl"), "{\"seq\":").unwrap();
    capture.poll().await;
    assert_eq!(
        capture.snapshot(false, Some(&[])).facts.unwrap()["usage-status"].compactions,
        None
    );
    std::fs::write(temp.path().join("wire.jsonl"), "{}\n").unwrap();
    capture.poll().await;
    assert_eq!(
        capture.snapshot(false, Some(&[])).facts.unwrap()["usage-status"].compactions,
        None
    );
}
