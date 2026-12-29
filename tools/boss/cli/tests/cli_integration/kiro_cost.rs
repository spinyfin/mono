//! End-to-end CLI tests for Kiro provider credit capture and `boss cost`
//! reporting (`task`, `window`, `top`, `rows`, `series`, `experiment`).

use anyhow::Result;
use boss_client::BossClient;
use boss_engine::run_cost::RunCostCapture;
use boss_engine::work::ExecutionLaunchRecord;
use boss_protocol::{
    CreateChoreInput, DRIVER_SLUG_KIRO, EffortLevel, PROVIDER_CREDIT_UNIT_KIRO, RequestExecutionInput,
};
use common::{run_boss, run_boss_human};
use harness::{TestEngine, create_chore_with, create_product};
use serde_json::json;

const CAPTURED_KIRO_TRANSCRIPT: &str = concat!(
    r#"{"id":"t1-start","timestamp":"2026-12-03T06:49:55.000Z","payload":{"type":"turn_start","sessionId":"kiro-cli-s1","turnId":"turn-read","executionId":"turn-read","cliVersion":"3.8.1","modelId":"claude-sonnet-5-5"}}"#,
    "\n",
    r#"{"id":"t1-complete","timestamp":"2026-12-03T06:49:59.100Z","payload":{"type":"turn_completion","sessionId":"kiro-cli-s1","turnId":"turn-read","executionId":"turn-read","credits":0.05240020187396351,"cliVersion":"3.8.1","modelId":"claude-sonnet-5-5"}}"#,
    "\n",
    r#"{"id":"t1-meta","timestamp":"2026-12-03T06:49:59.500Z","payload":{"type":"metadata","sessionId":"kiro-cli-s1","turnId":"turn-read","executionId":"turn-read","contextUsagePercentage":0.5775,"meteringUsage":[{"unit":"credit","usage":0.05240020187396351}]}}"#,
    "\n",
    r#"{"id":"t1-summary","timestamp":"2026-12-03T06:50:00.000Z","payload":{"type":"usage_summary","sessionId":"kiro-cli-s1","promptTurnSummaries":[{"unit":"credit","unitPlural":"credits","usage":0.05240020187396351,"usedTools":["read_file"]}],"elapsedTime":2332,"status":"success","executionId":"turn-read","turnId":"turn-read"}}"#,
    "\n",
    r#"{"id":"t1-session","timestamp":"2026-12-03T06:50:00.100Z","payload":{"type":"session_usage","sessionId":"kiro-cli-s1","credits":0.05240020187396351}}"#,
    "\n",
    r#"{"id":"t2-complete","timestamp":"2026-12-03T06:50:20.000Z","payload":{"type":"turn_completion","sessionId":"kiro-cli-s1","turnId":"turn-resume","executionId":"turn-resume","credits":0.012415055621890544}}"#,
    "\n",
    r#"{"id":"t2-summary","timestamp":"2026-12-03T06:50:20.100Z","payload":{"type":"usage_summary","sessionId":"kiro-cli-s1","promptTurnSummaries":[{"unit":"credit","unitPlural":"credits","usage":0.012415055621890545,"usedTools":[]}],"elapsedTime":810,"status":"success","executionId":"turn-resume","turnId":"turn-resume"}}"#,
    "\n",
    r#"{"id":"t2-session","timestamp":"2026-12-03T06:50:20.200Z","payload":{"type":"session_usage","sessionId":"kiro-cli-s1","credits":0.06481525749585405}}"#,
    "\n",
    r#"{"id":"t3-complete","timestamp":"2026-12-03T06:50:59.000Z","payload":{"type":"turn_completion","sessionId":"kiro-cli-s1","turnId":"turn-usage","executionId":"turn-usage","credits":0.024304071956882257}}"#,
    "\n",
    r#"{"id":"t3-summary","timestamp":"2026-12-03T06:50:59.500Z","payload":{"type":"usage_summary","sessionId":"kiro-cli-s1","promptTurnSummaries":[{"unit":"credit","unitPlural":"credits","usage":0.024304071956882254,"usedTools":[]}],"elapsedTime":940,"status":"success","executionId":"turn-usage","turnId":"turn-usage"}}"#,
    "\n",
    r#"{"id":"t3-session","timestamp":"2026-12-03T06:50:59.900Z","payload":{"type":"session_usage","sessionId":"kiro-cli-s1","credits":0.0891193294527363}}"#,
    "\n",
    r#"{"id":"t3-split","timestamp":"2026-12-03T06:51:00.000Z","payload":{"type":"session_metadata","sessionId":"kiro-cli-s1","key":"creditSplit","value":{"main":0.0891193294527363,"delegated":0,"auxiliary":0.0058450264013267},"executionId":""}}"#,
    "\n",
);

