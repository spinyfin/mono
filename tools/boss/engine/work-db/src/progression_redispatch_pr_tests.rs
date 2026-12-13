use super::*;

#[test]
fn blocked_root_redispatch_continues_the_conflicting_pr_once() {
    let fx = fx();
    let item = fx.pr_item("Conflicting PR", "success");
    let pr_url = fx.task(&item).pr_url;
    fx.sql(&format!(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'merge_conflict',
         pr_mergeable_state = 'CONFLICTING' WHERE id = '{item}'"
    ));
    let run = fx.run(&item, FINGERPRINT, "S5_merge_conflict");
    let execution_id = fx.applied(
        &run,
        ProposalKind::Redispatch,
        json!({"brief_addendum": "Resolve the conflict on the existing PR."}),
    );
    let execution = fx.db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.kind, ExecutionKind::RevisionImplementation);
    assert_eq!(execution.status, ExecutionStatus::Ready);
    assert_eq!(execution.pr_url, pr_url);
    let revision = fx.task(&execution.work_item_id);
    assert_eq!(revision.kind, TaskKind::Revision);
    assert_eq!(revision.parent_task_id.as_deref(), Some(item.as_str()));
    assert!(revision.pr_url.is_none());
    assert!(
        revision
            .description
            .contains("Resolve the conflict on the existing PR.")
    );
    assert_eq!(fx.task(&item).pr_url, pr_url);
    assert_eq!(fx.actor(&revision.id), LAST_STATUS_ACTOR_PROGRESSION);
    assert_eq!(fx.created_via(&execution_id), Some(format!("progression:{run}")));
    assert!(fx.executions(&item).is_empty());
    assert_eq!(fx.executions(&revision.id).len(), 1);

    let second = fx.run(&item, "fp-2", "S5_merge_conflict");
    let refusal = fx.refused(&second, ProposalKind::Redispatch, json!({}));
    assert!(refusal.contains("redispatch"), "{refusal}");
    let children: i64 = fx
        .db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM tasks WHERE parent_task_id = ?1", [&item], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(children, 1);
    assert_eq!(fx.executions(&revision.id).len(), 1);

    fx.sql(&format!(
        "UPDATE work_executions SET status = 'completed' WHERE id = '{execution_id}';
         UPDATE tasks SET status = 'done' WHERE id = '{}'",
        revision.id
    ));
    let third = fx.run(&item, "fp-3", "S5_merge_conflict");
    let next = fx.applied(&third, ProposalKind::Redispatch, json!({}));
    assert_ne!(
        next, execution_id,
        "completed revision work resets the redispatch bound"
    );
    assert_eq!(fx.db.get_execution(&next).unwrap().pr_url, pr_url);
}

#[test]
fn blocked_pr_redispatch_refuses_closed_and_merged_prs_atomically() {
    for state in [PrOpenState::ClosedUnmerged, PrOpenState::Merged] {
        let mut fx = fx();
        let item = fx.pr_item("Closed PR", "success");
        fx.fail(&item, "declared_blocked");
        let before = fx.task(&item);
        let run = fx.run(&item, FINGERPRINT, STUCK);
        fx.checker = FakePrStateChecker::always(state);
        fx.refused(&run, ProposalKind::Redispatch, json!({"brief_addendum": "Retry"}));
        assert_eq!(fx.task(&item).description, before.description);
        assert_eq!(fx.task(&item).pr_url, before.pr_url);
        assert!(fx.executions(&item).is_empty());
        assert!(fx.actions(&item).is_empty());
        let children: i64 = fx
            .db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM tasks WHERE parent_task_id = ?1", [&item], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(children, 0);
    }
}

#[test]
fn blocked_pr_redispatch_sequences_behind_an_existing_writer() {
    let fx = fx();
    let item = fx.pr_item("Busy PR", "success");
    fx.fail(&item, "declared_blocked");
    let existing = fx.revision_of(&item, "Existing writer", "active");
    let run = fx.run(&item, FINGERPRINT, STUCK);
    let next = fx.applied(&run, ProposalKind::Redispatch, json!({}));
    let execution = fx.db.get_execution(&next).unwrap();
    assert_eq!(execution.status, ExecutionStatus::WaitingDependency);
    assert_eq!(execution.pr_url, fx.task(&item).pr_url);
    assert!(
        crate::work_dependencies::query_edge(&fx.db.connect().unwrap(), &execution.work_item_id, &existing, "blocks")
            .unwrap()
            .is_some()
    );
}

