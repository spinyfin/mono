//! Narrow exception to the out-of-scope automatic-repair ending rule:
//! keep a merge request active only when ALL three conditions hold:
//!
//! 1. Engine-owned evidence shows the same test target failed in a `main`
//!    build or in another PR's build (not sharing this change) close in time
//!    to the repair. Check-level red status alone is never enough.
//! 2. That same test target also failed on this PR before this repair.
//! 3. Delta AI review (`awaiting_delta_review`) explicitly confirms that every
//!    out-of-scope file only fixes that test without weakening it (no deletes,
//!    skips, ignores, loosened assertions, or raised timeouts) and without
//!    changing product behaviour.
//!
//! If any condition fails or cannot be established, the request ends with
//! `MergeRequestEndReason::OutsideScope` and an explanation naming which
//! condition was not met.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use boss_ci_log_reader::failure_detail::{
    FailureDetail, extract_failing_test_targets, failing_test_targets_from_detail, failing_test_targets_from_job,
    parse_job,
};
use boss_ci_log_reader::{CiProvider, PROVIDER_CALL_TIMEOUT};
use boss_github::RequiredCheckFailure;
use boss_protocol::{MergeIntent, MergeRequestEndReason, MergeRequestEnded};
use boss_work_db::{
    BrokenMainEvidence, BrokenMainEvidenceSource, CandidateCiRemediation, CandidateMainRedWait, WorkDb,
};

use super::{DeltaReviewDispatcher, continuation};

/// Evidence window around the repair timestamp (24 hours, matching
/// `boss_ci_log_reader::flaky`).
pub(super) const EVIDENCE_WINDOW_SECS: i64 = 24 * 60 * 60;
const MAX_MAIN_LOGS_PER_CHECK: usize = 3;

/// Injectable probe that reads failing test targets from `main` build logs
/// corresponding to engine-recorded `ci_main_red_waits`.
#[async_trait]
pub(super) trait MainTestEvidenceProbe: Send + Sync {
    async fn failing_targets_for_main_wait(
        &self,
        wait: &CandidateMainRedWait,
        candidate_targets: &[String],
    ) -> Vec<BrokenMainEvidence>;
}

/// Production probe using `boss_ci_log_reader::reader_for` and `parse_job`.
/// Under `#[cfg(test)]` it returns empty without shelling out to `bk`/`gh`.
pub(super) struct LiveMainTestEvidenceProbe;

#[async_trait]
impl MainTestEvidenceProbe for LiveMainTestEvidenceProbe {
    async fn failing_targets_for_main_wait(
        &self,
        wait: &CandidateMainRedWait,
        candidate_targets: &[String],
    ) -> Vec<BrokenMainEvidence> {
        if cfg!(test) {
            return Vec::new();
        }
        let Some(url) = wait.failing_main_build_url.as_deref().filter(|s| !s.trim().is_empty()) else {
            return Vec::new();
        };
        let provider = boss_github::provider_for_url(url);
        if provider == CiProvider::Other {
            return Vec::new();
        }
        let reader = boss_ci_log_reader::reader_for(provider, url);
        let candidate_set: BTreeSet<&str> = candidate_targets.iter().map(String::as_str).collect();
        let short_sha = wait.failing_main_sha.get(..7).unwrap_or(&wait.failing_main_sha);
        let mut evidence = Vec::new();
        let mut seen_targets = BTreeSet::new();

        let job_ids: Vec<String> = if let Some(job_id) = boss_github::parse_provider_job_id(provider, url) {
            vec![job_id]
        } else {
            let Ok(Ok(Some(build))) = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_build_record()).await
            else {
                return Vec::new();
            };
            build
                .jobs
                .into_iter()
                .filter(|job| {
                    job.is_script()
                        && !job.retry.superseded
                        && boss_ci_log_reader::is_terminal_failure_state(&job.outcome.state)
                })
                .map(|job| job.id)
                .take(MAX_MAIN_LOGS_PER_CHECK)
                .collect()
        };

        for job_id in job_ids {
            let Ok(Ok(log)) = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_log_full(&job_id)).await else {
                continue;
            };
            let failure = RequiredCheckFailure::builder()
                .name(&wait.check_name)
                .conclusion("FAILURE")
                .target_url(url)
                .provider(provider)
                .provider_job_id(&job_id)
                .build();
            let job_detail = parse_job(&failure, &log);
            for target in failing_test_targets_from_job(&job_detail) {
                if candidate_set.contains(target.as_str()) && seen_targets.insert(target.clone()) {
                    evidence.push(
                        BrokenMainEvidence::builder()
                            .target(&target)
                            .source(BrokenMainEvidenceSource::MainBuild)
                            .check_name(&wait.check_name)
                            .url(url)
                            .commit_sha(&wait.failing_main_sha)
                            .summary(format!(
                                "`{target}` failed in main build `{short_sha}` for check `{}` ({url})",
                                wait.check_name
                            ))
                            .build(),
                    );
                }
            }
        }
        evidence
    }
}

