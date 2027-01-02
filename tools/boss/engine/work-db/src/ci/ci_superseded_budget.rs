//! Budget charges for CI revisions overtaken by another PR update.
use crate::ci_failure_classifications::refund_ci_attempt_by_id_in_tx;
use crate::ci_repair_outcomes::CiRepairExclusion;
use crate::*;

fn superseded(reason: Option<&str>) -> bool {
    matches!(
        reason,
        Some("new_head_sha_inflight" | "superseded_by_conflict" | "merge_queue_trigger_superseded")
    )
}

/// Retiring an unacted superseded revision refunds its reservation, rather
/// than resetting the PR's budget. A superseding head is not push evidence:
/// only the revision's own execution or repair outcome can establish that.
pub(crate) fn refund_in_tx(conn: &Connection, attempt_id: &str) -> Result<()> {
    let Some(attempt) = query_ci_remediation(conn, attempt_id)? else {
        return Ok(());
    };
    if attempt.status != "abandoned" || !superseded(attempt.failure_reason.as_deref()) {
        return Ok(());
    }
    let pushed: bool = conn.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM work_executions e
             WHERE e.work_item_id = ?1
               AND NULLIF(e.pr_head_after, '') IS NOT NULL
               AND e.pr_head_after != COALESCE(e.pr_head_nudge_baseline, e.pr_head_before, ?3)
            UNION ALL
            SELECT 1 FROM ci_repair_outcomes o
             WHERE o.attempt_id = ?2 AND NULLIF(o.repair_head, '') IS NOT NULL
               AND o.repair_head != COALESCE(o.original_head, ?3)
               AND o.exclusion IS NOT 'no_push'
         )",
        params![attempt.revision_task_id, attempt.id, attempt.head_sha_at_trigger],
        |row| row.get(0),
    )?;
    if !pushed && attempt.revision_task_id.is_some() {
        refund_ci_attempt_by_id_in_tx(
            conn,
            &attempt.work_item_id,
            attempt_id,
            attempt.failure_reason.as_deref().unwrap_or_default(),
            CiRepairExclusion::NoPush,
        )?;
    }
    Ok(())
}

/// The poller can see a worker's push before completion records its SHA.
/// Restore that charge atomically with the late completion, exactly once.
pub(crate) fn restore_push_in_tx(conn: &Connection, revision: &str, head: &str) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT c.id FROM ci_remediations c
          JOIN ci_repair_outcomes o ON o.attempt_id = c.id
         WHERE c.revision_task_id = ?1 AND c.status = 'abandoned'
           AND c.consumes_budget = 0 AND o.exclusion = 'no_push'
           AND ?2 != COALESCE(o.original_head, c.head_sha_at_trigger)
           AND EXISTS (SELECT 1 FROM work_executions e
                        WHERE e.work_item_id = c.revision_task_id AND e.pr_head_after = ?2
                          AND ?2 != COALESCE(e.pr_head_nudge_baseline, e.pr_head_before, o.original_head, c.head_sha_at_trigger))",
    )?;
    let rows = stmt.query_map(params![revision, head], |row| row.get::<_, String>(0))?;
    let attempts = collect_rows(rows)?;
    drop(stmt);
    for attempt in attempts {
        restore_charge_in_tx(conn, &attempt, head)?;
    }
    Ok(())
}

