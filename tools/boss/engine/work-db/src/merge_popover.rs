//! One current merge outcome, rather than a concatenation of historical facts.
use boss_protocol::{MergePopoverStatus, Task};

pub(crate) fn attach(tasks: &mut [Task], chores: &mut [Task]) {
    for card in tasks.iter_mut().chain(chores.iter_mut()) {
        card.merge_popover_status = (card.pr_url.is_some() && !card.status.is_terminal()).then(|| resolve(card));
    }
}

pub(crate) fn resolve(task: &Task) -> MergePopoverStatus {
    let status = |summary: &str, detail: &str, tone: &str| MergePopoverStatus {
        summary: summary.into(),
        detail: detail.into(),
        tone: tone.into(),
    };
    if task.pr_url.is_none() {
        return status(
            "Merge: no pull request",
            "A pull request is needed before merging.",
            "neutral",
        );
    }
    let queue = task.merge_queue_state.as_deref();
    let queue_detail = task
        .merge_queue_detail
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
    if queue_detail.as_ref().and_then(|d| d["disarm_error"].as_str()).is_some() {
        return status(
            "Merge: could not pause merging",
            "Boss could not turn off automatic merging. Open the pull request to check whether it is still set to merge automatically.",
            "attention",
        );
    }
    if queue == Some("merged") || queue_detail.as_ref().and_then(|d| d["state"].as_str()) == Some("merged") {
        return status("Merge: merged", "The pull request has been merged.", "good");
    }
    let blocking = task.merge_blocking_state.as_deref();
    let kind = blocking.map(|state| state.kind.as_str());
    if kind == Some("resolving_conflict") || queue == Some("resolving_conflicts") {
        return status(
            "Merge: resolving conflicts",
            "Boss is fixing the merge conflict. You do not need to do anything yet.",
            "progress",
        );
    }
    // Queue eviction records outlive conflict repair. A confirmed clean PR
    // needs review/readmission, rather than another manual conflict resolution.
    // This changes presentation only; the merge policy retains its queue gate.
    let clean = task.pr_mergeable_state.as_deref() == Some("mergeable");
    let blocking =
        blocking.filter(|state| !(clean && matches!(state.kind.as_str(), "conflict" | "queue_rejected_conflict")));
    let kind = blocking.map(|state| state.kind.as_str());
    if task.pr_mergeable_state.as_deref() == Some("conflicting")
        || (!clean
            && (task.blocked_reason.as_deref() == Some("merge_conflict")
                || matches!(kind, Some("conflict" | "queue_rejected_conflict"))))
    {
        if task.conflict_resolution_deferred
            && task.blocked_reason.as_deref() != Some("merge_conflict")
            && kind != Some("queue_rejected_conflict")
            && task.merge_intent.as_ref().is_none_or(|i| !i.is_active())
        {
            return status(
                "Merge: waiting to resolve conflicts",
                "Request the merge when ready. Boss will then try to resolve the conflicts.",
                "neutral",
            );
        }
        return status(
            "Merge: conflict needs attention",
            "The pull request could not merge because of a conflict. Resolve the conflict, then request the merge again.",
            "attention",
        );
    }
    if task.has_in_progress_revision {
        return if task.in_revision_blocked_only {
            status(
                "Merge: changes need attention",
                "Work on the requested changes is blocked. Open the revision to see what needs your attention.",
                "attention",
            )
        } else {
            status(
                "Merge: updating the pull request",
                "Boss is working on changes. Wait for the updated pull request and its review before taking further action.",
                "progress",
            )
        };
    }
    if kind == Some("queue_rejected_ci") || task.ci_required_state.as_deref() == Some("fail") {
        return status(
            "Merge: checks failed",
            "Required checks failed. Open the pull request to inspect the failures before requesting the merge again.",
            "attention",
        );
    }
    if task.review_required_state.as_deref() == Some("changes_requested") {
        return status(
            "Merge: changes requested",
            "A reviewer requested changes. Address the review comments before requesting the merge again.",
            "attention",
        );
    }
    if matches!(
        task.review_blocked_category.as_deref(),
        Some("review_gave_up" | "review_unreviewed_after_reap")
    ) {
        return status(
            "Merge: AI review needs attention",
            "AI review could not finish. Open the pull request and review the latest changes before requesting the merge again.",
            "attention",
        );
    }
    let requested = task.merge_intent.as_ref().is_some_and(|i| i.is_active())
        || matches!(queue, Some("queued" | "auto_merge_enabled"));
    match task.ai_review_state.as_deref() {
        Some("reviewing" | "review_queued") if requested || kind == Some("merge_paused") => {
            return status(
                "Merge: waiting for AI review",
                if task.ai_review_state.as_deref() == Some("review_queued") {
                    "AI review is waiting to start. Wait for the review to finish before taking further action."
                } else {
                    "Boss is reviewing the latest changes. Wait for the review to finish before taking further action."
                },
                "progress",
            );
        }
        Some("reviewed_with_findings") => {
            return status(
                "Merge: review findings need attention",
                "The AI review found issues. Open the review findings and address them before requesting the merge again.",
                "attention",
            );
        }
        _ => {}
    }
    if let Some(blocking) = blocking {
        if blocking.next_actor.as_deref() == Some("boss") {
            return status(
                "Merge: waiting for Boss",
                "Boss is working on the requirements for merging. You do not need to do anything yet.",
                "progress",
            );
        }
        if task.merge_intent.as_ref().is_some_and(|i| i.status == "needs_review") {
            return status(
                "Merge: review needed",
                "Review the latest changes and findings in the pull request, then request the merge again.",
                "attention",
            );
        }
        return status("Merge: needs attention", blocking.next_step.as_deref().unwrap_or("The merge could not proceed. Open the pull request to check its merge requirements, then request the merge again."), "attention");
    }
    if task.merge_intent.as_ref().is_some_and(|i| !i.is_active()) {
        return status(
            "Merge: request ended",
            "The previous merge request is no longer active. Check the pull request and request the merge again when ready.",
            "neutral",
        );
    }
    if queue == Some("queued") {
        return status(
            "Merge: in queue",
            "The pull request is waiting in the merge queue. You do not need to do anything yet.",
            "progress",
        );
    }
    if requested {
        return match task.ai_review_state.as_deref() {
            Some("stale" | "not_reviewed") => status(
                "Merge: waiting for AI review",
                "The latest changes still need an AI review before merging. Boss will check whether they are ready; you do not need to request the merge again.",
                "progress",
            ),
            _ if task.ci_required_state.as_deref() == Some("in_progress") => status(
                "Merge: waiting for checks",
                "Required checks are running. The merge will continue when its requirements are met.",
                "progress",
            ),
            _ => status(
                "Merge: requested",
                "Boss is checking that the pull request is ready to merge. You do not need to request the merge again.",
                "progress",
            ),
        };
    }
    if task.pr_mergeable_state.as_deref() == Some("mergeable") {
        return status("Merge: no conflicts", "Request the merge when you are ready.", "good");
    }
    status(
        "Merge: not requested",
        "Request the merge when you are ready.",
        "neutral",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{MergeBlockingState, TaskKind, TaskStatus};

    fn card() -> Task {
        Task::builder()
            .id("card")
            .product_id("product")
            .name("Change")
            .description("")
            .created_at("")
            .updated_at("")
            .kind(TaskKind::Chore)
            .status(TaskStatus::InReview)
            .pr_url("https://github.com/example/repo/pull/42")
            .build()
    }

    #[test]
    fn repaired_queue_conflict_shows_current_review_wait_instead_of_manual_resolution() {
        let mut task = card();
        task.pr_mergeable_state = Some("mergeable".into());
        task.blocked_reason = Some("merge_conflict".into());
        task.ai_review_state = Some("stale".into());
        task.merge_intent = Some(
            boss_protocol::MergeIntent::builder()
                .id("request")
                .work_item_id("card")
                .pr_url("https://github.com/example/repo/pull/42")
                .status("active")
                .approved_head_sha("0610e17")
                .requested_at("1")
                .build(),
        );
        task.merge_blocking_state = Some(Box::new(MergeBlockingState {
            kind: "queue_rejected_conflict".into(),
            badge_label: "Conflict".into(),
            status_line: "Rejected".into(),
            tooltip: "The merge queue found a conflict".into(),
            next_actor: Some("human".into()),
            next_step: Some("Your action: resolve the merge conflict, then merge again.".into()),
            popover_title: None,
        }));
        let result = resolve(&task);
        assert_eq!(result.summary, "Merge: waiting for AI review");
        assert!(result.detail.contains("do not need to request the merge again"));
        assert!(!result.detail.contains("resolve"));
        assert!(!result.detail.contains("0610e17"));
    }

    #[test]
    fn failed_review_does_not_claim_that_boss_is_still_working() {
        let mut task = card();
        task.merge_queue_state = Some("auto_merge_enabled".into());
        task.review_blocked_category = Some("review_gave_up".into());
        let result = resolve(&task);
        assert_eq!(result.summary, "Merge: AI review needs attention");
        assert_eq!(result.tone, "attention");
        assert!(result.detail.contains("Open the pull request"));
    }

    #[test]
    fn failed_pause_is_actionable_without_exposing_raw_error_details() {
        let mut task = card();
        task.merge_queue_detail = Some(r#"{"disarm_error":"failed for 0610e17"}"#.into());
        let status = resolve(&task);
        assert_eq!(status.summary, "Merge: could not pause merging");
        assert!(status.detail.contains("Open the pull request"));
        assert!(!status.detail.contains("0610e17"));
    }

    #[test]
    fn current_conflict_wins_over_historical_resolution_and_review() {
        let mut task = card();
        task.pr_mergeable_state = Some("conflicting".into());
        task.ai_review_state = Some("stale".into());
        task.merge_queue_detail = Some(r#"{"state":"dequeued","head_sha":"0610e17"}"#.into());
        task.merge_blocking_state = Some(Box::new(MergeBlockingState {
            kind: "queue_rejected_conflict".into(),
            badge_label: "Conflict".into(),
            status_line: "Rejected".into(),
            tooltip: "Historical diagnostics 0610e17".into(),
            next_actor: Some("human".into()),
            next_step: None,
            popover_title: None,
        }));
        let actual = resolve(&task);
        assert_eq!(actual.summary, "Merge: conflict needs attention");
        assert_eq!(
            actual.detail,
            "The pull request could not merge because of a conflict. Resolve the conflict, then request the merge again."
        );
        assert!(!actual.detail.contains("0610e17"));
        assert!(!actual.detail.contains("cleared"));
        task.merge_queue_state = Some("resolving_conflicts".into());
        let resolving = resolve(&task);
        assert_eq!(resolving.summary, "Merge: resolving conflicts");
        assert!(!resolving.detail.contains("Resolve the conflict"));
    }

    #[test]
    fn missing_pr_and_completed_merge_win_over_stale_signals() {
        let mut task = card();
        task.pr_mergeable_state = Some("conflicting".into());
        task.merge_queue_state = Some("merged".into());
        assert_eq!(resolve(&task).tone, "good");
        task.pr_url = None;
        assert_eq!(resolve(&task).summary, "Merge: no pull request");
    }

    #[test]
    fn revision_and_review_states_explain_who_acts_next() {
        let mut task = card();
        task.has_in_progress_revision = true;
        task.ai_review_state = Some("reviewed_with_findings".into());
        assert_eq!(resolve(&task).summary, "Merge: updating the pull request");
        task.in_revision_blocked_only = true;
        assert_eq!(resolve(&task).summary, "Merge: changes need attention");
        task.has_in_progress_revision = false;
        assert_eq!(resolve(&task).summary, "Merge: review findings need attention");
        task.ai_review_state = None;
        task.review_required_state = Some("changes_requested".into());
        assert_eq!(resolve(&task).summary, "Merge: changes requested");
    }

    #[test]
    fn failed_checks_take_precedence_over_queue_waiting() {
        let mut task = card();
        task.merge_queue_state = Some("queued".into());
        task.ci_required_state = Some("fail".into());
        assert_eq!(resolve(&task).summary, "Merge: checks failed");
        task.ci_required_state = Some("success".into());
        assert_eq!(resolve(&task).summary, "Merge: in queue");
    }

    #[test]
    fn pending_review_uses_plain_language_without_exposing_commit_ids() {
        let mut task = card();
        task.merge_queue_state = Some("auto_merge_enabled".into());
        for state in ["reviewing", "review_queued", "stale", "not_reviewed"] {
            task.ai_review_state = Some(state.into());
            let result = resolve(&task);
            assert_eq!(result.summary, "Merge: waiting for AI review");
            assert!(!result.detail.contains("head"));
            assert!(!result.detail.contains("scheduled"));
        }
    }
}
