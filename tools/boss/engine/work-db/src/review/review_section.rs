//! Which labelled section of the Review column a card is grouped under.
//!
//! The Review column always shows every card, grouped into sections. The
//! grouping is engine state — it is derived from facts only the engine has
//! resolved (`ready_for_review`, `ai_review_state`, the in-progress revision
//! flags, the polled CI and mergeability facts) — so it is computed here and
//! shipped on `Task::review_section`. The macOS client renders the key it is
//! given and never re-derives it.

use boss_engine_board_gesture::BoardRow;
use boss_protocol::{BoardColumn, ReviewSection, Task, TaskKind, TaskStatus};
use std::collections::{HashMap, HashSet};

use crate::{
    AI_REVIEW_STATE_NOT_REVIEWED, AI_REVIEW_STATE_REVIEW_QUEUED, AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS,
    AI_REVIEW_STATE_REVIEWING, Connection, Result,
};

/// Resolve the Review-column section of `task`, or `None` when the row is not
/// a Review-lane card (its board position is some other column, or it sits in
/// Done's "Merging" group, or it is a revision). The exception is a card with
/// an open owner question: it is always Needs Attention, regardless of lane,
/// Done grouping, or revision kind.
///
/// A revision without an open owner question is never a Review card. While
/// its PR's automated review runs it is held in Doing; once consolidated it
/// folds into its parent's card as an inline revision line. Its own
/// `in_review` status describes that fold, not a place on the board.
///
/// Open owner questions take precedence over family writers, including writers
/// waiting on the decision itself. The runtime rollback restores the former
/// writer-first placement. Merge-intent `needs_review` ("Review before merging")
/// is Ready, with the owner-action text and any CI facts still on the card.
/// Unanswered operator questions sit in Needs Attention, regardless of their
/// prior lane. Then named blocks, AI review, readiness and pending work. A
/// card cannot be Blocked without a visible reason. Run after revision, CI,
/// merge and status projections.
pub fn classify_review_section(task: &Task) -> Option<ReviewSection> {
    classify_review_section_for_family(
        task,
        task.has_in_progress_revision && !task.in_revision_blocked_only,
        true,
    )
}

fn classify_review_section_for_family(
    task: &Task,
    family_writer_live: bool,
    owner_question_priority: bool,
) -> Option<ReviewSection> {
    let writer_live = family_writer_live || (task.has_in_progress_revision && !task.in_revision_blocked_only);
    if has_open_owner_question(task) {
        if writer_live && !owner_question_priority {
            return if task.kind == TaskKind::Revision {
                None
            } else {
                Some(ReviewSection::InRevision)
            };
        }
        return Some(ReviewSection::NeedsAttention);
    }
    if task.kind == TaskKind::Revision {
        return None;
    }
    let position = BoardRow {
        status: task.status.clone(),
        autostart: task.autostart,
        deferred: task.deferred,
        blocked_reason: task.blocked_reason.clone(),
        merge_queue_state: task.merge_queue_state.clone(),
        has_open_question: has_open_owner_question(task),
    }
    .position();
    if position.column != BoardColumn::Review || position.group.is_some() {
        return None;
    }

    if task.has_in_progress_revision && !task.in_revision_blocked_only {
        return Some(ReviewSection::InRevision);
    }
    if crate::review_section_reason::owner_action(task).is_some() {
        return Some(ReviewSection::Ready);
    }
    if crate::review_section_reason::blocking_reason(task, task.ci_attempt_budget).is_some() {
        return Some(ReviewSection::Blocked);
    }
    if task.has_in_progress_revision {
        return Some(ReviewSection::InRevision);
    }
    if matches!(
        task.ai_review_state.as_deref(),
        Some(AI_REVIEW_STATE_REVIEWING | AI_REVIEW_STATE_REVIEW_QUEUED)
    ) {
        return Some(ReviewSection::AiReview);
    }
    if matches!(
        task.ai_review_state.as_deref(),
        Some(AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS | AI_REVIEW_STATE_NOT_REVIEWED)
    ) {
        return Some(ReviewSection::Pending);
    }
    if task.ready_for_review || is_conflicting_ready(task) {
        return Some(ReviewSection::Ready);
    }
    Some(ReviewSection::Pending)
}

/// The open-question projection is authoritative; attention text and blocked
/// reasons alone never ask the owner anything. Shared with Navigator.
pub(crate) fn has_open_owner_question(task: &Task) -> bool {
    task.operator_question.is_some()
}

/// True when the card would sit in Review's Ready section if its
/// queue-rejection label were absent. Settle uses this so a presentation
/// badge cannot skip the AI-review and other Ready gates.
pub fn would_be_ready_without_queue_rejection(task: &Task) -> bool {
    let mut without_rejection = task.clone();
    without_rejection.merge_blocking_state = None;
    without_rejection.ready_for_review = is_ready_ignoring_mergeability(&without_rejection)
        && without_rejection.pr_mergeable_state.as_deref() == Some("mergeable");
    classify_review_section(&without_rejection) == Some(ReviewSection::Ready)
}

/// Shared "otherwise ready" checks that both `ready_for_review` and the
/// conflicting-PR Ready section use. Mergeability is left to the caller
/// so `attach_ready_for_review_flag` can require `mergeable` while
/// [`classify_review_section`] can accept a conflicting PR.
pub(crate) fn is_ready_ignoring_mergeability(task: &Task) -> bool {
    task.status == TaskStatus::InReview
        && task.pr_url.is_some()
        && task.blocked_reason.is_none()
        && !task.has_in_progress_revision
        && task.ci_required_state.as_deref() == Some("success")
}

fn is_conflicting_ready(task: &Task) -> bool {
    task.pr_mergeable_state.as_deref() == Some("conflicting") && is_ready_ignoring_mergeability(task)
}

/// Set `review_section` on every task and chore. Called by `get_work_tree`
/// and by the single-row projection path after the attaches it reads.
pub(crate) fn attach_review_section(conn: &Connection, tasks: &mut [Task], chores: &mut [Task]) {
    let budgets = crate::review_section_reason::product_ci_budgets(conn, tasks, chores).unwrap_or_else(|error| {
        tracing::warn!(?error, "Review card CI budget lookup failed");
        Default::default()
    });
    let owner_question_priority = crate::owner_question_placement::enabled(conn).unwrap_or_else(|error| {
        tracing::warn!(
            ?error,
            "Owner question placement lookup failed; keeping questions visible"
        );
        true
    });
    let family_writer_live = if owner_question_priority {
        HashSet::new()
    } else {
        family_writer_live_by_id(conn, tasks, chores)
    };
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        let budget = task
            .ci_attempt_budget
            .or_else(|| budgets.get(&task.product_id).copied())
            .map(crate::blocking::clamp_ci_budget);
        attach_review_card_for_family(
            task,
            budget,
            family_writer_live.contains(&task.id),
            owner_question_priority,
        );
    }
}

