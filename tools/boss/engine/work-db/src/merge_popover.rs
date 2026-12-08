//! One current merge outcome, rather than a concatenation of historical facts.
use boss_protocol::{MergePopoverStatus, Task, TaskRuntime};
use std::collections::HashMap;

pub(crate) fn attach(tasks: &mut [Task], chores: &mut [Task], runtimes: &HashMap<&str, &TaskRuntime>) {
    for card in tasks.iter_mut().chain(chores.iter_mut()) {
        let hold = runtimes.get(card.id.as_str()).copied();
        card.merge_popover_status = ((card.pr_url.is_some() || card.revision_parent_pr_url.is_some())
            && !card.status.is_terminal())
        .then(|| resolve(card, hold));
    }
}

pub(crate) fn resolve(task: &Task, review_hold: Option<&TaskRuntime>) -> MergePopoverStatus {
    let status = |summary: &str, detail: &str, tone: &str| MergePopoverStatus {
        summary: summary.into(),
        detail: detail.into(),
        tone: tone.into(),
    };
    if task.pr_url.is_none() && task.revision_parent_pr_url.is_some() {
        return status(
            "Merge: see parent card",
            "This revision updates the parent pull request. Open the parent card for its current merge status.",
            "neutral",
        );
    }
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
    let field = |name: &str| queue_detail.as_ref().and_then(|d| d[name].as_str());
    if field("source") == Some("conflict_resolution")
        && field("status_label") == Some("Merged on GitHub before auto-merge could be turned off")
    {
        return status(
            "Merge: merged before pause",
            "The pull request merged before Boss could turn off automatic merging. No further merge action is needed.",
            "good",
        );
    }
    if field("rearm_error").is_some() {
        return status(
            "Merge: could not resume merging",
            "Boss could not turn automatic merging back on after the earlier request stopped. Check the pull request, then request the merge again.",
            "attention",
        );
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
    if !task.has_in_progress_revision && task.merge_intent.as_ref().is_some_and(|i| i.status == "needs_review") {
        let cause = task
            .merge_intent
            .as_ref()
            .and_then(|i| i.detail.as_deref())
            .or_else(|| blocking.map(|b| b.status_line.as_str()))
            .unwrap_or("The latest changes need review.");
        return status(
            "Merge: review needed",
            &with_action(cause, "Review these changes, then request the merge again."),
            "attention",
        );
    }
    if matches!(field("source"), Some("conflict_resolution" | "ci_merge_rebase"))
        && field("paused_label").is_some()
        && !task.has_in_progress_revision
    {
        let detail = if field("source") == Some("ci_merge_rebase") {
            "Boss updated the branch, but required checks still failed. Review the failing checks, then request the merge again.".to_owned()
        } else {
            with_action(
                field("paused_label").unwrap_or("Automatic conflict resolution stopped."),
                "Review the conflict resolution on the card, then request the merge again.",
            )
        };
        return status("Merge: paused", &detail, "attention");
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
    let requested = task.merge_intent.as_ref().is_some_and(|i| i.is_active())
        || matches!(queue, Some("queued" | "auto_merge_enabled"));
    if task.ci_required_state.as_deref() == Some("fail") {
        let auto_retry = task.ci_failure_classifications.iter().enumerate().any(|(index, c)| {
            c.is_auto_retry()
                && !task.ci_failure_classifications[..index]
                    .iter()
                    .any(|newer| newer.check_name == c.check_name)
        });
        if auto_retry {
            return status(
                "Merge: retrying checks",
                "Boss is retrying failed checks automatically. Wait for the retry to finish before taking further action.",
                "progress",
            );
        }
        if field("source") == Some("ci_repair") {
            return status(
                "Merge: repairing checks",
                "Boss is arranging an automatic repair for the failed checks. You do not need to request the merge again.",
                "progress",
            );
        }
        return status(
            "Merge: checks failed",
            if requested {
                "Required checks failed. Open the pull request to inspect the failures. The merge request remains active."
            } else {
                "Required checks failed. Open the pull request to inspect the failures before requesting the merge again."
            },
            "attention",
        );
    }
    if field("source") == Some("ci_repair") && field("paused_label").is_some() {
        return status(
            "Merge: repairing checks",
            "Boss is arranging an automatic repair for the failed checks. You do not need to request the merge again.",
            "progress",
        );
    }
    // A same-head queue eviction is historical once checks recover. An active
    // request continues through current checks and review without another click.
    let blocking = blocking.filter(|b| {
        b.kind != "queue_rejected_ci" || !matches!(task.ci_required_state.as_deref(), Some("success" | "in_progress"))
    });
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
    if (requested || kind == Some("merge_paused"))
        && !task.ai_reviewing
        && matches!(
            task.ai_review_state.as_deref(),
            Some("review_queued" | "stale" | "not_reviewed") | None
        )
        && let Some(runtime) = review_hold
        && let Some(reason) = runtime.dispatch_wait_reason.as_deref()
        && !matches!(
            reason,
            "review_batch"
                | "review_complete"
                | "awaiting_merge"
                | "conflict_deferred"
                | "human_review"
                | "revision_pending"
                | "unclassified"
        )
        && let Some(hold) = runtime.dispatch_wait_label.as_deref().filter(|s| !s.trim().is_empty())
    {
        let action = match reason {
            "dispatch_paused" => "Resume dispatch to let the review start.",
            "driver_quota" => "Wait for provider quota to become available, or select a provider with available quota.",
            _ => "Address this hold or wait for it to clear so the review can start.",
        };
        return status(
            "Merge: AI review has not started",
            &format!("AI review is waiting: {hold}. {action}"),
            "attention",
        );
    }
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
        let action = blocking
            .next_step
            .as_deref()
            .unwrap_or("Open the pull request to check its merge requirements, then request the merge again.");
        return status(
            "Merge: needs attention",
            &with_action(&blocking.status_line, action),
            "attention",
        );
    }
    if task.merge_intent.as_ref().is_some_and(|i| !i.is_active()) {
        return status(
            "Merge: request ended",
            &with_action(
                task.merge_intent
                    .as_ref()
                    .and_then(|i| i.detail.as_deref())
                    .unwrap_or("The previous merge request is no longer active."),
                "Check the pull request and request the merge again when ready.",
            ),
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

// Keep the full finding, while dropping presentation prefixes and commit
// comparisons added by the merge gate for older clients.
fn with_action(cause: &str, action: &str) -> String {
    let mut cause = cause.trim();
    if cause.starts_with("For older head ")
        && let Some((_, rest)) = cause.split_once(':')
    {
        cause = rest.trim();
    }
    if (cause.starts_with("Review before merging") || cause.starts_with("Merge paused:"))
        && let Some((_, rest)) = cause.split_once(':')
    {
        cause = rest.trim();
    }
    let action = action.strip_prefix("Your action: ").unwrap_or(action);
    format!("{cause}\n{action}")
}

#[cfg(test)]
#[path = "merge_popover_tests.rs"]
mod tests;
