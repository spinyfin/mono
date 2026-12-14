//! Reconcile a `blocked` PR-owning parent task back to `in_review` whenever
//! one of its descendant revision tasks is dispatched or actively running.
//!
//! A task with an open PR runs follow-up work (CI fixes, conflict resolution,
//! review revisions) on child `kind = 'revision'` tasks rather than on the
//! parent itself. When a revision attempt fails or stalls, the parent can be
//! moved to `status = 'blocked'` (`autostart = false`), for example via a
//! progression/gatekeeper owner question, question dismissal, or CI budget
//! exhaustion. Once a revision on that PR chain is dispatched or running again,
//! the parent must return to `status = 'in_review'` so status reconciliation
//! agrees with the board contract (`Review / In Revision`) without special-casing
//! blocked parents in board lane mapping.

use super::*;
use boss_protocol::{TaskKind, TaskStatus};

/// Metadata key mirroring the `reconcile_parent_on_active_revision` feature flag.
const RECONCILE_PARENT_ON_ACTIVE_REVISION_METADATA_KEY: &str = "reconcile_parent_on_active_revision";

pub(crate) fn reconcile_parent_on_active_revision_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [RECONCILE_PARENT_ON_ACTIVE_REVISION_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    // Matches the flag's default-on value when no override has been mirrored yet.
    Ok(value.as_deref() != Some("false"))
}

/// Reconcile the chain-root parent of `work_item_id` (or `work_item_id` itself
/// when it is already a chain root) from `status = 'blocked'` back to
/// `status = 'in_review'` if it owns a bound PR, has no non-overridable parent
/// hold, and has at least one dispatched or running descendant revision writer.
///
/// When `withdraw_moot_parent_question` is `true` (an explicit start of a
/// revision, such as `bossctl work start <revision>` or a confirmed board drag),
/// an open progression/worker question on the parent (e.g. "Restart the CI fix
/// … or retire it?") is withdrawn with `withdrawn_reason = 'work_resumed'`
/// before moving the parent to `in_review`. Protected owner-gate questions
/// (major deferred-scope, reviewer finding confirmation, plan escalation) are
/// never withdrawn automatically. When `withdraw_moot_parent_question` is
/// `false` (passive reconciliation or question dismissal after the question has
/// already closed), any still-open blocking question on the parent is left
/// untouched.
pub(crate) fn reconcile_parent_in_review_for_active_revision_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
    actor: &str,
    audit_basis: &str,
    withdraw_moot_parent_question: bool,
) -> Result<bool> {
    if !reconcile_parent_on_active_revision_enabled(conn)? {
        return Ok(false);
    }
    let Some(subject) = query_task(conn, work_item_id)?.filter(|t| t.deleted_at.is_none()) else {
        return Ok(false);
    };
    let root = if subject.kind == TaskKind::Revision {
        let Some(root) = get_chain_root_task(conn, &subject.id)? else {
            return Ok(false);
        };
        root
    } else {
        subject
    };

    if root.deleted_at.is_none()
        && root.kind != TaskKind::Revision
        && root.status == TaskStatus::Blocked
        && root.pr_url.as_deref().is_some_and(|u| !u.trim().is_empty())
    {
        reconcile_root_in_tx(pending, conn, &root, actor, audit_basis, withdraw_moot_parent_question)
    } else {
        Ok(false)
    }
}

