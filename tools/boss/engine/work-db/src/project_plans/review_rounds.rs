//! Round numbering for project-plan editorial review.
//!
//! The three-round cap stops a worker and the automatic reviewer going back and
//! forth on the same piece of work. A revision a person requested is a new
//! piece of work: its first changed-plan submission starts at round 1. Later
//! submissions of that same revision (including a restarted run) still count
//! toward the cap, even when another person-requested revision opened a series
//! in between. Engine-created revisions keep the existing count. Origin is
//! the revision's `created_via` stamp, never its title.

use rusqlite::{Connection, OptionalExtension};

use anyhow::Result;
use boss_protocol::{
    AUTOMATIC_REVISION_PREFIXES, CREATED_VIA_BG_COORDINATOR, CREATED_VIA_CONFLICT_RECOVERY_PREFIX,
    CREATED_VIA_ENGINE_AUTO, CREATED_VIA_ENGINE_REVISION_RECONCILE, ProjectPlanReviewRound, ProjectPlanReviewStatus,
    TaskKind,
};

pub(crate) const PROJECT_PLAN_HUMAN_REVISION_REVIEW_ROUNDS_METADATA_KEY: &str =
    "project_plan_human_revision_review_rounds";

/// The mirrored kill switch; absent metadata means on (the flag's default).
pub(crate) fn human_revision_review_rounds_enabled(conn: &Connection) -> Result<bool> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [PROJECT_PLAN_HUMAN_REVISION_REVIEW_ROUNDS_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(!matches!(raw.as_deref(), Some("false" | "0" | "off")))
}