/// Ids of every family member that shares a chain with a queued or dispatched
/// `revision_implementation` writer. Running and waiting_human writers are
/// already the owner's turn or in-progress work; they do not fold a question.
fn family_writer_live_by_id(conn: &Connection, tasks: &[Task], chores: &[Task]) -> HashSet<String> {
    // `classify_review_section_for_family` only consults `family_writer_live`
    // when a card has an open owner question; skip the query when none does.
    if !tasks.iter().chain(chores).any(has_open_owner_question) {
        return HashSet::new();
    }
    let writers = revision_implementation_writers(conn, tasks).unwrap_or_else(|error| {
        tracing::warn!(?error, "Revision writer lookup for review section failed");
        Default::default()
    });
    if writers.is_empty() {
        return HashSet::new();
    }
    let mut lookup: HashMap<String, (TaskKind, Option<String>)> = HashMap::new();
    for task in tasks.iter().chain(chores) {
        lookup.insert(task.id.clone(), (task.kind.clone(), task.parent_task_id.clone()));
    }
    let mut live_roots = HashSet::new();
    for writer in &writers {
        let mut cur = writer.clone();
        for _ in 0..20 {
            let Some((kind, parent)) = lookup.get(&cur) else {
                break;
            };
            if *kind != TaskKind::Revision {
                live_roots.insert(cur);
                break;
            }
            let Some(parent) = parent.clone() else {
                break;
            };
            cur = parent;
        }
    }
    let mut live_members = HashSet::new();
    for id in lookup.keys() {
        let mut cur = id.clone();
        for _ in 0..20 {
            let Some((kind, parent)) = lookup.get(&cur) else {
                break;
            };
            if *kind != TaskKind::Revision {
                if live_roots.contains(&cur) {
                    live_members.insert(id.clone());
                }
                break;
            }
            let Some(parent) = parent.clone() else {
                break;
            };
            cur = parent;
        }
    }
    live_members
}

fn revision_implementation_writers(conn: &Connection, tasks: &[Task]) -> Result<HashSet<String>> {
    let ids: HashSet<&str> = tasks
        .iter()
        .filter(|task| task.kind == TaskKind::Revision)
        .map(|task| task.id.as_str())
        .collect();
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    // Status-first lookup so a large board does not bind every revision id
    // through json_each. Queued revision writers are few; intersect with the
    // loaded set so other products in the same database cannot leak in.
    let mut stmt = conn.prepare(
        "SELECT DISTINCT work_item_id FROM work_executions
         WHERE status IN ('queued', 'ready', 'waiting_dependency', 'claimed')
           AND kind = 'revision_implementation'",
    )?;
    let mut writers = HashSet::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if ids.contains(id.as_str()) {
            writers.insert(id);
        }
    }
    Ok(writers)
}

#[cfg(test)]
fn attach_review_card(task: &mut Task, ci_budget: Option<i64>) {
    attach_review_card_for_family(task, ci_budget, false, true);
}

fn attach_review_card_for_family(
    task: &mut Task,
    ci_budget: Option<i64>,
    family_writer_live: bool,
    owner_question_priority: bool,
) {
    task.review_section = classify_review_section_for_family(task, family_writer_live, owner_question_priority);
    if has_open_owner_question(task) && task.review_section == Some(ReviewSection::NeedsAttention) {
        task.board_folded_revision = false;
    }
    if task.review_section.is_some() {
        let composed_reason = crate::review_section_reason::card_reason(task, ci_budget);
        let summary = composed_reason
            .as_ref()
            .map(|_| crate::review_section_reason::card_summary(task))
            .or_else(|| (task.status == TaskStatus::Blocked).then(|| crate::review_section_reason::card_summary(task)));
        task.review_blocked_reason = composed_reason;
        task.review_card_summary = summary;
    } else if task.status == TaskStatus::Active && task.review_blocked_category.is_some() {
        // Active card held in PendingReview with a stored diagnosis: keep the
        // stored diagnosis and derive its compact card summary.
        task.review_card_summary = task
            .review_blocked_reason
            .as_ref()
            .map(|_| crate::review_section_reason::card_summary(task));
    } else {
        task.review_blocked_category = None;
        task.review_blocked_reason = None;
        task.review_card_summary =
            (task.status == TaskStatus::Blocked).then(|| crate::review_section_reason::card_summary(task));
    }
}