/// Extract failing test target labels (`FAIL`, `TIMEOUT`, `FLAKY`, excluding
/// `BUILD_ERROR`) and any observed build numbers from one engine-stored
/// `ci_remediations` row.
fn extract_targets_and_builds(rem: &CandidateCiRemediation) -> (Vec<(String, String)>, BTreeSet<String>) {
    let mut build_numbers = BTreeSet::new();
    let mut targets = Vec::new();
    if let Some(detail_raw) = rem.failure_detail.as_deref() {
        if let Some(detail) = FailureDetail::from_json(detail_raw) {
            for job in &detail.jobs {
                if let Some(bn) = job.context.build_number.as_deref().filter(|s| !s.is_empty()) {
                    build_numbers.insert(bn.to_owned());
                } else if let Some(bn) = boss_ci_log_reader::parse_buildkite_build_id(&job.url) {
                    build_numbers.insert(bn);
                }
            }
        }
        targets = failing_test_targets_from_detail(detail_raw);
    }
    if targets.is_empty()
        && let Some(excerpt) = rem.log_excerpt.as_deref().filter(|s| !s.trim().is_empty())
    {
        for label in extract_failing_test_targets(excerpt) {
            targets.push((label, String::new()));
        }
    }
    (targets, build_numbers)
}

fn check_names_from_json(raw: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|entry| entry.get("name").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn format_list(items: &[String]) -> String {
    items.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ")
}

fn ending_with_reason(mut note: MergeRequestEnded, condition_detail: String) -> MergeRequestEnded {
    note.reason = MergeRequestEndReason::OutsideScope;
    let existing = note.detail.trim();
    note.detail = if existing.is_empty() {
        condition_detail
    } else {
        format!("{existing}\n\nBroken-main test-fix exception did not apply — {condition_detail}")
    };
    note
}

/// Evaluate Conditions 1 and 2 for an `OutsideScope` repair escalation.
///
/// - Returns `Ok(Some(assessment))` when Conditions 1 and 2 both hold and the
///   repair has been held in `awaiting_delta_review` for Condition 3 review.
/// - Returns `Ok(None)` when a condition was not met; `note.detail` is updated
///   in place to explain which condition failed so the caller ends the request
///   with that exact explanation.
pub(super) async fn try_start_broken_main_exception(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    delta_review: Option<&dyn DeltaReviewDispatcher>,
    note: &mut MergeRequestEnded,
    probe: &dyn MainTestEvidenceProbe,
) -> anyhow::Result<Option<continuation::Assessment>> {
    if note.reason != MergeRequestEndReason::OutsideScope || note.files.is_empty() {
        return Ok(None);
    }
    let Some(dispatcher) = delta_review else {
        *note = ending_with_reason(
            note.clone(),
            format!(
                "Condition 3 not met: delta AI review is unavailable to verify the out-of-scope files ({}). Review these changes before requesting the merge again.",
                format_list(&note.files)
            ),
        );
        return Ok(None);
    };

    // Condition 2: the repair must respond to a failing test target on this PR.
    let self_remediations = db.repair_ci_remediations_for_head(intent, head)?;
    if self_remediations.is_empty() {
        *note = ending_with_reason(
            note.clone(),
            format!(
                "Condition 2 not met: no CI failure on this PR preceded this repair, so out-of-scope edits ({}) do not qualify as a broken-main test fix. Review these changes before requesting the merge again.",
                format_list(&note.files)
            ),
        );
        return Ok(None);
    }

    let mut self_targets = BTreeSet::new();
    let mut self_builds = BTreeSet::new();
    let mut self_checks = BTreeSet::new();
    let mut reference_epoch = self_remediations.iter().map(|r| r.created_at).max().unwrap_or(0);
    if reference_epoch <= 0 {
        reference_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
    }
    for rem in &self_remediations {
        let (targets, builds) = extract_targets_and_builds(rem);
        for (label, _) in targets {
            self_targets.insert(label);
        }
        self_builds.extend(builds);
        self_checks.extend(check_names_from_json(&rem.failed_checks));
    }
    if self_targets.is_empty() {
        *note = ending_with_reason(
            note.clone(),
            format!(
                "Condition 2 not met: no specific failing test target was recorded on this PR before the repair (check-level failures and build errors do not qualify; out-of-scope files: {}). Review these changes before requesting the merge again.",
                format_list(&note.files)
            ),
        );
        return Ok(None);
    }

    let candidate_targets: Vec<String> = self_targets.iter().cloned().collect();
    let mut evidence_by_target: BTreeMap<String, Vec<BrokenMainEvidence>> = BTreeMap::new();

    // Condition 1a: other PRs in the same product that do not share this change.
    let other_remediations = db.recent_other_pr_ci_remediations(intent, head, EVIDENCE_WINDOW_SECS, reference_epoch)?;
    for rem in &other_remediations {
        let (targets, builds) = extract_targets_and_builds(rem);
        if builds.iter().any(|bn| self_builds.contains(bn)) {
            continue;
        }
        for (label, job_url) in targets {
            if !self_targets.contains(&label) {
                continue;
            }
            let entry = evidence_by_target.entry(label.clone()).or_default();
            if entry
                .iter()
                .any(|e| e.commit_sha.as_deref() == Some(&rem.head_sha_at_trigger))
            {
                continue;
            }
            let short_sha = rem.head_sha_at_trigger.get(..7).unwrap_or(&rem.head_sha_at_trigger);
            let url = if !job_url.is_empty() {
                job_url
            } else {
                rem.pr_url.clone()
            };
            entry.push(
                BrokenMainEvidence::builder()
                    .target(&label)
                    .source(BrokenMainEvidenceSource::OtherPr)
                    .maybe_check_name(check_names_from_json(&rem.failed_checks).into_iter().next())
                    .url(&url)
                    .commit_sha(&rem.head_sha_at_trigger)
                    .summary(format!(
                        "`{label}` failed on PR #{} (`{short_sha}`) ({url})",
                        rem.pr_number
                    ))
                    .build(),
            );
        }
    }

    // Condition 1b: main builds referenced by ci_main_red_waits (target-level
    // evidence ONLY after reading the CI log; check-level red status is never enough).
    let mut check_level_only_main_checks = BTreeSet::new();
    if let Some(repo_slug) = boss_github::pr_url::repo_from_pr_url(&intent.pr_url) {
        let main_waits = db.recent_main_red_waits_for_repo(repo_slug, EVIDENCE_WINDOW_SECS, reference_epoch)?;
        for wait in &main_waits {
            if self_checks.is_empty() || self_checks.contains(&wait.check_name) {
                check_level_only_main_checks.insert(wait.check_name.clone());
            }
            let found = probe.failing_targets_for_main_wait(wait, &candidate_targets).await;
            for item in found {
                evidence_by_target.entry(item.target.clone()).or_default().push(item);
            }
        }
    }

    if evidence_by_target.is_empty() {
        let detail = if !check_level_only_main_checks.is_empty() {
            let checks: Vec<String> = check_level_only_main_checks.into_iter().collect();
            format!(
                "Condition 1 not met: main only has check-level failure evidence ({}), not test-level evidence that {} failed. Whole-check status alone does not qualify (out-of-scope files: {}). Review these changes before requesting the merge again.",
                format_list(&checks),
                format_list(&candidate_targets),
                format_list(&note.files),
            )
        } else {
            format!(
                "Condition 1 not met: no engine evidence was found that {} failed in a main build or another PR build close in time to the repair (out-of-scope files: {}). Review these changes before requesting the merge again.",
                format_list(&candidate_targets),
                format_list(&note.files),
            )
        };
        *note = ending_with_reason(note.clone(), detail);
        return Ok(None);
    }

    let matched_tests: Vec<String> = evidence_by_target.keys().cloned().collect();
    let evidence: Vec<BrokenMainEvidence> = evidence_by_target.into_values().flatten().collect();

    if !db.record_broken_main_test_exception_awaiting_review(
        &intent.id,
        &note.approved_head,
        head,
        &note.files,
        &matched_tests,
        &evidence,
        note.comparison.as_ref(),
    )? {
        return Ok(None);
    }
    let Some(refreshed) = db.active_merge_intent(&intent.work_item_id, &intent.pr_url)? else {
        return Ok(Some(continuation::Assessment::Progress));
    };
    let assessment = continuation::dispatch_delta_review_for_head(db, &refreshed, head, dispatcher).await?;
    Ok(Some(if assessment == continuation::Assessment::Unchanged {
        continuation::Assessment::Progress
    } else {
        assessment
    }))
}
