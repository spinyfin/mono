//! Which labelled section of the Review column a card is grouped under.
//!
//! The Review column always shows every card, grouped into sections. The
//! grouping is engine state — it is derived from facts only the engine has
//! resolved (`ready_for_review`, `ai_review_state`, the in-progress revision
//! flags, the polled CI and mergeability facts) — so it is computed here and
//! shipped on `Task::review_section`. The macOS client renders the key it is
//! given and never re-derives it.

use boss_engine_board_gesture::BoardRow;
use boss_engine_storage_values::dispatch_wait::actor_for_wait_reason;
use boss_protocol::{
    BoardColumn, NEXT_ACTOR_BOSS, NEXT_ACTOR_EXTERNAL, NEXT_ACTOR_HUMAN, ReviewSection, Task, TaskKind, TaskRuntime,
    TaskStatus,
};
use std::collections::{HashMap, HashSet};

use crate::{
    AI_REVIEW_STATE_NOT_REVIEWED, AI_REVIEW_STATE_REVIEW_QUEUED, AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS,
    AI_REVIEW_STATE_REVIEWING, Connection, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP, REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
    Result,
};

/// Who `unscheduled_wait` determined acts next on a Review card. Sharing this
/// decision keeps `review_section` and the wait caption consistent: a card
/// waiting on a person must never be grouped under `Pending`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReviewNextActor {
    Human,
    EngineOrExternal,
    Unspecified,
}

impl ReviewNextActor {
    fn from_runtime(runtime: Option<&TaskRuntime>) -> Self {
        let actor = runtime.and_then(|rt| {
            rt.next_actor
                .as_deref()
                .or_else(|| rt.dispatch_wait_reason.as_deref().map(actor_for_wait_reason))
        });
        match actor {
            Some(NEXT_ACTOR_HUMAN) => Self::Human,
            Some(NEXT_ACTOR_BOSS | NEXT_ACTOR_EXTERNAL) => Self::EngineOrExternal,
            _ => Self::Unspecified,
        }
    }
}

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
        ReviewNextActor::Unspecified,
        true,
        task.human_driven && !task.status.is_terminal() && !task.is_parked() && task.kind != TaskKind::Revision,
    )
}

