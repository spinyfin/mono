use super::*;
use crate::cost_report::{self, CostRunRecord};
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use serde_json::json;

const GROK: &str = include_str!("testdata/grok_turns.jsonl");
const AGY: &str = include_str!("testdata/agy_planner.jsonl");
const KIRO: &str = include_str!("testdata/kiro.jsonl");
const KIRO_NATIVE: &str = include_str!("testdata/kiro_native.jsonl");

fn bedrock_step(session: &str, part: &str) -> Value {
    json!({"session_id":session, "message_id":"message", "part_id":part,
        "model":"global.amazon.ergo-1.0", "input_tokens":11,
        "cache_write_tokens":17, "cache_read_tokens":13, "output_tokens":7,
        "is_subagent":session != "root", "is_compaction":part == "compact",
        "finish_reason":"stop"})
}

#[test]
fn bedrock_step_identity_covers_root_recursive_children_and_compaction() {
    let mut usage = native::NativeUsage::default();
    let path = Path::new("/retained/usage.jsonl");
    let rows = [
        bedrock_step("root", "first"),
        bedrock_step("child", "first"),
        bedrock_step("grandchild", "first"),
        bedrock_step("root", "compact"),
    ];
    for row in rows.iter().chain(rows.iter()) {
        usage.ingest(path, row);
    }
    let snapshot = usage.snapshot().unwrap();
    assert_eq!(snapshot.input_tokens, Some(44));
    assert_eq!(snapshot.cache_creation_tokens, Some(68));
    assert_eq!(snapshot.cache_read_tokens, Some(52));
    assert_eq!(snapshot.output_tokens, Some(28));
    assert_eq!(snapshot.rounds, Some(4));
    assert_eq!(snapshot.model.as_deref(), Some("global.amazon.ergo-1.0"));
    assert_eq!(snapshot.usage_unavailable, None);
    // Lifetime fields remain unknown: the 30m class is not Anthropic's 5m.
    assert_eq!(snapshot.cache_creation_5m_tokens, None);
    assert_eq!(snapshot.cache_creation_1h_tokens, None);
}

#[test]
fn bedrock_malformed_classes_are_unknown_and_missing_identity_is_ignored() {
    let path = Path::new("/retained/usage.jsonl");
    for bad in [Value::Null, json!(-1), json!(1.5), json!("17")] {
        let mut usage = native::NativeUsage::default();
        let mut row = bedrock_step("root", "first");
        row["cache_write_tokens"] = bad;
        usage.ingest(path, &row);
        usage.ingest(path, &bedrock_step("root", "second"));
        let snapshot = usage.snapshot().unwrap();
        assert_eq!(snapshot.cache_creation_tokens, None);
        assert_eq!(snapshot.input_tokens, Some(22));
        assert!(snapshot.usage_unavailable.is_some());
    }
    for key in ["session_id", "message_id", "part_id"] {
        let mut usage = native::NativeUsage::default();
        let mut row = bedrock_step("root", "first");
        row.as_object_mut().unwrap().remove(key);
        usage.ingest(path, &row);
        assert!(usage.snapshot().is_none());
    }
}

#[tokio::test]
async fn bedrock_sidecar_replays_into_exact_metered_cost_and_live_capture_can_stop() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "Bedrock usage");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "bedrock", "global.amazon.ergo-1.0", None)
        .unwrap();
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();
    // A retained sidecar is sufficient even if the primary journal was lost.
    let journal = dir.path().join("acp-journal.jsonl");
    let sidecar = dir.path().join("usage.jsonl");
    let root = bedrock_step("root", "first").to_string() + "\n";
    let child = bedrock_step("child", "first").to_string() + "\n";
    std::fs::write(&sidecar, format!("{root}{child}{root}")).unwrap();
    let capture = RunCostCapture::new();
    for restart in [false, false, true] {
        if restart {
            capture.forget(&execution.id);
        }
        capture
            .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
            .await
            .unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        let report = cost_report::build_window_cost_report(0, i64::MAX, &records, true, 0);
        assert_eq!(report.overall.input_tokens, Some(22));
        assert_eq!(report.overall.cache_creation_tokens, Some(34));
        assert_eq!(report.overall.cache_read_tokens, Some(26));
        assert_eq!(report.overall.output_tokens, Some(14));
        assert_eq!(report.overall.total_tokens, 96);
        assert!((report.overall.estimated_usd.unwrap() - 0.00010728).abs() < 1e-12);
        assert_eq!(report.overall.subscription_estimated_usd, None);
        assert!(!report.overall.tokens_partial);
        assert_eq!(report.by_driver[0].label, "bedrock");
        assert!(report.pricing_gaps.is_empty());
        let task_report = cost_report::build_task_cost_report(&task.id, None, "Bedrock", &records, true, 0);
        assert_eq!(task_report.overall, report.overall);
        assert_eq!(task_report.by_execution[0].models, ["global.amazon.ergo-1.0"]);
        let usage = db.usage_records_for_window(0, i64::MAX).unwrap();
        let epoch = usage.runs[0].run_created_at_epoch_s;
        let query = boss_usage_report::UsageRowsQuery::builder()
            .since_epoch_s(epoch - 1)
            .until_epoch_s(epoch + 3600)
            .generated_at_epoch_s(epoch + 3600)
            .capture_start_epoch_s(0)
            .retention_max_age_secs(86_400)
            .build();
        let rows = boss_usage_report::build_usage_rows_report(
            &query,
            &usage,
            Some(&crate::cost_pricing::RateTableUsdEstimator),
        );
        assert_eq!(rows.overall.input_tokens, Some(22));
        assert_eq!(rows.overall.estimated_usd, report.overall.estimated_usd);
        let series_records = db.usage_series_records_for_window(epoch - 1, epoch + 3600).unwrap();
        for dimension in [
            boss_protocol::UsageDimension::Driver,
            boss_protocol::UsageDimension::Model,
        ] {
            let query = boss_usage_report::UsageSeriesQuery::builder()
                .since_epoch_s(epoch - 1)
                .until_epoch_s(epoch + 3600)
                .generated_at_epoch_s(epoch + 3600)
                .capture_start_epoch_s(0)
                .completed_at_start_epoch_s(0)
                .retention_max_age_secs(86_400)
                .group_by(dimension)
                .build();
            let series = boss_usage_report::build_usage_series_report(
                &query,
                &series_records,
                Some(&crate::cost_pricing::RateTableUsdEstimator),
            );
            let cell = &series.buckets[0].cells[0];
            assert_eq!(cell.measurement.input_tokens, Some(22));
            assert_eq!(cell.measurement.cache_creation_tokens, Some(34));
            assert_eq!(cell.measurement.estimated_usd, report.overall.estimated_usd);
        }
    }
    db.set_metadata("bedrock_usage_capture", "false").unwrap();
    std::fs::write(&sidecar, &root).unwrap();
    assert!(
        !capture
            .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
            .await
            .unwrap()
    );
    assert_eq!(
        db.cost_records_for_window(0, i64::MAX).unwrap()[0].output_tokens,
        Some(14)
    );
    db.set_metadata("bedrock_usage_capture", "true").unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
        .await
        .unwrap();
    // Truncation replaces the previous total rather than accumulating it.
    assert_eq!(
        db.cost_records_for_window(0, i64::MAX).unwrap()[0].output_tokens,
        Some(7)
    );
}

fn parse(text: &str) -> RunCostSnapshot {
    let mut accumulator = CostAccumulator::default();
    for line in text.lines().chain(text.lines()) {
        accumulator.ingest(
            Path::new("/transcript.jsonl"),
            &serde_json::from_str(line).unwrap(),
            false,
        );
    }
    accumulator.snapshot().unwrap()
}

#[test]
fn captured_grok_turns_include_cancelled_usage_without_double_counting() {
    let snapshot = parse(GROK);
    assert_eq!(snapshot.input_tokens, Some(2486));
    assert_eq!(snapshot.cache_read_tokens, Some(24576));
    assert_eq!(snapshot.output_tokens, Some(115));
    assert_eq!(snapshot.cache_creation_tokens, None);
    assert_eq!(snapshot.cache_creation_5m_tokens, None);
    assert_eq!(snapshot.cache_creation_1h_tokens, None);
    assert_eq!(snapshot.agent_active_ms, None);
    assert_eq!(snapshot.rounds, Some(2));
    assert_eq!(snapshot.model.as_deref(), Some("grok-4.5-build"));
    assert_eq!(snapshot.usage_unavailable, None);
}

#[test]
fn captured_agy_steps_report_fresh_input_and_unknown_cache_creation() {
    let snapshot = parse(AGY);
    assert_eq!(snapshot.input_tokens, Some(20570));
    assert_eq!(snapshot.cache_read_tokens, Some(8101));
    assert_eq!(snapshot.output_tokens, Some(109));
    assert_eq!(snapshot.cache_creation_tokens, None);
    assert_eq!(snapshot.agent_active_ms, None);
    assert_eq!(snapshot.rounds, Some(3));
    assert_eq!(snapshot.model.as_deref(), Some("gemini-3.8-flash-low"));
    assert_eq!(snapshot.usage_unavailable, None);
}

