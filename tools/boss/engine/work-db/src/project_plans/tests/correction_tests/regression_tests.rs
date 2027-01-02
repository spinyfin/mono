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

fn set_design_doc(db: &WorkDb, design: &str, path: Option<&str>, repo: Option<&str>) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET doc_path = ?2, doc_repo_remote_url = ?3 WHERE id = ?1",
            params![design, path, repo],
        )
        .unwrap();
}

fn breakdown_for(path: &str, plan: &ProjectPlan) -> ChangedBreakdown {
    let base = plan.render_markdown();
    let head = format!("{base}\n### Extra step\n");
    ChangedBreakdown {
        path: path.to_owned(),
        base,
        head,
    }
}

#[test]
fn followup_from_design_a_editing_design_b_binds_to_design_b() {
    let (_dir, db, design_a, _, _) = seeded();
    let design_b = second_design(&db, &design_a);
    set_design_doc(&db, &design_a, Some("docs/a.md"), Some("https://github.com/o/r"));
    set_design_doc(&db, &design_b, Some("docs/b.md"), Some("https://github.com/o/r"));

    let (followup, execution) = start_followup_from_design(&db, &design_a, "Edit B from A", CORRECTION_PR);
    let plan_b = graph(vec![entry("ui", "Draw the updated panel")], vec![]);
    let msg = refusal(&db, &execution, &[breakdown_for("docs/b.md", &plan_b)]).expect("must refuse");
    assert!(msg.contains("docs/b.md"), "{msg}");
    assert!(msg.contains(&design_b), "{msg}");

    let context = db.project_plan_validation_context(&execution).unwrap();
    assert_eq!(context.design_task_id, design_b);
    let submitted = submit_correction(&db, &design_b, &execution, &plan_b, vec![], CORRECTION_PR, "b-from-a");
    assert_eq!(submitted.state, ProposalState::Applied);
    assert!(refusal(&db, &execution, &[breakdown_for("docs/b.md", &plan_b)]).is_none());

    merge_correction(&db, &followup, CORRECTION_PR);
    assert_eq!(tasks_named(&db, "Draw the updated panel"), 1);
    assert_eq!(tasks_named(&db, "Clean core flags"), 0);
}

#[test]
fn one_pr_editing_two_designs_submits_merges_and_closes_both() {
    let (_dir, db, design_a, _, project) = seeded();
    let design_b = second_design(&db, &design_a);
    set_design_doc(&db, &design_a, Some("docs/a.md"), Some("https://github.com/o/r"));
    set_design_doc(&db, &design_b, Some("docs/b.md"), Some("https://github.com/o/r"));

    let plan_b = graph(vec![entry("ui", "Draw the panel v2")], vec![]);
    let changed = vec![
        breakdown_for("docs/a.md", &original_plan()),
        breakdown_for("docs/b.md", &plan_b),
    ];

    // Close path restores both unsubmitted/submitted corrections.
    let (closing_item, closing_exec) = open_followup(&db, &design_a, "Edit both then close", CORRECTION_PR);
    let msg_a = refusal(&db, &closing_exec, &changed).expect("first design refused");
    assert!(msg_a.contains("docs/a.md"), "{msg_a}");
    assert_eq!(
        db.project_plan_validation_context(&closing_exec)
            .unwrap()
            .design_task_id,
        design_a
    );
    submit_correction(
        &db,
        &design_a,
        &closing_exec,
        &corrected_plan(),
        vec![],
        CORRECTION_PR,
        "both-a-close",
    );
    let msg_b = refusal(&db, &closing_exec, &changed).expect("second design refused");
    assert!(msg_b.contains("docs/b.md"), "{msg_b}");
    assert_eq!(
        db.project_plan_validation_context(&closing_exec)
            .unwrap()
            .design_task_id,
        design_b
    );
    submit_correction(
        &db,
        &design_b,
        &closing_exec,
        &plan_b,
        vec![],
        CORRECTION_PR,
        "both-b-close",
    );
    assert!(refusal(&db, &closing_exec, &changed).is_none());
    db.mark_chore_pr_closed_unmerged(&closing_item, CORRECTION_PR).unwrap();
    assert_eq!(hold_count(&db), 0);

    // Merge path applies the second design even when the first fails.
    let (merge_item, merge_exec) = open_followup(&db, &design_a, "Edit both then merge", SECOND_PR);
    assert!(
        db.refuse_project_plan_breakdown_without_plan(&merge_exec, SECOND_PR, "corr-head", &changed)
            .unwrap()
            .is_some()
    );
    submit_correction(
        &db,
        &design_a,
        &merge_exec,
        &corrected_plan(),
        vec![],
        SECOND_PR,
        "both-a-merge",
    );
    assert!(
        db.refuse_project_plan_breakdown_without_plan(&merge_exec, SECOND_PR, "corr-head", &changed)
            .unwrap()
            .is_some()
    );
    submit_correction(&db, &design_b, &merge_exec, &plan_b, vec![], SECOND_PR, "both-b-merge");
    assert!(
        db.refuse_project_plan_breakdown_without_plan(&merge_exec, SECOND_PR, "corr-head", &changed)
            .unwrap()
            .is_none()
    );
    fail_added_task(&db);
    merge_correction(&db, &merge_item, SECOND_PR);
    assert_eq!(tasks_named(&db, "Draw the panel v2"), 1);
    assert_eq!(tasks_named(&db, "Clean core flags"), 0);
    assert_eq!(status_of(&db, &project, "Draw the panel v2"), TaskStatus::Todo);
}