/// Re-charge a reservation that [`refund_in_tx`] refunded once a confirmed
/// push arrives. Every push-recording path funnels through this helper, so
/// the restore happens exactly once and only for attempts that were actually
/// refunded as superseded. The counter is capped at the effective budget and
/// mirrors the refund helper's `deleted_at` guard.
pub(crate) fn restore_charge_in_tx(conn: &Connection, attempt_id: &str, head: &str) -> Result<bool> {
    let head = head.trim();
    if head.is_empty() {
        return Ok(false);
    }
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT c.work_item_id, c.failure_reason
               FROM ci_remediations c
               JOIN ci_repair_outcomes o ON o.attempt_id = c.id
              WHERE c.id = ?1
                AND c.status = 'abandoned'
                AND c.consumes_budget = 0
                AND ?2 != COALESCE(o.original_head, c.head_sha_at_trigger)",
            params![attempt_id, head],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((root, reason)) = row else {
        return Ok(false);
    };
    if !superseded(reason.as_deref()) {
        return Ok(false);
    }
    let rows = conn.execute(
        "UPDATE ci_remediations SET consumes_budget = 1
          WHERE id = ?1 AND consumes_budget = 0",
        [attempt_id],
    )?;
    if rows == 0 {
        return Ok(false);
    }
    let effective = crate::blocking::effective_ci_budget_in(conn, &root)?;
    conn.execute(
        "UPDATE tasks
            SET ci_attempts_used = CASE
                    WHEN ci_attempts_used < ?2 THEN ci_attempts_used + 1
                    ELSE ci_attempts_used
                END
          WHERE id = ?1
            AND deleted_at IS NULL",
        params![root, effective],
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    const PR: &str = "https://github.com/foo/bar/pull/9";

    fn insert_attempt(db: &WorkDb, root: &Task, head: &str) -> CiRemediation {
        db.insert_ci_remediation(CiRemediationInsertInput {
            product_id: root.product_id.clone(),
            work_item_id: root.id.clone(),
            pr_url: PR.into(),
            pr_number: 9,
            head_branch: "feature".into(),
            head_sha_at_trigger: head.into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap()
    }

    fn attempt(db: &WorkDb, root: &Task, head: &str) -> CiRemediation {
        let attempt = insert_attempt(db, root, head);
        let revision = create_test_chore_manual(db, root.product_id.clone(), format!("fix-{head}"));
        db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
            .unwrap()
            .unwrap()
    }

    /// Create the real CI-fix revision and its revision-implementation
    /// execution, linked to `attempt`, with `pr_head_before` set to the
    /// launch head.
    fn ci_fix_revision(db: &WorkDb, root: &Task, attempt: &CiRemediation, launch_head: &str) -> (Task, WorkExecution) {
        db.update_work_item(
            &root.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root.id)
                    .description("fix CI")
                    .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id))
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let (execution, _run) = db
            .start_execution_run(
                &execution.id,
                "agent-1",
                "repo-1",
                "lease-1",
                "ws-1",
                "/workspaces/ws-1",
            )
            .unwrap();
        db.set_execution_pr_head_before(&execution.id, launch_head).unwrap();
        (revision, execution)
    }

    #[test]
    fn three_superseded_attempts_leave_budget_untouched() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        for i in 0..3 {
            let a = attempt(&db, &root, &format!("head-{i}"));
            assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);
            let ended = db
                .mark_ci_remediation_abandoned_with_head(&a.id, "new_head_sha_inflight", Some("external-push"))
                .unwrap()
                .unwrap();
            assert_eq!(ended.consumes_budget, 0);
            assert!(
                db.mark_ci_remediation_abandoned(&a.id, "new_head_sha_inflight")
                    .unwrap()
                    .is_none()
            );
            assert_eq!(db.ci_budget_snapshot(&root.id).unwrap().unwrap().used, 0);
        }
    }

    #[test]
    fn only_real_attempts_exhaust_budget_across_new_heads() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        for i in 0..3 {
            let stale = attempt(&db, &root, &format!("stale-{i}"));
            db.mark_ci_remediation_abandoned(&stale.id, "superseded_by_conflict")
                .unwrap();
            let real = attempt(&db, &root, &format!("real-{i}"));
            db.mark_ci_remediation_failed(&real.id, "no_push_no_classification")
                .unwrap();
            assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), i + 1);
        }
        let budget = db.ci_budget_snapshot(&root.id).unwrap().unwrap();
        assert_eq!(budget.used, budget.effective);
    }

    #[test]
    fn workers_own_push_remains_charged_even_when_superseded() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        for i in 0..3 {
            let a = attempt(&db, &root, &format!("head-{i}"));
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(a.revision_task_id.as_deref().unwrap())
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET pr_head_before = ?2, pr_head_after = ?3 WHERE id = ?1",
                    params![execution.id, a.head_sha_at_trigger, format!("fix-{i}")],
                )
                .unwrap();
            let ended = db
                .mark_ci_remediation_abandoned_with_head(&a.id, "new_head_sha_inflight", Some(&format!("fix-{i}")))
                .unwrap()
                .unwrap();
            assert_eq!(ended.consumes_budget, 1);
        }
        let budget = db.ci_budget_snapshot(&root.id).unwrap().unwrap();
        assert_eq!(budget.used, budget.effective);
    }

    #[test]
    fn no_push_outcome_does_not_block_superseded_refund() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        let a = insert_attempt(&db, &root, "trigger-a");
        let (_revision, execution) = ci_fix_revision(&db, &root, &a, "launch-b");

        // Another writer advanced the PR to B before the revision launched.
        // The revision completes at its unchanged launch head B, which is a
        // no-push outcome even though it differs from the trigger head A.
        db.record_worker_pr_completion(
            &execution.id,
            PR,
            Some("launch-b"),
            None,
            WorkerPrCompletionTarget::Done,
            None,
        )
        .unwrap()
        .unwrap();
        let outcome = db.ci_repair_outcome(&a.id).unwrap().unwrap();
        assert_eq!(outcome.exclusion, Some(CiRepairExclusion::NoPush));
        assert_eq!(outcome.original_head.as_deref(), Some("trigger-a"));
        assert_eq!(outcome.repair_head.as_deref(), Some("launch-b"));
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);

        db.mark_ci_remediation_abandoned(&a.id, "new_head_sha_inflight")
            .unwrap();
        let ended = db.get_ci_remediation(&a.id).unwrap().unwrap();
        assert_eq!(ended.consumes_budget, 0);
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 0);
    }

    #[test]
    fn absorbed_outside_head_is_not_recorded_as_the_repair_push() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        let a = insert_attempt(&db, &root, "trigger-a");
        let (revision, execution) = ci_fix_revision(&db, &root, &a, "launch-s0");

        db.absorb_execution_pr_nudge_baseline(&execution.id, "outside-h")
            .unwrap();
        db.record_worker_pr_completion(
            &execution.id,
            PR,
            Some("outside-h"),
            None,
            WorkerPrCompletionTarget::Done,
            None,
        )
        .unwrap()
        .unwrap();

        let outcome = db.ci_repair_outcome(&a.id).unwrap().unwrap();
        assert_eq!(outcome.exclusion, Some(CiRepairExclusion::NoPush));
        assert_eq!(outcome.original_head.as_deref(), Some("trigger-a"));
        assert_eq!(outcome.repair_head.as_deref(), Some("outside-h"));
        // Completing at the absorbed outside head releases the budget charge
        // immediately, before any later abandonment.
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 0);
        assert_eq!(db.get_ci_remediation(&a.id).unwrap().unwrap().consumes_budget, 0);

        db.mark_ci_remediation_abandoned(&a.id, "new_head_sha_inflight")
            .unwrap();
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 0);

        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        restore_push_in_tx(&tx, &revision.id, "outside-h").unwrap();
        assert_eq!(crate::blocking::ci_attempts_used_in(&tx, &root.id).unwrap(), 0);
        tx.commit().unwrap();
    }

    #[test]
    fn merge_queue_trigger_superseded_refunds_unacted_attempt() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        let a = attempt(&db, &root, "queue-head");
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);

        let ended = db
            .mark_ci_remediation_abandoned(&a.id, "merge_queue_trigger_superseded")
            .unwrap()
            .unwrap();
        assert_eq!(ended.consumes_budget, 0);
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 0);
        let outcome = db.ci_repair_outcome(&a.id).unwrap().unwrap();
        assert_eq!(outcome.exclusion, Some(CiRepairExclusion::NoPush));
    }

    #[test]
    fn merge_queue_trigger_superseded_keeps_charge_for_recorded_push() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        let a = attempt(&db, &root, "queue-head");
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(a.revision_task_id.as_deref().unwrap())
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        db.set_execution_pr_head_before(&execution.id, "queue-head").unwrap();
        db.record_execution_pr_head_after(&execution.id, "fix").unwrap();

        let ended = db
            .mark_ci_remediation_abandoned(&a.id, "merge_queue_trigger_superseded")
            .unwrap()
            .unwrap();
        assert_eq!(ended.consumes_budget, 1);
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);
    }

    #[test]
    fn live_completion_with_push_restores_charge_once() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        let a = insert_attempt(&db, &root, "original");
        let (_revision, execution) = ci_fix_revision(&db, &root, &a, "original");
        db.mark_ci_remediation_abandoned_with_head(&a.id, "new_head_sha_inflight", Some("fix"))
            .unwrap();
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 0);

        let completed = db
            .record_worker_pr_completion(
                &execution.id,
                PR,
                Some("fix"),
                None,
                WorkerPrCompletionTarget::Done,
                None,
            )
            .unwrap();
        assert!(completed.is_some());
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);
        assert_eq!(db.get_ci_remediation(&a.id).unwrap().unwrap().consumes_budget, 1);

        // A late re-completion of the now-terminal execution is idempotent.
        let late = db
            .record_worker_pr_completion(
                &execution.id,
                PR,
                Some("fix"),
                None,
                WorkerPrCompletionTarget::Done,
                None,
            )
            .unwrap();
        assert!(late.is_none());
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);
    }

    #[test]
    fn cancelled_execution_with_stop_contributed_head_restores_charge_once() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        let a = insert_attempt(&db, &root, "original");
        let (_revision, execution) = ci_fix_revision(&db, &root, &a, "original");
        db.mark_ci_remediation_abandoned_with_head(&a.id, "new_head_sha_inflight", Some("fix"))
            .unwrap();
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 0);

        db.set_revision_stop_contributed_head(&execution.id, "fix").unwrap();
        let cancelled = db.cancel_execution(&execution.id).unwrap();
        assert_eq!(cancelled.status, ExecutionStatus::Cancelled);
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);
        assert_eq!(db.get_ci_remediation(&a.id).unwrap().unwrap().consumes_budget, 1);
        assert_eq!(db.ci_repair_outcome(&a.id).unwrap().unwrap().exclusion, None);

        // Re-recording the same confirmed push must not charge again.
        db.record_ci_repair_push(
            CiRepairPush::builder()
                .attempt_id(&a.id)
                .work_item_id(&root.id)
                .attempt_kind("fix")
                .original_head("original")
                .repair_head("fix")
                .build(),
        )
        .unwrap();
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);
    }

    #[test]
    fn late_completion_after_cancellation_restores_charge_once() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        let a = insert_attempt(&db, &root, "original");
        let (_revision, execution) = ci_fix_revision(&db, &root, &a, "original");
        db.mark_ci_remediation_abandoned(&a.id, "new_head_sha_inflight")
            .unwrap();
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 0);

        db.cancel_execution(&execution.id).unwrap();
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 0);

        let late = db
            .record_worker_pr_completion(
                &execution.id,
                PR,
                Some("fix"),
                None,
                WorkerPrCompletionTarget::Done,
                None,
            )
            .unwrap();
        assert!(late.is_none());
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);
        assert_eq!(db.get_ci_remediation(&a.id).unwrap().unwrap().consumes_budget, 1);

        let replay = db
            .record_worker_pr_completion(
                &execution.id,
                PR,
                Some("fix"),
                None,
                WorkerPrCompletionTarget::Done,
                None,
            )
            .unwrap();
        assert!(replay.is_none());
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);
    }

    #[test]
    fn late_push_restores_charge_once_but_unchanged_head_does_not() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "product", Some("git@github.com:foo/bar.git"));
        let root = create_test_chore_manual(&db, product.id, "repair");
        let a = attempt(&db, &root, "original");
        db.mark_ci_remediation_abandoned_with_head(&a.id, "new_head_sha_inflight", Some("fix"))
            .unwrap();
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 0);
        let revision = a.revision_task_id.as_deref().unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(revision)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();

        // An execution that starts and ends on the same head did not push.
        db.set_execution_pr_head_before(&execution.id, "fix").unwrap();
        db.record_execution_pr_head_after(&execution.id, "fix").unwrap();
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        restore_push_in_tx(&tx, revision, "fix").unwrap();
        assert_eq!(crate::blocking::ci_attempts_used_in(&tx, &root.id).unwrap(), 0);
        tx.commit().unwrap();
        drop(conn);

        db.clear_execution_pr_head_before(&execution.id).unwrap();
        db.set_execution_pr_head_before(&execution.id, "original").unwrap();
        db.record_execution_pr_head_after(&execution.id, "fix").unwrap();
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        restore_push_in_tx(&tx, revision, "fix").unwrap();
        restore_push_in_tx(&tx, revision, "fix").unwrap();
        tx.commit().unwrap();
        drop(conn);
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);
    }
}