#[test]
fn captured_antigravity_claude_steps_keep_native_usage_and_model_identity() {
    for (fixture, model, input, cached, output) in [
        (
            include_str!(env!("AGY_CLAUDE_SONNET_CAPTURE")),
            "claude-sonnet-5-5-high",
            7603,
            53490,
            422,
        ),
        (
            include_str!(env!("AGY_CLAUDE_OPUS_CAPTURE")),
            "claude-opus-5-5-high",
            7582,
            53424,
            427,
        ),
    ] {
        // parse replays each capture twice; step identity must prevent doubling.
        let snapshot = parse(fixture);
        assert_eq!(snapshot.model.as_deref(), Some(model));
        assert!(!snapshot.model_mixed);
        assert_eq!(snapshot.input_tokens, Some(input));
        assert_eq!(snapshot.cache_read_tokens, Some(cached));
        assert_eq!(snapshot.output_tokens, Some(output));
        assert_eq!(snapshot.rounds, Some(4));
        assert_eq!(snapshot.cache_creation_tokens, None);
        assert_eq!(snapshot.cache_creation_5m_tokens, None);
        assert_eq!(snapshot.cache_creation_1h_tokens, None);
        assert_eq!(snapshot.agent_active_ms, None);
        assert_eq!(snapshot.usage_unavailable, None);
    }
}

#[test]
fn absent_invalid_and_partial_usage_remain_unknown() {
    for text in [
        json!({"type":"PLANNER_RESPONSE", "step_index":1}).to_string(),
        json!({"type":"PLANNER_RESPONSE", "step_index":1, "input_tokens":-1,
            "output_tokens":"20", "cache_read_tokens":null})
        .to_string(),
        json!({"method":"_x.ai/session/update","params":{"update":{
            "sessionUpdate":"turn_completed","prompt_id":"missing"}}})
        .to_string(),
        json!({"method":"_x.ai/session/update","params":{"update":{
            "sessionUpdate":"turn_completed","prompt_id":"invalid",
            "usage":{"inputTokens":2,"cachedReadTokens":3}}}})
        .to_string(),
    ] {
        let snapshot = parse(&text);
        assert_eq!(snapshot.input_tokens, None);
        assert_eq!(snapshot.output_tokens, None);
        assert!(snapshot.usage_unavailable.is_some());
    }
    let snapshot = parse(&format!(
        "{AGY}{}\n",
        json!({"type":"PLANNER_RESPONSE", "step_index":99})
    ));
    assert_eq!(
        snapshot.input_tokens, None,
        "a partial sum is not a complete run measurement"
    );
    assert_eq!(snapshot.rounds, Some(4));
}

#[test]
fn step_revisions_replace_usage_and_separate_transcripts_do_not_collide() {
    let mut accumulator = CostAccumulator::default();
    let mut step = json!({"type":"PLANNER_RESPONSE", "source":"MODEL", "step_index":1,
        "input_tokens":10, "output_tokens":0, "cache_read_tokens":0, "model":"first"});
    accumulator.ingest(Path::new("/one"), &step, false);
    step["output_tokens"] = json!(3);
    accumulator.ingest(Path::new("/one"), &step, false);
    step["model"] = json!("second");
    accumulator.ingest(Path::new("/two"), &step, false);
    let snapshot = accumulator.snapshot().unwrap();
    assert_eq!(snapshot.input_tokens, Some(20));
    assert_eq!(snapshot.output_tokens, Some(6));
    assert_eq!(snapshot.cache_read_tokens, Some(0));
    assert_eq!(snapshot.model, None);
    assert_eq!(snapshot.rounds, Some(2));
}

fn grok_turn(prompt_id: &str, usage: serde_json::Value) -> String {
    json!({"method":"_x.ai/session/update","params":{"update":{
        "sessionUpdate":"turn_completed","prompt_id":prompt_id,
        "usage":usage}}})
    .to_string()
}

fn record_from_snapshot(run_id: &str, snapshot: RunCostSnapshot) -> CostRunRecord {
    CostRunRecord::builder()
        .run_id(run_id)
        .execution_id("exec_1")
        .work_item_id("task_1")
        .work_item_name("t")
        .execution_kind("chore_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(1)
        .maybe_input_tokens(snapshot.input_tokens)
        .maybe_output_tokens(snapshot.output_tokens)
        .maybe_cache_creation_tokens(snapshot.cache_creation_tokens)
        .maybe_cache_read_tokens(snapshot.cache_read_tokens)
        .maybe_usage_unavailable(snapshot.usage_unavailable)
        .build()
}

fn fully_measured_claude_run() -> CostRunRecord {
    CostRunRecord::builder()
        .run_id("run_claude")
        .execution_id("exec_1")
        .work_item_id("task_1")
        .work_item_name("t")
        .execution_kind("chore_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(1)
        .input_tokens(100)
        .output_tokens(40)
        .cache_creation_tokens(10)
        .cache_read_tokens(5)
        .build()
}

#[test]
fn grok_turn_without_input_still_reports_known_output_and_cache_read() {
    let snapshot = parse(&grok_turn("partial", json!({"outputTokens":50,"cachedReadTokens":20})));
    assert_eq!(snapshot.input_tokens, None);
    assert_eq!(snapshot.output_tokens, Some(50));
    assert_eq!(snapshot.cache_read_tokens, Some(20));
    assert_eq!(snapshot.cache_creation_tokens, None);
    assert_eq!(snapshot.agent_active_ms, None);
    let records = [record_from_snapshot("run_partial", snapshot)];
    let report = cost_report::build_window_cost_report(0, i64::MAX, &records, false, 0);
    assert_eq!(report.overall.runs_measured, 1);
    assert_eq!(report.overall.runs_unmeasured, 0);
    assert_eq!(report.overall.input_tokens, None);
    assert_eq!(report.overall.output_tokens, Some(50));
    assert_eq!(report.overall.cache_creation_tokens, None);
    assert_eq!(report.overall.cache_read_tokens, Some(20));
    assert!(report.overall.tokens_partial);
    assert_eq!(report.overall.total_tokens, 70);
    let top = cost_report::build_top_cost_report(0, i64::MAX, 10, &records, false, 0);
    assert_eq!(top.rows.len(), 1);
    assert_eq!(top.rows[0].total_tokens, 70);
    assert!(top.rows[0].tokens_partial);
    assert_eq!(top.excluded_unmeasured_count, 0);
}

#[test]
fn grok_partial_turn_mixed_with_complete_run_keeps_known_as_partial_sums() {
    let partial = record_from_snapshot(
        "run_partial",
        parse(&grok_turn("partial", json!({"outputTokens":50,"cachedReadTokens":20}))),
    );
    let records = vec![fully_measured_claude_run(), partial];
    let report = cost_report::build_window_cost_report(0, i64::MAX, &records, false, 0);
    assert_eq!(report.overall.runs_measured, 2);
    assert_eq!(report.overall.input_tokens, None);
    assert_eq!(report.overall.output_tokens, Some(90));
    assert_eq!(report.overall.cache_creation_tokens, None);
    assert_eq!(report.overall.cache_read_tokens, Some(25));
    assert!(report.overall.tokens_partial);
    assert_eq!(report.overall.total_tokens, 225);
    let top = cost_report::build_top_cost_report(0, i64::MAX, 10, &records, false, 0);
    assert_eq!(top.rows.len(), 2);
    assert_eq!(top.rows[0].run_id, "run_claude");
    assert_eq!(top.rows[0].total_tokens, 155);
    assert_eq!(top.rows[1].run_id, "run_partial");
    assert_eq!(top.rows[1].total_tokens, 70);
}

#[tokio::test]
async fn completed_native_runs_are_durable_and_reported_by_driver() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let capture = RunCostCapture::new();
    for (driver, fixture, model) in [("grok", GROK, "grok-4.5-build"), ("agy", AGY, "gemini-3.8-flash-low")] {
        let task = create_test_chore(&db, &product, driver);
        let execution = create_ready_chore_execution(&db, &task.id);
        db.record_execution_launch_config(&execution.id, driver, model, None)
            .unwrap();
        db.create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&execution.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();
        let path = dir.path().join(format!("{driver}.jsonl"));
        std::fs::write(&path, fixture).unwrap();
        for _ in 0..2 {
            capture
                .capture_and_persist(&db, &execution.id, &path, None)
                .await
                .unwrap();
        }
        // Replaying after an engine restart is also assignment, not addition.
        capture.forget(&execution.id);
        capture
            .capture_and_persist(&db, &execution.id, &path, None)
            .await
            .unwrap();
    }
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|row| row.run_status == "completed" && row.usage_unavailable.is_none())
    );
    let report = crate::cost_report::build_window_cost_report(0, i64::MAX, &records, true, 0);
    assert_eq!(report.by_driver.len(), 2);
    for (driver, total) in [("grok", 27177), ("agy", 28780)] {
        let bucket = report.by_driver.iter().find(|bucket| bucket.label == driver).unwrap();
        assert_eq!(bucket.measurement.total_tokens, total);
        assert_eq!(bucket.measurement.runs_measured, 1);
        assert_eq!(bucket.measurement.cache_creation_tokens, None);
        assert!(bucket.measurement.tokens_partial);
        assert_eq!(bucket.measurement.estimated_usd, None);
    }
    // Fixture models are not in the rate table, so they remain unknown-model
    // gaps. Missing cache writes alone do not make grok or agy runs tokens_incomplete.
    assert_eq!(report.pricing_gaps, ["gemini-3.8-flash-low", "grok-4.5-build"]);
    assert!(report.overall.estimated_usd_partial);
    assert_eq!(report.overall.unpriced_tokens, Some(55957));
    assert_eq!(report.overall.total_tokens, 55957);
    assert_eq!(
        serde_json::to_value(&report).unwrap()["overall"]["cache_creation_tokens"],
        serde_json::Value::Null
    );
}

