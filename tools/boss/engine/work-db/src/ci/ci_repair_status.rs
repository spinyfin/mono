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
        && summary.summary != "Blocked: CI repair is waiting for you"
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
    let active: Option<String> = conn
        .query_row(
            "SELECT e.status FROM work_executions e
         WHERE e.status IN ('queued', 'ready', 'claimed', 'running', 'waiting_human')
           AND ((e.work_item_id = ?1 AND e.kind = 'ci_remediation')
             OR (e.kind = 'revision_implementation' AND EXISTS(
                 SELECT 1 FROM tasks r WHERE r.id = e.work_item_id
                   AND r.parent_task_id = ?1 AND r.created_via LIKE 'ci-fix:%'
                   AND (r.status IN ('todo', 'active', 'in_review')
                     OR (r.status = 'blocked' AND e.status = 'waiting_human'))
                   AND r.deleted_at IS NULL AND r.parked_at IS NULL)))
         ORDER BY e.status = 'waiting_human' LIMIT 1",
            [&task.id],
            |r| r.get(0),
        )
        .optional()?;
    let mut detail = task.blocked_detail.clone();
    let (tone, phrase, actor) = if active.as_deref() == Some("waiting_human") {
        ("attention", "CI repair is waiting for you".to_owned(), NEXT_ACTOR_HUMAN)
    } else if active.is_some() {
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
                    "SELECT status, failure_reason, head_sha_at_trigger, finished_at FROM ci_remediations WHERE work_item_id = ?1
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    [&task.id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?)),
                )
                .optional()?;
            let withheld = withheld_reason(conn, task)?;
            if let Some(reason) = withheld {
                ("attention", format!("No CI repair running: {reason}"), NEXT_ACTOR_HUMAN)
            } else {
                match latest {
                    Some((status, _, head, finished)) if status == "retriggered" => {
                        let classified = super::ci_failure_identity::check_has_post_retry_classification(
                            conn, &task.id, &head, None,
                        )?;
                        let expired = finished
                            .as_deref()
                            .and_then(|v| v.parse::<i64>().ok())
                            .is_some_and(|v| now_string().parse::<i64>().unwrap_or(0).saturating_sub(v) >= 30 * 60);
                        if classified {
                            (
                                "attention",
                                "CI retry failed; no repair queued".to_owned(),
                                NEXT_ACTOR_HUMAN,
                            )
                        } else if expired {
                            (
                                "attention",
                                "CI retry result is overdue; check CI before continuing".to_owned(),
                                NEXT_ACTOR_HUMAN,
                            )
                        } else {
                            (
                                "pending",
                                "Waiting for CI after a retry; no repair running".to_owned(),
                                NEXT_ACTOR_EXTERNAL,
                            )
                        }
                    }
                    Some((status, reason, _, _)) => {
                        if let Some(code) = reason.as_deref() {
                            detail = Some(format!(
                                "{}Failure reason: {code}",
                                detail.map(|d| format!("{d}\n")).unwrap_or_default()
                            ));
                        }
                        let reason = reason.as_deref().map(failure_phrase).unwrap_or_else(|| {
                            if matches!(status.as_str(), "pending" | "running") {
                                "repair has no queued or running execution"
                            } else {
                                "previous attempt ended"
                            }
                        });
                        ("attention", format!("No CI repair running: {reason}"), NEXT_ACTOR_HUMAN)
                    }
                    None => (
                        "attention",
                        "No CI repair running: no repair queued".to_owned(),
                        NEXT_ACTOR_HUMAN,
                    ),
                }
            }
        }
    };
    Ok(Some(
        StatusReasonSummary::builder()
            .tone(tone)
            .summary(format!("Blocked: {phrase}"))
            .next_actor(actor)
            .maybe_detail(detail)
            .build(),
    ))
}

fn failure_phrase(code: &str) -> &'static str {
    match code {
        "no_push_no_classification" => "previous repair ended without a push",
        "superseded_by_conflict" => "a merge conflict needs resolution first",
        "grant_interrupted" => "the requested repair was interrupted",
        "rebase_only" => "previous repair only rebased the branch",
        "validated_green" => "previous repair finished with passing checks",
        _ => "previous repair ended without resolving CI",
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Keep a head-scoped explanation even when no attempt or CI continuation exists.
    pub fn set_ci_repair_withheld_reason(&self, work_item_id: &str, reason: Option<&str>) -> Result<bool> {
        let conn = self.connect()?;
        let key = format!("ci_repair_withheld:{work_item_id}");
        let head: Option<String> =
            conn.query_row("SELECT pr_head_sha FROM tasks WHERE id = ?1", [work_item_id], |r| {
                r.get(0)
            })?;
        if let Some(reason) = reason {
            let value = serde_json::json!({"reason": reason, "head": head}).to_string();
            Ok(conn.execute(
                "INSERT INTO metadata(key, value) VALUES (?1, ?2)
                ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value != excluded.value",
                params![key, value],
            )? > 0)
        } else {
            Ok(conn.execute("DELETE FROM metadata WHERE key = ?1", [key])? > 0)
        }
    }
}

fn withheld_reason(conn: &Connection, task: &Task) -> Result<Option<&'static str>> {
    let reason: Option<String> = conn
        .query_row(
            "SELECT json_extract(m.value, '$.reason') FROM metadata m JOIN tasks t ON t.id = ?1
         WHERE m.key = 'ci_repair_withheld:' || t.id AND json_valid(m.value)
         AND json_extract(m.value, '$.head') IS t.pr_head_sha
         UNION ALL SELECT no_repair_reason FROM pr_ci_continuations
         WHERE work_item_id = ?1 AND state = 'failed' LIMIT 1",
            [&task.id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let suppressed: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM ci_failure_suppressions s JOIN tasks t ON t.id = s.work_item_id
         WHERE t.id = ?1 AND s.head_sha = t.pr_head_sha)",
        [&task.id],
        |r| r.get(0),
    )?;
    if suppressed {
        return Ok(Some("automatic repair was paused for this commit"));
    }
    Ok(match reason.as_deref() {
        Some("suppressed") => Some("automatic repair was paused for this commit"),
        Some("opt_out_label") => Some("the PR label disables automatic repair"),
        Some("maintenance_disabled") => Some("automatic PR maintenance is disabled"),
        Some("conflict_resolution_active") => Some("a merge conflict needs resolution first"),
        _ => {
            let disabled: bool = conn
                .query_row(
                    "SELECT COALESCE(auto_pr_maintenance_enabled, 1) = 0 FROM products WHERE id = ?1",
                    [&task.product_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(false);
            disabled.then_some("automatic PR maintenance is disabled")
        }
    })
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
