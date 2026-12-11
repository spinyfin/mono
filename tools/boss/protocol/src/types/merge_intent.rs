//! A person's standing request to merge a work item's PR.
//!
//! One merge request can outlive the merge attempt it started. The attempt
//! (a place in GitHub's merge queue, an armed auto-merge, a Trunk queue
//! entry) ends when CI fails in the queue or the PR conflicts with its base;
//! the request does not. The engine records it as a [`MergeIntent`] on the
//! work item so that, once an automatic fix has landed, it knows a merge was
//! already asked for and against which PR head, and can request the merge
//! again or say on the card why it will not.
//!
//! See `tools/boss/docs/merge-intent.md` for the lifecycle.

use serde::{Deserialize, Serialize};

/// The request stands: a merge attempt is in flight, or the engine is
/// fixing whatever ended the last one.
pub const MERGE_INTENT_ACTIVE: &str = "active";
/// The PR merged.
pub const MERGE_INTENT_MERGED: &str = "merged";
/// The work item finished without the PR merging (closed unmerged, deleted).
pub const MERGE_INTENT_CLOSED: &str = "closed";
/// The person who asked took the request back: they moved the card out of
/// review or bound it to a different PR.
pub const MERGE_INTENT_WITHDRAWN: &str = "withdrawn";
/// Something other than an automatic fix changed what was approved: a
/// reviewer requested changes, a non-remediation revision was created, the
/// item was parked, or it became blocked for a reason no automatic fix owns.
pub const MERGE_INTENT_INVALIDATED: &str = "invalidated";
/// The item is mergeable again but must be looked at first. `detail` says
/// what changed since the approved head.
pub const MERGE_INTENT_NEEDS_REVIEW: &str = "needs_review";
/// The merge attempt ended with the PR unchanged and nothing left to fix.
/// Asking again retries it.
pub const MERGE_INTENT_LAPSED: &str = "lapsed";
/// A newer merge request for the same item replaced this one.
pub const MERGE_INTENT_SUPERSEDED: &str = "superseded";

/// `reason` codes. Each names the ending category; `detail` carries the specific cause.
pub const MERGE_INTENT_REASON_MERGED: &str = "merged";
pub const MERGE_INTENT_REASON_TASK_FINISHED: &str = "task_finished";
pub const MERGE_INTENT_REASON_TASK_DELETED: &str = "task_deleted";
pub const MERGE_INTENT_REASON_MOVED_OUT_OF_REVIEW: &str = "moved_out_of_review";
pub const MERGE_INTENT_REASON_PR_REBOUND: &str = "pr_rebound";
pub const MERGE_INTENT_REASON_NEW_REQUEST: &str = "new_request";
pub const MERGE_INTENT_REASON_CHANGES_REQUESTED: &str = "changes_requested";
pub const MERGE_INTENT_REASON_NON_REMEDIATION_REVISION: &str = "non_remediation_revision";
pub const MERGE_INTENT_REASON_PARKED: &str = "parked";
pub const MERGE_INTENT_REASON_BLOCKED: &str = "blocked";
pub const MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE: &str = "removed_from_merge_queue";
/// Active-intent hold reason while an owner decision chore is open for `decided_head_sha`.
pub const MERGE_INTENT_REASON_AWAITING_OWNER_DECISION: &str = "awaiting_owner_decision";
/// The repo owner declined or dismissed a merge-review decision and left the PR in review.
pub const MERGE_INTENT_REASON_OWNER_DECLINED: &str = "owner_declined";
/// Conflict resolution was stopped manually while a standing merge request was active.
pub const MERGE_INTENT_REASON_RESOLUTION_STOPPED: &str = "resolution_stopped";
/// A merge-queue failed-checks departure will not run an automatic CI fix
/// (maintenance disabled, budget spent, suppressed, or episode already handled).
pub const MERGE_INTENT_REASON_CI_FIX_DECLINED: &str = "ci_fix_declined";
/// Legacy ending code retained only for decoding historical rows; new endings
/// either raise an owner question or record a specific reason above.
pub const MERGE_INTENT_REASON_NO_DECISION: &str = "no_decision";
/// Automatic CI repairs exhausted their attempt budget and required checks fail.
pub const MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED: &str = "ci_failure_exhausted";
/// A merge-queue failed-checks departure declined to mint a CI fix because the budget is spent.
pub const MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED: &str = "queue_ci_budget_exhausted";
/// Card sentence when PR-head required checks fail with the CI-fix budget spent.
///
/// The exact text of each `MERGE_INTENT_DETAIL_*` constant identifies
/// legacy rows written under `no_decision` before the structured
/// `ci_failure_exhausted` / `queue_ci_budget_exhausted` reasons existed.
/// Do not reword these strings: recognition of those rows is equality
/// against this text.
pub const MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED: &str = "Merge paused: the CI-fix budget is spent and required checks still fail. Review the failing checks before merging again.";
/// Card sentence when a local waiting-for-checks request hits failing checks at the attempt limit.
pub const MERGE_INTENT_DETAIL_WAITING_CI_BUDGET_EXHAUSTED: &str =
    "Merge paused: automatic CI repairs have reached their attempt limit. Fix the PR, then merge again.";
