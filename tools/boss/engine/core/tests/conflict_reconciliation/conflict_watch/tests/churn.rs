use super::helpers::*;
use boss_work_db::WorkDbTestCreators;
use boss_work_db_fixtures::WorkDbFixtures;

// ----- Phase 6 #16: churn guard -----

#[tokio::test]
async fn churn_guard_pre_abandons_fourth_attempt_in_window() {
    // Phase 6 #16 acceptance: 4 conflict-resolve cycles in <1h →
    // 4th attempt is abandoned with `churn_threshold_exceeded`.
    // We exercise the WorkDb insert path directly so the test
    // doesn't need to thread through a full worker-spawn cycle.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/700";
    let (product, chore) = make_in_review(&db, "C-churn", pr);
    // Move parent into blocked so the insert path's task-side
    // stamp matches its WHERE guard for the live attempts.
    db.mark_chore_blocked_merge_conflict(&chore, pr).unwrap();

    // First three attempts inside the window go live.
    let make_input = |sha: &str| crate::work::ConflictResolutionInsertInput {
        product_id: product.clone(),
        work_item_id: chore.clone(),
        pr_url: pr.into(),
        pr_number: 700,
        head_branch: "feature".into(),
        base_branch: "main".into(),
        base_sha_at_trigger: Some(sha.into()),
        head_sha_before: Some("head".into()),
    };
    let a1 = db.insert_conflict_resolution(make_input("sha-1")).unwrap().unwrap();
    let a2 = db.insert_conflict_resolution(make_input("sha-2")).unwrap().unwrap();
    let a3 = db.insert_conflict_resolution(make_input("sha-3")).unwrap().unwrap();
    // A newer attempt retires older pending ones, so only the latest is
    // live; the superseded rows still count against the churn budget.
    let a3_row = db.get_conflict_resolution(&a3.id).unwrap().unwrap();
    assert_eq!(
        a3_row.status, "pending",
        "the newest of the first three attempts must be live"
    );
    assert!(a3_row.failure_reason.is_none());
    for id in [&a1.id, &a2.id] {
        let row = db.get_conflict_resolution(id).unwrap().unwrap();
        assert_eq!(row.status, "abandoned", "older pending attempts are superseded");
        assert_eq!(row.failure_reason.as_deref(), Some("superseded_by_newer_attempt"));
    }

    // Fourth attempt — same hour — trips the guard.
    let a4 = db.insert_conflict_resolution(make_input("sha-4")).unwrap().unwrap();
    assert_eq!(
        a4.status, "abandoned",
        "fourth attempt inside the window must be pre-abandoned",
    );
    assert_eq!(
        a4.failure_reason.as_deref(),
        Some("churn_threshold_exceeded"),
        "failure_reason must record the guard",
    );
    assert!(
        a4.finished_at.is_some(),
        "pre-abandoned attempt must carry finished_at so it's terminal",
    );

    // A pre-abandoned row supersedes nothing: a3 must stay live.
    assert_eq!(
        db.get_conflict_resolution(&a3.id).unwrap().unwrap().status,
        "pending",
        "a churn-tripped insert must not retire the prior live attempt",
    );
    // The blocked card points at the terminal attempt explaining why
    // remediation stopped, rather than an earlier pending attempt.
    match db.get_work_item(&chore).unwrap() {
        crate::work::WorkItem::Chore(t) => {
            assert_eq!(
                t.blocked_attempt_id.as_deref(),
                Some(a4.id.as_str()),
                "blocked_attempt_id must identify the surfaced terminal reason",
            );
            assert_eq!(t.status, TaskStatus::Blocked);
            assert_eq!(t.blocked_reason.as_deref(), Some("merge_conflict"));
            assert!(
                t.blocked_detail
                    .as_deref()
                    .unwrap()
                    .contains("repeated unsuccessful attempts")
            );
        }
        other => panic!("expected chore, got {other:?}"),
    }
    let attention = db.list_attention_items_for_work_item(&chore).unwrap();
    assert_eq!(attention.len(), 1);
    assert!(attention[0].body_markdown.contains("repeated unsuccessful attempts"));
}

