//! Visible reasons for Review grouping, derived from the same facts as placement.

use boss_blocked_pr_diagnosis::Category;
use boss_protocol::{MERGE_INTENT_NEEDS_REVIEW, Task, TaskStatus};

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn merge_blocking_reason(task: &Task) -> Option<String> {
    let state = task
        .merge_blocking_state
        .as_ref()
        .filter(|state| state.blocks_review_progress())?;
    let reason = nonempty(Some(&state.status_line))?;
    let action = nonempty(state.next_step.as_deref()).unwrap_or("Resolve the queue rejection, then merge again.");
    Some(format!("{reason} — {action}"))
}

fn stored_diagnosis_reason(task: &Task) -> Option<&str> {
    task.review_blocked_category.as_deref()?;
    nonempty(task.review_blocked_reason.as_deref())
}

/// Extract a compact `(a/b)` budget/attempt ratio from a stored diagnosis
/// sentence (matches `(1/3)`, `(attempt 1/3)`, `(attempts 0/3)`).
fn extract_progress_ratio(reason: &str) -> Option<String> {
    let bytes = reason.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'('
            && let Some(close_rel) = reason[i + 1..].find(')')
        {
            let inner = &reason[i + 1..i + 1 + close_rel];
            let token = inner.split_whitespace().last().unwrap_or("");
            if let Some((a, b)) = token.split_once('/')
                && !a.is_empty()
                && !b.is_empty()
                && a.bytes().all(|c| c.is_ascii_digit())
                && b.bytes().all(|c| c.is_ascii_digit())
            {
                return Some(format!("({a}/{b})"));
            }
        }
        i += 1;
    }
    None
}

fn truncate_summary(raw: &str) -> String {
    let summary = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = summary.chars();
    let line: String = chars.by_ref().take(100).collect();
    if chars.next().is_some() {
        format!("{line}…")
    } else {
        line
    }
}

fn with_ratio(prefix: &str, ratio: Option<&str>, suffix: &str) -> String {
    match ratio {
        Some(r) if suffix.is_empty() => format!("{prefix} {r}"),
        Some(r) => format!("{prefix} {r}{suffix}"),
        None if suffix.is_empty() => prefix.to_owned(),
        None => format!("{prefix}{suffix}"),
    }
}

fn stored_diagnosis_summary(category: Category, stored_reason: Option<&str>, task: &Task) -> String {
    let ratio = stored_reason.and_then(extract_progress_ratio);
    let ratio = ratio.as_deref();
    match category {
        Category::CiTransientRetrying => with_ratio("CI retrying", ratio, ""),
        Category::CiTransientExhausted => match ratio {
            Some(r) => format!("CI retry exhausted {r}: action needed"),
            None => "CI retry failed: action needed".to_owned(),
        },
        Category::CiFixExhausted => with_ratio("CI failing: repair budget exhausted", ratio, ""),
        Category::CiFixRevisionLive => with_ratio("CI failing: repair running", ratio, ""),
        Category::CiFixRevisionDead => match ratio {
            Some(r) => format!("CI fix revision stopped {r}"),
            None => "CI fix revision stopped: action needed".to_owned(),
        },
        Category::CiFixRevisionBlocked => "CI fix revision blocked: action needed".to_owned(),
        Category::CiFailingNoRemediation => with_ratio("CI failing: action needed", ratio, ""),
        Category::MergeConflictResolving => "Merge conflict: repair running".to_owned(),
        Category::MergeConflictRevisionDead => match ratio {
            Some(r) => format!("Conflict fix revision stopped {r}"),
            None => "Conflict fix revision stopped: action needed".to_owned(),
        },
        Category::MergeConflictNoRemediation => "Merge conflict: action needed".to_owned(),
        Category::ReviewFeedback => "Reviewer requested changes".to_owned(),
        Category::RevisionBlocked => "Revision blocked: action needed".to_owned(),
        Category::RevisionDead => match ratio {
            Some(r) => format!("Revision stopped {r}"),
            None => "Revision stopped: action needed".to_owned(),
        },
        Category::DispatchStalled => "Revision dispatch stalled".to_owned(),
        Category::RevisionHalted => "Revision halted: action needed".to_owned(),
        Category::ReviewUnreviewedAfterReap => "AI review stalled: action needed".to_owned(),
        Category::ReviewReadmissionPending => "AI review: re-admission pending".to_owned(),
        Category::ReviewAwaitingApproval => "Awaiting human approval".to_owned(),
        Category::ReviewFindingsUnaddressed => "Review findings unaddressed: action needed".to_owned(),
        Category::ReviewGaveUp => "AI review stopped: action needed".to_owned(),
        Category::ReviewNotAdmitted => "AI review: awaiting admission".to_owned(),
        Category::ReviewerStalled => "AI reviewer dispatch stalled".to_owned(),
        Category::BlockedOther => {
            let raw = task
                .blocked_status_summary
                .as_ref()
                .map(|summary| summary.summary.as_str())
                .or(stored_reason)
                .unwrap_or("Blocked: reason unknown");
            truncate_summary(raw)
        }
    }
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
        let action = if task.has_in_progress_ci_fix_revision {
            "CI repair running; waiting for passing checks"
        } else if exhausted {
            "CI-fix budget used; grant another attempt or fix"
        } else {
            "retry or fix the failing checks"
        };
        reasons.push(format!("{subject} — {action}"));
    }
    if let Some(reason) = merge_blocking_reason(task) {
        reasons.push(reason);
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
    if let Some(diagnosis) = stored_diagnosis_reason(task) {
        let mut parts = Vec::new();
        if let Some(action) = owner_action(task) {
            parts.push(action);
        }
        if let Some(merge_block) = merge_blocking_reason(task) {
            parts.push(merge_block);
        }
        parts.push(diagnosis.to_owned());
        return Some(parts.join("\n"));
    }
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
    let stored_category = task.review_blocked_category.as_deref().and_then(Category::from_key);
    if stored_category.is_none()
        && (task.has_in_progress_ci_fix_revision || (task.has_in_progress_revision && !task.in_revision_blocked_only))
    {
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
    if let Some(category) = stored_category {
        return stored_diagnosis_summary(category, task.review_blocked_reason.as_deref(), task);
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
            return truncate_summary(summary);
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