#[test]
fn in_review_revision_redispatch_reviews_the_chain_roots_pr() {
    let fx = fx();
    let root = fx.pr_item("PR owner", "success");
    let root_pr = fx.task(&root).pr_url.expect("the chain root owns the PR");
    let revision = fx.revision_of(&root, "CI fix", "in_review");
    assert!(fx.task(&revision).pr_url.is_none(), "a revision never owns a PR");
    let run = fx.run(&revision, FINGERPRINT, STUCK);

    let execution_id = fx.applied(&run, ProposalKind::Redispatch, json!({}));

    let execution = fx.db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.kind, ExecutionKind::PrReview);
    assert_eq!(execution.work_item_id, revision);
    assert_eq!(
        fx.db.pr_url_for_review(&fx.db.get_work_item(&revision).unwrap()),
        Some(root_pr.clone())
    );
    assert_eq!(
        fx.task(&revision).pr_url,
        None,
        "the revision is not given a PR of its own"
    );
    assert_eq!(fx.task(&root).pr_url.as_deref(), Some(root_pr.as_str()));
}

#[test]
fn in_review_revision_redispatch_refuses_when_the_chain_roots_pr_is_closed() {
    let mut fx = fx();
    let root = fx.pr_item("PR owner", "success");
    let revision = fx.revision_of(&root, "CI fix", "in_review");
    let run = fx.run(&revision, FINGERPRINT, STUCK);
    fx.checker = FakePrStateChecker::always(PrOpenState::ClosedUnmerged);

    fx.refused(&run, ProposalKind::Redispatch, json!({}));

    assert!(fx.executions(&revision).is_empty());
    assert!(fx.actions(&revision).is_empty());
}

/// Seed the exact retained merge-queue CI reconciliation shape:
/// parent `in_review` without `blocked_reason`, `ci_required_state = 'fail'`,
/// active merge authorization on `head_sha`, pending `merge_queue_rebounce`
/// remediation, and its automatic `ci-fix:` revision parked in backlog
/// (`todo`, `autostart = 0`) after a cancelled implementation.
struct StalledMergeQueueRemediation {
    parent: String,
    ci_fix: String,
    attempt_id: String,
    merge_intent: boss_protocol::MergeIntent,
}

impl StalledMergeQueueRemediation {
    fn pr_url(&self) -> &str {
        &self.merge_intent.pr_url
    }

    fn head_sha(&self) -> &str {
        self.merge_intent
            .approved_head_sha
            .as_deref()
            .expect("approved head sha set")
    }
}

fn seed_stalled_merge_queue_remediation(fx: &Fx) -> StalledMergeQueueRemediation {
    let head_sha = "02b788cc3c7c1fd3c891842799f6a80093838c30".to_owned();
    let parent = fx.pr_item("Merge-queue stalled PR", "fail");
    let pr_url = fx.task(&parent).pr_url.expect("pr_item binds a PR");
    let merge_intent = fx.db.record_merge_intent(&parent, &pr_url, Some(&head_sha)).unwrap();
    fx.sql(&format!(
        "UPDATE tasks SET pr_head_sha = '{head_sha}', pr_mergeable_state = 'mergeable' WHERE id = '{parent}'"
    ));
    let attempt = fx
        .db
        .insert_ci_remediation_with_queue_base(
            CiRemediationInsertInput {
                product_id: fx.product.clone(),
                work_item_id: parent.clone(),
                pr_url: pr_url.clone(),
                pr_number: 4355,
                head_branch: "feature".into(),
                head_sha_at_trigger: format!("mq:{head_sha}"),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: json!([{
                    "name": "buildkite/mono/bazel-build-test",
                    "conclusion": "FAILURE",
                    "target_url": "https://buildkite.com/flunge/mono/builds/32631#failed-job"
                }])
                .to_string(),
                failure_kind: "merge_queue_rebounce".into(),
                before_commit_sha: Some("a".repeat(40)),
            },
            Some(&"b".repeat(40)),
        )
        .unwrap()
        .unwrap();
    let ci_fix = fx.revision_of(&parent, "Fix failing CI: bazel-build-test", "todo");
    fx.sql(&format!(
        "UPDATE tasks SET autostart = 0, created_via = 'ci-fix:{}', last_status_actor = 'engine' WHERE id = '{ci_fix}';
         UPDATE ci_remediations SET revision_task_id = '{ci_fix}' WHERE id = '{}';",
        attempt.id, attempt.id
    ));
    fx.db.record_ci_failure_in_flight(&parent, &attempt.id).unwrap();
    fx.db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&ci_fix)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Cancelled)
                .build(),
        )
        .unwrap();
    StalledMergeQueueRemediation {
        parent,
        ci_fix,
        attempt_id: attempt.id,
        merge_intent,
    }
}