/// Work item that opened the stored plan's current editorial-review series.
/// Unchanged resubmissions rebind `submitted_execution_id` without writing
/// this column, so a later changed plan from the same revision still starts
/// at round 1.
pub(crate) fn review_series_work_item_id_in_tx(tx: &Connection, design_task_id: &str) -> Result<Option<String>> {
    tx.query_row(
        "SELECT review_series_work_item_id FROM project_plan_proposals WHERE design_task_id = ?1",
        [design_task_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Every work item that has opened an editorial-review series on this design.
/// A person-requested revision already in this list continues the count
/// instead of starting another three rounds.
pub(crate) fn review_series_opener_ids_in_tx(tx: &Connection, design_task_id: &str) -> Result<Vec<String>> {
    let row: Option<(Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT review_series_work_item_id, review_series_opener_ids
             FROM project_plan_proposals WHERE design_task_id = ?1",
            [design_task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((current, raw_ids)) = row else {
        return Ok(Vec::new());
    };
    let ids: Vec<String> = match raw_ids.as_deref() {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(raw)?,
        _ => Vec::new(),
    };
    Ok(with_series_opener(ids, current.as_deref()))
}

/// Append `opener` when it is not already recorded.
pub(crate) fn with_series_opener(mut ids: Vec<String>, opener: Option<&str>) -> Vec<String> {
    if let Some(id) = opener.filter(|id| !id.is_empty())
        && !ids.iter().any(|existing| existing == id)
    {
        ids.push(id.to_owned());
    }
    ids
}

pub(crate) fn work_item_id_for_execution_in_tx(tx: &Connection, execution_id: &str) -> Result<Option<String>> {
    Ok(submitter_origin_in_tx(tx, execution_id)?.map(|origin| origin.work_item_id))
}

/// True when this submission should start a new editorial-review series at
/// round 1: the submitting work item is a person-requested revision that has
/// not already opened a series on this design.
pub(crate) fn person_requested_revision_starts_new_series(
    tx: &Connection,
    execution_id: &str,
    series_opener_ids: &[String],
) -> Result<bool> {
    let Some(current) = submitter_origin_in_tx(tx, execution_id)? else {
        return Ok(false);
    };
    if !is_person_requested_revision(&current.kind, &current.created_via) {
        return Ok(false);
    }
    Ok(!series_opener_ids.iter().any(|id| id == &current.work_item_id))
}

/// Series already recorded on history, ignoring owner-decision / merge-signoff
/// rows that repeat the current round number.
pub(crate) fn review_series_of_history(history: &[ProjectPlanReviewRound]) -> u32 {
    let mut series = 1u32;
    let mut last = 0u32;
    for round in history.iter().filter(|round| counts_as_editorial_round(round)) {
        if let Some(stored) = round.series {
            series = stored;
        } else if round.round == 1 && last >= 1 {
            series = series.saturating_add(1);
        }
        last = round.round;
    }
    series
}

/// 1-based series index so history stays readable when round numbers restart.
/// A new series begins each time a pending round 1 follows a completed
/// editorial round, except an in-series owner decision after a round-1
/// escalation (history ends `[1, owner-1]`).
pub(crate) fn review_series_for_round(history: &[ProjectPlanReviewRound], next_round: u32) -> u32 {
    let series = review_series_of_history(history);
    let last = last_editorial_round(history);
    let last_is_round_one_owner_decision =
        last == 1 && history.last().is_some_and(|round| !counts_as_editorial_round(round));
    if next_round == 1 && last >= 1 && !last_is_round_one_owner_decision {
        series.saturating_add(1)
    } else {
        series
    }
}

fn counts_as_editorial_round(round: &ProjectPlanReviewRound) -> bool {
    round.event_id.is_some() || round.escalated
}

fn last_editorial_round(history: &[ProjectPlanReviewRound]) -> u32 {
    history
        .iter()
        .rev()
        .find(|round| counts_as_editorial_round(round))
        .map(|round| round.round)
        .unwrap_or(0)
}

pub(crate) fn review_series_note(series: u32, person_requested_reset: bool) -> Option<&'static str> {
    if person_requested_reset {
        Some(
            "A person requested this design revision, so editorial review starts at round 1 of 3. \
             prior_rounds lists every earlier completed round in chronological order, including \
             previous series.",
        )
    } else if series > 1 {
        Some(
            "Round numbers restart at 1 for this series. prior_rounds lists every earlier \
             completed round in chronological order, including previous series.",
        )
    } else {
        None
    }
}

/// Next round under the delivery-fix counting rules, before a person-requested
/// revision reset is applied.
pub(crate) fn next_round_preserving_cap(status: ProjectPlanReviewStatus, round: u32, max_rounds: u32) -> u32 {
    match status {
        ProjectPlanReviewStatus::Pending if round > 0 => round,
        ProjectPlanReviewStatus::Approved
        | ProjectPlanReviewStatus::AwaitingMergeApproval
        | ProjectPlanReviewStatus::Pending
        | ProjectPlanReviewStatus::ChangesRequested
        | ProjectPlanReviewStatus::Escalated => round.saturating_add(1).min(max_rounds),
    }
}

struct SubmitterOrigin {
    work_item_id: String,
    kind: String,
    created_via: String,
}

fn submitter_origin_in_tx(tx: &Connection, execution_id: &str) -> Result<Option<SubmitterOrigin>> {
    tx.query_row(
        "SELECT t.id, t.kind, COALESCE(t.created_via, '')
         FROM work_executions we
         JOIN tasks t ON t.id = we.work_item_id
         WHERE we.id = ?1",
        [execution_id],
        |row| {
            Ok(SubmitterOrigin {
                work_item_id: row.get(0)?,
                kind: row.get(1)?,
                created_via: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn is_person_requested_revision(kind: &str, created_via: &str) -> bool {
    kind == TaskKind::Revision.as_str() && !is_engine_created_revision_origin(created_via)
}

fn is_engine_created_revision_origin(created_via: &str) -> bool {
    AUTOMATIC_REVISION_PREFIXES
        .iter()
        .any(|prefix| created_via.starts_with(prefix))
        || created_via == CREATED_VIA_ENGINE_AUTO
        || created_via == CREATED_VIA_ENGINE_REVISION_RECONCILE
        || created_via.starts_with(CREATED_VIA_BG_COORDINATOR)
        || created_via.starts_with(CREATED_VIA_CONFLICT_RECOVERY_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_CONFLICT_RECOVERY_PREFIX, CREATED_VIA_DOC_COMMENT_PREFIX,
        CREATED_VIA_MAC_APP, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX,
        CREATED_VIA_PROGRESSION_PREFIX, LAST_STATUS_ACTOR_HUMAN, ProjectPlanReviewVerdict,
    };

    fn round(n: u32) -> ProjectPlanReviewRound {
        ProjectPlanReviewRound::builder()
            .round(n)
            .verdict(ProjectPlanReviewVerdict::RequestChanges)
            .summary("finding")
            .reviewed_at("now")
            .reviewed_by("bg_coordinator")
            .event_id(format!("evt-{n}"))
            .build()
    }

    fn owner_decision(n: u32) -> ProjectPlanReviewRound {
        ProjectPlanReviewRound::builder()
            .round(n)
            .verdict(ProjectPlanReviewVerdict::Approve)
            .summary("Owner approved the stored project plan as-is.")
            .reviewed_at("now")
            .reviewed_by(LAST_STATUS_ACTOR_HUMAN)
            .escalated(false)
            .build()
    }

    #[test]
    fn person_requested_origin_uses_created_via_not_title() {
        assert!(is_person_requested_revision("revision", CREATED_VIA_MAC_APP));
        assert!(is_person_requested_revision(
            "revision",
            &format!("{CREATED_VIA_DOC_COMMENT_PREFIX}design:doc")
        ));
        assert!(is_person_requested_revision("revision", "operator"));
        assert!(!is_person_requested_revision("design", CREATED_VIA_MAC_APP));
        assert!(!is_person_requested_revision(
            "revision",
            &format!("{CREATED_VIA_PR_REVIEW_PREFIX}exec_1")
        ));
        assert!(!is_person_requested_revision(
            "revision",
            &format!("{CREATED_VIA_CI_FIX_PREFIX}crm_1")
        ));
        assert!(!is_person_requested_revision(
            "revision",
            &format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}crz_1")
        ));
        assert!(!is_person_requested_revision(
            "revision",
            &format!("{CREATED_VIA_PROGRESSION_PREFIX}exec_1")
        ));
        assert!(!is_person_requested_revision("revision", CREATED_VIA_ENGINE_AUTO));
        assert!(!is_person_requested_revision(
            "revision",
            &format!("{CREATED_VIA_CONFLICT_RECOVERY_PREFIX}task_conflict")
        ));
    }

    #[test]
    fn series_increments_when_round_numbers_restart() {
        assert_eq!(review_series_for_round(&[], 1), 1);
        assert_eq!(review_series_for_round(&[round(1), round(2)], 3), 1);
        assert_eq!(review_series_for_round(&[round(1), round(2), round(3)], 1), 2);
        assert_eq!(review_series_for_round(&[round(1), round(2), round(3), round(1)], 2), 2);
    }

    #[test]
    fn series_does_not_restart_after_round_one_escalation_owner_decision() {
        let history = [round(1), owner_decision(1)];
        assert_eq!(review_series_of_history(&history), 1);
        assert_eq!(review_series_for_round(&history, 1), 1);
        assert_eq!(review_series_for_round(&history, 2), 1);
    }

    #[test]
    fn with_series_opener_records_each_work_item_once() {
        let first = with_series_opener(Vec::new(), Some("task-a"));
        assert_eq!(first, ["task-a"]);
        let second = with_series_opener(first, Some("task-b"));
        assert_eq!(second, ["task-a", "task-b"]);
        assert_eq!(with_series_opener(second.clone(), Some("task-a")), second);
        assert_eq!(with_series_opener(second.clone(), None), second);
    }
}