/// Card sentence when a failed-checks merge-queue dequeue declines to mint a CI fix because the budget is spent.
pub const MERGE_INTENT_DETAIL_QUEUE_CI_BUDGET_EXHAUSTED: &str = "Review before merging again: the CI-fix budget is spent, so the merge that failed checks will not be retried automatically.";
/// The PR head moved with no automatic fix to account for it.
pub const MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION: &str = "changed_outside_remediation";
/// The attempt ended, the PR is as approved, and nothing is being fixed.
pub const MERGE_INTENT_REASON_ATTEMPT_ENDED: &str = "attempt_ended";
/// The engine has re-requested the merge as often as it will for one
/// request, and it still has not completed.
pub const MERGE_INTENT_REASON_REMERGE_LIMIT: &str = "remerge_limit";
/// GitHub refused the merge the engine re-requested.
pub const MERGE_INTENT_REASON_REMERGE_REFUSED: &str = "remerge_refused";
/// GitHub could not be reached to re-request the merge, repeatedly. Unlike
/// a refusal, nothing was said about the PR.
pub const MERGE_INTENT_REASON_REMERGE_UNANSWERED: &str = "remerge_unanswered";

/// Validated compact explanation of a repair review; full text is detail-view only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeRepairReview {
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_concern: Option<String>,
    pub items: Vec<MergeRepairReviewItem>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeRepairReviewItem {
    pub file: String,
    pub description: String,
}

impl MergeRepairReview {
    pub fn fallback(detail: impl Into<String>) -> Self {
        let detail = sanitize_review_text(detail.into());
        Self {
            summary: "The conflict fix needs your review before merging.".into(),
            primary_concern: (!detail.trim().is_empty()).then(|| detail.clone()),
            items: Vec::new(),
            detail,
        }
    }

    /// Replace any rejected model output embedded in the explanation text with a plain explanation, so a card or detail window never shows it.
    pub fn sanitized(mut self) -> Self {
        self.detail = sanitize_review_text(self.detail);
        self.primary_concern = self.primary_concern.map(sanitize_review_text);
        self
    }

    /// Enforce the same compact contract when reading persisted results.
    pub fn is_valid(&self) -> bool {
        compact_review_text(&self.summary, 180)
            && !self.summary.contains([';', ':'])
            && summary_sentence_count(&self.summary) <= 1
            && self.items.iter().all(|item| item.validation_error().is_none())
    }
}

impl MergeRepairReviewItem {
    /// Field-specific feedback lets the reviewer fix a clause without losing evidence.
    pub fn validation_error(&self) -> Option<String> {
        if self.file.is_empty() || self.file.chars().count() > 512 || self.file.contains(['\n', '\r', '`']) {
            return Some("Use a bare repository path of at most 512 characters for each difference.".into());
        }
        if !compact_review_text(&self.description, 140) {
            return Some(format!(
                "Difference for {} must be a non-empty single line of at most 140 characters (received {}), without before/after patch jargon. Shorten the clause, retaining the specific behavior change.",
                self.file,
                self.description.chars().count()
            ));
        }
        None
    }
}

fn sanitize_review_text(text: String) -> String {
    if text.contains("Unvalidated model reply:")
        || text.contains("Unvalidated model output:")
        || text.trim_start().starts_with('{')
    {
        "Automatic review could not produce a usable result. Merging is paused because the changes have not been verified. Compare the latest changes with the approved changes, then accept them and request the merge or request a revision.".into()
    } else {
        text
    }
}

fn summary_sentence_count(text: &str) -> usize {
    let mut quoted = false;
    let mut ends = 0;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '`' {
            quoted = !quoted;
        }
        if !quoted && matches!(ch, '.' | '!' | '?') && chars.peek().is_some_and(|next| next.is_whitespace()) {
            ends += 1;
        }
    }
    ends + usize::from(!text.trim().is_empty())
}

