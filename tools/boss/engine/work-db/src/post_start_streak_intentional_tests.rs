use super::*;

#[test]
fn audit_excerpts_are_single_line_bounded_and_show_omissions() {
    let fx = fx();
    let items = [fx.stuck_chore("First"), fx.stuck_chore("Second")];
    let mut ids = Vec::new();
    for n in 0..15 {
        let error = match n {
            13 => " \n\t".to_owned(),
            14 => format!("first line\n\nsecond line {}", "é".repeat(400)),
            _ => "failed".to_owned(),
        };
        ids.push(fx.post_start_run(
            &items[n % 2],
            ExecutionKind::TaskImplementation,
            "kiro",
            "failed",
            Some(&error),
            now(),
        ));
    }
    let alert = fx.db.active_post_start_failure_streaks().unwrap().remove(0);
    assert_eq!(alert.consecutive_failures, 15);
    assert_eq!(alert.counted_runs[0], "5 earlier runs omitted");
    assert_eq!(alert.counted_runs.len(), 11);
    assert!(alert.counted_runs[1].contains(&ids[5]));
    assert!(alert.counted_runs[9].ends_with("(no error recorded)"));
    let latest = &alert.counted_runs[10];
    assert!(latest.contains("first line second line"));
    assert!(latest.ends_with('…'));
    assert!(latest.chars().count() < 400);
    assert!(alert.counted_runs.iter().all(|line| !line.contains('\n')));
}

#[test]
fn provider_requeues_neither_increment_nor_reset_genuine_failures() {
    let fx = fx();
    let a = fx.stuck_chore("First item");
    let b = fx.stuck_chore("Second item");
    let signal = boss_engine_driver::ProviderLimitSignal {
        kind: boss_engine_driver::ProviderLimitKind::RateLimit,
        provider_message: "credit consumption limited".into(),
        retry_after_secs: Some(3600),
        reset_epoch_s: None,
    };
    for i in 0..10 {
        let item = if i % 2 == 0 { &a } else { &b };
        let id = fx.post_start_run(item, ExecutionKind::TaskImplementation, "kiro", "running", None, now());
        fx.db
            .requeue_provider_limit(&id, "kiro", &signal, now(), "intentional hold")
            .unwrap();
    }
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());

    let mut counted = Vec::new();
    for (i, (status, error)) in [
        ("failed", "driver crashed"),
        ("orphaned", "worker hung and was reaped"),
        ("failed", "unrecoverable driver error"),
        ("failed", "permission relay failed"),
        ("abandoned", "session died"),
    ]
    .into_iter()
    .enumerate()
    {
        let item = if i % 2 == 0 { &a } else { &b };
        let id = fx.post_start_run(
            item,
            ExecutionKind::TaskImplementation,
            "kiro",
            status,
            Some(error),
            now(),
        );
        counted.push((id, error));
        let excluded = fx.post_start_run(
            item,
            ExecutionKind::TaskImplementation,
            "kiro",
            "orphaned",
            Some("no matching provider text"),
            now(),
        );
        // Classification may arrive after terminal status, and must remove membership.
        fx.sql(&format!(
            "UPDATE work_executions SET terminal_cause = 'provider_limit' WHERE id = '{excluded}'"
        ));
        if i < 4 {
            assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
        }
    }
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].consecutive_failures, 5);
    for ((id, reason), audit) in counted.iter().zip(&alerts[0].counted_runs) {
        assert!(audit.contains(id) && audit.contains(reason), "{audit}");
    }
    assert_eq!(alerts[0].counted_runs.len(), counted.len());

    // Intentional completed holds must not clear a real failure streak.
    let hold = fx.post_start_run(&a, ExecutionKind::TaskImplementation, "kiro", "running", None, now());
    fx.sql(&format!("UPDATE work_executions SET run_done_outcome = 'waiting_prerequisites', status = 'completed' WHERE id = '{hold}'"));
    assert_eq!(
        fx.db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
        5
    );
    fx.post_start_run(&b, ExecutionKind::TaskImplementation, "kiro", "completed", None, now());
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
}

