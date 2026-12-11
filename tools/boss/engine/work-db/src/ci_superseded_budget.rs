//! Budget charges for CI revisions overtaken by another PR update.
use super::*;
use crate::ci_failure_classifications::refund_ci_attempt_by_id_in_tx;
use crate::ci_repair_outcomes::CiRepairExclusion;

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
               AND e.pr_head_after != COALESCE(e.pr_head_before, ?3)
            UNION ALL
            SELECT 1 FROM ci_repair_outcomes o
             WHERE o.attempt_id = ?2 AND NULLIF(o.repair_head, '') IS NOT NULL
               AND o.repair_head != COALESCE(o.original_head, ?3)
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
        "SELECT c.id, c.work_item_id, c.failure_reason FROM ci_remediations c
          JOIN ci_repair_outcomes o ON o.attempt_id = c.id
         WHERE c.revision_task_id = ?1 AND c.status = 'abandoned'
           AND c.consumes_budget = 0 AND o.exclusion = 'no_push'
           AND ?2 != COALESCE(o.original_head, c.head_sha_at_trigger)
           AND EXISTS (SELECT 1 FROM work_executions e
                        WHERE e.work_item_id = c.revision_task_id AND e.pr_head_after = ?2
                          AND ?2 != COALESCE(e.pr_head_before, o.original_head, c.head_sha_at_trigger))",
    )?;
    let rows = stmt.query_map(params![revision, head], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    for row in rows {
        let (attempt, root, reason) = row?;
        if superseded(reason.as_deref()) {
            conn.execute(
                "UPDATE ci_remediations SET consumes_budget = 1 WHERE id = ?1",
                [&attempt],
            )?;
            conn.execute(
                "UPDATE tasks SET ci_attempts_used = ci_attempts_used + 1 WHERE id = ?1",
                [&root],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    fn attempt(db: &WorkDb, root: &Task, head: &str) -> CiRemediation {
        let attempt = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: root.product_id.clone(),
                work_item_id: root.id.clone(),
                pr_url: "https://github.com/foo/bar/pull/9".into(),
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
            .unwrap();
        let revision = create_test_chore_manual(db, root.product_id.clone(), &format!("fix-{head}"));
        db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
            .unwrap()
            .unwrap()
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
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "UPDATE work_executions SET pr_head_before = ?2, pr_head_after = ?3 WHERE id = ?1",
            params![execution.id, "original", "fix"],
        )
        .unwrap();
        restore_push_in_tx(&tx, revision, "original").unwrap();
        tx.execute(
            "UPDATE work_executions SET pr_head_before = ?2 WHERE id = ?1",
            params![execution.id, "fix"],
        )
        .unwrap();
        restore_push_in_tx(&tx, revision, "fix").unwrap();
        assert_eq!(crate::blocking::ci_attempts_used_in(&tx, &root.id).unwrap(), 0);
        tx.execute(
            "UPDATE work_executions SET pr_head_before = ?2 WHERE id = ?1",
            params![execution.id, "original"],
        )
        .unwrap();
        assert_eq!(crate::blocking::ci_attempts_used_in(&tx, &root.id).unwrap(), 0);
        restore_push_in_tx(&tx, revision, "fix").unwrap();
        restore_push_in_tx(&tx, revision, "fix").unwrap();
        tx.commit().unwrap();
        drop(conn);
        assert_eq!(db.get_ci_attempts_used(&root.id).unwrap(), 1);
    }
}