const CAPTURED_CLAUDE_TRANSCRIPT: &str = concat!(
    r#"{"type":"assistant","message":{"id":"msg-claude-1","model":"claude-sonnet-5-5","usage":{"input_tokens":1000000,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
    "\n",
    r#"{"type":"system","subtype":"turn_duration","uuid":"turn-c1","durationMs":3600000}"#,
    "\n",
);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kiro_credits_capture_replay_and_report_across_boss_cost_commands() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let db = engine.db()?;
    let product = create_product(&mut client, "Kiro Cost Verification").await?;

    let kiro_task = create_chore_with(
        &mut client,
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Kiro full credit run")
            .autostart(false)
            .build(),
    )
    .await?;
    let kiro_partial_task = create_chore_with(
        &mut client,
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Kiro auxiliary only run")
            .autostart(false)
            .build(),
    )
    .await?;
    let claude_task = create_chore_with(
        &mut client,
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Claude priced run")
            .autostart(false)
            .build(),
    )
    .await?;

    let exp_arms = r#"{"kiro_test_exp":"treatment"}"#;

    // 1. Full Kiro run (uses `claude-sonnet-5-5` to verify USD is derived from
    //    credits at the per-credit rate, never from Anthropic API token rates).
    let kiro_exec = db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(&kiro_task.id)
            .explicit_start(true)
            .build(),
    )?;
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&kiro_exec.id)
            .driver(DRIVER_SLUG_KIRO)
            .model("claude-sonnet-5-5")
            .effort_level(EffortLevel::Small)
            .experiment_arms(exp_arms)
            .build(),
    )?;
    db.start_execution_run(&kiro_exec.id, "w-kiro-1", "mono", "lease-k1", "ws-k1", "/tmp/ws-k1")?;

    // 2. Auxiliary-only Kiro run (partial portions: main & delegated absent).
    let kiro_partial_exec = db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(&kiro_partial_task.id)
            .explicit_start(true)
            .build(),
    )?;
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&kiro_partial_exec.id)
            .driver(DRIVER_SLUG_KIRO)
            .model("claude-sonnet-5-5")
            .effort_level(EffortLevel::Small)
            .build(),
    )?;
    db.start_execution_run(
        &kiro_partial_exec.id,
        "w-kiro-2",
        "mono",
        "lease-k2",
        "ws-k2",
        "/tmp/ws-k2",
    )?;

    // 3. Claude run on the same model name (`claude-sonnet-5-5`), enrolled in the
    //    same experiment so the readout can show Kiro enrols while staying out of
    //    token means.
    let claude_exec = db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(&claude_task.id)
            .explicit_start(true)
            .build(),
    )?;
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&claude_exec.id)
            .driver("claude")
            .model("claude-sonnet-5-5")
            .effort_level(EffortLevel::Medium)
            .experiment_arms(exp_arms)
            .build(),
    )?;
    db.start_execution_run(&claude_exec.id, "w-claude-1", "mono", "lease-c1", "ws-c1", "/tmp/ws-c1")?;

    // Capture transcripts incrementally (including resume + replay after forget).
    let dir = tempfile::TempDir::new()?;
    let kiro_session_dir = dir.path().join("sessions").join("ws").join("kiro-cli-s1");
    std::fs::create_dir_all(&kiro_session_dir)?;
    let kiro_path = kiro_session_dir.join("messages.jsonl");
    let kiro_lines: Vec<&str> = CAPTURED_KIRO_TRANSCRIPT.lines().collect();

    let capture = RunCostCapture::new();
    std::fs::write(&kiro_path, format!("{}\n", kiro_lines[..5].join("\n")))?;
    capture
        .capture_and_persist(&db, &kiro_exec.id, &kiro_path, Some(dir.path()))
        .await?;
    // Append resumed turns + creditSplit, then replay after forgetting in-memory tail.
    std::fs::write(&kiro_path, CAPTURED_KIRO_TRANSCRIPT)?;
    capture
        .capture_and_persist(&db, &kiro_exec.id, &kiro_path, Some(dir.path()))
        .await?;
    capture.forget(&kiro_exec.id);
    capture
        .capture_and_persist(&db, &kiro_exec.id, &kiro_path, Some(dir.path()))
        .await?;

    let kiro_partial_dir = dir.path().join("sessions").join("ws").join("kiro-cli-s2");
    std::fs::create_dir_all(&kiro_partial_dir)?;
    let kiro_partial_path = kiro_partial_dir.join("messages.jsonl");
    std::fs::write(
        &kiro_partial_path,
        format!(
            "{}\n",
            json!({
                "id": "aux-only",
                "payload": {
                    "type": "session_metadata",
                    "sessionId": "kiro-cli-s2",
                    "cliVersion": "3.8.1",
                    "key": "creditSplit",
                    "value": {"auxiliary": 0.0125}
                }
            })
        ),
    )?;
    capture
        .capture_and_persist(&db, &kiro_partial_exec.id, &kiro_partial_path, Some(dir.path()))
        .await?;

    let claude_path = dir.path().join("claude.jsonl");
    std::fs::write(&claude_path, CAPTURED_CLAUDE_TRANSCRIPT)?;
    capture
        .capture_and_persist(&db, &claude_exec.id, &claude_path, Some(dir.path()))
        .await?;

    // Place all timestamps strictly inside the last day (well before `now`,
    // since window queries are half-open `[since, until)`).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let created_str = (now - 120).to_string();
    let finished_str = (now - 60).to_string();
    for (exec_id, task_id, pr_url) in [
        (
            &kiro_exec.id,
            &kiro_task.id,
            "https://github.com/spinyfin/mono/pull/9901",
        ),
        (
            &kiro_partial_exec.id,
            &kiro_partial_task.id,
            "https://github.com/spinyfin/mono/pull/9902",
        ),
        (
            &claude_exec.id,
            &claude_task.id,
            "https://github.com/spinyfin/mono/pull/9903",
        ),
    ] {
        let conn = db.connect()?;
        conn.execute(
            "UPDATE work_executions SET status = 'completed', created_at = ?2, started_at = ?2, finished_at = ?3, pr_url = ?4 WHERE id = ?1",
            [exec_id.as_str(), created_str.as_str(), finished_str.as_str(), pr_url],
        )?;
        conn.execute(
            "UPDATE work_runs SET status = 'completed', created_at = ?2, started_at = ?2, finished_at = ?3 WHERE execution_id = ?1",
            [exec_id.as_str(), created_str.as_str(), finished_str.as_str()],
        )?;
        conn.execute(
            "UPDATE tasks SET status = 'done', completed_at = ?2, pr_url = ?3 WHERE id = ?1",
            [task_id.as_str(), finished_str.as_str(), pr_url],
        )?;
    }

    // ── `boss cost task` ───────────────────────────────────────────────
    let kiro_full_credits = 0.0891193294527363 + 0.0058450264013267;
    let kiro_full_usd = kiro_full_credits * 0.04;
    let task_envelope = run_boss(engine.socket_str(), &["cost", "task", &kiro_task.id, "--usd"])?;
    let task_json = &task_envelope["report"];
    assert_eq!(task_json["overall"]["runs_measured"], 0, "{task_json}");
    assert_eq!(task_json["overall"]["runs_excluded_credit_billed"], 1, "{task_json}");
    assert!(task_json["overall"]["input_tokens"].is_null(), "{task_json}");
    assert!(
        (task_json["overall"]["estimated_usd"].as_f64().unwrap() - kiro_full_usd).abs() < 1e-12,
        "{task_json}"
    );
    assert_eq!(task_json["pricing_gaps"], json!([]), "{task_json}");
    assert!(task_json["overall"]["unpriced_causes"].is_null(), "{task_json}");
    let task_derived = &task_json["overall"]["credit_derived_usd"][0];
    assert_eq!(task_derived["unit"], PROVIDER_CREDIT_UNIT_KIRO);
    assert!((task_derived["credits"].as_f64().unwrap() - kiro_full_credits).abs() < 1e-12);
    assert!((task_derived["usd_per_credit"].as_f64().unwrap() - 0.04).abs() < 1e-12);
    assert!((task_derived["usd"].as_f64().unwrap() - kiro_full_usd).abs() < 1e-12);
    let task_credits = &task_json["overall"]["provider_credits"][0];
    assert_eq!(task_credits["unit"], PROVIDER_CREDIT_UNIT_KIRO);
    assert!((task_credits["main"].as_f64().unwrap() - 0.0891193294527363).abs() < 1e-12);
    assert!((task_credits["auxiliary"].as_f64().unwrap() - 0.0058450264013267).abs() < 1e-12);
    assert_eq!(task_credits["delegated"].as_f64(), Some(0.0));

    let task_human = run_boss_human(engine.socket_str(), &["cost", "task", &kiro_task.id, "--usd"])?;
    assert!(task_human.contains("kiro_credit"), "{task_human}");
    assert!(task_human.contains("credits at $0.04/credit"), "{task_human}");
    assert!(task_human.contains("derived:"), "{task_human}");
    assert!(!task_human.contains("credit_billed_unpriced"), "{task_human}");
    assert!(task_human.contains("not counted as zero tokens"), "{task_human}");
    assert!(!task_human.contains("Total tokens: 0"), "{task_human}");

    // ── `boss cost window` ─────────────────────────────────────────────
    let window_envelope = run_boss(engine.socket_str(), &["cost", "window", "--since", "1d", "--usd"])?;
    let window_json = &window_envelope["report"];
    assert_eq!(window_json["overall"]["runs_total"], 3, "{window_json}");
    assert_eq!(window_json["overall"]["runs_measured"], 1, "{window_json}");
    assert_eq!(window_json["overall"]["runs_unmeasured"], 0, "{window_json}");
    assert_eq!(
        window_json["overall"]["runs_excluded_credit_billed"], 2,
        "{window_json}"
    );
    assert_eq!(window_json["overall"]["total_tokens"], 1_000_000, "{window_json}");
    let window_kiro_credits = kiro_full_credits + 0.0125;
    let window_kiro_usd = window_kiro_credits * 0.04;
    assert!(
        (window_json["overall"]["estimated_usd"].as_f64().unwrap() - (2.0 + window_kiro_usd)).abs() < 1e-9,
        "{window_json}"
    );
    assert_eq!(window_json["overall"]["estimated_usd_partial"], false);
    assert_eq!(window_json["pricing_gaps"], json!([]));
    let window_derived = &window_json["overall"]["credit_derived_usd"][0];
    assert!((window_derived["credits"].as_f64().unwrap() - window_kiro_credits).abs() < 1e-12);
    assert!((window_derived["usd_per_credit"].as_f64().unwrap() - 0.04).abs() < 1e-12);
    let window_credits = &window_json["overall"]["provider_credits"][0];
    assert_eq!(window_credits["runs_with_credits"], 2);
    assert_eq!(window_credits["runs_with_main"], 1);
    assert_eq!(window_credits["runs_with_auxiliary"], 2);
    assert!((window_credits["auxiliary"].as_f64().unwrap() - 0.0183450264013267).abs() < 1e-12);

    let window_human = run_boss_human(engine.socket_str(), &["cost", "window", "--since", "1d", "--usd"])?;
    assert!(window_human.contains("CREDITS"), "{window_human}");
    assert!(window_human.contains("kiro_credit"), "{window_human}");
    assert!(window_human.contains("partial 1/2 runs"), "{window_human}");
    assert!(window_human.contains("credits at $0.04/credit"), "{window_human}");
    assert!(!window_human.contains("credit_billed_unpriced"), "{window_human}");

    // ── `boss cost top` ────────────────────────────────────────────────
    let top_envelope = run_boss(engine.socket_str(), &["cost", "top", "--since", "1d", "--usd"])?;
    let top_json = &top_envelope["report"];
    assert_eq!(top_json["rows"].as_array().unwrap().len(), 1, "{top_json}");
    assert_eq!(top_json["rows"][0]["driver"], "claude");
    assert_eq!(top_json["excluded_credit_billed_count"], 2);
    assert_eq!(top_json["credit_rows"].as_array().unwrap().len(), 2);
    assert!(top_json["credit_rows"][0]["unpriceable_cause"].is_null(), "{top_json}");
    assert!(
        (top_json["credit_rows"][0]["credit_derived_usd"]["credits"]
            .as_f64()
            .unwrap()
            - kiro_full_credits)
            .abs()
            < 1e-12,
        "{top_json}"
    );
    assert_eq!(top_json["pricing_gaps"], json!([]));

    let top_human = run_boss_human(engine.socket_str(), &["cost", "top", "--since", "1d", "--usd"])?;
    assert!(
        top_human.contains("2 credit-billed run(s) left out of token ranking"),
        "{top_human}"
    );
    assert!(top_human.contains("Top credit-billed runs"), "{top_human}");
    assert!(top_human.contains("credits at $0.04/credit"), "{top_human}");
    assert!(!top_human.contains("credit_billed_unpriced"), "{top_human}");

    // ── `boss cost rows` ───────────────────────────────────────────────
    let rows_envelope = run_boss(
        engine.socket_str(),
        &["cost", "rows", "--since", "1d", "--depth", "run", "--usd"],
    )?;
    let rows_json = &rows_envelope["report"];
    assert_eq!(rows_json["coverage"]["runs_total"], 1, "{rows_json}");
    assert_eq!(rows_json["coverage"]["runs_excluded_credit_billed"], 2, "{rows_json}");
    let rows_human = run_boss_human(
        engine.socket_str(),
        &["cost", "rows", "--since", "1d", "--depth", "run", "--usd"],
    )?;
    assert!(rows_human.contains("CREDITS"), "{rows_human}");
    assert!(!rows_human.contains("credit_billed_unpriced"), "{rows_human}");
    assert!(rows_human.contains("kiro_credit"), "{rows_human}");
    assert!(rows_human.contains("credits at $0.04/credit"), "{rows_human}");

    // ── `boss cost series` ─────────────────────────────────────────────
    let series_envelope = run_boss(
        engine.socket_str(),
        &["cost", "series", "--since", "1d", "--bucket", "day", "--usd"],
    )?;
    let series_json = &series_envelope["report"];
    assert_eq!(series_json["buckets"].as_array().unwrap().len(), 1, "{series_json}");
    let cell = &series_json["buckets"][0]["cells"][0];
    assert_eq!(cell["measurement"]["runs_total"], 3, "{series_json}");
    assert_eq!(cell["measurement"]["runs_measured"], 1, "{series_json}");
    assert_eq!(cell["measurement"]["runs_excluded_credit_billed"], 2, "{series_json}");
    assert_eq!(cell["measurement"]["total_tokens"], 1_000_000, "{series_json}");
    assert!(
        (cell["measurement"]["estimated_usd"].as_f64().unwrap() - (2.0 + window_kiro_usd)).abs() < 1e-9,
        "{series_json}"
    );
    assert_eq!(cell["executions_completed"], 1, "{series_json}");
    assert_eq!(cell["tasks_completed"], 1, "{series_json}");
    assert_eq!(cell["distinct_prs"], 1, "{series_json}");
    assert_eq!(cell["ratios"]["tokens_per_run"], 1_000_000.0, "{series_json}");
    assert_eq!(
        series_json["coverage"]["runs_excluded_credit_billed"], 2,
        "{series_json}"
    );
    assert_eq!(
        series_json["coverage"]["executions_excluded_credit_billed"], 2,
        "{series_json}"
    );
    assert_eq!(
        series_json["coverage"]["tasks_excluded_credit_billed"], 2,
        "{series_json}"
    );
    assert_eq!(
        series_json["coverage"]["excluded_credit_totals"][0]["unit"],
        PROVIDER_CREDIT_UNIT_KIRO
    );

    let series_human = run_boss_human(
        engine.socket_str(),
        &["cost", "series", "--since", "1d", "--bucket", "day", "--usd"],
    )?;
    assert!(
        series_human.contains("Left out of token series: 2 run(s), 2 execution(s), 2 task(s) credit-billed"),
        "{series_human}"
    );
    assert!(series_human.contains("kiro_credit"), "{series_human}");
    assert!(series_human.contains("credits at $0.04/credit"), "{series_human}");

    // ── `boss cost experiment` ─────────────────────────────────────────
    let exp_envelope = run_boss(engine.socket_str(), &["cost", "experiment", "kiro_test_exp"])?;
    let exp_json = &exp_envelope["report"];
    assert_eq!(exp_json["outcomes"]["not_applicable_families"], 0, "{exp_json}");
    assert_eq!(exp_json["outcomes"]["arms"][0]["outcomes"]["families"], 2, "{exp_json}");
    assert_eq!(
        exp_json["outcomes"]["arms"][0]["outcomes"]["priced_runs"], 2,
        "{exp_json}"
    );
    assert_eq!(
        exp_json["outcomes"]["arms"][0]["outcomes"]["credit_billed_runs"], 0,
        "{exp_json}"
    );
    assert_eq!(
        exp_json["outcomes"]["arms"][0]["by_driver"][1]["driver"], "kiro",
        "{exp_json}"
    );
    assert_eq!(
        exp_json["outcomes"]["arms"][0]["by_driver"][1]["outcomes"]["priced_runs"], 1,
        "{exp_json}"
    );
    let exp_human = run_boss_human(engine.socket_str(), &["cost", "experiment", "kiro_test_exp"])?;
    assert!(exp_human.contains("0 not applicable"), "{exp_human}");
    assert!(exp_human.contains("credits at $0.04/credit"), "{exp_human}");

    Ok(())
}
