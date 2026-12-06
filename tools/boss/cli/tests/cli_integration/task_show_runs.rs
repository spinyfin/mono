//! Regression: `boss task show` / `task executions` must surface every
//! `work_runs` row for an execution, including when the parent execution is
//! still live and `work_runs.model` is NULL.

use anyhow::{Result, anyhow};
use boss_client::BossClient;
use boss_protocol::{CreateExecutionInput, CreateRunInput, ExecutionKind, ExecutionStatus};
use serde_json::Value;

use common::{run_boss, run_boss_human};
use harness::{TestEngine, create_chore, create_product};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dismiss_question_cli_records_history_and_rejects_late_answers() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Question history").await?;
    let chore = create_chore(&mut client, &product.id, "Choose an approach").await?;
    let db = engine.db()?;
    let execution = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&chore.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )?;
    let question_payload = serde_json::json!({"outcome": "blocked", "summary": "Needs a decision",
        "question": {"text": "Continue?", "answer_type": {"kind": "yes_no"}, "explanation": "Both choices need a decision."}});
    db.submit_worker_proposal_with_liveness(
        boss_engine::work::SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &chore.id,
            kind: boss_protocol::ProposalKind::RunDone,
            payload_json: &question_payload.to_string(),
            idempotency_key: "question-history",
        },
        &|_| false,
    )?
    .map_err(|err| anyhow!("{err:?}"))?;
    db.record_worker_awaiting_operator_answer(
        &execution.id,
        "Needs a decision",
        &boss_protocol::OperatorQuestion {
            text: "Continue?".into(),
            answer_type: boss_protocol::OperatorAnswerType::YesNo,
            explanation: "Both choices need a decision.".into(),
        },
    )?;
    let question = db.list_operator_questions(&chore.id)?[0].question.id.clone();
    let dismissed = run_boss(
        engine.socket_str(),
        &[
            "task",
            "dismiss-question",
            &chore.id,
            "--question",
            &question,
            "--note",
            "Neither choice fits",
        ],
    )?;
    assert_eq!(dismissed["blocked_reason"], "question_dismissed", "{dismissed}");
    let shown = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    let history = &shown["operator_questions"][0];
    assert_eq!(history["status"], "dismissed");
    assert_eq!(history["dismissal"]["note"], "Neither choice fits");
    assert!(history["answer"].is_null());
    let human = run_boss_human(engine.socket_str(), &["task", "show", &chore.id])?;
    assert!(human.contains("Dismissed by:"));
    assert!(human.contains("Neither choice fits"));
    let error = common::run_boss_expect_failure(engine.socket_str(), &["task", "answer", &question, "--yes"])?;
    assert!(error.contains("dismissed"), "{error}");
    assert_eq!(db.list_executions(Some(&chore.id))?.len(), 1);
    Ok(())
}

fn execution_json<'a>(value: &'a Value, id: &str) -> Result<&'a Value> {
    value["executions"]
        .as_array()
        .ok_or_else(|| anyhow!("executions is not an array: {value}"))?
        .iter()
        .find(|row| row["id"].as_str() == Some(id))
        .ok_or_else(|| anyhow!("missing execution {id} in {value}"))
}