#[test]
fn in_review_ci_remediation_redispatch_restarts_stalled_ci_fix_without_review_loop() {
    let fx = fx();
    let s = seed_stalled_merge_queue_remediation(&fx);

    // 1. Clean PR-head checks must NEVER clear a genuine queue-side failure.
    assert!(
        matches!(
            fx.db.clear_resolved_pr_signal(&s.parent, s.pr_url(), true).unwrap(),
            ClearResolvedSignal::QueueSideUnresolved { .. }
        ),
        "head-CI clean must retain an unresolved merge-queue failure"
    );

    // 2. Progression nominates the parent as S6_ci_failure (not the backlog revision).
    let parent_clauses = fx.db.progression_clauses(&s.parent).unwrap().unwrap();
    assert_eq!(parent_clauses.stuck_kind.as_deref(), Some("S6_ci_failure"));
    assert!(parent_clauses.no_live_work);
    assert!(parent_clauses.no_inflight_ladder);
    let rev_clauses = fx.db.progression_clauses(&s.ci_fix).unwrap().unwrap();
    assert_eq!(rev_clauses.stuck_kind, None);

    // 3. Progression redispatch restarts the stalled CI-fix revision instead of
    //    spawning a PR review on the parent.
    let run1 = fx.run(&s.parent, FINGERPRINT, "S6_ci_failure");
    let restarted_exec_id = fx.applied(
        &run1,
        ProposalKind::Redispatch,
        json!({"brief_addendum": "Verify merge-queue failure on rebased tree."}),
    );
    let restarted = fx.db.get_execution(&restarted_exec_id).unwrap();
    assert_eq!(restarted.kind, ExecutionKind::RevisionImplementation);
    assert_eq!(restarted.work_item_id, s.ci_fix);
    assert_eq!(restarted.status, ExecutionStatus::Ready);
    assert_eq!(restarted.pr_url.as_deref(), Some(s.pr_url()));
    assert_eq!(fx.created_via(&restarted_exec_id), Some(format!("progression:{run1}")));
    assert!(
        fx.task(&s.ci_fix)
            .description
            .contains("Verify merge-queue failure on rebased tree."),
        "brief_addendum must reach the restarted CI-fix revision"
    );
    assert!(
        fx.executions(&s.parent)
            .iter()
            .all(|e| e.kind != ExecutionKind::PrReview),
        "redispatch must not spawn a PR review for S6_ci_failure"
    );
    assert_eq!(
        fx.db.get_ci_remediation(&s.attempt_id).unwrap().unwrap().status,
        "pending",
        "restarting the revision must retain the queue remediation until verified"
    );

    // 4. Even if the restarted revision fails/cancels and a clean PR review
    //    completes on the parent in between, the redispatch bound stays spent
    //    (eliminating the review-only retry loop).
    fx.sql(&format!(
        "UPDATE work_executions SET status = 'failed' WHERE id = '{restarted_exec_id}'"
    ));
    let review_exec = fx
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&s.parent)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    fx.sql(&format!(
        "UPDATE work_executions SET created_at = CAST(created_at AS INTEGER) + 10 WHERE id = '{}'",
        review_exec.id
    ));
    let run2 = fx.run(&s.parent, "fp-2", "S6_ci_failure");
    let refusal = fx.refused(&run2, ProposalKind::Redispatch, json!({}));
    assert!(
        refusal.contains("redispatch"),
        "a completed PR review must not reset the S6_ci_failure redispatch bound: {refusal}"
    );

    // 5. Once the restarted CI-fix revision delivers valid merge-queue
    //    verification evidence under existing merge authorization, the
    //    remediation retires and ordinary queue continuation can proceed.
    fx.sql(&format!(
        "UPDATE work_executions SET status = 'running' WHERE id = '{restarted_exec_id}'"
    ));
    let evidence = json!({
        "outcome": "delivered",
        "summary": "Verified buildkite/mono/bazel-build-test on rebased origin/main; disk exhaustion did not reproduce.",
        "queue_ci_evidence": {
            "main_sha": "c".repeat(40),
            "verified_head_sha": s.head_sha(),
            "queue_sha": "a".repeat(40),
            "queue_base_sha": "b".repeat(40),
            "runs": [{
                "check_name": "buildkite/mono/bazel-build-test",
                "source_url": "https://buildkite.com/flunge/mono/builds/32631#failed-job",
                "command": "bazel test //tools/boss/engine/...",
                "exit_code": 0,
                "output": "PASSED",
                "coverage": "full job verification on rebased tree"
            }]
        }
    });
    let delivered = done(&fx, &restarted_exec_id, evidence, "deliver-verified-queue");
    assert_eq!(
        delivered.proposal.state,
        ProposalState::Applied,
        "{:?}",
        delivered.proposal.decision_reason
    );
    fx.sql(&format!(
        "UPDATE work_executions SET status = 'completed' WHERE id = '{restarted_exec_id}'"
    ));
    let retired = fx.db.get_ci_remediation(&s.attempt_id).unwrap().unwrap();
    assert_eq!(retired.status, "abandoned");
    assert_eq!(retired.failure_reason.as_deref(), Some("verified_requeue"));
    assert_eq!(retired.head_sha_after.as_deref(), Some(s.head_sha()));
    assert!(
        fx.db.active_blocked_signals(&s.parent).unwrap().is_empty(),
        "ci_failure signal clears once verified queue delivery retires the remediation"
    );
    assert!(
        !fx.db.merge_intent_repair_pending(&s.merge_intent).unwrap(),
        "merge intent is no longer held waiting on repair"
    );
    assert!(
        fx.db.merge_intent_repaired_head(&s.merge_intent, s.head_sha()).unwrap(),
        "standing merge authorization recognizes the verified head for ordinary queue re-submission"
    );
}

