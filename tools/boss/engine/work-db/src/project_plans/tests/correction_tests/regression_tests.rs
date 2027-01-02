use super::*;

#[test]
fn breakdown_gate_and_submission_follow_the_document_outside_the_submitters_project() {
    for projectless in [true, false] {
        let (_dir, db, design, _, project) = seeded();
        let (followup, execution) = open_followup(&db, &design, "Correct a document", CORRECTION_PR);
        let other_project = if projectless {
            None
        } else {
            Some(
                db.create_project(CreateProjectInput {
                    product_id: task(&db, &design).product_id,
                    name: "Unrelated project".into(),
                    description: None,
                    goal: None,
                    autostart: false,
                    no_design_task: true,
                    design_reasoning_effort_xhigh: false,
                })
                .unwrap()
                .id,
            )
        };
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET project_id = ?2, kind = 'chore', description = 'Document correction' WHERE id = ?1",
                params![followup, other_project],
            )
            .unwrap();
        assert!(
            db.project_plan_breakdown_gate_applies(&execution, CORRECTION_PR)
                .unwrap()
        );
        assert!(refusal(&db, &execution, &changed_breakdown()).is_some());
        let context = db.project_plan_validation_context(&execution).unwrap();
        assert_eq!(context.design_task_id, design);
        let submitted = submit_correction(
            &db,
            &design,
            &execution,
            &corrected_plan(),
            vec![],
            CORRECTION_PR,
            "outside",
        );
        assert_eq!(
            submitted.state,
            ProposalState::Applied,
            "{:?}",
            submitted.decision_reason
        );
        assert!(refusal(&db, &execution, &changed_breakdown()).is_none());
        merge_correction(&db, &followup, CORRECTION_PR);
        assert_eq!(status_of(&db, &project, "Delete generated files"), TaskStatus::Archived);
    }
}

#[test]
fn unrelated_paths_and_repositories_do_not_open_a_correction() {
    let (_dir, db, design, _, _) = seeded();
    let (_, execution) = start_followup_from_design(&db, &design, "Unrelated breakdown", CORRECTION_PR);
    assert!(hold_count(&db) > 0);
    assert!(
        !db.project_plan_breakdown_gate_applies(&execution, "https://github.com/o/other/pull/1")
            .unwrap()
    );
    let mut unrelated = changed_breakdown();
    unrelated[0].path = "docs/other.md".into();
    assert!(refusal(&db, &execution, &unrelated).is_none());
    assert!(
        db.refuse_project_plan_breakdown_without_plan(
            &execution,
            "https://github.com/o/other/pull/1",
            "corr-head",
            &changed_breakdown(),
        )
        .unwrap()
        .is_none()
    );
    assert_eq!(hold_count(&db), 0);
}

#[test]
fn free_text_references_and_other_review_prs_do_not_hold_tasks() {
    for origin in [None, Some("https://github.com/o/r/pull/70")] {
        let (_dir, db, design, _, _) = seeded();
        let (followup, execution) = open_followup(&db, &design, "Context only", CORRECTION_PR);
        if let Some(origin) = origin {
            record_review_origin(&db, &followup, origin);
        }
        execute(
            &db,
            "UPDATE work_executions SET status = 'ready' WHERE id = ?1",
            &execution,
        );
        assert_eq!(
            db.claim_execution_for_dispatch(&execution).unwrap(),
            crate::DispatchClaimOutcome::Won
        );
        assert_eq!(hold_count(&db), 0);
    }
}

#[test]
fn plan_submission_does_not_match_a_pr_number_prefix() {
    let (_dir, db, design, _, _) = seeded();
    let (followup, execution) = open_followup(&db, &design, "Another PR", CORRECTION_PR);
    execute(
        &db,
        "UPDATE tasks SET description = 'See https://github.com/o/r/pull/70' WHERE id = ?1",
        &followup,
    );
    assert!(db.project_plan_validation_context(&execution).is_err());
}

