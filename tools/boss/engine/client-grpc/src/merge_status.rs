//! Map a projected [`boss_protocol::Task`] and batch-loaded [`BoardMergeFacts`]
//! onto phone `BoardService` merge types (`WorkItemMerge`).
//!
//! All merge-eligibility and merge-progress classification happens here in the
//! engine so phone clients never infer readiness from CI, review, or PR strings.

use boss_protocol::{
    MERGE_INTENT_INVALIDATED, MERGE_INTENT_LAPSED, MERGE_INTENT_MERGED, MERGE_INTENT_NEEDS_REVIEW,
    MERGE_INTENT_REASON_ATTEMPT_ENDED, MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
    MERGE_INTENT_REASON_AWAITING_OWNER_DECISION, MERGE_INTENT_REASON_BLOCKED,
    MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION, MERGE_INTENT_REASON_CHANGES_REQUESTED,
    MERGE_INTENT_REASON_CI_FIX_DECLINED, MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED,
    MERGE_INTENT_REASON_NON_REMEDIATION_REVISION, MERGE_INTENT_REASON_PARKED, MERGE_INTENT_REASON_REMERGE_LIMIT,
    MERGE_INTENT_REASON_REMERGE_REFUSED, MERGE_INTENT_REASON_REMERGE_UNANSWERED,
    MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE, MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
    MERGE_POPOVER_ACTION_REQUEST_MERGE, NEXT_ACTOR_HUMAN, Task,
};
use boss_protocol::{
    MERGE_INTENT_REASON_OWNER_DECLINED, MERGE_INTENT_REASON_RESOLUTION_STOPPED, MERGE_INTENT_REASON_WAITING_FOR_CHECKS,
    MergePopoverStage as Stage,
};
use boss_protocol_client::v1::{MergeDropReason, MergeRefusalReason, MergeState, MergeWaitReason, WorkItemMerge};
use boss_work_db::BoardMergeFacts;

pub use boss_merge_request::AUTO_PR_MAINTENANCE_DISABLED_MESSAGE;

/// Whether `task` has an active or dropped-out merge state that should remain
/// visible on the phone's `Ready` stream when no live worker places it in
/// `Working`.
pub fn retain_in_ready_section(task: &Task) -> bool {
    if task.status.is_terminal() {
        return false;
    }
    if !task.pr_url.as_deref().is_some_and(|url| !url.trim().is_empty()) {
        return false;
    }
    if is_merged(task) {
        // Keep a task whose queue state already flipped to `merged` before
        // `status` reaches `Done` visible long enough to deliver `MERGED`.
        return true;
    }
    has_active_merge(task) || has_dropped_out_merge(task)
}

/// Preserve the Mac Merging section's signed numeric rank in a lexical key.
/// Missing or malformed ranks sort last; Navigator breaks ties by root id.
pub fn merging_sort_key(task: &Task) -> String {
    let order = task
        .merge_queue_detail
        .as_deref()
        .and_then(|detail| serde_json::from_str::<serde_json::Value>(detail).ok())
        .and_then(|detail| detail.get("section_order").and_then(serde_json::Value::as_i64))
        .unwrap_or(i64::MAX);
    let unsigned_order = i128::from(order) - i128::from(i64::MIN);
    format!("{unsigned_order:020}")
}