fn assert_run_surfaced(execution: &Value, run_id: &str, transcript_path: &str) -> Result<()> {
    let runs = execution["runs"]
        .as_array()
        .ok_or_else(|| anyhow!("runs is not an array: {execution}"))?;
    assert_eq!(
        runs.len(),
        1,
        "expected one work_runs row for {}, got {runs:?}",
        execution["id"]
    );
    assert_eq!(runs[0]["id"].as_str(), Some(run_id));
    assert_eq!(runs[0]["transcript_path"].as_str(), Some(transcript_path));
    assert!(
        execution.get("runs_unavailable").is_none(),
        "coordinator-tier ListRuns must not mark runs unavailable: {execution}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_show_and_executions_surface_runs_for_running_and_completed_parents() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Boss").await?;
    let chore = create_chore(&mut client, &product.id, "Investigate run history").await?;
    let db = engine.db()?;

    let running = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )?;
    let completed = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Completed)
            .build(),
    )?;

    let running_transcript = "/tmp/running-exec/transcripts/updates.jsonl";
    let completed_transcript = "/tmp/completed-exec/transcripts/updates.jsonl";
    let running_run = db.create_run(
        CreateRunInput::builder()
            .execution_id(running.id.clone())
            .agent_id("worker-2")
            .status("completed")
            .transcript_path(running_transcript)
            .started_at("1000")
            .finished_at("2000")
            .build(),
    )?;
    let completed_run = db.create_run(
        CreateRunInput::builder()
            .execution_id(completed.id.clone())
            .agent_id("worker-1")
            .status("completed")
            .transcript_path(completed_transcript)
            .started_at("900")
            .finished_at("1100")
            .build(),
    )?;

    let show = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_run_surfaced(execution_json(&show, &running.id)?, &running_run.id, running_transcript)?;
    assert_run_surfaced(
        execution_json(&show, &completed.id)?,
        &completed_run.id,
        completed_transcript,
    )?;

    let ledger = run_boss(engine.socket_str(), &["task", "executions", &chore.id])?;
    assert_run_surfaced(
        execution_json(&ledger, &running.id)?,
        &running_run.id,
        running_transcript,
    )?;
    assert_run_surfaced(
        execution_json(&ledger, &completed.id)?,
        &completed_run.id,
        completed_transcript,
    )?;

    let human = run_boss_human(engine.socket_str(), &["task", "show", &chore.id])?;
    assert!(
        human.contains(&running_run.id),
        "human task show must print the running execution's run: {human}"
    );
    assert!(
        human.contains(&completed_run.id),
        "human task show must print the completed execution's run: {human}"
    );
    Ok(())
}