#[test]
fn native_capture_shape_prices_subscription_models_with_unreported_cache_writes() {
    for (driver, snapshot, model) in [
        ("grok", parse(GROK), "grok-4.6-build"),
        ("agy", parse(AGY), "gemini-4-neon-high"),
        (
            "agy-3p",
            parse(include_str!(env!("AGY_CLAUDE_SONNET_CAPTURE"))),
            "claude-sonnet-5-5-high",
        ),
    ] {
        let mut record = record_from_snapshot("run_native", snapshot);
        record.driver = Some(driver.to_owned());
        record.model = Some(model.to_owned());
        assert_eq!(record.cache_creation_tokens, None, "{driver}");
        let report = cost_report::build_window_cost_report(0, i64::MAX, &[record], true, 0);
        assert!(report.overall.estimated_usd.is_some(), "{driver} {model}");
        assert_eq!(report.overall.cache_creation_tokens, None, "{driver}");
        assert!(
            report
                .overall
                .pricing_notes
                .iter()
                .any(|s| s == "API-equivalent estimate (subscription driver)"),
            "{driver}: {:?}",
            report.overall.pricing_notes
        );
        assert!(
            report
                .overall
                .pricing_notes
                .iter()
                .any(|s| s.contains("cache writes were not reported")),
            "{driver}: {:?}",
            report.overall.pricing_notes
        );
        assert!(!report.overall.estimated_usd_partial, "{driver}");
        assert!(report.pricing_gaps.is_empty(), "{driver}: {:?}", report.pricing_gaps);
        assert_eq!(report.overall.subscription_estimated_usd, report.overall.estimated_usd);
    }
}

#[tokio::test]
async fn missing_usage_is_visible_and_a_late_measurement_clears_the_reason() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "missing usage");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "agy", "gemini-3.8-flash-low", None)
        .unwrap();
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert!(
        records[0].usage_unavailable.is_some(),
        "even a missing transcript is visible"
    );
    let path = dir.path().join("usage.jsonl");
    std::fs::write(&path, "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":1}\n").unwrap();
    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    let report = crate::cost_report::build_window_cost_report(0, i64::MAX, &records, true, 0);
    assert_eq!(report.overall.runs_unmeasured, 1);
    assert_eq!(report.overall.runs_zero, 0);
    assert_eq!(report.overall.input_tokens, None);
    assert_eq!(report.overall.usage_unavailable.len(), 1);
    std::fs::write(&path, AGY).unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records[0].input_tokens, Some(20570));
    assert_eq!(records[0].usage_unavailable, None);
    std::fs::write(&path, "").unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records[0].input_tokens, None);
    assert!(
        records[0].usage_unavailable.is_some(),
        "truncation must not erase the missing-usage reason"
    );
}

#[tokio::test]
async fn model_less_agy_snapshots_keep_the_launch_model_until_observed_or_mixed() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "launch model");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "agy", "gemini-launch", None)
        .unwrap();
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();
    let path = dir.path().join("agy.jsonl");
    let capture = RunCostCapture::new();
    let step = |index: i64, model: Option<&str>| {
        let mut value = json!({"type":"PLANNER_RESPONSE","source":"MODEL","step_index":index,
            "input_tokens":10,"output_tokens":5,"cache_read_tokens":0});
        if let Some(model) = model {
            value["model"] = json!(model);
        }
        format!("{value}\n")
    };
    let model_of_report = |db: &crate::work::WorkDb| {
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        let report = crate::cost_report::build_window_cost_report(0, i64::MAX, &records, true, 0);
        (
            records[0].model.clone(),
            report
                .by_model
                .iter()
                .map(|bucket| bucket.label.clone())
                .collect::<Vec<_>>(),
        )
    };

    // Model-less full replacement stores NULL; readers fall back to the launch
    // model (so pricing and grouping agree) and flag `model_from_launch_tuple`.
    std::fs::write(&path, step(1, None)).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let (model, labels) = model_of_report(&db);
    assert_eq!(model, None, "inferred model is not persisted as if observed");
    assert_eq!(labels, vec!["gemini-launch".to_owned()]);
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(
        boss_usage_report::priceable_run_model(records[0].model.as_deref(), records[0].execution_model.as_deref()),
        Some("gemini-launch"),
        "a model-less native full-replacement run is priced at the launch model"
    );

    // Live-tail: an observed step appended to the same capture replaces the
    // launch-model fallback while keeping the earlier model-less row.
    let mut live_tail = std::fs::read_to_string(&path).unwrap();
    live_tail.push_str(&step(2, Some("gemini-observed")));
    std::fs::write(&path, live_tail).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let (model, labels) = model_of_report(&db);
    assert_eq!(model.as_deref(), Some("gemini-observed"));
    assert_eq!(labels, vec!["gemini-observed".to_owned()]);

    // An observed model takes precedence over the launch model.
    std::fs::write(&path, step(1, Some("gemini-observed"))).unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(model_of_report(&db).0.as_deref(), Some("gemini-observed"));

    // Mixed observed models store the mixed sentinel rather than reverting to the launch model.
    std::fs::write(
        &path,
        format!("{}{}", step(1, Some("gemini-observed")), step(2, Some("gemini-other"))),
    )
    .unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let (mixed_model, _) = model_of_report(&db);
    assert_eq!(mixed_model.as_deref(), Some(boss_protocol::MIXED_MODEL_SENTINEL));
    let mixed_records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(
        boss_usage_report::priceable_run_model(
            mixed_records[0].model.as_deref(),
            mixed_records[0].execution_model.as_deref()
        ),
        None,
        "mixed-model runs stay unpriced"
    );

    // A model-less row alongside one observed model keeps the observed model.
    std::fs::write(&path, format!("{}{}", step(1, None), step(2, Some("gemini-observed")))).unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(model_of_report(&db).0.as_deref(), Some("gemini-observed"));
    let mut appended = std::fs::read_to_string(&path).unwrap();
    appended.push_str(&step(3, None));
    std::fs::write(&path, appended).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(model_of_report(&db).0.as_deref(), Some("gemini-observed"));

    // A Grok turn spread across several models clears the launch model.
    let grok = json!({"method":"session/update","params":{"update":{
        "sessionUpdate":"turn_completed","prompt_id":"p1",
        "usage":{"inputTokens":10,"cachedReadTokens":0,"outputTokens":5,"modelCalls":2,
            "modelUsage":{"grok-a":{},"grok-b":{}}}}}});
    std::fs::write(&path, format!("{grok}\n")).unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(
        model_of_report(&db).0.as_deref(),
        Some(boss_protocol::MIXED_MODEL_SENTINEL)
    );
}

