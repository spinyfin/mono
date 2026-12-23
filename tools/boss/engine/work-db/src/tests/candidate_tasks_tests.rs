use super::*;

fn input(origin: &Task, key: &str) -> CandidateIntake {
    CandidateIntake::builder()
        .source_key(key)
        .work_item_id(&origin.id)
        .name("Repair widget parser")
        .description("Widget parser drops the final record")
        .rationale("Reproduced a dropped record")
        .build()
}

fn created(outcome: CandidateIntakeOutcome) -> String {
    match outcome {
        CandidateIntakeOutcome::Created(id) => id,
        other => panic!("expected new candidate, got {other:?}"),
    }
}

#[test]
fn candidate_owner_acceptance_is_atomic_idempotent_and_linked() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-owner-accept")).unwrap();
    let product = create_test_product(&db);
    let first = create_test_chore_manual(&db, product.id.clone(), "Inspect widget");
    let second = create_test_chore_manual(&db, product.id.clone(), "Inspect records");
    let id = created(db.intake_candidate(&input(&first, "owner-first")).unwrap());
    db.intake_candidate(&input(&second, "owner-second")).unwrap();
    let task = db.accept_candidate(&id, "human", true).unwrap();
    assert_eq!(task.status, TaskStatus::Todo);
    assert!(!task.autostart);
    assert!(!task.deferred);
    assert_eq!(task.kind, TaskKind::Chore);
    assert_eq!(
        task.created_via,
        format!("{}{id}", boss_protocol::CREATED_VIA_CANDIDATE_PREFIX)
    );
    assert!(boss_protocol::is_known_created_via(&task.created_via));
    let tree = db.get_work_tree(&product.id).unwrap();
    assert!(
        tree.chores.iter().any(|chore| chore.id == task.id),
        "accepted standalone candidate must appear in get_work_tree chores"
    );
    assert_eq!(db.accept_candidate(&id, "human", true).unwrap().id, task.id);
    let listed = db
        .list_candidates(&product.id)
        .unwrap()
        .into_iter()
        .map(|candidate| db.candidate_details(candidate).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(listed[0].candidate.accepted_task_id.as_deref(), Some(task.id.as_str()));
    assert_eq!(
        listed[0]
            .origins
            .iter()
            .map(|o| &o.work_item_id)
            .collect::<std::collections::HashSet<_>>(),
        std::collections::HashSet::from([&first.id, &second.id])
    );
    assert!(db.reject_candidate(&id, None).is_err());
    assert!(db.restore_candidate(&id).is_err());
}

#[test]
fn candidate_owner_accepts_deferral_candidate_directly_and_gates_origin() {
    for classified_routing in [true, false] {
        let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-owner-deferred")).unwrap();
        let product = create_test_product(&db);
        let origin = create_test_chore_manual(&db, product.id.clone(), "Inspect widget");
        let id = created(db.intake_candidate(&input(&origin, "deferred-scope:owner")).unwrap());
        let task = db.accept_candidate(&id, "human", classified_routing).unwrap();
        let stored = db.get_candidate(&id).unwrap().unwrap();
        assert_eq!(stored.state, "accepted");
        assert!(stored.owner_final);
        assert_eq!(stored.accepted_task_id.as_deref(), Some(task.id.as_str()));
        assert_eq!(
            task.status,
            if classified_routing {
                TaskStatus::Blocked
            } else {
                TaskStatus::Todo
            }
        );
        let edges = crate::work_dependencies::prerequisites_of(&db.connect().unwrap(), &task.id, None).unwrap();
        if classified_routing {
            assert!(
                edges
                    .iter()
                    .any(|edge| edge.prerequisite_id == origin.id && edge.relation == "blocks")
            );
        } else {
            assert!(edges.is_empty());
        }
    }
}

#[test]
fn candidate_owner_reject_restore_and_lapse_keep_history() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-owner-restore")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Inspect widget");
    let id = created(db.intake_candidate(&input(&origin, "restore")).unwrap());
    let rejected = db
        .reject_candidate(&id, Some(boss_protocol::CandidateRejectReason::TooSmall))
        .unwrap();
    assert_eq!(rejected.candidate.rejection_reason.as_deref(), Some("too_small"));
    assert!(rejected.candidate.rejected_at.is_some());
    let restored = db.restore_candidate(&id).unwrap();
    assert_eq!(restored.candidate.state, "unreviewed");
    assert!(restored.candidate.rejected_at.is_none());
    assert!(restored.candidate.rejection_reason.is_none());
    assert_eq!(restored.origins, rejected.origins);
    assert_eq!(restored.candidate.created_at, rejected.candidate.created_at);
    assert!(
        db.reject_candidate(&id, None)
            .unwrap()
            .candidate
            .rejection_reason
            .is_none()
    );
    db.restore_candidate(&id).unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE products SET status = 'archived' WHERE id = ?1", [&product.id])
        .unwrap();
    assert!(db.accept_candidate(&id, "human", true).is_err());
    assert!(db.restore_candidate(&id).is_err());
    db.connect()
        .unwrap()
        .execute("UPDATE products SET status = 'active' WHERE id = ?1", [&product.id])
        .unwrap();
    assert!(db.restore_candidate(&id).unwrap().candidate.closure_reason.is_none());
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET deleted_at = '123' WHERE id = ?1", [&origin.id])
        .unwrap();
    assert_eq!(
        db.get_candidate(&id).unwrap().unwrap().closure_reason.as_deref(),
        Some("origins_deleted")
    );
    let restored_after_delete = db.restore_candidate(&id).unwrap();
    assert_eq!(restored_after_delete.candidate.state, "unreviewed");
    assert!(restored_after_delete.candidate.closure_reason.is_none());
    assert!(restored_after_delete.candidate.owner_final);
}

#[test]
fn candidate_restore_preserves_kept_deferred_candidate_after_origin_deletion_and_accepts() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-restore-kept-deferred")).unwrap();
    db.set_bg_coordinator_available(true).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Inspect widget");
    let id = created(
        db.intake_candidate(&input(&origin, "deferred-scope:kept-restore"))
            .unwrap(),
    );
    db.enqueue_candidate_reviews().unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&origin.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("tok-keep"))
        .unwrap()
        .unwrap();
    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: event.id,
        spawn_token: "tok-keep".into(),
    };
    db.resolve_gatekeeper_event(
        &binding,
        "Coherent later work",
        boss_protocol::GatekeeperResolution::CandidateReview {
            verdict: boss_protocol::CandidateReviewVerdict::Keep,
            reason: None,
            question: None,
        },
    )
    .unwrap();
    assert_eq!(db.get_candidate(&id).unwrap().unwrap().state, "kept");

    db.delete_work_item(&origin.id).unwrap();
    let lapsed = db.get_candidate(&id).unwrap().unwrap();
    assert_eq!(lapsed.state, "kept");
    assert_eq!(lapsed.closure_reason.as_deref(), Some("origins_deleted"));

    let restored = db.restore_candidate(&id).unwrap();
    assert_eq!(restored.candidate.state, "kept");
    assert!(restored.candidate.closure_reason.is_none());
    let verdict: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT verdict FROM candidate_reviews WHERE candidate_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(verdict.as_deref(), Some("KEEP"));

    let task = db.accept_candidate(&id, "human", true).unwrap();
    assert_eq!(task.kind, TaskKind::Chore);
    assert_eq!(task.status, TaskStatus::Todo);
    assert!(!task.autostart);
    let tree = db.get_work_tree(&product.id).unwrap();
    assert!(tree.chores.iter().any(|chore| chore.id == task.id));
}