#[test]
fn claim_uses_rust_holds_and_honors_every_off_value() {
    for off in ["false", "0", "off"] {
        let (_dir, db, design, _, _) = seeded();
        db.set_metadata("project_plan_correction", off).unwrap();
        start_followup_from_design(&db, &design, "Disabled correction", CORRECTION_PR);
        assert_eq!(hold_count(&db), 0);
    }
    let (_dir, db, design, _, project) = seeded();
    let parked = task_named(&db, &project, "Keep storage");
    db.park_work_item_as_actor(&parked.id, true, Some("later"), "human")
        .unwrap();
    start_followup_from_design(&db, &design, "Recorded correction", CORRECTION_PR);
    assert!(hold_reason(&db, &parked.id).is_none());
    assert!(hold_reason(&db, &task_named(&db, &project, "Keep CLI").id).is_some());
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'project_plan_correction_opens'"
        ),
        0
    );
}

#[test]
fn direct_start_opens_recorded_corrections_and_stages_board_events() {
    let (_dir, db, design, _, project) = seeded();
    let (followup, execution) = open_followup(&db, &design, "Direct start", CORRECTION_PR);
    record_review_origin(&db, &followup, DESIGN_PR);
    execute(
        &db,
        "UPDATE work_executions SET status = 'ready' WHERE id = ?1",
        &execution,
    );
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    assert!(hold_reason(&db, &task_named(&db, &project, "Keep CLI").id).is_some());

    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    let mut pending = crate::event_publish::PendingEvents::new();
    crate::project_plans::correction::restore_unsubmitted_corrections_for_in_tx(&tx, &mut pending, &followup).unwrap();
    let mut opening_events = crate::event_publish::PendingEvents::new();
    crate::project_plans::correction::open_execution_correction_in_tx(&tx, &mut opening_events, &execution).unwrap();
    assert!(
        !opening_events.is_empty(),
        "opening must publish the changed held cards"
    );
}

fn fail_added_task(db: &WorkDb) {
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_correction_insert BEFORE INSERT ON tasks
         WHEN NEW.name = 'Delete generated Rust files'
         BEGIN SELECT RAISE(ABORT, 'injected plan apply failure'); END;",
        )
        .unwrap();
}

#[test]
fn failed_apply_keeps_the_merge_done_and_retries_without_partial_writes() {
    let (_dir, db, design, _, project) = seeded();
    let before = task_named(&db, &project, "Fix the importer");
    let (followup, execution) = open_followup(&db, &design, "Correct plan", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &execution,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "failed-apply",
    );
    fail_added_task(&db);
    merge_correction(&db, &followup, CORRECTION_PR);
    assert_eq!(task(&db, &followup).status, TaskStatus::Done);
    assert_eq!(task(&db, &before.id).description, before.description);
    assert_eq!(tasks_named(&db, "Clean core flags"), 0);
    assert!(hold_reason(&db, &before.id).is_some());
    let conn = db.connect().unwrap();
    let error: String = conn.query_row(
        "SELECT body_markdown FROM work_attention_items WHERE work_item_id = ?1 AND kind = 'project_plan_correction_blocked' AND status = 'open'",
        [&design], |row| row.get(0),
    ).unwrap();
    assert!(error.contains("injected plan apply failure"), "{error}");
    conn.execute_batch("DROP TRIGGER reject_correction_insert").unwrap();
    drop(conn);
    db.reconcile_open_project_plan_corrections(false).unwrap();
    assert_eq!(tasks_named(&db, "Clean core flags"), 1);
    assert_eq!(hold_count(&db), 0);
}