#[test]
fn second_work_item_can_submit_gate_resolved_design_held_by_another_unsubmitted_correction() {
    let (_dir, db, design_a, _, _) = seeded();
    let design_b = second_design(&db, &design_a);
    set_design_doc(&db, &design_a, Some("docs/a.md"), Some("https://github.com/o/r"));
    set_design_doc(&db, &design_b, Some("docs/b.md"), Some("https://github.com/o/r"));

    // First work item opens B's unsubmitted correction.
    let (_first, _first_exec) = start_followup_from_design(&db, &design_b, "First holder", CORRECTION_PR);
    // Second work item has no provenance/text pointing at B, but the gate refuses on docs/b.md.
    let (second, second_exec) = open_followup(&db, &design_a, "Second editor", SECOND_PR);
    execute(
        &db,
        "UPDATE tasks SET description = 'Unrelated description' WHERE id = ?1",
        &second,
    );
    let plan_b = graph(vec![entry("ui", "Draw the panel from second")], vec![]);
    let msg = refusal(&db, &second_exec, &[breakdown_for("docs/b.md", &plan_b)]).expect("must refuse");
    assert!(msg.contains("docs/b.md"), "{msg}");
    assert_eq!(
        db.project_plan_validation_context(&second_exec).unwrap().design_task_id,
        design_b
    );
    let submitted = submit_correction(&db, &design_b, &second_exec, &plan_b, vec![], SECOND_PR, "second-wins");
    assert_eq!(submitted.state, ProposalState::Applied);
}