#[tokio::test]
async fn churn_guard_does_not_count_attempts_older_than_window() {
    // The guard's window is rolling-1h. Back-date three attempts
    // to > 1h ago and a brand-new fourth must go live.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/701";
    let (product, chore) = make_in_review(&db, "C-churn-rollover", pr);
    db.mark_chore_blocked_merge_conflict(&chore, pr).unwrap();
    let make_input = |sha: &str| crate::work::ConflictResolutionInsertInput {
        product_id: product.clone(),
        work_item_id: chore.clone(),
        pr_url: pr.into(),
        pr_number: 701,
        head_branch: "feature".into(),
        base_branch: "main".into(),
        base_sha_at_trigger: Some(sha.into()),
        head_sha_before: Some("head".into()),
    };
    let a1 = db.insert_conflict_resolution(make_input("sha-1")).unwrap().unwrap();
    let a2 = db.insert_conflict_resolution(make_input("sha-2")).unwrap().unwrap();
    let a3 = db.insert_conflict_resolution(make_input("sha-3")).unwrap().unwrap();
    // Push all three outside the 1h window (3700s > 3600s).
    for id in [&a1.id, &a2.id, &a3.id] {
        rewind_attempt_created_at(&db_path, id, 3_700);
    }

    let a4 = db.insert_conflict_resolution(make_input("sha-4")).unwrap().unwrap();
    assert_eq!(
        a4.status, "pending",
        "older-than-window attempts must not contribute to the guard",
    );
}

#[tokio::test]
async fn churn_abandoned_attempt_spawns_no_revision() {
    // The 4th conflict in the rolling window is pre-abandoned by the
    // churn guard; the producer's `status == 'pending'` guard means it
    // gets no revision (the cap is enforced before create).
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/32";
    let (product, chore) = make_in_review(&db, "C-rev-churn", pr);

    // Three prior attempts in the window arm the guard. Plant them while
    // the chore is still `in_review` so the producer's primary flip path
    // (not the re-arm short-circuit) reaches the insert for the fourth.
    for sha in ["s1", "s2", "s3"] {
        db.insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.into(),
            pr_number: 32,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some(sha.into()),
            head_sha_before: Some("head".into()),
        })
        .unwrap();
    }

    let pub_ = Arc::new(RecordingPublisher::default());
    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        // probe base is "abc123" — a fourth distinct sha in the window.
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;

    let fourth = db
        .list_conflict_resolutions(None, &[], Some(&chore), None)
        .unwrap()
        .into_iter()
        .find(|r| r.base_sha_at_trigger.as_deref() == Some("abc123"))
        .expect("fourth attempt row must exist");
    assert_eq!(fourth.status, "abandoned");
    assert_eq!(fourth.failure_reason.as_deref(), Some("churn_threshold_exceeded"),);
    assert!(
        fourth.revision_task_id.is_none(),
        "churn-abandoned attempt must spawn no revision",
    );
    // Churn cap = no fix vehicle → parent must be blocked (human-attention terminal).
    let (status, reason) = chore_status(&db, &chore);
    assert_eq!(
        status,
        TaskStatus::Blocked,
        "churn cap exhausted: parent must be blocked"
    );
    assert_eq!(reason.as_deref(), Some("merge_conflict"));
}

