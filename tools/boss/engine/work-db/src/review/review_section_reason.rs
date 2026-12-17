//! Visible reasons for Review grouping, derived from the same facts as placement.

use boss_protocol::{MERGE_INTENT_NEEDS_REVIEW, Task, TaskStatus};

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

pub(crate) fn owner_action(task: &Task) -> Option<String> {
    if let Some(question) = &task.operator_question {
        return Some(format!("Answer to continue: {}", question.text));
    }
    let intent = task.merge_intent.as_ref()?;
    if intent.status != MERGE_INTENT_NEEDS_REVIEW {
        return None;
    }
    Some(
        nonempty(intent.detail.as_deref())
            .unwrap_or("Review the change before merging")
            .to_owned(),
    )
}

/// A reason is evidence of a block; a bare status or unknown code is not.
pub(crate) fn blocking_reason(task: &Task, ci_budget: Option<i64>) -> Option<String> {
    let mut reasons = Vec::new();
    if task.ci_required_state.as_deref() == Some("fail") {
        let checks = task
            .ci_required_detail
            .as_deref()
            .and_then(|detail| serde_json::from_str::<Vec<serde_json::Value>>(detail).ok())
            .unwrap_or_default();
        let names: Vec<&str> = checks
            .iter()
            .filter(|check| {
                check["conclusion"]
                    .as_str()
                    .is_some_and(boss_github::is_failure_conclusion)
            })
            .filter_map(|check| nonempty(check["name"].as_str()))
            .collect();
        let subject = if names.is_empty() {
            "Required CI failing".to_owned()
        } else {
            format!("CI failing on {}", names.join(", "))
        };
        let exhausted = task.blocked_reason.as_deref() == Some("ci_failure_exhausted")
            || task
                .merge_intent
                .as_ref()
                .is_some_and(|intent| intent.is_ci_budget_exhausted())
            || ci_budget.is_some_and(|budget| task.ci_attempts_used >= budget);
        let action = if crate::merge_blocking::engine_repairs_checks(task) {
            "Boss is repairing them; nothing for you to do"
        } else if crate::merge_blocking::engine_resolves_conflict_first(task) {
            "Boss is resolving a merge conflict first; nothing for you to do"
        } else if task.has_in_progress_ci_fix_revision {
            "CI repair running; waiting for passing checks"
        } else if exhausted {
            "CI-fix budget used; grant another attempt or fix"
        } else {
            "retry or fix the failing checks"
        };
        reasons.push(format!("{subject} — {action}"));
    }
    if let Some(state) = task
        .merge_blocking_state
        .as_ref()
        .filter(|state| state.blocks_review_progress())
        && let Some(reason) = nonempty(Some(&state.status_line))
    {
        let action = nonempty(state.next_step.as_deref()).unwrap_or("Resolve the queue rejection, then merge again.");
        reasons.push(format!("{reason} — {action}"));
    }
    if task.has_in_progress_revision && task.in_revision_blocked_only {
        let summary = task
            .in_progress_revision_status
            .as_ref()
            .filter(|summary| !summary.reason_unknown)
            .and_then(|summary| nonempty(Some(&summary.summary)));
        reasons.push(format!(
            "{} — unblock the revision to continue",
            summary.unwrap_or("All open revisions are blocked")
        ));
    }
    if task.status == TaskStatus::Blocked || task.blocked_reason.is_some() {
        // The status projection enriches dependency and worker failures with
        // concrete titles and details. Never turn its unknown sentinel into a block.
        let summary = task
            .blocked_status_summary
            .as_ref()
            .filter(|summary| !summary.reason_unknown)
            .and_then(|summary| nonempty(Some(&summary.summary)));
        if task.blocked_reason.as_deref() == Some("merge_conflict") {
            reasons.push(merge_conflict_review_reason(task, summary));
        } else {
            let reason = match task.blocked_reason.as_deref() {
                Some("ci_failure" | "ci_failure_exhausted") if !reasons.is_empty() => None,
                Some("ci_failure")
                    if crate::merge_blocking::engine_repairs_checks(task)
                        || crate::merge_blocking::engine_resolves_conflict_first(task) =>
                {
                    Some("CI failure — Boss is handling it; nothing for you to do")
                }
                Some("ci_failure") => Some("CI failure — retry or fix the failing checks"),
                Some("ci_failure_exhausted") => {
                    Some("CI-fix budget used — grant another attempt or fix the failing checks")
                }
                Some("review_feedback") => {
                    Some("Reviewer requested changes — address the feedback, then request review")
                }
                Some("dependency") => Some("Waiting on dependency — complete the prerequisite to continue"),
                _ => None,
            };
            if let Some(reason) = reason {
                reasons.push(summary.map_or_else(|| reason.to_owned(), |summary| format!("{summary} — {reason}")));
            } else if reasons.is_empty()
                && let Some(summary) = summary.or_else(|| nonempty(task.blocked_detail.as_deref()))
            {
                reasons.push(format!("{summary} — resolve this block, then resume"));
            }
        }
    }
    (!reasons.is_empty()).then(|| reasons.join("\n"))
}

