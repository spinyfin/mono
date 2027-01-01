//! Lifecycle closure rules for `attention_groups`.
//!
//! Keeps open attention groups in sync with their members and sources:
//! - Rule 1: resolved groups without answers auto-dismiss. Resolved question
//!   groups with answers are automatically submitted through the normal
//!   action transaction, which preserves answers and records produced work.
//!   Restart recovery retries any submissions that have not yet committed.
//! - Rule 2: when a design PR merges, its open design-doc question groups
//!   resolve (`dismissed_reason = "design_pr_merged"`).
//! - Rule 3: archiving a project or finishing/archiving the source task
//!   dismisses its open question groups with a recorded reason.

use super::*;
use crate::task_status_audit::WriteAttribution;

pub const REASON_DESIGN_PR_MERGED: &str = "design_pr_merged";
pub const REASON_PROJECT_ARCHIVED: &str = "project_archived";
pub const REASON_SOURCE_TASK_DONE: &str = "source_task_done";
pub const REASON_SOURCE_TASK_ARCHIVED: &str = "source_task_archived";
pub const REASON_ALL_MEMBERS_DISMISSED: &str = "all_members_dismissed";
pub const REASON_ALL_MEMBERS_WITHDRAWN: &str = "all_members_withdrawn";
pub const REASON_ALL_MEMBERS_MERGED: &str = "all_members_merged";
pub const REASON_ALL_MEMBERS_RESOLVED: &str = "all_members_resolved";

/// Dismiss a single non-terminal group inside an open transaction, rejecting
/// any staged followup proposals so they never sit `proposed` after the group
/// closes. Lifecycle callers stamp proposals as `policy` with
/// `auto-closed: <reason>`; the explicit group-dismiss path uses
/// [`mark_followup_group_proposals_rejected_in_tx`] directly with `human`.
pub(crate) fn dismiss_group_in_tx(conn: &Connection, group_id: &str, reason: &str, now: &str) -> Result<bool> {
    dismiss_group_in_tx_with_attribution(
        conn,
        group_id,
        reason,
        now,
        WriteAttribution {
            actor: boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            provenance: None,
        },
    )
}

/// Records `attribution.actor` (this path has no ledger provenance).
pub(super) fn dismiss_group_in_tx_with_attribution(
    conn: &Connection,
    group_id: &str,
    reason: &str,
    now: &str,
    attribution: WriteAttribution<'_>,
) -> Result<bool> {
    let members = members_in_tx(conn, group_id)?;
    let human = attribution.actor == LAST_STATUS_ACTOR_HUMAN;
    let decision_reason = if human {
        format!("human dismissed attention group {group_id} without actioning")
    } else {
        format!("auto-closed: {reason}")
    };
    mark_followup_group_proposals_rejected_in_tx(
        conn,
        &members,
        if human {
            boss_protocol::ProposalDecider::Human
        } else {
            boss_protocol::ProposalDecider::Policy
        },
        &decision_reason,
    )?;
    let changed = conn.execute(
        "UPDATE attention_groups
            SET state = 'dismissed',
                dismissed_at = COALESCE(dismissed_at, ?2),
                dismissed_reason = COALESCE(dismissed_reason, ?3)
          WHERE id = ?1
            AND state NOT IN ('actioned', 'dismissed')",
        params![group_id, now, reason],
    )?;
    Ok(changed > 0)
}

fn collect_ids(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, |row| row.get::<_, String>(0))?;
    collect_rows(rows)
}

