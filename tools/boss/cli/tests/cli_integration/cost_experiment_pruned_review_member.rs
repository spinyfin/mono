//! End-to-end CLI regression test for `boss cost experiment` when
//! `pr_review_batch_members` contains rows with `execution_id IS NULL`
//! (produced in production when `WorkDb::prune_terminal_executions` prunes an
//! aged-out never-started review execution via `ON DELETE SET NULL`, or when a
//! failed batch member has no execution).

use anyhow::Result;
use boss_client::BossClient;
use boss_engine::work::{DEFAULT_RETENTION_MAX_AGE_SECS, ExecutionLaunchRecord, ExecutionRetentionPolicy};
use boss_protocol::{
    CreateChoreInput, CreateExecutionInput, CreateRunInput, DRIVER_SLUG_CLAUDE, ExecutionKind, ExecutionStatus,
};
use common::{run_boss, run_boss_human};
use harness::{TestEngine, create_chore_with, create_product};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cost_experiment_succeeds_across_all_experiments_with_pruned_review_batch_member() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let db = engine.db()?;
    let product = create_product(&mut client, "Experiment readout").await?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let stale_created = now - DEFAULT_RETENTION_MAX_AGE_SECS - 86_400;

    let treated_chore = create_chore_with(
        &mut client,
        CreateChoreInput::builder()
            .product_id(product.id.clone())
            .name("Treated Claude family")
            .autostart(false)
            .build(),
    )
    .await?;
    let review_fix_chore = create_chore_with(
        &mut client,
        CreateChoreInput::builder()
            .product_id(product.id.clone())
            .name("Review fix revision")
            .autostart(false)
            .build(),
    )
    .await?;
    let control_chore = create_chore_with(
        &mut client,
        CreateChoreInput::builder()
            .product_id(product.id.clone())
            .name("Control Claude family")
            .autostart(false)
            .build(),
    )
    .await?;

    let add_measured_run = |execution_id: &str, at: i64, input_tokens: i64| -> Result<()> {
        let run = db.create_run(
            CreateRunInput::builder()
                .execution_id(execution_id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )?;
        let tokens_str = input_tokens.to_string();
        let at_str = at.to_string();
        let end_str = (at + 5).to_string();
        let conn = db.connect()?;
        conn.execute(
            "UPDATE work_runs SET model = 'claude-sonnet-4-5', input_tokens = CAST(?2 AS INTEGER), output_tokens = 0,
                                  cache_creation_tokens = 0, cache_read_tokens = 0,
                                  created_at = ?3, started_at = ?3, finished_at = ?4
             WHERE id = ?1",
            [run.id.as_str(), tokens_str.as_str(), at_str.as_str(), end_str.as_str()],
        )?;
        Ok(())
    };

    let treated_arms = r#"{"claude_lean_environment_v2":"treatment"}"#;
    let control_arms = r#"{"claude_lean_environment_v2":"control"}"#;

    let make_exec = |work_item_id: &str, kind: ExecutionKind, status: ExecutionStatus| -> Result<_> {
        db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id)
                .kind(kind)
                .status(status)
                .build(),
        )
    };

    let treated_impl = make_exec(
        &treated_chore.id,
        ExecutionKind::ChoreImplementation,
        ExecutionStatus::Ready,
    )?;
    let abandoned_leaf = make_exec(&treated_chore.id, ExecutionKind::PrReview, ExecutionStatus::Abandoned)?;
    let retried_leaf = make_exec(&treated_chore.id, ExecutionKind::PrReview, ExecutionStatus::Ready)?;
    let supervisor = make_exec(&treated_chore.id, ExecutionKind::PrReview, ExecutionStatus::Ready)?;
    let review_fix_exec = make_exec(
        &review_fix_chore.id,
        ExecutionKind::RevisionImplementation,
        ExecutionStatus::Ready,
    )?;
    let control_impl = make_exec(
        &control_chore.id,
        ExecutionKind::ChoreImplementation,
        ExecutionStatus::Ready,
    )?;

    {
        let conn = db.connect()?;
        conn.execute(
            "UPDATE tasks SET pr_url = 'https://github.com/test/boss/pull/201', status = 'in_review' WHERE id = ?1",
            [treated_chore.id.as_str()],
        )?;
        conn.execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, created_via = 'pr_review:verdict_cli_1',
                              status = 'in_review'
             WHERE id = ?1",
            [review_fix_chore.id.as_str(), treated_chore.id.as_str()],
        )?;
        conn.execute(
            "UPDATE tasks SET pr_url = 'https://github.com/test/boss/pull/202', status = 'in_review' WHERE id = ?1",
            [control_chore.id.as_str()],
        )?;
    }

    for (exec_id, arms) in [
        (&treated_impl.id, treated_arms),
        (&retried_leaf.id, treated_arms),
        (&supervisor.id, treated_arms),
        (&review_fix_exec.id, treated_arms),
        (&control_impl.id, control_arms),
    ] {
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(exec_id)
                .driver(DRIVER_SLUG_CLAUDE)
                .model("claude-sonnet-4-5")
                .experiment_arms(arms)
                .build(),
        )?;
    }

    {
        let conn = db.connect()?;
        let t_600 = (now - 600).to_string();
        let t_580 = (now - 580).to_string();
        let t_550 = (now - 550).to_string();
        let t_520 = (now - 520).to_string();
        let t_510 = (now - 510).to_string();
        let t_500 = (now - 500).to_string();
        let t_480 = (now - 480).to_string();
        let t_450 = (now - 450).to_string();
        let t_430 = (now - 430).to_string();
        let t_400 = (now - 400).to_string();
        let t_360 = (now - 360).to_string();
        let t_300 = (now - 300).to_string();
        let t_250 = (now - 250).to_string();
        let stale_str = stale_created.to_string();

        conn.execute(
            "UPDATE work_executions SET status = 'completed', created_at = ?2, started_at = ?2, finished_at = ?3
             WHERE id = ?1",
            [treated_impl.id.as_str(), t_600.as_str(), t_550.as_str()],
        )?;
        conn.execute(
            "UPDATE work_executions SET kind = 'pr_review', status = 'abandoned', started_at = NULL, created_at = ?2
             WHERE id = ?1",
            [abandoned_leaf.id.as_str(), stale_str.as_str()],
        )?;
        conn.execute(
            "UPDATE work_executions SET kind = 'pr_review', status = 'completed',
                                        created_at = ?2, started_at = ?2, finished_at = ?3
             WHERE id = ?1",
            [retried_leaf.id.as_str(), t_500.as_str(), t_480.as_str()],
        )?;
        conn.execute(
            "UPDATE work_executions SET kind = 'pr_review', status = 'completed',
                                        created_at = ?2, started_at = ?2, finished_at = ?3
             WHERE id = ?1",
            [supervisor.id.as_str(), t_450.as_str(), t_430.as_str()],
        )?;
        conn.execute(
            "UPDATE work_executions SET kind = 'revision_implementation', status = 'completed',
                                        created_at = ?2, started_at = ?2, finished_at = ?3
             WHERE id = ?1",
            [review_fix_exec.id.as_str(), t_400.as_str(), t_360.as_str()],
        )?;
        conn.execute(
            "UPDATE work_executions SET status = 'completed', created_at = ?2, started_at = ?2, finished_at = ?3
             WHERE id = ?1",
            [control_impl.id.as_str(), t_580.as_str(), t_520.as_str()],
        )?;

        conn.execute(
            "INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase,
                                            pr_number, pr_url, status, target_sha, updated_at)
             VALUES ('batch_cli_1', ?1, 'base1', '{}', ?2, 'pre_merge', 201,
                     'https://github.com/test/boss/pull/201', 'completed', 'head1', ?2),
                    ('batch_cli_2', ?3, 'base2', '{}', ?4, 'pre_merge', 202,
                     'https://github.com/test/boss/pull/202', 'failed', 'head2', ?4)",
            [
                treated_chore.id.as_str(),
                t_510.as_str(),
                control_chore.id.as_str(),
                t_500.as_str(),
            ],
        )?;
        conn.execute(
            "INSERT INTO pr_review_batch_members (id, batch_id, attempt, created_at, provider_effort,
                     requested_driver, resolved_model, role, status, updated_at, execution_id, report_proposal_id)
             VALUES ('rvm_cli_abandoned', 'batch_cli_1', 1, ?1, 'medium', 'claude', 'claude-sonnet-4-5',
                     'claude_reviewer', 'failed', ?1, ?2, NULL),
                    ('rvm_cli_retried', 'batch_cli_1', 2, ?1, 'medium', 'claude', 'claude-sonnet-4-5',
                     'claude_reviewer', 'reported', ?1, ?3, NULL),
                    ('rvm_cli_supervisor', 'batch_cli_1', 1, ?1, 'medium', 'claude', 'claude-sonnet-4-5',
                     'supervisor', 'reported', ?1, ?4, NULL),
                    ('rvm_cli_null', 'batch_cli_2', 1, ?1, 'medium', 'codex', 'gpt-5',
                     'codex_reviewer', 'failed', ?1, NULL, NULL)",
            [
                t_510.as_str(),
                abandoned_leaf.id.as_str(),
                retried_leaf.id.as_str(),
                supervisor.id.as_str(),
            ],
        )?;
        conn.execute(
            "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, findings_count, revision_warranted,
                                             gate_outcome, revision_task_id, created_at, batch_id)
             VALUES ('verdict_cli_1', ?1, ?2, 1, 1, 'completed_with_findings', ?3, ?4, 'batch_cli_1')",
            [
                supervisor.id.as_str(),
                treated_chore.id.as_str(),
                review_fix_chore.id.as_str(),
                t_430.as_str(),
            ],
        )?;
        conn.execute(
            "UPDATE pr_family_outcomes SET opened_at = ?2, merged_at = ?3 WHERE work_item_id = ?1",
            [treated_chore.id.as_str(), t_600.as_str(), t_300.as_str()],
        )?;
        conn.execute(
            "UPDATE pr_family_outcomes SET opened_at = ?2, merged_at = ?3 WHERE work_item_id = ?1",
            [control_chore.id.as_str(), t_580.as_str(), t_250.as_str()],
        )?;
        conn.execute(
            "UPDATE tasks SET status = 'done', completed_at = ?4 WHERE id IN (?1, ?2, ?3)",
            [
                treated_chore.id.as_str(),
                review_fix_chore.id.as_str(),
                control_chore.id.as_str(),
                t_250.as_str(),
            ],
        )?;
    }

    add_measured_run(&treated_impl.id, now - 590, 1_000)?;
    add_measured_run(&retried_leaf.id, now - 490, 200)?;
    add_measured_run(&supervisor.id, now - 440, 50)?;
    add_measured_run(&review_fix_exec.id, now - 390, 300)?;
    add_measured_run(&control_impl.id, now - 570, 1_200)?;

    let pruned = db.prune_terminal_executions(
        ExecutionRetentionPolicy {
            max_age_secs: DEFAULT_RETENTION_MAX_AGE_SECS,
            keep_per_work_item: 0,
        },
        now,
        false,
    )?;
    assert_eq!(pruned.deleted, 1);

    // Unscoped `boss cost experiment` returns the live experiment registry.
    let listing_envelope = run_boss(engine.socket_str(), &["cost", "experiment"])?;
    let experiments = listing_envelope["report"]["experiments"]
        .as_array()
        .expect("experiments array");
    assert!(
        experiments
            .iter()
            .all(|entry| entry["key"] != "claude_lean_environment_v2"),
        "claude_lean_environment_v2 is retired and must not remain listed"
    );

    let mut split_count = 0usize;
    for entry in experiments {
        let key = entry["key"].as_str().expect("experiment key");
        if entry["splits"].as_bool() == Some(true) {
            split_count += 1;
        }
        let readout = run_boss(engine.socket_str(), &["cost", "experiment", key])?;
        assert_eq!(readout["report"]["outcomes"]["experiment"], key);
        if entry["primary_stage"].is_string() {
            let reached = run_boss(engine.socket_str(), &["cost", "experiment", key, "--reached-stage"])?;
            assert_eq!(reached["report"]["outcomes"]["experiment"], key);
        }
    }
    assert!(
        split_count > 1,
        "expected multiple split experiments, checked {split_count}"
    );

    // Verify exact values for `claude_lean_environment_v2` in JSON and human output.
    let lean_envelope = run_boss(
        engine.socket_str(),
        &["cost", "experiment", "claude_lean_environment_v2"],
    )?;
    let arms = lean_envelope["report"]["outcomes"]["arms"]
        .as_array()
        .expect("arms array");
    let treatment = arms
        .iter()
        .find(|arm| arm["arm"] == "treatment")
        .expect("treatment arm");
    let control = arms.iter().find(|arm| arm["arm"] == "control").expect("control arm");

    assert_eq!(treatment["outcomes"]["families"], 1, "{treatment}");
    assert_eq!(treatment["outcomes"]["merged_families"], 1, "{treatment}");
    assert_eq!(treatment["outcomes"]["review_batches"], 1, "{treatment}");
    assert_eq!(
        treatment["outcomes"]["merged_cost"]["total_tokens"], 1_550,
        "{treatment}"
    );
    assert_eq!(
        treatment["outcomes"]["review_round_tokens"][0]["round"], "pre_merge_round_1",
        "{treatment}"
    );
    assert_eq!(
        treatment["outcomes"]["review_round_tokens"][0]["review_tokens"], 250,
        "{treatment}"
    );
    assert_eq!(
        treatment["outcomes"]["review_round_tokens"][0]["revision_tokens"], 300,
        "{treatment}"
    );

    assert_eq!(control["outcomes"]["families"], 1, "{control}");
    assert_eq!(control["outcomes"]["merged_families"], 1, "{control}");
    assert_eq!(control["outcomes"]["review_batches"], 1, "{control}");
    assert_eq!(control["outcomes"]["merged_cost"]["total_tokens"], 1_200, "{control}");

    let human = run_boss_human(
        engine.socket_str(),
        &["cost", "experiment", "claude_lean_environment_v2"],
    )?;
    assert!(human.contains("claude_lean_environment_v2"), "{human}");
    assert!(
        human.contains("was dropped on 2026-12-22"),
        "historical readout must say the experiment was dropped; got {human}"
    );

    Ok(())
}
