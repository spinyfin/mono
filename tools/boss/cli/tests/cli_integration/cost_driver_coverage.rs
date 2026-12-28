//! CLI read of measured vs unmeasured run counts per driver.
//!
//! Seeds an isolated engine with fixture transcripts (not live CLIs) and
//! asserts `boss cost window` JSON and the human BY DRIVER table.

use anyhow::Result;
use boss_client::BossClient;
use boss_engine::run_cost::RunCostCapture;
use boss_engine::work::ExecutionLaunchRecord;
use boss_protocol::{
    CreateChoreInput, DRIVER_SLUG_AGY, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK, EffortLevel,
    RequestExecutionInput,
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
    for coverage in window_json["driver_coverage"].as_array().expect("driver coverage") {
        assert_eq!(coverage["runs_total"], 2, "{coverage}");
        assert_eq!(coverage["runs_measured"], 1, "{coverage}");
        assert_eq!(coverage["runs_unmeasured"], 1, "{coverage}");
    }
    for (value, count) in [("high", 2), ("xhigh", 2), ("medium", 2), ("none", 2)] {
        let bucket = dimension_bucket(window_json, "by_effort_value", value);
        assert_eq!(bucket["measurement"]["runs_total"], count, "{value}: {window_json}");
    }
    for (source, count) in [("effort_level", 6), ("no_effort_knob", 2)] {
        let bucket = dimension_bucket(window_json, "by_effort_source", source);
        assert_eq!(bucket["measurement"]["runs_total"], count, "{source}: {window_json}");
    }

    let top_envelope = run_boss(engine.socket_str(), &["cost", "top", "--since", "1d"])?;
    let top_json = &top_envelope["report"];
    for (driver, value, source) in [
        (DRIVER_SLUG_CLAUDE, "high", "effort_level"),
        (DRIVER_SLUG_CODEX, "xhigh", "effort_level"),
        (DRIVER_SLUG_GROK, "medium", "effort_level"),
        (DRIVER_SLUG_AGY, "none", "no_effort_knob"),
    ] {
        let row = top_json["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["driver"] == driver)
            .unwrap_or_else(|| panic!("missing {driver} top row: {top_json}"));
        assert_eq!(row["effort_value"], value, "{driver}: {row}");
        assert_eq!(row["effort_source"], source, "{driver}: {row}");
    }
    let top_human = run_boss_human(engine.socket_str(), &["cost", "top", "--since", "1d"])?;
    assert!(
        top_human.contains("EFFORT VALUE") && top_human.contains("EFFORT SOURCE"),
        "{top_human}"
    );
    assert!(
        top_human.contains("none") && top_human.contains("no_effort_knob"),
        "{top_human}"
    );

    let rows_envelope = run_boss(
        engine.socket_str(),
        &["cost", "rows", "--since", "1d", "--depth", "run"],
    )?;
    let rows_json = &rows_envelope["report"];
    let mut effort_values = Vec::new();
    collect_field_values(rows_json, "effort_value", &mut effort_values);
    for value in ["high", "xhigh", "medium", "none"] {
        assert!(effort_values.contains(&value), "missing {value} in {rows_json}");
    }
    let grouped_rows = run_boss(
        engine.socket_str(),
        &["cost", "rows", "--since", "1d", "--group-by", "effort_value"],
    )?;
    for value in ["high", "xhigh", "medium", "none"] {
        assert!(
            grouped_rows["report"]["groups"]
                .as_array()
                .unwrap()
                .iter()
                .any(|group| group["key"][0]["value"] == value),
            "missing {value} group: {grouped_rows}"
        );
    }
    let rows_human = run_boss_human(
        engine.socket_str(),
        &["cost", "rows", "--since", "1d", "--depth", "run"],
    )?;
    assert!(
        rows_human.contains("EFFORT VALUE") && rows_human.contains("EFFORT SOURCE"),
        "{rows_human}"
    );
    assert!(
        rows_human.contains("none") && rows_human.contains("no_effort_knob"),
        "{rows_human}"
    );

    let human = run_boss_human(engine.socket_str(), &["cost", "window", "--since", "1d"])?;
    assert!(human.contains("BY DRIVER"), "{human}");
    assert!(human.contains("BY DRIVER EFFORT"), "{human}");
    assert!(human.contains("BY DRIVER EFFORT SOURCE"), "{human}");
    assert!(human.contains("COVERAGE BY DRIVER"), "{human}");
    assert!(human.contains("not provided"), "{human}");
    assert!(human.contains("MEASURED"), "{human}");
    assert!(human.contains("UNMEASURED"), "{human}");
    for driver in [DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK, DRIVER_SLUG_AGY] {
        assert!(human.contains(driver), "missing {driver} in:\n{human}");
    }
    Ok(())
}

fn driver_bucket<'a>(report: &'a Value, driver: &str) -> &'a Value {
    dimension_bucket(report, "by_driver", driver)
}

fn dimension_bucket<'a>(report: &'a Value, dimension: &str, label: &str) -> &'a Value {
    report[dimension]
        .as_array()
        .unwrap_or_else(|| panic!("{dimension} array"))
        .iter()
        .find(|bucket| bucket["label"] == label)
        .unwrap_or_else(|| panic!("missing {dimension} bucket {label}: {report}"))
}

fn collect_field_values<'a>(value: &'a Value, field: &str, out: &mut Vec<&'a str>) {
    match value {
        Value::Object(map) => {
            if let Some(value) = map.get(field).and_then(Value::as_str) {
                out.push(value);
            }
            for child in map.values() {
                collect_field_values(child, field, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_field_values(child, field, out);
            }
        }
        _ => {}
    }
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
    let exec = db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(&task.id)
            .explicit_start(true)
            .build(),
    )?;
    let (effort_value, effort_source) = if seed.driver == DRIVER_SLUG_AGY {
        (None, "no_effort_knob")
    } else {
        (
            Some(match seed.driver {
                DRIVER_SLUG_CLAUDE => "high",
                DRIVER_SLUG_CODEX => "xhigh",
                _ => "medium",
            }),
            "effort_level",
        )
    };
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&exec.id)
            .driver(seed.driver)
            .model(seed.model)
            .effort_level(EffortLevel::Small)
            .maybe_effort_value(effort_value)
            .effort_source(effort_source)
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