/// A review revision's description in the shape the engine renders: each
/// finding's severity, id and the reviewer sources that raised it.
const REVISION_DESCRIPTION: &str = "### [high] Missing null guard\n\
     **Finding id:** `f_1`  \n\
     **Sources:** `claude_reviewer`, `codex_reviewer`  \n\
     **File:** `src/lib.rs`\n\n\
     Add a guard.\n\n\
     ### [medium] Missing edge test\n\
     **Finding id:** `f_2`  \n\
     **Sources:** `grok_reviewer`  \n\
     **File:** `src/lib.rs`\n\n\
     Add a test.\n\n\
     ### [low] Naming\n\
     **Finding id:** `f_3`  \n\
     **Sources:** `grok_reviewer`  \n\
     **File:** `src/lib.rs`\n\n\
     Rename it.\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn report_findings_reports_seeded_dispositions_and_task_show_lists_them() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Rejections").await?;
    let chore = create_chore(&mut client, &product.id, "Parent change").await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let db = engine.db()?;
    db.connect()?.execute_batch(&format!(
        "INSERT INTO tasks (id, product_id, kind, name, description, status, parent_task_id, created_via, created_at, updated_at)
         VALUES ('task_rev', '{product_id}', 'revision', 'PR #7 review: 3 finding(s)', '{REVISION_DESCRIPTION}', 'active',
                 '{chore_id}', 'pr_review:prp_1', '{now}', '{now}');
         INSERT INTO pr_review_finding_dispositions
             (id, proposal_id, work_item_id, review_round, finding_id, severity, reviewer_sources_json,
              disposition, evidence, triggered_confirmation, confirmation_question_id, owner_answer, owner_answered_at, created_at, updated_at)
         VALUES
             ('fdp_1', 'prp_1', 'task_rev', 1, 'f_1', 'high', '[\"claude_reviewer\",\"codex_reviewer\"]',
              'rejected_premise', 'src/lib.rs:42 already returns early on None', 1, 'oq_1', 'overturned', '{now}', '{now}', '{now}'),
             ('fdp_2', 'prp_2', 'task_rev', 1, 'f_2', 'medium', '[\"grok_reviewer\"]',
              'already_handled', 'src/lib.rs:80 has the edge test', 1, 'oq_1', 'overturned', '{now}', '{now}', '{now}');",
        product_id = product.id,
        chore_id = chore.id,
    ))?;

    let report = run_boss(engine.socket_str(), &["report", "findings"])?;
    assert_eq!(report["stats"]["findings_total"], 3, "{report}");
    assert_eq!(report["stats"]["rejected_total"], 2, "{report}");
    assert_eq!(report["rows"].as_array().map(Vec::len), Some(2), "{report}");
    let group = |name: &str, key: &str| -> Result<Value> {
        report["stats"][name]
            .as_array()
            .and_then(|groups| groups.iter().find(|group| group["key"] == key))
            .cloned()
            .ok_or_else(|| anyhow!("no {name} group {key} in {report}"))
    };
    assert_eq!(group("by_severity", "high")?["rejected"], 1);
    assert_eq!(group("by_severity", "high")?["findings"], 1);
    let already_handled = group("by_disposition", "already_handled")?;
    assert_eq!(already_handled["rejected"], 1);
    assert_eq!(already_handled["findings"], 3);
    let disposition_rate = already_handled["rejection_rate"]
        .as_f64()
        .ok_or_else(|| anyhow!("missing rejection_rate on by_disposition: {already_handled}"))?;
    assert!(
        (disposition_rate - (1.0 / 3.0)).abs() < 1e-9,
        "expected 1/3 disposition rate, got {disposition_rate}"
    );
    assert_eq!(group("by_source", "grok_reviewer")?["findings"], 2);
    assert_eq!(group("by_source", "grok_reviewer")?["rejected"], 1);
    assert_eq!(group("by_source", "grok_reviewer")?["rejection_rate"], 0.5);
    assert_eq!(report["stats"]["confirmations"]["raised"], 1);
    assert_eq!(report["stats"]["confirmations"]["overturned"], 1);
    assert_eq!(report["stats"]["confirmations"]["overturn_rate"], 1.0);

    let high = run_boss(engine.socket_str(), &["report", "findings", "--severity", "high"])?;
    assert_eq!(high["rows"].as_array().map(Vec::len), Some(1), "{high}");
    let none = run_boss(
        engine.socket_str(),
        &["report", "findings", "--source", "unknown_reviewer"],
    )?;
    assert_eq!(none["stats"]["rejected_total"], 0, "{none}");

    let human = run_boss_human(engine.socket_str(), &["report", "findings"])?;
    assert!(human.contains("By reviewer source"), "{human}");
    assert!(
        human.contains("already_handled  rejected 1 of 3 findings (33%)"),
        "{human}"
    );
    assert!(human.contains("overturn rate 100%"), "{human}");
    assert!(human.contains("src/lib.rs:42 already returns early on None"), "{human}");

    let shown = run_boss(engine.socket_str(), &["task", "show", "task_rev"])?;
    assert_eq!(
        shown["finding_dispositions"].as_array().map(Vec::len),
        Some(2),
        "{shown}"
    );
    assert_eq!(shown["finding_dispositions"][0]["owner_answer"], "overturned");
    let shown_human = run_boss_human(engine.socket_str(), &["task", "show", "task_rev"])?;
    assert!(shown_human.contains("Rejected review findings:"), "{shown_human}");
    assert!(shown_human.contains("src/lib.rs:80 has the edge test"), "{shown_human}");

    // Showing the chain-root chore that owns the PR also lists rejections
    // recorded on its revisions.
    let shown_parent = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(
        shown_parent["finding_dispositions"].as_array().map(Vec::len),
        Some(2),
        "chain-root chore must surface its revisions' rejections: {shown_parent}"
    );
    let shown_parent_human = run_boss_human(engine.socket_str(), &["task", "show", &chore.id])?;
    assert!(
        shown_parent_human.contains("Rejected review findings:")
            && shown_parent_human.contains("src/lib.rs:42 already returns early on None"),
        "{shown_parent_human}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_show_succeeds_over_worker_tier_connection_while_aggregate_report_is_denied() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "WorkerShow").await?;
    let chore = create_chore(&mut client, &product.id, "Worker-readable chore").await?;
    let db = engine.db()?;
    let execution = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&chore.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    db.connect()?.execute_batch(&format!(
        "INSERT INTO tasks (id, product_id, kind, name, description, status, parent_task_id, created_via, created_at, updated_at)
         VALUES ('task_worker_rev', '{product_id}', 'revision', 'PR #9 review: 1 finding(s)', '{REVISION_DESCRIPTION}', 'active',
                 '{chore_id}', 'pr_review:prp_w1', '{now}', '{now}');
         INSERT INTO pr_review_finding_dispositions
             (id, proposal_id, work_item_id, review_round, finding_id, severity, reviewer_sources_json,
              disposition, evidence, triggered_confirmation, confirmation_question_id, created_at, updated_at)
         VALUES
             ('fdp_w1', 'prp_w1', 'task_worker_rev', 1, 'f_1', 'high', '[\"claude_reviewer\"]',
              'rejected_premise', 'src/lib.rs:42 guards None', 1, 'oq_w1', '{now}', '{now}');",
        product_id = product.id,
        chore_id = chore.id,
    ))?;

    // Ensure worker RPC tier enforcement is active before registering this process as a worker.
    let _ = client
        .send_request(&boss_protocol::FrontendRequest::SetFeatureFlag {
            name: "worker_rpc_tier".into(),
            enabled: true,
            source: None,
        })
        .await?;
    engine.register_worker(std::process::id(), execution.id.clone());

    let shown = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(shown["id"], chore.id, "{shown}");
    assert_eq!(
        shown["finding_dispositions"].as_array().map(Vec::len),
        Some(1),
        "worker-tier task show must return work-item-scoped finding dispositions: {shown}"
    );
    assert_eq!(shown["finding_dispositions"][0]["finding_id"], "f_1");

    let denied = common::run_boss_expect_failure(engine.socket_str(), &["report", "findings"])?;
    assert!(
        denied.contains("GetFindingDispositionReport") || denied.contains("coordinator"),
        "aggregate report must remain coordinator-only for workers: {denied}"
    );
    Ok(())
}