fn compact_review_text(text: &str, limit: usize) -> bool {
    let lower = text.to_ascii_lowercase();
    !text.trim().is_empty()
        && text.chars().count() <= limit
        && !text.contains(['\n', '\r'])
        && !["before patch", "after patch", "before/after patch"]
            .iter()
            .any(|s| lower.contains(s))
}

/// The standing merge request on a work item, as shown on its card.
///
/// `Task::merge_intent` carries the item's most recent intent while it still
/// says something about the card: an active one, or one that ended in
/// `needs_review`, `lapsed` or `invalidated` on a card that is still in
/// review on the same PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeIntent {
    pub id: String,
    pub work_item_id: String,
    pub pr_url: String,
    /// One of the `MERGE_INTENT_*` status constants.
    pub status: String,
    /// The PR head the merge was requested for. `None` when the head could
    /// not be read at request time, in which case nothing can later be shown
    /// to be unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_head_sha: Option<String>,
    /// The PR head the engine compared against `approved_head_sha` when it
    /// last decided what to do with this intent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_head_sha: Option<String>,
    /// One of the `MERGE_INTENT_REASON_*` codes once the intent has ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// One plain sentence for the card: why the intent ended and what to do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// When this ended finding applies to a PR head older than the current
    /// one, the SHA it was decided against. The engine sets this on the
    /// card snapshot; clients render it rather than inferring staleness
    /// from `decided_head_sha` or from detail length. `None` while the
    /// request is active, when the heads match, or when either head is
    /// missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_head_sha: Option<String>,
    /// Merges the engine has re-requested under this intent without a new
    /// request from a person.
    #[serde(default)]
    #[builder(default)]
    pub automatic_merges: i64,
    /// When the merge was requested (epoch seconds, as text).
    pub requested_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
}

impl MergeIntent {
    /// `true` while the request still stands.
    pub fn is_active(&self) -> bool {
        self.status == MERGE_INTENT_ACTIVE
    }

    /// Ended because PR-head required checks failed with the CI-fix budget spent
    /// (including legacy rows recorded under `no_decision` before
    /// [`MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED`]).
    pub fn is_branch_ci_budget_exhausted(&self) -> bool {
        !self.is_active()
            && (self.reason.as_deref() == Some(MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED)
                || (self.reason.as_deref() == Some(MERGE_INTENT_REASON_NO_DECISION)
                    && matches!(
                        self.detail.as_deref(),
                        Some(MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED | MERGE_INTENT_DETAIL_WAITING_CI_BUDGET_EXHAUSTED)
                    )))
    }

    /// Ended because a merge-queue failed-checks departure declined to mint a CI fix
    /// after the CI-fix budget was spent (including legacy rows recorded under
    /// `no_decision` before [`MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED`]).
    pub fn is_queue_ci_budget_exhausted(&self) -> bool {
        !self.is_active()
            && (self.reason.as_deref() == Some(MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED)
                || (self.reason.as_deref() == Some(MERGE_INTENT_REASON_NO_DECISION)
                    && self.detail.as_deref() == Some(MERGE_INTENT_DETAIL_QUEUE_CI_BUDGET_EXHAUSTED)))
    }

    /// Ended for any CI-fix-budget-exhausted reason (PR-head or merge-queue).
    pub fn is_ci_budget_exhausted(&self) -> bool {
        self.is_branch_ci_budget_exhausted() || self.is_queue_ci_budget_exhausted()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nulls_from_the_card_view_read_as_absent_fields() {
        // The engine builds this JSON in SQL, where an unset column is an
        // explicit `null` rather than a missing key.
        let intent: MergeIntent = serde_json::from_str(
            r#"{"id":"mi_1","work_item_id":"task_1","pr_url":"https://github.com/o/r/pull/1",
                "status":"active","approved_head_sha":null,"decided_head_sha":null,"reason":null,
                "detail":null,"automatic_merges":0,"requested_at":"100","ended_at":null}"#,
        )
        .unwrap();
        assert!(intent.is_active());
        assert_eq!(intent.approved_head_sha, None);
        assert_eq!(intent.ended_at, None);
        let wire = serde_json::to_string(&intent).unwrap();
        assert!(!wire.contains("null"), "unset fields stay off the wire: {wire}");
    }

