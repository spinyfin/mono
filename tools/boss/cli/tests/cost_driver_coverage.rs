//! CLI read of measured vs unmeasured run counts per driver.
//!
//! Seeds an isolated engine with fixture transcripts (not live CLIs) and
//! asserts `boss cost window` JSON and the human BY DRIVER table.

use anyhow::Result;
use boss_client::BossClient;
use boss_engine::run_cost::RunCostCapture;
use boss_engine::work::ExecutionLaunchRecord;
use boss_protocol::{
    CreateChoreInput, CreateExecutionInput, DRIVER_SLUG_AGY, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK,
    EffortLevel, ExecutionKind, ExecutionStatus,
};
use common::{run_boss, run_boss_human};
use harness::{TestEngine, create_chore_with, create_product};
use serde_json::Value;

const CLAUDE_MEASURED: &str = concat!(
    r#"{"type":"assistant","message":{"id":"msg-cli-1","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"output_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
    "\n",
);

const CODEX_MEASURED: &str = concat!(
    r#"{"timestamp":"2026-12-04T17:51:56.272Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":50,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":5,"total_tokens":55},"last_token_usage":{"input_tokens":50,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":5,"total_tokens":55}}}}"#,
    "\n",
);

const GROK_MEASURED: &str = concat!(
    r#"{"timestamp":1785193977,"method":"_x.ai/session/update","params":{"sessionId":"s-cli","update":{"sessionUpdate":"turn_completed","prompt_id":"p-cli","stop_reason":"end_turn","usage":{"inputTokens":40,"outputTokens":8,"totalTokens":48,"cachedReadTokens":0,"modelCalls":1,"modelUsage":{"grok-4.6":{"inputTokens":40,"outputTokens":8,"totalTokens":48,"cachedReadTokens":0,"modelCalls":1}}}}}}"#,
    "\n",
);

const AGY_MEASURED: &str = concat!(
    r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","step_index":1,"model":"gemini-4-neon","input_tokens":30,"output_tokens":6,"cache_read_tokens":0}"#,
    "\n",
);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cost_window_reports_measured_and_unmeasured_counts_per_driver() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let db = engine.db()?;
    let product = create_product(&mut client, "Driver coverage").await?;
    let capture = RunCostCapture::new();
    let dir = tempfile::TempDir::new()?;

    for (idx, seed) in [
        Seed {
            driver: DRIVER_SLUG_CLAUDE,
            model: "claude-sonnet-4-5",
            transcript: Some(CLAUDE_MEASURED),
        },
        Seed {
            driver: DRIVER_SLUG_CLAUDE,
            model: "claude-sonnet-4-5",
            transcript: None,
        },
        Seed {
            driver: DRIVER_SLUG_CODEX,
            model: "gpt-5.6-terra",
            transcript: Some(CODEX_MEASURED),
        },
        Seed {
            driver: DRIVER_SLUG_CODEX,
            model: "gpt-5.6-terra",
            transcript: None,
        },
        Seed {
            driver: DRIVER_SLUG_GROK,
            model: "grok-4.6",
            transcript: Some(GROK_MEASURED),
        },
        Seed {
            driver: DRIVER_SLUG_GROK,
            model: "grok-4.6",
            transcript: None,
        },
        Seed {
            driver: DRIVER_SLUG_AGY,
            model: "gemini-4-neon",
            transcript: Some(AGY_MEASURED),
        },
        Seed {
            driver: DRIVER_SLUG_AGY,
            model: "gemini-4-neon",
            transcript: None,
        },
    ]
    .into_iter()
    .enumerate()
    {
        seed_run(&mut client, &db, &product.id, seed, idx + 1, &capture, dir.path()).await?;
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let created_str = (now - 120).to_string();
    let finished_str = (now - 60).to_string();
    {
        let conn = db.connect()?;
        conn.execute(
            "UPDATE work_executions SET status = 'completed', created_at = ?1, started_at = ?1, finished_at = ?2",
            [created_str.as_str(), finished_str.as_str()],
        )?;
        conn.execute(
            "UPDATE work_runs SET status = 'completed', created_at = ?1, started_at = ?1, finished_at = ?2",
            [created_str.as_str(), finished_str.as_str()],
        )?;
        conn.execute(
            "UPDATE tasks SET status = 'done', completed_at = ?1",
            [finished_str.as_str()],
        )?;
    }

    let window_envelope = run_boss(engine.socket_str(), &["cost", "window", "--since", "1d"])?;
    let window_json = &window_envelope["report"];
    assert_eq!(window_json["overall"]["runs_total"], 8, "{window_json}");
    assert_eq!(window_json["overall"]["runs_measured"], 4, "{window_json}");
    assert_eq!(window_json["overall"]["runs_unmeasured"], 4, "{window_json}");

    for driver in [DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK, DRIVER_SLUG_AGY] {
        let bucket = driver_bucket(window_json, driver);
        assert_eq!(
            bucket["measurement"]["runs_measured"], 1,
            "{driver} measured: {window_json}"
        );
        assert_eq!(
            bucket["measurement"]["runs_unmeasured"], 1,
            "{driver} unmeasured: {window_json}"
        );
    }

    let human = run_boss_human(engine.socket_str(), &["cost", "window", "--since", "1d"])?;
    assert!(human.contains("BY DRIVER"), "{human}");
    assert!(human.contains("MEASURED"), "{human}");
    assert!(human.contains("UNMEASURED"), "{human}");
    for driver in [DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK, DRIVER_SLUG_AGY] {
        assert!(human.contains(driver), "missing {driver} in:\n{human}");
    }
    Ok(())
}

fn driver_bucket<'a>(report: &'a Value, driver: &str) -> &'a Value {
    report["by_driver"]
        .as_array()
        .expect("by_driver array")
        .iter()
        .find(|bucket| bucket["label"] == driver)
        .unwrap_or_else(|| panic!("missing driver bucket {driver}: {report}"))
}

struct Seed {
    driver: &'static str,
    model: &'static str,
    transcript: Option<&'static str>,
}

async fn seed_run(
    client: &mut BossClient,
    db: &boss_engine::work::WorkDb,
    product_id: &str,
    seed: Seed,
    idx: usize,
    capture: &RunCostCapture,
    dir: &std::path::Path,
) -> Result<()> {
    let measured = if seed.transcript.is_some() {
        "measured"
    } else {
        "unmeasured"
    };
    let task = create_chore_with(
        client,
        CreateChoreInput::builder()
            .product_id(product_id)
            .name(format!("{} {measured} {idx}", seed.driver))
            .autostart(false)
            .build(),
    )
    .await?;
    let exec = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&task.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )?;
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&exec.id)
            .driver(seed.driver)
            .model(seed.model)
            .effort_level(EffortLevel::Small)
            .build(),
    )?;
    db.start_execution_run(
        &exec.id,
        &format!("w-{idx}"),
        "mono",
        &format!("lease-{idx}"),
        &format!("ws-{idx}"),
        &format!("/tmp/ws-{idx}"),
    )?;
    if let Some(body) = seed.transcript {
        let path = dir.join(format!("{}-{idx}.jsonl", seed.driver));
        std::fs::write(&path, body)?;
        capture.capture_and_persist(db, &exec.id, &path, Some(dir)).await?;
    }
    Ok(())
}