#[test]
fn in_review_ci_failure_redispatch_refuses_instead_of_spawning_review_when_no_stalled_revision_exists() {
    let fx = fx();
    // Case A: active ci_remediation with no linked revision.
    let s = seed_stalled_merge_queue_remediation(&fx);
    fx.sql(&format!(
        "UPDATE ci_remediations SET revision_task_id = NULL WHERE id = '{}'",
        s.attempt_id
    ));
    let run = fx.run(&s.parent, FINGERPRINT, "S6_ci_failure");
    let refusal = fx.refused(&run, ProposalKind::Redispatch, json!({}));
    assert!(
        refusal.contains("restarting PR review will not reconcile CI failure"),
        "{refusal}"
    );
    assert!(fx.executions(&s.parent).is_empty());

    // Case B: no active ci_remediation, but item is in_review with S6_ci_failure.
    fx.sql(&format!(
        "UPDATE ci_remediations SET status = 'failed' WHERE id = '{}'",
        s.attempt_id
    ));
    let run2 = fx.run(&s.parent, "fp-2", "S6_ci_failure");
    let refusal2 = fx.refused(&run2, ProposalKind::Redispatch, json!({}));
    assert!(
        refusal2.contains("restarting PR review will not reconcile CI failure"),
        "{refusal2}"
    );
    assert!(fx.executions(&s.parent).is_empty());
}