fn reconcile_root_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    root: &Task,
    actor: &str,
    audit_basis: &str,
    withdraw_moot_parent_question: bool,
) -> Result<bool> {
    if root.parked_at.is_some() || crate::parking::is_parked(conn, &root.id)? {
        return Ok(false);
    }
    if root.merge_queue_state.as_deref() == Some("resolving_conflicts") {
        return Ok(false);
    }
    if root.blocked_reason.as_deref() == Some(crate::pr_flow::DELETION_SIGNOFF_BLOCKED_REASON) {
        return Ok(false);
    }
    if positioning_hold_active(conn, &root.id)? {
        return Ok(false);
    }
    if root.blocked_reason.as_deref() == Some("dependency")
        && !crate::work_dependencies::gating_prereqs_for(conn, &root.id)?.is_empty()
    {
        return Ok(false);
    }
    if crate::merge_intent_decision::is_merge_intent_decision_item(root) {
        return Ok(false);
    }
    if crate::deferred_scope_owner_gate::has_open_question_for_item(conn, &root.id)? {
        return Ok(false);
    }
    if has_open_protected_gate_question(conn, &root.id)? {
        return Ok(false);
    }
    // Watcher-owned transient review-phase signals (`ci_failure` / `merge_conflict`)
    // already route into Review and are retired by `ci_watch`, `conflict_watch`,
    // `rearm_audited_queue_failure`, and `try_retire_cleared_blocking_signal`
    // (for example queue-side eviction attempts that must stay blocked until a
    // fix commit is pushed). Only an explicit revision start overrides them here.
    if !withdraw_moot_parent_question && matches!(root.blocked_reason.as_deref(), Some("ci_failure" | "merge_conflict"))
    {
        return Ok(false);
    }
    if !has_dispatched_or_running_descendant_revision(conn, &root.id)? {
        return Ok(false);
    }

    let now = now_string();
    if has_open_blocking_worker_question(conn, &root.id)? {
        if !withdraw_moot_parent_question {
            return Ok(false);
        }
        withdraw_moot_parent_questions_in_tx(conn, &root.id, &now)?;
    }

    let changed = crate::task_status_audit::execute(
        conn,
        audit_basis,
        actor,
        "UPDATE tasks
            SET status             = 'in_review',
                blocked_reason     = NULL,
                blocked_detail     = NULL,
                blocked_attempt_id = NULL,
                last_status_actor  = ?3,
                updated_at         = ?2
          WHERE id = ?1
            AND status = 'blocked'
            AND deleted_at IS NULL",
        params![root.id, now, actor],
    )?;
    if changed == 0 {
        return Ok(false);
    }

    sync_in_flight_blocked_signals(conn, &root.id, &now)?;
    stage_task_board_change(pending, conn, &root.id)?;
    cascade_dependents_after_prereq_status_change(pending, conn, &root.id, "in_review", &now)?;
    Ok(true)
}

fn has_open_protected_gate_question(conn: &Connection, work_item_id: &str) -> Result<bool> {
    let finding_confirmation_open: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM pr_review_finding_dispositions d
             JOIN operator_questions q ON q.id = d.confirmation_question_id
             WHERE d.work_item_id = ?1
               AND d.owner_answer IS NULL
               AND q.status IN ('open', 'pending_gatekeeper')
         )",
        [work_item_id],
        |row| row.get(0),
    )?;
    if finding_confirmation_open {
        return Ok(true);
    }
    let plan_escalation_open: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM project_plan_proposals p
             JOIN operator_questions q ON q.id = p.escalation_question_id
             WHERE q.work_item_id = ?1
               AND q.status IN ('open', 'pending_gatekeeper')
               AND p.review_status = 'escalated'
         )",
        [work_item_id],
        |row| row.get(0),
    )?;
    Ok(plan_escalation_open)
}

fn has_open_blocking_worker_question(conn: &Connection, work_item_id: &str) -> Result<bool> {
    let open_question: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(
                 SELECT 1 FROM operator_questions
                  WHERE work_item_id = ?1
                    AND status IN ('open', 'pending_gatekeeper')
                    AND {worker}
             ) OR EXISTS(
                 SELECT 1 FROM operator_question_links
                  WHERE work_item_id = ?1
                    AND status = 'open'
             )",
            worker = crate::review_retry::WORKER_QUESTION_PREDICATE_SQL
        ),
        [work_item_id],
        |row| row.get(0),
    )?;
    Ok(open_question)
}