#[test]
fn candidate_restore_allows_unreviewed_or_rejected_without_live_origin_and_accepts() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-restore-no-origin")).unwrap();
    let product = create_test_product(&db);

    // Unreviewed deferral candidate whose origin is deleted can be restored and accepted cleanly.
    let origin_a = create_test_chore_manual(&db, product.id.clone(), "Origin A");
    let unreviewed_id = created(
        db.intake_candidate(&input(&origin_a, "deferred-scope:unreviewed-no-origin"))
            .unwrap(),
    );
    db.delete_work_item(&origin_a.id).unwrap();
    assert_eq!(
        db.get_candidate(&unreviewed_id)
            .unwrap()
            .unwrap()
            .closure_reason
            .as_deref(),
        Some("origins_deleted")
    );
    let restored_unreviewed = db.restore_candidate(&unreviewed_id).unwrap();
    assert_eq!(restored_unreviewed.candidate.state, "unreviewed");
    assert!(restored_unreviewed.candidate.closure_reason.is_none());
    assert!(restored_unreviewed.candidate.owner_final);
    let task_a = db.accept_candidate(&unreviewed_id, "human", true).unwrap();
    assert_eq!(task_a.status, TaskStatus::Todo);
    assert!(!task_a.autostart);
    assert!(
        crate::work_dependencies::prerequisites_of(&db.connect().unwrap(), &task_a.id, None)
            .unwrap()
            .is_empty(),
        "deleted origin must not produce a blocking dependency edge"
    );

    // Rejected candidate whose origin is deleted afterwards can also be restored and accepted.
    let origin_b = create_test_chore_manual(&db, product.id.clone(), "Origin B");
    let mut second_input = input(&origin_b, "rejected-no-origin");
    second_input.name = "Refactor metrics sink".into();
    second_input.description = "Batch metrics writes".into();
    let rejected_id = created(db.intake_candidate(&second_input).unwrap());
    db.reject_candidate(&rejected_id, Some(boss_protocol::CandidateRejectReason::TooSmall))
        .unwrap();
    db.delete_work_item(&origin_b.id).unwrap();
    let restored_rejected = db.restore_candidate(&rejected_id).unwrap();
    assert_eq!(restored_rejected.candidate.state, "unreviewed");
    assert!(restored_rejected.candidate.rejection_reason.is_none());
    assert!(restored_rejected.candidate.rejected_at.is_none());
    assert!(restored_rejected.candidate.closure_reason.is_none());
    assert!(restored_rejected.candidate.owner_final);
    let task_b = db.accept_candidate(&rejected_id, "human", true).unwrap();
    assert_eq!(task_b.status, TaskStatus::Todo);
    assert!(!task_b.autostart);
}

#[test]
fn candidate_accept_bypasses_recent_name_guard_for_done_or_origin_tasks() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-accept-recent-name")).unwrap();
    let product = create_test_product(&db);
    // Origin task with the exact same name as the candidate, created moments ago.
    let origin = create_test_chore_manual(&db, product.id.clone(), "Repair widget parser");
    // Recently created completed task with the exact same name.
    let done_task = create_test_chore_manual(&db, product.id.clone(), "Trim log noise");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&done_task.id])
        .unwrap();

    let origin_same_name_id = created(db.intake_candidate(&input(&origin, "same-as-origin")).unwrap());
    let accepted_from_origin = db.accept_candidate(&origin_same_name_id, "human", true).unwrap();
    assert_eq!(accepted_from_origin.name, "Repair widget parser");
    assert_eq!(accepted_from_origin.kind, TaskKind::Chore);

    let mut done_same_name = input(&origin, "same-as-done");
    done_same_name.name = "Trim log noise".into();
    done_same_name.description = "Follow-up cleanup for log noise".into();
    let done_same_name_id = created(db.intake_candidate(&done_same_name).unwrap());
    let accepted_from_done = db.accept_candidate(&done_same_name_id, "human", true).unwrap();
    assert_eq!(accepted_from_done.name, "Trim log noise");
    assert_eq!(accepted_from_done.kind, TaskKind::Chore);
}

#[test]
fn candidate_owner_checks_duplicates_again_before_accept_and_restore() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-owner-duplicate")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Inspect widget");
    let id = created(db.intake_candidate(&input(&origin, "duplicate-after-intake")).unwrap());
    // A renamed existing task does not pass through the candidate-closing INSERT.
    let other = create_test_chore_manual(&db, product.id.clone(), "Different work");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET name = 'Repair widget parser' WHERE id = ?1",
            [&other.id],
        )
        .unwrap();
    assert!(
        db.accept_candidate(&id, "human", true)
            .unwrap_err()
            .to_string()
            .contains(&other.id)
    );
    assert_eq!(db.get_candidate(&id).unwrap().unwrap().state, "unreviewed");
    db.reject_candidate(&id, None).unwrap();
    assert!(db.restore_candidate(&id).unwrap_err().to_string().contains(&other.id));
    assert_eq!(db.get_candidate(&id).unwrap().unwrap().state, "rejected");
}

#[test]
fn candidate_owner_accepts_postmortem_followups_into_their_project() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-owner-project")).unwrap();
    let product = create_test_product(&db);
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Parser")
                .build(),
        )
        .unwrap();
    let origin = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project.id)
                .name("Review parser delivery")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'design_postmortem' WHERE id = ?1",
            [&origin.id],
        )
        .unwrap();
    let id = created(db.intake_candidate(&input(&origin, "postmortem")).unwrap());
    let task = db.accept_candidate(&id, "human", true).unwrap();
    assert_eq!(task.project_id.as_deref(), Some(project.id.as_str()));
    assert_eq!(task.kind, TaskKind::ProjectTask);
    assert!(!task.autostart);
}

#[test]
fn candidate_owner_accept_respects_chore_work_kind_below_postmortem_override() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-owner-work-kind-chore")).unwrap();
    let product = create_test_product(&db);
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Parser")
                .build(),
        )
        .unwrap();
    let project_origin = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project.id)
                .name("Build parser")
                .autostart(false)
                .build(),
        )
        .unwrap();

    // Candidate with work_kind = "chore" from a project task stays in the project.
    let mut chore_input = input(&project_origin, "work-kind-chore");
    chore_input.work_kind = Some("chore".into());
    let chore_cand_id = created(db.intake_candidate(&chore_input).unwrap());
    let accepted_chore = db.accept_candidate(&chore_cand_id, "human", true).unwrap();
    assert_eq!(accepted_chore.kind, TaskKind::ProjectTask);
    assert_eq!(accepted_chore.project_id.as_deref(), Some(project.id.as_str()));
    let tree = db.get_work_tree(&product.id).unwrap();
    assert!(tree.tasks.iter().any(|task| task.id == accepted_chore.id));

    // Postmortem origin override stays above work_kind = "chore" in precedence.
    let postmortem_origin = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project.id)
                .name("Review parser delivery")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'design_postmortem' WHERE id = ?1",
            [&postmortem_origin.id],
        )
        .unwrap();
    let mut pm_chore_input = input(&postmortem_origin, "postmortem-work-kind-chore");
    pm_chore_input.name = "Tighten parser schema checks".into();
    pm_chore_input.description = "Reject malformed schema headers".into();
    pm_chore_input.work_kind = Some("chore".into());
    let pm_cand_id = created(db.intake_candidate(&pm_chore_input).unwrap());
    let accepted_pm = db.accept_candidate(&pm_cand_id, "human", true).unwrap();
    assert_eq!(accepted_pm.kind, TaskKind::ProjectTask);
    assert_eq!(accepted_pm.project_id.as_deref(), Some(project.id.as_str()));
}