#[test]
fn upgrade_replay_and_runtime_toggle_reclassify_existing_history() {
    let fx = fx();
    let a = fx.stuck_chore("First item");
    let b = fx.stuck_chore("Second item");
    fx.db.set_post_start_streak_intentional_outcomes(false).unwrap();
    for i in 0..6 {
        let id = fx.post_start_run(
            if i % 2 == 0 { &a } else { &b },
            ExecutionKind::TaskImplementation,
            "kiro",
            "orphaned",
            Some("held"),
            now(),
        );
        fx.sql(&format!(
            "UPDATE work_executions SET terminal_cause = 'provider_limit' WHERE id = '{id}'"
        ));
    }
    assert_eq!(
        fx.db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
        6
    );
    fx.db.set_post_start_streak_intentional_outcomes(true).unwrap();
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
    fx.db.set_post_start_streak_intentional_outcomes(false).unwrap();
    assert_eq!(
        fx.db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
        6
    );
    fx.sql("DELETE FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'");
    let conn = fx.db.connect().unwrap();
    super::super::schema::rebuild_intentional_outcomes(&conn).unwrap();
    super::super::schema::rebuild_intentional_outcomes(&conn).unwrap();
    drop(conn);
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
}

fn owner_question() -> boss_protocol::OperatorQuestion {
    boss_protocol::OperatorQuestion {
        text: "Merge despite the red check?".into(),
        explanation: "CI is green except for an unrelated check.".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
    }
}

fn fail_runs(fx: &Fx, items: &[String; 2], count: usize) {
    for i in 0..count {
        fx.post_start_run(
            &items[i % 2],
            ExecutionKind::TaskImplementation,
            "codex",
            "failed",
            Some("driver crashed"),
            now(),
        );
    }
}

#[test]
fn run_ending_with_owner_question_is_neutral_and_reads_as_waiting() {
    let fx = fx();
    let items = [fx.stuck_chore("First item"), fx.stuck_chore("Second item")];
    fail_runs(&fx, &items, 4);
    let asking = fx.post_start_run(
        &items[0],
        ExecutionKind::TaskImplementation,
        "codex",
        "running",
        None,
        now(),
    );
    fx.db
        .record_worker_awaiting_operator_answer(&asking, "worker declared it could not complete", &owner_question())
        .unwrap();
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());

    let conn = fx.db.connect().unwrap();
    let (cause, error): (Option<String>, String) = conn
        .query_row(
            "SELECT terminal_cause, last_error FROM work_executions WHERE id = ?1",
            [&asking],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        cause.as_deref(),
        Some(boss_protocol::TERMINAL_CAUSE_AWAITING_OWNER_ANSWER)
    );
    assert!(error.starts_with("Waiting for an answer"), "{error}");
    drop(conn);

    // The question run neither counted nor cleared: one more real failure alerts.
    fail_runs(&fx, &items, 1);
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].consecutive_failures, 5);
}

#[test]
fn blocked_run_without_owner_question_still_counts() {
    let fx = fx();
    let items = [fx.stuck_chore("First item"), fx.stuck_chore("Second item")];
    fail_runs(&fx, &items, 4);
    let blocked = fx.post_start_run(
        &items[0],
        ExecutionKind::TaskImplementation,
        "codex",
        "running",
        None,
        now(),
    );
    fx.db
        .record_worker_failure_with_basis(
            &blocked,
            "worker declared it could not complete",
            crate::WorkerFailureBasis::DeclaredBlocked,
        )
        .unwrap();
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].consecutive_failures, 5);
}

fn insert_work_run(fx: &Fx, run_id: &str, execution_id: &str, _work_item_id: &str, model: Option<&str>) {
    let model_sql = match model {
        Some(m) => format!("'{m}'"),
        None => "NULL".to_owned(),
    };
    fx.sql(&format!(
        "INSERT INTO work_runs (id, execution_id, agent_id, status, model, created_at)
         VALUES ('{run_id}', '{execution_id}', 'codex', 'running', {model_sql}, '{}')",
        now()
    ));
}