/// A held execution and a failed one must explain themselves in the CLI's
/// own output — JSON fields and text lines — without a trip to the engine
/// database.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_executions_surface_wait_reason_and_failure_text() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Boss").await?;
    let chore = create_chore(&mut client, &product.id, "Explain a held run").await?;
    let db = engine.db()?;

    let failed = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )?;
    db.record_pre_start_failure(
        &failed.id,
        "worker-1",
        None,
        "workspace lease failed: remote unreachable",
        &[],
    )?;
    // `waiting_dependency` keeps the live test engine's dispatcher from
    // rewriting the wait reason the test sets.
    let held = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::WaitingDependency)
            .build(),
    )?;
    db.set_dispatch_wait_with_blocker(&held.id, "awaiting_predecessor_preservation", Some(&failed.id))?;

    for (verb, args) in [
        ("executions", vec!["task", "executions", chore.id.as_str()]),
        ("show", vec!["task", "show", chore.id.as_str()]),
    ] {
        let value = run_boss(engine.socket_str(), &args)?;
        let held_json = execution_json(&value, &held.id)?;
        assert_eq!(
            held_json["dispatch_wait_reason"], "awaiting_predecessor_preservation",
            "{verb}: {held_json}"
        );
        assert_eq!(held_json["dispatch_wait_blocker_id"], failed.id.as_str(), "{verb}");
        assert!(held_json["dispatch_wait_since"].is_string(), "{verb}: {held_json}");
        assert_eq!(held_json["launch_failed"], false, "{verb}: {held_json}");
        assert_eq!(held_json["force_launched"], false, "{verb}: {held_json}");
        assert_eq!(held_json["operator_forced_admission"], false, "{verb}: {held_json}");

        let failed_json = execution_json(&value, &failed.id)?;
        assert_eq!(failed_json["status"], "failed", "{verb}: {failed_json}");
        assert_eq!(
            failed_json["last_error"], "workspace lease failed: remote unreachable",
            "{verb}: {failed_json}"
        );
    }

    let show = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(show["executions_total"], 2, "{show}");

    for args in [
        ["task", "executions", chore.id.as_str()],
        ["task", "show", chore.id.as_str()],
    ] {
        let human = run_boss_human(engine.socket_str(), &args)?;
        assert!(
            human.contains("waiting: awaiting_predecessor_preservation (blocked by "),
            "{human}"
        );
        assert!(
            human.contains("error: workspace lease failed: remote unreachable"),
            "{human}"
        );
        // The flag-history section below the executions has its own format.
        let executions_text = human
            .split("Flag, abandonment and reconciliation history")
            .next()
            .unwrap_or(&human);
        let epoch_free = executions_text
            .split_whitespace()
            .all(|word| !(word.len() >= 9 && word.chars().all(|c| c.is_ascii_digit())));
        assert!(
            epoch_free,
            "text output must not print raw epoch seconds: {executions_text}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_show_caps_executions_but_history_lists_all() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Execution history").await?;
    let chore = create_chore(&mut client, &product.id, "Long execution history").await?;
    let db = engine.db()?;
    for _ in 0..21 {
        db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )?;
    }

    let show = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(show["executions"].as_array().map(Vec::len), Some(20), "{show}");
    assert_eq!(show["executions_total"], 21, "{show}");
    let human = run_boss_human(engine.socket_str(), &["task", "show", &chore.id])?;
    assert!(human.contains("Executions (newest 20 of 21;"), "{human}");
    let history = run_boss(engine.socket_str(), &["task", "executions", &chore.id])?;
    assert_eq!(history["executions"].as_array().map(Vec::len), Some(21), "{history}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_show_and_task_show_surface_background_activity_and_notes() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Background sync").await?;
    let chore = create_chore(&mut client, &product.id, "Blocked worker chore").await?;
    let other = create_chore(&mut client, &product.id, "Unrelated chore").await?;
    let db = engine.db()?;
    let execution = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&chore.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Completed)
            .build(),
    )?;
    db.set_coordinator_handoff("- staging deploy frozen", "interactive-spawn", 1_756_800_000)?;
    {
        let conn = db.connect()?;
        conn.execute(
            "INSERT INTO gatekeeper_events (
                id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
                task_snapshot_updated_at, task_description_sha256, state, disposition,
                decision_summary, coordinator_spawn_token, created_at, started_at, resolved_at
             ) VALUES (
                'gk_cli_1', ?1, ?2, ?3, 'declared_blocked', '{}',
                '1756800000', 'sha', 'resolved', 're_briefed',
                'Added missing build command to brief', 'bg-secret-token', '1756800010', '1756800015', '1756800030'
             )",
            [chore.id.as_str(), product.id.as_str(), execution.id.as_str()],
        )?;
        conn.execute(
            "INSERT INTO gatekeeper_actions (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
             VALUES ('gka_cli_1', 'gk_cli_1', 'update_brief', ?1, '{\"summary\":\"Updated brief\"}', '1756800025')",
            [&chore.id],
        )?;
        conn.execute(
            "INSERT INTO gatekeeper_actions (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
             VALUES ('gka_cli_note', 'gk_cli_1', 'write_notes', ?1, ?2, '1756800026'),
                    ('gka_cli_legacy', 'gk_cli_1', 'write_notes', ?1, ?3, '1756800027')",
            (
                &chore.id,
                serde_json::json!({"body": "Build command details for this chore", "scope": "event"}).to_string(),
                serde_json::json!({"body": "Legacy mixed-item notes"}).to_string(),
            ),
        )?;
        conn.execute(
            "INSERT INTO metadata (key, value) VALUES ('bg_coordinator.notes', '- gk_cli_1: Shared test fixture needs refresh')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )?;
    }

    // `boss handoff show` surfaces the interactive handoff plus background-authored notes and actions.
    let handoff_json = run_boss(engine.socket_str(), &["handoff", "show"])?;
    assert_eq!(handoff_json["handoff"]["body"], "- staging deploy frozen");
    assert_eq!(handoff_json["background_activity"]["authored_by"], "bg_coordinator");
    let notes = handoff_json["background_activity"]["notes"].as_str().unwrap();
    let (scratchpad, outcomes) = notes.split_once("\n\n## Engine-recorded event outcomes\n").unwrap();
    assert_eq!(scratchpad, "- gk_cli_1: Shared test fixture needs refresh");
    assert!(
        outcomes.ends_with(&format!("- gk_cli_1 ({}): re_briefed\n", chore.id)),
        "{notes}"
    );
    assert_eq!(
        handoff_json["background_activity"]["events"].as_array().map(Vec::len),
        Some(1)
    );
    assert!(!handoff_json.to_string().contains("bg-secret-token"));
    let handoff_human = run_boss_human(engine.socket_str(), &["handoff", "show"])?;
    assert!(handoff_human.contains("- staging deploy frozen"), "{handoff_human}");
    assert!(
        handoff_human.contains("Background coordinator activity (background-authored"),
        "{handoff_human}"
    );
    assert!(
        handoff_human.contains("Background coordinator notes (background-authored):"),
        "{handoff_human}"
    );
    assert!(
        handoff_human.contains("Shared test fixture needs refresh"),
        "{handoff_human}"
    );
    assert!(handoff_human.contains("gk_cli_1"), "{handoff_human}");
    assert!(handoff_human.contains("update_brief"), "{handoff_human}");
    assert!(!handoff_human.contains("bg-secret-token"));

    // `boss task show` scopes events to the queried item and renders background-authored notes.
    let task_json = run_boss(engine.socket_str(), &["task", "show", &chore.id])?;
    assert_eq!(task_json["background_activity"]["authored_by"], "bg_coordinator");
    assert_eq!(
        task_json["background_activity"]["events"].as_array().map(Vec::len),
        Some(1)
    );
    assert!(
        task_json["background_activity"]["notes"]
            .as_str()
            .unwrap()
            .ends_with(&format!("- gk_cli_1 ({}): re_briefed\n", chore.id))
    );
    assert!(task_json.to_string().contains("Build command details for this chore"));
    assert!(!task_json.to_string().contains("Shared test fixture needs refresh"));
    assert!(!task_json.to_string().contains("Legacy mixed-item notes"));
    assert!(!task_json.to_string().contains("bg-secret-token"));
    let task_human = run_boss_human(engine.socket_str(), &["task", "show", &chore.id])?;
    assert!(
        task_human.contains("Background coordinator activity (background-authored"),
        "{task_human}"
    );
    assert!(
        task_human.contains("Build command details for this chore"),
        "{task_human}"
    );
    assert!(
        !task_human.contains("Shared test fixture needs refresh"),
        "{task_human}"
    );
    assert!(!task_human.contains("Legacy mixed-item notes"), "{task_human}");
    assert!(task_human.contains("gk_cli_1"), "{task_human}");
    assert!(task_human.contains("update_brief"), "{task_human}");

    let other_json = run_boss(engine.socket_str(), &["task", "show", &other.id])?;
    assert_eq!(
        other_json["background_activity"]["events"].as_array().map(Vec::len),
        Some(0)
    );
    assert_eq!(other_json["background_activity"]["notes"], "");
    assert!(!other_json.to_string().contains("Build command details for this chore"));
    let other_human = run_boss_human(engine.socket_str(), &["task", "show", &other.id])?;
    for note in [
        "Build command details for this chore",
        "Shared test fixture needs refresh",
        "Legacy mixed-item notes",
    ] {
        assert!(!other_human.contains(note), "{other_human}");
    }
    Ok(())
}