#[test]
fn candidate_owner_accept_takes_an_explicit_placement_choice() {
    use crate::candidate_decisions::CandidatePlacementChoice;

    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-owner-placement")).unwrap();
    let product = create_test_product(&db);
    let create_project = |name: &str| {
        db.create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name(name)
                .no_design_task(true)
                .build(),
        )
        .unwrap()
    };
    let origin_project = create_project("Parser");
    let other_project = create_project("Lexer");
    let origin = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&origin_project.id)
                .name("Build parser")
                .autostart(false)
                .build(),
        )
        .unwrap();

    let detached_id = created(db.intake_candidate(&input(&origin, "detached")).unwrap());
    let no_project = CandidatePlacementChoice {
        no_project: true,
        project_id: None,
    };
    let both = CandidatePlacementChoice {
        no_project: true,
        project_id: Some(&other_project.id),
    };
    assert!(
        db.accept_candidate_with_placement(&detached_id, "human", true, both)
            .is_err()
    );
    let detached = db
        .accept_candidate_with_placement(&detached_id, "human", true, no_project)
        .unwrap();
    assert_eq!(detached.kind, TaskKind::Chore);
    assert!(detached.project_id.is_none());
    assert!(detached.description.contains("no_project"), "{}", detached.description);

    let mut moved_input = input(&origin, "moved");
    moved_input.name = "Tighten lexer token checks".into();
    moved_input.description = "Reject malformed tokens".into();
    let moved_id = created(db.intake_candidate(&moved_input).unwrap());
    let choice = CandidatePlacementChoice {
        no_project: false,
        project_id: Some(&other_project.id),
    };
    let moved = db
        .accept_candidate_with_placement(&moved_id, "human", true, choice)
        .unwrap();
    assert_eq!(moved.kind, TaskKind::ProjectTask);
    assert_eq!(moved.project_id.as_deref(), Some(other_project.id.as_str()));
    assert!(
        moved.description.contains("by explicit choice"),
        "{}",
        moved.description
    );

    // Repeating the same choice is idempotent; a different one is refused.
    let repeated = db
        .accept_candidate_with_placement(&moved_id, "human", true, choice)
        .unwrap();
    assert_eq!(repeated.id, moved.id);
    assert!(
        db.accept_candidate_with_placement(&moved_id, "human", true, no_project)
            .is_err()
    );
}

#[test]
fn candidate_intake_merges_origins_without_creating_work() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidates")).unwrap();
    let product = create_test_product(&db);
    let first = create_test_chore_manual(&db, product.id.clone(), "Investigate records");

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/1' WHERE id = ?1",
            [&first.id],
        )
        .unwrap();
    let second = db
        .create_revision(
            revision_input(&first.id),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    assert!(second.pr_url.is_none());
    let before = db.list_tasks(&product.id, None, None, false).unwrap();
    let id = created(db.intake_candidate(&input(&first, "first")).unwrap());
    assert_eq!(
        db.intake_candidate(&input(&first, "first")).unwrap(),
        CandidateIntakeOutcome::Merged(id.clone())
    );
    assert_eq!(
        db.intake_candidate(&input(&second, "second")).unwrap(),
        CandidateIntakeOutcome::Merged(id.clone())
    );
    let origins = db.candidate_origins(&id).unwrap();
    assert_eq!(origins.len(), 2);
    assert_eq!(origins[0].work_item_id, first.id);
    assert_eq!(origins[0].chain_root_id, first.id);
    assert_eq!(
        origins[0].pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/1")
    );
    assert_eq!(origins[1].work_item_id, second.id);
    assert_eq!(origins[1].chain_root_id, first.id);
    assert_eq!(
        origins[1].pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/1")
    );
    assert_eq!(origins[1].rationale, "Reproduced a dropped record");
    assert_eq!(
        db.list_tasks(&product.id, None, None, false).unwrap().len(),
        before.len()
    );
    assert_eq!(db.get_candidate(&id).unwrap().unwrap().state, "unreviewed");
    assert!(db.review_candidate(&id, true, None).unwrap());
    assert_eq!(db.get_candidate(&id).unwrap().unwrap().state, "kept");
}

#[test]
fn candidate_intake_suppresses_open_tasks_and_recent_rejections() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-suppression")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let duplicate = create_test_chore_manual(&db, product.id.clone(), "Repair widget parser");
    assert_eq!(
        db.intake_candidate(&input(&origin, "duplicate")).unwrap(),
        CandidateIntakeOutcome::DuplicateTask(duplicate.id.clone())
    );
    assert!(db.list_candidates(&product.id).unwrap().is_empty());
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&duplicate.id])
        .unwrap();
    let id = created(db.intake_candidate(&input(&origin, "new")).unwrap());
    assert!(db.review_candidate(&id, false, Some("No longer needed")).unwrap());
    assert_eq!(
        db.get_candidate(&id).unwrap().unwrap().rejection_reason.as_deref(),
        Some("No longer needed")
    );
    assert_eq!(
        db.intake_candidate(&input(&origin, "retry")).unwrap(),
        CandidateIntakeOutcome::PreviouslyRejected(id.clone())
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE candidate_tasks SET rejected_at = unixepoch() - 91 * 86400 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    assert_ne!(created(db.intake_candidate(&input(&origin, "expired")).unwrap()), id);
}

#[test]
fn candidate_proposal_flag_preserves_legacy_intake_when_off() {
    for enabled in [false, true] {
        let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-flag")).unwrap();
        let product = create_test_product(&db);
        let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&origin.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .repo_remote_url(TEST_REPO_REMOTE_URL)
                    .build(),
            )
            .unwrap();
        let submit = || {
            db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &origin.id,
                kind: boss_protocol::ProposalKind::FollowupTask,
                payload_json: r#"{"proposed_name":"Repair widget parser","proposed_description":"Drops final record","rationale":"Reproduced data loss"}"#,
                idempotency_key: "followup",
            },
            ProposalApplyFlags { candidate_tasks: enabled, ..Default::default() },
        ).unwrap().unwrap()
        };
        let outcome = submit();
        assert_eq!(outcome.staged_followup.is_none(), enabled);
        let candidates = db.list_candidates(&product.id).unwrap();
        assert_eq!(candidates.is_empty(), !enabled);
        if enabled {
            assert_eq!(outcome.proposal.applied_ref.as_deref(), Some(candidates[0].id.as_str()));
            assert_eq!(candidates[0].state, "unreviewed");
            assert_eq!(
                db.candidate_origins(&candidates[0].id).unwrap()[0].work_item_id,
                origin.id
            );
        }
        assert!(submit().already_submitted);
        assert_eq!(db.list_tasks(&product.id, None, None, false).unwrap().len(), 1);
    }
}