/// Compute the typed [`WorkItemMerge`] summary for `task`.
pub fn work_item_merge_from_task(task: &Task, facts: &BoardMergeFacts) -> WorkItemMerge {
    let pr_head_sha = facts.pr_head_shas.get(&task.id).cloned();
    let attempt_id = task
        .merge_intent
        .as_ref()
        .map(|intent| intent.id.clone())
        .unwrap_or_default();

    if is_merged(task) {
        return WorkItemMerge {
            attempt_id,
            state: MergeState::Merged.into(),
            waiting_on: MergeWaitReason::Unspecified.into(),
            drop_reason: MergeDropReason::Unspecified.into(),
            detail: clean_popover_text(task, "The pull request has been merged."),
            can_merge: false,
            pr_head_sha,
            refusal_reason: MergeRefusalReason::Unspecified.into(),
            refusal_detail: String::new(),
        };
    }

    if let Some(preparation) = facts.preparations.get(&task.id)
        && (preparation.failure.is_none() || !has_active_merge(task))
    {
        let (state, waiting, drop_reason) = match preparation.failure {
            None => (
                MergeState::Waiting,
                MergeWaitReason::BaseUpdate,
                MergeDropReason::Unspecified,
            ),
            Some(reason) => (
                MergeState::DroppedOut,
                MergeWaitReason::Unspecified,
                match reason {
                    boss_work_db::MergePreparationFailure::Conflict => MergeDropReason::Conflict,
                    boss_work_db::MergePreparationFailure::Signoff
                    | boss_work_db::MergePreparationFailure::BaseUpdate
                    | boss_work_db::MergePreparationFailure::Arming => MergeDropReason::Blocked,
                    boss_work_db::MergePreparationFailure::HeadWait => MergeDropReason::GithubRefused,
                },
            ),
        };
        let eligibility = evaluate_eligibility(task, facts, pr_head_sha.as_deref());
        let (refusal_reason, refusal_detail) = eligibility
            .clone()
            .err()
            .unwrap_or((MergeRefusalReason::Unspecified, String::new()));
        return WorkItemMerge {
            attempt_id: preparation.attempt_id.clone(),
            state: state.into(),
            waiting_on: waiting.into(),
            drop_reason: drop_reason.into(),
            detail: preparation.detail.clone(),
            can_merge: preparation.failure.is_some() && eligibility.is_ok(),
            pr_head_sha,
            refusal_reason: refusal_reason.into(),
            refusal_detail,
        };
    }

    let withdrawing_or_mismatched =
        facts.withdrawing_trunk_roots.contains(&task.id) || facts.mismatched_trunk_pr_roots.contains(&task.id);

    if !withdrawing_or_mismatched && has_active_merge(task) {
        let (state, waiting_on, fallback_detail) = classify_active_merge(task);
        let detail = clean_popover_text(task, fallback_detail);
        let retry_allowed = task
            .merge_popover_status
            .as_ref()
            .and_then(|status| status.action.as_deref())
            == Some(MERGE_POPOVER_ACTION_REQUEST_MERGE);
        let (can_merge, refusal_reason, refusal_detail) = if retry_allowed {
            match evaluate_eligibility(task, facts, pr_head_sha.as_deref()) {
                Ok(()) => (true, MergeRefusalReason::Unspecified, String::new()),
                Err((reason, msg)) => (false, reason, msg),
            }
        } else {
            (false, MergeRefusalReason::Unspecified, String::new())
        };
        return WorkItemMerge {
            attempt_id,
            state: state.into(),
            waiting_on: waiting_on.into(),
            drop_reason: MergeDropReason::Unspecified.into(),
            detail,
            can_merge,
            pr_head_sha,
            refusal_reason: refusal_reason.into(),
            refusal_detail,
        };
    }

    let eligibility = evaluate_eligibility(task, facts, pr_head_sha.as_deref());
    let (can_merge, refusal_reason, refusal_detail) = match eligibility {
        Ok(()) => (true, MergeRefusalReason::Unspecified, String::new()),
        Err((reason, msg)) => (false, reason, msg),
    };

    if has_dropped_out_merge(task) {
        let drop_reason = classify_drop_reason(task);
        let detail = dropped_out_detail(task, can_merge);
        return WorkItemMerge {
            attempt_id,
            state: MergeState::DroppedOut.into(),
            waiting_on: MergeWaitReason::Unspecified.into(),
            drop_reason: drop_reason.into(),
            detail,
            can_merge,
            pr_head_sha,
            refusal_reason: refusal_reason.into(),
            refusal_detail,
        };
    }

    WorkItemMerge {
        attempt_id,
        state: MergeState::None.into(),
        waiting_on: MergeWaitReason::Unspecified.into(),
        drop_reason: MergeDropReason::Unspecified.into(),
        detail: String::new(),
        can_merge,
        pr_head_sha,
        refusal_reason: refusal_reason.into(),
        refusal_detail,
    }
}

fn is_merged(task: &Task) -> bool {
    if task
        .navigator
        .as_deref()
        .and_then(|nav| nav.root.as_ref())
        .and_then(|root| root.merge_evidence.as_ref())
        .is_some()
    {
        return true;
    }
    if task.merge_queue_state.as_deref() == Some("merged") {
        return true;
    }
    if task
        .merge_intent
        .as_ref()
        .is_some_and(|intent| intent.status == MERGE_INTENT_MERGED)
    {
        return true;
    }
    if task
        .merge_popover_status
        .as_ref()
        .is_some_and(|popover| popover.stage == Stage::Merged)
    {
        return true;
    }
    false
}

fn has_active_merge(task: &Task) -> bool {
    task.merge_intent.as_ref().is_some_and(|intent| intent.is_active())
        || matches!(
            task.merge_queue_state.as_deref(),
            Some("queued" | "auto_merge_enabled" | "merge_requested" | "resolving_conflicts")
        )
}

fn has_dropped_out_merge(task: &Task) -> bool {
    if has_active_merge(task) || is_merged(task) {
        return false;
    }
    if task.merge_intent.as_ref().is_some_and(|intent| {
        matches!(
            intent.status.as_str(),
            MERGE_INTENT_NEEDS_REVIEW | MERGE_INTENT_INVALIDATED | MERGE_INTENT_LAPSED
        )
    }) {
        return true;
    }
    task.merge_blocking_state.as_ref().is_some_and(|blocking| {
        matches!(
            blocking.kind.as_str(),
            "queue_rejected" | "queue_rejected_ci" | "queue_rejected_conflict" | "merge_paused" | "merge_blocked"
        )
    })
}