#[tokio::test]
async fn captured_kiro_fixture_folds_overlapping_records_across_resume_and_replay_with_null_tokens() {
    use boss_engine_storage_values::provider_credits::{
        ProviderCreditBasis, ProviderCreditPortion, ProviderCreditSource, ProviderCreditUnit,
    };

    let (_db_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "kiro captured credits");
    let execution = create_ready_chore_execution(&db, &chore.id);
    db.record_execution_launch_config(
        &execution.id,
        "kiro",
        "claude-sonnet-5.5",
        Some(boss_protocol::EffortLevel::Small),
    )
    .unwrap();
    let (_, run) = db
        .start_execution_run(&execution.id, "w", "repo", "l", "ws", "/tmp/ws")
        .unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions").join("ws-key").join("kiro-sess-1");
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("messages.jsonl");
    let lines: Vec<&str> = KIRO.lines().collect();

    let capture = RunCostCapture::new();

    // Turn 1 only, before any cumulative session_usage: overlapping
    // turn_completion + metadata.meteringUsage + usage_summary fold to one turn.
    std::fs::write(&path, format!("{}\n", lines[..4].join("\n"))).unwrap();
    assert!(
        capture
            .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
            .await
            .unwrap()
    );
    let after_turn1 = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert_eq!(after_turn1.unit, ProviderCreditUnit::KiroCredit);
    assert!((after_turn1.main.unwrap() - 0.05240020187396351).abs() < 1e-12);
    assert_eq!(after_turn1.auxiliary, None, "unrecorded portions stay unknown");
    assert_eq!(after_turn1.delegated, None, "unrecorded portions stay unknown");
    assert_eq!(after_turn1.basis, Some(ProviderCreditBasis::TurnSum));
    let rows_turn1 = db.provider_credit_rows(&run.id).unwrap();
    assert_eq!(rows_turn1.len(), 1);
    assert_eq!(rows_turn1[0].entry.source, ProviderCreditSource::UsageSummary);
    assert_eq!(rows_turn1[0].cli_version.as_deref(), Some("3.8.1"));

    // Resume through turn 2 (with 1-ULP float difference + cumulative session_usage).
    std::fs::write(&path, format!("{}\n", lines[..8].join("\n"))).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    let after_turn2 = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert!((after_turn2.main.unwrap() - 0.06481525749585405).abs() < 1e-12);
    assert_eq!(after_turn2.basis, Some(ProviderCreditBasis::SessionCumulative));
    assert_eq!(after_turn2.auxiliary, None);

    // Append turn 3 + creditSplit cumulative breakdown.
    std::fs::write(&path, KIRO).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    let after_turn3 = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert!((after_turn3.main.unwrap() - 0.0891193294527363).abs() < 1e-12);
    assert!((after_turn3.auxiliary.unwrap() - 0.0058450264013267).abs() < 1e-12);
    assert_eq!(after_turn3.delegated, Some(0.0));
    assert_eq!(after_turn3.basis, Some(ProviderCreditBasis::SessionCumulative));

    // Engine restart replay: forgetting the in-memory tail and re-ingesting the
    // entire transcript must be idempotent and keep every token column NULL.
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(db.run_provider_credits(&run.id).unwrap().unwrap(), after_turn3);

    let stored_rows = db.provider_credit_rows(&run.id).unwrap();
    // 3 cumulative portions (main, auxiliary, delegated) + 3 distinct turns.
    assert_eq!(stored_rows.len(), 6);
    assert!(
        stored_rows
            .iter()
            .filter(|row| row.turn_id.is_none())
            .all(|row| row.entry.source == ProviderCreditSource::CreditSplit
                && row.cli_version.as_deref() == Some("3.8.1"))
    );
    assert!(
        stored_rows
            .iter()
            .filter(|row| row.turn_id.is_some())
            .all(|row| row.entry.source == ProviderCreditSource::UsageSummary
                && row.entry.portion == ProviderCreditPortion::Main)
    );

    let cost_records = db.cost_records_for_work_item(&chore.id).unwrap();
    assert_eq!(cost_records.len(), 1);
    let record = &cost_records[0];
    assert_eq!(record.model.as_deref(), Some("claude-sonnet-5.5"));
    assert_eq!(
        (
            record.input_tokens,
            record.output_tokens,
            record.cache_creation_tokens,
            record.cache_read_tokens
        ),
        (None, None, None, None),
        "token classes must stay SQL NULL (unknown), never 0 or context estimates"
    );
    assert_eq!(record.provider_credits.as_ref(), Some(&after_turn3));

    // Truncation replaces obsolete rows instead of keeping stale creditSplit data.
    std::fs::write(
        &path,
        format!(
            "{}\n",
            json!({
                "id": "truncated-usage",
                "payload": {
                    "type": "usage_summary",
                    "sessionId": "kiro-sess-1",
                    "turnId": "turn-fresh",
                    "promptTurnSummaries": [{"unit": "credit", "usage": 0.015}]
                }
            })
        ),
    )
    .unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    let after_truncation = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert!((after_truncation.main.unwrap() - 0.015).abs() < 1e-12);
    assert_eq!(after_truncation.auxiliary, None);
    assert_eq!(after_truncation.delegated, None);
    assert_eq!(after_truncation.basis, Some(ProviderCreditBasis::TurnSum));
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 1);
}

#[tokio::test]
async fn kiro_partial_portions_and_sibling_session_json_stay_separate_and_contained() {
    use boss_engine_storage_values::provider_credits::{ProviderCreditPortion, ProviderCreditSource};

    let (_db_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "kiro partial portions");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let (_, run) = db
        .start_execution_run(&execution.id, "w", "repo", "l", "ws", "/tmp/ws")
        .unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions").join("ws-key").join("sess-partial");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(
        session_dir.join("session.json"),
        serde_json::to_string(&json!({
            "sessionId": "sess-partial",
            "modelId": "claude-opus-5.5",
            "_meta": {"kiro": {"cliVersion": "3.8.1"}}
        }))
        .unwrap(),
    )
    .unwrap();
    let path = session_dir.join("messages.jsonl");
    // Only auxiliary and delegated recorded (main absent/null): main stays None.
    std::fs::write(
        &path,
        format!(
            "{}\n",
            json!({
                "id": "partial-split",
                "payload": {
                    "type": "session_metadata",
                    "key": "creditSplit",
                    "value": {"main": null, "auxiliary": 0.0042, "delegated": 0.011}
                }
            })
        ),
    )
    .unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();

    let credits = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert_eq!(credits.main, None);
    assert_eq!(credits.basis, None);
    assert!((credits.auxiliary.unwrap() - 0.0042).abs() < 1e-12);
    assert!((credits.delegated.unwrap() - 0.011).abs() < 1e-12);

    let rows = db.provider_credit_rows(&run.id).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.session_id == "sess-partial"
        && row.cli_version.as_deref() == Some("3.8.1")
        && row.entry.source == ProviderCreditSource::CreditSplit));
    assert!(
        rows.iter()
            .any(|row| row.entry.portion == ProviderCreditPortion::Auxiliary)
    );
    assert!(
        rows.iter()
            .any(|row| row.entry.portion == ProviderCreditPortion::Delegated)
    );

    let cost_records = db.cost_records_for_work_item(&chore.id).unwrap();
    assert_eq!(cost_records[0].model.as_deref(), Some("claude-opus-5.5"));
    assert_eq!(cost_records[0].input_tokens, None);
}

#[tokio::test]
async fn kiro_verbatim_native_fixture_derives_session_id_from_transcript_path() {
    use boss_engine_storage_values::provider_credits::{ProviderCreditBasis, ProviderCreditSource, ProviderCreditUnit};

    let (_db_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "kiro verbatim native");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let (_, run) = db
        .start_execution_run(&execution.id, "w", "repo", "l", "ws", "/tmp/ws")
        .unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions").join("ws-key").join("path-derived-sess");
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("messages.jsonl");
    std::fs::write(&path, KIRO_NATIVE).unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();

    let credits = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert_eq!(credits.unit, ProviderCreditUnit::KiroCredit);
    assert!((credits.main.unwrap() - 0.0891193294527363).abs() < 1e-12);
    assert!((credits.auxiliary.unwrap() - 0.0058450264013267).abs() < 1e-12);
    assert_eq!(credits.delegated, Some(0.0));
    assert_eq!(credits.basis, Some(ProviderCreditBasis::SessionCumulative));

    let rows = db.provider_credit_rows(&run.id).unwrap();
    assert_eq!(rows.len(), 4);
    assert!(
        rows.iter().all(|row| row.session_id == "path-derived-sess"),
        "all rows must inherit session id from parent directory of messages.jsonl: {rows:?}"
    );
    assert!(rows.iter().any(
        |row| row.turn_id.as_deref() == Some("turn-read") && row.entry.source == ProviderCreditSource::UsageSummary
    ));
}

#[test]
fn kiro_turn_completion_without_turn_id_does_not_double_count_usage_summary() {
    let mut accumulator = CostAccumulator::default();
    let path = Path::new("/tmp/sessions/ws/kiro-sess/messages.jsonl");
    // Envelope `id` is a per-record event id, not a turn identity; lacking
    // turnId/executionId/promptId it must be skipped rather than keyed by `id`.
    accumulator.ingest(
        path,
        &json!({
            "id": "event-stream-1",
            "payload": {
                "type": "turn_completion",
                "credits": 0.05
            }
        }),
        false,
    );
    accumulator.ingest(
        path,
        &json!({
            "id": "event-summary-1",
            "payload": {
                "type": "usage_summary",
                "turnId": "turn-1",
                "promptTurnSummaries": [{"unit": "credit", "usage": 0.05}]
            }
        }),
        false,
    );
    let records = accumulator.provider_credit_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].turn_id.as_deref(), Some("turn-1"));
    assert_eq!(records[0].amounts.len(), 1);
    assert!((records[0].amounts[0].amount - 0.05).abs() < 1e-12);
}