#[test]
fn candidate_schema_upgrades_existing_database_without_changing_tasks() {
    let (_dir, path) = disk_db_path("candidate-upgrade");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    db.connect()
        .unwrap()
        .execute_batch(&format!(
            "DROP TRIGGER candidate_origin_deleted; DROP TRIGGER candidate_product_archived;
             DROP TABLE candidate_origins; DROP TABLE candidate_tasks;
             DELETE FROM schema_migrations WHERE id IN ('{}', '{}', '20261215_0335_candidate_owner_final');",
            schema_init::candidate_tasks::MIGRATION_ID,
            schema_init::candidate_closures::MIGRATION_ID
        ))
        .unwrap();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    let id = created(db.intake_candidate(&input(&origin, "upgraded")).unwrap());
    db.init().unwrap();
    assert!(!db.get_candidate(&id).unwrap().unwrap().owner_final);
    assert_eq!(db.list_tasks(&product.id, None, None, false).unwrap().len(), 1);
}

#[test]
fn candidate_intake_and_acceptance_rollback_with_the_callers_transaction() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-atomic")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        candidate_tasks::intake_candidate_in_transaction(&tx, &input(&origin, "rollback")).unwrap();
    }
    assert!(db.list_candidates(&product.id).unwrap().is_empty());
    let id = created(db.intake_candidate(&input(&origin, "committed")).unwrap());
    let task = create_test_chore_manual(&db, product.id.clone(), "Repair widget parser");
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert!(candidate_tasks::accept_candidate_in_transaction(&tx, &id, &task.id).unwrap());
    }
    let closed = db.get_candidate(&id).unwrap().unwrap();
    assert_eq!(closed.state, "unreviewed");
    assert_eq!(closed.closure_reason.as_deref(), Some("duplicate_task"));
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
    assert!(candidate_tasks::accept_candidate_in_transaction(&tx, &id, &task.id).unwrap());
    tx.commit().unwrap();
    drop(conn);
    let candidate = db.get_candidate(&id).unwrap().unwrap();
    assert_eq!(candidate.state, "accepted");
    assert!(candidate.closure_reason.is_none());
    assert!(candidate.duplicate_task_id.is_none());
    assert_eq!(candidate.accepted_task_id.as_deref(), Some(task.id.as_str()));
    assert!(!db.review_candidate(&id, false, Some("Too late")).unwrap());
}

#[test]
fn candidate_origin_resolves_pr_bound_after_intake_and_preserves_snapshot() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-late-pr")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let id = created(db.intake_candidate(&input(&origin, "late")).unwrap());
    assert!(db.candidate_origins(&id).unwrap()[0].pr_url.is_none());
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
        params![origin.id, "https://github.com/spinyfin/mono/pull/2"],
    )
    .unwrap();
    drop(conn);
    assert_eq!(
        db.candidate_origins(&id).unwrap()[0].pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/2")
    );
    db.intake_candidate(&input(&origin, "snapshot")).unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
        params![origin.id, "https://github.com/spinyfin/mono/pull/3"],
    )
    .unwrap();
    drop(conn);
    let origins = db.candidate_origins(&id).unwrap();
    assert_eq!(
        origins[1].pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/2")
    );
}

#[test]
fn candidate_closes_atomically_when_matching_task_is_created() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-task-closure")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let id = created(db.intake_candidate(&input(&origin, "new")).unwrap());
    db.review_candidate(&id, true, None).unwrap();
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        insert_chore_with_project_in_tx(
            &tx,
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Repair widget parser")
                .build(),
            None,
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
        let reason: String = tx
            .query_row(
                "SELECT closure_reason FROM candidate_tasks WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reason, "duplicate_task");
    }
    assert!(db.get_candidate(&id).unwrap().unwrap().closure_reason.is_none());
    let task = create_test_chore_manual(&db, product.id.clone(), "Repair widget parser");
    let closed = db.get_candidate(&id).unwrap().unwrap();
    assert_eq!(closed.closure_reason.as_deref(), Some("duplicate_task"));
    assert_eq!(closed.duplicate_task_id.as_deref(), Some(task.id.as_str()));
    assert!(closed.rejected_at.is_none());
    assert!(!db.review_candidate(&id, false, Some("Too late")).unwrap());
    db.delete_work_item(&task.id).unwrap();
    assert_ne!(created(db.intake_candidate(&input(&origin, "again")).unwrap()), id);
}

#[test]
fn candidate_closes_only_after_all_origins_are_deleted() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-origin-closure")).unwrap();
    let product = create_test_product(&db);
    let first = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let second = create_test_chore_manual(&db, product.id.clone(), "Audit persistence");
    let id = created(db.intake_candidate(&input(&first, "first")).unwrap());
    db.intake_candidate(&input(&second, "second")).unwrap();
    db.delete_work_item(&first.id).unwrap();
    assert!(db.get_candidate(&id).unwrap().unwrap().closure_reason.is_none());
    db.delete_work_item(&second.id).unwrap();
    let closed = db.get_candidate(&id).unwrap().unwrap();
    assert_eq!(closed.closure_reason.as_deref(), Some("origins_deleted"));
    assert!(closed.rejected_at.is_none());
    assert_eq!(db.candidate_origins(&id).unwrap().len(), 2);
}

#[test]
fn candidate_closes_when_product_is_archived_without_changing_rejections() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("candidate-archive-closure")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let rejected = created(db.intake_candidate(&input(&origin, "rejected")).unwrap());
    db.review_candidate(&rejected, false, Some("Unnecessary")).unwrap();
    let mut different = input(&origin, "open");
    different.name = "Improve screenshot scaling".into();
    different.description = "Render screenshots at native resolution".into();
    let open = created(db.intake_candidate(&different).unwrap());
    db.update_product(
        &product.id,
        WorkItemPatch {
            status: Some("archived".into()),
            ..Default::default()
        },
        LAST_STATUS_ACTOR_HUMAN,
    )
    .unwrap();
    assert_eq!(
        db.get_candidate(&open).unwrap().unwrap().closure_reason.as_deref(),
        Some("product_archived")
    );
    let rejected = db.get_candidate(&rejected).unwrap().unwrap();
    assert_eq!(rejected.state, "rejected");
    assert!(rejected.closure_reason.is_none());
    assert_eq!(rejected.rejection_reason.as_deref(), Some("Unnecessary"));
}

#[test]
fn candidate_closure_migration_preserves_existing_candidates() {
    let (_dir, path) = disk_db_path("candidate-closure-upgrade");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let id = created(db.intake_candidate(&input(&origin, "existing")).unwrap());
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "DROP TRIGGER candidate_origin_deleted; DROP TRIGGER candidate_product_archived;
        ALTER TABLE candidate_tasks DROP COLUMN duplicate_task_id;
        ALTER TABLE candidate_tasks DROP COLUMN closure_reason;",
    )
    .unwrap();
    conn.execute(
        "DELETE FROM schema_migrations WHERE id = ?1",
        [schema_init::candidate_closures::MIGRATION_ID],
    )
    .unwrap();
    drop(conn);
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    assert_eq!(db.get_candidate(&id).unwrap().unwrap().state, "unreviewed");
    db.delete_work_item(&origin.id).unwrap();
    assert_eq!(
        db.get_candidate(&id).unwrap().unwrap().closure_reason.as_deref(),
        Some("origins_deleted")
    );
}