fn classify_active_merge(task: &Task) -> (MergeState, MergeWaitReason, &'static str) {
    let queue_state = task.merge_queue_state.as_deref();
    let blocking_kind = task.merge_blocking_state.as_deref().map(|b| b.kind.as_str());
    let stage = task.merge_popover_status.as_ref().map(|p| p.stage);
    let intent = task.merge_intent.as_ref().filter(|i| i.is_active());
    let intent_reason = intent.and_then(|i| i.reason.as_deref());

    if queue_state == Some("resolving_conflicts")
        || blocking_kind == Some("resolving_conflict")
        || stage == Some(Stage::ConflictResolution)
    {
        return (
            MergeState::Waiting,
            MergeWaitReason::ConflictResolution,
            "Boss is resolving merge conflicts.",
        );
    }
    if blocking_kind == Some("repairing_checks") || stage == Some(Stage::CiRepair) {
        return (
            MergeState::Waiting,
            MergeWaitReason::CiRepair,
            "Boss is repairing failing checks.",
        );
    }
    if queue_state == Some("queued") {
        return (
            MergeState::InQueue,
            MergeWaitReason::Unspecified,
            "The pull request is in the merge queue.",
        );
    }
    if task.has_in_progress_revision || intent_reason == Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX) {
        return (
            MergeState::Waiting,
            MergeWaitReason::Revision,
            "Waiting for an in-progress revision to finish.",
        );
    }
    if task.ai_reviewing
        || matches!(task.ai_review_state.as_deref(), Some("reviewing" | "review_queued"))
        || intent_reason == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
        || stage == Some(Stage::AiReview)
    {
        return (
            MergeState::Waiting,
            MergeWaitReason::AiReview,
            "Waiting for AI review to finish.",
        );
    }
    if intent.is_some_and(|i| i.retry_at.is_some()) || stage == Some(Stage::GithubRetry) {
        return (
            MergeState::Waiting,
            MergeWaitReason::GithubRetry,
            "GitHub was temporarily unavailable; Boss will retry automatically.",
        );
    }
    if stage == Some(Stage::BaseUpdate) {
        return (
            MergeState::Waiting,
            MergeWaitReason::BaseUpdate,
            "Updating the pull request onto the latest base branch.",
        );
    }
    if task.ci_required_state.as_deref() == Some("in_progress")
        || intent_reason == Some(MERGE_INTENT_REASON_WAITING_FOR_CHECKS)
        || stage == Some(Stage::Checks)
        || queue_state == Some("auto_merge_enabled")
    {
        return (
            MergeState::Waiting,
            MergeWaitReason::Checks,
            "Waiting for required checks to pass.",
        );
    }
    if intent_reason == Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
        || task.merge_popover_status.as_ref().and_then(|p| p.next_actor.as_deref()) == Some(NEXT_ACTOR_HUMAN)
    {
        return (
            MergeState::Waiting,
            MergeWaitReason::HumanReview,
            "Waiting on human review before merging can continue.",
        );
    }
    (
        MergeState::Requested,
        MergeWaitReason::Unspecified,
        "Merge requested; Boss is checking merge readiness.",
    )
}

fn classify_drop_reason(task: &Task) -> MergeDropReason {
    let blocking_kind = task.merge_blocking_state.as_deref().map(|b| b.kind.as_str());
    if let Some(intent) = task.merge_intent.as_ref().filter(|i| !i.is_active()) {
        if intent.is_ci_budget_exhausted() {
            return MergeDropReason::ChecksFailed;
        }
        match intent.reason.as_deref() {
            Some(MERGE_INTENT_REASON_CI_FIX_DECLINED) => return MergeDropReason::ChecksFailed,
            Some(MERGE_INTENT_REASON_RESOLUTION_STOPPED) => return MergeDropReason::Conflict,
            Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION | MERGE_INTENT_REASON_NON_REMEDIATION_REVISION) => {
                return MergeDropReason::PrChanged;
            }
            Some(MERGE_INTENT_REASON_CHANGES_REQUESTED) => return MergeDropReason::ChangesRequested,
            Some(MERGE_INTENT_REASON_PARKED) => return MergeDropReason::Parked,
            Some(MERGE_INTENT_REASON_BLOCKED | MERGE_INTENT_REASON_OWNER_DECLINED) => return MergeDropReason::Blocked,
            Some(
                MERGE_INTENT_REASON_REMERGE_REFUSED
                | MERGE_INTENT_REASON_REMERGE_UNANSWERED
                | MERGE_INTENT_REASON_REMERGE_LIMIT
                | MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED,
            ) => return MergeDropReason::GithubRefused,
            Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE | MERGE_INTENT_REASON_ATTEMPT_ENDED) => {
                return MergeDropReason::RemovedFromQueue;
            }
            _ => {}
        }
        if task
            .merge_popover_status
            .as_ref()
            .is_some_and(|p| p.ended_request.is_some() || p.repair_review.is_some())
        {
            return MergeDropReason::PrChanged;
        }
    }
    match blocking_kind {
        Some("queue_rejected_ci") => MergeDropReason::ChecksFailed,
        Some("queue_rejected_conflict") => MergeDropReason::Conflict,
        _ => MergeDropReason::RemovedFromQueue,
    }
}