#[test]
fn kiro_credit_parser_rejects_unmeasured_shapes_and_unitless_usage() {
    let mut accumulator = CostAccumulator::default();
    let path = Path::new("/tmp/sessions/ws/kiro-sess/messages.jsonl");
    for record in [
        json!({"id": "u1", "payload": {"type": "usage_summary", "turnId": "t1", "usage": 42}}),
        json!({"id": "u2", "payload": {"type": "usage_summary", "turnId": "t1", "credits": 42}}),
        json!({"id": "u3", "payload": {"type": "usage_summary", "turnId": "t1", "promptTurnSummaries": [{"unit": "tokens", "usage": 42}]}}),
        json!({"id": "u4", "payload": {"type": "usage_summary", "turnId": "t1", "promptTurnSummaries": [{"unit": "kiro_credit", "usage": 42}]}}),
        json!({"id": "u5", "payload": {"type": "usage_summary", "turnId": "t1", "promptTurnSummaries": [{"unit": "credit", "amount": 42}]}}),
        json!({"id": "u6", "payload": {"type": "turn_completion", "turnId": "t1", "usage": 42}}),
        json!({"id": "u7", "payload": {"type": "turn_completion", "turnId": "t1", "credit_split": {"main": 1.0}}}),
        json!({"id": "u8", "payload": {"type": "turn_completion", "turnId": "t1", "split": {"main": 1.0}}}),
        json!({"id": "u9", "payload": {"type": "turn_completion", "turnId": "t1", "totalCredits": 1.0}}),
        json!({"id": "u10", "payload": {"type": "session_usage", "credits": {"amount": 1.0}}}),
        json!({"id": "u11", "payload": {"type": "metadata", "turnId": "t1", "meteringUsage": [{"unit": "percent", "usage": 57.7}]}}),
        json!({"id": "u12", "payload": {"type": "metadata", "turnId": "t1", "meteringUsage": [{"unit": "credit", "value": 1.0}]}}),
    ] {
        accumulator.ingest(path, &record, false);
    }
    assert!(
        accumulator.provider_credit_records().is_empty(),
        "unmeasured shapes and unit-less usage must not be parsed as credits"
    );
}

#[tokio::test]
async fn kiro_credit_replacement_survives_restart_for_truncated_and_empty_transcripts() {
    use boss_engine_storage_values::provider_credits::ProviderCreditBasis;

    let (_db_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "kiro restart replacement");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let (_, run) = db
        .start_execution_run(&execution.id, "w", "repo", "l", "ws", "/tmp/ws")
        .unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions").join("ws-key").join("kiro-sess-1");
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("messages.jsonl");
    std::fs::write(&path, KIRO).unwrap();

    // Initial full capture.
    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 6);

    // Simulate engine restart (fresh RunCostCapture) after transcript truncation
    // to a smaller non-empty transcript: stale cumulative/aux/delegated rows
    // must be removed, matching live truncation.
    let restarted = RunCostCapture::new();
    std::fs::write(
        &path,
        format!(
            "{}\n",
            json!({
                "id": "truncated-usage",
                "payload": {
                    "type": "usage_summary",
                    "sessionId": "kiro-sess-1",
                    "turnId": "turn-fresh",
                    "promptTurnSummaries": [{"unit": "credit", "usage": 0.015}]
                }
            })
        ),
    )
    .unwrap();
    restarted
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    let after_restart_truncate = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert!((after_restart_truncate.main.unwrap() - 0.015).abs() < 1e-12);
    assert_eq!(after_restart_truncate.auxiliary, None);
    assert_eq!(after_restart_truncate.delegated, None);
    assert_eq!(after_restart_truncate.basis, Some(ProviderCreditBasis::TurnSum));
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 1);

    // An unreadable/missing transcript on a fresh tail must NEVER clear
    // persisted credits.
    let restarted_unreadable = RunCostCapture::new();
    let missing = session_dir.join("missing.jsonl");
    assert!(
        restarted_unreadable
            .capture_and_persist(&db, &execution.id, &missing, Some(dir.path()))
            .await
            .is_err()
    );
    assert_eq!(
        db.run_provider_credits(&run.id).unwrap().unwrap(),
        after_restart_truncate
    );

    // Simulate engine restart after truncation to a verified-empty transcript:
    // persisted credit rows and headline columns must be cleared.
    let restarted_empty = RunCostCapture::new();
    std::fs::write(&path, "").unwrap();
    restarted_empty
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(db.run_provider_credits(&run.id).unwrap(), None);
    assert!(db.provider_credit_rows(&run.id).unwrap().is_empty());
}

#[tokio::test]
async fn kiro_credit_replacement_survives_transient_db_failure_for_nonempty_and_empty_truncation() {
    use boss_engine_storage_values::provider_credits::ProviderCreditBasis;

    let (_db_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "kiro transient retry");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let (_, run) = db
        .start_execution_run(&execution.id, "w", "repo", "l", "ws", "/tmp/ws")
        .unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions").join("ws-key").join("kiro-sess-1");
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("messages.jsonl");
    std::fs::write(&path, KIRO).unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 6);

    // 1. Non-empty truncation + transient DB failure after poll detected truncation.
    std::fs::write(
        &path,
        format!(
            "{}\n",
            json!({
                "id": "truncated-usage",
                "payload": {
                    "type": "usage_summary",
                    "sessionId": "kiro-sess-1",
                    "turnId": "turn-retry",
                    "promptTurnSummaries": [{"unit": "credit", "usage": 0.022}]
                }
            })
        ),
    )
    .unwrap();
    capture.set_credit_sync_blocked_for_test(true);
    let err = capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap_err();
    assert!(err.is_transient(), "expected transient error, got {err}");
    // Stale rows are still present until retry commits.
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 6);

    // Retry with no new file change: pending replacement must still flush.
    capture.set_credit_sync_blocked_for_test(false);
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    let after_retry = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert!((after_retry.main.unwrap() - 0.022).abs() < 1e-12);
    assert_eq!(after_retry.auxiliary, None);
    assert_eq!(after_retry.delegated, None);
    assert_eq!(after_retry.basis, Some(ProviderCreditBasis::TurnSum));
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 1);

    // 2. Empty truncation + transient DB failure after poll detected truncation.
    std::fs::write(&path, "").unwrap();
    capture.set_credit_sync_blocked_for_test(true);
    let err = capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap_err();
    assert!(err.is_transient(), "expected transient error, got {err}");
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 1);

    capture.set_credit_sync_blocked_for_test(false);
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(db.run_provider_credits(&run.id).unwrap(), None);
    assert!(db.provider_credit_rows(&run.id).unwrap().is_empty());
}

// Recorded redacted transcripts reused for completed/stopped paths:
// `claude_2_1_336_tui.jsonl`, `claude_2_1_336_aborted.jsonl`, `codex_0_169_complete.jsonl`,
// `codex_0_169_aborted.jsonl`, `grok_turns.jsonl`. The `*_synthetic_failed.jsonl` /
// `agy_synthetic_stopped.jsonl` siblings are hand-authored dialect rows, not
// captured sessions, so failed/cancelled shapes can be asserted without a live
// provider run. There is no recorded `usage.json` sidecar in-tree; sidecar tests
// below are synthetic JSON whose `turnId` matches the recorded Grok `prompt_id`
// in `grok_turns.jsonl`.
const CLAUDE_COMPLETED: &str = include_str!("testdata/claude_2_1_336_tui.jsonl");
const CLAUDE_STOPPED: &str = include_str!("testdata/claude_2_1_336_aborted.jsonl");
const CLAUDE_FAILED: &str = include_str!("testdata/claude_synthetic_failed.jsonl");
const CODEX_COMPLETED: &str = include_str!("testdata/codex_0_169_complete.jsonl");
const CODEX_STOPPED: &str = include_str!("testdata/codex_0_169_aborted.jsonl");
const CODEX_FAILED: &str = include_str!("testdata/codex_synthetic_failed.jsonl");
const GROK_FAILED: &str = include_str!("testdata/grok_synthetic_failed.jsonl");
const AGY_FAILED: &str = include_str!("testdata/agy_synthetic_failed.jsonl");
const AGY_STOPPED: &str = include_str!("testdata/agy_synthetic_stopped.jsonl");