#[tokio::test]
async fn conflict_watch_does_not_supersede_or_churn_abandon_revision_resumed_by_human() {
    use crate::work::SubmitWorkerProposalInput;
    use boss_protocol::{OperatorAnswer, ProposalKind};
    use serde_json::json;

    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/255";
    let (product, chore) = make_in_review(&db, "C-resumed-rev", pr);

    db.record_merge_intent(&chore, pr, Some("head456")).unwrap();

    // Plant two prior superseded conflict attempts in the same 1h window so the
    // next detection spawns the 3rd attempt (meaning a spurious supersession +
    // 4th insert would immediately trip CHURN_GUARD_THRESHOLD = 3).
    for sha in ["s1", "s2"] {
        let earlier = db
            .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
                product_id: product.clone(),
                work_item_id: chore.clone(),
                pr_url: pr.into(),
                pr_number: 255,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some(sha.into()),
                head_sha_before: Some("head456".into()),
            })
            .unwrap()
            .unwrap();
        db.abandon_conflict_resolution_for_supersede(&earlier.id, "superseded_stale_head")
            .unwrap();
    }

    // 3rd attempt spawns a conflict revision via conflict_watch.
    let pub_ = Arc::new(RecordingPublisher::default());
    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;

    let active_attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("3rd attempt must be active");
    let rev_id = active_attempt
        .revision_task_id
        .clone()
        .expect("3rd attempt must spawn a conflict revision");

    // Step 1: The conflict worker rebases, preserves commit `6926ed00`, and fails
    // on a dangling `bin/checkleft` symlink in the push hook (`worker_failed`, `autostart = 0`).
    let worker_exec = db.list_executions(Some(&rev_id)).unwrap().pop().unwrap_or_else(|| {
        db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&rev_id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .preferred_workspace_id("ws-255")
                .pr_url(pr)
                .build(),
        )
        .unwrap()
    });
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions
            SET status = 'running',
                preferred_workspace_id = 'ws-255',
                cube_workspace_id = 'ws-255',
                preserved_commit_id = '6926ed00'
          WHERE id = ?1",
        rusqlite::params![worker_exec.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active', autostart = 0 WHERE id = ?1",
        rusqlite::params![rev_id],
    )
    .unwrap();
    drop(conn);
    db.record_worker_failure(&worker_exec.id, "bin/checkleft: dangling symlink")
        .unwrap();

    // Step 2: Progression (`S13_revision_chain`) diagnoses the broken symlink and
    // asks the human to `resume` or `park`.
    let prog = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&rev_id)
                .kind(ExecutionKind::Progression)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.capture_progression_neighbourhood(&prog.id).unwrap();
    db.record_progression_episode(&prog.id, "fp-255", "S13_revision_chain")
        .unwrap();
    let payload = json!({
        "outcome": "blocked",
        "summary": "Waiting on external repair before retrying",
        "criterion": "1",
        "question": {
            "text": "The checkleft shim failed on this machine. What should happen next?",
            "answer_type": {
                "kind": "multiple_choice",
                "choices": ["Resume conflict revision", "Park this item"],
                "options": [
                    {"label": "Resume conflict revision", "disposition": "resume"},
                    {"label": "Park this item", "disposition": "park"}
                ]
            },
            "explanation": "Context:\nThe revision failed before pushing.\nRecommendation:\nResume once repaired."
        }
    })
    .to_string();
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &prog.id,
            work_item_id: &rev_id,
            kind: ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: "prog-255",
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        submitted.proposal.state,
        boss_protocol::ProposalState::Applied,
        "decision_reason={:?}",
        submitted.proposal.decision_reason
    );
    db.finish_progression_declared(&prog.id).unwrap();

    // Step 3: Human answers `resume`.
    let answer_outcome = db
        .answer_operator_question(
            &rev_id,
            OperatorAnswer::MultipleChoice {
                value: "Resume conflict revision".into(),
            },
        )
        .unwrap();
    assert!(
        answer_outcome.minted_execution,
        "answering resume must mint a ready execution"
    );

    // Step 4: One minute later, `conflict_watch` polls the PR. It must NOT treat
    // the resumed revision as dead, must NOT archive it, and must NOT create/abandon
    // a 4th conflict_resolutions attempt.
    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;

    let rev_after = task(&db, &rev_id);
    assert_eq!(
        rev_after.status,
        TaskStatus::Todo,
        "resumed conflict revision must stay live in todo, not be archived by conflict_watch"
    );
    assert!(rev_after.deleted_at.is_none());
    assert!(rev_after.archived_at.is_none());

    let attempts = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(
        attempts.len(),
        3,
        "no 4th replacement attempt may be minted while the resumed revision is queued"
    );
    assert_eq!(
        db.get_conflict_resolution(&active_attempt.id).unwrap().unwrap().status,
        "pending"
    );
    let open_stopped: Vec<_> = db
        .list_attention_items_for_work_item(&chore)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == crate::work::CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND && a.status == "open")
        .collect();
    assert!(
        open_stopped.is_empty(),
        "conflict_remediation_stopped attention must not fire when the human-resumed revision is running/queued"
    );
}