#[test]
fn in_review_ci_remediation_redispatch_respects_closed_pr_and_revision_holds() {
    for state in [PrOpenState::ClosedUnmerged, PrOpenState::Merged] {
        let mut fx = fx();
        let s = seed_stalled_merge_queue_remediation(&fx);
        let run = fx.run(&s.parent, FINGERPRINT, "S6_ci_failure");
        fx.checker = FakePrStateChecker::always(state);
        let refusal = fx.refused(&run, ProposalKind::Redispatch, json!({}));
        assert!(
            refusal.contains("closed") || refusal.contains("merged"),
            "closed/merged PR must refuse atomically: {refusal}"
        );
        assert!(fx.executions(&s.parent).is_empty());
        assert_eq!(fx.executions(&s.ci_fix).len(), 1);
    }

    // Parked CI-fix revision refuses instead of falling back to PR review.
    let fx = fx();
    let s = seed_stalled_merge_queue_remediation(&fx);
    fx.sql(&format!(
        "UPDATE tasks SET parked_at = '1', parked_by = 'human' WHERE id = '{}'",
        s.ci_fix
    ));
    let run = fx.run(&s.parent, FINGERPRINT, "S6_ci_failure");
    let refusal = fx.refused(&run, ProposalKind::Redispatch, json!({}));
    assert!(refusal.contains("parked"), "{refusal}");
    assert!(fx.executions(&s.parent).is_empty());
    assert_eq!(fx.executions(&s.ci_fix).len(), 1);
}

#[test]
fn in_review_non_ci_redispatch_still_restarts_pr_review_with_pending_ci_attempt() {
    for stuck_kind in ["S16_review_churn", "S14_worker_recovery"] {
        let fx = fx();
        let s = seed_stalled_merge_queue_remediation(&fx);
        let run = fx.run(&s.parent, FINGERPRINT, stuck_kind);
        let execution_id = fx.applied(
            &run,
            ProposalKind::Redispatch,
            json!({"brief_addendum": "Restart the dead review."}),
        );
        let execution = fx.db.get_execution(&execution_id).unwrap();
        assert_eq!(
            execution.kind,
            ExecutionKind::PrReview,
            "{stuck_kind} must restart PR review on the parent even when a CI attempt is active"
        );
        assert_eq!(execution.work_item_id, s.parent);
        assert_eq!(
            fx.executions(&s.ci_fix).len(),
            1,
            "{stuck_kind} must not restart the CI-fix revision"
        );
        assert!(fx.task(&s.parent).description.contains("Restart the dead review."));
        assert!(!fx.task(&s.ci_fix).description.contains("Restart the dead review."));
    }

    // Even when the active CI attempt has no linked revision, a non-S6
    // redispatch must still restart PR review rather than refusing with a
    // CI-failure error.
    let fx = fx();
    let s = seed_stalled_merge_queue_remediation(&fx);
    fx.sql(&format!(
        "UPDATE ci_remediations SET revision_task_id = NULL WHERE id = '{}'",
        s.attempt_id
    ));
    let run = fx.run(&s.parent, FINGERPRINT, "S16_review_churn");
    let execution_id = fx.applied(&run, ProposalKind::Redispatch, json!({}));
    let execution = fx.db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.kind, ExecutionKind::PrReview);
    assert_eq!(execution.work_item_id, s.parent);
}

#[test]
fn in_review_network_retry_still_restarts_pr_review_with_pending_ci_attempt() {
    let fx = fx();
    let s = seed_stalled_merge_queue_remediation(&fx);
    let failed_review = fx
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&s.parent)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    let observation = NetworkObservation::builder()
        .work_item_id(&s.parent)
        .execution_id(&failed_review.id)
        .host_id("local")
        .endpoint("https://api.github.com")
        .failure_class("network_timeout")
        .failure_excerpt("connection reset by peer")
        .evidence("api.github.com reachable")
        .now(1_000)
        .build();
    let outcome = fx
        .db
        .retry_transient_network_failure(&observation, 2, &|used| i64::from(used) * 600, &fx.checker)
        .unwrap();
    let NetworkRetryOutcome::Retried { execution_id, .. } = outcome else {
        panic!("expected transient network retry to succeed, got {outcome:?}");
    };
    let execution = fx.db.get_execution(&execution_id).unwrap();
    assert_eq!(
        execution.kind,
        ExecutionKind::PrReview,
        "network retry on an in_review item with a pending CI attempt must restart PR review"
    );
    assert_eq!(execution.work_item_id, s.parent);
    assert_eq!(
        fx.executions(&s.ci_fix).len(),
        1,
        "network retry must not touch the pending CI-fix revision"
    );
    assert!(
        fx.task(&s.parent).description.contains("connection reset by peer"),
        "network retry note must be on the parent whose review was retried"
    );
}