#[test]
fn completed_failed_and_stopped_fixtures_capture_usage_and_cache_nulls_for_all_drivers() {
    // Claude: completed, failed (with trailing `<synthetic>` error placeholder),
    // and stopped runs all record real model tokens and measured `0` cache writes.
    let claude_done = parse(CLAUDE_COMPLETED);
    assert_eq!(claude_done.input_tokens, Some(1));
    assert_eq!(claude_done.output_tokens, Some(2));
    assert_eq!(claude_done.cache_creation_tokens, Some(0));
    assert_eq!(claude_done.cache_read_tokens, Some(0));
    assert_eq!(claude_done.rounds, Some(1));

    let claude_failed = parse(CLAUDE_FAILED);
    assert_eq!(claude_failed.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(claude_failed.input_tokens, Some(420));
    // `output_tokens` (95) includes `output_tokens_details.thinking_tokens` (41).
    assert_eq!(claude_failed.output_tokens, Some(95));
    assert_eq!(claude_failed.cache_creation_tokens, Some(0));
    assert_eq!(claude_failed.cache_read_tokens, Some(12_800));
    // Trailing `<synthetic>` 529 placeholder is not counted as a model call.
    assert_eq!(claude_failed.rounds, Some(1));

    let claude_stopped = parse(CLAUDE_STOPPED);
    assert_eq!(claude_stopped.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(claude_stopped.input_tokens, Some(1));
    assert_eq!(claude_stopped.output_tokens, Some(2));
    assert_eq!(claude_stopped.cache_creation_tokens, Some(0));
    assert_eq!(claude_stopped.rounds, Some(1));

    // Codex: completed, failed, and stopped runs all record tokens while
    // OpenAI's unreported cache writes stay `None` (`NULL`), never `0`.
    let codex_done = parse(CODEX_COMPLETED);
    assert_eq!(codex_done.input_tokens, Some(17_096));
    assert_eq!(codex_done.cache_read_tokens, Some(13_440));
    assert_eq!(codex_done.output_tokens, Some(8));
    assert_eq!(codex_done.cache_creation_tokens, None);
    assert_eq!(codex_done.rounds, Some(1));

    let codex_failed = parse(CODEX_FAILED);
    assert_eq!(codex_failed.model.as_deref(), Some("gpt-5.6-terra"));
    assert_eq!(codex_failed.input_tokens, Some(16_400));
    assert_eq!(codex_failed.cache_read_tokens, Some(12_288));
    // `output_tokens` (140) includes `reasoning_output_tokens` (92).
    assert_eq!(codex_failed.output_tokens, Some(140));
    assert_eq!(codex_failed.cache_creation_tokens, None);
    assert_eq!(codex_failed.rounds, Some(1));

    let codex_stopped = parse(CODEX_STOPPED);
    assert_eq!(codex_stopped.input_tokens, Some(17_105));
    assert_eq!(codex_stopped.cache_read_tokens, Some(0));
    assert_eq!(codex_stopped.output_tokens, Some(49));
    assert_eq!(codex_stopped.cache_creation_tokens, None);
    assert_eq!(codex_stopped.rounds, Some(1));

    // Grok: stopped (`cancelled` line 1), completed (`end_turn` line 2), and
    // failed (`error` + trailing 0-call rejected prompt) all preserve real usage
    // with `cache_creation_tokens == None`.
    let mut grok_lines = GROK.lines();
    let grok_stopped = parse(grok_lines.next().unwrap());
    assert_eq!(grok_stopped.model.as_deref(), Some("grok-4.5-build"));
    assert_eq!(grok_stopped.input_tokens, Some(13_463 - 11_136));
    assert_eq!(grok_stopped.cache_read_tokens, Some(11_136));
    assert_eq!(grok_stopped.output_tokens, Some(82));
    assert_eq!(grok_stopped.cache_creation_tokens, None);
    assert_eq!(grok_stopped.rounds, Some(1));

    let grok_done = parse(grok_lines.next().unwrap());
    assert_eq!(grok_done.model.as_deref(), Some("grok-4.5-build"));
    assert_eq!(grok_done.input_tokens, Some(13_599 - 13_440));
    assert_eq!(grok_done.cache_read_tokens, Some(13_440));
    assert_eq!(grok_done.output_tokens, Some(33));
    assert_eq!(grok_done.cache_creation_tokens, None);
    assert_eq!(grok_done.rounds, Some(1));

    let grok_failed = parse(GROK_FAILED);
    assert_eq!(grok_failed.model.as_deref(), Some("grok-4.6"));
    assert_eq!(grok_failed.input_tokens, Some(15_200 - 12_800));
    assert_eq!(grok_failed.cache_read_tokens, Some(12_800));
    assert_eq!(grok_failed.output_tokens, Some(180));
    assert_eq!(grok_failed.cache_creation_tokens, None);
    // Second prompt failed with `modelCalls: 0` and omitted spend fields; must
    // not erase the first turn's measured usage.
    assert_eq!(grok_failed.rounds, Some(2));
    assert_eq!(grok_failed.usage_unavailable, None);

    // Antigravity (`agy` / `agy-3p`): completed, failed (`status: "ERROR"`),
    // and stopped (`status: "CANCELED"`) all retain completed `PLANNER_RESPONSE`
    // steps without letting the aborted final step wipe out earlier calls.
    let agy_done = parse(AGY);
    assert_eq!(agy_done.input_tokens, Some(20_570));
    assert_eq!(agy_done.output_tokens, Some(109));
    assert_eq!(agy_done.cache_creation_tokens, None);

    let agy_failed = parse(AGY_FAILED);
    assert_eq!(agy_failed.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(agy_failed.input_tokens, Some(8_420));
    assert_eq!(agy_failed.cache_read_tokens, Some(2_100));
    assert_eq!(agy_failed.output_tokens, Some(134));
    assert_eq!(agy_failed.cache_creation_tokens, None);
    assert_eq!(agy_failed.rounds, Some(1));
    assert_eq!(agy_failed.usage_unavailable, None);

    let agy_stopped = parse(AGY_STOPPED);
    assert_eq!(agy_stopped.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(agy_stopped.input_tokens, Some(9_100));
    assert_eq!(agy_stopped.cache_read_tokens, Some(3_200));
    assert_eq!(agy_stopped.output_tokens, Some(88));
    assert_eq!(agy_stopped.cache_creation_tokens, None);
    assert_eq!(agy_stopped.rounds, Some(1));
    assert_eq!(agy_stopped.usage_unavailable, None);
}

#[tokio::test]
async fn agy_subagents_and_grok_usage_sidecar_fold_without_double_counting() {
    let dir = tempfile::TempDir::new().unwrap();

    // 1. Antigravity parent + sibling subagent conversation under durable `sessions/`.
    let sessions = dir.path().join("agy-sessions");
    let parent_file = sessions
        .join("cid-parent")
        .join(".system_generated/logs/transcript_full.jsonl");
    let child_file = sessions
        .join("cid-subagent")
        .join(".system_generated/logs/transcript_full.jsonl");
    std::fs::create_dir_all(parent_file.parent().unwrap()).unwrap();
    std::fs::create_dir_all(child_file.parent().unwrap()).unwrap();
    std::fs::write(&parent_file, AGY_STOPPED).unwrap();
    std::fs::write(
        &child_file,
        format!(
            "{}\n",
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "model": "gemini-4-neon",
                "input_tokens": 1500,
                "cache_read_tokens": 400,
                "output_tokens": 22
            })
        ),
    )
    .unwrap();

    let mut agy_tail = RunCostTail::default();
    agy_tail
        .poll(&parent_file, Some(&sessions), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let agy_snap = agy_tail.snapshot().unwrap();
    assert_eq!(agy_snap.input_tokens, Some(9_100 + 1_500));
    assert_eq!(agy_snap.cache_read_tokens, Some(3_200 + 400));
    assert_eq!(agy_snap.output_tokens, Some(88 + 22));
    assert_eq!(agy_snap.rounds, Some(2));
    // Parent context shape is never overwritten by the subagent's smaller prompt.
    assert_eq!(agy_snap.first_call_context_tokens, Some(9_100 + 3_200));
    assert_eq!(agy_snap.peak_context_tokens, Some(9_100 + 3_200));

    // 2. Grok `usage.json` sidecar recovers a turn missing from `updates.jsonl`
    // and deduplicates a turn already present in `updates.jsonl`.
    let grok_dir = dir.path().join("grok-session");
    std::fs::create_dir_all(&grok_dir).unwrap();
    let updates_path = grok_dir.join("updates.jsonl");
    std::fs::write(&updates_path, format!("{}\n", GROK.lines().next().unwrap())).unwrap();
    std::fs::write(
        grok_dir.join("usage.json"),
        serde_json::to_string(&json!({
            "primaryModelId": "grok-4.5-build",
            "turns": [
                {
                    "turnNumber": 1,
                    "turnId": "bd2b5cb3-efcb-4484-81e0-2fc185efcb76",
                    "inputTokens": 13463,
                    "cachedReadTokens": 11136,
                    "outputTokens": 82,
                    "modelCalls": 1,
                    "modelUsage": {"grok-4.5-build": {"inputTokens": 13463, "cacheReadInputTokens": 11136, "outputTokens": 82}}
                },
                {
                    "turnNumber": 2,
                    "turnId": "turn-sidecar-only",
                    "inputTokens": 5000,
                    "cachedReadTokens": 4000,
                    "outputTokens": 60,
                    "modelCalls": 1,
                    "modelUsage": {"grok-4.5-build": {"inputTokens": 5000, "cacheReadInputTokens": 4000, "outputTokens": 60}}
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let mut grok_tail = RunCostTail::default();
    grok_tail
        .poll(&updates_path, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let grok_snap = grok_tail.snapshot().unwrap();
    assert_eq!(grok_snap.input_tokens, Some((13_463 - 11_136) + (5_000 - 4_000)));
    assert_eq!(grok_snap.cache_read_tokens, Some(11_136 + 4_000));
    assert_eq!(grok_snap.output_tokens, Some(82 + 60));
    assert_eq!(grok_snap.rounds, Some(2));
}

fn write_grok_usage(path: &Path, body: serde_json::Value) {
    std::fs::write(path, serde_json::to_string(&body).unwrap()).unwrap();
}

fn grok_usage_turn(turn_id: &str, input: i64, cached: i64, output: i64, calls: i64) -> serde_json::Value {
    json!({
        "turnId": turn_id,
        "inputTokens": input,
        "cachedReadTokens": cached,
        "outputTokens": output,
        "modelCalls": calls,
        "modelUsage": {"grok-4.5-build": {
            "inputTokens": input,
            "cacheReadInputTokens": cached,
            "outputTokens": output
        }}
    })
}

#[tokio::test]
async fn grok_sidecar_replaces_snapshots_and_drops_summary_once_turns_exist() {
    let dir = tempfile::TempDir::new().unwrap();
    let grok_dir = dir.path().join("session");
    std::fs::create_dir_all(&grok_dir).unwrap();
    let updates = grok_dir.join("updates.jsonl");
    let usage = grok_dir.join("usage.json");
    // Sidecar-only: no updates.jsonl. Summary-only first observation.
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "inputTokens": 1000,
            "cachedReadTokens": 400,
            "outputTokens": 10,
            "modelCalls": 1
        }),
    );
    let mut tail = RunCostTail::default();
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let first = tail.snapshot().unwrap();
    assert_eq!(first.input_tokens, Some(600));
    assert_eq!(first.output_tokens, Some(10));

    // Later cumulative summary replaces the frozen first observation.
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "inputTokens": 2500,
            "cachedReadTokens": 1000,
            "outputTokens": 40,
            "modelCalls": 2
        }),
    );
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let grown = tail.snapshot().unwrap();
    assert_eq!(grown.input_tokens, Some(1500));
    assert_eq!(grown.output_tokens, Some(40));
    assert_eq!(grown.rounds, Some(2));

    // Per-turn rows retire the summary so they are never summed together.
    // `turnId` matches the recorded Grok `prompt_id` dialect (`grok_turns.jsonl`).
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "inputTokens": 2500,
            "cachedReadTokens": 1000,
            "outputTokens": 40,
            "modelCalls": 2,
            "turns": [
                grok_usage_turn("bd2b5cb3-efcb-4484-81e0-2fc185efcb76", 13463, 11136, 82, 1),
                grok_usage_turn("turn-sidecar-only", 5000, 4000, 60, 1)
            ]
        }),
    );
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let per_turn = tail.snapshot().unwrap();
    assert_eq!(per_turn.input_tokens, Some((13_463 - 11_136) + (5_000 - 4_000)));
    assert_eq!(per_turn.output_tokens, Some(82 + 60));
    assert_eq!(per_turn.rounds, Some(2));

    // Increasing values for one sidecar turn replace the prior snapshot.
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "turns": [
                grok_usage_turn("bd2b5cb3-efcb-4484-81e0-2fc185efcb76", 20000, 15000, 100, 1),
                grok_usage_turn("turn-sidecar-only", 5000, 4000, 60, 1)
            ]
        }),
    );
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let replaced = tail.snapshot().unwrap();
    assert_eq!(replaced.input_tokens, Some((20_000 - 15_000) + (5_000 - 4_000)));
    assert_eq!(replaced.output_tokens, Some(100 + 60));

    // Turns without turnId/prompt_id are skipped rather than keyed as turn-n/idx-n.
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "turns": [
                grok_usage_turn("bd2b5cb3-efcb-4484-81e0-2fc185efcb76", 20000, 15000, 100, 1),
                {
                    "turnNumber": 9,
                    "inputTokens": 9999,
                    "cachedReadTokens": 0,
                    "outputTokens": 9,
                    "modelCalls": 1
                }
            ]
        }),
    );
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let skipped = tail.snapshot().unwrap();
    assert_eq!(skipped.input_tokens, Some(20_000 - 15_000));
    assert_eq!(skipped.output_tokens, Some(100));
}