#[test]
fn owner_question_updates_run_row_text_and_is_neutral_for_churn_limits() {
    let fx = fx();
    let item = fx.stuck_chore("Asking item");
    let asking = fx.post_start_run(
        &item,
        ExecutionKind::TaskImplementation,
        "codex",
        "running",
        None,
        now(),
    );
    insert_work_run(&fx, "run_asking", &asking, &item, None);
    fx.db
        .record_worker_awaiting_operator_answer(&asking, "worker declared it could not complete", &owner_question())
        .unwrap();

    let conn = fx.db.connect().unwrap();
    let (status, error_text, result_summary): (String, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT status, error_text, result_summary FROM work_runs WHERE id = 'run_asking'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    drop(conn);
    assert_eq!(status, "failed");
    assert!(
        error_text
            .as_deref()
            .is_some_and(|t| t.starts_with("Waiting for an answer")),
        "{error_text:?}"
    );
    assert!(
        result_summary
            .as_deref()
            .is_some_and(|t| t.starts_with("Waiting for an answer")),
        "{result_summary:?}"
    );
    assert_eq!(fx.db.count_recent_terminal_executions(&item, 0, None).unwrap(), 0);
    assert!(
        fx.db
            .list_consecutive_unproductive_terminal_execution_ids(&item)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn owner_question_neutral_run_kill_switch_restores_counting_without_affecting_other_causes() {
    let fx = fx();
    let items = [fx.stuck_chore("First item"), fx.stuck_chore("Second item")];
    fail_runs(&fx, &items, 4);

    let asking = fx.post_start_run(
        &items[0],
        ExecutionKind::TaskImplementation,
        "codex",
        "running",
        None,
        now(),
    );
    fx.db
        .record_worker_awaiting_operator_answer(&asking, "worker declared it could not complete", &owner_question())
        .unwrap();
    let provider_held = fx.post_start_run(
        &items[1],
        ExecutionKind::TaskImplementation,
        "codex",
        "orphaned",
        Some("rate limit"),
        now(),
    );
    fx.sql(&format!(
        "UPDATE work_executions SET terminal_cause = 'provider_limit' WHERE id = '{provider_held}'"
    ));

    // With the kill switch ON (default): neither cause counts.
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
    assert_eq!(fx.db.count_recent_terminal_executions(&items[0], 0, None).unwrap(), 2);

    // Turning the kill switch OFF counts awaiting_owner_answer again, but
    // leaves other terminal causes (provider_limit) excluded.
    fx.db.set_owner_question_neutral_run(false).unwrap();
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].consecutive_failures, 5);
    assert_eq!(fx.db.count_recent_terminal_executions(&items[0], 0, None).unwrap(), 3);
    assert_eq!(fx.db.count_recent_terminal_executions(&items[1], 0, None).unwrap(), 2);

    // A new owner-question run finalized while the kill switch is OFF keeps
    // its failure text and gets no terminal_cause.
    let asking_off = fx.post_start_run(
        &items[1],
        ExecutionKind::TaskImplementation,
        "codex",
        "running",
        None,
        now(),
    );
    fx.db
        .record_worker_awaiting_operator_answer(&asking_off, "worker declared it could not complete", &owner_question())
        .unwrap();
    let conn = fx.db.connect().unwrap();
    let (cause, error): (Option<String>, String) = conn
        .query_row(
            "SELECT terminal_cause, last_error FROM work_executions WHERE id = ?1",
            [&asking_off],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    drop(conn);
    assert!(
        cause.is_none(),
        "expected no terminal_cause when flag is off, got {cause:?}"
    );
    assert!(!error.starts_with("Waiting for an answer"), "{error}");

    // Toggling back ON hides the awaiting_owner_answer row again.
    fx.db.set_owner_question_neutral_run(true).unwrap();
    assert_eq!(
        fx.db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
        5
    );
    assert_eq!(fx.db.count_recent_terminal_executions(&items[0], 0, None).unwrap(), 2);
}

#[test]
fn failed_auto_split_falls_back_to_neutral_owner_question() {
    let fx = fx();
    let foreign_product = crate::test_support::create_test_product_with_repo(
        &fx.db,
        "Foreign",
        Some("https://github.com/spinyfin/foreign"),
    )
    .id;
    let foreign_project = fx
        .db
        .create_project(
            crate::CreateProjectInput::builder()
                .product_id(&foreign_product)
                .name("Foreign")
                .build(),
        )
        .unwrap()
        .id;

    let items = [fx.stuck_chore("First item"), fx.stuck_chore("Second item")];
    fail_runs(&fx, &items, 4);

    // Point the task at a foreign product's project so auto-apply rolls back
    // and returns Ok(None), falling through to an ordinary owner question.
    // Make the task `active` so the fallback question is parked rather than
    // withdrawn as `task_not_parkable`.
    fx.sql(&format!(
        "UPDATE tasks SET status = 'active', blocked_reason = NULL, project_id = '{foreign_project}', description = '{}' WHERE id = '{}'",
        "x".repeat(501),
        items[0]
    ));
    let exec_id = fx.post_start_run(
        &items[0],
        ExecutionKind::TaskImplementation,
        "codex",
        "running",
        None,
        now(),
    );
    fx.sql(&format!(
        "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, state, idempotency_key, created_at)
         VALUES ('prop_split_fallback', '{exec_id}', '{}', 'run_done', '{{\"outcome\":\"blocked\"}}', 'applied', 'idem_split_fb', '{}')",
        items[0],
        now()
    ));
    let split_question = boss_protocol::OperatorQuestion {
        text: "Split this 48-file change (limit 30)?".into(),
        answer_type: boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
            name: "Extract the first capability".into(),
            brief: "Land the first PR.".into(),
            file_count_bypass: Some(boss_protocol::FileCountBypassSpec::new(48, 30)),
            option_labels: None,
            existing_id: None,
            existing_pr: None,
        },
        explanation: "48 files exceeds limit 30.".into(),
    };
    fx.db
        .record_worker_awaiting_operator_answer(&exec_id, "worker declared it could not complete", &split_question)
        .unwrap();

    let conn = fx.db.connect().unwrap();
    let (cause, error): (Option<String>, String) = conn
        .query_row(
            "SELECT terminal_cause, last_error FROM work_executions WHERE id = ?1",
            [&exec_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let fallback_questions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM operator_questions WHERE execution_id = ?1 AND status = 'open'",
            [&exec_id],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);
    assert_eq!(fallback_questions, 1, "expected fallback owner question to be inserted");
    assert_eq!(
        cause.as_deref(),
        Some(boss_protocol::TERMINAL_CAUSE_AWAITING_OWNER_ANSWER)
    );
    assert!(error.starts_with("Waiting for an answer"), "{error}");
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
    assert_eq!(fx.db.count_recent_terminal_executions(&items[0], 0, None).unwrap(), 2);
}

#[test]
fn engine_raised_confirmation_question_on_bare_blocked_run_still_counts_and_keeps_diagnostic() {
    let fx = fx();
    let items = [fx.stuck_chore("First item"), fx.stuck_chore("Second item")];
    fail_runs(&fx, &items, 4);

    // Seed a revision task with an owed high-severity finding rejection so
    // `raise_engine_decision_in_tx` raises a confirmation question even though
    // the worker itself submitted no question.
    let pr_url = "https://github.com/org/repo/pull/5701";
    let review = boss_pr_review::ReviewResult {
        pr_url: pr_url.into(),
        head_sha: "cafebabe".into(),
        summary: "One high finding.".into(),
        revision_warranted: true,
        findings: vec![
            boss_pr_review::ReviewFinding::builder()
                .id("C1")
                .sources(vec!["claude_reviewer".into()])
                .severity(boss_pr_review::ReviewFindingSeverity::High)
                .category(boss_pr_review::ReviewFindingCategory::Correctness)
                .file("src/lib.rs")
                .title("Bug")
                .detail("Detail.")
                .confidence(boss_pr_review::ReviewFindingConfidence::High)
                .build(),
        ],
        regression_check: boss_pr_review::RegressionCheck {
            performed: true,
            suspected_deletions: vec![],
        },
    };
    let rev_item = fx.stuck_chore("Revision item");
    fx.sql(&format!(
        "UPDATE tasks SET kind = 'revision', pr_url = '{pr_url}', parent_task_id = '{}' WHERE id = '{rev_item}'",
        items[0]
    ));
    let rev_exec = fx.post_start_run(
        &rev_item,
        ExecutionKind::RevisionImplementation,
        "codex",
        "running",
        None,
        now(),
    );
    let review_json = serde_json::to_string(&review).unwrap();
    let now_s = now();
    fx.sql(&format!(
        "INSERT INTO review_finding_batches (id, work_item_id, pr_url, head_sha, source_run_id, findings_json, created_at)
         VALUES ('batch_1', '{rev_item}', '{pr_url}', 'cafebabe', 'run_rev', '{}', '{now_s}')",
        review_json.replace('\'', "''")
    ));
    fx.sql(&format!(
        "INSERT INTO review_finding_dispositions (id, batch_id, finding_id, work_item_id, execution_id, disposition, evidence, owner_decision_required, created_at)
         VALUES ('disp_1', 'batch_1', 'C1', '{rev_item}', '{rev_exec}', 'rejected_premise', 'src/lib.rs:1 handles this', 1, '{now_s}')"
    ));
    // Bare-blocked failure with NO caller-supplied worker question.
    fx.db
        .record_worker_failure_with_basis(
            &rev_exec,
            "pane exited unexpectedly after crash",
            crate::WorkerFailureBasis::DeclaredBlocked,
        )
        .unwrap();

    let conn = fx.db.connect().unwrap();
    let (cause, error): (Option<String>, String) = conn
        .query_row(
            "SELECT terminal_cause, last_error FROM work_executions WHERE id = ?1",
            [&rev_exec],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    drop(conn);
    assert!(
        cause.is_none(),
        "engine-raised confirmation question must not set terminal_cause, got {cause:?}"
    );
    assert!(
        error.contains("pane exited unexpectedly after crash"),
        "real diagnostic was lost: {error}"
    );
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].consecutive_failures, 5);
}

#[test]
fn sol_escalation_ignores_owner_question_but_catches_bare_blocked() {
    let fx = fx();
    fx.db.set_codex_sol_percentage(100).unwrap();

    let sol = boss_engine_driver::codex::SOL_MODEL;
    let astra = boss_engine_driver::codex::ASTRA_MODEL;

    let oq_item = fx.stuck_chore("Owner question Sol item");
    let oq_exec = fx.post_start_run(
        &oq_item,
        ExecutionKind::TaskImplementation,
        "codex",
        "running",
        None,
        now(),
    );
    fx.sql(&format!(
        "UPDATE work_executions SET model = '{sol}', run_done_outcome = 'blocked' WHERE id = '{oq_exec}'"
    ));
    insert_work_run(&fx, "run_sol_oq", &oq_exec, &oq_item, Some(sol));
    fx.db
        .record_worker_awaiting_operator_answer(&oq_exec, "worker asked owner", &owner_question())
        .unwrap();

    let conn = fx.db.connect().unwrap();
    let escalated_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sol_failed_work_items WHERE work_item_id = ?1",
            [&oq_item],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);
    assert_eq!(
        escalated_rows, 0,
        "owner-question run must not populate sol_failed_work_items"
    );

    let next_oq_exec = fx.post_start_run(
        &oq_item,
        ExecutionKind::TaskImplementation,
        "codex",
        "ready",
        None,
        now(),
    );
    let selected = fx.db.select_codex_sol_model(&next_oq_exec, true, astra).unwrap();
    assert_eq!(selected, sol, "owner-question run must not escalate off Sol");

    // A bare-blocked Sol run must still escalate off Sol.
    let blocked_item = fx.stuck_chore("Bare blocked Sol item");
    let blocked_exec = fx.post_start_run(
        &blocked_item,
        ExecutionKind::TaskImplementation,
        "codex",
        "running",
        None,
        now(),
    );
    fx.sql(&format!(
        "UPDATE work_executions SET model = '{sol}', run_done_outcome = 'blocked' WHERE id = '{blocked_exec}'"
    ));
    insert_work_run(&fx, "run_sol_blocked", &blocked_exec, &blocked_item, Some(sol));
    fx.db
        .record_worker_failure_with_basis(
            &blocked_exec,
            "bare blocked without question",
            crate::WorkerFailureBasis::DeclaredBlocked,
        )
        .unwrap();

    let next_blocked_exec = fx.post_start_run(
        &blocked_item,
        ExecutionKind::TaskImplementation,
        "codex",
        "ready",
        None,
        now(),
    );
    let selected = fx.db.select_codex_sol_model(&next_blocked_exec, true, astra).unwrap();
    assert_eq!(selected, astra, "bare-blocked run must still escalate off Sol");
}
