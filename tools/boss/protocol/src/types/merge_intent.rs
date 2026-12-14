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
/// Active-intent hold reason while the normal AI reviewer pair reviews the delta
/// introduced by an automatic repair (or while its findings revision runs).
pub const MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW: &str = "awaiting_delta_review";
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
/// Active-intent reason while a human's merge request is held for an automatic
/// PR review-finding revision pending post-fix significance review.
pub const MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX: &str = "waiting_for_review_fix";
/// Card detail prefix recorded when a held human merge request continues
/// automatically after a minor review-finding fix.
pub const MERGE_INTENT_CONTINUED_REVIEW_FIX_PREFIX: &str = "Merge continued: the review fix was minor — ";
/// The attempt ended, the PR is as approved, and nothing is being fixed.
pub const MERGE_INTENT_REASON_ATTEMPT_ENDED: &str = "attempt_ended";
/// The engine has re-requested the merge as often as it will for one
/// request, and it still has not completed.
pub const MERGE_INTENT_REASON_REMERGE_LIMIT: &str = "remerge_limit";
/// GitHub remained rate-limited or unavailable through the bounded retry window.
pub const MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED: &str = "github_retry_exhausted";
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

pub const GENERIC_CONFLICT_REVIEW_SUMMARY: &str = "The conflict fix needs your review before merging.";
pub const GENERIC_LATEST_REVIEW_SUMMARY: &str = "The latest changes need your review before merging.";
pub const MISSING_REVIEW_DETAIL_SUMMARY: &str = "Automatic merge review paused without recorded file details.";
pub const MISSING_REVIEW_DETAIL_CONCERN: &str = "Automatic merge review paused this pull request before per-file difference details were recorded, so no file list is available for this earlier result.";
const UNUSABLE_REVIEW_SUMMARY: &str = "Automatic review could not produce a usable result.";
const UNUSABLE_REVIEW_CONCERN: &str =
    "Automatic review could not produce a usable result. Merging is paused because the changes have not been verified.";
pub const HOLD_REVIEW_ITEM_DESCRIPTION: &str =
    "Changed since approval; compare the conflict fix with the approved behavior";

/// Repository paths that a repair review may name in a per-file difference.
pub fn is_valid_review_file(path: &str) -> bool {
    !path.is_empty() && path.chars().count() <= 512 && !path.contains(['\n', '\r', '`'])
}

impl MergeRepairReview {
    pub fn fallback(detail: impl Into<String>) -> Self {
        let raw = detail.into();
        let trimmed = raw.trim();
        if contains_raw_model_marker(trimmed) {
            return recover_from_unvalidated_legacy(trimmed);
        }
        if let Some(parsed) = parse_legacy_formatted_explanation(trimmed) {
            return parsed;
        }
        let (reason, files) = extract_trailing_file_list(trimmed);
        if !files.is_empty() && !reason.is_empty() {
            return hold_from_reason_and_files(reason, files);
        }
        if is_generic_review_placeholder(trimmed) {
            return Self::missing_detail();
        }
        Self {
            summary: GENERIC_CONFLICT_REVIEW_SUMMARY.into(),
            primary_concern: Some(trimmed.to_owned()),
            items: Vec::new(),
            detail: trimmed.to_owned(),
        }
    }

    pub fn missing_detail() -> Self {
        Self {
            summary: MISSING_REVIEW_DETAIL_SUMMARY.into(),
            primary_concern: Some(MISSING_REVIEW_DETAIL_CONCERN.into()),
            items: Vec::new(),
            detail: format!(
                "{MISSING_REVIEW_DETAIL_CONCERN} Compare the conflict-fix commits on the pull request with the approved changes, then accept the fix and request the merge or request a revision."
            ),
        }
    }

    pub fn missing_detail_with_conflict_files(files: &[String]) -> Self {
        Self::missing_detail_with_conflict_files_and_concern(files, None)
    }

    /// Enrich a missing-detail review with conflicted files, preserving a
    /// specific concern recovered from an older sectioned review when present.
    pub fn missing_detail_with_conflict_files_and_concern(files: &[String], recovered_concern: Option<&str>) -> Self {
        let conflict_note = "These files had merge conflicts during the automatic repair.";
        let generic_concern =
            format!("Automatic merge review paused before per-file review notes were recorded. {conflict_note}");
        let specific_concern = recovered_concern
            .map(str::trim)
            .filter(|concern| !concern.is_empty() && *concern != MISSING_REVIEW_DETAIL_CONCERN);
        let detail = match specific_concern {
            Some(concern) => format!(
                "{concern} {conflict_note} Compare the resolved files with the approved changes, then accept the fix and request the merge or request a revision."
            ),
            None => format!(
                "{generic_concern} Compare the resolved files with the approved changes, then accept the fix and request the merge or request a revision."
            ),
        };
        Self {
            summary: "The automatic conflict repair needs your review before merging.".into(),
            primary_concern: Some(specific_concern.unwrap_or(&generic_concern).to_owned()),
            items:
                files
                    .iter()
                    .filter(|file| is_valid_review_file(file))
                    .map(|file| MergeRepairReviewItem {
                        file: file.clone(),
                        description:
                            "Conflicted during automatic rebase; compare the resolved file with the approved changes"
                                .into(),
                    })
                    .collect(),
            detail,
        }
    }

    /// Decode and normalize any persisted `merge_intent_review_attempts.detail` payload,
    /// including pre-structured plain-text rows and legacy fallback JSON rows.
    pub fn from_persisted(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(parsed) = serde_json::from_str::<Self>(trimmed) {
            return Some(parsed.normalized());
        }
        if trimmed.starts_with('{') {
            return Some(recover_from_unvalidated_legacy(trimmed).normalize_extracted());
        }
        Some(Self::fallback(trimmed).normalized())
    }