#[test]
fn later_deferral_creates_candidate_and_kept_candidate_waits_for_unfinished_origin_chain() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("later-deferral-chain-gate")).unwrap();
    db.set_bg_coordinator_available(true).unwrap();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id.clone(), "Refactor parser.rs streaming");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/301' WHERE id = ?1",
            [&root.id],
        )
        .unwrap();
    let revision = db
        .create_revision(revision_input(&root.id), &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url(TEST_REPO_REMOTE_URL)
                .build(),
        )
        .unwrap();

    // Even when `reason` mentions access/credentials wording, explicit `category: later`
    // routes strictly by category (no keyword-guessing) and mentions the same file `parser.rs`
    // without colliding with its own active origin chain.
    let payload = serde_json::json!({
        "category": "later",
        "summary": "Add chunked backpressure tests in parser.rs",
        "reason": "Separate test pass after main streaming lands (needs no external credentials)",
    })
    .to_string();
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &revision.id,
                kind: boss_protocol::ProposalKind::DeferredScope,
                payload_json: &payload,
                idempotency_key: "defer-later-1",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();

    // Only root + revision exist; zero follow-up tasks created.
    assert_eq!(db.list_tasks(&product.id, None, None, false).unwrap().len(), 2);
    assert!(db.origin_gaps_for_chain(&root.id).unwrap().is_empty());

    let cand_id = outcome.proposal.applied_ref.expect("candidate id");
    let cand = db.get_candidate(&cand_id).unwrap().unwrap();
    assert_eq!(cand.state, "unreviewed");
    let origins = db.candidate_origins(&cand_id).unwrap();
    assert_eq!(origins.len(), 1);
    assert_eq!(origins[0].work_item_id, revision.id);
    assert_eq!(origins[0].chain_root_id, root.id);
    assert_eq!(
        origins[0].pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/301")
    );

    // Unreviewed deferral-origin candidate cannot bypass reviewer triage into a task.
    let accepted_task = create_test_chore_manual(&db, product.id.clone(), "Deferred: Add chunked backpressure tests");
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert!(
            !candidate_tasks::accept_candidate_in_transaction(&tx, &cand_id, &accepted_task.id).unwrap(),
            "deferral-origin candidate must not accept before reviewer triage keeps it"
        );
    }

    // Background reviewer triages the candidate with KEEP.
    let gk_event = db
        .get_active_gatekeeper_event_for_item(&revision.id)
        .unwrap()
        .expect("candidate review event enqueued");
    assert_eq!(
        gk_event.trigger_kind,
        boss_protocol::GatekeeperTriggerKind::CandidateReview
    );
    db.mark_gatekeeper_event_evaluating(&gk_event.id, Some("tok-1"))
        .unwrap()
        .unwrap();
    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: gk_event.id,
        spawn_token: "tok-1".into(),
    };
    db.resolve_gatekeeper_event(
        &binding,
        "Coherent later unit",
        boss_protocol::GatekeeperResolution::CandidateReview {
            verdict: boss_protocol::CandidateReviewVerdict::Keep,
            reason: None,
            question: None,
        },
    )
    .unwrap();
    assert_eq!(db.get_candidate(&cand_id).unwrap().unwrap().state, "kept");
    // KEEP still creates no task on its own.
    assert_eq!(db.list_tasks(&product.id, None, None, false).unwrap().len(), 3);

    // Accepting the kept candidate gates the resulting task on the unfinished origin chain root.
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert!(candidate_tasks::accept_candidate_in_transaction(&tx, &cand_id, &accepted_task.id).unwrap());
        tx.commit().unwrap();
    }
    let gated = query_task(&db.connect().unwrap(), &accepted_task.id).unwrap().unwrap();
    assert_eq!(gated.status, TaskStatus::Blocked);
    assert_eq!(gated.blocked_reason.as_deref(), Some("dependency"));
    let deps = db
        .list_dependencies_detailed(boss_protocol::ListDependenciesInput {
            work_item: accepted_task.id.clone(),
            direction: None,
        })
        .unwrap();
    assert!(
        deps.prerequisites
            .iter()
            .any(|edge| edge.id == root.id && edge.relation == crate::work_dependencies::RELATION_BLOCKS),
        "kept deferral candidate must wait on its unfinished origin chain root: {deps:?}"
    );

    // Finishing the origin chain root unblocks the accepted task.
    db.update_work_item(
        &root.id,
        WorkItemPatch {
            status: Some("done".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let unblocked = query_task(&db.connect().unwrap(), &accepted_task.id).unwrap().unwrap();
    assert_eq!(unblocked.status, TaskStatus::Todo);
    assert!(unblocked.blocked_reason.is_none());
}

#[test]
fn blocked_deferrals_record_capability_gaps_and_owner_decisions_without_creating_tasks_or_candidates() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("blocked-deferral-gaps")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Verify restart flow");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&origin.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url(TEST_REPO_REMOTE_URL)
                .build(),
        )
        .unwrap();

    // 1. Capability/environment blocker: records gap in origin history + product aggregation, dispatches nothing.
    let cap_payload = serde_json::json!({
        "category": "blocked",
        "blocker_kind": "hardware_environment",
        "unblock_condition": "Run inside an interactive macOS GUI session",
        "summary": "8 of 10 live restart window interruption verification checks remain",
        "reason": "headless worker sandbox has no GUI session",
    })
    .to_string();
    let cap_outcome = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &origin.id,
            kind: boss_protocol::ProposalKind::DeferredScope,
            payload_json: &cap_payload,
            idempotency_key: "blocked-gui",
        })
        .unwrap()
        .unwrap();
    let cap_gap_id = cap_outcome.proposal.applied_ref.unwrap();
    let cap_gap = db.origin_gap(&cap_gap_id).unwrap().unwrap();
    assert_eq!(
        cap_gap.blocker_kind,
        crate::origin_gaps::BlockerKind::HardwareEnvironment
    );
    assert!(cap_gap.question_id.is_none());

    // 2. Owner-decision blocker: opens one compact decision request on the origin, creates no task/candidate.
    let decision_payload = serde_json::json!({
        "category": "blocked",
        "blocker_kind": "owner_decision",
        "unblock_condition": "Repo owner approves writing sample fixtures to shared staging",
        "summary": "shared staging write verification",
        "reason": "requirement revised; policy choice belongs to repo owner",
        "question": {
            "text": "Allow verification runs to write sample objects to shared staging?",
            "answer_type": {"kind": "yes_no"},
            "explanation": "Context:\nStaging verification needs write permission.\nYes:\nPermit writes to shared staging.\nNo:\nKeep verification read-only.\nRecommendation:\nI recommend Yes because staging is isolated."
        }
    })
    .to_string();
    let dec_outcome = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &origin.id,
            kind: boss_protocol::ProposalKind::DeferredScope,
            payload_json: &decision_payload,
            idempotency_key: "blocked-decision",
        })
        .unwrap()
        .unwrap();
    let dec_gap_id = dec_outcome.proposal.applied_ref.unwrap();
    let dec_gap = db.origin_gap(&dec_gap_id).unwrap().unwrap();
    assert_eq!(dec_gap.blocker_kind, crate::origin_gaps::BlockerKind::OwnerDecision);
    assert!(dec_gap.question_id.is_some());

    // Zero tasks created, zero candidates created, zero new executions dispatched.
    assert_eq!(db.list_tasks(&product.id, None, None, false).unwrap().len(), 1);
    assert!(db.list_candidates(&product.id).unwrap().is_empty());
    assert_eq!(db.list_executions(Some(&origin.id)).unwrap().len(), 1);

    // Origin history shows the gaps and capability-gap aggregation counts both blocker kinds.
    let origin_after = query_task(&db.connect().unwrap(), &origin.id).unwrap().unwrap();
    assert!(origin_after.description.contains("[origin-gap]"));
    assert!(
        origin_after
            .description
            .contains("live restart window interruption verification")
    );
    let counts = db.origin_gap_counts_by_blocker_kind(&product.id).unwrap();
    assert_eq!(
        counts,
        vec![
            crate::origin_gaps::OriginGapKindCount {
                blocker_kind: crate::origin_gaps::BlockerKind::HardwareEnvironment,
                count: 1,
            },
            crate::origin_gaps::OriginGapKindCount {
                blocker_kind: crate::origin_gaps::BlockerKind::OwnerDecision,
                count: 1,
            },
        ]
    );
    let questions = db.list_operator_questions(&origin.id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
}