/// Set `pr_updated_at` on every Review-lane card from `tasks.pr_updated_at`
/// (GitHub's `updatedAt` for the bound PR, written by the merge poller). One
/// batched query over the cards that can use it; every other row keeps `None`.
pub fn attach_pr_updated_at(conn: &Connection, tasks: &mut [Task], chores: &mut [Task]) -> Result<()> {
    let ids: Vec<String> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|row| row.review_section.is_some())
        .map(|row| row.id.clone())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let placeholders = (1..=ids.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT id, pr_updated_at FROM tasks WHERE id IN ({placeholders}) AND NULLIF(pr_updated_at, '') IS NOT NULL"
    );
    let mut stmt = conn.prepare(&sql)?;
    let found: std::collections::HashMap<String, String> = stmt
        .query_map(rusqlite::params_from_iter(ids.iter()), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for row in tasks.iter_mut().chain(chores.iter_mut()) {
        row.pr_updated_at = found.get(&row.id).cloned();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Review-lane card that is ready by every measure: open PR, CI green,
    /// mergeable, nothing running. Each test perturbs one fact from here.
    fn ready_card() -> Task {
        let mut t = Task::builder()
            .id("t1")
            .product_id("prod_1")
            .kind(TaskKind::Chore)
            .name("n")
            .description("")
            .status(TaskStatus::InReview)
            .created_at("")
            .updated_at("")
            .pr_url("https://github.com/org/repo/pull/1")
            .build();
        t.ci_required_state = Some("success".to_owned());
        t.pr_mergeable_state = Some("mergeable".to_owned());
        t.ready_for_review = true;
        t
    }

    fn with_ai_state(mut t: Task, state: &str) -> Task {
        t.ai_review_state = Some(state.to_owned());
        t
    }

    fn in_revision(mut t: Task) -> Task {
        t.has_in_progress_revision = true;
        t.ready_for_review = false;
        t
    }

    /// A revision is never a Review card, whatever its status or PR facts:
    /// in AI review it stays in Doing, and once consolidated it folds into
    /// its parent's card.
    #[test]
    fn a_revision_never_has_a_review_section() {
        for status in [TaskStatus::InReview, TaskStatus::Blocked, TaskStatus::Active] {
            let mut revision = ready_card();
            revision.kind = TaskKind::Revision;
            revision.status = status.clone();
            assert_eq!(classify_review_section(&revision), None, "{status:?}");
        }
    }

    #[test]
    fn future_work_has_no_review_section() {
        let mut task = ready_card();
        task.deferred = true;
        assert_eq!(classify_review_section(&task), None);
    }

    #[test]
    fn ready_card_is_ready() {
        assert_eq!(classify_review_section(&ready_card()), Some(ReviewSection::Ready));
    }

    #[test]
    fn ready_card_with_clean_ai_review_stays_ready() {
        for state in ["reviewed_all_clear", "review_not_required"] {
            assert_eq!(
                classify_review_section(&with_ai_state(ready_card(), state)),
                Some(ReviewSection::Ready),
                "ai_review_state={state}"
            );
        }
    }

    #[test]
    fn idle_review_states_are_pending_not_ai_review_or_ready() {
        for state in ["not_reviewed", "reviewed_with_findings"] {
            assert_eq!(
                classify_review_section(&with_ai_state(ready_card(), state)),
                Some(ReviewSection::Pending)
            );
        }
    }

    #[test]
    fn in_progress_revision_is_in_revision() {
        assert_eq!(
            classify_review_section(&in_revision(ready_card())),
            Some(ReviewSection::InRevision)
        );
    }

    #[test]
    fn ai_review_queued_or_running_is_ai_review() {
        for state in ["reviewing", "review_queued"] {
            assert_eq!(
                classify_review_section(&with_ai_state(ready_card(), state)),
                Some(ReviewSection::AiReview),
                "ai_review_state={state}"
            );
        }
    }

    #[test]
    fn failing_ci_is_blocked() {
        let mut t = ready_card();
        t.ci_required_state = Some("fail".to_owned());
        t.ready_for_review = false;
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Blocked));
    }

    #[test]
    fn conflicting_pr_with_green_ci_and_nothing_pending_is_ready() {
        let mut t = ready_card();
        t.pr_mergeable_state = Some("conflicting".to_owned());
        t.ready_for_review = false;
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Ready));
    }

    #[test]
    fn conflicting_pr_with_unmet_dependency_is_blocked() {
        // An unmet dependency parks the item in Blocked (`status = blocked`,
        // `blocked_reason = "dependency"`), which leaves the Review column
        // (Backlog/Blocked). If a row ever carries `blocked_reason = "dependency"`
        // while still `in_review`, Review still classifies it as Blocked.
        let mut t = ready_card();
        t.pr_mergeable_state = Some("conflicting".to_owned());
        t.ready_for_review = false;
        t.status = TaskStatus::Blocked;
        t.blocked_reason = Some("dependency".to_owned());
        assert_eq!(classify_review_section(&t), None);

        let mut in_review_dep = ready_card();
        in_review_dep.pr_mergeable_state = Some("conflicting".to_owned());
        in_review_dep.ready_for_review = false;
        in_review_dep.blocked_reason = Some("dependency".to_owned());
        assert_eq!(classify_review_section(&in_review_dep), Some(ReviewSection::Blocked));
    }

    #[test]
    fn conflicting_pr_with_failing_ci_and_stopped_repair_is_blocked() {
        let mut t = ready_card();
        t.pr_mergeable_state = Some("conflicting".to_owned());
        t.ci_required_state = Some("fail".to_owned());
        t.status = TaskStatus::Blocked;
        t.blocked_reason = Some("ci_failure_exhausted".to_owned());
        t.ready_for_review = false;
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Blocked));
    }

    #[test]
    fn conflicting_pr_while_merging_stays_in_merging_not_review() {
        let mut t = ready_card();
        t.pr_mergeable_state = Some("conflicting".to_owned());
        t.merge_queue_state = Some("resolving_conflicts".to_owned());
        t.ready_for_review = false;
        assert_eq!(classify_review_section(&t), None);

        t.status = TaskStatus::Blocked;
        t.blocked_reason = Some("merge_conflict".to_owned());
        assert_eq!(classify_review_section(&t), None);
    }

    #[test]
    fn deferred_conflict_with_green_ci_and_clean_ai_review_is_ready() {
        let mut t = with_ai_state(ready_card(), "reviewed_clean_pending");
        t.pr_mergeable_state = Some("conflicting".to_owned());
        t.conflict_resolution_deferred = true;
        t.ready_for_review = false;
        assert!(is_ready_ignoring_mergeability(&t));
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Ready));
    }

    #[test]
    fn deferred_conflict_with_failing_ci_is_blocked() {
        let mut t = ready_card();
        t.pr_mergeable_state = Some("conflicting".to_owned());
        t.conflict_resolution_deferred = true;
        t.ci_required_state = Some("fail".to_owned());
        t.ready_for_review = false;
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Blocked));
    }

    #[test]
    fn deferred_conflict_with_revision_in_progress_is_in_revision() {
        let mut t = in_revision(ready_card());
        t.pr_mergeable_state = Some("conflicting".to_owned());
        t.conflict_resolution_deferred = true;
        assert_eq!(classify_review_section(&t), Some(ReviewSection::InRevision));
    }

    #[test]
    fn needs_review_merge_blocked_label_requests_owner_review() {
        use boss_protocol::{
            MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_OWNER_DECLINED,
            MergeBlockingState, MergeIntent,
        };
        let mut t = ready_card();
        t.merge_intent = Some(
            MergeIntent::builder()
                .id("mi1")
                .work_item_id("t1")
                .pr_url("https://github.com/org/repo/pull/1")
                .status(MERGE_INTENT_NEEDS_REVIEW)
                .reason(MERGE_INTENT_REASON_OWNER_DECLINED)
                .detail("Review the change, then merge again.")
                .requested_at("1")
                .build(),
        );
        t.merge_blocking_state = Some(Box::new(MergeBlockingState {
            kind: MERGE_BLOCKING_KIND_MERGE_BLOCKED.to_owned(),
            badge_label: "Merge blocked".to_owned(),
            status_line: "Review the change, then merge again.".to_owned(),
            tooltip: "Review the change, then merge again.".to_owned(),
            next_actor: None,
            next_step: None,
            popover_title: None,
            conflict_fix_failed: false,
            active_revision_id: None,
        }));
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Ready));
    }

    fn with_operator_question(mut t: Task) -> Task {
        t.operator_question = Some(
            boss_protocol::OperatorQuestionView::builder()
                .id("oq1")
                .text("Proceed with the split?")
                .answer_type(boss_protocol::OperatorAnswerType::YesNo)
                .explanation("Need a decision.")
                .asked_at("1")
                .execution_id("exec1")
                .build(),
        );
        t
    }

    #[test]
    fn unanswered_operator_question_needs_attention() {
        for ci in ["success", "fail", "in_progress"] {
            let mut task = with_operator_question(ready_card());
            task.ci_required_state = Some(ci.to_owned());
            task.ready_for_review = false;
            attach_review_card(&mut task, None);
            assert_eq!(task.review_section, Some(ReviewSection::NeedsAttention), "{ci}");
            assert!(
                task.review_blocked_reason
                    .as_deref()
                    .unwrap()
                    .contains("Proceed with the split?")
            );
        }
    }

    #[test]
    fn operator_question_outranks_live_revision() {
        assert_eq!(
            classify_review_section(&with_operator_question(in_revision(ready_card()))),
            Some(ReviewSection::NeedsAttention)
        );
    }

    #[test]
    fn rollback_restores_pending_family_writer_precedence() {
        let mut revision = with_operator_question(ready_card());
        revision.kind = TaskKind::Revision;
        revision.board_folded_revision = true;
        attach_review_card_for_family(&mut revision, None, true, false);
        assert_eq!(revision.review_section, None);
        assert!(revision.board_folded_revision);

        let mut root = with_operator_question(in_revision(ready_card()));
        attach_review_card_for_family(&mut root, None, true, false);
        assert_eq!(root.review_section, Some(ReviewSection::InRevision));
    }

    #[test]
    fn open_question_moves_every_prior_lane_and_clearing_it_restores_placement() {
        for status in [
            TaskStatus::Todo,
            TaskStatus::Active,
            TaskStatus::Blocked,
            TaskStatus::InReview,
            TaskStatus::Done,
        ] {
            for kind in [TaskKind::Chore, TaskKind::Task, TaskKind::Revision] {
                let mut task = ready_card();
                task.status = status.clone();
                task.kind = kind.clone();
                let previous = classify_review_section(&task);
                task = with_operator_question(task);
                task.board_folded_revision = kind == TaskKind::Revision;
                attach_review_card(&mut task, None);
                assert_eq!(task.review_section, Some(ReviewSection::NeedsAttention));
                assert!(!task.board_folded_revision);
                task.operator_question = None;
                assert_eq!(classify_review_section(&task), previous);
            }
        }
    }

    #[test]
    fn attention_text_without_a_question_never_needs_attention() {
        for status in [
            TaskStatus::Todo,
            TaskStatus::Active,
            TaskStatus::Blocked,
            TaskStatus::InReview,
        ] {
            let mut task = ready_card();
            task.status = status;
            task.blocked_reason = Some("awaiting_operator_answer".into());
            task.blocked_detail = Some("Proceed with the split? Yes / No".into());
            assert_ne!(classify_review_section(&task), Some(ReviewSection::NeedsAttention));
        }
    }

    fn queue_rejected_conflict_state() -> Box<boss_protocol::MergeBlockingState> {
        use boss_protocol::{MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT, MergeBlockingState};
        Box::new(MergeBlockingState {
            kind: MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT.to_owned(),
            badge_label: "Queue rejected: conflict".to_owned(),
            status_line: "Merge queue rejected due to a merge conflict".to_owned(),
            tooltip: "The merge queue rejected this pull request because of a merge conflict.".to_owned(),
            next_actor: None,
            next_step: None,
            popover_title: None,
            conflict_fix_failed: false,
            active_revision_id: None,
        })
    }

    #[test]
    fn queue_rejection_blocks_review_even_when_mergeable() {
        let mut t = ready_card();
        t.merge_blocking_state = Some(queue_rejected_conflict_state());
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Blocked));
        assert!(would_be_ready_without_queue_rejection(&t));
    }

    #[test]
    fn queue_rejection_would_not_be_ready_while_ai_review_is_due() {
        for state in ["not_reviewed", "review_queued", "reviewing", "reviewed_with_findings"] {
            let mut t = with_ai_state(ready_card(), state);
            t.merge_blocking_state = Some(queue_rejected_conflict_state());
            t.ready_for_review = false;
            assert!(
                !would_be_ready_without_queue_rejection(&t),
                "ai_review_state={state} must keep settle off"
            );
        }
    }

    #[test]
    fn lapsed_removed_from_merge_queue_stays_ready() {
        use boss_protocol::{
            MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_INTENT_LAPSED, MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
            MergeBlockingState, MergeIntent,
        };
        let mut t = ready_card();
        t.merge_intent = Some(
            MergeIntent::builder()
                .id("mi1")
                .work_item_id("t1")
                .pr_url("https://github.com/org/repo/pull/1")
                .status(MERGE_INTENT_LAPSED)
                .reason(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE)
                .detail("Merge again when ready: the PR was removed from the merge queue (manual_removal).")
                .requested_at("1")
                .build(),
        );
        t.merge_blocking_state = Some(Box::new(MergeBlockingState {
            kind: MERGE_BLOCKING_KIND_MERGE_BLOCKED.to_owned(),
            badge_label: "Merge blocked".to_owned(),
            status_line: "Merge again when ready: the PR was removed from the merge queue (manual_removal).".to_owned(),
            tooltip: "Merge again when ready: the PR was removed from the merge queue (manual_removal).".to_owned(),
            next_actor: None,
            next_step: None,
            popover_title: None,
            conflict_fix_failed: false,
            active_revision_id: None,
        }));
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Ready));
        assert!(t.ready_for_review);
    }

    #[test]
    fn deferred_conflict_badge_does_not_leave_ready() {
        use boss_protocol::{MERGE_BLOCKING_KIND_CONFLICT, MergeBlockingState};
        let mut t = with_ai_state(ready_card(), "reviewed_clean_pending");
        t.pr_mergeable_state = Some("conflicting".to_owned());
        t.conflict_resolution_deferred = true;
        t.ready_for_review = false;
        t.merge_blocking_state = Some(Box::new(MergeBlockingState {
            kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
            badge_label: "Conflict".to_owned(),
            status_line: "Pull request has merge conflicts; resolution waits for a merge request".to_owned(),
            tooltip: "This pull request has merge conflicts. Resolution waits until someone asks to merge.".to_owned(),
            next_actor: None,
            next_step: None,
            popover_title: None,
            conflict_fix_failed: false,
            active_revision_id: None,
        }));
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Ready));
    }

    #[test]
    fn deferred_conflict_with_pending_ci_is_pending() {
        let mut t = ready_card();
        t.pr_mergeable_state = Some("conflicting".to_owned());
        t.conflict_resolution_deferred = true;
        t.ci_required_state = Some("in_progress".to_owned());
        t.ready_for_review = false;
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Pending));
    }

    #[test]
    fn blocked_status_with_review_phase_reason_is_blocked() {
        for reason in [
            "merge_conflict",
            "ci_failure",
            "ci_failure_exhausted",
            "review_feedback",
        ] {
            let mut t = ready_card();
            t.status = TaskStatus::Blocked;
            t.blocked_reason = Some(reason.to_owned());
            t.ready_for_review = false;
            assert_eq!(
                classify_review_section(&t),
                Some(ReviewSection::Blocked),
                "blocked_reason={reason}"
            );
        }
    }

    #[test]
    fn only_blocked_revisions_is_blocked_not_in_revision() {
        let mut t = in_revision(ready_card());
        t.in_revision_blocked_only = true;
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Blocked));
    }

    #[test]
    fn ci_running_unknown_or_unpolled_is_pending() {
        for ci_state in [Some("in_progress"), Some("unknown"), None] {
            let mut t = ready_card();
            t.ci_required_state = ci_state.map(str::to_owned);
            t.ready_for_review = false;
            assert_eq!(
                classify_review_section(&t),
                Some(ReviewSection::Pending),
                "ci_required_state={ci_state:?}"
            );
        }
    }

    #[test]
    fn unknown_mergeability_is_pending() {
        let mut t = ready_card();
        t.pr_mergeable_state = Some("unknown".to_owned());
        t.ready_for_review = false;
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Pending));
    }

    #[test]
    fn clean_review_waiting_on_ci_is_pending() {
        let mut t = with_ai_state(ready_card(), "reviewed_clean_pending");
        t.ci_required_state = Some("in_progress".to_owned());
        t.ready_for_review = false;
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Pending));
    }

    // ── precedence between overlapping states ───────────────────────────────

    #[test]
    fn in_revision_outranks_failing_ci() {
        let mut t = in_revision(ready_card());
        t.ci_required_state = Some("fail".to_owned());
        assert_eq!(classify_review_section(&t), Some(ReviewSection::InRevision));
    }

    #[test]
    fn in_revision_outranks_merge_conflict() {
        let mut t = in_revision(ready_card());
        t.pr_mergeable_state = Some("conflicting".to_owned());
        assert_eq!(classify_review_section(&t), Some(ReviewSection::InRevision));
    }

    #[test]
    fn failing_ci_outranks_ai_review() {
        let mut t = with_ai_state(ready_card(), "reviewing");
        t.ci_required_state = Some("fail".to_owned());
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Blocked));
    }

    #[test]
    fn in_revision_outranks_ai_review() {
        let t = with_ai_state(in_revision(ready_card()), "reviewed_with_findings");
        assert_eq!(classify_review_section(&t), Some(ReviewSection::InRevision));
    }

    #[test]
    fn ai_review_outranks_ready() {
        // `ready_for_review` is true here: it knows nothing about the AI
        // review, so a review still in flight must pull the card out of Ready.
        let t = with_ai_state(ready_card(), "reviewing");
        assert!(t.ready_for_review);
        assert_eq!(classify_review_section(&t), Some(ReviewSection::AiReview));
    }

    #[test]
    fn unreviewed_head_without_a_queued_review_is_pending() {
        let mut t = with_ai_state(ready_card(), "not_reviewed");
        t.ci_required_state = Some("in_progress".to_owned());
        t.ready_for_review = false;
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Pending));
    }

    // ── cards that are not in the Review column ─────────────────────────────

    #[test]
    fn non_review_rows_have_no_section() {
        let mut active = ready_card();
        active.status = TaskStatus::Active;
        assert_eq!(classify_review_section(&active), None);

        let mut done = ready_card();
        done.status = TaskStatus::Done;
        assert_eq!(classify_review_section(&done), None);

        let mut dependency_blocked = ready_card();
        dependency_blocked.status = TaskStatus::Blocked;
        dependency_blocked.blocked_reason = Some("dependency".to_owned());
        assert_eq!(classify_review_section(&dependency_blocked), None);
    }

    #[test]
    fn merging_row_belongs_to_done_not_review() {
        let mut t = ready_card();
        t.merge_queue_state = Some("queued".to_owned());
        assert_eq!(classify_review_section(&t), None);
    }

    #[test]
    fn attach_sets_section_on_tasks_and_chores_alike() {
        let mut tasks = [ready_card()];
        let mut blocked = ready_card();
        blocked.id = "t2".to_owned();
        blocked.ci_required_state = Some("fail".to_owned());
        let mut chores = [blocked];
        for task in tasks.iter_mut().chain(chores.iter_mut()) {
            attach_review_card(task, task.ci_attempt_budget);
        }
        assert_eq!(tasks[0].review_section, Some(ReviewSection::Ready));
        assert_eq!(chores[0].review_section, Some(ReviewSection::Blocked));
        assert_eq!(
            chores[0].review_blocked_reason.as_deref(),
            Some("Required CI failing — retry or fix the failing checks")
        );
    }

    #[test]
    fn needs_review_stays_ready_over_failed_ci_and_preserves_both_facts() {
        let mut task = with_ai_state(ready_card(), "not_reviewed");
        task.ready_for_review = false;
        task.merge_intent = Some(
            boss_protocol::MergeIntent::builder()
                .id("intent")
                .work_item_id(&task.id)
                .pr_url(task.pr_url.as_ref().unwrap())
                .status(boss_protocol::MERGE_INTENT_NEEDS_REVIEW)
                .detail("Review the conflict fix before merging")
                .requested_at("1")
                .build(),
        );
        for failing in [false, true] {
            task.ci_required_state = Some(if failing { "fail" } else { "success" }.into());
            task.ci_required_detail = Some(
                r#"[{"name":"mac-app-build","conclusion":"FAILURE"},{"name":"lint","conclusion":"SUCCESS"}]"#.into(),
            );
            task.ci_attempt_budget = Some(3);
            task.ci_attempts_used = 3;
            let budget = task.ci_attempt_budget;
            attach_review_card(&mut task, budget);
            assert_eq!(task.review_section, Some(ReviewSection::Ready));
            let reason = task.review_blocked_reason.as_deref().unwrap();
            assert!(reason.starts_with("Review the conflict fix before merging"));
            assert_eq!(
                reason.contains("CI failing on mac-app-build — CI-fix budget used; grant another attempt or fix"),
                failing
            );
            assert!(!reason.contains("lint"));
            let reason = task.review_blocked_reason.clone();
            task.has_in_progress_revision = true;
            attach_review_card(&mut task, budget);
            assert_eq!(task.review_section, Some(ReviewSection::InRevision));
            assert_eq!(task.review_blocked_reason, reason);
            task.has_in_progress_revision = false;
            attach_review_card(&mut task, budget);
            assert_eq!(task.review_section, Some(ReviewSection::Ready));
        }
    }

    #[test]
    fn card_summary_keeps_long_review_and_concurrent_blocks_in_details() {
        let mut task = ready_card();
        let detail = format!(
            "Review before merging: {}",
            ["Changed request behavior in src/driver.rs."; 80].join("\n")
        );
        task.merge_intent = Some(
            boss_protocol::MergeIntent::builder()
                .id("intent")
                .work_item_id(&task.id)
                .pr_url(task.pr_url.as_ref().unwrap())
                .status(boss_protocol::MERGE_INTENT_NEEDS_REVIEW)
                .detail(&detail)
                .requested_at("1")
                .build(),
        );
        task.ci_required_state = Some("fail".into());
        attach_review_card(&mut task, None);
        assert_eq!(task.review_section, Some(ReviewSection::Ready));
        let summary = task.review_card_summary.as_deref().unwrap();
        assert!(summary.starts_with("Review before merging:"));
        assert!(summary.len() < 100);
        let full = task.review_blocked_reason.as_deref().unwrap();
        assert!(full.contains(&detail));
        assert!(full.contains("Required CI failing"));
        task.merge_intent = None;
        task.ci_required_state = Some("success".into());
        attach_review_card(&mut task, None);
        assert_eq!(task.review_card_summary, None);
    }

    #[test]
    fn card_summary_uses_structured_unique_files_without_copying_model_prose() {
        let mut task = ready_card();
        task.merge_intent = Some(
            boss_protocol::MergeIntent::builder()
                .id("intent")
                .work_item_id(&task.id)
                .pr_url(task.pr_url.as_ref().unwrap())
                .status(boss_protocol::MERGE_INTENT_NEEDS_REVIEW)
                .detail("Review before merging: old unstructured explanation")
                .requested_at("1")
                .build(),
        );
        task.merge_popover_status = Some(
            boss_protocol::MergePopoverStatus::builder()
                .request_merge(false)
                .summary("Merge: review needed")
                .detail("Full explanation")
                .tone("attention")
                .repair_review(boss_protocol::MergeRepairReview {
                    summary: "A verbose model summary".repeat(50),
                    primary_concern: None,
                    items: ["src/driver.rs", "src/quota.rs", "src/driver.rs"]
                        .into_iter()
                        .map(|file| boss_protocol::MergeRepairReviewItem {
                            file: file.into(),
                            description: "Changed request handling".into(),
                        })
                        .collect(),
                    detail: "Full structured explanation".into(),
                })
                .build(),
        );
        attach_review_card(&mut task, None);
        assert_eq!(
            task.review_card_summary.as_deref(),
            Some("Review before merging: check changes in 2 files")
        );
        assert_eq!(
            task.merge_popover_status
                .as_ref()
                .unwrap()
                .repair_review
                .as_ref()
                .unwrap()
                .detail,
            "Full structured explanation"
        );
    }

    #[test]
    fn blocked_causes_publish_actions_and_unknown_causes_do_not_block() {
        for (cause, action) in [
            ("merge_conflict", "request merge so Boss can resolve the conflict"),
            ("ci_failure", "retry or fix"),
            ("ci_failure_exhausted", "grant another attempt or fix"),
            ("review_feedback", "address the feedback"),
            ("dependency", "complete the prerequisite"),
        ] {
            let mut task = ready_card();
            task.blocked_reason = Some(cause.into());
            let budget = task.ci_attempt_budget;
            attach_review_card(&mut task, budget);
            assert_eq!(task.review_section, Some(ReviewSection::Blocked));
            assert!(task.review_blocked_reason.as_deref().unwrap().contains(action));
        }
        let mut task = ready_card();
        task.blocked_reason = Some("unrecognized_code".into());
        task.blocked_status_summary = Some(Box::new(
            boss_protocol::StatusReasonSummary::builder()
                .tone("attention")
                .summary("Blocked: reason unknown")
                .reason_unknown(true)
                .build(),
        ));
        task.ready_for_review = false;
        let budget = task.ci_attempt_budget;
        attach_review_card(&mut task, budget);
        assert_eq!(task.review_section, Some(ReviewSection::Pending));
        assert_eq!(task.review_blocked_reason, None);
        let mut rejection = queue_rejected_conflict_state();
        rejection.status_line = "  ".into();
        task.merge_blocking_state = Some(rejection);
        attach_review_card(&mut task, None);
        assert_eq!(task.review_section, Some(ReviewSection::Pending));
        assert_eq!(task.review_blocked_reason, None);
    }

    #[test]
    fn queue_and_revision_blocks_publish_their_remedy() {
        let mut task = in_revision(ready_card());
        task.in_revision_blocked_only = true;
        task.merge_blocking_state = Some(queue_rejected_conflict_state());
        let budget = task.ci_attempt_budget;
        attach_review_card(&mut task, budget);
        let reason = task.review_blocked_reason.as_deref().unwrap();
        assert_eq!(task.review_section, Some(ReviewSection::Blocked));
        assert!(reason.contains("Merge queue rejected due to a merge conflict"));
        assert!(reason.contains("then merge again"));
        assert!(reason.contains("All open revisions are blocked — unblock the revision"));
        task.has_in_progress_revision = false;
        task.merge_blocking_state = None;
        let budget = task.ci_attempt_budget;
        attach_review_card(&mut task, budget);
        assert_eq!(
            task.review_blocked_reason, None,
            "clearing blockers clears their visible reason"
        );
    }
    #[test]
    fn blocked_backlog_cards_keep_the_cause_even_without_resolved_prerequisites() {
        for (cause, summary, expected) in [
            ("worker_failed", "Blocked: worker failed", "Blocked: worker failed"),
            (
                "dependency",
                "Waiting for missing dependency (missing)",
                "Waiting on prerequisites",
            ),
        ] {
            let mut task = ready_card();
            task.status = TaskStatus::Blocked;
            task.blocked_reason = Some(cause.into());
            task.blocked_status_summary = Some(Box::new(
                boss_protocol::StatusReasonSummary::builder()
                    .tone("pending")
                    .summary(summary)
                    .build(),
            ));
            attach_review_card(&mut task, None);
            assert_eq!(task.review_card_summary.as_deref(), Some(expected));
            assert!(task.blocked_status_summary.as_ref().unwrap().blockers.is_empty());
        }
    }

    #[test]
    fn custom_blocked_labels_are_one_bounded_line_with_full_details_retained() {
        let mut task = ready_card();
        task.status = TaskStatus::Blocked;
        task.blocked_reason = Some("Custom pause".into());
        let full = "Blocked: étiquette\n".repeat(100);
        task.blocked_status_summary = Some(Box::new(
            boss_protocol::StatusReasonSummary::builder()
                .tone("attention")
                .summary(&full)
                .detail("Full context")
                .build(),
        ));
        attach_review_card(&mut task, None);
        let line = task.review_card_summary.unwrap();
        assert!(!line.contains('\n'));
        assert!(line.chars().count() <= 101);
        assert!(line.ends_with('…'));
        assert_eq!(task.blocked_status_summary.unwrap().summary, full);
    }

    #[test]
    fn running_repairs_keep_their_category_without_requesting_owner_action() {
        for reason in ["merge_conflict", "ci_failure"] {
            let mut task = ready_card();
            task.blocked_reason = Some(reason.into());
            task.ci_required_state = Some("pending".into());
            task.has_in_progress_revision = true;
            attach_review_card(&mut task, None);
            assert_eq!(
                task.review_card_summary.as_deref(),
                Some(if reason == "merge_conflict" {
                    "Merge conflict: repair running"
                } else {
                    "CI failing: repair running"
                })
            );
            task.has_in_progress_revision = false;
            task.has_in_progress_ci_fix_revision = true;
            attach_review_card(&mut task, None);
            assert!(task.review_card_summary.unwrap().ends_with("repair running"));
        }
    }

    #[test]
    fn exhausted_merge_intent_preserves_the_ci_cause() {
        let mut task = ready_card();
        task.merge_intent = Some(
            boss_protocol::MergeIntent::builder()
                .id("intent")
                .work_item_id(&task.id)
                .pr_url(task.pr_url.as_ref().unwrap())
                .status(boss_protocol::MERGE_INTENT_NEEDS_REVIEW)
                .reason(boss_protocol::MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED)
                .detail(boss_protocol::MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED)
                .requested_at("1")
                .build(),
        );
        attach_review_card(&mut task, None);
        assert_eq!(
            task.review_card_summary.as_deref(),
            Some("CI failing: repair budget exhausted")
        );
    }

    #[test]
    fn summary_uses_intent_files_when_popover_has_no_repair_review() {
        let mut task = ready_card();
        task.merge_intent = Some(
            boss_protocol::MergeIntent::builder()
                .id("intent")
                .work_item_id(&task.id)
                .pr_url(task.pr_url.as_ref().unwrap())
                .status(boss_protocol::MERGE_INTENT_NEEDS_REVIEW)
                .detail("Review before merging: Retry behavior changed.\n\nFiles:\n- `src/queue.rs`\n- `src/tests.rs`")
                .requested_at("1")
                .build(),
        );
        task.merge_popover_status = Some(
            boss_protocol::MergePopoverStatus::builder()
                .request_merge(false)
                .summary("Review pending")
                .detail("Waiting for re-review")
                .tone("pending")
                .build(),
        );
        attach_review_card(&mut task, None);
        assert_eq!(
            task.review_card_summary.as_deref(),
            Some("Review before merging: check changes in 2 files")
        );
    }

    #[test]
    fn merge_conflict_review_reason_follows_attempt_state() {
        use boss_protocol::{MERGE_BLOCKING_KIND_CONFLICT, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT, MergeBlockingState};
        let mut task = ready_card();
        task.status = TaskStatus::Blocked;
        task.blocked_reason = Some("merge_conflict".into());
        task.blocked_status_summary = Some(Box::new(
            boss_protocol::StatusReasonSummary::builder()
                .tone("pending")
                .summary("Boss is resolving a merge conflict")
                .build(),
        ));
        task.merge_blocking_state = Some(Box::new(MergeBlockingState {
            kind: MERGE_BLOCKING_KIND_RESOLVING_CONFLICT.to_owned(),
            badge_label: "Resolving conflict".to_owned(),
            status_line: "Resolving merge conflict".to_owned(),
            tooltip: "Boss is handling this merge conflict automatically.".to_owned(),
            next_actor: None,
            next_step: None,
            popover_title: None,
            conflict_fix_failed: false,
            active_revision_id: None,
        }));
        attach_review_card(&mut task, None);
        assert_eq!(
            task.review_blocked_reason.as_deref(),
            Some("Boss is resolving a merge conflict")
        );

        task.merge_blocking_state = Some(Box::new(MergeBlockingState {
            kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
            badge_label: "Conflict — fix failed".to_owned(),
            status_line: "Automatic conflict fix failed".to_owned(),
            tooltip: "Automatic conflict fix failed.".to_owned(),
            next_actor: None,
            next_step: Some("Your action: request merge to retry the conflict fix.".to_owned()),
            popover_title: None,
            conflict_fix_failed: true,
            active_revision_id: None,
        }));
        task.blocked_status_summary = Some(Box::new(
            boss_protocol::StatusReasonSummary::builder()
                .tone("attention")
                .summary("Blocked: conflict fix failed")
                .build(),
        ));
        attach_review_card(&mut task, None);
        let reason = task.review_blocked_reason.as_deref().unwrap();
        assert!(reason.contains("conflict fix failed"), "{reason}");
        assert!(reason.contains("request merge to retry the conflict fix"), "{reason}");
    }

    #[test]
    fn stored_diagnosis_derives_card_summary_for_retrying_exhausted_and_stalled_cards() {
        // Transient CI retry in flight: card face shows retrying + budget progress.
        let mut retrying = ready_card();
        retrying.ci_required_state = Some("fail".into());
        retrying.review_blocked_category = Some("ci_transient_retrying".into());
        retrying.review_blocked_reason = Some("CI retrying: HTTP 504 in buildkite/mono/checks (1/2)".into());
        attach_review_card(&mut retrying, Some(3));
        assert_eq!(retrying.review_card_summary.as_deref(), Some("CI retrying (1/2)"));
        assert_eq!(
            retrying.review_blocked_reason.as_deref(),
            Some("CI retrying: HTTP 504 in buildkite/mono/checks (1/2)")
        );

        // Transient CI retry budget exhausted.
        let mut exhausted = ready_card();
        exhausted.ci_required_state = Some("fail".into());
        exhausted.review_blocked_category = Some("ci_transient_exhausted".into());
        exhausted.review_blocked_reason =
            Some("CI retry budget exhausted (2/2): HTTP 504 in checks; retry the job by hand".into());
        attach_review_card(&mut exhausted, Some(3));
        assert_eq!(
            exhausted.review_card_summary.as_deref(),
            Some("CI retry exhausted (2/2): action needed")
        );

        // Stalled reviewer on an otherwise-green card (not in Blocked section).
        let mut stalled = ready_card();
        stalled.ai_review_state = Some(AI_REVIEW_STATE_REVIEWING.into());
        stalled.review_blocked_category = Some("review_reviewer_stalled".into());
        stalled.review_blocked_reason = Some(
            "the automated reviewer has waited 45m for dispatch (claimed); the review cannot finish until it starts"
                .into(),
        );
        attach_review_card(&mut stalled, None);
        assert_eq!(stalled.review_section, Some(ReviewSection::AiReview));
        assert_eq!(
            stalled.review_card_summary.as_deref(),
            Some("AI reviewer dispatch stalled")
        );

        // Dead revision on a card whose has_in_progress_revision is still true.
        let mut dead_rev = ready_card();
        dead_rev.has_in_progress_revision = true;
        dead_rev.review_blocked_category = Some("revision_dead".into());
        use boss_blocked_pr_diagnosis::{BlockedFacts, ExecutionFacts, RevisionFacts, diagnose};
        let mut facts = BlockedFacts {
            status: "in_review".into(),
            ..Default::default()
        };
        facts.revisions.push(RevisionFacts {
            id: "rev".into(),
            name: "Fix lint".into(),
            status: "todo".into(),
            latest_execution: Some(ExecutionFacts {
                status: "failed".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        dead_rev.review_blocked_reason = Some(diagnose(&facts).unwrap().reason);
        attach_review_card(&mut dead_rev, None);
        assert_eq!(dead_rev.review_card_summary.as_deref(), Some("Revision stopped (1/2)"));
        facts.revisions[0].status = "active".into();
        dead_rev.review_blocked_reason = Some(diagnose(&facts).unwrap().reason);
        attach_review_card(&mut dead_rev, None);
        assert_eq!(dead_rev.review_card_summary.as_deref(), Some("Revision stopped"));
        facts.revisions[0].latest_execution.as_mut().unwrap().ended_age_secs = Some(1200);
        dead_rev.review_blocked_reason = Some(diagnose(&facts).unwrap().reason);
        attach_review_card(&mut dead_rev, None);
        assert_eq!(
            dead_rev.review_card_summary.as_deref(),
            Some("Revision stopped: action needed")
        );
    }

    #[test]
    fn stored_diagnosis_preserves_owner_action_and_feeds_merge_popover_in_db_projection() {
        use crate::test_support::{create_test_chore_manual, create_test_product_with_repo};
        use boss_protocol::{MERGE_INTENT_NEEDS_REVIEW, MergeIntent, WorkItemPatch};

        // 1. Failing-CI card with an open operator question: owner-action is
        //    preserved in review_blocked_reason and card summary leads with it.
        let mut with_question = ready_card();
        with_question.ci_required_state = Some("fail".into());
        with_question = with_operator_question(with_question);
        with_question.review_blocked_category = Some("ci_failing_no_remediation".into());
        with_question.review_blocked_reason =
            Some("CI failing on checks; no fix revision is running (attempts 0/3)".into());
        attach_review_card(&mut with_question, Some(3));
        assert_eq!(
            with_question.review_card_summary.as_deref(),
            Some("Answer needed to continue")
        );
        let reason = with_question.review_blocked_reason.as_deref().unwrap();
        assert!(
            reason.contains("Answer to continue: Proceed with the split?"),
            "{reason}"
        );
        assert!(reason.contains("CI failing on checks"), "{reason}");

        // 2. Failing-CI card with MERGE_INTENT_NEEDS_REVIEW: owner-action is
        //    preserved in review_blocked_reason alongside the stored diagnosis.
        let mut with_intent = ready_card();
        with_intent.ci_required_state = Some("fail".into());
        with_intent.merge_intent = Some(
            MergeIntent::builder()
                .id("mi_1")
                .work_item_id(with_intent.id.clone())
                .pr_url("https://github.com/org/repo/pull/1")
                .status(MERGE_INTENT_NEEDS_REVIEW)
                .detail("Check the conflict resolution diff before merging")
                .requested_at("100")
                .build(),
        );
        with_intent.review_blocked_category = Some("ci_failing_no_remediation".into());
        with_intent.review_blocked_reason =
            Some("CI failing on checks; no fix revision is running (attempts 0/3)".into());
        attach_review_card(&mut with_intent, Some(3));
        assert_eq!(
            with_intent.review_card_summary.as_deref(),
            Some("Review before merging: changes need your review")
        );
        let reason = with_intent.review_blocked_reason.as_deref().unwrap();
        assert!(
            reason.contains("Check the conflict resolution diff before merging"),
            "{reason}"
        );
        assert!(reason.contains("CI failing on checks"), "{reason}");

        // 3. Full DB projection: a stored `review_gave_up` diagnosis is
        //    attached BEFORE merge_popover::attach, so merge_popover_status
        //    sees the category on both get_work_item and get_work_tree.
        let dir = tempfile::tempdir().unwrap();
        let db = crate::WorkDb::open(dir.path().join("work.db")).unwrap();
        let product = create_test_product_with_repo(&db, "Prod-Popover", Some("git@github.com:foo/bar.git"));
        let chore = create_test_chore_manual(&db, product.id.clone(), "review-gave-up");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/foo/bar/pull/99".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET ci_required_state = 'success', pr_mergeable_state = 'mergeable', pr_head_sha = 'head-1'
                 WHERE id = ?1",
                [&chore.id],
            )
            .unwrap();
        db.upsert_pr_blocked_diagnosis(
            &chore.id,
            "review_gave_up",
            "the automated review gave up on this head; start a review by hand",
            "needs_human",
        )
        .unwrap();

        let item = match db.get_work_item(&chore.id).unwrap() {
            crate::WorkItem::Chore(t) => t,
            other => panic!("expected chore, got {other:?}"),
        };
        assert_eq!(item.review_blocked_category.as_deref(), Some("review_gave_up"));
        assert_eq!(
            item.review_card_summary.as_deref(),
            Some("AI review stopped: action needed")
        );
        assert_eq!(
            item.merge_popover_status.as_ref().map(|s| s.summary.as_str()),
            Some("Merge: AI review needs attention"),
            "merge_popover must see review_blocked_category during single-item projection"
        );

        let tree = db.get_work_tree(&product.id).unwrap();
        let board_item = tree.chores.iter().find(|c| c.id == chore.id).unwrap();
        assert_eq!(
            board_item.merge_popover_status.as_ref().map(|s| s.summary.as_str()),
            Some("Merge: AI review needs attention"),
            "merge_popover must see review_blocked_category during board projection"
        );
        assert_eq!(board_item.review_card_summary, item.review_card_summary);
    }
}