#[tokio::test]
async fn genuinely_dead_fourth_attempt_clears_in_progress_flag_and_surfaces_needs_human() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/258";
    let (product, chore) = make_in_review(&db, "C-dead-stop-card", pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'conflicting', ci_required_state = 'success' WHERE id = ?1",
            [&chore],
        )
        .unwrap();
    db.record_merge_intent(&chore, pr, Some("head456")).unwrap();
    db.start_merge_conflict_resolution(&chore, pr, "main").unwrap();

    // Attempt 1 (`s1`) spawned a conflict revision (`stray_rev`) that was still draining when
    // `s1` was superseded, and then stopped idle (`todo, autostart = 0` with a failed execution).
    let first_earlier = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.into(),
            pr_number: 258,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("s1".into()),
            head_sha_before: Some("head000".into()),
        })
        .unwrap()
        .unwrap();
    let stray_rev = db
        .fixture_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&chore)
                .description("Stray superseded conflict revision")
                .created_via(format!(
                    "{}{}",
                    boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
                    first_earlier.id
                ))
                .force_duplicate(true)
                .build(),
            &open_checker(),
        )
        .unwrap();
    db.set_conflict_resolution_revision_task_id(&first_earlier.id, &stray_rev.id)
        .unwrap();
    db.abandon_conflict_resolution_for_supersede(&first_earlier.id, "superseded_stale_head")
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1",
        [&stray_rev.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'todo', autostart = 0 WHERE id = ?1",
        [&stray_rev.id],
    )
    .unwrap();
    drop(conn);

    let second_earlier = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.into(),
            pr_number: 258,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("s2".into()),
            head_sha_before: Some("head456".into()),
        })
        .unwrap()
        .unwrap();
    db.abandon_conflict_resolution_for_supersede(&second_earlier.id, "superseded_stale_head")
        .unwrap();

    let pub_ = Arc::new(RecordingPublisher::default());
    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert_eq!(
        task(&db, &stray_rev.id).status,
        TaskStatus::Archived,
        "dead conflict revision of an already-superseded attempt must be closed on conflict detection"
    );

    let active_attempt = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
    let rev_id = active_attempt.revision_task_id.unwrap();

    // Simulate the 3rd attempt's worker failing with NO human resume.
    let worker_exec = db.list_executions(Some(&rev_id)).unwrap().pop().unwrap_or_else(|| {
        db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&rev_id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .pr_url(pr)
                .build(),
        )
        .unwrap()
    });
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            rusqlite::params![worker_exec.id],
        )
        .unwrap();
    db.record_worker_failure(&worker_exec.id, "unresolved semantic conflict")
        .unwrap();
    // Put parent in blocked: merge_conflict before the 4th detection pass to exercise
    // the pre-blocked re-arm path where task_flipped_to_blocked is false.
    db.mark_chore_blocked_merge_conflict(&chore, pr).unwrap();
    pub_.events.lock().await.clear();

    let transitioned = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(
        transitioned,
        "superseding dead revision into churn stop must report transition"
    );
    assert!(
        !pub_.events.lock().await.is_empty(),
        "conflict_watch must publish work_item_changed when superseding into churn stop on an already-blocked parent"
    );

    let archived_rev = task(&db, &rev_id);
    assert_eq!(archived_rev.status, TaskStatus::Archived);

    let parent = match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_eq!(parent.status, TaskStatus::InReview);
    assert_eq!(parent.merge_queue_state.as_deref(), Some("merge_requested"));
    let (WorkItem::Chore(stored) | WorkItem::Task(stored)) = db.get_work_item_for_merge_readiness(&chore).unwrap()
    else {
        panic!("expected chore")
    };
    assert_eq!(stored.status, TaskStatus::Blocked);
    assert_eq!(parent.blocked_reason.as_deref(), Some("merge_conflict"));
    assert!(
        !parent.has_in_progress_revision,
        "archived revision must not leave has_in_progress_revision = true"
    );
    let blocking = parent.merge_blocking_state.expect("must have merge_blocking_state");
    assert_eq!(blocking.kind, boss_protocol::MERGE_BLOCKING_KIND_CONFLICT);
    assert!(blocking.badge_label.contains("fix failed"), "{}", blocking.badge_label);
    let stopped_attentions: Vec<_> = db
        .list_attention_items_for_work_item(&chore)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == crate::work::CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND && a.status == "open")
        .collect();
    assert_eq!(
        stopped_attentions.len(),
        1,
        "conflict_remediation_stopped attention must still fire for genuinely repeated failed resolutions"
    );

    // If a human now explicitly resets the conflict churn watermark, conflict_watch re-arms
    // past the prior failed/abandoned attempts, spawns a fresh conflict revision, and does not
    // re-open `conflict_remediation_stopped`.
    assert!(db.record_human_conflict_churn_reset(&chore).unwrap());
    let rearmed = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(rearmed, "conflict_watch must re-arm after explicit human churn reset");
    let fresh_active = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("fresh attempt must be active after human reset");
    assert!(fresh_active.revision_task_id.is_some());
    let open_after_reset: Vec<_> = db
        .list_attention_items_for_work_item(&chore)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == crate::work::CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND && a.status == "open")
        .collect();
    assert!(open_after_reset.is_empty());
}