/// Evaluate whether the engine can accept a new phone `MergeWhenReady` request
/// for `task` right now, returning the typed refusal reason and plain-words
/// explanation when it cannot.
pub fn evaluate_eligibility(
    task: &Task,
    facts: &BoardMergeFacts,
    pr_head_sha: Option<&str>,
) -> Result<(), (MergeRefusalReason, String)> {
    boss_merge_request::evaluate_merge_gates(
        task,
        &boss_merge_request::MergeGateFacts {
            merge_mechanism: facts.merge_mechanism.as_deref(),
            auto_pr_maintenance_enabled: facts.auto_pr_maintenance_enabled,
            open_revisions: facts.open_revisions.get(&task.id).map(Vec::as_slice),
            retry_conflict_revision: facts.retry_conflict_revisions.get(&task.id).map(String::as_str),
            queue: if facts.mismatched_trunk_pr_roots.contains(&task.id) {
                boss_merge_request::QueueGate::OtherPullRequest
            } else if facts.withdrawing_trunk_roots.contains(&task.id) {
                boss_merge_request::QueueGate::Withdrawing
            } else {
                boss_merge_request::QueueGate::Clear
            },
        },
        pr_head_sha,
        true,
        true,
        true,
        &[],
    )
    .map(|_| ())
}

fn dropped_out_detail(task: &Task, can_merge: bool) -> String {
    let fallback = if can_merge || task.blocked_reason.as_deref() != Some("question_dismissed") {
        "The previous merge request ended before merging."
    } else {
        ""
    };
    match task.merge_popover_status.as_ref() {
        Some(popover)
            if task.blocked_reason.as_deref() == Some("question_dismissed") && popover.stage != Stage::Ended =>
        {
            fallback.to_owned()
        }
        _ => clean_popover_text(task, fallback),
    }
}

