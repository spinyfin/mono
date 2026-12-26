//! Derive repair progress from a queued/running execution, not a blocked tag.

use crate::*;
use boss_protocol::{NEXT_ACTOR_BOSS, NEXT_ACTOR_EXTERNAL, NEXT_ACTOR_HUMAN, StatusReasonSummary};

/// A standing merge request can still owe an engine repair before an execution
/// exists. Preserve that ownership without claiming the repair is running.
pub(crate) fn refine_merge_owner(task: &mut Task) {
    if matches!(
        task.blocked_reason.as_deref(),
        Some("ci_failure" | "ci_failure_exhausted" | "ci_flaky_retriggered")
    ) && (crate::merge::merge_blocking::engine_repairs_checks(task)
        || crate::merge::merge_blocking::engine_resolves_conflict_first(task))
        && let Some(summary) = task.blocked_status_summary.as_mut()
    {
        summary.next_actor = Some(NEXT_ACTOR_BOSS.to_owned());
    }
}

pub(crate) fn summary(conn: &Connection, task: &Task) -> Result<Option<StatusReasonSummary>> {
    if !matches!(
        task.blocked_reason.as_deref(),
        Some("ci_failure" | "ci_failure_exhausted" | "ci_flaky_retriggered")
    ) {
        return Ok(None);
    }
    let active: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_executions e
         WHERE e.status IN ('queued', 'ready', 'claimed', 'running')
           AND ((e.work_item_id = ?1 AND e.kind = 'ci_remediation')
             OR (e.kind = 'revision_implementation' AND EXISTS(
                 SELECT 1 FROM tasks r WHERE r.id = e.work_item_id
                   AND r.parent_task_id = ?1 AND r.created_via LIKE 'ci-fix:%'
                   AND r.status IN ('todo', 'active', 'in_review')
                   AND r.deleted_at IS NULL AND r.parked_at IS NULL))))",
        [&task.id],
        |r| r.get(0),
    )?;
    let (tone, phrase, actor) = if active {
        ("pending", "CI failure repair in progress".to_owned(), NEXT_ACTOR_BOSS)
    } else {
        let budget = crate::blocking::effective_ci_budget_in(conn, &task.id)?;
        if task.ci_attempts_used >= budget || task.blocked_reason.as_deref() == Some("ci_failure_exhausted") {
            (
                "attention",
                format!("CI repair attempts used up ({}/{budget})", task.ci_attempts_used),
                NEXT_ACTOR_HUMAN,
            )
        } else {
            let latest = conn
                .query_row(
                    "SELECT status, failure_reason FROM ci_remediations WHERE work_item_id = ?1
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    [&task.id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()?;
            match latest {
                Some((status, _)) if status == "retriggered" => (
                    "pending",
                    "Waiting for CI after a retry; no repair running".to_owned(),
                    NEXT_ACTOR_EXTERNAL,
                ),
                Some((status, reason)) => (
                    "attention",
                    format!(
                        "No CI repair running: {}",
                        reason.unwrap_or_else(|| if matches!(status.as_str(), "pending" | "running") {
                            "repair has no queued or running execution".to_owned()
                        } else {
                            format!("previous attempt {status}")
                        })
                    ),
                    NEXT_ACTOR_HUMAN,
                ),
                None => (
                    "attention",
                    "No CI repair running: no repair queued".to_owned(),
                    NEXT_ACTOR_HUMAN,
                ),
            }
        }
    };
    Ok(Some(
        StatusReasonSummary::builder()
            .tone(tone)
            .summary(format!("Blocked: {phrase}"))
            .next_actor(actor)
            .maybe_detail(task.blocked_detail.clone())
            .build(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    #[test]
    fn progress_requires_an_actual_queued_or_running_repair() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "repair status", Some("git@github.com:foo/bar.git"));
        let mut chore = create_test_chore_manual(&db, product.id.clone(), "CI repair");
        chore.blocked_reason = Some("ci_failure".into());
        let label = |task: &Task| {
            let conn = db.connect().unwrap();
            summary(&conn, task).unwrap().unwrap().summary
        };
        assert!(label(&chore).contains("no repair queued"));
        let attempt = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product.id,
                work_item_id: chore.id.clone(),
                pr_url: "https://github.com/foo/bar/pull/9".into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "head".into(),
                attempt_kind: "retrigger".into(),
                consumes_budget: 0,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        assert!(label(&chore).contains("no queued or running execution"));
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&chore.id)
                    .kind(ExecutionKind::CiRemediation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        assert!(label(&chore).contains("in progress"));
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        assert!(label(&chore).contains("in progress"));
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        assert!(!label(&chore).contains("in progress"));
        db.mark_ci_remediation_retriggered(&attempt.id).unwrap();
        assert!(label(&chore).contains("Waiting for CI after a retry"));
        chore.ci_attempts_used = 3;
        assert!(label(&chore).contains("attempts used up (3/3)"));
    }
}
