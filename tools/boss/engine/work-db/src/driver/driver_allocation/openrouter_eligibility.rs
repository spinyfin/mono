//! Which launches automatic allocation may place on OpenRouter.
//!
//! The OpenRouter traffic share is offered to small coding work and small
//! revisions of implementation tasks only, so the share is a fraction of that
//! work rather than of everything. Explicit pins, review members and
//! pool-pinned kinds are decided before allocation and are never filtered here.

use boss_protocol::{
    CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_CONFLICT_RECOVERY_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX,
    CREATED_VIA_PROGRESSION_REBASE_PREFIX,
};
use rusqlite::{Connection, OptionalExtension, params};

use super::{openrouter_traffic_allocation_enabled, trial_launch_class};
use crate::*;

/// Provenance stamps of revisions that repair CI or resolve conflicts. They
/// run as ordinary revision executions, so the execution kind cannot tell
/// them apart from a revision that changes code.
const REPAIR_CREATED_VIA_PREFIXES: [&str; 4] = [
    CREATED_VIA_CI_FIX_PREFIX,
    CREATED_VIA_MERGE_CONFLICT_PREFIX,
    CREATED_VIA_CONFLICT_RECOVERY_PREFIX,
    CREATED_VIA_PROGRESSION_REBASE_PREFIX,
];

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct TaskFacts {
    kind: String,
    reasoning: Option<String>,
    effort_level: Option<String>,
    created_via: String,
    ci_fix_intent: bool,
    description: String,
}

sql_table_mapper! {
    const SELECT_TASK_FACTS from "tasks";
    fn map_task_facts -> TaskFacts {
        kind, reasoning, effort_level, created_via, ci_fix_intent, description,
    }
}

impl TaskFacts {
    fn load(conn: &Connection, task_id: &str) -> Result<Option<Self>> {
        Ok(conn
            .query_row(
                &format!("{SELECT_TASK_FACTS} WHERE id = ?1"),
                params![task_id],
                map_task_facts,
            )
            .optional()?)
    }

    fn has_critical_finding(&self) -> bool {
        boss_pr_review::parse_revision_finding_sections(&self.description)
            .iter()
            .any(|section| section.severity == boss_pr_review::ReviewFindingSeverity::Critical)
    }

    fn repairs_ci_or_conflicts(&self) -> bool {
        self.ci_fix_intent
            || REPAIR_CREATED_VIA_PREFIXES
                .iter()
                .any(|prefix| self.created_via.starts_with(prefix))
    }

    /// Unset effort is not small.
    fn is_small(&self) -> bool {
        matches!(
            self.effort_level.as_deref().and_then(|value| value.parse().ok()),
            Some(EffortLevel::Trivial | EffortLevel::Small)
        )
    }
}

/// Whether automatic allocation may place this launch on OpenRouter. All of:
///
/// - the `openrouter_traffic_allocation` switch is on;
/// - the launch implements or revises code, and is not a CI fix or conflict
///   resolution;
/// - reasoning is `standard` and effort is `trivial` or `small` (unset values
///   do not qualify);
/// - for a revision, the task at the root of its chain is implementation work
///   (its own effort and reasoning decide eligibility, not the root's size),
///   and no parsed finding section in its description is `critical` (revisions
///   with only lower-severity or no finding sections stay eligible).
pub(super) fn allows(
    conn: &Connection,
    work_item_id: &str,
    kind: &ExecutionKind,
    task_kind: &TaskKind,
) -> Result<bool> {
    if !openrouter_traffic_allocation_enabled(conn)? {
        return Ok(false);
    }
    qualifies_for_small_coding(conn, work_item_id, kind, task_kind)
}

/// Pure task-eligibility rule for DeepSeek's small-coding share, independent
/// of the `openrouter_traffic_allocation` kill switch. Reused by both live
/// allocation and the 7-day qualification report so the two never drift.
pub(super) fn qualifies_for_small_coding(
    conn: &Connection,
    work_item_id: &str,
    kind: &ExecutionKind,
    task_kind: &TaskKind,
) -> Result<bool> {
    let Some(class) = trial_launch_class(task_kind, kind) else {
        return Ok(false);
    };
    // The revision class also covers other runs against a revision row, such
    // as CI remediation; only the revision execution itself writes the change.
    let revision = class == "revision";
    if revision && *kind != ExecutionKind::RevisionImplementation {
        return Ok(false);
    }
    let Some(task) = TaskFacts::load(conn, work_item_id)? else {
        return Ok(false);
    };
    let standard = task.reasoning.as_deref().and_then(|value| value.parse().ok()) == Some(ReasoningMode::Standard);
    if !standard || !task.is_small() || task.repairs_ci_or_conflicts() {
        return Ok(false);
    }
    if !revision {
        return Ok(true);
    }
    if task.has_critical_finding() {
        return Ok(false);
    }
    let root_id = chain_root(conn, work_item_id)?;
    let Some(root) = TaskFacts::load(conn, &root_id)? else {
        return Ok(false);
    };
    let root_implements = matches!(
        root.kind.parse(),
        Ok(TaskKind::Task | TaskKind::Chore | TaskKind::Followup | TaskKind::ProjectTask)
    );
    Ok(root_implements)
}

/// Count how many task/chore/revision launches created in the last 7 days
/// qualified for DeepSeek's small-coding rule. Uses [`qualifies_for_small_coding`]
/// directly so the report always matches live dispatch.
pub(crate) fn recent_deepseek_qualification(
    conn: &Connection,
    now_epoch_s: i64,
) -> Result<boss_protocol::OpenRouterDeepSeekQualificationWindow> {
    const WINDOW_DAYS: u32 = 7;
    let cutoff = now_epoch_s.saturating_sub(i64::from(WINDOW_DAYS) * 86_400);
    let mut stmt = conn.prepare_cached(
        "SELECT we.work_item_id, we.kind, t.kind, we.created_at
           FROM work_executions we
           JOIN tasks t ON t.id = we.work_item_id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut total_launches = 0u32;
    let mut qualified_launches = 0u32;
    for row in rows {
        let (work_item_id, exec_kind_raw, task_kind_raw, created_at) = row?;
        let Some(epoch) = boss_engine_utils::iso8601::parse_stored_timestamp(&created_at) else {
            continue;
        };
        if epoch < cutoff {
            continue;
        }
        let (Ok(exec_kind), Ok(task_kind)) = (
            exec_kind_raw.parse::<ExecutionKind>(),
            task_kind_raw.parse::<TaskKind>(),
        ) else {
            continue;
        };
        if trial_launch_class(&task_kind, &exec_kind).is_none() {
            continue;
        }
        if matches!(exec_kind, ExecutionKind::PrReview | ExecutionKind::PrReviewGuide) {
            continue;
        }
        total_launches = total_launches.saturating_add(1);
        if qualifies_for_small_coding(conn, &work_item_id, &exec_kind, &task_kind)? {
            qualified_launches = qualified_launches.saturating_add(1);
        }
    }
    Ok(boss_protocol::OpenRouterDeepSeekQualificationWindow {
        window_days: WINDOW_DAYS,
        qualified_launches,
        total_launches,
    })
}