    /// Upgrade legacy persisted fields, strip rejected model output, and ensure valid summary/items.
    pub fn normalized(self) -> Self {
        if self.items.is_empty() {
            let source = if contains_raw_model_marker(&self.detail) {
                Some(self.detail.as_str())
            } else {
                self.primary_concern
                    .as_deref()
                    .filter(|concern| contains_raw_model_marker(concern))
            };
            if let Some(raw_unvalidated) = source {
                return recover_from_unvalidated_legacy(raw_unvalidated).normalize_extracted();
            }
            if let Some(parsed) = parse_legacy_formatted_explanation(&self.detail) {
                return parsed.normalize_extracted();
            }
            let (reason, files) = extract_trailing_file_list(self.detail.trim());
            if !files.is_empty() && !reason.is_empty() {
                return hold_from_reason_and_files(reason, files).normalize_extracted();
            }
        }
        self.normalize_extracted()
    }

    /// Validate extracted fields without attempting legacy parsing again.
    fn normalize_extracted(mut self) -> Self {
        self = self.sanitized();
        if self.primary_concern.as_ref().is_none_or(|c| c.trim().is_empty()) {
            self.primary_concern = extract_primary_concern_section(&self.detail);
        }
        self.items.retain_mut(|item| {
            if !is_valid_review_file(&item.file) {
                return false;
            }
            if item.validation_error().is_some() || contains_raw_model_marker(&item.description) {
                item.description = HOLD_REVIEW_ITEM_DESCRIPTION.into();
            }
            true
        });
        if self.items.is_empty() {
            let detail_is_generic = is_generic_review_placeholder(&self.detail);
            let concern_is_generic = self
                .primary_concern
                .as_deref()
                .is_none_or(is_generic_review_placeholder);
            if detail_is_generic && concern_is_generic && is_generic_review_placeholder(&self.summary) {
                // `missing_detail` uses a specific concern, so this does not re-enter.
                return Self::missing_detail().normalize_extracted();
            }
            if concern_is_generic && !detail_is_generic {
                let first_line = self
                    .detail
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && !is_generic_review_placeholder(line))
                    .map(str::to_owned);
                self.primary_concern = first_line;
            }
        }
        if !self.is_valid() {
            self.summary = if self.items.is_empty() {
                GENERIC_CONFLICT_REVIEW_SUMMARY.into()
            } else {
                let unique_files = self
                    .items
                    .iter()
                    .map(|item| item.file.as_str())
                    .collect::<std::collections::HashSet<_>>()
                    .len();
                format!(
                    "The conflict fix also changed behaviour in {unique_files} {}, so it needs your review before merging.",
                    if unique_files == 1 { "file" } else { "files" }
                )
            };
        }
        self.detail = non_redundant_review_detail(
            &self.detail,
            &self.summary,
            self.primary_concern.as_deref(),
            &self.items,
        );
        self
    }

    /// Replace any rejected model output embedded in the explanation text with a plain explanation, so a card or detail window never shows it.
    pub fn sanitized(mut self) -> Self {
        self.detail = sanitize_review_text(self.detail);
        self.primary_concern = self.primary_concern.map(sanitize_review_text);
        if contains_raw_model_marker(&self.summary) {
            self.summary = UNUSABLE_REVIEW_SUMMARY.into();
        }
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
        if !is_valid_review_file(&self.file) {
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

fn contains_raw_model_marker(text: &str) -> bool {
    text.contains("Unvalidated model reply:")
        || text.contains("Unvalidated model output:")
        || text.trim_start().starts_with('{')
}

fn sanitize_review_text(text: String) -> String {
    if contains_raw_model_marker(&text) {
        format!(
            "{UNUSABLE_REVIEW_CONCERN} Compare the latest changes with the approved changes, then accept them and request the merge or request a revision."
        )
    } else {
        text
    }
}

pub fn is_generic_review_placeholder(text: &str) -> bool {
    let normalized = text.trim().trim_end_matches('.').to_ascii_lowercase();
    normalized.is_empty()
        || matches!(
            normalized.as_str(),
            "review before merging"
                | "review before merging again"
                | "the conflict fix needs your review before merging"
                | "the latest changes need your review before merging"
                | "merge request needs attention"
        )
}

fn is_plausible_repo_path(candidate: &str) -> bool {
    let trimmed = candidate.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= 512
        && !trimmed.contains(|ch: char| {
            ch.is_whitespace() || matches!(ch, '\n' | '\r' | '`' | ':' | ';' | '(' | ')' | '{' | '}' | '"' | '\'')
        })
        && trimmed != "."
        && trimmed != ".."
        && trimmed.chars().any(|ch| ch.is_alphanumeric())
}

fn extract_trailing_file_list(text: &str) -> (&str, Vec<String>) {
    let trimmed = text.trim();
    let Some(without_close) = trimmed.strip_suffix(')') else {
        return (trimmed, Vec::new());
    };
    let last_brace = without_close.rfind('}');
    let search_start = last_brace.map_or(0, |idx| idx + 1);
    let Some(rel_open) = without_close[search_start..].rfind(" (") else {
        return (trimmed, Vec::new());
    };
    let open_idx = search_start + rel_open;
    let list_part = &without_close[open_idx + 2..];
    let parts: Vec<&str> = list_part.split(", ").map(str::trim).collect();
    if parts.is_empty() || !parts.iter().all(|part| is_plausible_repo_path(part)) {
        return (trimmed, Vec::new());
    }
    (
        without_close[..open_idx].trim(),
        parts.into_iter().map(str::to_owned).collect(),
    )
}

fn hold_from_reason_and_files(reason: &str, files: Vec<String>) -> MergeRepairReview {
    let clean_reason = reason.trim();
    MergeRepairReview {
        summary: GENERIC_CONFLICT_REVIEW_SUMMARY.into(),
        primary_concern: Some(clean_reason.to_owned()),
        items: files
            .into_iter()
            .map(|file| MergeRepairReviewItem {
                file,
                description: HOLD_REVIEW_ITEM_DESCRIPTION.into(),
            })
            .collect(),
        // The reason and every file are carried by `primary_concern` and `items`;
        // the trailing file list would only repeat them. Keep the reason here
        // for legacy callers that read `detail` directly; `normalized()` strips
        // it once the structured fields carry it.
        detail: clean_reason.to_owned(),
    }
}

#[derive(Deserialize)]
struct LegacyUnvalidatedReply {
    #[serde(default)]
    decision: String,
    #[serde(default)]
    differences: Vec<LegacyUnvalidatedDifference>,
    #[serde(default)]
    primary_concern: String,
    #[serde(default)]
    files: Vec<String>,
}

#[derive(Deserialize)]
struct LegacyUnvalidatedDifference {
    #[serde(default)]
    file: String,
    #[serde(default)]
    detail: String,
}

fn recover_from_unvalidated_legacy(raw: &str) -> MergeRepairReview {
    let (before_files, trailing_files) = extract_trailing_file_list(raw);
    let json_region = before_files
        .find("Unvalidated model reply:")
        .or_else(|| before_files.find("Unvalidated model output:"))
        .map_or(before_files, |idx| &before_files[idx..]);
    let parsed_reply = match (json_region.find('{'), json_region.rfind('}')) {
        (Some(start), Some(end)) if start < end => {
            serde_json::from_str::<LegacyUnvalidatedReply>(&json_region[start..=end]).ok()
        }
        _ => None,
    };

    let mut allowed_files = trailing_files;
    let mut recovered_concern: Option<String> = None;
    if let Some(reply) = parsed_reply.as_ref().filter(|r| r.decision == "needs_review") {
        if allowed_files.is_empty() {
            for file in &reply.files {
                let trimmed = file.trim();
                if is_plausible_repo_path(trimmed) && !allowed_files.iter().any(|existing| existing == trimmed) {
                    allowed_files.push(trimmed.to_owned());
                }
            }
        }
        let concern = reply.primary_concern.trim();
        if !concern.is_empty() && compact_review_text(concern, 300) && !contains_raw_model_marker(concern) {
            recovered_concern = Some(concern.to_owned());
        }
    }

    let mut items: Vec<MergeRepairReviewItem> = allowed_files
        .iter()
        .map(|file| MergeRepairReviewItem {
            file: file.clone(),
            description: HOLD_REVIEW_ITEM_DESCRIPTION.into(),
        })
        .collect();

    if let Some(reply) = parsed_reply.as_ref().filter(|r| r.decision == "needs_review") {
        for diff in &reply.differences {
            let file = diff.file.trim();
            if !allowed_files.iter().any(|allowed| allowed == file) {
                continue;
            }
            let candidate = MergeRepairReviewItem {
                file: file.to_owned(),
                description: diff.detail.trim().to_owned(),
            };
            if candidate.validation_error().is_none()
                && !contains_raw_model_marker(&candidate.description)
                && let Some(existing) = items.iter_mut().find(|item| item.file == file)
            {
                *existing = candidate;
            }
        }
    }

    let detail = if items.is_empty() {
        format!(
            "{UNUSABLE_REVIEW_CONCERN} Compare the latest changes with the approved changes, then accept them and request the merge or request a revision."
        )
    } else {
        format!(
            "{UNUSABLE_REVIEW_CONCERN} Inspect the listed changes against the approved behavior, then accept the fix and request the merge or request a revision."
        )
    };
    MergeRepairReview {
        summary: UNUSABLE_REVIEW_SUMMARY.into(),
        primary_concern: Some(recovered_concern.unwrap_or_else(|| UNUSABLE_REVIEW_CONCERN.into())),
        items,
        detail,
    }
}

fn extract_primary_concern_section(detail: &str) -> Option<String> {
    let mut in_concern = false;
    for line in detail.lines() {
        let trimmed = line.trim();
        if trimmed == "Primary concern:" {
            in_concern = true;
            continue;
        }
        if in_concern {
            if trimmed.is_empty() || matches!(trimmed, "Differences:" | "Files:") {
                break;
            }
            if !contains_raw_model_marker(trimmed) {
                return Some(trimmed.to_owned());
            }
            break;
        }
    }
    None
}

fn strip_difference_kind_prefix(text: &str) -> &str {
    for prefix in [
        "Removed tests: ",
        "Changed tests: ",
        "Reverted docs: ",
        "Behavior change: ",
        "Other: ",
    ] {
        if let Some(rest) = text.strip_prefix(prefix) {
            return rest.trim();
        }
    }
    text.trim()
}

const REVIEW_DETAIL_SECTION_HEADINGS: [&str; 3] = ["Differences:", "Primary concern:", "Files:"];

/// `detail` is a legacy full-text rendering of the structured fields. Once the
/// structured fields are present, the detail sheet lays those fields out
/// itself, so keep only body content that adds information they do not carry.
fn non_redundant_review_detail(
    detail: &str,
    summary: &str,
    primary_concern: Option<&str>,
    items: &[MergeRepairReviewItem],
) -> String {
    let trimmed = detail.trim();
    if body_matches_structured_field(trimmed, summary, primary_concern) {
        return String::new();
    }
    let trimmed = drop_redundant_parenthesized_file_list(trimmed, items);
    if trimmed.is_empty() || body_matches_structured_field(&trimmed, summary, primary_concern) {
        return String::new();
    }

    let mut output: Vec<String> = Vec::new();
    let mut section: Option<&'static str> = None;
    let mut buffer: Vec<String> = Vec::new();

    for line in trimmed.lines() {
        let trimmed = line.trim();
        if let Some(heading) = REVIEW_DETAIL_SECTION_HEADINGS
            .iter()
            .copied()
            .find(|heading| *heading == trimmed)
        {
            flush_review_detail_section(&mut output, section, &mut buffer, summary, primary_concern, items);
            section = Some(heading);
        } else {
            buffer.push(line.to_owned());
        }
    }
    flush_review_detail_section(&mut output, section, &mut buffer, summary, primary_concern, items);

    while output.first().is_some_and(|line| line.trim().is_empty()) {
        output.remove(0);
    }
    while output.last().is_some_and(|line| line.trim().is_empty()) {
        output.pop();
    }
    output.join("\n")
}

fn flush_review_detail_section(
    output: &mut Vec<String>,
    section: Option<&str>,
    buffer: &mut Vec<String>,
    summary: &str,
    primary_concern: Option<&str>,
    items: &[MergeRepairReviewItem],
) {
    let lines = std::mem::take(buffer);
    if lines.iter().all(|line| line.trim().is_empty()) {
        return;
    }
    let kept = match section {
        None => dedupe_review_preamble(&lines, summary, primary_concern, items),
        Some("Differences:") => dedupe_review_differences(&lines, items),
        Some("Primary concern:") => {
            let text = lines.join("\n");
            let text = text.trim();
            let represented = text == summary.trim() || primary_concern.map(str::trim) == Some(text);
            if represented { Vec::new() } else { lines }
        }
        Some("Files:") => {
            let presented: std::collections::HashSet<&str> = output
                .iter()
                .filter_map(|line| parse_review_file_bullet(line).map(|(file, _)| file))
                .collect();
            dedupe_review_files(&lines, items, &presented)
        }
        _ => lines,
    };
    if kept.is_empty() {
        return;
    }
    if !output.is_empty() {
        output.push(String::new());
    }
    if let Some(heading) = section {
        output.push(heading.to_owned());
    }
    output.extend(kept);
}

fn dedupe_review_preamble(
    lines: &[String],
    summary: &str,
    primary_concern: Option<&str>,
    items: &[MergeRepairReviewItem],
) -> Vec<String> {
    let mut output: Vec<String> = Vec::new();
    for (index, mut block) in split_review_blocks(lines).into_iter().enumerate() {
        // The summary and primary concern only lead the body; a later
        // paragraph that happens to start with the same words is distinct.
        if index == 0 {
            strip_review_candidate(&mut block, primary_concern);
            strip_review_candidate(&mut block, Some(summary));
            strip_shared_leading_sentences(&mut block, primary_concern);
        }
        if index == 0 && !block.is_empty() {
            let joined = block.join("\n");
            let stripped = drop_redundant_parenthesized_file_list(&joined, items);
            block = if stripped.is_empty() {
                Vec::new()
            } else {
                stripped.lines().map(str::to_owned).collect()
            };
        }
        let kept: Vec<String> = block
            .into_iter()
            .filter(|line| !line.trim().is_empty() && !is_duplicate_review_item_bullet(line, items))
            .collect();
        if kept.is_empty() {
            continue;
        }
        if !output.is_empty() {
            output.push(String::new());
        }
        output.extend(kept);
    }
    output
}

fn body_matches_structured_field(detail: &str, summary: &str, primary_concern: Option<&str>) -> bool {
    let trimmed = detail.trim();
    !trimmed.is_empty() && (trimmed == summary.trim() || primary_concern.map(str::trim) == Some(trimmed))
}

fn ends_with_sentence_punctuation(text: &str) -> bool {
    matches!(text.chars().next_back(), Some('.' | '!' | '?'))
}

fn strip_review_candidate(block: &mut Vec<String>, candidate: Option<&str>) {
    let Some(candidate) = candidate.map(str::trim).filter(|candidate| !candidate.is_empty()) else {
        return;
    };
    let Some(first) = block.first().map(|line| line.trim().to_owned()) else {
        return;
    };
    if first == candidate {
        block.remove(0);
    } else if ends_with_sentence_punctuation(candidate)
        && let Some(rest) = first.strip_prefix(candidate)
        && rest.chars().next().is_some_and(char::is_whitespace)
    {
        block[0] = rest.trim().to_owned();
    }
}

/// Older automatic-hold rows stored `{reason} {concern}` and `{reason} {instruction}`.
/// Drop the shared leading sentence so the reason is not shown twice.
fn strip_shared_leading_sentences(block: &mut Vec<String>, other: Option<&str>) {
    let Some(other) = other.map(str::trim).filter(|text| !text.is_empty()) else {
        return;
    };
    let Some(first) = block.first().map(|line| line.trim().to_owned()) else {
        return;
    };
    let Some(prefix) = shared_leading_sentence_prefix(&first, other) else {
        return;
    };
    let rest = first[prefix.len()..].trim().to_owned();
    if rest.is_empty() {
        block.remove(0);
    } else {
        block[0] = rest;
    }
}

fn shared_leading_sentence_prefix<'a>(a: &'a str, b: &str) -> Option<&'a str> {
    let mut end = 0;
    for ((index, left), right) in a.char_indices().zip(b.chars()) {
        if left != right {
            break;
        }
        end = index + left.len_utf8();
    }
    let common = a.get(..end)?;
    let last_sentence_end = [". ", "! ", "? "]
        .iter()
        .filter_map(|marker| common.rfind(marker).map(|index| index + 1))
        .max()?;
    Some(&common[..last_sentence_end])
}