#[test]
fn in_review_ci_failure_redispatch_falls_back_to_older_active_attempt_with_stalled_revision() {
    let fx = fx();
    let s = seed_stalled_merge_queue_remediation(&fx);

    // Insert a newer active attempt with no revision_task_id (e.g. a second
    // back-to-back queue event). Redispatch must still find and restart the
    // older active attempt's stalled CI-fix revision.
    let newer = fx
        .db
        .insert_ci_remediation_with_queue_base(
            CiRemediationInsertInput {
                product_id: fx.product.clone(),
                work_item_id: s.parent.clone(),
                pr_url: s.pr_url().to_owned(),
                pr_number: 4355,
                head_branch: "feature".into(),
                head_sha_at_trigger: format!("mq:second:{}", s.head_sha()),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: json!([]).to_string(),
                failure_kind: "merge_queue_rebounce".into(),
                before_commit_sha: Some("d".repeat(40)),
            },
            Some(&"e".repeat(40)),
        )
        .unwrap()
        .unwrap();
    fx.sql(&format!(
        "UPDATE ci_remediations SET created_at = CAST(created_at AS INTEGER) + 10 WHERE id = '{}'",
        newer.id
    ));
    assert_eq!(
        fx.db
            .active_ci_remediation_for_work_item(&s.parent)
            .unwrap()
            .unwrap()
            .id,
        newer.id,
        "newer attempt is first in active_ci_remediation_for_work_item"
    );

    let run = fx.run(&s.parent, FINGERPRINT, "S6_ci_failure");
    let execution_id = fx.applied(&run, ProposalKind::Redispatch, json!({}));
    let execution = fx.db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.kind, ExecutionKind::RevisionImplementation);
    assert_eq!(execution.work_item_id, s.ci_fix);

    // Also cover the case where the newer attempt has an in_review revision:
    // mark the restarted execution completed so the bound resets, attach an
    // in_review revision to the newer attempt, and verify redispatch still
    // selects the older attempt's stalled revision.
    fx.sql(&format!(
        "UPDATE work_executions SET status = 'completed' WHERE id = '{execution_id}'"
    ));
    let newer_rev = fx.revision_of(&s.parent, "Completed CI fix", "in_review");
    fx.sql(&format!(
        "UPDATE ci_remediations SET revision_task_id = '{newer_rev}' WHERE id = '{}';
         UPDATE tasks SET status = 'todo' WHERE id = '{}'",
        newer.id, s.ci_fix
    ));
    let run2 = fx.run(&s.parent, "fp-2", "S6_ci_failure");
    let execution_id2 = fx.applied(&run2, ProposalKind::Redispatch, json!({}));
    let execution2 = fx.db.get_execution(&execution_id2).unwrap();
    assert_eq!(execution2.kind, ExecutionKind::RevisionImplementation);
    assert_eq!(execution2.work_item_id, s.ci_fix);
}

#[test]
fn in_review_ci_remediation_redispatch_restarts_after_failed_attempt() {
    let fx = fx();
    let s = seed_stalled_merge_queue_remediation(&fx);
    fx.sql(&format!(
        "UPDATE ci_remediations
            SET status = 'failed',
                failure_reason = 'execution_failed',
                finished_at = CAST(created_at AS INTEGER) + 1
          WHERE id = '{}'",
        s.attempt_id
    ));
    let run = fx.run(&s.parent, FINGERPRINT, "S6_ci_failure");
    let restarted_exec_id = fx.applied(&run, ProposalKind::Redispatch, json!({}));
    let restarted = fx.db.get_execution(&restarted_exec_id).unwrap();
    assert_eq!(restarted.kind, ExecutionKind::RevisionImplementation);
    assert_eq!(restarted.work_item_id, s.ci_fix);
    let attempt = fx.db.get_ci_remediation(&s.attempt_id).unwrap().unwrap();
    assert_eq!(attempt.status, "pending");
    assert!(attempt.failure_reason.is_none());
    assert!(attempt.head_sha_after.is_none());
}