    /// The macOS client reads these keys by name (`WorkMergeIntent.parse`).
    #[test]
    fn the_wire_keys_the_app_reads_are_pinned() {
        let intent = MergeIntent::builder()
            .id("mi_1")
            .work_item_id("task_1")
            .pr_url("https://github.com/o/r/pull/1")
            .status(MERGE_INTENT_NEEDS_REVIEW)
            .approved_head_sha("aaa")
            .decided_head_sha("bbb")
            .reason(MERGE_INTENT_REASON_NO_DECISION)
            .detail("The PR changed.")
            .stale_head_sha("bbb")
            .automatic_merges(1)
            .requested_at("100")
            .ended_at("200")
            .build();
        let wire = serde_json::to_value(&intent).unwrap();
        for (key, value) in [
            ("status", serde_json::json!("needs_review")),
            ("approved_head_sha", serde_json::json!("aaa")),
            ("decided_head_sha", serde_json::json!("bbb")),
            ("reason", serde_json::json!("no_decision")),
            ("detail", serde_json::json!("The PR changed.")),
            ("stale_head_sha", serde_json::json!("bbb")),
            ("automatic_merges", serde_json::json!(1)),
        ] {
            assert_eq!(wire[key], value, "{key}");
        }
        let current_head = MergeIntent::builder()
            .id("mi_1")
            .work_item_id("task_1")
            .pr_url("https://github.com/o/r/pull/1")
            .status(MERGE_INTENT_NEEDS_REVIEW)
            .requested_at("100")
            .build();
        let current_wire = serde_json::to_string(&current_head).unwrap();
        assert!(
            !current_wire.contains("stale_head_sha"),
            "unset stale_head_sha stays off the wire: {current_wire}"
        );
    }

    #[test]
    fn ci_budget_exhausted_predicates_match_structured_and_legacy_rows() {
        let base = |status: &str, reason: &str, detail: &str| {
            MergeIntent::builder()
                .id("mi_1")
                .work_item_id("task_1")
                .pr_url("https://github.com/o/r/pull/1")
                .status(status)
                .reason(reason)
                .detail(detail)
                .requested_at("100")
                .build()
        };

        let structured = base(
            MERGE_INTENT_NEEDS_REVIEW,
            MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED,
            MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED,
        );
        assert!(structured.is_branch_ci_budget_exhausted());
        assert!(!structured.is_queue_ci_budget_exhausted());
        assert!(structured.is_ci_budget_exhausted());

        let legacy_branch = base(
            MERGE_INTENT_NEEDS_REVIEW,
            MERGE_INTENT_REASON_NO_DECISION,
            MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED,
        );
        assert!(legacy_branch.is_branch_ci_budget_exhausted());
        assert!(legacy_branch.is_ci_budget_exhausted());

        let legacy_waiting = base(
            MERGE_INTENT_NEEDS_REVIEW,
            MERGE_INTENT_REASON_NO_DECISION,
            MERGE_INTENT_DETAIL_WAITING_CI_BUDGET_EXHAUSTED,
        );
        assert!(legacy_waiting.is_branch_ci_budget_exhausted());
        assert!(legacy_waiting.is_ci_budget_exhausted());

        let structured_queue = base(
            MERGE_INTENT_NEEDS_REVIEW,
            MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED,
            MERGE_INTENT_DETAIL_QUEUE_CI_BUDGET_EXHAUSTED,
        );
        assert!(!structured_queue.is_branch_ci_budget_exhausted());
        assert!(structured_queue.is_queue_ci_budget_exhausted());
        assert!(structured_queue.is_ci_budget_exhausted());

        let legacy_queue = base(
            MERGE_INTENT_NEEDS_REVIEW,
            MERGE_INTENT_REASON_NO_DECISION,
            MERGE_INTENT_DETAIL_QUEUE_CI_BUDGET_EXHAUSTED,
        );
        assert!(!legacy_queue.is_branch_ci_budget_exhausted());
        assert!(legacy_queue.is_queue_ci_budget_exhausted());
        assert!(legacy_queue.is_ci_budget_exhausted());

        let reworded_queue_detail = base(
            MERGE_INTENT_NEEDS_REVIEW,
            MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED,
            "the CI-fix budget is spent (reworded)",
        );
        assert!(
            reworded_queue_detail.is_queue_ci_budget_exhausted(),
            "structured reason must not depend on the card sentence"
        );

        let semantic_review = base(
            MERGE_INTENT_NEEDS_REVIEW,
            MERGE_INTENT_REASON_NO_DECISION,
            "Review before merging: src/lib.rs changes public behavior.",
        );
        assert!(!semantic_review.is_ci_budget_exhausted());
    }
}