fn merge_conflict_review_reason(task: &Task, summary: Option<&str>) -> String {
    match crate::status_reason::merge_conflict_attempt_copy(task) {
        crate::status_reason::MergeConflictAttemptCopy::Resolving => "Boss is resolving a merge conflict".to_owned(),
        crate::status_reason::MergeConflictAttemptCopy::Failed => summary.map_or_else(
            || "Merge conflict — request merge to retry the conflict fix".to_owned(),
            |summary| format!("{summary} — request merge to retry the conflict fix"),
        ),
        crate::status_reason::MergeConflictAttemptCopy::Neutral => summary.map_or_else(
            || "Merge conflict — request merge so Boss can resolve the conflict".to_owned(),
            |summary| format!("{summary} — request merge so Boss can resolve the conflict"),
        ),
    }
}

pub(crate) fn card_reason(task: &Task, ci_budget: Option<i64>) -> Option<String> {
    match (owner_action(task), blocking_reason(task, ci_budget)) {
        (Some(action), Some(block)) => Some(format!("{action}\n{block}")),
        (action, block) => action.or(block),
    }
}

/// Card copy uses categories, structured file counts, or bounded status labels.
/// Keep card_reason intact for the details surface and for section classification.
pub(crate) fn card_summary(task: &Task) -> String {
    if task.operator_question.is_some() {
        return "Answer needed to continue".into();
    }
    if crate::merge_blocking::engine_repairs_checks(task) {
        return "CI failing: repair running".into();
    }
    if crate::merge_blocking::engine_resolves_conflict_first(task) {
        return "Resolving merge conflict".into();
    }
    if task.has_in_progress_ci_fix_revision || (task.has_in_progress_revision && !task.in_revision_blocked_only) {
        return match task.blocked_reason.as_deref() {
            Some("merge_conflict") => "Merge conflict: repair running",
            Some("ci_failure" | "ci_failure_exhausted") => "CI failing: repair running",
            _ if task.has_in_progress_ci_fix_revision || task.ci_required_state.as_deref() == Some("fail") => {
                "CI failing: repair running"
            }
            _ if task
                .merge_blocking_state
                .as_ref()
                .is_some_and(|state| state.blocks_review_progress()) =>
            {
                "Merge blocked: repair running"
            }
            _ => "Revision running",
        }
        .into();
    }
    if let Some(intent) = task
        .merge_intent
        .as_ref()
        .filter(|intent| intent.status == MERGE_INTENT_NEEDS_REVIEW)
    {
        if intent.is_ci_budget_exhausted() {
            return "CI failing: repair budget exhausted".into();
        }
        let fallback;
        let review = task
            .merge_popover_status
            .as_ref()
            .and_then(|status| status.repair_review.as_ref());
        let review = match review {
            Some(review) => Some(review),
            None => {
                fallback = crate::merge_popover::resolve_ended_intent(task, intent, None, "attention");
                fallback.repair_review.as_ref()
            }
        };
        if let Some(review) = review {
            let count = review
                .items
                .iter()
                .map(|item| &item.file)
                .collect::<std::collections::HashSet<_>>()
                .len();
            if count > 0 {
                return format!(
                    "Review before merging: check changes in {count} {}",
                    if count == 1 { "file" } else { "files" }
                );
            }
        }
        return "Review before merging: changes need your review".into();
    }
    if task.ci_required_state.as_deref() == Some("fail") {
        return "CI failing: action needed".into();
    }
    if task
        .merge_blocking_state
        .as_ref()
        .is_some_and(|state| state.blocks_review_progress())
    {
        return "Merge blocked: action needed".into();
    }
    if task.has_in_progress_revision && task.in_revision_blocked_only {
        return "Revision blocked: action needed".into();
    }
    match task.blocked_reason.as_deref() {
        Some("merge_conflict") => "Merge conflict: action needed",
        Some("review_feedback") => "Reviewer requested changes",
        Some("dependency") => "Waiting on prerequisites",
        Some("ci_failure" | "ci_failure_exhausted") => "CI failing: action needed",
        _ => {
            let summary = task
                .blocked_status_summary
                .as_ref()
                .map(|summary| summary.summary.as_str())
                .unwrap_or("Blocked: reason unknown");
            // Custom labels may be arbitrary prose. Bound the card while the
            // status summary and detail remain available in the popover.
            let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut chars = summary.chars();
            let line: String = chars.by_ref().take(100).collect();
            return if chars.next().is_some() {
                format!("{line}…")
            } else {
                line
            };
        }
    }
    .into()
}

/// One budget read for the affected products; never query once per card.
pub(crate) fn product_ci_budgets(
    conn: &crate::Connection,
    tasks: &[Task],
    chores: &[Task],
) -> crate::Result<std::collections::HashMap<String, i64>> {
    let ids: std::collections::HashSet<&str> = tasks
        .iter()
        .chain(chores)
        .filter(|task| task.ci_required_state.as_deref() == Some("fail"))
        .map(|task| task.product_id.as_str())
        .collect();
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let mut statement = conn.prepare(
        "SELECT id, COALESCE(ci_attempt_budget, ?2) FROM products WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = statement.query_map(
        rusqlite::params![serde_json::to_string(&ids)?, crate::blocking::CI_BUDGET_DEFAULT],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
