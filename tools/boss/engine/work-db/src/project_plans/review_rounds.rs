//! Round numbering for project-plan editorial review.
//!
//! The three-round cap stops a worker and the automatic reviewer going back and
//! forth on the same piece of work. A revision a person requested is a new
//! piece of work: its first changed-plan submission starts at round 1. Later
//! submissions of that same revision (including a restarted run) still count
//! toward the cap. Engine-created revisions keep the existing count. Origin is
//! the revision's `created_via` stamp, never its title.

use rusqlite::{Connection, OptionalExtension};

use anyhow::Result;
use boss_protocol::{
    AUTOMATIC_REVISION_PREFIXES, CREATED_VIA_BG_COORDINATOR, CREATED_VIA_ENGINE_AUTO,
    CREATED_VIA_ENGINE_REVISION_RECONCILE, ProjectPlanReviewRound, ProjectPlanReviewStatus, TaskKind,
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

/// True when this submission should start a new editorial-review series at
/// round 1: the submitting work item is a person-requested revision, and it
/// is not the same revision that submitted the stored plan.
pub(crate) fn person_requested_revision_starts_new_series(
    tx: &Connection,
    execution_id: &str,
    previous_execution_id: &str,
) -> Result<bool> {
    let Some(current) = submitter_origin_in_tx(tx, execution_id)? else {
        return Ok(false);
    };
    if !is_person_requested_revision(&current.kind, &current.created_via) {
        return Ok(false);
    }
    let previous = submitter_origin_in_tx(tx, previous_execution_id)?;
    Ok(previous.is_none_or(|prev| prev.work_item_id != current.work_item_id))
}

/// 1-based series index so history stays readable when round numbers restart.
/// A new series begins each time a pending round 1 follows a completed round.
pub(crate) fn review_series_for_round(history: &[ProjectPlanReviewRound], next_round: u32) -> u32 {
    let mut series = 1u32;
    let mut last = 0u32;
    for round in history {
        if round.round == 1 && last >= 1 {
            series = series.saturating_add(1);
        }
        last = round.round;
    }
    if next_round == 1 && last >= 1 {
        series = series.saturating_add(1);
    }
    series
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_DOC_COMMENT_PREFIX, CREATED_VIA_MAC_APP,
        CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX, CREATED_VIA_PROGRESSION_PREFIX,
        ProjectPlanReviewVerdict,
    };

    fn round(n: u32) -> ProjectPlanReviewRound {
        ProjectPlanReviewRound::builder()
            .round(n)
            .verdict(ProjectPlanReviewVerdict::RequestChanges)
            .summary("finding")
            .reviewed_at("now")
            .reviewed_by("bg_coordinator")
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
    }

    #[test]
    fn series_increments_when_round_numbers_restart() {
        assert_eq!(review_series_for_round(&[], 1), 1);
        assert_eq!(review_series_for_round(&[round(1), round(2)], 3), 1);
        assert_eq!(review_series_for_round(&[round(1), round(2), round(3)], 1), 2);
        assert_eq!(review_series_for_round(&[round(1), round(2), round(3), round(1)], 2), 2);
    }
}