fn drop_redundant_parenthesized_file_list(text: &str, items: &[MergeRepairReviewItem]) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let known: std::collections::HashSet<&str> = items.iter().map(|item| item.file.as_str()).collect();
    let leftover_list = |files: Vec<String>| -> String {
        let leftover: Vec<String> = files
            .into_iter()
            .filter(|file| !known.contains(file.as_str()))
            .collect();
        leftover.join(", ")
    };
    let (reason, files) = extract_trailing_file_list(trimmed);
    if !files.is_empty() {
        let leftover = leftover_list(files);
        if leftover.is_empty() {
            return reason.to_owned();
        }
        if reason.is_empty() {
            return format!("({leftover})");
        }
        return format!("{reason} ({leftover})");
    }
    if let Some(inner) = trimmed.strip_prefix('(').and_then(|text| text.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(", ").map(str::trim).collect();
        if !parts.is_empty() && parts.iter().all(|part| is_plausible_repo_path(part)) {
            let leftover = leftover_list(parts.into_iter().map(str::to_owned).collect());
            if leftover.is_empty() {
                return String::new();
            }
            return format!("({leftover})");
        }
    }
    text.to_owned()
}

fn dedupe_review_differences(lines: &[String], items: &[MergeRepairReviewItem]) -> Vec<String> {
    let mut used = vec![false; items.len()];
    let mut output = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        if let Some((file, rest)) = parse_review_file_bullet(line) {
            let description = strip_difference_kind_prefix(rest);
            if let Some(index) = items.iter().enumerate().position(|(index, item)| {
                !used[index] && item.file == file && (item.description == rest || item.description == description)
            }) {
                used[index] = true;
                continue;
            }
        }
        output.push(line.clone());
    }
    output
}