fn run_boss_with_product_env(socket: &str, boss_product: Option<&str>, args: &[&str]) -> Result<Value> {
    let mut cmd = std::process::Command::new(common::boss_binary());
    cmd.args(["--json", "--no-input", "--no-autostart", "--socket-path", socket])
        .args(args);
    match boss_product {
        Some(product) => {
            cmd.env("BOSS_PRODUCT", product);
        }
        None => {
            cmd.env_remove("BOSS_PRODUCT");
        }
    }
    let output = cmd.output()?;
    if !output.status.success() {
        return Err(anyhow!(
            "boss {} failed (status={:?}):\nstdout: {}\nstderr: {}",
            args.join(" "),
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        ));
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn run_boss_expect_failure_with_product_env(
    socket: &str,
    boss_product: Option<&str>,
    args: &[&str],
) -> Result<(Option<i32>, String)> {
    let mut cmd = std::process::Command::new(common::boss_binary());
    cmd.args(["--json", "--no-input", "--no-autostart", "--socket-path", socket])
        .args(args);
    match boss_product {
        Some(product) => {
            cmd.env("BOSS_PRODUCT", product);
        }
        None => {
            cmd.env_remove("BOSS_PRODUCT");
        }
    }
    let output = cmd.output()?;
    if output.status.success() {
        return Err(anyhow!(
            "boss {} unexpectedly succeeded: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
        ));
    }
    Ok((output.status.code(), String::from_utf8(output.stderr)?))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_answer_resolves_short_id_with_boss_product_and_finds_earlier_execution_question() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let mono = create_product(&mut client, "mono").await?;
    let isse = create_product(&mut client, "isse").await?;
    let mono_chore = create_chore(&mut client, &mono.id, "Unrelated mono chore").await?;
    let isse_chore = create_chore(&mut client, &isse.id, "Reconcile upstream state").await?;
    assert_eq!(mono_chore.short_id, Some(1));
    assert_eq!(isse_chore.short_id, Some(1));

    let db = engine.db()?;
    let earlier_exec = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&isse_chore.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )?;
    let question = boss_protocol::OperatorQuestion {
        text: "How should we proceed after the conflict?".into(),
        answer_type: boss_protocol::OperatorAnswerType::multiple_choice(vec![
            boss_protocol::OperatorChoiceOption::resume("Retry now"),
            boss_protocol::OperatorChoiceOption::park("Park until ready"),
        ]),
        explanation:
            "Context:\nUpstream diverged.\nRetry now:\nRe-run reconciliation.\nPark until ready:\nHold item.\nRecommendation:\nPark until ready."
                .into(),
    };
    let payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
        outcome: boss_protocol::RunDoneOutcome::Blocked,
        summary: "Blocked on choice".into(),
        question: Some(question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })?;
    db.submit_worker_proposal_with_liveness(
        boss_engine::work::SubmitWorkerProposalInput {
            execution_id: &earlier_exec.id,
            work_item_id: &isse_chore.id,
            kind: boss_protocol::ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: "isse-earlier-exec-q",
        },
        &|_| false,
    )?
    .map_err(|err| anyhow!("{err:?}"))?;
    db.record_worker_awaiting_operator_answer(&earlier_exec.id, "Blocked on choice", &question)?;

    // Seed a newer failed execution on the same item so `current_execution_id`
    // points at `later_exec` while the open question belongs to `earlier_exec`.
    let later_exec = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&isse_chore.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Failed)
            .build(),
    )?;

    let shown = run_boss_with_product_env(engine.socket_str(), Some("isse"), &["task", "show", "T1"])?;
    assert_eq!(shown["status"], "blocked", "{shown}");
    assert_eq!(shown["blocked_reason"], "awaiting_operator_answer", "{shown}");
    assert_eq!(shown["current_execution_id"], later_exec.id, "{shown}");
    assert_eq!(shown["operator_questions"][0]["status"], "open", "{shown}");
    assert_eq!(
        shown["operator_questions"][0]["execution_id"], earlier_exec.id,
        "{shown}"
    );

    // Without BOSS_PRODUCT or --product, an unscoped short id shared by two
    // products reports ambiguity rather than claiming no question exists.
    let (code, unscoped_err) = run_boss_expect_failure_with_product_env(
        engine.socket_str(),
        None,
        &["task", "answer", "--choice", "Park until ready", "T1"],
    )?;
    assert_eq!(code, Some(6));
    assert!(
        unscoped_err.contains("ambiguous"),
        "expected cross-product ambiguity error, got: {unscoped_err}"
    );
    assert!(
        !unscoped_err.contains("no operator question found"),
        "must not mask short-id ambiguity as NotFound: {unscoped_err}"
    );

    // With BOSS_PRODUCT=isse, `boss task answer --choice ...` with a short id
    // resolves `isse`'s item, finds `earlier_exec`'s open question, and applies
    // the `park` choice.
    let answered = run_boss_with_product_env(
        engine.socket_str(),
        Some("isse"),
        &["task", "answer", "--choice", "Park until ready", "T1"],
    )?;
    assert_eq!(answered["id"], isse_chore.id, "{answered}");
    assert!(answered["parked_at"].is_string(), "{answered}");

    // `--product isse` on `task answer` and `task dismiss-question` also resolves
    // short ids when BOSS_PRODUCT is unset.
    let isse_second = create_chore(&mut client, &isse.id, "Second isse chore").await?;
    let _mono_second = create_chore(&mut client, &mono.id, "Second mono chore").await?;
    assert_eq!(isse_second.short_id, Some(2));
    let exec_2 = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&isse_second.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )?;
    let yn_q = boss_protocol::OperatorQuestion {
        text: "Proceed with cleanup?".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "Context:\nCleanup.\nYes:\nProceed.\nNo:\nSkip.\nRecommendation:\nYes.".into(),
    };
    let yn_payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
        outcome: boss_protocol::RunDoneOutcome::Blocked,
        summary: "Cleanup decision".into(),
        question: Some(yn_q.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })?;
    db.submit_worker_proposal_with_liveness(
        boss_engine::work::SubmitWorkerProposalInput {
            execution_id: &exec_2.id,
            work_item_id: &isse_second.id,
            kind: boss_protocol::ProposalKind::RunDone,
            payload_json: &yn_payload,
            idempotency_key: "isse-flag-q",
        },
        &|_| false,
    )?
    .map_err(|err| anyhow!("{err:?}"))?;
    db.record_worker_awaiting_operator_answer(&exec_2.id, "Cleanup decision", &yn_q)?;

    let dismissed = run_boss_with_product_env(
        engine.socket_str(),
        None,
        &[
            "task",
            "dismiss-question",
            "--product",
            "isse",
            "T2",
            "--note",
            "Handled manually",
        ],
    )?;
    assert_eq!(dismissed["id"], isse_second.id, "{dismissed}");
    assert_eq!(dismissed["blocked_reason"], "question_dismissed", "{dismissed}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_answer_lists_multiple_open_questions_and_errors_when_none_exists() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "MultiQuestion").await?;
    let empty_chore = create_chore(&mut client, &product.id, "No question chore").await?;
    let multi_chore = create_chore(&mut client, &product.id, "Two open questions chore").await?;

    // 1. No open question -> exit 6 with "no operator question found for that id".
    let (missing_code, missing_err) = run_boss_expect_failure_with_product_env(
        engine.socket_str(),
        None,
        &["task", "answer", &empty_chore.id, "--yes"],
    )?;
    assert_eq!(missing_code, Some(6));
    assert!(
        missing_err.contains("no operator question found for that id"),
        "{missing_err}"
    );

    // 2. Multiple open questions (a direct open card plus an open deduplication
    //    link to another item's canonical question, matching production schema
    //    constraints) -> answering by work-item id fails with exit 6 listing
    //    every open question id, and answering by `oq_...` succeeds.
    let canonical_chore = create_chore(&mut client, &product.id, "Canonical question chore").await?;
    let db = engine.db()?;
    let exec_canon = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&canonical_chore.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Failed)
            .build(),
    )?;
    let exec_1 = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&multi_chore.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Failed)
            .build(),
    )?;
    let exec_2 = db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&multi_chore.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Failed)
            .build(),
    )?;
    let q_direct = boss_protocol::OperatorQuestion {
        text: "First open question?".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "Context:\nOne.\nYes:\nYes.\nNo:\nNo.\nRecommendation:\nYes.".into(),
    };
    let q_shared = boss_protocol::OperatorQuestion {
        text: "Second open question?".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "Context:\nTwo.\nYes:\nYes.\nNo:\nNo.\nRecommendation:\nYes.".into(),
    };
    {
        let conn = db.connect()?;
        let q_direct_json = serde_json::to_string(&q_direct)?;
        let q_shared_json = serde_json::to_string(&q_shared)?;
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES ('oq_cli_1', ?1, ?2, 'prop_c1', ?3, 'open', '1000'),
                    ('oq_cli_2', ?4, ?5, 'prop_c2', ?6, 'open', '1001')",
            (
                &multi_chore.id,
                &exec_1.id,
                &q_direct_json,
                &canonical_chore.id,
                &exec_canon.id,
                &q_shared_json,
            ),
        )?;
        conn.execute(
            "INSERT INTO operator_question_links
             (id, canonical_question_id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES ('oql_cli_1', 'oq_cli_2', ?1, ?2, 'prop_c3', ?3, 'open', '1002')",
            (&multi_chore.id, &exec_2.id, &q_shared_json),
        )?;
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', autostart = 0 WHERE id IN (?1, ?2)",
            (&multi_chore.id, &canonical_chore.id),
        )?;
    }

    let (ambig_code, ambig_err) = run_boss_expect_failure_with_product_env(
        engine.socket_str(),
        None,
        &["task", "answer", &multi_chore.id, "--yes"],
    )?;
    assert_eq!(ambig_code, Some(6));
    assert!(ambig_err.contains("2 open operator questions"), "{ambig_err}");
    assert!(ambig_err.contains("oq_cli_1"), "{ambig_err}");
    assert!(ambig_err.contains("oq_cli_2"), "{ambig_err}");

    let first_resolved = run_boss_with_product_env(engine.socket_str(), None, &["task", "answer", "oq_cli_1", "--no"])?;
    assert_eq!(first_resolved["id"], multi_chore.id);

    let second_resolved =
        run_boss_with_product_env(engine.socket_str(), None, &["task", "answer", &multi_chore.id, "--yes"])?;
    assert_eq!(second_resolved["id"], canonical_chore.id);
    Ok(())
}