#[test]
fn one_failing_correction_does_not_stall_another_design() {
    let (_dir, db, design, _, _) = seeded();
    let other = second_design(&db, &design);
    let (bad, bad_execution) = open_followup(&db, &design, "Bad correction", CORRECTION_PR);
    submit_correction(
        &db,
        &design,
        &bad_execution,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "bad",
    );
    let (good, good_execution) = open_followup(&db, &other, "Good correction", SECOND_PR);
    execute(
        &db,
        "UPDATE tasks SET description = 'Correct https://github.com/o/r/pull/20' WHERE id = ?1",
        &good,
    );
    let updated = graph(vec![entry("ui", "Draw the corrected panel")], vec![]);
    submit_correction(&db, &other, &good_execution, &updated, vec![], SECOND_PR, "good");
    db.set_project_plan_correction(false).unwrap();
    merge_correction(&db, &bad, CORRECTION_PR);
    merge_correction(&db, &good, SECOND_PR);
    fail_added_task(&db);
    db.set_project_plan_correction(true).unwrap();
    db.reconcile_open_project_plan_corrections(false).unwrap();
    assert_eq!(tasks_named(&db, "Draw the corrected panel"), 1);
    assert_eq!(tasks_named(&db, "Clean core flags"), 0);
}

#[test]
fn moving_an_entry_back_restores_the_design_product_project_and_dependencies() {
    for explicit in [false, true] {
        let (_dir, db, design, _, project) = seeded();
        let owner = task(&db, &design);
        let home_repo = "https://github.com/o/r";
        db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET repo_remote_url = ?2 WHERE id = ?1",
                params![owner.product_id, home_repo],
            )
            .unwrap();
        let other_repo = "https://github.com/o/other";
        let other = crate::test_support::create_test_product_with_repo(&db, "Other", Some(other_repo));
        let mut plan = original_plan();
        plan.entries[0].target_repo_remote_url = Some(other_repo.into());
        correct(&db, &design, &plan, CORRECTION_PR);
        let moved = db
            .list_chores(&other.id, None, false)
            .unwrap()
            .into_iter()
            .find(|t| t.name == "Keep storage")
            .unwrap();
        plan.entries[0].target_repo_remote_url = explicit.then(|| home_repo.to_owned());
        correct(&db, &design, &plan, SECOND_PR);
        let conn = db.connect().unwrap();
        let restored_id: String = conn
            .query_row(
                "SELECT task_id FROM project_plan_entry_tasks WHERE design_task_id = ?1 AND entry_key = 'id:keep-a'",
                [&design],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        let restored = task(&db, &restored_id);
        assert_eq!(restored.product_id, owner.product_id);
        assert_eq!(restored.project_id.as_deref(), Some(project.as_str()));
        assert_eq!(restored.kind, TaskKind::ProjectTask);
        let boss_protocol::WorkItem::Chore(retired) = db.get_work_item(&moved.id).unwrap() else {
            panic!("the retired cross-product entry remains a chore");
        };
        assert_eq!(retired.status, TaskStatus::Archived);
        let target: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT repo_remote_url FROM work_item_target_repo WHERE work_item_id = ?1",
                [&restored_id],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(target.as_deref(), explicit.then_some(home_repo));
        let dependent = task_named(&db, &project, "Delete generated files");
        assert_eq!(waits_on(&db, &dependent.id), ["Keep storage"]);
    }
}

#[test]
fn adopted_owner_written_tasks_are_protected_from_changes_and_drops() {
    for dropped in [false, true] {
        let (_dir, db, design, execution) = fixture();
        let owner = task(&db, &design);
        assert_eq!(
            submit(&db, &design, &execution, &original_plan(), "initial").state,
            ProposalState::Applied
        );
        let preseeded = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(owner.product_id)
                    .project_id(owner.project_id.unwrap())
                    .name("Clean leftover flags")
                    .description("Owner-written scope that must survive")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        materialize(&db, &design, &original_plan());
        let mut plan = corrected_plan();
        if dropped {
            plan.entries.retain(|entry| entry.id.as_deref() != Some("rename"));
        }
        correct(&db, &design, &plan, CORRECTION_PR);
        let after = task(&db, &preseeded.id);
        assert_eq!(after.description, preseeded.description);
        assert_eq!(after.name, preseeded.name);
        assert_ne!(after.status, TaskStatus::Archived);
        assert!(
            open_question(&db, &design)
                .question
                .explanation
                .contains("Clean leftover flags")
        );
    }
}