fn dedupe_review_files(
    lines: &[String],
    items: &[MergeRepairReviewItem],
    already_presented: &std::collections::HashSet<&str>,
) -> Vec<String> {
    let mut seen_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_described: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut output = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        if let Some((file, rest)) = parse_review_file_bullet(line) {
            if rest.is_empty() {
                if already_presented.contains(file)
                    || items.iter().any(|item| item.file == file)
                    || !seen_paths.insert(file.to_owned())
                {
                    continue;
                }
            } else {
                let description = strip_difference_kind_prefix(rest);
                if items
                    .iter()
                    .any(|item| item.file == file && (item.description == rest || item.description == description))
                {
                    continue;
                }
                if !seen_described.insert((file.to_owned(), description.to_owned())) {
                    continue;
                }
                seen_paths.insert(file.to_owned());
            }
        }
        output.push(line.clone());
    }
    output
}

fn is_duplicate_review_item_bullet(line: &str, items: &[MergeRepairReviewItem]) -> bool {
    let Some((file, rest)) = parse_review_file_bullet(line) else {
        return false;
    };
    let matching: Vec<_> = items.iter().filter(|item| item.file == file).collect();
    if matching.is_empty() {
        return false;
    }
    if rest.is_empty() {
        return true;
    }
    let description = strip_difference_kind_prefix(rest);
    matching
        .iter()
        .any(|item| item.description == rest || item.description == description)
}