fn grok_turn_usage(prompt_id: &str, input: i64, cached: i64, output: i64, calls: i64) -> String {
    json!({"method":"_x.ai/session/update","params":{"update":{
    "sessionUpdate":"turn_usage","prompt_id":prompt_id,
    "usage":{
        "inputTokens":input,"cachedReadTokens":cached,"outputTokens":output,
        "modelCalls":calls,
        "modelUsage":{"grok-4.5-build":{
            "inputTokens":input,"cacheReadInputTokens":cached,"outputTokens":output
        }}
    }}}})
    .to_string()
}

fn fold_once(text: &str) -> RunCostSnapshot {
    let mut accumulator = CostAccumulator::default();
    for line in text.lines() {
        accumulator.ingest(
            Path::new("/transcript.jsonl"),
            &serde_json::from_str(line).unwrap(),
            false,
        );
    }
    accumulator.snapshot().unwrap()
}

#[test]
fn grok_turn_usage_rows_keep_latest_until_turn_completed_replaces() {
    let first = grok_turn_usage("p1", 110, 10, 5, 1);
    let second = grok_turn_usage("p1", 220, 20, 7, 1);
    let latest = fold_once(&format!("{first}\n{second}\n"));
    assert_eq!(latest.input_tokens, Some(220 - 20));
    assert_eq!(latest.cache_read_tokens, Some(20));
    assert_eq!(latest.output_tokens, Some(7));
    assert_eq!(latest.rounds, Some(1));

    let completed = grok_turn(
        "p1",
        json!({
            "inputTokens": 500, "cachedReadTokens": 100, "outputTokens": 9, "modelCalls": 2,
            "modelUsage": {"grok-4.5-build": {
                "inputTokens": 500, "cacheReadInputTokens": 100, "outputTokens": 9
            }}
        }),
    );
    let replaced = fold_once(&format!("{first}\n{second}\n{completed}\n"));
    assert_eq!(replaced.input_tokens, Some(500 - 100));
    assert_eq!(replaced.cache_read_tokens, Some(100));
    assert_eq!(replaced.output_tokens, Some(9));
    assert_eq!(replaced.rounds, Some(2));
}

#[tokio::test]
async fn grok_sidecar_summary_wins_when_it_exceeds_truncated_per_turn_total() {
    let dir = tempfile::TempDir::new().unwrap();
    let grok_dir = dir.path().join("session");
    std::fs::create_dir_all(&grok_dir).unwrap();
    let updates = grok_dir.join("updates.jsonl");
    let usage = grok_dir.join("usage.json");
    std::fs::write(&updates, format!("{}\n", GROK.lines().next().unwrap())).unwrap();
    write_grok_usage(
        &usage,
        json!({
            "primaryModelId": "grok-4.5-build",
            "inputTokens": 20000,
            "cachedReadTokens": 15000,
            "outputTokens": 200,
            "modelCalls": 3
        }),
    );
    let mut tail = RunCostTail::default();
    tail.poll(&updates, Some(&grok_dir), false, u64::MAX, SubagentSource::Local)
        .await
        .unwrap();
    let snapshot = tail.snapshot().unwrap();
    // Truncated updates.jsonl has one turn (13463/11136/82); the session
    // summary is larger, so it is the run total.
    assert_eq!(snapshot.input_tokens, Some(20_000 - 15_000));
    assert_eq!(snapshot.cache_read_tokens, Some(15_000));
    assert_eq!(snapshot.output_tokens, Some(200));
    assert_eq!(snapshot.rounds, Some(3));
}

#[tokio::test]
async fn recapture_if_present_is_noop_after_forget_and_does_not_share_tails() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "recapture isolation");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "claude", "claude-sonnet-4-5", None)
        .unwrap();
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();
    let path = dir.path().join("claude.jsonl");
    let first = concat!(
        r#"{"type":"assistant","message":{"id":"msg-1","model":"claude-sonnet-4-5","usage":{"input_tokens":10,"output_tokens":2,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
        "\n",
    );
    std::fs::write(&path, first).unwrap();
    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(
        db.cost_records_for_window(0, i64::MAX).unwrap()[0].input_tokens,
        Some(10)
    );

    let more = format!(
        "{first}{}\n",
        r#"{"type":"assistant","message":{"id":"msg-2","model":"claude-sonnet-4-5","usage":{"input_tokens":20,"output_tokens":4,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#
    );
    std::fs::write(&path, more).unwrap();

    let other = RunCostCapture::new();
    assert!(
        !other
            .recapture_if_present(&db, &execution.id, &path, None)
            .await
            .unwrap(),
        "a fresh instance must not inherit another capture's tail"
    );
    assert_eq!(
        db.cost_records_for_window(0, i64::MAX).unwrap()[0].input_tokens,
        Some(10)
    );

    capture.forget(&execution.id);
    assert!(
        !capture
            .recapture_if_present(&db, &execution.id, &path, None)
            .await
            .unwrap(),
        "forgotten executions must not resurrect a tail"
    );
    assert_eq!(
        db.cost_records_for_window(0, i64::MAX).unwrap()[0].input_tokens,
        Some(10)
    );
}