#[test]
fn in_review_conflict_remediation_redispatch_restarts_after_failed_attempt() {
    let fx = fx();
    let parent = fx.pr_item("Conflicting in-review PR", "success");
    let pr_url = fx.task(&parent).pr_url.expect("pr_item binds a PR");
    fx.sql(&format!(
        "UPDATE tasks SET pr_mergeable_state = 'CONFLICTING' WHERE id = '{parent}'"
    ));
    let attempt = fx
        .db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: fx.product.clone(),
            work_item_id: parent.clone(),
            pr_url: pr_url.clone(),
            pr_number: 4756,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-1".into()),
            head_sha_before: Some("head-approved".into()),
        })
        .unwrap()
        .unwrap();
    let revision = fx.revision_of(&parent, "Resolve merge conflict with main", "todo");
    fx.sql(&format!(
        "UPDATE tasks SET created_via = 'merge-conflict:{attempt}', autostart = 0 WHERE id = '{revision}';
         UPDATE conflict_resolutions
            SET revision_task_id = '{revision}',
                status = 'failed',
                failure_reason = 'agent_revision_failed:execution_failed',
                finished_at = CAST(created_at AS INTEGER) + 1
          WHERE id = '{attempt}'",
        attempt = attempt.id
    ));
    fx.db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Cancelled)
                .build(),
        )
        .unwrap();

    let run = fx.run(&parent, FINGERPRINT, "S5_merge_conflict");
    let restarted_exec_id = fx.applied(&run, ProposalKind::Redispatch, json!({}));
    let restarted = fx.db.get_execution(&restarted_exec_id).unwrap();
    assert_eq!(restarted.kind, ExecutionKind::RevisionImplementation);
    assert_eq!(restarted.work_item_id, revision);
    let row = fx.db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "pending");
    assert!(row.failure_reason.is_none());
    assert!(row.head_sha_after.is_none());
}

#[test]
fn in_review_ci_remediation_redispatch_does_not_revive_superseded_failed_attempt() {
    // 1. Newer pending attempt with no revision yet must prevent reviving the older failed attempt.
    {
        let fx = fx();
        let s = seed_stalled_merge_queue_remediation(&fx);
        fx.sql(&format!(
            "UPDATE ci_remediations
                SET status = 'failed',
                    failure_reason = 'execution_failed',
                    finished_at = CAST(created_at AS INTEGER) + 1
              WHERE id = '{}'",
            s.attempt_id
        ));
        let newer = fx
            .db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: fx.product.clone(),
                work_item_id: s.parent.clone(),
                pr_url: fx.task(&s.parent).pr_url.unwrap(),
                pr_number: 4756,
                head_branch: "feature".into(),
                head_sha_at_trigger: "head-2".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        fx.sql(&format!(
            "UPDATE ci_remediations
                SET created_at = CAST((SELECT CAST(created_at AS INTEGER) + 10 FROM ci_remediations WHERE id = '{}') AS TEXT)
              WHERE id = '{}'",
            s.attempt_id, newer.id
        ));
        let run = fx.run(&s.parent, FINGERPRINT, "S6_ci_failure");
        let err = fx.refused(&run, ProposalKind::Redispatch, json!({}));
        assert!(
            err.contains(&newer.id),
            "expected refusal naming newer active attempt: {err}"
        );
        assert_eq!(
            fx.db.get_ci_remediation(&s.attempt_id).unwrap().unwrap().status,
            "failed",
            "old failed CI attempt must not be reopened when a newer active attempt exists"
        );
    }

    // 2. Newer succeeded attempt must also prevent reviving the older failed attempt.
    {
        let fx = fx();
        let s = seed_stalled_merge_queue_remediation(&fx);
        fx.sql(&format!(
            "UPDATE ci_remediations
                SET status = 'failed',
                    failure_reason = 'execution_failed',
                    finished_at = CAST(created_at AS INTEGER) + 1
              WHERE id = '{}'",
            s.attempt_id
        ));
        let newer = fx
            .db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: fx.product.clone(),
                work_item_id: s.parent.clone(),
                pr_url: fx.task(&s.parent).pr_url.unwrap(),
                pr_number: 4756,
                head_branch: "feature".into(),
                head_sha_at_trigger: "head-2".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        fx.sql(&format!(
            "UPDATE ci_remediations
                SET status = 'succeeded',
                    created_at = CAST((SELECT CAST(created_at AS INTEGER) + 10 FROM ci_remediations WHERE id = '{}') AS TEXT),
                    finished_at = CAST((SELECT CAST(created_at AS INTEGER) + 15 FROM ci_remediations WHERE id = '{}') AS TEXT)
              WHERE id = '{}'",
            s.attempt_id, s.attempt_id, newer.id
        ));
        let run = fx.run(&s.parent, FINGERPRINT, "S6_ci_failure");
        let err = fx.refused(&run, ProposalKind::Redispatch, json!({}));
        assert!(
            err.contains("no stalled CI-fix revision to restart"),
            "expected refusal when newer succeeded attempt supersedes failed attempt: {err}"
        );
        assert_eq!(
            fx.db.get_ci_remediation(&s.attempt_id).unwrap().unwrap().status,
            "failed",
            "old failed CI attempt must not be reopened when a newer attempt succeeded"
        );
    }
}