fn split_review_blocks(lines: &[String]) -> Vec<Vec<String>> {
    let mut blocks = Vec::new();
    let mut current = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line.clone());
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    blocks
}

/// Parses the file bullets the engine emits in detail bodies:
/// `- `path` — description`, `- `path``, or the same with bare paths.
fn parse_review_file_bullet(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("- ")?;
    if rest.is_empty() {
        return None;
    }
    if let Some(after_open) = rest.strip_prefix('`') {
        let (file, tail) = after_open.split_once('`')?;
        return Some((file, strip_review_bullet_separator(tail.trim())));
    }
    for separator in [" — ", " - ", ": "] {
        if let Some((file, tail)) = rest.split_once(separator) {
            return Some((file.trim(), tail.trim()));
        }
    }
    Some((rest.trim(), ""))
}

fn strip_review_bullet_separator(text: &str) -> &str {
    for separator in ["—", "-", ":"] {
        if let Some(rest) = text.strip_prefix(separator) {
            return rest.trim();
        }
    }
    text
}

fn parse_legacy_formatted_explanation(text: &str) -> Option<MergeRepairReview> {
    if !text.contains("\nDifferences:\n") && !text.contains("\nPrimary concern:\n") && !text.contains("\nFiles:\n") {
        return None;
    }
    let mut section = "verdict";
    let mut verdict = String::new();
    let mut concern = String::new();
    let mut scoped_diffs: Vec<(String, String)> = Vec::new();
    let mut unscoped_diffs: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        match line {
            "Differences:" => {
                section = "differences";
                continue;
            }
            "Primary concern:" => {
                section = "concern";
                continue;
            }
            "Files:" => {
                section = "files";
                continue;
            }
            _ => {}
        }
        match section {
            "verdict" if verdict.is_empty() && !contains_raw_model_marker(line) => {
                verdict = line.to_owned();
            }
            "differences" => {
                if let Some(bullet) = line.strip_prefix("- ") {
                    if let Some(after_tick) = bullet.strip_prefix('`')
                        && let Some((path, rest)) = after_tick.split_once('`')
                        && is_plausible_repo_path(path)
                    {
                        let desc = rest
                            .trim_start()
                            .strip_prefix("— ")
                            .or_else(|| rest.trim_start().strip_prefix("- "))
                            .unwrap_or(rest.trim());
                        let desc = strip_difference_kind_prefix(desc);
                        scoped_diffs.push((path.to_owned(), desc.to_owned()));
                    } else {
                        unscoped_diffs.push(strip_difference_kind_prefix(bullet).to_owned());
                    }
                }
            }
            "concern" if concern.is_empty() && !contains_raw_model_marker(line) => {
                concern = line.to_owned();
            }
            "files" => {
                if let Some(bullet) = line.strip_prefix("- ") {
                    let path = bullet.trim_matches('`').trim();
                    if is_plausible_repo_path(path) && !files.iter().any(|existing| existing == path) {
                        files.push(path.to_owned());
                    }
                }
            }
            _ => {}
        }
    }

    let mut items: Vec<MergeRepairReviewItem> = Vec::new();
    for (file, desc) in scoped_diffs {
        let mut item = MergeRepairReviewItem {
            file,
            description: desc,
        };
        if item.validation_error().is_some() || contains_raw_model_marker(&item.description) {
            item.description = HOLD_REVIEW_ITEM_DESCRIPTION.into();
        }
        items.push(item);
    }
    let single_unscoped = if files.len() == 1 && unscoped_diffs.len() == 1 {
        Some(unscoped_diffs[0].as_str())
    } else {
        None
    };
    for file in files {
        if items.iter().any(|existing| existing.file == file) {
            continue;
        }
        let mut item = MergeRepairReviewItem {
            file,
            description: single_unscoped.unwrap_or(HOLD_REVIEW_ITEM_DESCRIPTION).to_owned(),
        };
        if item.validation_error().is_some() || contains_raw_model_marker(&item.description) {
            item.description = HOLD_REVIEW_ITEM_DESCRIPTION.into();
        }
        items.push(item);
    }

    let primary_concern = if !concern.is_empty() {
        Some(concern)
    } else if !verdict.is_empty() && !is_generic_review_placeholder(&verdict) {
        Some(verdict.clone())
    } else {
        None
    };
    let summary = if !verdict.is_empty() {
        verdict
    } else {
        GENERIC_CONFLICT_REVIEW_SUMMARY.into()
    };
    if items.is_empty() {
        let mut review = MergeRepairReview::missing_detail();
        if primary_concern.is_some() {
            review.primary_concern = primary_concern;
        }
        return Some(review.normalize_extracted());
    }
    Some(
        MergeRepairReview {
            summary,
            primary_concern,
            items,
            detail: sanitize_review_text(text.to_owned()),
        }
        .normalize_extracted(),
    )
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