#[test]
fn classified_routing_off_restores_gated_followups_for_all_declarations() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("classified-routing-off-audit")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Verify restart flow");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&origin.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url(TEST_REPO_REMOTE_URL)
                .build(),
        )
        .unwrap();
    let later = serde_json::json!({
        "category": "later",
        "summary": "chunked backpressure tests",
        "reason": "separate pass after streaming lands",
        "finding": "C1",
    })
    .to_string();
    let later_outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &origin.id,
                kind: boss_protocol::ProposalKind::DeferredScope,
                payload_json: &later,
                idempotency_key: "defer-off-later",
            },
            ProposalApplyFlags::default().with_deferred_scope_classified_routing(false),
        )
        .unwrap()
        .unwrap();
    let followup_id = later_outcome.proposal.applied_ref.as_deref().unwrap();
    let followup = query_task(&db.connect().unwrap(), followup_id).unwrap().unwrap();
    assert_ne!(followup.id, origin.id);
    assert!(
        followup
            .created_via
            .starts_with(boss_protocol::CREATED_VIA_DEFERRED_SCOPE_PREFIX)
    );
    assert!(!followup.autostart);
    assert!(
        db.connect()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM deferred_scope_reviews WHERE task_id = ?1 AND verdict IS NULL)",
                [followup_id],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    );
    assert!(
        later_outcome
            .proposal
            .decision_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("Classified routing is off"))
    );

    let blocked = serde_json::json!({
        "category": "blocked",
        "blocker_kind": "access",
        "unblock_condition": "Grant the host Buildkite token",
        "summary": "live restart verification",
        "reason": "no host credentials",
    })
    .to_string();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &origin.id,
            kind: boss_protocol::ProposalKind::DeferredScope,
            payload_json: &blocked,
            idempotency_key: "defer-off-blocked",
        },
        ProposalApplyFlags::default().with_deferred_scope_classified_routing(false),
    )
    .unwrap()
    .unwrap();

    let unclassified = serde_json::json!({
        "summary": "historical remainder",
        "reason": "legacy marker without a category",
        "finding": "C2",
    })
    .to_string();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &origin.id,
            kind: boss_protocol::ProposalKind::DeferredScope,
            payload_json: &unclassified,
            idempotency_key: "defer-off-unclassified",
        },
        ProposalApplyFlags::default().with_deferred_scope_classified_routing(false),
    )
    .unwrap()
    .unwrap();

    assert_eq!(db.list_tasks(&product.id, None, None, false).unwrap().len(), 4);
    assert!(db.list_candidates(&product.id).unwrap().is_empty());
    assert!(db.origin_gaps_for_chain(&origin.id).unwrap().is_empty());
    let description = query_task(&db.connect().unwrap(), &origin.id)
        .unwrap()
        .unwrap()
        .description;
    assert!(description.contains("[deferred-scope]"));
    assert!(description.contains("chunked backpressure tests"));
    assert!(description.contains("historical remainder"));
}

#[test]
fn classified_routing_off_accepts_an_unreviewed_deferral_candidate_without_origin_chain_edges() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("classified-routing-off-accept")).unwrap();
    db.set_bg_coordinator_available(true).unwrap();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id.clone(), "Refactor parser.rs streaming");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/301' WHERE id = ?1",
            [&root.id],
        )
        .unwrap();
    let revision = db
        .create_revision(revision_input(&root.id), &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url(TEST_REPO_REMOTE_URL)
                .build(),
        )
        .unwrap();
    let payload = serde_json::json!({
        "category": "later",
        "summary": "Add chunked backpressure tests",
        "reason": "Separate test pass after streaming lands",
    })
    .to_string();
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &revision.id,
                kind: boss_protocol::ProposalKind::DeferredScope,
                payload_json: &payload,
                idempotency_key: "defer-later-off-accept",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    let cand_id = outcome.proposal.applied_ref.expect("candidate id");
    let accepted_task = create_test_chore_manual(&db, product.id.clone(), "Deferred: Add chunked backpressure tests");
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert!(
            candidate_tasks::accept_candidate_in_transaction_with_classified_routing(
                &tx,
                &cand_id,
                &accepted_task.id,
                false,
            )
            .unwrap()
        );
        tx.commit().unwrap();
    }
    let stored = db.get_candidate(&cand_id).unwrap().unwrap();
    assert_eq!(stored.state, "accepted");
    assert_eq!(stored.accepted_task_id.as_deref(), Some(accepted_task.id.as_str()));
    let deps = db
        .list_dependencies_detailed(boss_protocol::ListDependenciesInput {
            work_item: accepted_task.id.clone(),
            direction: None,
        })
        .unwrap();
    assert!(
        deps.prerequisites.is_empty(),
        "kill switch off must not add origin-chain blocks: {deps:?}"
    );
}

const OWNER_GAP_EXPLANATION: &str = "Context:\nChoose whether the blocked work may use the shared environment.\nYes:\nUse the shared environment.\nNo:\nLeave the work blocked.\nRecommendation:\nI recommend Yes because the environment is available.";

const OWNER_GAP_ENV_EXPLANATION: &str = "Context:\nChoose which environment the blocked work should use.\nStaging:\nUse staging.\nProduction:\nUse production.\nRecommendation:\nI recommend Staging because it is isolated.";

fn owner_gap_question(text: &str, explanation: &str, choices: &[&str]) -> boss_protocol::OperatorQuestion {
    boss_protocol::OperatorQuestion {
        text: text.into(),
        explanation: explanation.into(),
        answer_type: boss_protocol::OperatorAnswerType::MultipleChoice {
            choices: choices.iter().map(|choice| (*choice).to_string()).collect(),
            options: choices
                .iter()
                .map(|choice| {
                    boss_protocol::OperatorChoiceOption::new(*choice, boss_protocol::ChoiceDisposition::Resume)
                })
                .collect(),
            scope_deferral: None,
        },
    }
}

