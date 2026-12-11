//! Exercise clap, RPC, database filtering and both output formats together.
use anyhow::Result;
use boss_client::BossClient;
use boss_protocol::{
    CreateChoreInput, CreateExecutionInput, EffortLevel, ExecutionKind, ExecutionStatus, ReasoningMode,
};
use common::{run_boss, run_boss_expect_failure, run_boss_human};
use harness::{TestEngine, create_chore_with, create_product};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execution_query_lists_and_groups_across_products() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let db = engine.db()?;
    let mut ids = Vec::new();
    for (idx, name) in ["Query alpha", "Query beta"].into_iter().enumerate() {
        let product = create_product(&mut client, name).await?;
        let chore = create_chore_with(
            &mut client,
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Inspect history")
                .autostart(false)
                .reasoning(ReasoningMode::Investigation)
                .build(),
        )
        .await?;
        let execution = db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )?;
        db.record_execution_launch_config(&execution.id, "codex", "model-x", Some(EffortLevel::Medium))?;
        if idx == 0 {
            db.connect()?.execute(
                "UPDATE work_executions SET effort_value = 'high', effort_source = 'effort_level' WHERE id = ?1",
                [&execution.id],
            )?;
        } else {
            db.connect()?.execute(
                "UPDATE work_executions SET effort_value = NULL, effort_source = 'no_effort_knob' WHERE id = ?1",
                [&execution.id],
            )?;
        }
        ids.push((execution.id, product.slug, format!("T{}", chore.short_id.unwrap())));
    }
    let rows = run_boss(
        engine.socket_str(),
        &[
            "execution",
            "list",
            "--since",
            "1d",
            "--model",
            "model-x",
            "--driver",
            "codex",
            "--effort",
            "medium",
            "--status",
            "ready,completed",
            "--kind",
            "chore_implementation",
        ],
    )?;
    assert_eq!(rows["rows"].as_array().unwrap().len(), 2, "{rows}");
    for (id, slug, label) in &ids {
        let row = rows["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == *id)
            .unwrap();
        assert_eq!(row["product_slug"], *slug);
        assert_eq!(row["work_item_short_id"], *label);
    }
    let alpha = rows["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == ids[0].0.as_str())
        .unwrap();
    assert_eq!(alpha["effort_value"], "high");
    assert_eq!(alpha["effort_source"], "effort_level");
    let beta = rows["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == ids[1].0.as_str())
        .unwrap();
    assert_eq!(beta["effort_value"], "none");
    assert_eq!(beta["effort_source"], "no_effort_knob");

    let no_knob = run_boss(engine.socket_str(), &["execution", "list", "--effort-value", "none"])?;
    assert_eq!(no_knob["rows"].as_array().unwrap().len(), 1, "{no_knob}");
    assert_eq!(no_knob["rows"][0]["id"], ids[1].0.as_str());
    let by_source = run_boss(
        engine.socket_str(),
        &["execution", "list", "--effort-source", "no_effort_knob"],
    )?;
    assert_eq!(by_source["rows"].as_array().unwrap().len(), 1, "{by_source}");
    assert_eq!(by_source["rows"][0]["id"], ids[1].0.as_str());
    let unknown = run_boss(engine.socket_str(), &["execution", "list", "--effort-value", "(unset)"])?;
    assert!(unknown["rows"].as_array().unwrap().is_empty(), "{unknown}");
    let grouped = run_boss(
        engine.socket_str(),
        &[
            "execution",
            "list",
            "--group-by",
            "status,model",
            "--group-by",
            "reasoning",
        ],
    )?;
    assert_eq!(grouped["group_by"], serde_json::json!(["status", "model", "reasoning"]));
    assert_eq!(grouped["groups"][0]["count"], 2);
    assert_eq!(grouped["groups"][0]["keys"]["reasoning"], "investigation");
    let effort_groups = run_boss(
        engine.socket_str(),
        &["execution", "list", "--group-by", "effort_value,effort_source"],
    )?;
    let groups = effort_groups["groups"].as_array().unwrap();
    assert!(groups.iter().any(|group| {
        group["keys"]["effort_value"] == "high"
            && group["keys"]["effort_source"] == "effort_level"
            && group["count"] == 1
    }));
    assert!(groups.iter().any(|group| {
        group["keys"]["effort_value"] == "none"
            && group["keys"]["effort_source"] == "no_effort_knob"
            && group["count"] == 1
    }));
    let scoped = run_boss(engine.socket_str(), &["execution", "list", "--product", &ids[0].1])?;
    assert_eq!(scoped["rows"].as_array().unwrap().len(), 1);
    let human = run_boss_human(engine.socket_str(), &["execution", "list", "--product", &ids[0].1])?;
    assert!(human.contains(&ids[0].2), "{human}");
    assert!(human.contains(&ids[0].1), "{human}");
    let human = run_boss_human(
        engine.socket_str(),
        &["execution", "list", "--group-by", "driver,reasoning"],
    )?;
    assert!(
        human.contains("codex") && human.contains("investigation") && human.contains("count"),
        "{human}"
    );
    let empty = run_boss(
        engine.socket_str(),
        &["execution", "list", "--error-match", "never recorded"],
    )?;
    assert_eq!(empty["rows"], serde_json::json!([]));
    for args in [
        vec!["execution", "list", "--group-by", "invalid"],
        vec!["execution", "list", "--since", "invalid"],
    ] {
        assert!(!run_boss_expect_failure(engine.socket_str(), &args)?.is_empty());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execution_query_lists_a_pre_start_failure_under_its_allocated_driver() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let db = engine.db()?;
    // Exercise launch-time refusal history with admission protection disabled;
    // allocation must not depend on whether this test host has Kiro installed.
    db.set_driver_cli_admission_enabled(false)?;
    let product = create_product(&mut client, "Kiro listing").await?;
    let chore = create_chore_with(
        &mut client,
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Kiro spawn")
            .autostart(false)
            .driver("kiro")
            .build(),
    )
    .await?;
    let execution = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&chore.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )?;
    assert_eq!(execution.driver.as_deref(), Some("kiro"));
    db.connect()?.execute(
        "UPDATE work_executions SET status = 'failed', last_error = 'kiro admission refused (unsupported_version)'
         WHERE id = ?1",
        [&execution.id],
    )?;
    let rows = run_boss(
        engine.socket_str(),
        &["execution", "list", "--driver", "kiro", "--status", "failed"],
    )?;
    let row = rows["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == execution.id)
        .unwrap_or_else(|| panic!("expected the failed kiro execution in {rows}"));
    assert_eq!(row["status"], "failed");
    assert_eq!(row["driver"], "kiro");
    assert_eq!(row["last_error"], "kiro admission refused (unsupported_version)");
    let grouped = run_boss(engine.socket_str(), &["execution", "list", "--group-by", "driver"])?;
    assert!(
        grouped["groups"].as_array().unwrap().iter().any(|group| {
            group["keys"]["driver"] == "kiro" && group["count"].as_u64().is_some_and(|count| count >= 1)
        }),
        "{grouped}"
    );
    Ok(())
}