/// Every `reason` code an intent can end with, so code that has to answer for
/// each of them (what the card says, who acts next) can walk the whole set.
/// A new `MERGE_INTENT_REASON_*` constant belongs here too; a test below
/// reads this file and fails until it is listed.
pub const MERGE_INTENT_REASONS: &[&str] = &[
    MERGE_INTENT_REASON_MERGED,
    MERGE_INTENT_REASON_TASK_FINISHED,
    MERGE_INTENT_REASON_TASK_DELETED,
    MERGE_INTENT_REASON_MOVED_OUT_OF_REVIEW,
    MERGE_INTENT_REASON_PR_REBOUND,
    MERGE_INTENT_REASON_NEW_REQUEST,
    MERGE_INTENT_REASON_CHANGES_REQUESTED,
    MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
    MERGE_INTENT_REASON_PARKED,
    MERGE_INTENT_REASON_BLOCKED,
    MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
    MERGE_INTENT_REASON_AWAITING_OWNER_DECISION,
    MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
    MERGE_INTENT_REASON_OWNER_DECLINED,
    MERGE_INTENT_REASON_RESOLUTION_STOPPED,
    MERGE_INTENT_REASON_CI_FIX_DECLINED,
    MERGE_INTENT_REASON_NO_DECISION,
    MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED,
    MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED,
    MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
    MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
    MERGE_INTENT_REASON_ATTEMPT_ENDED,
    MERGE_INTENT_REASON_REMERGE_LIMIT,
    MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED,
    MERGE_INTENT_REASON_REMERGE_REFUSED,
    MERGE_INTENT_REASON_REMERGE_UNANSWERED,
];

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

    /// `MERGE_INTENT_REASONS` is what "every reason" means to the code that
    /// walks it, so a reason declared here and left out of it would go
    /// unchecked without anything failing.
    #[test]
    fn every_declared_reason_code_is_listed() {
        let declared: Vec<&str> = include_str!("merge_intent.rs")
            .lines()
            .filter_map(|line| line.strip_prefix("pub const MERGE_INTENT_REASON_"))
            .filter_map(|rest| rest.split(':').next())
            .collect();
        assert!(
            declared.len() >= 19,
            "this file no longer declares its reasons one per line: {declared:?}"
        );
        let listed: std::collections::BTreeSet<&str> = MERGE_INTENT_REASONS.iter().copied().collect();
        assert_eq!(
            listed.len(),
            MERGE_INTENT_REASONS.len(),
            "MERGE_INTENT_REASONS lists a reason twice"
        );
        assert_eq!(
            MERGE_INTENT_REASONS.len(),
            declared.len(),
            "MERGE_INTENT_REASONS must list each of the declared reasons: {declared:?}"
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

    #[test]
    fn from_persisted_upgrades_legacy_fallback_rows_and_recovers_validated_evidence() {
        let oversize = serde_json::json!({
            "summary": GENERIC_CONFLICT_REVIEW_SUMMARY,
            "items": [],
            "detail": "The approved and repaired patches are too large to compare automatically (1340112 bytes). (tools/boss/a.rs, tools/boss/b.rs)"
        });
        let parsed = MergeRepairReview::from_persisted(&oversize.to_string()).unwrap();
        assert!(parsed.is_valid());
        assert_eq!(
            parsed.primary_concern.as_deref(),
            Some("The approved and repaired patches are too large to compare automatically (1340112 bytes).")
        );
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.items[0].file, "tools/boss/a.rs");
        assert_eq!(parsed.items[1].file, "tools/boss/b.rs");

        let unvalidated_with_evidence = serde_json::json!({
            "summary": GENERIC_CONFLICT_REVIEW_SUMMARY,
            "items": [],
            "detail": r#"Repair review must use short per-file descriptions and valid file paths. Unvalidated model reply: decision=needs_review, {"decision":"needs_review","verdict":"raw verdict","differences":[{"file":"tools/boss/a.rs","kind":"behavior_change","detail":"Drops retry bound"},{"file":"tools/boss/b.rs","kind":"other","detail":"Overlong before patch jargon that fails validation"}],"primary_concern":"The conflict fix drops the retry bound.","files":["tools/boss/a.rs","tools/boss/b.rs"]} (tools/boss/a.rs, tools/boss/b.rs)"#
        });
        let recovered = MergeRepairReview::from_persisted(&unvalidated_with_evidence.to_string()).unwrap();
        assert!(recovered.is_valid());
        assert_eq!(
            recovered.primary_concern.as_deref(),
            Some("The conflict fix drops the retry bound.")
        );
        assert_eq!(recovered.items.len(), 2);
        assert_eq!(recovered.items[0].file, "tools/boss/a.rs");
        assert_eq!(recovered.items[0].description, "Drops retry bound");
        assert_eq!(recovered.items[1].file, "tools/boss/b.rs");
        assert_eq!(recovered.items[1].description, HOLD_REVIEW_ITEM_DESCRIPTION);
        let wire = serde_json::to_string(&recovered).unwrap();
        assert!(!wire.contains("Unvalidated model"));
        assert!(!wire.contains("raw verdict"));

        let legacy_markdown = "The conflict fix alters queue retry admission.\n\nDifferences:\n- `tools/boss/queue.rs` — Behavior change: Skips the retry cooldown\n\nPrimary concern:\nQueue retries can fire immediately after rejection.\n\nFiles:\n- `tools/boss/queue.rs`\n- `tools/boss/tests.rs`";
        let from_markdown = MergeRepairReview::from_persisted(legacy_markdown).unwrap();
        assert!(from_markdown.is_valid());
        assert_eq!(
            from_markdown.primary_concern.as_deref(),
            Some("Queue retries can fire immediately after rejection.")
        );
        assert_eq!(from_markdown.items.len(), 2);
        assert_eq!(from_markdown.items[0].file, "tools/boss/queue.rs");
        assert_eq!(from_markdown.items[0].description, "Skips the retry cooldown");
        assert_eq!(from_markdown.items[1].file, "tools/boss/tests.rs");
        assert_eq!(from_markdown.detail, "");

        let missing = MergeRepairReview::fallback(GENERIC_CONFLICT_REVIEW_SUMMARY);
        assert!(missing.is_valid());
        assert_eq!(missing.summary, MISSING_REVIEW_DETAIL_SUMMARY);
        assert_eq!(missing.primary_concern.as_deref(), Some(MISSING_REVIEW_DETAIL_CONCERN));
        assert!(missing.items.is_empty());
    }

    #[test]
    fn normalized_detail_drops_sections_already_carried_by_structured_fields() {
        let review = MergeRepairReview {
            summary: "The conflict fix changes enrollment.".into(),
            primary_concern: Some("The fix admits every driver.".into()),
            items: vec![MergeRepairReviewItem {
                file: "src/feature.rs".into(),
                description: "Enrolls every driver".into(),
            }],
            detail: "The conflict fix changes enrollment.\n\nDifferences:\n- `src/feature.rs` — Behavior change: Enrolls every driver\n\nPrimary concern:\nThe fix admits every driver.\n\nFiles:\n- `src/feature.rs`".into(),
        };
        let normalized = review.clone().normalized();
        assert_eq!(normalized.detail, "");
        assert_eq!(normalized.items, review.items);
    }

    #[test]
    fn normalized_detail_keeps_unrepresented_differences_and_files_once() {
        let review = MergeRepairReview {
            summary: "The conflict fix changes enrollment.".into(),
            primary_concern: Some("The fix admits every driver.".into()),
            items: vec![
                MergeRepairReviewItem {
                    file: "src/a.rs".into(),
                    description: "Allows every driver".into(),
                },
                MergeRepairReviewItem {
                    file: "src/b.rs".into(),
                    description: "Drops the retry bound".into(),
                },
            ],
            detail: "The conflict fix changes enrollment.\n\nThe conflict fix changes enrollment in a way that also affects retry timing.\n\nDifferences:\n- `src/a.rs` — Behavior change: Allows every driver\n- `src/b.rs` — Behavior change: Drops the retry bound\n- `src/c.rs` — Removed tests: Drops the retry coverage\n\nPrimary concern:\nThe fix admits every driver.\n\nFiles:\n- `src/a.rs`\n- `src/b.rs`\n- `src/c.rs`\n- `src/d.rs`".into(),
        };
        let detail = review.normalized().detail;
        assert!(detail.contains("Drops the retry coverage"), "{detail}");
        assert!(detail.contains("`src/d.rs`"), "{detail}");
        assert!(
            detail.contains("The conflict fix changes enrollment in a way that also affects retry timing."),
            "{detail}"
        );
        assert!(!detail.contains("`src/a.rs`"), "{detail}");
        assert!(!detail.contains("`src/b.rs`"), "{detail}");
        assert_eq!(detail.matches("`src/c.rs`").count(), 1, "{detail}");
        assert!(!detail.contains("The fix admits every driver."), "{detail}");
        assert!(
            !detail.starts_with("The conflict fix changes enrollment.\n"),
            "{detail}"
        );
    }

    #[test]
    fn incomplete_sectioned_legacy_reviews_preserve_concern_without_reparsing() {
        for suffix in [
            "",
            "\n\nFiles:\n- `invalid path`",
            "\n\nDifferences:\n- `bad:path` — Changed behavior",
        ] {
            let raw = format!("Review required.\n\nPrimary concern:\nThe repair changed behavior.{suffix}");
            let review = MergeRepairReview::from_persisted(&raw).unwrap();
            assert_eq!(review.summary, MISSING_REVIEW_DETAIL_SUMMARY);
            assert_eq!(review.primary_concern.as_deref(), Some("The repair changed behavior."));
            assert!(review.items.is_empty());
            assert_eq!(review.clone().normalized(), review);
        }
    }

    #[test]
    fn legacy_file_lists_accept_root_dotfiles_and_extensionless_paths() {
        let review =
            MergeRepairReview::from_persisted("Review required.\n\nFiles:\n- `.gitignore`\n- `LICENSE`").unwrap();
        assert_eq!(
            review.items.iter().map(|item| item.file.as_str()).collect::<Vec<_>>(),
            vec![".gitignore", "LICENSE"]
        );
    }

    #[test]
    fn conflict_file_enrichment_uses_shared_path_validation() {
        let review = MergeRepairReview::missing_detail_with_conflict_files(&[
            "src/lib.rs".into(),
            "bad`path".into(),
            "line\nbreak".into(),
            String::new(),
        ]);
        assert_eq!(
            review.items.iter().map(|item| item.file.as_str()).collect::<Vec<_>>(),
            vec!["src/lib.rs"]
        );
    }

    #[test]
    fn conflict_file_enrichment_preserves_a_recovered_concern() {
        let review = MergeRepairReview::missing_detail_with_conflict_files_and_concern(
            &["src/lib.rs".into()],
            Some("The repair changed behavior."),
        );
        assert_eq!(review.primary_concern.as_deref(), Some("The repair changed behavior."));
        assert!(review.detail.contains("The repair changed behavior."));
        assert!(review.detail.contains("These files had merge conflicts"));
        assert_eq!(review.items.len(), 1);
    }

    #[test]
    fn normalized_detail_drops_a_reason_that_already_leads_the_concern() {
        let review = MergeRepairReview {
            summary: "Automatic review could not produce a usable result.".into(),
            primary_concern: Some(
                "The approved and repaired patches are too large to compare automatically (1450000 bytes). Merging is paused because the conflict fix has not been verified.".into(),
            ),
            items: vec![MergeRepairReviewItem {
                file: "src/a.rs".into(),
                description: HOLD_REVIEW_ITEM_DESCRIPTION.into(),
            }],
            detail: "The approved and repaired patches are too large to compare automatically (1450000 bytes). Inspect the listed changes against the approved behavior, then accept the fix and request the merge or request a revision.".into(),
        };
        let normalized = review.normalized();
        let concern = normalized.primary_concern.as_deref().unwrap();
        assert_eq!(concern.matches("too large").count(), 1);
        assert!(!normalized.detail.contains("too large"), "{}", normalized.detail);
    }

    #[test]
    fn normalized_detail_drops_a_parenthesized_file_list_already_in_items() {
        let review = MergeRepairReview {
            summary: GENERIC_CONFLICT_REVIEW_SUMMARY.into(),
            primary_concern: Some(
                "The approved and repaired patches are too large to compare automatically (1450000 bytes).".into(),
            ),
            items: vec![
                MergeRepairReviewItem {
                    file: "tools/boss/a.rs".into(),
                    description: HOLD_REVIEW_ITEM_DESCRIPTION.into(),
                },
                MergeRepairReviewItem {
                    file: "tools/boss/b.rs".into(),
                    description: HOLD_REVIEW_ITEM_DESCRIPTION.into(),
                },
            ],
            detail: "The approved and repaired patches are too large to compare automatically (1450000 bytes). (tools/boss/a.rs, tools/boss/b.rs)".into(),
        };
        let normalized = review.normalized();
        assert!(normalized.detail.is_empty(), "{}", normalized.detail);
        assert_eq!(normalized.items.len(), 2);
    }

    #[test]
    fn normalized_detail_keeps_a_parenthesized_path_that_is_not_in_items() {
        let review = MergeRepairReview {
            summary: GENERIC_CONFLICT_REVIEW_SUMMARY.into(),
            primary_concern: Some(
                "The approved and repaired patches are too large to compare automatically (1450000 bytes).".into(),
            ),
            items: vec![MergeRepairReviewItem {
                file: "tools/boss/a.rs".into(),
                description: HOLD_REVIEW_ITEM_DESCRIPTION.into(),
            }],
            detail: "The approved and repaired patches are too large to compare automatically (1450000 bytes). (tools/boss/a.rs, tools/boss/c.rs)".into(),
        };
        let detail = review.normalized().detail;
        assert!(detail.contains("tools/boss/c.rs"), "{detail}");
        assert!(!detail.contains("tools/boss/a.rs"), "{detail}");
    }

    #[test]
    fn inline_prefix_strip_requires_sentence_punctuation() {
        let review = MergeRepairReview {
            summary: "Behavior changed".into(),
            primary_concern: Some("The retry overlap is unsafe.".into()),
            items: Vec::new(),
            detail: "Behavior changed in retry logic when backoffs overlap.".into(),
        };
        assert_eq!(
            review.normalized().detail,
            "Behavior changed in retry logic when backoffs overlap."
        );
    }

    #[test]
    fn a_body_equal_to_the_whole_concern_is_redundant_before_line_splitting() {
        let body = "Needs review\n- `assets/icon.png`: Binary change (modified, 12 bytes)";
        let review = MergeRepairReview {
            summary: GENERIC_CONFLICT_REVIEW_SUMMARY.into(),
            primary_concern: Some(body.into()),
            items: Vec::new(),
            detail: body.into(),
        };
        assert!(review.normalized().detail.is_empty());
    }

    #[test]
    fn described_file_bullets_dedupe_by_path_and_description() {
        let review = MergeRepairReview {
            summary: "The conflict fix changes enrollment.".into(),
            primary_concern: Some("The fix admits every driver.".into()),
            items: vec![MergeRepairReviewItem {
                file: "src/a.rs".into(),
                description: "Allows every driver".into(),
            }],
            detail:
                "Files:\n- `src/a.rs` — Allows every driver\n- `src/a.rs` — Also drops the retry bound\n- `src/a.rs`"
                    .into(),
        };
        let detail = review.normalized().detail;
        assert!(detail.contains("Also drops the retry bound"), "{detail}");
        assert!(!detail.contains("Allows every driver"), "{detail}");
        assert_eq!(detail.matches("`src/a.rs`").count(), 1, "{detail}");
    }

    #[test]
    fn from_persisted_normalizes_brace_prefixed_unvalidated_rows() {
        let raw = r#"{"decision":"needs_review","files":["tools/boss/a.rs"]}"#;
        let parsed = MergeRepairReview::from_persisted(raw).unwrap();
        let concern = parsed.primary_concern.as_deref().unwrap();
        assert!(!parsed.detail.starts_with(concern), "{}", parsed.detail);
        assert_eq!(parsed.clone().normalized(), parsed);
        assert_eq!(parsed.items[0].file, "tools/boss/a.rs");
    }

    #[test]
    fn generic_placeholder_rows_normalize_missing_detail_without_repeating_the_concern() {
        let generic = serde_json::json!({
            "summary": GENERIC_CONFLICT_REVIEW_SUMMARY,
            "items": [],
            "detail": "Review before merging."
        });
        let parsed = MergeRepairReview::from_persisted(&generic.to_string()).unwrap();
        assert_eq!(parsed.summary, MISSING_REVIEW_DETAIL_SUMMARY);
        assert_eq!(parsed.primary_concern.as_deref(), Some(MISSING_REVIEW_DETAIL_CONCERN));
        assert!(
            !parsed.detail.starts_with(MISSING_REVIEW_DETAIL_CONCERN),
            "{}",
            parsed.detail
        );
        assert_eq!(parsed.clone().normalized(), parsed);
    }
}