#[test]
fn retiring_an_open_owner_gap_promotes_the_next_pending_decision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("retire-origin-gap-promote")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let first_input = crate::origin_gaps::OriginGapIntake::builder()
        .source_key("decision-1")
        .origin_task_id(&origin.id)
        .blocker_kind(crate::origin_gaps::BlockerKind::OwnerDecision)
        .summary("Use staging")
        .reason("Needs an owner choice")
        .unblock_condition("Owner picks staging or production")
        .question(owner_gap_question(
            "Use the shared environment for the blocked work?",
            OWNER_GAP_EXPLANATION,
            &["Yes", "No"],
        ))
        .build();
    let first = match db.record_origin_gap(&first_input).unwrap() {
        crate::origin_gaps::OriginGapIntakeOutcome::Recorded(gap) => gap,
        other => panic!("expected new gap, got {other:?}"),
    };
    assert_eq!(first.state, "open");
    let first_question = first.question_id.clone().expect("open gap has a question");

    let mut second_input = first_input.clone();
    second_input.source_key = "decision-2".into();
    second_input.question = Some(owner_gap_question(
        "Which environment should the blocked work use?",
        OWNER_GAP_ENV_EXPLANATION,
        &["Staging", "Production"],
    ));
    let second = match db.record_origin_gap(&second_input).unwrap() {
        crate::origin_gaps::OriginGapIntakeOutcome::Recorded(gap) => gap,
        other => panic!("expected new gap, got {other:?}"),
    };
    assert_eq!(second.state, "pending");

    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        let mut pending = PendingEvents::new();
        assert!(
            crate::origin_gaps::retire_origin_gap_in_transaction(
                &mut pending,
                &tx,
                &first.id,
                "Scope disposition rejected: fix in this PR",
            )
            .unwrap()
        );
        tx.commit().unwrap();
    }

    let first_after = db.origin_gap(&first.id).unwrap().unwrap();
    assert_eq!(first_after.state, "closed");
    let withdrawn = db
        .list_operator_questions(&origin.id)
        .unwrap()
        .into_iter()
        .find(|record| record.question.id == first_question)
        .unwrap();
    assert_eq!(withdrawn.status, boss_protocol::OperatorQuestionStatus::Withdrawn);
    assert_eq!(
        withdrawn.withdrawn_reason.as_deref(),
        Some("scope_disposition_rejected")
    );
    let second_after = db.origin_gap(&second.id).unwrap().unwrap();
    assert_eq!(second_after.state, "open");
    assert!(second_after.question_id.is_some());
}

#[test]
fn retiring_a_raised_candidate_withdraws_the_owner_card_and_records_dismissal() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("retire-raised-candidate")).unwrap();
    db.set_bg_coordinator_available(true).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/91' WHERE id = ?1",
            [&origin.id],
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&origin.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url(TEST_REPO_REMOTE_URL)
                .build(),
        )
        .unwrap();
    let payload = serde_json::json!({
        "proposed_name": "Repair widget parser",
        "proposed_description": "Widget parser drops the final record",
        "rationale": "Reproduced a dropped record",
    })
    .to_string();
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &origin.id,
                kind: boss_protocol::ProposalKind::FollowupTask,
                payload_json: &payload,
                idempotency_key: "raise-retire-1",
            },
            ProposalApplyFlags {
                candidate_tasks: true,
                background_coordinator: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    let candidate_id = outcome.proposal.applied_ref.expect("stored candidate");
    let event = db.get_active_gatekeeper_event_for_item(&origin.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("reviewer"))
        .unwrap()
        .unwrap();
    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: event.id.clone(),
        spawn_token: "reviewer".into(),
    };
    db.resolve_gatekeeper_event(
        &binding,
        "Owner must choose",
        boss_protocol::GatekeeperResolution::CandidateReview {
            verdict: boss_protocol::CandidateReviewVerdict::Raise,
            reason: None,
            question: Some(Box::new(boss_protocol::OperatorQuestion {
                text: "Keep the parser repair in the later-work tray?".into(),
                explanation: OWNER_GAP_EXPLANATION.into(),
                answer_type: boss_protocol::OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    let question = db.list_operator_questions(&origin.id).unwrap().remove(0);
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        let mut pending = PendingEvents::new();
        assert!(
            crate::candidate_review::retire_candidate_review_in_transaction(
                &mut pending,
                &tx,
                &candidate_id,
                &origin.id,
                "Scope disposition rejected: fix in this PR",
            )
            .unwrap()
        );
        tx.commit().unwrap();
    }
    assert_eq!(db.get_candidate(&candidate_id).unwrap().unwrap().state, "rejected");
    let owner: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT owner_decision FROM candidate_reviews WHERE candidate_id = ?1",
            [&candidate_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner.as_deref(), Some("DISMISSED"));
    let withdrawn = db
        .list_operator_questions(&origin.id)
        .unwrap()
        .into_iter()
        .find(|record| record.question.id == question.question.id)
        .unwrap();
    assert_eq!(withdrawn.status, boss_protocol::OperatorQuestionStatus::Withdrawn);
    assert_eq!(
        withdrawn.withdrawn_reason.as_deref(),
        Some("scope_disposition_rejected")
    );
}

#[test]
fn retiring_an_accepted_candidate_leaves_it_in_place() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("retire-accepted-candidate")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Investigate records");
    let candidate_id = created(db.intake_candidate(&input(&origin, "kept-then-accepted")).unwrap());
    db.review_candidate(&candidate_id, true, None).unwrap();
    let accepted_task = create_test_chore_manual(&db, product.id.clone(), "Accepted later work");
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert!(candidate_tasks::accept_candidate_in_transaction(&tx, &candidate_id, &accepted_task.id).unwrap());
        tx.commit().unwrap();
    }
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        let mut pending = PendingEvents::new();
        assert!(
            !crate::candidate_review::retire_candidate_review_in_transaction(
                &mut pending,
                &tx,
                &candidate_id,
                &origin.id,
                "Scope disposition rejected: fix in this PR",
            )
            .unwrap()
        );
        tx.commit().unwrap();
    }
    let stored = db.get_candidate(&candidate_id).unwrap().unwrap();
    assert_eq!(stored.state, "accepted");
    assert_eq!(stored.accepted_task_id.as_deref(), Some(accepted_task.id.as_str()));
}

#[test]
fn classified_routing_off_preserves_the_major_deferral_owner_gate() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("routing-off-major-owner-gate")).unwrap();
    let product = create_test_product(&db);
    let origin = create_test_chore_manual(&db, product.id.clone(), "Verify comparison coverage");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&origin.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url(TEST_REPO_REMOTE_URL)
                .build(),
        )
        .unwrap();
    let payload =
        serde_json::json!({"summary": "8 of 10 comparison slots remain unfilled", "reason": "batch size limit"})
            .to_string();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &origin.id,
            kind: boss_protocol::ProposalKind::DeferredScope,
            payload_json: &payload,
            idempotency_key: "routing-off-major",
        },
        ProposalApplyFlags::default()
            .with_deferred_scope_classified_routing(false)
            .with_major_deferred_scope_owner_gate(true),
    )
    .unwrap()
    .unwrap();
    let questions = db.list_operator_questions(&origin.id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
    assert_eq!(db.list_tasks(&product.id, None, None, false).unwrap().len(), 1);
    assert!(db.list_candidates(&product.id).unwrap().is_empty());
}