fn clean_popover_text(task: &Task, fallback: &str) -> String {
    let Some(popover) = task.merge_popover_status.as_ref() else {
        return fallback.to_owned();
    };
    let first_line = popover
        .detail
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if !first_line.is_empty() {
        return first_line.to_owned();
    }
    let summary = popover.summary.trim();
    if !summary.is_empty() {
        return summary.to_owned();
    }
    fallback.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::TaskStatus;
    use boss_protocol::{
        DesignPlanMergeSignoffState, MERGE_INTENT_ACTIVE, MergeIntent, MergePopoverStatus, NavigatorMergeEvidence,
        NavigatorProjection, NavigatorRevisionSummary, NavigatorRoot, NavigatorSection as DomainSection, TaskKind,
    };

    fn base_ready_task() -> Task {
        let mut task = Task::builder()
            .id("task_1")
            .product_id("prod_1")
            .name("Ship merge button")
            .description("Brief")
            .created_at("1")
            .updated_at("1")
            .kind(TaskKind::Task)
            .status(TaskStatus::InReview)
            .pr_url("https://github.com/spinyfin/mono/pull/42")
            .pr_mergeable_state("mergeable")
            .ci_required_state("success")
            .build();
        task.navigator = Some(Box::new(NavigatorProjection {
            version: boss_protocol::NAVIGATOR_PROJECTION_VERSION,
            root_task_id: "task_1".into(),
            root: Some(
                NavigatorRoot::builder()
                    .activities(vec![])
                    .default_detail(boss_protocol::NavigatorDetail::Review)
                    .reason(boss_protocol::NavigatorReason::Human {
                        action: boss_protocol::NavigatorHumanAction::Merge,
                    })
                    .reason_label("Merge")
                    .revisions(NavigatorRevisionSummary::default())
                    .section(DomainSection::Ready)
                    .sort_key("0|1")
                    .build(),
            ),
        }));
        task
    }

    fn facts_with_head(head: &str) -> BoardMergeFacts {
        let mut facts = BoardMergeFacts::default();
        facts.pr_head_shas.insert("task_1".into(), head.into());
        facts
    }

    #[test]
    fn merge_order_matches_numeric_ranks_and_position_changes_emit_delta() {
        use crate::board_service::navigator_card_from_task_with_merge;
        use boss_board_projection::NavigatorDeltaRing;
        use std::collections::BTreeMap;

        let facts = facts_with_head("sha");
        let mut queued = base_ready_task();
        queued.merge_queue_state = Some("queued".into());
        queued.merge_queue_detail = Some(r#"{"section_order":2}"#.into());
        let before = navigator_card_from_task_with_merge(&queued, true, Some(&facts)).unwrap();
        let mut waiting = queued.clone();
        waiting.merge_queue_state = Some("auto_merge_enabled".into());
        waiting.merge_queue_detail = Some(r#"{"section_order":1000000}"#.into());
        let waiting_card = navigator_card_from_task_with_merge(&waiting, true, Some(&facts)).unwrap();
        assert!(before.sort_key < waiting_card.sort_key);
        assert_eq!(waiting_card.merge.unwrap().state(), MergeState::Waiting);
        let mut ring = NavigatorDeltaRing::new(
            "epoch".into(),
            8,
            1,
            BTreeMap::from([(before.root_id.clone(), before.clone())]),
        );
        queued.merge_queue_detail = Some(r#"{"section_order":10}"#.into());
        let after = navigator_card_from_task_with_merge(&queued, true, Some(&facts)).unwrap();
        assert!(before.sort_key < after.sort_key);
        let delta = ring
            .apply_revision(2, BTreeMap::from([(after.root_id.clone(), after.clone())]))
            .unwrap()
            .unwrap();
        assert_eq!(delta.upserted, vec![after]);
        assert!(delta.removed_root_ids.is_empty());
        for missing in [None, Some("invalid"), Some(r#"{"section_order":"bad"}"#)] {
            waiting.merge_queue_detail = missing.map(str::to_owned);
            assert!(merging_sort_key(&queued) < merging_sort_key(&waiting));
        }
        queued.merge_queue_detail = Some(r#"{"section_order":-1}"#.into());
        assert!(merging_sort_key(&queued) < before.sort_key);
        let legacy = navigator_card_from_task_with_merge(&queued, true, None).unwrap();
        assert_eq!(legacy.sort_key, "0|1");
    }

    #[test]
    fn clean_ready_task_is_eligible_with_observed_head() {
        let task = base_ready_task();
        let merge = work_item_merge_from_task(&task, &facts_with_head("sha-123"));
        assert_eq!(merge.state, i32::from(MergeState::None));
        assert!(merge.can_merge);
        assert_eq!(merge.pr_head_sha.as_deref(), Some("sha-123"));
        assert_eq!(merge.refusal_reason, i32::from(MergeRefusalReason::Unspecified));
    }

    fn signoff_facts() -> boss_merge_request::MergeGateFacts<'static> {
        boss_merge_request::MergeGateFacts {
            merge_mechanism: Some("direct"),
            auto_pr_maintenance_enabled: true,
            open_revisions: None,
            retry_conflict_revision: None,
            queue: boss_merge_request::QueueGate::Clear,
        }
    }

    fn pending_signoff() -> Box<boss_protocol::DesignPlanMergeSignoff> {
        Box::new(
            boss_protocol::DesignPlanMergeSignoff::builder()
                .proposal_id("prp_1")
                .reviewed_pr_url("https://github.com/spinyfin/mono/pull/42")
                .reviewed_pr_head_sha("sha-123")
                .in_scope_entry_count(2)
                .estimated_changed_files(4)
                .estimated_changed_lines(80)
                .state(DesignPlanMergeSignoffState::PendingMerge)
                .size_signoff_required(true)
                .size_summary("2 tasks (~4 files, ~80 lines)")
                .scope_decisions(vec!["Decision S1: Keep it in one PR.".to_owned()])
                .approval_statement("Approve plan")
                .build(),
        )
    }

    #[test]
    fn pending_design_plan_admits_phone_only_with_captured_consent() {
        let mut task = base_ready_task();
        task.design_plan_signoff = Some(pending_signoff());
        let facts = signoff_facts();

        let with_consent =
            boss_merge_request::evaluate_merge_gates(&task, &facts, Some("sha-123"), true, true, true, &[]);
        assert!(with_consent.is_ok());

        let mac = boss_merge_request::evaluate_merge_gates(&task, &facts, Some("sha-123"), false, false, true, &[]);
        assert!(mac.is_ok());

        let (reason, message) =
            boss_merge_request::evaluate_merge_gates(&task, &facts, Some("sha-123"), true, false, true, &[])
                .unwrap_err();
        assert_eq!(reason, MergeRefusalReason::PlanApprovalRequired);
        assert!(message.contains("did not include the plan disclosures"));
    }

    #[test]
    fn stale_design_plan_refuses_with_recheck_copy_on_phone() {
        let mut task = base_ready_task();
        let mut stale = pending_signoff();
        stale.state = DesignPlanMergeSignoffState::StaleHead;
        stale.blocks_merge = true;
        task.design_plan_signoff = Some(stale);
        let facts = signoff_facts();

        let (reason, message) =
            boss_merge_request::evaluate_merge_gates(&task, &facts, Some("sha-123"), true, true, true, &[])
                .unwrap_err();
        assert_eq!(reason, MergeRefusalReason::PlanApprovalRequired);
        assert!(message.contains("re-checked on the new commit"));
        assert!(!message.contains("Mac"));
    }

    #[test]
    fn missing_head_disables_merge_with_head_unknown() {
        let task = base_ready_task();
        let merge = work_item_merge_from_task(&task, &BoardMergeFacts::default());
        assert!(!merge.can_merge);
        assert_eq!(merge.refusal_reason, i32::from(MergeRefusalReason::HeadUnknown));
        assert!(!merge.refusal_detail.is_empty());
    }

    #[test]
    fn dropout_copy_does_not_classify_reason_and_attempt_identity_survives() {
        let mut task = base_ready_task();
        task.merge_intent = Some(
            MergeIntent::builder()
                .id("attempt-stable")
                .work_item_id("task_1")
                .pr_url("https://github.com/spinyfin/mono/pull/42")
                .status(MERGE_INTENT_LAPSED)
                .reason("unknown-reason")
                .detail("An owner decision changed conflict checks.")
                .requested_at("1")
                .ended_at("2")
                .build(),
        );
        let facts = facts_with_head("sha-123");
        let merge = work_item_merge_from_task(&task, &facts);
        assert_eq!(merge.drop_reason, i32::from(MergeDropReason::RemovedFromQueue));
        assert_eq!(merge.attempt_id, "attempt-stable");
    }

    #[test]
    fn dropped_out_keeps_non_ended_detail_for_other_blockers() {
        let mut task = base_ready_task();
        task.status = TaskStatus::Blocked;
        task.blocked_reason = Some("merge_blocked".into());
        task.merge_blocking_state = Some(Box::new(
            boss_protocol::MergeBlockingState::builder()
                .kind("queue_rejected_ci")
                .badge_label("Queue rejected: CI")
                .status_line("Rejected")
                .tooltip("Evicted.")
                .build(),
        ));
        task.merge_popover_status = Some(
            MergePopoverStatus::builder()
                .stage(Stage::Requested)
                .request_merge(false)
                .summary("Merge: working")
                .detail("Boss is working on the requirements for merging.")
                .tone("progress")
                .build(),
        );
        let merge = work_item_merge_from_task(&task, &facts_with_head("sha-123"));
        assert_eq!(merge.state(), MergeState::DroppedOut);
        assert!(!merge.can_merge);
        assert_eq!(merge.detail, "Boss is working on the requirements for merging.");
    }

    #[test]
    fn active_waiting_queued_merged_and_dropped_out_states_map_cleanly() {
        let facts = facts_with_head("sha-123");

        // Waiting on checks
        let mut waiting = base_ready_task();
        waiting.ci_required_state = Some("in_progress".into());
        waiting.merge_intent = Some(
            MergeIntent::builder()
                .id("mi_1")
                .work_item_id("task_1")
                .pr_url("https://github.com/spinyfin/mono/pull/42")
                .status(MERGE_INTENT_ACTIVE)
                .reason("waiting_for_checks")
                .requested_at("1")
                .build(),
        );
        let merge = work_item_merge_from_task(&waiting, &facts);
        assert_eq!(merge.state, i32::from(MergeState::Waiting));
        assert_eq!(merge.waiting_on, i32::from(MergeWaitReason::Checks));
        assert!(!merge.can_merge);
        assert!(retain_in_ready_section(&waiting));

        // In queue
        let mut queued = base_ready_task();
        queued.merge_queue_state = Some("queued".into());
        queued.merge_popover_status = Some(
            MergePopoverStatus::builder()
                .request_merge(false)
                .summary("Merge: in queue")
                .detail("The pull request has been added to the merge queue.")
                .tone("progress")
                .build(),
        );
        let merge = work_item_merge_from_task(&queued, &facts);
        assert_eq!(merge.state, i32::from(MergeState::InQueue));
        assert!(!merge.can_merge);
        assert!(retain_in_ready_section(&queued));

        // Dropped out (removed from queue, re-mergeable)
        let mut dropped = base_ready_task();
        dropped.merge_intent = Some(
            MergeIntent::builder()
                .id("mi_2")
                .work_item_id("task_1")
                .pr_url("https://github.com/spinyfin/mono/pull/42")
                .status(MERGE_INTENT_LAPSED)
                .reason(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE)
                .requested_at("1")
                .ended_at("2")
                .build(),
        );
        let merge = work_item_merge_from_task(&dropped, &facts);
        assert_eq!(merge.state, i32::from(MergeState::DroppedOut));
        assert_eq!(merge.drop_reason, i32::from(MergeDropReason::RemovedFromQueue));
        assert!(merge.can_merge);
        assert!(retain_in_ready_section(&dropped));

        // Merged
        let mut merged = base_ready_task();
        merged.navigator.as_mut().unwrap().root.as_mut().unwrap().merge_evidence = Some(NavigatorMergeEvidence {
            pr_url: "https://github.com/spinyfin/mono/pull/42".into(),
            observed_at: "10".into(),
            merged_at: Some("10".into()),
        });
        let merge = work_item_merge_from_task(&merged, &facts);
        assert_eq!(merge.state, i32::from(MergeState::Merged));
        assert!(!merge.can_merge);
    }

    #[test]
    fn refusal_reasons_cover_parked_changes_requested_open_question_and_revisions() {
        let facts = facts_with_head("sha-123");

        let mut parked = base_ready_task();
        parked.parked_at = Some("1".into());
        assert_eq!(
            work_item_merge_from_task(&parked, &facts).refusal_reason,
            i32::from(MergeRefusalReason::Parked)
        );

        let mut changes = base_ready_task();
        changes.review_required_state = Some("changes_requested".into());
        assert_eq!(
            work_item_merge_from_task(&changes, &facts).refusal_reason,
            i32::from(MergeRefusalReason::ChangesRequested)
        );

        let mut revisions = base_ready_task();
        revisions.has_in_progress_revision = true;
        assert_eq!(
            work_item_merge_from_task(&revisions, &facts).refusal_reason,
            i32::from(MergeRefusalReason::OpenRevisions)
        );

        let mut no_pr = base_ready_task();
        no_pr.pr_url = None;
        assert_eq!(
            work_item_merge_from_task(&no_pr, &facts).refusal_reason,
            i32::from(MergeRefusalReason::NoPullRequest)
        );

        let mut not_in_review = base_ready_task();
        not_in_review.status = TaskStatus::Active;
        assert_eq!(
            work_item_merge_from_task(&not_in_review, &facts).refusal_reason,
            i32::from(MergeRefusalReason::NotInReview)
        );

        let mut findings = base_ready_task();
        findings.status = TaskStatus::Blocked;
        findings.blocked_reason = Some("review_feedback".into());
        assert_eq!(
            work_item_merge_from_task(&findings, &facts).refusal_reason,
            i32::from(MergeRefusalReason::ReviewFindings)
        );

        let mut question = base_ready_task();
        question.status = TaskStatus::Blocked;
        question.blocked_reason = Some("awaiting_operator_answer".into());
        let qm = work_item_merge_from_task(&question, &facts);
        assert_eq!(qm.refusal_reason(), MergeRefusalReason::OpenQuestion);
        assert_eq!(
            qm.refusal_detail,
            "Answer the open question on this item before merging."
        );
        let mut dismissed = question.clone();
        dismissed.blocked_reason = Some("question_dismissed".into());
        dismissed.merge_blocking_state = Some(Box::new(
            boss_protocol::MergeBlockingState::builder()
                .kind("queue_rejected_ci")
                .badge_label("Queue rejected: CI")
                .status_line("Rejected")
                .tooltip("Evicted.")
                .build(),
        ));
        dismissed.merge_popover_status = Some(
            MergePopoverStatus::builder()
                .stage(Stage::ConflictResolution)
                .request_merge(false)
                .summary("Merge: waiting to resolve conflicts")
                .detail("The merge can be requested once this item is in review.")
                .tone("neutral")
                .build(),
        );
        let dm = work_item_merge_from_task(&dismissed, &facts);
        assert!(!dm.can_merge && dm.detail.is_empty() && dm.state() == MergeState::DroppedOut);
        assert!(
            (dm.drop_reason(), dm.refusal_reason()) == (MergeDropReason::ChecksFailed, MergeRefusalReason::NotInReview)
        );
        assert_eq!(
            dm.refusal_detail,
            "This item’s question was dismissed; start it again or move it back to Review before merging."
        );
        (question.status, question.blocked_reason) = (TaskStatus::Active, None);
        let am = work_item_merge_from_task(&question, &facts);
        assert!(am.refusal_reason() == MergeRefusalReason::NotInReview && am.refusal_detail != qm.refusal_detail);

        let mut deletion = base_ready_task();
        deletion.status = TaskStatus::Blocked;
        deletion.blocked_reason = Some("deletion_signoff".into());
        assert_eq!(
            work_item_merge_from_task(&deletion, &facts).refusal_reason,
            i32::from(MergeRefusalReason::DeletionSignoff)
        );

        let mut dep = base_ready_task();
        dep.status = TaskStatus::Blocked;
        dep.blocked_reason = Some("dependency".into());
        assert_eq!(
            work_item_merge_from_task(&dep, &facts).refusal_reason,
            i32::from(MergeRefusalReason::PrerequisitePending)
        );

        let mut plan = base_ready_task();
        plan.design_plan_signoff = Some(Box::new(
            boss_protocol::DesignPlanMergeSignoff::builder()
                .proposal_id("prp_1")
                .reviewed_pr_url("https://github.com/spinyfin/mono/pull/42")
                .reviewed_pr_head_sha("sha-123")
                .in_scope_entry_count(1)
                .estimated_changed_files(5)
                .estimated_changed_lines(100)
                .state(DesignPlanMergeSignoffState::PendingMerge)
                .approval_statement("Approve plan")
                .size_summary("1 PR")
                .build(),
        ));
        let plan_merge = work_item_merge_from_task(&plan, &facts);
        assert!(plan_merge.can_merge);
        assert_eq!(plan_merge.refusal_reason, i32::from(MergeRefusalReason::Unspecified));

        let mut conflict_no_maint = base_ready_task();
        conflict_no_maint.pr_mergeable_state = Some("conflicting".into());
        let mut maint_off_facts = facts.clone();
        maint_off_facts.auto_pr_maintenance_enabled = false;
        assert_eq!(
            work_item_merge_from_task(&conflict_no_maint, &maint_off_facts).refusal_reason,
            i32::from(MergeRefusalReason::ConflictMaintenanceDisabled)
        );

        let mut withdrawing_facts = facts.clone();
        withdrawing_facts.withdrawing_trunk_roots.insert("task_1".into());
        assert_eq!(
            work_item_merge_from_task(&base_ready_task(), &withdrawing_facts).refusal_reason,
            i32::from(MergeRefusalReason::QueueWithdrawalPending)
        );

        let mut bad_mech_facts = facts.clone();
        bad_mech_facts.merge_mechanism = Some("unsupported_mech".into());
        assert_eq!(
            work_item_merge_from_task(&base_ready_task(), &bad_mech_facts).refusal_reason,
            i32::from(MergeRefusalReason::MergeMechanismUnavailable)
        );

        let mut ci_exhausted = base_ready_task();
        ci_exhausted.ci_required_state = Some("fail".into());
        ci_exhausted.merge_intent = Some(
            MergeIntent::builder()
                .id("mi_ci")
                .work_item_id("task_1")
                .pr_url("https://github.com/spinyfin/mono/pull/42")
                .status(MERGE_INTENT_NEEDS_REVIEW)
                .reason("ci_failure_exhausted")
                .requested_at("1")
                .ended_at("2")
                .build(),
        );
        assert_eq!(
            work_item_merge_from_task(&ci_exhausted, &facts).refusal_reason,
            i32::from(MergeRefusalReason::ChecksFailing)
        );
    }
    #[test]
    fn active_and_merged_stages_do_not_depend_on_display_copy() {
        let mut task = base_ready_task();
        task.merge_queue_state = Some("merge_requested".into());
        for (stage, waiting_on) in [
            (Stage::BaseUpdate, MergeWaitReason::BaseUpdate),
            (Stage::ConflictResolution, MergeWaitReason::ConflictResolution),
            (Stage::CiRepair, MergeWaitReason::CiRepair),
            (Stage::AiReview, MergeWaitReason::AiReview),
            (Stage::GithubRetry, MergeWaitReason::GithubRetry),
            (Stage::Checks, MergeWaitReason::Checks),
        ] {
            task.merge_popover_status = Some(
                MergePopoverStatus::builder()
                    .stage(stage)
                    .request_merge(false)
                    .summary("Completely different wording")
                    .detail("Translated detail")
                    .tone("progress")
                    .build(),
            );
            let merge = work_item_merge_from_task(&task, &facts_with_head("head"));
            assert_eq!(merge.state, i32::from(MergeState::Waiting));
            assert_eq!(merge.waiting_on, i32::from(waiting_on));
        }
        task.merge_queue_state = None;
        task.merge_popover_status.as_mut().unwrap().stage = Stage::Merged;
        assert_eq!(
            work_item_merge_from_task(&task, &facts_with_head("head")).state,
            i32::from(MergeState::Merged)
        );
    }

    #[test]
    fn eligibility_uses_the_canonical_mechanism_and_pr_parsers() {
        let mut facts = facts_with_head("head");
        facts.merge_mechanism = Some("trunk_queue:main".into());
        assert_eq!(
            evaluate_eligibility(&base_ready_task(), &facts, Some("head"))
                .unwrap_err()
                .0,
            MergeRefusalReason::MergeMechanismUnavailable
        );
        facts.merge_mechanism = Some("trunk_queue".into());
        let mut task = base_ready_task();
        task.pr_url = Some("https://github.com/example/repo/pull/not-a-number".into());
        assert_eq!(
            evaluate_eligibility(&task, &facts, Some("head")).unwrap_err().0,
            MergeRefusalReason::NoPullRequest
        );
    }

    #[test]
    fn failed_preparation_yields_to_queued_state_and_active_intent() {
        let mut facts = facts_with_head("sha-123");
        facts.preparations.insert(
            "task_1".into(),
            boss_work_db::MergePreparation {
                attempt_id: "mp_failed".into(),
                failure: Some(boss_work_db::MergePreparationFailure::Arming),
                detail: "Previous arming failed.".into(),
            },
        );

        let mut queued = base_ready_task();
        queued.merge_queue_state = Some("queued".into());
        let queued_merge = work_item_merge_from_task(&queued, &facts);
        assert_eq!(queued_merge.state, i32::from(MergeState::InQueue));
        assert_ne!(queued_merge.attempt_id, "mp_failed");

        let mut active_intent = base_ready_task();
        active_intent.merge_intent = Some(
            MergeIntent::builder()
                .id("mi_active")
                .work_item_id("task_1")
                .pr_url("https://github.com/spinyfin/mono/pull/42")
                .status("active")
                .requested_at("1")
                .build(),
        );
        let active_merge = work_item_merge_from_task(&active_intent, &facts);
        assert_eq!(active_merge.attempt_id, "mi_active");
        assert_ne!(active_merge.state, i32::from(MergeState::DroppedOut));

        // A still-running preparation keeps priority over an active intent.
        facts.preparations.get_mut("task_1").unwrap().failure = None;
        let running_merge = work_item_merge_from_task(&active_intent, &facts);
        assert_eq!(running_merge.attempt_id, "mp_failed");
        assert_eq!(running_merge.state, i32::from(MergeState::Waiting));
        assert_eq!(running_merge.waiting_on, i32::from(MergeWaitReason::BaseUpdate));
    }
}