fn withdraw_moot_parent_questions_in_tx(conn: &Connection, work_item_id: &str, now: &str) -> Result<()> {
    crate::pr_flow::withdraw_questions(conn, work_item_id, "work_resumed")?;
    crate::attentions::lifecycle::withdraw_open_worker_question_groups_for_task_in_tx(
        conn,
        work_item_id,
        "work_resumed",
    )?;
    conn.execute(
        "UPDATE gatekeeper_events
            SET state = 'resolved',
                disposition = 'superseded_by_operator',
                resolved_at = ?2
          WHERE work_item_id = ?1
            AND state IN ('queued', 'evaluating')",
        params![work_item_id, now],
    )?;
    Ok(())
}

/// True when a descendant revision is actually in flight: a pending or live
/// `revision_implementation` execution, or a human-driven revision that is
/// itself `active`. Task status `active` alone is not enough — failing a
/// pane execution leaves an engine-spawned revision `active` with no worker.
fn has_dispatched_or_running_descendant_revision(conn: &Connection, root_id: &str) -> Result<bool> {
    let has_active_writer: bool = conn.query_row(
        "WITH RECURSIVE descendants(id, depth) AS (
             SELECT id, 1 FROM tasks
              WHERE parent_task_id = ?1
                AND kind = 'revision'
                AND deleted_at IS NULL
             UNION ALL
             SELECT t.id, d.depth + 1
               FROM tasks t
               JOIN descendants d ON t.parent_task_id = d.id
              WHERE t.kind = 'revision'
                AND t.deleted_at IS NULL
                AND d.depth < 20
         )
         SELECT EXISTS(
             SELECT 1
               FROM descendants d
               JOIN tasks r ON r.id = d.id
              WHERE r.deleted_at IS NULL
                AND r.archived_at IS NULL
                AND r.archived_by IS NULL
                AND r.parked_at IS NULL
                AND r.status NOT IN ('done', 'archived')
                AND (
                    (r.status = 'active' AND r.human_driven = 1)
                    OR EXISTS (
                        SELECT 1 FROM work_executions e
                         WHERE e.work_item_id = r.id
                           AND e.kind = 'revision_implementation'
                           AND e.status IN ('queued', 'ready', 'claimed', 'running', 'waiting_human')
                    )
                )
         )",
        [root_id],
        |row| row.get(0),
    )?;
    Ok(has_active_writer)
}

fn sync_in_flight_blocked_signals(conn: &Connection, root_id: &str, now: &str) -> Result<()> {
    conn.execute(
        "UPDATE task_blocked_signals
            SET cleared_at = ?2
          WHERE work_item_id = ?1
            AND reason IN ('ci_failure_exhausted', 'ci_flaky_retriggered')
            AND cleared_at IS NULL",
        params![root_id, now],
    )?;
    if let Some(ci_attempt_id) = conn
        .query_row(
            "SELECT id FROM ci_remediations
              WHERE work_item_id = ?1
                AND status IN ('pending', 'running')
              ORDER BY created_at DESC, id DESC
              LIMIT 1",
            [root_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        upsert_task_blocked_signal(conn, root_id, "ci_failure", Some(&ci_attempt_id), now)?;
    } else {
        conn.execute(
            "UPDATE task_blocked_signals
                SET cleared_at = ?2
              WHERE work_item_id = ?1
                AND reason = 'ci_failure'
                AND cleared_at IS NULL",
            params![root_id, now],
        )?;
    }
    if let Some(conflict_attempt_id) = conn
        .query_row(
            "SELECT id FROM conflict_resolutions
              WHERE work_item_id = ?1
                AND status IN ('pending', 'running')
              ORDER BY created_at DESC, id DESC
              LIMIT 1",
            [root_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        upsert_task_blocked_signal(conn, root_id, "merge_conflict", Some(&conflict_attempt_id), now)?;
    }
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror `reconcile_parent_on_active_revision` into the transactional read
    /// model. Missing metadata keeps the flag on (default-on kill switch).
    pub fn set_reconcile_parent_on_active_revision(&self, enabled: bool) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![RECONCILE_PARENT_ON_ACTIVE_REVISION_METADATA_KEY, enabled.to_string()],
        )?;
        Ok(())
    }
}