#[test]
fn gate_matches_document_repository_not_design_pr_repository() {
    let docs_repo = "https://github.com/acme/docs-repo";
    let docs_pr = "https://github.com/acme/docs-repo/pull/42";
    let (_dir, db, design, _, _) = seeded();
    // Design PR lives in o/r, but the document lives in acme/docs-repo.
    let proj_id = project_id(&db, &design);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_repo_remote_url = ?2 WHERE id = ?1",
            params![proj_id, docs_repo],
        )
        .unwrap();
    set_design_doc(&db, &design, Some("docs/design.md"), Some(docs_repo));

    let (followup, execution) = open_followup(&db, &design, "Cross-repo doc edit", docs_pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET project_id = NULL, kind = 'chore', description = 'Update docs/design.md' WHERE id = ?1",
            [&followup],
        )
        .unwrap();

    // Design PR repo does not match.
    assert!(
        !db.project_plan_breakdown_gate_applies(&execution, CORRECTION_PR)
            .unwrap()
    );
    assert!(
        db.refuse_project_plan_breakdown_without_plan(&execution, CORRECTION_PR, "corr-head", &changed_breakdown())
            .unwrap()
            .is_none()
    );

    // Real document repo matches (and accepts submission).
    assert!(db.project_plan_breakdown_gate_applies(&execution, docs_pr).unwrap());
    assert!(
        db.refuse_project_plan_breakdown_without_plan(&execution, docs_pr, "corr-head", &changed_breakdown())
            .unwrap()
            .is_some()
    );
    let context = db.project_plan_validation_context(&execution).unwrap();
    assert_eq!(context.design_task_id, design);
    let submitted = submit_correction(
        &db,
        &design,
        &execution,
        &corrected_plan(),
        vec![],
        docs_pr,
        "docs-repo",
    );
    assert_eq!(submitted.state, ProposalState::Applied);

    // Product-repository fallback works when explicit doc repo pointers are cleared.
    let product_id = task(&db, &design).product_id;
    let proj_id = project_id(&db, &design);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE products SET repo_remote_url = 'git@github.com:acme/product-docs.git' WHERE id = ?1",
            [&product_id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_repo_remote_url = NULL WHERE id = ?1",
            [&proj_id],
        )
        .unwrap();
    set_design_doc(&db, &design, Some("docs/design.md"), None);
    let product_pr = "https://github.com/acme/product-docs/pull/99";
    assert!(db.project_plan_breakdown_gate_applies(&execution, product_pr).unwrap());
    assert!(
        !db.project_plan_breakdown_gate_applies(&execution, CORRECTION_PR)
            .unwrap()
    );
}

#[test]
fn gate_uses_product_design_repo_when_detector_echoed_product_repo() {
    let product_repo = "https://github.com/o/product";
    let design_repo = "https://github.com/o/designs";
    let design_pr = "https://github.com/o/designs/pull/3";
    let product_pr = "https://github.com/o/product/pull/9";
    let (_dir, db, design, _, _) = seeded();
    let product_id = task(&db, &design).product_id;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE products SET repo_remote_url = ?2, design_repo = ?3 WHERE id = ?1",
            params![product_id, product_repo, design_repo],
        )
        .unwrap();
    // Detector-style pointer: path is known, repo echoes the product code repo.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = NULL, doc_path = 'docs/design.md', doc_repo_remote_url = ?2 WHERE id = ?1",
            params![design, product_repo],
        )
        .unwrap();
    let proj_id = project_id(&db, &design);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_repo_remote_url = NULL WHERE id = ?1",
            [&proj_id],
        )
        .unwrap();

    let (_, execution) = open_followup(&db, &design, "Design-repo doc edit", design_pr);
    assert!(db.project_plan_breakdown_gate_applies(&execution, design_pr).unwrap());
    assert!(
        db.refuse_project_plan_breakdown_without_plan(&execution, design_pr, "corr-head", &changed_breakdown())
            .unwrap()
            .is_some()
    );
    let submitted = submit_correction(
        &db,
        &design,
        &execution,
        &corrected_plan(),
        vec![],
        design_pr,
        "design-repo-echo",
    );
    assert_eq!(submitted.state, ProposalState::Applied);
    assert!(
        db.refuse_project_plan_breakdown_without_plan(&execution, design_pr, "corr-head", &changed_breakdown())
            .unwrap()
            .is_none()
    );
    assert!(
        !db.project_plan_breakdown_gate_applies(&execution, product_pr).unwrap(),
        "a PR in the product code repo must not match a document that lives in design_repo"
    );
    assert!(
        db.refuse_project_plan_breakdown_without_plan(&execution, product_pr, "corr-head", &changed_breakdown())
            .unwrap()
            .is_none()
    );
}

