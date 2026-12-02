//! Lifecycle closure rules and one-time cleanup migration for `attention_groups`.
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
//! - Legacy cleanup: any pre-existing `engine_health_*` per-project question
//!   fan-out groups are dismissed on migration (`"engine_health_legacy_fanout"`).

use super::*;

pub(crate) const MIGRATION_ID: &str = "20261202_0725_attention_group_lifecycle_cleanup";

pub const REASON_DESIGN_PR_MERGED: &str = "design_pr_merged";
pub const REASON_PROJECT_ARCHIVED: &str = "project_archived";
pub const REASON_SOURCE_TASK_DONE: &str = "source_task_done";
pub const REASON_SOURCE_TASK_ARCHIVED: &str = "source_task_archived";
pub const REASON_SOURCE_TASK_DELETED: &str = "source_task_deleted";
pub const REASON_ALL_MEMBERS_DISMISSED: &str = "all_members_dismissed";
pub const REASON_ALL_MEMBERS_WITHDRAWN: &str = "all_members_withdrawn";
pub const REASON_ALL_MEMBERS_MERGED: &str = "all_members_merged";
pub const REASON_ALL_MEMBERS_RESOLVED: &str = "all_members_resolved";
pub const REASON_ENGINE_HEALTH_LEGACY_FANOUT: &str = "engine_health_legacy_fanout";

/// Counts recorded by [`migrate_attention_group_lifecycle`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AttentionLifecycleMigrationReport {
    pub engine_health_legacy: usize,
    pub design_pr_merged: usize,
    pub project_archived: usize,
    pub source_task_closed: usize,
    pub members_resolved: usize,
}

impl AttentionLifecycleMigrationReport {
    pub fn total_closed(&self) -> usize {
        self.engine_health_legacy
            + self.design_pr_merged
            + self.project_archived
            + self.source_task_closed
            + self.members_resolved
    }
}

/// Dismiss a single non-terminal group inside an open transaction, rejecting
/// any staged followup proposals so they never sit `proposed` after the group
/// closes. Lifecycle callers stamp proposals as `policy` with
/// `auto-closed: <reason>`; the explicit group-dismiss path uses
/// [`mark_followup_group_proposals_rejected_in_tx`] directly with `human`.
pub(super) fn dismiss_group_in_tx(conn: &Connection, group_id: &str, reason: &str, now: &str) -> Result<bool> {
    dismiss_group_as_actor_in_tx(conn, group_id, reason, now, boss_protocol::LAST_STATUS_ACTOR_ENGINE)
}