fn classify_review_section_for_family(
    task: &Task,
    family_writer_live: bool,
    owner_question_priority: bool,
    wait_next_actor: ReviewNextActor,
    waiting_in_ready: bool,
    actionable_human_task: bool,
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
    if actionable_human_task {
        return Some(ReviewSection::NeedsAttention);
    }
    let position = BoardRow {
        status: task.status.clone(),
        autostart: task.autostart,
        deferred: task.deferred,
        blocked_reason: task.blocked_reason.clone(),
        merge_queue_state: task.merge_queue_state.clone(),
        has_open_question: has_open_owner_question(task),
        is_actionable_human_task: false,
        merge_request_withdrawable: false,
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
    let ai_state = task.ai_review_state.as_deref();
    if matches!(
        ai_state,
        Some(AI_REVIEW_STATE_REVIEWING | AI_REVIEW_STATE_REVIEW_QUEUED)
    ) {
        return Some(ReviewSection::AiReview);
    }
    let skip_outcome = task
        .ai_review_badge
        .as_ref()
        .and_then(|badge| badge.skip_gate_outcome.as_deref())
        .is_some_and(|outcome| {
            matches!(
                outcome,
                REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP | REVIEW_GATE_OUTCOME_SKIPPED_NOOP
            )
        });
    // Keep Pending only while the engine still owes a revision or a verdict,
    // or while required CI is not yet green. When `unscheduled_wait` already
    // determined a person acts next and required CI is green, move out of Pending.
    let engine_owes_review_step = match (ai_state, wait_next_actor) {
        // Kill switch off: findings and unreviewed heads always wait in Pending.
        (Some(AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS | AI_REVIEW_STATE_NOT_REVIEWED), _) if !waiting_in_ready => true,
        (Some(AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS), ReviewNextActor::EngineOrExternal) => true,
        (Some(AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS), ReviewNextActor::Unspecified) => {
            task.ai_review_findings_revision_id.is_some()
        }
        (Some(AI_REVIEW_STATE_NOT_REVIEWED), ReviewNextActor::Human) => false,
        (Some(AI_REVIEW_STATE_NOT_REVIEWED), ReviewNextActor::EngineOrExternal) => true,
        (Some(AI_REVIEW_STATE_NOT_REVIEWED), ReviewNextActor::Unspecified) => !skip_outcome,
        _ => false,
    };
    if engine_owes_review_step {
        return Some(ReviewSection::Pending);
    }
    if task.ready_for_review || is_conflicting_ready(task) {
        return Some(ReviewSection::Ready);
    }
    if waiting_in_ready
        && wait_next_actor == ReviewNextActor::Human
        && task.ci_required_state.as_deref() == Some("success")
    {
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
///
/// `waiting_in_ready` is the `review_waiting_on_person_in_ready` kill switch.
pub fn would_be_ready_without_queue_rejection(task: &Task, waiting_in_ready: bool) -> bool {
    let mut without_rejection = task.clone();
    without_rejection.merge_blocking_state = None;
    without_rejection.ready_for_review = is_ready_ignoring_mergeability(&without_rejection)
        && without_rejection.pr_mergeable_state.as_deref() == Some("mergeable");
    // Unresolved review findings or unreviewed heads must never auto-settle a
    // standing merge request even when no engine revision is owed (so the card
    // sits in Ready for a person to act on them).
    if waiting_in_ready
        && matches!(
            without_rejection.ai_review_state.as_deref(),
            Some(AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS | AI_REVIEW_STATE_NOT_REVIEWED)
        )
    {
        return false;
    }
    classify_review_section_for_family(
        &without_rejection,
        without_rejection.has_in_progress_revision && !without_rejection.in_revision_blocked_only,
        true,
        ReviewNextActor::Unspecified,
        waiting_in_ready,
        false,
    ) == Some(ReviewSection::Ready)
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
pub(crate) fn attach_review_section(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
    runtimes: &HashMap<&str, &TaskRuntime>,
) {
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
    let waiting_in_ready = crate::review_waiting::enabled_or_default(conn);
    let human_tasks = crate::status_reason::actionable_human_tasks(conn, tasks, chores).unwrap_or_else(|error| {
        tracing::warn!(?error, "Human task lookup for review section failed");
        Default::default()
    });
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        let budget = task
            .ci_attempt_budget
            .or_else(|| budgets.get(&task.product_id).copied())
            .map(crate::blocking::clamp_ci_budget);
        let wait_next_actor = ReviewNextActor::from_runtime(runtimes.get(task.id.as_str()).copied());
        let human_task = human_tasks.contains(&task.id);
        attach_review_card_for_family(
            task,
            budget,
            family_writer_live.contains(&task.id),
            owner_question_priority,
            wait_next_actor,
            waiting_in_ready,
            human_task,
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
    let human_task =
        task.human_driven && !task.status.is_terminal() && !task.is_parked() && task.kind != TaskKind::Revision;
    attach_review_card_for_family(
        task,
        ci_budget,
        false,
        true,
        ReviewNextActor::Unspecified,
        true,
        human_task,
    );
}

fn attach_review_card_for_family(
    task: &mut Task,
    ci_budget: Option<i64>,
    family_writer_live: bool,
    owner_question_priority: bool,
    wait_next_actor: ReviewNextActor,
    waiting_in_ready: bool,
    actionable_human_task: bool,
) {
    task.review_section = classify_review_section_for_family(
        task,
        family_writer_live,
        owner_question_priority,
        wait_next_actor,
        waiting_in_ready,
        actionable_human_task,
    );
    if has_open_owner_question(task) && task.review_section == Some(ReviewSection::NeedsAttention) {
        task.board_folded_revision = false;
    }
    if actionable_human_task
        && !has_open_owner_question(task)
        && task.review_section == Some(ReviewSection::NeedsAttention)
    {
        task.review_card_summary = Some("Ready to do".to_owned());
        task.review_blocked_reason =
            Some("Your task to do — open for instructions, move to Done when finished.".to_owned());
        return;
    }
    task.review_blocked_reason = task
        .review_section
        .and_then(|_| crate::review_section_reason::card_reason(task, ci_budget));
    task.review_card_summary = task
        .review_blocked_reason
        .as_ref()
        .map(|_| crate::review_section_reason::card_summary(task))
        .or_else(|| (task.status == TaskStatus::Blocked).then(|| crate::review_section_reason::card_summary(task)));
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
    fn idle_review_states_separate_owed_work_from_settled_findings() {
        assert_eq!(
            classify_review_section(&with_ai_state(ready_card(), "not_reviewed")),
            Some(ReviewSection::Pending)
        );
        assert_eq!(
            classify_review_section(&with_ai_state(ready_card(), "reviewed_with_findings")),
            Some(ReviewSection::Ready)
        );
        let mut with_revision = with_ai_state(ready_card(), "reviewed_with_findings");
        with_revision.ai_review_findings_revision_id = Some("rev1".to_owned());
        assert_eq!(classify_review_section(&with_revision), Some(ReviewSection::Pending));
    }

    #[test]
    fn settled_findings_on_deferred_conflict_card_is_ready_with_warning_preserved() {
        let mut t = with_ai_state(ready_card(), "reviewed_with_findings");
        t.pr_mergeable_state = Some("conflicting".to_owned());
        t.conflict_resolution_deferred = true;
        t.review_required_state = Some("unknown".to_owned());
        t.ready_for_review = false;
        t.ai_review_badge = Some(Box::new(boss_protocol::AiReviewBadge {
            label: "AI review: 3 findings".to_owned(),
            system_image: "exclamationmark.circle.fill".to_owned(),
            tooltip: "AI review found issues on the current PR head.".to_owned(),
            last_review: None,
            tooltip_after_review: None,
            findings_markdown: Some("3 findings".to_owned()),
            finding_count: Some(3),
            findings_revision_title: None,
            findings_revision_status: None,
            severity_counts: None,
            skip_gate_outcome: None,
            non_blocking_routing: None,
        }));
        t.merge_blocking_state = Some(Box::new(boss_protocol::MergeBlockingState {
            kind: boss_protocol::MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
            badge_label: "Conflict".to_owned(),
            status_line: "Pull request has merge conflicts; resolution waits for a merge request".to_owned(),
            tooltip: "Resolution waits until someone asks to merge.".to_owned(),
            next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
            next_step: Some(
                "Your action: request a merge when you are ready for Boss to resolve conflicts.".to_owned(),
            ),
            popover_title: None,
            conflict_fix_failed: false,
            active_revision_id: None,
        }));
        assert_eq!(
            classify_review_section_for_family(&t, false, true, ReviewNextActor::Human, true, false),
            Some(ReviewSection::Ready)
        );
        assert_eq!(classify_review_section(&t), Some(ReviewSection::Ready));
        assert_eq!(
            t.ai_review_badge.as_ref().and_then(|b| b.finding_count),
            Some(3),
            "findings warning stays on the Ready card"
        );
        assert!(
            !would_be_ready_without_queue_rejection(&t, true),
            "settled findings must stay gated off from automatic merge-intent settle"
        );
    }

    #[test]
    fn settled_findings_with_no_revision_is_ready_for_mergeable_and_conflicting() {
        for (mergeable, deferred) in [("mergeable", false), ("conflicting", true), ("conflicting", false)] {
            let mut t = with_ai_state(ready_card(), "reviewed_with_findings");
            t.pr_mergeable_state = Some(mergeable.to_owned());
            t.conflict_resolution_deferred = deferred;
            t.ready_for_review = mergeable == "mergeable";
            assert_eq!(
                classify_review_section_for_family(&t, false, true, ReviewNextActor::Human, true, false),
                Some(ReviewSection::Ready),
                "mergeable={mergeable}, deferred={deferred}"
            );
            assert_eq!(
                classify_review_section_for_family(&t, false, true, ReviewNextActor::EngineOrExternal, true, false),
                Some(ReviewSection::Pending),
                "engine-owed revision stays Pending for mergeable={mergeable}, deferred={deferred}"
            );
        }
    }

    #[test]
    fn not_reviewed_separates_owed_review_from_human_decision() {
        let owed = with_ai_state(ready_card(), "not_reviewed");
        assert_eq!(
            classify_review_section_for_family(&owed, false, true, ReviewNextActor::EngineOrExternal, true, false),
            Some(ReviewSection::Pending)
        );
        assert_eq!(
            classify_review_section_for_family(&owed, false, true, ReviewNextActor::Human, true, false),
            Some(ReviewSection::Ready)
        );
        for outcome in [REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP, REVIEW_GATE_OUTCOME_SKIPPED_NOOP] {
            let mut skipped = with_ai_state(ready_card(), "not_reviewed");
            skipped.ai_review_badge = Some(Box::new(boss_protocol::AiReviewBadge {
                label: "Not reviewed".to_owned(),
                system_image: "questionmark.circle".to_owned(),
                tooltip: String::new(),
                last_review: None,
                tooltip_after_review: None,
                findings_markdown: None,
                finding_count: None,
                findings_revision_title: None,
                findings_revision_status: None,
                severity_counts: None,
                skip_gate_outcome: Some(outcome.to_owned()),
                non_blocking_routing: None,
            }));
            assert_eq!(
                classify_review_section(&skipped),
                Some(ReviewSection::Ready),
                "skip_gate_outcome={outcome}"
            );
        }
    }

    #[test]
    fn human_next_actor_respects_required_ci_gate() {
        for ai_state in [
            None,
            Some("not_reviewed"),
            Some("reviewed_with_findings"),
            Some("reviewed_all_clear"),
            Some("reviewed_clean_pending"),
            Some("review_not_required"),
            Some("reviewing"),
            Some("review_queued"),
        ] {
            for ci in [
                None,
                Some("in_progress"),
                Some("unknown"),
                Some("success"),
                Some("fail"),
            ] {
                for mergeable in [None, Some("unknown"), Some("mergeable"), Some("conflicting")] {
                    for deferred in [false, true] {
                        for findings_rev in [None, Some("rev1")] {
                            let mut t = ready_card();
                            t.ai_review_state = ai_state.map(str::to_owned);
                            t.ci_required_state = ci.map(str::to_owned);
                            t.pr_mergeable_state = mergeable.map(str::to_owned);
                            t.conflict_resolution_deferred = deferred;
                            t.ai_review_findings_revision_id = findings_rev.map(str::to_owned);
                            t.ready_for_review = ci == Some("success") && mergeable == Some("mergeable");
                            let section = classify_review_section_for_family(
                                &t,
                                false,
                                true,
                                ReviewNextActor::Human,
                                true,
                                false,
                            );
                            if ci == Some("success") {
                                assert_ne!(
                                    section,
                                    Some(ReviewSection::Pending),
                                    "human next_actor landed in Pending with green CI for ai={ai_state:?} mergeable={mergeable:?} deferred={deferred} rev={findings_rev:?}"
                                );
                            } else if ci != Some("fail") && !matches!(ai_state, Some("reviewing" | "review_queued")) {
                                assert_eq!(
                                    section,
                                    Some(ReviewSection::Pending),
                                    "human next_actor bypassed CI gate for ai={ai_state:?} ci={ci:?} mergeable={mergeable:?} deferred={deferred} rev={findings_rev:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn required_review_with_in_progress_ci_waits_in_pending() {
        let dir = std::env::temp_dir().join(format!(
            "boss-review-section-ci-gate-{}-{}",
            std::process::id(),
            boss_engine_utils::epoch_time::now_epoch_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::test_support::open_with_cached_schema(dir.join("work.db")).unwrap();
        let product = crate::test_support::create_test_product(&db);
        let item = crate::test_support::create_test_chore(&db, &product.id, "required review with ci running");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review',
                                  pr_url = 'https://github.com/spinyfin/mono/pull/9901',
                                  pr_head_sha = 'head9901',
                                  pr_mergeable_state = 'mergeable',
                                  ci_required_state = 'in_progress',
                                  review_required_state = 'required'
                 WHERE id = ?1",
                [&item.id],
            )
            .unwrap();
        let tree = db.get_work_tree(&product.id).unwrap();
        let task = tree
            .chores
            .iter()
            .find(|c| c.id == item.id)
            .expect("chore present in work tree");
        let runtime = tree
            .task_runtimes
            .iter()
            .find(|rt| rt.work_item_id == item.id)
            .expect("runtime present in work tree");
        assert_eq!(task.review_section, Some(ReviewSection::Pending));
        assert_eq!(
            runtime.dispatch_wait_reason.as_deref(),
            Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_REVIEW_COMPLETE)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_findings_human_review_waits_name_required_action() {
        let dir = std::env::temp_dir().join(format!(
            "boss-review-human-labels-{}-{}",
            std::process::id(),
            boss_engine_utils::epoch_time::now_epoch_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::test_support::open_with_cached_schema(dir.join("work.db")).unwrap();
        let product = crate::test_support::create_test_product(&db);
        let required = crate::test_support::create_test_chore(&db, &product.id, "review required");
        let changes = crate::test_support::create_test_chore(&db, &product.id, "changes requested");
        let cycle_hold = crate::test_support::create_test_chore(&db, &product.id, "cycle bound hold");
        for (id, review_state, pr) in [
            (&required.id, "required", 9910),
            (&changes.id, "changes_requested", 9911),
            (&cycle_hold.id, "unknown", 9912),
        ] {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = 'in_review',
                                      pr_url = ?2,
                                      pr_head_sha = ?3,
                                      pr_mergeable_state = 'mergeable',
                                      ci_required_state = 'success',
                                      review_required_state = ?4
                     WHERE id = ?1",
                    rusqlite::params![
                        id,
                        format!("https://github.com/spinyfin/mono/pull/{pr}"),
                        format!("head{pr}"),
                        review_state,
                    ],
                )
                .unwrap();
        }
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_attention_items (
                    id, execution_id, work_item_id, kind, status, title, body_markdown, created_at, resolved_at,
                    last_raised_at
                 ) VALUES ('att-cycle-hold', NULL, ?1, 'pr_review_cycle_bound', 'open', 'limit', '', '0', NULL, '0')",
                rusqlite::params![cycle_hold.id],
            )
            .unwrap();
        let tree = db.get_work_tree(&product.id).unwrap();
        let label_of = |id: &str| {
            tree.task_runtimes
                .iter()
                .find(|rt| rt.work_item_id == id)
                .and_then(|rt| rt.dispatch_wait_label.as_deref())
                .unwrap_or("")
                .to_owned()
        };
        assert_eq!(
            label_of(&required.id),
            crate::unscheduled_wait::REVIEW_REQUIRED_WAIT_LABEL
        );
        assert_eq!(
            label_of(&changes.id),
            crate::unscheduled_wait::CHANGES_REQUESTED_WAIT_LABEL
        );
        assert_eq!(label_of(&cycle_hold.id), crate::unscheduled_wait::HUMAN_HOLD_WAIT_LABEL);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn findings_review_wait_label_names_action_and_count() {
        assert_eq!(
            crate::unscheduled_wait::findings_review_wait_label(Some(1)),
            "1 review finding to read before merging"
        );
        assert_eq!(
            crate::unscheduled_wait::findings_review_wait_label(Some(3)),
            "3 review findings to read before merging"
        );
        assert_eq!(
            crate::unscheduled_wait::findings_review_wait_label(None),
            "review findings to read before merging"
        );
        assert_eq!(
            crate::unscheduled_wait::findings_review_wait_label(Some(0)),
            "review findings to read before merging"
        );
    }

    #[test]
    fn batched_findings_without_revision_is_ready_and_legacy_unbatched_stays_pending() {
        let dir = std::env::temp_dir().join(format!(
            "boss-review-section-verdict-{}-{}",
            std::process::id(),
            boss_engine_utils::epoch_time::now_epoch_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::test_support::open_with_cached_schema(dir.join("work.db")).unwrap();
        let product = crate::test_support::create_test_product(&db);
        let settled = crate::test_support::create_test_chore(&db, &product.id, "settled findings");
        let failed = crate::test_support::create_test_chore(&db, &product.id, "failed revision creation");
        let legacy = crate::test_support::create_test_chore(&db, &product.id, "legacy owed revision");
        let held_scope = crate::test_support::create_test_chore(&db, &product.id, "held deferred_scope finding");

        for (item, head) in [
            (&settled, "h-settled"),
            (&failed, "h-failed"),
            (&legacy, "h-legacy"),
            (&held_scope, "h-held"),
        ] {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = 'in_review',
                            pr_url = 'https://github.com/org/repo/pull/4600',
                            pr_head_sha = ?2,
                            ci_required_state = 'success',
                            pr_mergeable_state = 'conflicting',
                            review_required_state = 'unknown'
                     WHERE id = ?1",
                    rusqlite::params![item.id, head],
                )
                .unwrap();
            db.record_conflict_deferral(
                crate::ConflictResolutionInsertInput::builder()
                    .work_item_id(&item.id)
                    .product_id(&product.id)
                    .pr_url("https://github.com/org/repo/pull/4600")
                    .pr_number(4600)
                    .head_branch("feat")
                    .base_branch("main")
                    .head_sha_before(head)
                    .build(),
            )
            .unwrap();
            let exec = db
                .create_execution(
                    crate::CreateExecutionInput::builder()
                        .work_item_id(&item.id)
                        .kind(crate::ExecutionKind::PrReview)
                        .status(crate::ExecutionStatus::Completed)
                        .build(),
                )
                .unwrap();
            if item.id == settled.id {
                db.connect()
                    .unwrap()
                    .execute(
                        "INSERT INTO pr_review_batches(id,cycle_root_id,base_sha,classification_json,created_at,phase,pr_number,pr_url,status,target_sha,updated_at)
                         VALUES ('batch-settled',?1,'base','{}','1','pre_merge',4600,'https://github.com/org/repo/pull/4600','completed',?2,'1')",
                        rusqlite::params![item.id, head],
                    )
                    .unwrap();
                db.connect()
                    .unwrap()
                    .execute(
                        "INSERT INTO pr_review_verdicts(id,execution_id,work_item_id,head_sha,findings_count,revision_warranted,gate_outcome,revision_task_id,created_at,batch_id)
                         VALUES ('verdict-settled',?1,?2,?3,3,1,'completed_with_findings',NULL,'1','batch-settled')",
                        rusqlite::params![exec.id, item.id, head],
                    )
                    .unwrap();
            } else if item.id == failed.id {
                db.connect()
                    .unwrap()
                    .execute(
                        "INSERT INTO pr_review_verdicts(id,execution_id,work_item_id,head_sha,findings_count,revision_warranted,gate_outcome,revision_task_id,created_at,batch_id)
                         VALUES ('verdict-failed',?1,?2,?3,1,1,'revision_creation_failed',NULL,'1',NULL)",
                        rusqlite::params![exec.id, item.id, head],
                    )
                    .unwrap();
            } else if item.id == legacy.id {
                db.connect()
                    .unwrap()
                    .execute(
                        "INSERT INTO pr_review_verdicts(id,execution_id,work_item_id,head_sha,findings_count,revision_warranted,gate_outcome,revision_task_id,created_at,batch_id)
                         VALUES ('verdict-legacy',?1,?2,?3,2,1,'completed_with_findings',NULL,'1',NULL)",
                        rusqlite::params![exec.id, item.id, head],
                    )
                    .unwrap();
            } else {
                let payload = serde_json::json!({
                    "batch_id": "batch-held",
                    "verdict": {
                        "batch_id": "batch-held",
                        "pr_url": "https://github.com/org/repo/pull/4600",
                        "target_sha": head,
                        "phase": "pre_merge",
                        "summary": "One deferred_scope finding held for owner.",
                        "revision_warranted": false,
                        "findings": [{
                            "id": "C1",
                            "severity": "high",
                            "category": "deferred_scope",
                            "confidence": "high",
                            "file": "src/lib.rs",
                            "location": "10",
                            "title": "Undeclared deferral",
                            "detail": "Missing deferral; it is held for a human decision.",
                            "sources": ["claude-1"],
                            "scope_expanding": true,
                            "scope_reason": "A"
                        }],
                        "rejected": []
                    }
                });
                let conn = db.connect().unwrap();
                conn.execute(
                    "INSERT INTO worker_proposals(id,execution_id,work_item_id,kind,payload_json,idempotency_key,state,created_at)
                     VALUES ('wp-held',?1,?2,'review_verdict',?3,'verdict','applied','1')",
                    rusqlite::params![exec.id, item.id, payload.to_string()],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO pr_review_batches(id,cycle_root_id,base_sha,classification_json,created_at,phase,pr_number,pr_url,status,target_sha,updated_at)
                     VALUES ('batch-held',?1,'base','{}','1','pre_merge',4600,'https://github.com/org/repo/pull/4600','completed',?2,'1')",
                    rusqlite::params![item.id, head],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO pr_review_verdicts(id,execution_id,work_item_id,head_sha,findings_count,revision_warranted,gate_outcome,revision_task_id,created_at,batch_id,proposal_id)
                     VALUES ('verdict-held',?1,?2,?3,1,1,'completed_with_findings',NULL,'1','batch-held','wp-held')",
                    rusqlite::params![exec.id, item.id, head],
                )
                .unwrap();
                crate::review_scope_gate::migrate_backfill_missing_scope_decisions(&conn).unwrap();
                // Idempotent on re-run.
                crate::review_scope_gate::migrate_backfill_missing_scope_decisions(&conn).unwrap();
            }
        }

        let tree = db.get_work_tree(&product.id).unwrap();
        let chore = |id: &str| tree.chores.iter().find(|c| c.id == id).unwrap();
        let runtime = |id: &str| tree.task_runtimes.iter().find(|r| r.work_item_id == id).unwrap();

        assert_eq!(chore(&settled.id).review_section, Some(ReviewSection::Ready));
        assert_eq!(
            chore(&settled.id).ai_review_state.as_deref(),
            Some("reviewed_with_findings")
        );
        assert_eq!(
            chore(&settled.id)
                .ai_review_badge
                .as_ref()
                .and_then(|b| b.finding_count),
            Some(3)
        );
        assert_eq!(
            runtime(&settled.id).dispatch_wait_reason.as_deref(),
            Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_HUMAN_REVIEW)
        );
        assert_eq!(
            runtime(&settled.id).dispatch_wait_label.as_deref(),
            Some("3 review findings to read before merging")
        );
        assert_eq!(runtime(&settled.id).next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));

        assert_eq!(chore(&failed.id).review_section, Some(ReviewSection::Ready));
        assert_eq!(
            runtime(&failed.id).dispatch_wait_label.as_deref(),
            Some("1 review finding to read before merging")
        );
        assert_eq!(runtime(&failed.id).next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));

        assert_eq!(chore(&legacy.id).review_section, Some(ReviewSection::Pending));
        assert_eq!(
            runtime(&legacy.id).dispatch_wait_reason.as_deref(),
            Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_REVISION_PENDING)
        );
        assert_eq!(runtime(&legacy.id).next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));

        assert_eq!(
            chore(&held_scope.id).review_section,
            Some(ReviewSection::NeedsAttention)
        );
        assert_eq!(
            runtime(&held_scope.id).dispatch_wait_label.as_deref(),
            Some("1 review finding held for your decision in Needs Attention")
        );
        assert_eq!(runtime(&held_scope.id).next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
        let decision_chores: Vec<_> = tree
            .chores
            .iter()
            .filter(|c| c.created_via == format!("pr_review:scope:{}:wp-held", held_scope.id))
            .collect();
        assert_eq!(
            decision_chores.len(),
            1,
            "backfill must create exactly one decision chore"
        );
        assert_eq!(decision_chores[0].review_section, Some(ReviewSection::NeedsAttention));
        assert!(decision_chores[0].operator_question.is_some());
        assert_eq!(
            chore(&held_scope.id).operator_question,
            decision_chores[0].operator_question
        );
        let _ = std::fs::remove_dir_all(&dir);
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
        attach_review_card_for_family(
            &mut revision,
            None,
            true,
            false,
            ReviewNextActor::Unspecified,
            true,
            false,
        );
        assert_eq!(revision.review_section, None);
        assert!(revision.board_folded_revision);

        let mut root = with_operator_question(in_revision(ready_card()));
        attach_review_card_for_family(&mut root, None, true, false, ReviewNextActor::Unspecified, true, false);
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
        assert!(would_be_ready_without_queue_rejection(&t, true));
    }

    #[test]
    fn queue_rejection_would_not_be_ready_while_ai_review_is_due() {
        for state in ["not_reviewed", "review_queued", "reviewing", "reviewed_with_findings"] {
            let mut t = with_ai_state(ready_card(), state);
            t.merge_blocking_state = Some(queue_rejected_conflict_state());
            t.ready_for_review = false;
            assert!(
                !would_be_ready_without_queue_rejection(&t, true),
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
}