#[test]
fn gate_uses_task_override_repo_when_detector_echoed_product_repo() {
    let (_dir, db, design, _, _) = seeded();
    let product_id = task(&db, &design).product_id;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE products SET repo_remote_url = 'https://github.com/o/product' WHERE id = ?1",
            [&product_id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/o/override', doc_repo_remote_url = 'https://github.com/o/product' WHERE id = ?1",
            [&design],
        )
        .unwrap();
    let (_followup, execution) = open_followup(
        &db,
        &design,
        "Override repo edit",
        "https://github.com/o/override/pull/1",
    );
    assert!(
        db.project_plan_breakdown_gate_applies(&execution, "https://github.com/o/override/pull/1")
            .unwrap()
    );
    assert!(
        !db.project_plan_breakdown_gate_applies(&execution, "https://github.com/o/product/pull/1")
            .unwrap()
    );
}

#[test]
fn gate_distinguishes_two_designs_in_one_project_by_their_own_doc_paths() {
    let (_dir, db, design_a, _, _) = seeded();
    let design_b = second_design(&db, &design_a);
    set_design_doc(&db, &design_a, Some("docs/a.md"), Some("https://github.com/o/r"));
    set_design_doc(&db, &design_b, Some("docs/b.md"), Some("https://github.com/o/r"));
    let (_followup, execution) = open_followup(&db, &design_a, "Check per-design path", CORRECTION_PR);

    let msg = refusal(&db, &execution, &[breakdown_for("docs/b.md", &original_plan())]).expect("B refused");
    assert!(msg.contains("docs/b.md"), "{msg}");
    assert!(msg.contains(&design_b), "{msg}");
    assert!(!msg.contains(&design_a), "{msg}");

    assert!(refusal(&db, &execution, &[breakdown_for("docs/unrelated.md", &original_plan())]).is_none());

    // When a second design has no known document path, report that instead of passing silently.
    set_design_doc(&db, &design_b, None, Some("https://github.com/o/r"));
    let unknown_msg = refusal(&db, &execution, &[breakdown_for("docs/unrelated.md", &original_plan())])
        .expect("unknown path must be reported");
    assert!(unknown_msg.contains(&design_b), "{unknown_msg}");
    assert!(unknown_msg.contains("not recorded"), "{unknown_msg}");
}

#[test]
fn submitted_correction_is_not_blocked_by_another_design_without_a_path() {
    let (_dir, db, design_a, _, _) = seeded();
    let design_b = second_design(&db, &design_a);
    set_design_doc(&db, &design_a, None, Some("https://github.com/o/r"));
    set_design_doc(&db, &design_b, Some("docs/b.md"), Some("https://github.com/o/r"));
    let (_followup, execution) = open_followup(&db, &design_a, "Edit B only", CORRECTION_PR);
    let plan_b = graph(vec![entry("ui", "Draw the panel with a path")], vec![]);
    let changed = vec![breakdown_for("docs/b.md", &plan_b)];
    assert!(refusal(&db, &execution, &changed).is_some());
    let submitted = submit_correction(
        &db,
        &design_b,
        &execution,
        &plan_b,
        vec![],
        CORRECTION_PR,
        "b-known-path",
    );
    assert_eq!(submitted.state, ProposalState::Applied);
    assert!(
        refusal(&db, &execution, &changed).is_none(),
        "a submitted correction of a known document must not be refused because another design has no path"
    );
}

#[test]
fn design_task_without_project_reports_clear_error() {
    let (_dir, db, design, execution) = fixture();
    execute(&db, "UPDATE tasks SET project_id = NULL WHERE id = ?1", &design);
    let err = db.project_plan_validation_context(&execution).unwrap_err().to_string();
    assert!(err.contains("not attached to a project"), "{err}");
}