#[tokio::test]
async fn conflict_watch_rearms_waived_failed_attempt_after_real_operator_answer() {
    use crate::work::SubmitWorkerProposalInput;
    use boss_protocol::{OperatorAnswer, ProposalKind};
    use serde_json::json;

    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/259";
    let (product, chore) = make_in_review(&db, "C-waived-failed-rearm", pr);
    db.mark_chore_blocked_merge_conflict(&chore, pr).unwrap();

    // Latest attempt for the PR's current (base_sha="abc123", head_sha="head456") is `failed`,
    // which holds the UNIQUE key and normally stops conflict_watch from re-arming at the same SHAs.
    let failed_attempt = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.into(),
            pr_number: 259,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("abc123".into()),
            head_sha_before: Some("head456".into()),
        })
        .unwrap()
        .unwrap();
    db.mark_conflict_resolution_failed(&failed_attempt.id, "push_hook_failed")
        .unwrap();
    assert!(
        !db.is_conflict_attempt_waived_by_human_resume(&failed_attempt.id)
            .unwrap()
    );

    // Progression files a real Resume/Park card on the blocked root, and the human answers Resume.
    let prog = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore)
                .kind(ExecutionKind::Progression)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.capture_progression_neighbourhood(&prog.id).unwrap();
    db.record_progression_episode(&prog.id, "fp-waived-259", "S13_revision_chain")
        .unwrap();
    let payload = json!({
        "outcome": "blocked",
        "summary": "Push hook failed; waiting for repair before retrying conflict resolution",
        "criterion": "1",
        "question": {
            "text": "The push hook failed on this host. Retry conflict resolution now?",
            "answer_type": {
                "kind": "multiple_choice",
                "choices": ["Retry conflict resolution", "Park this item"],
                "options": [
                    {"label": "Retry conflict resolution", "disposition": "resume"},
                    {"label": "Park this item", "disposition": "park"}
                ]
            },
            "explanation": "Context:\nConflict resolution failed on the host push hook.\nRecommendation:\nRetry once repaired."
        }
    })
    .to_string();
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &prog.id,
            work_item_id: &chore,
            kind: ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: "prog-waived-259",
        })
        .unwrap()
        .unwrap();
    assert_eq!(submitted.proposal.state, boss_protocol::ProposalState::Applied);
    db.finish_progression_declared(&prog.id).unwrap();

    db.answer_operator_question(
        &chore,
        OperatorAnswer::MultipleChoice {
            value: "Retry conflict resolution".into(),
        },
    )
    .unwrap();
    assert!(
        db.is_conflict_attempt_waived_by_human_resume(&failed_attempt.id)
            .unwrap(),
        "real human Resume answer on a conflict-blocked root must waive the prior failed attempt"
    );

    // Put the root back in `blocked: merge_conflict` with the same failed attempt as latest so
    // `on_conflict_detected` enters the blocked-parent re-arm path and hits the waived-terminal branch.
    db.mark_chore_blocked_merge_conflict(&chore, pr).unwrap();

    let pub_ = Arc::new(RecordingPublisher::default());
    let rearmed = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(
        rearmed,
        "conflict_watch must re-arm past a failed attempt waived by a real operator answer"
    );

    // The prior failed attempt retains its status/failure_reason history while its UNIQUE slot was released.
    let prior_after = db.get_conflict_resolution(&failed_attempt.id).unwrap().unwrap();
    assert_eq!(prior_after.status, "failed");
    assert_eq!(prior_after.failure_reason.as_deref(), Some("push_hook_failed"));
    assert!(prior_after.base_sha_at_trigger.is_none());

    let fresh_active = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("fresh attempt must be active at the same base/head SHAs");
    assert_ne!(fresh_active.id, failed_attempt.id);
    assert!(fresh_active.revision_task_id.is_some());
}