#[test]
fn in_review_conflict_remediation_redispatch_does_not_revive_superseded_failed_attempt() {
    for newer_status in ["pending", "succeeded"] {
        let fx = fx();
        let parent = fx.pr_item("Conflicting in-review PR", "success");
        let pr_url = fx.task(&parent).pr_url.expect("pr_item binds a PR");
        fx.sql(&format!(
            "UPDATE tasks SET pr_mergeable_state = 'CONFLICTING' WHERE id = '{parent}'"
        ));
        let old_attempt = fx
            .db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: fx.product.clone(),
                work_item_id: parent.clone(),
                pr_url: pr_url.clone(),
                pr_number: 4756,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-1".into()),
                head_sha_before: Some("head-approved".into()),
            })
            .unwrap()
            .unwrap();
        let old_revision = fx.revision_of(&parent, "Resolve merge conflict with main", "todo");
        fx.sql(&format!(
            "UPDATE tasks SET created_via = 'merge-conflict:{attempt}', autostart = 0 WHERE id = '{old_revision}';
             UPDATE conflict_resolutions
                SET revision_task_id = '{old_revision}',
                    status = 'failed',
                    failure_reason = 'agent_revision_failed:execution_failed',
                    finished_at = CAST(created_at AS INTEGER) + 1
              WHERE id = '{attempt}'",
            attempt = old_attempt.id
        ));
        fx.db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&old_revision)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Cancelled)
                    .build(),
            )
            .unwrap();

        let newer = fx
            .db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: fx.product.clone(),
                work_item_id: parent.clone(),
                pr_url: pr_url.clone(),
                pr_number: 4756,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-2".into()),
                head_sha_before: Some("head-2".into()),
            })
            .unwrap()
            .unwrap();
        fx.sql(&format!(
            "UPDATE conflict_resolutions
                SET status = '{newer_status}',
                    created_at = CAST((SELECT CAST(created_at AS INTEGER) + 10 FROM conflict_resolutions WHERE id = '{}') AS TEXT)
              WHERE id = '{}'",
            old_attempt.id, newer.id
        ));

        let run = fx.run(&parent, FINGERPRINT, "S5_merge_conflict");
        let exec_id = fx.applied(&run, ProposalKind::Redispatch, json!({}));
        let exec = fx.db.get_execution(&exec_id).unwrap();
        assert_ne!(
            exec.work_item_id, old_revision,
            "old failed conflict revision must not be restarted when a newer {newer_status} attempt exists"
        );
        assert_eq!(
            fx.db.get_conflict_resolution(&old_attempt.id).unwrap().unwrap().status,
            "failed",
            "old failed conflict attempt must remain failed when a newer {newer_status} attempt exists"
        );
    }
}