#[test]
fn agy_user_input_is_an_open_turn_until_planner_response_settles() {
    let mut timing = super::active_time::ActiveTime::default();
    timing.ingest(&json!({"type":"USER_INPUT","step_index":1}));
    assert!(timing.has_open_turn());
    timing.ingest(&json!({
        "type":"PLANNER_RESPONSE",
        "source":"MODEL",
        "status":"PENDING",
        "step_index":1
    }));
    assert!(timing.has_open_turn());
    timing.ingest(&json!({
        "type":"PLANNER_RESPONSE",
        "source":"MODEL",
        "status":"DONE",
        "step_index":1,
        "input_tokens":10,
        "output_tokens":2,
        "cache_read_tokens":0
    }));
    assert!(!timing.has_open_turn());
}

#[test]
fn agy_discovery_picks_earliest_first_record_and_does_not_persist_when_ambiguous() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "agy parent");
    let execution = create_ready_chore_execution(&db, &task.id);
    let root = dir.path().join("agy-sessions");
    let child = root
        .join("cid-child")
        .join(".system_generated/logs/transcript_full.jsonl");
    let parent = root
        .join("cid-parent")
        .join(".system_generated/logs/transcript_full.jsonl");
    std::fs::create_dir_all(child.parent().unwrap()).unwrap();
    std::fs::create_dir_all(parent.parent().unwrap()).unwrap();
    // Subagent lands first (older mtime) but its first record is later.
    std::fs::write(
        &child,
        r#"{"created_at":"2026-01-01T00:01:00Z","type":"USER_INPUT","step_index":1}"#,
    )
    .unwrap();
    std::fs::write(
        &parent,
        r#"{"created_at":"2026-01-01T00:00:00Z","type":"USER_INPUT","step_index":1}"#,
    )
    .unwrap();
    let (path, persist) = super::discover_agy_transcript_in_root(&db, &execution.id, &root).unwrap();
    assert_eq!(path, parent);
    assert!(!persist, "ambiguous conversations must not bind a heuristic pick");
}

#[test]
fn codex_discovery_ignores_newer_unrelated_jsonl_and_refuses_ambiguous_rollouts() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "codex discover");
    let execution = create_ready_chore_execution(&db, &task.id);
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace = std::fs::canonicalize(&workspace).unwrap();
    db.start_execution_run(
        &execution.id,
        "worker",
        "repo",
        "lease",
        "ws",
        workspace.to_str().unwrap(),
    )
    .unwrap();
    let root = dir.path().join("sessions");
    std::fs::create_dir_all(&root).unwrap();
    let session_meta = |id: &str| {
        format!(
            "{}\n",
            json!({
                "timestamp": "2026-09-13T21:41:42.000Z",
                "type": "session_meta",
                "payload": {
                    "id": id,
                    "cwd": workspace.display().to_string(),
                    "originator": "codex_cli_rs",
                    "cli_version": "0.0.0-test"
                }
            })
        )
    };
    let valid = root.join("rollout-2026-01-01-sess-a.jsonl");
    std::fs::write(&valid, session_meta("sess-a")).unwrap();
    // Newer name-shaped file that fails session-meta correlation.
    let unrelated = root.join("rollout-zzz-notes.jsonl");
    std::fs::write(&unrelated, "{not-session-meta}\n").unwrap();
    let (path, persist) = super::discover_codex_transcript_in_root(&db, &execution.id, &root).unwrap();
    assert_eq!(
        std::fs::canonicalize(&path).unwrap(),
        std::fs::canonicalize(&valid).unwrap()
    );
    assert!(persist);

    std::fs::write(root.join("rollout-2026-01-02-sess-b.jsonl"), session_meta("sess-b")).unwrap();
    assert!(
        super::discover_codex_transcript_in_root(&db, &execution.id, &root).is_none(),
        "several validated rollouts stay unbound"
    );
}

fn ingest_turn(
    native: &mut native::NativeUsage,
    updates: &Path,
    prompt_id: &str,
    input: i64,
    cached: i64,
    output: i64,
) {
    let line = grok_turn(
        prompt_id,
        json!({
            "inputTokens": input, "cachedReadTokens": cached, "outputTokens": output, "modelCalls": 1,
            "modelUsage": {"grok-4.5-build": {
                "inputTokens": input, "cacheReadInputTokens": cached, "outputTokens": output
            }}
        }),
    );
    native.ingest(updates, &serde_json::from_str(&line).unwrap());
}

#[test]
fn grok_summary_win_keeps_transcript_turns_across_polls_and_unreadable_sidecar() {
    let updates = Path::new("/session/updates.jsonl");
    let mut live = native::NativeUsage::default();
    ingest_turn(&mut live, updates, "p1", 1_000, 0, 10);
    // Truncated updates: the cumulative summary exceeds the one per-turn row.
    live.ingest_grok_usage_file(
        updates,
        &json!({"primaryModelId": "grok-4.5-build", "inputTokens": 5_000, "cachedReadTokens": 0,
                "outputTokens": 50, "modelCalls": 3}),
    );
    assert_eq!(live.snapshot().unwrap().input_tokens, Some(5_000));

    // The sidecar is unreadable on later polls (no `ingest_grok_usage_file`),
    // yet new transcript turns keep arriving. Neither the stale summary nor the
    // earlier turn may be lost or double counted.
    ingest_turn(&mut live, updates, "p2", 4_000, 0, 40);
    ingest_turn(&mut live, updates, "p3", 3_000, 0, 30);
    let live_snapshot = live.snapshot().unwrap();
    assert_eq!(live_snapshot.input_tokens, Some(1_000 + 4_000 + 3_000));
    assert_eq!(live_snapshot.output_tokens, Some(10 + 40 + 30));

    // A sidecar that is still stale on the next successful read changes nothing.
    live.ingest_grok_usage_file(
        updates,
        &json!({"primaryModelId": "grok-4.5-build", "inputTokens": 5_000, "cachedReadTokens": 0,
                "outputTokens": 50, "modelCalls": 3}),
    );
    assert_eq!(live.snapshot().unwrap().input_tokens, live_snapshot.input_tokens);

    // A fresh capture of the same files agrees with the live incremental one.
    let mut fresh = native::NativeUsage::default();
    for (id, input, output) in [("p1", 1_000, 10), ("p2", 4_000, 40), ("p3", 3_000, 30)] {
        ingest_turn(&mut fresh, updates, id, input, 0, output);
    }
    fresh.ingest_grok_usage_file(
        updates,
        &json!({"primaryModelId": "grok-4.5-build", "inputTokens": 5_000, "cachedReadTokens": 0,
                "outputTokens": 50, "modelCalls": 3}),
    );
    assert_eq!(fresh.snapshot().unwrap().input_tokens, live_snapshot.input_tokens);
}

#[test]
fn grok_turn_usage_with_unknown_count_keeps_the_total_unknown() {
    let first = grok_turn_usage("p1", 110, 10, 5, 1);
    for field in ["inputTokens", "outputTokens", "cachedReadTokens"] {
        for invalid in [serde_json::Value::Null, json!("invalid"), json!(-1)] {
            let mut usage = json!({"inputTokens":220,"outputTokens":7,"cachedReadTokens":20,"modelCalls":1});
            if invalid.is_null() {
                usage.as_object_mut().unwrap().remove(field);
            } else {
                usage[field] = invalid;
            }
            let second = json!({"method":"_x.ai/session/update","params":{"update":{
                "sessionUpdate":"turn_usage","prompt_id":"p1","usage":usage}}});
            let merged = fold_once(&format!("{first}\n{second}\n"));
            let total = match field {
                "inputTokens" => merged.input_tokens,
                "outputTokens" => merged.output_tokens,
                _ => merged.cache_read_tokens,
            };
            assert_eq!(total, None, "{field}: {second}");
            assert!(merged.usage_unavailable.is_some(), "{field}: {second}");
        }
    }
}

#[test]
fn grok_turn_usage_without_single_call_delta_signal_keeps_the_latest_row() {
    // A row reporting several model calls may be cumulative within the turn.
    let first = grok_turn_usage("p1", 110, 10, 5, 1);
    let cumulative = grok_turn_usage("p1", 330, 30, 12, 2);
    let merged = fold_once(&format!("{first}\n{cumulative}\n"));
    assert_eq!(merged.input_tokens, Some(330 - 30));
    assert_eq!(merged.output_tokens, Some(12));
    assert_eq!(merged.rounds, Some(2));
}
