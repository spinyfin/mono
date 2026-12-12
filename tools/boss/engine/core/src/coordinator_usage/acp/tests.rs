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
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("wire.jsonl"))
        .unwrap();
    writeln!(
        file,
        "{}",
        json!({"seq":seq,"ts_ms":seq*1000,"dir":"from_agent","line":rpc.to_string()})
    )
    .unwrap();
}

fn result(id: &str, models: Value) -> Value {
    json!({"method":"session/update","params":{"sessionId":"claude-session","update":{
        "sessionUpdate":"usage_update","used":900000,"size":1000000,
        "_meta":{USAGE_META:{"resultId":id,"models":models}}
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
    let (_db_dir, db) = crate::test_support::open_db();
    let temp = tempfile::tempdir().unwrap();
    let paths = crate::bg_coordinator::environment::Paths::under(temp.path());
    let dir = paths.generations.join("generation");
    std::fs::create_dir_all(&dir).unwrap();
    write_owner(&dir, &owner()).unwrap();
    append(&dir, 3601, json!({"id":2,"result":{"sessionId":"claude-session"}}));
    let config = temp.path().join("claude");
    let context = CoordinatorUsageContext::builder()
        .bg_working_directory(paths.directory.clone())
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
    assert_eq!(before[0].input_tokens, None);
    assert!(before[0].usage_unavailable.is_some());
    append(
        &dir,
        3602,
        result("first", json!({"opus":counters(100),"haiku":counters(40)})),
    );
    append(&dir, 7201, result("second", next_increment()));
    append(&dir, 7202, result("second", next_increment()));
    recorder.sync(&db, &context).await.unwrap();
    // Persist before retention, repeat the read, and simulate an engine restart.
    persist_retired(&db, &paths, &owner()).await.unwrap();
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
    let projects = transcript_projects_dir_in_config(&config, &paths.directory);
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
    assert!(missing.slices[0].input_tokens.is_none());
    assert!(
        missing.slices[0]
            .usage_unavailable
            .as_ref()
            .unwrap()
            .contains("no established driver session")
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
    assert!(
        facts.values().all(|f| f.peak_context_tokens.is_none()),
        "context used is not billed tokens"
    );
    assert!(facts.values().all(|f| f.inbound_turns.is_none()));
    let request = json!({"dir":"to_agent","line":json!({"id":99,"method":"session/prompt"}).to_string()});
    let mut unfinished = Capture::new(temp.path(), owner());
    unfinished.apply(&request);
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
    let paths = crate::bg_coordinator::environment::Paths::under(temp.path());
    let dir = paths.generations.join("generation");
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
        .bg_working_directory(paths.directory)
        .now_epoch_s(8000)
        .build();
    let first = source.collect(&context).await.collection.snapshots;
    assert!(first[0].capture_gap.is_some());
    assert_eq!(first[0].facts.as_ref().unwrap()["acp:a:opus"].input_tokens, Some(100));
    assert_eq!(source.collect(&context).await.collection.snapshots, first);
    source.acknowledge(&["claude-session".into()]).await;
    assert!(source.collect(&context).await.collection.snapshots.is_empty());
}
