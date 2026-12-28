//! Exercise clap, RPC, database filtering and both output formats together.
use anyhow::Result;
use boss_client::BossClient;
use boss_engine::work::ExecutionLaunchRecord;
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
    for (index, name) in ["Query alpha", "Query beta"].into_iter().enumerate() {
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
        let (effort_value, effort_source) = if index == 0 {
            (Some("high"), "effort_level")
        } else {
            (None, "no_effort_knob")
        };
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&execution.id)
                .driver("codex")
                .model("model-x")
                .effort_level(EffortLevel::Medium)
                .maybe_effort_value(effort_value)
                .effort_source(effort_source)
                .build(),
        )?;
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
    let high = rows["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == ids[0].0.as_str())
        .unwrap();
    assert_eq!(high["effort_value"], "high");
    assert_eq!(high["effort_source"], "effort_level");
    let no_knob = rows["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == ids[1].0.as_str())
        .unwrap();
    assert_eq!(no_knob["effort_value"], "none");
    assert_eq!(no_knob["effort_source"], "no_effort_knob");

    let filtered = run_boss(
        engine.socket_str(),
        &[
            "execution",
            "list",
            "--effort-value",
            "high",
            "--effort-source",
            "effort_level",
        ],
    )?;
    assert_eq!(filtered["rows"].as_array().unwrap().len(), 1, "{filtered}");
    assert_eq!(filtered["rows"][0]["id"], ids[0].0.as_str());
    let no_knob = run_boss(engine.socket_str(), &["execution", "list", "--effort-value", "none"])?;
    assert_eq!(no_knob["rows"].as_array().unwrap().len(), 1, "{no_knob}");
    assert_eq!(no_knob["rows"][0]["id"], ids[1].0.as_str());
    let grouped_by_effort = run_boss(
        engine.socket_str(),
        &["execution", "list", "--group-by", "effort_value,effort_source"],
    )?;
    assert_eq!(
        grouped_by_effort["group_by"],
        serde_json::json!(["effort_value", "effort_source"])
    );
    for (value, source) in [("high", "effort_level"), ("none", "no_effort_knob")] {
        assert!(
            grouped_by_effort["groups"].as_array().unwrap().iter().any(|group| {
                group["count"] == 1
                    && group["keys"]["effort_value"] == value
                    && group["keys"]["effort_source"] == source
            }),
            "{grouped_by_effort}"
        );
    }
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
    let scoped = run_boss(engine.socket_str(), &["execution", "list", "--product", &ids[0].1])?;
    assert_eq!(scoped["rows"].as_array().unwrap().len(), 1);
    let human = run_boss_human(engine.socket_str(), &["execution", "list", "--product", &ids[0].1])?;
    assert!(human.contains(&ids[0].2), "{human}");
    assert!(human.contains(&ids[0].1), "{human}");
    assert!(human.contains("Effort value"), "{human}");
    assert!(human.contains("high") && human.contains("effort_level"), "{human}");
    let human = run_boss_human(engine.socket_str(), &["execution", "list"])?;
    assert!(human.contains("none") && human.contains("no_effort_knob"), "{human}");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execution_list_and_task_executions_expose_completion_source() -> Result<()> {
    use boss_engine::work::{WorkerPrCompletionExtras, WorkerPrCompletionTarget};
    use boss_protocol::execution_completion_source as cs;

    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let db = engine.db()?;
    let product = create_product(&mut client, "Completion source CLI").await?;
    let chore_proposal = create_chore_with(
        &mut client,
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Completed via proposal")
            .autostart(false)
            .build(),
    )
    .await?;
    let chore_staged = create_chore_with(
        &mut client,
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Completed via stop staged")
            .autostart(false)
            .build(),
    )
    .await?;
    let chore_live = create_chore_with(
        &mut client,
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Not completed yet")
            .autostart(false)
            .build(),
    )
    .await?;

    let exec_proposal = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&chore_proposal.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )?;
    db.start_execution_run(&exec_proposal.id, "w-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")?;
    db.record_worker_pr_completion_with_extras(
        &exec_proposal.id,
        "https://github.com/spinyfin/mono/pull/701",
        WorkerPrCompletionTarget::InReview,
        WorkerPrCompletionExtras::builder()
            .completion_source(cs::PROPOSAL)
            .build(),
    )?;

    let exec_staged = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&chore_staged.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )?;
    db.start_execution_run(&exec_staged.id, "w-2", "repo-1", "lease-2", "ws-2", "/tmp/ws-2")?;
    db.record_worker_pr_completion_with_extras(
        &exec_staged.id,
        "https://github.com/spinyfin/mono/pull/702",
        WorkerPrCompletionTarget::InReview,
        WorkerPrCompletionExtras::builder()
            .completion_source(cs::STOP_STAGED)
            .build(),
    )?;

    let exec_live = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&chore_live.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )?;

    // `boss task executions <id> --json` exposes completion_source (or null when uncompleted).
    let proposal_history = run_boss(engine.socket_str(), &["task", "executions", &chore_proposal.id])?;
    let proposal_exec = &proposal_history["executions"][0];
    assert_eq!(proposal_exec["id"], exec_proposal.id);
    assert_eq!(proposal_exec["completion_source"], cs::PROPOSAL);

    let live_history = run_boss(engine.socket_str(), &["task", "executions", &chore_live.id])?;
    let live_exec = &live_history["executions"][0];
    assert_eq!(live_exec["id"], exec_live.id);
    assert!(
        live_exec.as_object().unwrap().contains_key("completion_source") && live_exec["completion_source"].is_null(),
        "expected explicit null completion_source on uncompleted execution: {live_exec}"
    );

    // `boss execution list --json`, `--completion-source`, and `--group-by completion_source`.
    let only_proposal = run_boss(
        engine.socket_str(),
        &["execution", "list", "--completion-source", cs::PROPOSAL],
    )?;
    assert_eq!(only_proposal["rows"].as_array().unwrap().len(), 1, "{only_proposal}");
    assert_eq!(only_proposal["rows"][0]["id"], exec_proposal.id);
    assert_eq!(only_proposal["rows"][0]["completion_source"], cs::PROPOSAL);

    let unset = run_boss(
        engine.socket_str(),
        &["execution", "list", "--completion-source", "(unset)"],
    )?;
    assert!(
        unset["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == exec_live.id && row["completion_source"].is_null()),
        "{unset}"
    );

    let grouped = run_boss(
        engine.socket_str(),
        &["execution", "list", "--group-by", "completion_source"],
    )?;
    assert_eq!(grouped["group_by"], serde_json::json!(["completion_source"]));
    for expected in [
        serde_json::json!(cs::PROPOSAL),
        serde_json::json!(cs::STOP_STAGED),
        serde_json::Value::Null,
    ] {
        assert!(
            grouped["groups"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["keys"]["completion_source"] == expected && g["count"] == 1),
            "missing group {expected}: {grouped}"
        );
    }

    let human = run_boss_human(engine.socket_str(), &["execution", "list"])?;
    assert!(human.contains("Completion source"), "{human}");
    assert!(
        human.contains(cs::PROPOSAL) && human.contains(cs::STOP_STAGED),
        "{human}"
    );
    let task_human = run_boss_human(engine.socket_str(), &["task", "executions", &chore_proposal.id])?;
    assert!(task_human.contains("completion_source=proposal"), "{task_human}");
    Ok(())
}