#[test]
fn fixing_one_origin_preserves_a_shared_candidate_for_the_other_origin() {
    for review_state in ["stalled", "queued", "raise", "dismissed", "detached"] {
        let db = WorkDb::open(temp_db_path("shared-scope-retirement")).unwrap();
        let product = create_test_product(&db);
        let first = create_test_chore_manual(&db, product.id.clone(), "First importer");
        let second = create_test_chore_manual(&db, product.id.clone(), "Second importer");
        let id = created(db.intake_candidate(&input(&first, "deferred-scope:first")).unwrap());
        assert_eq!(
            db.intake_candidate(&input(&second, "deferred-scope:second")).unwrap(),
            CandidateIntakeOutcome::Merged(id.clone())
        );
        db.set_deferred_scope_classified_routing(true).unwrap();
        let notices = db.get_work_tree(&product.id).unwrap().attention_items;
        assert!(
            notices
                .iter()
                .any(|notice| notice.work_item_id.as_deref() == Some(&first.id))
        );
        assert!(
            notices
                .iter()
                .any(|notice| notice.work_item_id.as_deref() == Some(&second.id))
        );
        {
            let mut conn = db.connect().unwrap();
            let tx = conn.transaction().unwrap();
            tx.execute(
                "INSERT INTO candidate_reviews(candidate_id, attempts, stalled_at) VALUES (?1, 8, '1')",
                [&id],
            )
            .unwrap();
            if review_state != "stalled" {
                let anchor = if matches!(review_state, "dismissed" | "detached") {
                    &first
                } else {
                    &second
                };
                let event = boss_protocol::GatekeeperEvent::builder()
                    .id("shared-review")
                    .work_item_id(&anchor.id)
                    .product_id(&product.id)
                    .execution_id("")
                    .trigger_kind(boss_protocol::GatekeeperTriggerKind::CandidateReview)
                    .original_payload_json("{}")
                    .task_snapshot_updated_at(&anchor.updated_at)
                    .task_description_sha256(crate::gatekeeper::task_description_sha256(&anchor.description))
                    .state(boss_protocol::GatekeeperEventState::Queued)
                    .created_at("1")
                    .build();
                crate::gatekeeper::insert_gatekeeper_event_row(&tx, &event).unwrap();
                tx.execute(
                    "UPDATE candidate_reviews SET event_id = ?2 WHERE candidate_id = ?1",
                    params![id, event.id],
                )
                .unwrap();
            }
            for origin in [&first.id, &second.id] {
                tx.execute(
                    "INSERT INTO work_attention_items(id, work_item_id, kind, status, title, body_markdown, created_at)
                VALUES (?1, ?1, 'candidate_review_stalled', 'open', 'Review stalled', 'Retry review', '1')",
                    [origin],
                )
                .unwrap();
            }
            if matches!(review_state, "raise" | "dismissed" | "detached") {
                let anchor = if review_state == "raise" { &second } else { &first };
                tx.execute("INSERT INTO operator_questions(id, work_item_id, gatekeeper_event_id, question_json, status, created_at, question_kind)
                VALUES ('shared-question', ?1, 'shared-review', ?2, 'open', '1', 'candidate_review')", params![anchor.id, serde_json::to_string(&boss_protocol::OperatorQuestion {
                    text: "Keep this later work?".into(), explanation: "Choose whether to keep it".into(),
                    answer_type: boss_protocol::OperatorAnswerType::YesNo,
                }).unwrap()]).unwrap();
                tx.execute(
                    "UPDATE candidate_reviews SET verdict = 'RAISE', owner_decision = ?2 WHERE candidate_id = ?1",
                    params![
                        id,
                        if review_state == "dismissed" {
                            Some("DISMISSED")
                        } else {
                            None
                        }
                    ],
                )
                .unwrap();
            }
            if review_state == "dismissed" {
                tx.execute("UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'dismissed' WHERE id = 'shared-question'", []).unwrap();
            }
            crate::deferred_scope_tracking::refresh_notice(&tx, &first.id).unwrap();
            crate::deferred_scope_tracking::refresh_notice(&tx, &second.id).unwrap();
            assert!(
                crate::candidate_review::retire_candidate_review_in_transaction(
                    &mut PendingEvents::new(),
                    &tx,
                    &id,
                    &first.id,
                    "Fix in the first PR",
                )
                .unwrap()
            );
            let notice_open = |origin: &str| {
                tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_attention_items WHERE work_item_id = ?1 AND kind = 'deferred_scope_candidate_notice' AND status = 'open')",
            [origin], |row| row.get::<_, bool>(0),
        ).unwrap()
            };
            assert!(!notice_open(&first.id));
            assert!(notice_open(&second.id));
            let attempts: Option<i64> = tx
                .query_row(
                    "SELECT attempts FROM candidate_reviews WHERE candidate_id = ?1",
                    [&id],
                    |row| row.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(attempts, if review_state == "detached" { None } else { Some(8) });
            if matches!(review_state, "raise" | "dismissed" | "detached") {
                let status: String = tx
                    .query_row(
                        "SELECT status FROM operator_questions WHERE id = 'shared-question'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    status,
                    if matches!(review_state, "detached" | "dismissed") {
                        "withdrawn"
                    } else {
                        "open"
                    }
                );
            }
            if review_state == "dismissed" {
                let decision: String = tx
                    .query_row(
                        "SELECT owner_decision FROM candidate_reviews WHERE candidate_id = ?1",
                        [&id],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(decision, "DISMISSED");
            }
            if review_state == "queued" {
                let state: String = tx
                    .query_row(
                        "SELECT state FROM gatekeeper_events WHERE id = 'shared-review'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(state, "queued");
            }
            for (origin, expected) in [(&first.id, "resolved"), (&second.id, "open")] {
                let status: String = tx
                    .query_row(
                        "SELECT status FROM work_attention_items WHERE id = ?1",
                        [origin],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(status, expected);
            }
            tx.commit().unwrap();
        }
        let product_notices = db.get_work_tree(&product.id).map(|tree| tree.attention_items).unwrap();
        assert!(
            !product_notices
                .iter()
                .any(|notice| notice.work_item_id.as_deref() == Some(&first.id))
        );
        assert!(
            product_notices
                .iter()
                .any(|notice| notice.work_item_id.as_deref() == Some(&second.id))
        );
        assert_eq!(db.get_candidate(&id).unwrap().unwrap().state, "unreviewed");
        let origins = db.candidate_origins(&id).unwrap();
        assert_eq!(origins.len(), 1);
        assert_eq!(origins[0].work_item_id, second.id);
        assert_eq!(
            db.intake_candidate(&input(&second, "deferred-scope:again")).unwrap(),
            CandidateIntakeOutcome::Merged(id)
        );
    }
}

#[test]
fn owner_rejection_clears_all_shared_deferred_scope_notices() {
    let db = WorkDb::open(temp_db_path("owner-reject-shared-notices")).unwrap();
    let product = create_test_product(&db);
    let first = create_test_chore_manual(&db, product.id.clone(), "First importer");
    let second = create_test_chore_manual(&db, product.id.clone(), "Second importer");
    let id = created(db.intake_candidate(&input(&first, "deferred-scope:first")).unwrap());
    db.intake_candidate(&input(&second, "deferred-scope:second")).unwrap();
    db.set_deferred_scope_classified_routing(true).unwrap();
    for origin in [&first.id, &second.id] {
        assert!(
            db.get_work_tree(&product.id)
                .unwrap()
                .attention_items
                .iter()
                .any(|notice| {
                    notice.kind == "deferred_scope_candidate_notice" && notice.work_item_id.as_ref() == Some(origin)
                })
        );
    }
    db.reject_candidate(&id, None).unwrap();
    assert!(!db.get_work_tree(&product.id).unwrap().attention_items.iter().any(|notice| {
        notice.kind == "deferred_scope_candidate_notice"
            && matches!(notice.work_item_id.as_ref(), Some(origin) if origin == &first.id || origin == &second.id)
    }));
    db.restore_candidate(&id).unwrap();
    for origin in [&first.id, &second.id] {
        assert!(
            db.get_work_tree(&product.id)
                .unwrap()
                .attention_items
                .iter()
                .any(|notice| {
                    notice.kind == "deferred_scope_candidate_notice" && notice.work_item_id.as_ref() == Some(origin)
                }),
            "restoring rejected candidate must restore origin notice on {origin}"
        );
    }
}