pub(super) fn dismiss_group_as_actor_in_tx(
    conn: &Connection,
    group_id: &str,
    reason: &str,
    now: &str,
    actor: &str,
) -> Result<bool> {
    let members = members_in_tx(conn, group_id)?;
    let human = actor == LAST_STATUS_ACTOR_HUMAN;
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

/// Rule 1 auto-dismiss predicate, shared by group-state recomputation and the
/// one-time migration sweep.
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

/// Answers ready for submission, including a mixture of answered, withdrawn,
/// dismissed and skipped members. Both migration recovery and live submission
/// use this predicate; unanswered and empty groups cannot produce work.
pub(super) fn members_ready_for_submission(members: &[Attention]) -> bool {
    members.iter().any(|m| m.answer_state == "answered") && members.iter().all(|m| m.answer_state != "open")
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

/// One-time migration (`20261202_0725_attention_group_lifecycle_cleanup`):
/// 1. Adds `attention_groups.dismissed_reason` if absent.
/// 2. Sweeps pre-existing open / `partially_answered` attention groups,
///    applying legacy engine-health cleanup and Rules 1–3, and logs the counts.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    let report = migrate_with_report(conn)?;
    if report.total_closed() > 0 {
        tracing::info!(
            engine_health_legacy = report.engine_health_legacy,
            design_pr_merged = report.design_pr_merged,
            project_archived = report.project_archived,
            source_task_closed = report.source_task_closed,
            members_resolved = report.members_resolved,
            total_closed = report.total_closed(),
            "attention_group_lifecycle_cleanup migration closed stale open attention groups",
        );
    } else {
        tracing::debug!("attention_group_lifecycle_cleanup migration found no stale open attention groups");
    }
    Ok(())
}

pub fn migrate_with_report(conn: &Connection) -> Result<AttentionLifecycleMigrationReport> {
    if !crate::schema_init::table_has_column(conn, "attention_groups", "dismissed_reason")? {
        conn.execute_batch("ALTER TABLE attention_groups ADD COLUMN dismissed_reason TEXT")?;
    }

    let now = now_string();
    let mut report = AttentionLifecycleMigrationReport::default();

    // 1. Legacy engine-health per-project question fan-out (e.g. the 2026-10-30
    //    `engine_health_coordinator_restart|<project>` burst).
    let engine_health_ids = collect_ids(
        conn,
        "SELECT id
           FROM attention_groups
          WHERE state IN ('open', 'partially_answered')
            AND grouping_key LIKE 'engine_health_%'",
        [],
    )?;
    for id in engine_health_ids {
        if dismiss_group_in_tx(conn, &id, REASON_ENGINE_HEALTH_LEGACY_FANOUT, &now)? {
            report.engine_health_legacy += 1;
        }
    }

    // 2. Rule 2: design-doc question groups whose design task is done (PR merged).
    let design_merged_ids = collect_ids(
        conn,
        "SELECT g.id
           FROM attention_groups g
          WHERE g.kind = 'question'
            AND g.source_kind = 'design_doc'
            AND g.state IN ('open', 'partially_answered')
            AND (
                EXISTS (
                    SELECT 1 FROM tasks t
                     WHERE t.id = g.source_task_id
                       AND (t.status = 'done' OR t.deleted_at IS NOT NULL)
                )
                OR (
                    g.source_task_id IS NULL
                    AND g.source_doc_path IS NOT NULL
                    AND EXISTS (
                        SELECT 1 FROM attention_groups linked
                        JOIN tasks t ON t.id = COALESCE(linked.source_task_id, linked.association_task_id)
                         WHERE linked.source_kind = 'design_doc'
                           AND linked.source_doc_path = g.source_doc_path
                           AND linked.association_project_id = g.association_project_id
                           AND t.kind IN ('design', 'design_postmortem')
                           AND t.status = 'done'
                    )
                )
            )",
        [],
    )?;
    for id in design_merged_ids {
        if dismiss_group_in_tx(conn, &id, REASON_DESIGN_PR_MERGED, &now)? {
            report.design_pr_merged += 1;
        }
    }

    // 3. Rule 3 (project side): open question groups on archived projects.
    let archived_project_ids = collect_ids(
        conn,
        "SELECT g.id
           FROM attention_groups g
          WHERE g.kind = 'question'
            AND g.state IN ('open', 'partially_answered')
            AND (
                EXISTS (
                    SELECT 1 FROM projects p
                     WHERE p.id = g.association_project_id
                       AND p.status = 'archived'
                )
                OR EXISTS (
                    SELECT 1 FROM tasks t
                      JOIN projects p ON p.id = t.project_id
                     WHERE (t.id = g.source_task_id OR t.id = g.association_task_id)
                       AND p.status = 'archived'
                )
            )",
        [],
    )?;
    for id in archived_project_ids {
        if dismiss_group_in_tx(conn, &id, REASON_PROJECT_ARCHIVED, &now)? {
            report.project_archived += 1;
        }
    }

    // 4. Rule 3 (task side): open question groups whose source or associated
    //    task is finished (`done`), `archived`, or deleted.
    let closed_task_groups: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT g.id,
                    CASE
                        WHEN t.status = 'done' THEN ?1
                        WHEN t.status = 'archived' THEN ?2
                        ELSE ?3
                    END AS reason
               FROM attention_groups g
               JOIN tasks t ON t.id = COALESCE(g.source_task_id, g.association_task_id)
              WHERE g.kind = 'question'
                AND g.state IN ('open', 'partially_answered')
                AND (t.status IN ('done', 'archived') OR t.deleted_at IS NOT NULL)",
        )?;
        collect_rows(stmt.query_map(
            params![
                REASON_SOURCE_TASK_DONE,
                REASON_SOURCE_TASK_ARCHIVED,
                REASON_SOURCE_TASK_DELETED
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)?
    };
    for (id, reason) in closed_task_groups {
        if dismiss_group_in_tx(conn, &id, &reason, &now)? {
            report.source_task_closed += 1;
        }
    }

    // 5. Rule 1: remaining open / partially_answered groups whose members
    //    match the runtime auto-dismiss predicate (no open answers left to
    //    consume). Answered question groups are picked up by the automatic
    //    submission recovery pass; never dismiss their unconsumed answers.
    let resolved_member_ids = collect_ids(
        conn,
        "SELECT g.id
           FROM attention_groups g
          WHERE g.state IN ('open', 'partially_answered')
            AND NOT EXISTS (
                SELECT 1 FROM attentions a
                 WHERE a.group_id = g.id
                   AND a.answer_state = 'open'
            )",
        [],
    )?;
    for id in resolved_member_ids {
        let members = members_in_tx(conn, &id)?;
        if members_ready_for_submission(&members) {
            continue;
        }
        if !members_auto_dismiss_group(&members) {
            continue;
        }
        let reason = resolved_members_reason(&members);
        if dismiss_group_in_tx(conn, &id, reason, &now)? {
            report.members_resolved += 1;
        }
    }

    Ok(report)
}