/// Rule 2: resolve open design-doc question groups when a design PR merges.
///
/// Matches any open/partially-answered `question` group tied to `task` (either
/// directly via `source_task_id` / `association_task_id`, via a revision of
/// `task`, or as a project-scoped `design_doc` group with no source task whose
/// `source_doc_path` is already used by a group sourced from `task`). Other
/// design tasks in the same project keep their own open groups.
pub(crate) fn resolve_design_doc_question_groups_for_merge_in_tx(
    conn: &Connection,
    task: &Task,
    now: &str,
) -> Result<usize> {
    let ids = match task.project_id.as_deref() {
        Some(project_id) => collect_ids(
            conn,
            "SELECT g.id
               FROM attention_groups g
              WHERE g.kind = 'question'
                AND g.state IN ('open', 'partially_answered')
                AND (
                    g.source_task_id = ?1
                    OR g.association_task_id = ?1
                    OR g.source_task_id IN (SELECT id FROM tasks WHERE parent_task_id = ?1)
                    OR (
                        g.source_kind = 'design_doc'
                        AND g.association_project_id = ?2
                        AND g.source_task_id IS NULL
                        AND g.source_doc_path IS NOT NULL
                        AND EXISTS (
                            SELECT 1 FROM attention_groups linked
                             WHERE linked.source_kind = 'design_doc'
                               AND linked.source_doc_path = g.source_doc_path
                               AND (
                                   linked.source_task_id = ?1
                                   OR linked.association_task_id = ?1
                               )
                        )
                    )
                )",
            params![task.id, project_id],
        )?,
        None => collect_ids(
            conn,
            "SELECT g.id
               FROM attention_groups g
              WHERE g.kind = 'question'
                AND g.state IN ('open', 'partially_answered')
                AND (
                    g.source_task_id = ?1
                    OR g.association_task_id = ?1
                    OR g.source_task_id IN (SELECT id FROM tasks WHERE parent_task_id = ?1)
                )",
            params![task.id],
        )?,
    };

    let mut closed = 0;
    for id in ids {
        if dismiss_group_in_tx(conn, &id, REASON_DESIGN_PR_MERGED, now)? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Rule 3 (project side): dismiss open question groups attached to `project_id`
/// or to any task inside `project_id` when the project is archived.
pub(crate) fn dismiss_open_question_groups_for_project_in_tx(
    conn: &Connection,
    project_id: &str,
    reason: &str,
    now: &str,
) -> Result<usize> {
    let ids = collect_ids(
        conn,
        "SELECT id
           FROM attention_groups
          WHERE kind = 'question'
            AND state IN ('open', 'partially_answered')
            AND (
                association_project_id = ?1
                OR association_task_id IN (SELECT id FROM tasks WHERE project_id = ?1)
                OR source_task_id IN (SELECT id FROM tasks WHERE project_id = ?1)
            )",
        params![project_id],
    )?;

    let mut closed = 0;
    for id in ids {
        if dismiss_group_in_tx(conn, &id, reason, now)? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Rule 3 (task side): dismiss open question groups whose source or associated
/// task is `task_id` when that task finishes (`done`), is archived, or is
/// deleted. Followup groups are intentionally excluded because followups are
/// filed as a task finishes and are meant to outlive it.
pub(crate) fn dismiss_open_question_groups_for_task_in_tx(
    conn: &Connection,
    task_id: &str,
    reason: &str,
    now: &str,
) -> Result<usize> {
    let ids = collect_ids(
        conn,
        "SELECT id
           FROM attention_groups
          WHERE kind = 'question'
            AND state IN ('open', 'partially_answered')
            AND (source_task_id = ?1 OR association_task_id = ?1)",
        params![task_id],
    )?;

    let mut closed = 0;
    for id in ids {
        if dismiss_group_in_tx(conn, &id, reason, now)? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Rule 1 (worker-question withdrawal sync): when a task's operator questions
/// are withdrawn because work restarted or was superseded, mark any still-open
/// `worker_question|` attention members for that task `withdrawn` and recompute
/// their group state so each group closes automatically.
pub(crate) fn withdraw_open_worker_question_groups_for_task_in_tx(
    conn: &Connection,
    task_id: &str,
    reason: &str,
) -> Result<usize> {
    let group_ids = collect_ids(
        conn,
        "SELECT id
           FROM attention_groups
          WHERE kind = 'question'
            AND grouping_key LIKE 'worker_question|%'
            AND state IN ('open', 'partially_answered')
            AND (source_task_id = ?1 OR association_task_id = ?1)",
        params![task_id],
    )?;

    let mut closed = 0;
    for group_id in group_ids {
        conn.execute(
            "UPDATE attentions
                SET answer_state = 'withdrawn', answer = NULL, answered_at = NULL
              WHERE group_id = ?1 AND answer_state = 'open'",
            params![group_id],
        )?;
        recompute_group_state(conn, &group_id, Some(reason), boss_protocol::LAST_STATUS_ACTOR_ENGINE)?;
        let state: String = conn.query_row("SELECT state FROM attention_groups WHERE id = ?1", [&group_id], |r| {
            r.get(0)
        })?;
        if group_is_terminal(&state) {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Rule 1 auto-dismiss predicate, used by group-state recomputation.
///
/// A group auto-dismisses when no member still needs an answer or submission: zero
/// `open` members, zero `answered` members waiting to be consumed by
/// `WorkDb::action_attention_group`, and not a purely-skipped or empty group
/// (those stay live so answers can still be submitted or edited). Followup
/// members whose proposals were accepted (`answer_state = answered`) keep
/// the group actionable until it is actioned.
pub(super) fn members_auto_dismiss_group(members: &[Attention]) -> bool {
    if members.is_empty() {
        return false;
    }
    let open = members.iter().any(|m| m.answer_state == "open");
    let answered = members.iter().any(|m| m.answer_state == "answered");
    let all_skipped = members.iter().all(|m| m.answer_state == "skipped");
    !open && !answered && !all_skipped
}

/// Choose the most specific dismissal reason from a resolved group's member
/// states (used when zero `open` members remain).
pub(super) fn resolved_members_reason(members: &[Attention]) -> &'static str {
    if members.iter().all(|m| m.answer_state == "withdrawn") {
        REASON_ALL_MEMBERS_WITHDRAWN
    } else if members.iter().all(|m| m.answer_state == "dismissed") {
        REASON_ALL_MEMBERS_DISMISSED
    } else if members.iter().all(|m| m.answer_state == "merged") {
        REASON_ALL_MEMBERS_MERGED
    } else {
        REASON_ALL_MEMBERS_RESOLVED
    }
}
