//! Target-level evidence evaluation for the narrow broken-main test-fix
//! exception to the out-of-scope automatic-repair ending rule.
//!
//! A repair qualifies for Condition 3 delta review only when BOTH hold:
//! 1. Engine-owned evidence shows the same test target failed (`FAIL` or
//!    `TIMEOUT`, never `FLAKY` or `BUILD_ERROR`) in a `main` build or in an
//!    independent PR's build in the same repository (not sharing commit lineage
//!    with this PR) within [`EVIDENCE_WINDOW_SECS`] of the repair.
//! 2. That same test target also failed on this PR before this repair.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use boss_ci_log_reader::failure_detail::{
    FailureDetail, extract_failing_test_targets, failing_test_targets_from_detail, failing_test_targets_from_job,
    parse_job,
};
use boss_ci_log_reader::{CiProvider, PROVIDER_CALL_TIMEOUT};
use boss_github::RequiredCheckFailure;

/// Evidence window around the repair timestamp (24 hours, matching
/// `boss_ci_log_reader::flaky`).
pub const EVIDENCE_WINDOW_SECS: i64 = 24 * 60 * 60;
const MAX_MAIN_LOGS_PER_CHECK: usize = 3;

/// Source of one engine-verified broken-main test failure citation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokenMainEvidenceKind {
    MainBuild,
    OtherPr,
}

/// One engine-verified citation proving a specific test target failed on
/// `main` or on an independent PR close in time to the repair.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct BrokenMainEvidenceRecord {
    pub target: String,
    pub source: BrokenMainEvidenceKind,
    pub check_name: Option<String>,
    pub url: Option<String>,
    pub commit_sha: Option<String>,
    pub summary: String,
}

/// Candidate `ci_remediations` row passed into [`evaluate_broken_main_evidence`].
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CandidateRemediation {
    pub pr_url: String,
    pub pr_number: i64,
    pub head_sha_at_trigger: String,
    pub failed_checks: String,
    pub failure_detail: Option<String>,
    pub log_excerpt: Option<String>,
    pub created_at: i64,
}

/// Candidate `ci_main_red_waits` row passed into [`evaluate_broken_main_evidence`].
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CandidateMainWait {
    pub check_name: String,
    pub failing_main_sha: String,
    pub failing_main_build_url: Option<String>,
}

/// One test target failure returned by [`MainTestEvidenceProbe`], carrying the
/// failing build or job's own timestamp when known.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MainTargetFailure {
    pub target: String,
    pub check_name: String,
    pub url: String,
    pub commit_sha: String,
    pub summary: String,
    /// Unix epoch seconds of when the cited main build or job actually ran or
    /// failed. `None` means the age is unknown and the evidence MUST be
    /// rejected.
    pub failed_at_epoch: Option<i64>,
}

/// Outcome of evaluating Conditions 1 and 2 for an out-of-scope repair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokenMainEligibility {
    /// Both Conditions 1 and 2 hold; proceed to Condition 3 delta review.
    Qualified {
        matched_tests: Vec<String>,
        evidence: Vec<BrokenMainEvidenceRecord>,
    },
    /// At least one condition failed or could not be established.
    NotMet { detail: String },
}

/// Inputs to [`evaluate_broken_main_evidence`].
#[derive(Debug, Clone, bon::Builder)]
pub struct BrokenMainEvaluationInput<'a> {
    pub pr_url: &'a str,
    pub approved_head: &'a str,
    pub repaired_head: &'a str,
    pub out_of_scope_files: &'a [String],
    pub self_remediations: &'a [CandidateRemediation],
    pub other_remediations: &'a [CandidateRemediation],
    pub main_waits: &'a [CandidateMainWait],
    pub now_epoch: i64,
}

/// Injectable probe that reads failing test targets from `main` build logs
/// and verifies commit-lineage independence for other PRs.
#[async_trait]
pub trait MainTestEvidenceProbe: Send + Sync {
    async fn failing_targets_for_main_wait(
        &self,
        wait: &CandidateMainWait,
        candidate_targets: &[String],
    ) -> Vec<MainTargetFailure>;

    /// Return:
    /// - `Some(false)` when engine-owned ancestry proves neither commit is an
    ///   ancestor of the other (diverged; patch evidence is required separately).
    /// - `Some(true)` when one commit contains the other (stacked child or
    ///   parent, or identical).
    /// - `None` when the relationship cannot be determined (caller must fail
    ///   closed and ignore the candidate PR).
    async fn commits_share_pr_lineage(&self, repo_slug: &str, self_head: &str, other_head: &str) -> Option<bool>;
    /// Positive patch-level independence evidence. Unknown evidence fails closed,
    /// including a child carrying an earlier rewritten version of this PR.
    async fn patches_are_independent(&self, _pr: &str, _other: &CandidateRemediation, _heads: &[&str]) -> Option<bool> {
        None
    }
}

/// Production probe using `boss_ci_log_reader` and `boss_github::compare`.
/// Under `#[cfg(test)]` it returns empty / unknown without shelling out.
pub struct LiveMainTestEvidenceProbe;

fn parse_rfc3339_epoch(raw: Option<&str>) -> Option<i64> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp())
}

#[async_trait]
impl MainTestEvidenceProbe for LiveMainTestEvidenceProbe {
    async fn failing_targets_for_main_wait(
        &self,
        wait: &CandidateMainWait,
        candidate_targets: &[String],
    ) -> Vec<MainTargetFailure> {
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

        // Always read the build record so we can validate the failing build's
        // own timestamp rather than relying on wait-row lifecycle timestamps.
        let Ok(Ok(Some(build))) = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_build_record()).await else {
            return Vec::new();
        };
        let build_created_epoch = parse_rfc3339_epoch(build.created_at.as_deref());

        let selected_jobs: Vec<(String, Option<i64>)> =
            if let Some(job_id) = boss_github::parse_provider_job_id(provider, url) {
                let job_epoch = build
                    .job(&job_id)
                    .and_then(|j| {
                        parse_rfc3339_epoch(j.finished_at.as_deref())
                            .or_else(|| parse_rfc3339_epoch(j.started_at.as_deref()))
                    })
                    .or(build_created_epoch);
                vec![(job_id, job_epoch)]
            } else {
                build
                    .jobs
                    .into_iter()
                    .filter(|job| {
                        job.is_script()
                            && !job.retry.superseded
                            && boss_ci_log_reader::is_terminal_failure_state(&job.outcome.state)
                    })
                    .take(MAX_MAIN_LOGS_PER_CHECK)
                    .map(|job| {
                        let job_epoch = parse_rfc3339_epoch(job.finished_at.as_deref())
                            .or_else(|| parse_rfc3339_epoch(job.started_at.as_deref()))
                            .or(build_created_epoch);
                        (job.id, job_epoch)
                    })
                    .collect()
            };

        for (job_id, failed_at_epoch) in selected_jobs {
            if failed_at_epoch.is_none() {
                continue;
            }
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
                        MainTargetFailure::builder()
                            .target(&target)
                            .check_name(&wait.check_name)
                            .url(url)
                            .commit_sha(&wait.failing_main_sha)
                            .summary(format!(
                                "`{target}` failed in main build `{short_sha}` for check `{}` ({url})",
                                wait.check_name
                            ))
                            .maybe_failed_at_epoch(failed_at_epoch)
                            .build(),
                    );
                }
            }
        }
        evidence
    }

    async fn commits_share_pr_lineage(&self, repo_slug: &str, self_head: &str, other_head: &str) -> Option<bool> {
        if cfg!(test) {
            return None;
        }
        let status = tokio::time::timeout(
            PROVIDER_CALL_TIMEOUT,
            boss_github::compare::gh_compare_jq(repo_slug, self_head, other_head, ".status"),
        )
        .await
        .ok()?
        .ok()?;
        match status.trim().trim_matches('"') {
            "diverged" => Some(false),
            "ahead" | "behind" | "identical" => Some(true),
            _ => None,
        }
    }
    async fn patches_are_independent(&self, pr: &str, other: &CandidateRemediation, heads: &[&str]) -> Option<bool> {
        if cfg!(test) {
            return None;
        }
        tokio::time::timeout(PROVIDER_CALL_TIMEOUT, independent_patch_files(pr, other, heads))
            .await
            .ok()
            .flatten()
    }
}

/// GitHub caps compare inventories at this many files; reaching the cap means
/// the inventory is truncated, so independence is unknown.
const COMPARE_INVENTORY_CAP: usize = 300;

/// Require a default-branch PR at the exact failed head and disjoint authored
/// file sets from the same immutable default-branch snapshot. GitHub caps compare
/// inventories at 300 files; reaching the cap is unknown, never independence.
async fn independent_patch_files(pr: &str, other: &CandidateRemediation, heads: &[&str]) -> Option<bool> {
    let repo = same_repo(pr, &other.pr_url)?;
    let endpoint = format!("repos/{repo}");
    let default_branch = boss_github::gh_runner::run_gh(
        &["api", &endpoint, "--jq", ".default_branch"],
        "read repository default branch",
    )
    .await
    .ok()?;
    let default_branch = default_branch.trim().to_owned();
    let metadata = boss_github::pr_files::fetch_pr_view_json(&other.pr_url, "baseRefName,headRefOid")
        .await
        .ok()?;
    let other_head = normalize_trigger_sha(&other.head_sha_at_trigger);
    if default_branch.is_empty() || default_branch == "null" {
        return None;
    }
    if metadata.get("baseRefName").and_then(serde_json::Value::as_str) != Some(default_branch.as_str())
        || metadata.get("headRefOid").and_then(serde_json::Value::as_str) != Some(other_head)
    {
        return Some(false);
    }
    let branch_endpoint = format!("repos/{repo}/branches/{default_branch}");
    let main_sha = boss_github::gh_runner::run_gh(
        &["api", &branch_endpoint, "--jq", ".commit.sha"],
        "read default branch head",
    )
    .await
    .ok()?;
    let main_sha = main_sha.trim();
    if main_sha.is_empty() || main_sha == "null" {
        return None;
    }
    let other_files = contribution_files(&repo, main_sha, other_head).await;
    let mut self_file_sets = Vec::with_capacity(heads.len());
    for head in heads {
        self_file_sets.push(contribution_files(&repo, main_sha, head).await);
    }
    decide_patch_independence(
        &default_branch,
        &metadata,
        other_head,
        other_files.as_ref(),
        &self_file_sets,
    )
}

/// Pure patch-independence decision from the default branch name, the other
/// PR's metadata (`baseRefName`, `headRefOid`), the other PR's authored file
/// set, and the authored file sets of this PR's approved and repaired heads.
///
/// `None` for any file-set entry means the compare inventory was unknown or
/// truncated; the decision then fails closed. `Some(false)` when the other PR
/// is not based on the default branch, is no longer at the failed head, or
/// overlaps any of this PR's file sets (including renamed paths).
fn decide_patch_independence(
    default_branch: &str,
    metadata: &serde_json::Value,
    other_head: &str,
    other_files: Option<&BTreeSet<String>>,
    self_file_sets: &[Option<BTreeSet<String>>],
) -> Option<bool> {
    let default_branch = default_branch.trim();
    if default_branch.is_empty() || default_branch == "null" {
        return None;
    }
    if metadata.get("baseRefName").and_then(serde_json::Value::as_str) != Some(default_branch)
        || metadata.get("headRefOid").and_then(serde_json::Value::as_str) != Some(other_head)
    {
        return Some(false);
    }
    let other_files = other_files?;
    if self_file_sets.is_empty() {
        return None;
    }
    for files in self_file_sets {
        let files = files.as_ref()?;
        if !files.is_disjoint(other_files) {
            return Some(false);
        }
    }
    Some(true)
}

/// Parse the GitHub compare `files` JSON into the set of authored paths,
/// including each file's `previous_filename` for renames. An inventory at or
/// above [`COMPARE_INVENTORY_CAP`], or malformed JSON, is unknown (`None`).
fn parse_compare_file_paths(raw: &str) -> Option<BTreeSet<String>> {
    let files: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
    if files.len() >= COMPARE_INVENTORY_CAP {
        return None;
    }
    let mut paths = BTreeSet::new();
    for file in files {
        paths.insert(file.get("filename")?.as_str()?.to_owned());
        if let Some(previous) = file.get("previous_filename") {
            paths.insert(previous.as_str()?.to_owned());
        }
    }
    Some(paths)
}

async fn contribution_files(repo: &str, main: &str, head: &str) -> Option<BTreeSet<String>> {
    let raw = boss_github::compare::gh_compare_jq(repo, main, head, ".files")
        .await
        .ok()?;
    parse_compare_file_paths(&raw)
}

/// Strip merge-queue / trunk trigger prefixes from a remediation trigger head.
pub fn normalize_trigger_sha(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("mq:")
        .or_else(|| trimmed.strip_prefix("trunk:"))
        .unwrap_or(trimmed)
}

/// Extract failing test target labels (`FAIL` or `TIMEOUT`, excluding `FLAKY`
/// and `BUILD_ERROR`) and any observed build numbers from one engine-stored
/// `ci_remediations` row.
fn extract_targets_and_builds(rem: &CandidateRemediation) -> (Vec<(String, String)>, BTreeSet<String>) {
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

/// Render names as a comma-separated list of inline-code spans.
pub fn format_list(items: &[String]) -> String {
    items.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ")
}

fn same_repo(pr_url_a: &str, pr_url_b: &str) -> Option<String> {
    let repo_a = boss_github::pr_url::repo_from_pr_url(pr_url_a)?;
    let repo_b = boss_github::pr_url::repo_from_pr_url(pr_url_b)?;
    repo_a.eq_ignore_ascii_case(repo_b).then(|| repo_a.to_owned())
}

/// Evaluate Conditions 1 and 2 for an out-of-scope repair escalation without
/// touching the database.
pub async fn evaluate_broken_main_evidence(
    input: &BrokenMainEvaluationInput<'_>,
    probe: &dyn MainTestEvidenceProbe,
) -> BrokenMainEligibility {
    // Condition 2: the repair must respond to a failing test target on this PR.
    if input.self_remediations.is_empty() {
        return BrokenMainEligibility::NotMet {
            detail: format!(
                "Condition 2 not met: no CI failure on this PR preceded this repair, so out-of-scope edits ({}) do not qualify as a broken-main test fix. Review these changes before requesting the merge again.",
                format_list(input.out_of_scope_files)
            ),
        };
    }

    let mut self_targets = BTreeSet::new();
    let mut self_builds = BTreeSet::new();
    let mut self_checks = BTreeSet::new();
    let mut reference_epoch = input.self_remediations.iter().map(|r| r.created_at).max().unwrap_or(0);
    if reference_epoch <= 0 {
        reference_epoch = input.now_epoch;
    }
    for rem in input.self_remediations {
        let (targets, builds) = extract_targets_and_builds(rem);
        for (label, _) in targets {
            self_targets.insert(label);
        }
        self_builds.extend(builds);
        self_checks.extend(check_names_from_json(&rem.failed_checks));
    }
    if self_targets.is_empty() {
        return BrokenMainEligibility::NotMet {
            detail: format!(
                "Condition 2 not met: no specific failing test target was recorded on this PR before the repair (check-level failures, FLAKY retries, and build errors do not qualify; out-of-scope files: {}). Review these changes before requesting the merge again.",
                format_list(input.out_of_scope_files)
            ),
        };
    }

    let candidate_targets: Vec<String> = self_targets.iter().cloned().collect();
    let mut evidence_by_target: BTreeMap<String, Vec<BrokenMainEvidenceRecord>> = BTreeMap::new();
    let self_repo = boss_github::pr_url::repo_from_pr_url(input.pr_url);
    let self_heads: Vec<&str> = {
        let mut heads = Vec::new();
        let repaired = input.repaired_head.trim();
        if !repaired.is_empty() {
            heads.push(repaired);
        }
        let approved = input.approved_head.trim();
        if !approved.is_empty() && approved != repaired {
            heads.push(approved);
        }
        heads
    };

    // Condition 1a: other PRs in the same repository that do not share commit
    // lineage with this PR.
    for rem in input.other_remediations {
        let Some(repo_slug) = same_repo(input.pr_url, &rem.pr_url) else {
            continue;
        };
        let other_sha = normalize_trigger_sha(&rem.head_sha_at_trigger);
        if other_sha.is_empty() || self_heads.contains(&other_sha) {
            continue;
        }
        let (targets, builds) = extract_targets_and_builds(rem);
        if builds.iter().any(|bn| self_builds.contains(bn)) {
            continue;
        }
        let matching_targets: Vec<(String, String)> = targets
            .into_iter()
            .filter(|(label, _)| self_targets.contains(label))
            .collect();
        if matching_targets.is_empty() {
            continue;
        }
        // Fail closed: require explicit `Some(false)` (neither commit is an
        // ancestor of the other) against both repaired and approved heads.
        let mut independent = true;
        for self_head in &self_heads {
            match probe.commits_share_pr_lineage(&repo_slug, self_head, other_sha).await {
                Some(false) => {}
                Some(true) | None => {
                    independent = false;
                    break;
                }
            }
        }
        if !independent || probe.patches_are_independent(input.pr_url, rem, &self_heads).await != Some(true) {
            continue;
        }
        let short_sha = other_sha.get(..7).unwrap_or(other_sha);
        let first_check = check_names_from_json(&rem.failed_checks).into_iter().next();
        for (label, job_url) in matching_targets {
            let entry = evidence_by_target.entry(label.clone()).or_default();
            if entry.iter().any(|e| e.commit_sha.as_deref() == Some(other_sha)) {
                continue;
            }
            let url = if !job_url.is_empty() {
                job_url
            } else {
                rem.pr_url.clone()
            };
            entry.push(
                BrokenMainEvidenceRecord::builder()
                    .target(&label)
                    .source(BrokenMainEvidenceKind::OtherPr)
                    .maybe_check_name(first_check.clone())
                    .url(&url)
                    .commit_sha(other_sha)
                    .summary(format!(
                        "`{label}` failed on PR #{} (`{short_sha}`) ({url})",
                        rem.pr_number
                    ))
                    .build(),
            );
        }
    }

    // Condition 1b: main builds referenced by ci_main_red_waits.
    // - Probe only for candidate tests that still lack evidence.
    // - Skip waits for unrelated checks when this PR's failing check names are known.
    // - Probe each build URL at most once.
    // - Reject evidence whose build timestamp is unknown or outside the window.
    let mut check_level_only_main_checks = BTreeSet::new();
    let mut remaining_targets: Vec<String> = self_targets
        .iter()
        .filter(|t| !evidence_by_target.contains_key(*t))
        .cloned()
        .collect();
    if self_repo.is_some() && !remaining_targets.is_empty() {
        let mut seen_urls = BTreeSet::new();
        for wait in input.main_waits {
            if remaining_targets.is_empty() {
                break;
            }
            if !self_checks.is_empty() && !self_checks.contains(&wait.check_name) {
                continue;
            }
            check_level_only_main_checks.insert(wait.check_name.clone());
            let Some(url) = wait
                .failing_main_build_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if !seen_urls.insert(url.to_owned()) {
                continue;
            }
            let found = probe.failing_targets_for_main_wait(wait, &remaining_targets).await;
            for item in found {
                let Some(failed_at) = item.failed_at_epoch else {
                    continue;
                };
                if (failed_at - reference_epoch).abs() > EVIDENCE_WINDOW_SECS {
                    continue;
                }
                if !self_targets.contains(&item.target) {
                    continue;
                }
                evidence_by_target.entry(item.target.clone()).or_default().push(
                    BrokenMainEvidenceRecord::builder()
                        .target(&item.target)
                        .source(BrokenMainEvidenceKind::MainBuild)
                        .check_name(&item.check_name)
                        .url(&item.url)
                        .commit_sha(&item.commit_sha)
                        .summary(&item.summary)
                        .build(),
                );
            }
            remaining_targets.retain(|t| !evidence_by_target.contains_key(t));
        }
    }

    if evidence_by_target.is_empty() {
        let detail = if !check_level_only_main_checks.is_empty() {
            let checks: Vec<String> = check_level_only_main_checks.into_iter().collect();
            format!(
                "Condition 1 not met: main only has check-level failure evidence ({}), not recent test-level evidence that {} failed. Whole-check status alone does not qualify (out-of-scope files: {}). Review these changes before requesting the merge again.",
                format_list(&checks),
                format_list(&candidate_targets),
                format_list(input.out_of_scope_files),
            )
        } else {
            format!(
                "Condition 1 not met: no engine evidence was found that {} failed in a main build or an independent PR build close in time to the repair (out-of-scope files: {}). Review these changes before requesting the merge again.",
                format_list(&candidate_targets),
                format_list(input.out_of_scope_files),
            )
        };
        return BrokenMainEligibility::NotMet { detail };
    }

    let matched_tests: Vec<String> = evidence_by_target.keys().cloned().collect();
    let evidence: Vec<BrokenMainEvidenceRecord> = evidence_by_target.into_values().flatten().collect();
    BrokenMainEligibility::Qualified {
        matched_tests,
        evidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const PR: &str = "https://github.com/spinyfin/mono/pull/100";
    const OTHER_PR: &str = "https://github.com/spinyfin/mono/pull/101";
    const FOREIGN_PR: &str = "https://github.com/other-org/other-repo/pull/102";
    const APPROVED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const FIXED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const OTHER_SHA: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const TEST_LABEL: &str = "//tools/boss/engine/core:flaky_example_test";
    const NOW: i64 = 1_790_000_000;

    fn fail_json(label: &str, status: &str, build_num: &str) -> String {
        serde_json::json!({
            "ok": true,
            "jobs": [{
                "name": "bazel-build-test",
                "conclusion": "FAILURE",
                "url": format!("https://buildkite.com/spinyfin/mono/builds/{build_num}#job-{build_num}"),
                "provider": "buildkite",
                "targets": [{ "label": label, "status": status }],
                "context": { "build_number": build_num }
            }]
        })
        .to_string()
    }

    fn self_rem(label: &str, status: &str) -> CandidateRemediation {
        CandidateRemediation::builder()
            .pr_url(PR)
            .pr_number(100)
            .head_sha_at_trigger(APPROVED)
            .failed_checks(r#"[{"name":"bazel-build-test"}]"#)
            .failure_detail(fail_json(label, status, "5001"))
            .created_at(NOW)
            .build()
    }

    fn other_rem(pr_url: &str, sha: &str, label: &str, status: &str) -> CandidateRemediation {
        CandidateRemediation::builder()
            .pr_url(pr_url)
            .pr_number(101)
            .head_sha_at_trigger(sha)
            .failed_checks(r#"[{"name":"bazel-build-test"}]"#)
            .failure_detail(fail_json(label, status, "5002"))
            .created_at(NOW)
            .build()
    }

    struct RecordingProbe {
        main_results: Vec<MainTargetFailure>,
        lineage: Option<bool>,
        patches_independent: Option<bool>,
        probed_urls: Mutex<Vec<String>>,
    }

    impl RecordingProbe {
        fn new(main_results: Vec<MainTargetFailure>, lineage: Option<bool>) -> Self {
            Self {
                main_results,
                lineage,
                patches_independent: Some(true),
                probed_urls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl MainTestEvidenceProbe for RecordingProbe {
        async fn failing_targets_for_main_wait(
            &self,
            wait: &CandidateMainWait,
            candidate_targets: &[String],
        ) -> Vec<MainTargetFailure> {
            self.probed_urls
                .lock()
                .unwrap()
                .push(wait.failing_main_build_url.clone().unwrap_or_default());
            self.main_results
                .iter()
                .filter(|r| candidate_targets.contains(&r.target))
                .cloned()
                .collect()
        }

        async fn commits_share_pr_lineage(&self, _repo: &str, _a: &str, _b: &str) -> Option<bool> {
            self.lineage
        }
        async fn patches_are_independent(
            &self,
            _pr: &str,
            _other: &CandidateRemediation,
            _heads: &[&str],
        ) -> Option<bool> {
            self.patches_independent
        }
    }

    #[tokio::test]
    async fn stacked_or_unknown_lineage_other_pr_does_not_qualify() {
        let files = vec!["tools/boss/engine/core/src/other_test.rs".to_owned()];
        let self_rems = vec![self_rem(TEST_LABEL, "FAIL")];
        let other_rems = vec![other_rem(OTHER_PR, OTHER_SHA, TEST_LABEL, "FAIL")];
        let input = BrokenMainEvaluationInput {
            pr_url: PR,
            approved_head: APPROVED,
            repaired_head: FIXED,
            out_of_scope_files: &files,
            self_remediations: &self_rems,
            other_remediations: &other_rems,
            main_waits: &[],
            now_epoch: NOW,
        };

        for lineage in [Some(true), None] {
            let probe = RecordingProbe::new(vec![], lineage);
            match evaluate_broken_main_evidence(&input, &probe).await {
                BrokenMainEligibility::NotMet { detail } => {
                    assert!(detail.contains("Condition 1 not met"), "{detail}");
                }
                BrokenMainEligibility::Qualified { .. } => panic!("lineage={lineage:?} must not qualify"),
            }
        }

        // Cross-repo PR must also be ignored even when lineage returns Some(false).
        let foreign = vec![other_rem(FOREIGN_PR, OTHER_SHA, TEST_LABEL, "FAIL")];
        let foreign_input = BrokenMainEvaluationInput {
            other_remediations: &foreign,
            ..input
        };
        let probe = RecordingProbe::new(vec![], Some(false));
        assert!(matches!(
            evaluate_broken_main_evidence(&foreign_input, &probe).await,
            BrokenMainEligibility::NotMet { .. }
        ));

        // A child stacked on an earlier rewritten head is diverged at both
        // current heads, but its patch still overlaps this PR's contribution.
        for patches_independent in [Some(false), None] {
            let mut probe = RecordingProbe::new(vec![], Some(false));
            probe.patches_independent = patches_independent;
            let BrokenMainEligibility::NotMet { detail } = evaluate_broken_main_evidence(&input, &probe).await else {
                panic!("rewritten stacked child must not qualify");
            };
            assert!(detail.contains("Condition 1 not met"), "{detail}");
        }

        // Independent same-repo PR qualifies.
        let probe = RecordingProbe::new(vec![], Some(false));
        assert!(matches!(
            evaluate_broken_main_evidence(&input, &probe).await,
            BrokenMainEligibility::Qualified { .. }
        ));
    }

    fn path_set(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|p| (*p).to_owned()).collect()
    }

    fn metadata(base: &str, head: &str) -> serde_json::Value {
        serde_json::json!({ "baseRefName": base, "headRefOid": head })
    }

    #[test]
    fn independent_patch_decision_requires_default_branch_and_failed_head() {
        let other_files = path_set(&["crates/a/src/lib.rs"]);
        let self_files = vec![Some(path_set(&["crates/b/src/lib.rs"]))];

        let main_meta = metadata("main", OTHER_SHA);
        assert_eq!(
            decide_patch_independence("main", &main_meta, OTHER_SHA, Some(&other_files), &self_files),
            Some(true)
        );
        // A non-default base branch is never independent evidence.
        assert_eq!(
            decide_patch_independence(
                "main",
                &metadata("feature/stacked-child", OTHER_SHA),
                OTHER_SHA,
                Some(&other_files),
                &self_files,
            ),
            Some(false)
        );
        // The other PR must still be at the exact failed head.
        assert_eq!(
            decide_patch_independence(
                "main",
                &metadata("main", "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"),
                OTHER_SHA,
                Some(&other_files),
                &self_files,
            ),
            Some(false)
        );
        // Unknown default-branch name fails closed.
        assert_eq!(
            decide_patch_independence("", &main_meta, OTHER_SHA, Some(&other_files), &self_files),
            None
        );
        assert_eq!(
            decide_patch_independence("null", &main_meta, OTHER_SHA, Some(&other_files), &self_files),
            None
        );
    }

    #[test]
    fn independent_patch_decision_checks_both_heads_and_renames() {
        let other_files = path_set(&["tools/boss/engine/core/src/target_test.rs"]);
        let approved_files = path_set(&["tools/boss/engine/core/src/other_test.rs"]);
        let repaired_files = path_set(&["tools/boss/engine/core/src/repair_test.rs"]);
        let main_meta = metadata("main", OTHER_SHA);

        // Disjoint from both approved and repaired heads qualifies.
        assert_eq!(
            decide_patch_independence(
                "main",
                &main_meta,
                OTHER_SHA,
                Some(&other_files),
                &[Some(approved_files.clone()), Some(repaired_files.clone())],
            ),
            Some(true)
        );
        // Overlap with either head disqualifies, including a child carrying an
        // earlier rewritten version of this PR's file.
        assert_eq!(
            decide_patch_independence(
                "main",
                &main_meta,
                OTHER_SHA,
                Some(&other_files),
                &[
                    Some(path_set(&["tools/boss/engine/core/src/target_test.rs"])),
                    Some(repaired_files.clone()),
                ],
            ),
            Some(false)
        );
        assert_eq!(
            decide_patch_independence(
                "main",
                &main_meta,
                OTHER_SHA,
                Some(&other_files),
                &[
                    Some(approved_files.clone()),
                    Some(path_set(&["tools/boss/engine/core/src/target_test.rs"])),
                ],
            ),
            Some(false)
        );

        // A rename overlap is detected through the old path carried in
        // `previous_filename`.
        let renamed_other = parse_compare_file_paths(
            r#"[{"filename":"tools/boss/engine/core/src/new_test.rs","previous_filename":"tools/boss/engine/core/src/target_test.rs"}]"#,
        )
        .expect("rename inventory parses");
        assert!(renamed_other.contains("tools/boss/engine/core/src/new_test.rs"));
        assert!(renamed_other.contains("tools/boss/engine/core/src/target_test.rs"));
        assert_eq!(
            decide_patch_independence(
                "main",
                &main_meta,
                OTHER_SHA,
                Some(&renamed_other),
                &[Some(other_files)]
            ),
            Some(false)
        );
    }

    #[test]
    fn truncated_or_unknown_compare_inventory_fails_closed() {
        let at_cap: Vec<serde_json::Value> = (0..COMPARE_INVENTORY_CAP)
            .map(|i| serde_json::json!({ "filename": format!("src/file_{i}.rs") }))
            .collect();
        let at_cap_json = serde_json::to_string(&at_cap).unwrap();
        assert_eq!(parse_compare_file_paths(&at_cap_json), None);
        assert_eq!(parse_compare_file_paths("not json"), None);

        let below_cap: Vec<serde_json::Value> = (0..COMPARE_INVENTORY_CAP - 1)
            .map(|i| serde_json::json!({ "filename": format!("src/file_{i}.rs") }))
            .collect();
        let below_cap_json = serde_json::to_string(&below_cap).unwrap();
        assert_eq!(
            parse_compare_file_paths(&below_cap_json).unwrap().len(),
            COMPARE_INVENTORY_CAP - 1
        );

        let other_files = path_set(&["crates/a/src/lib.rs"]);
        let self_files = vec![Some(path_set(&["crates/b/src/lib.rs"]))];
        let main_meta = metadata("main", OTHER_SHA);
        // Unknown other inventory, unknown self inventory, and no heads all fail closed.
        assert_eq!(
            decide_patch_independence("main", &main_meta, OTHER_SHA, None, &self_files),
            None
        );
        assert_eq!(
            decide_patch_independence("main", &main_meta, OTHER_SHA, Some(&other_files), &[None]),
            None
        );
        assert_eq!(
            decide_patch_independence("main", &main_meta, OTHER_SHA, Some(&other_files), &[]),
            None
        );
    }

    #[tokio::test]
    async fn stale_or_undated_main_build_does_not_qualify() {
        let files = vec!["tools/boss/engine/core/src/other_test.rs".to_owned()];
        let self_rems = vec![self_rem(TEST_LABEL, "FAIL")];
        let waits = vec![
            CandidateMainWait::builder()
                .check_name("bazel-build-test")
                .failing_main_sha("dddddddddddddddddddddddddddddddddddddddd")
                .failing_main_build_url("https://buildkite.com/spinyfin/mono/builds/999#j1")
                .build(),
        ];
        let input = BrokenMainEvaluationInput {
            pr_url: PR,
            approved_head: APPROVED,
            repaired_head: FIXED,
            out_of_scope_files: &files,
            self_remediations: &self_rems,
            other_remediations: &[],
            main_waits: &waits,
            now_epoch: NOW,
        };

        // Old build (outside 24h window) and undated build (None) both fail closed.
        for ts in [Some(NOW - EVIDENCE_WINDOW_SECS - 60), None] {
            let probe = RecordingProbe::new(
                vec![
                    MainTargetFailure::builder()
                        .target(TEST_LABEL)
                        .check_name("bazel-build-test")
                        .url("https://buildkite.com/spinyfin/mono/builds/999#j1")
                        .commit_sha("dddddddddddddddddddddddddddddddddddddddd")
                        .summary("old failure")
                        .maybe_failed_at_epoch(ts)
                        .build(),
                ],
                Some(false),
            );
            assert!(matches!(
                evaluate_broken_main_evidence(&input, &probe).await,
                BrokenMainEligibility::NotMet { .. }
            ));
        }
    }

    #[tokio::test]
    async fn main_probe_skips_unrelated_checks_dedups_urls_and_stops_when_covered() {
        let files = vec!["tools/boss/engine/core/src/other_test.rs".to_owned()];
        let self_rems = vec![self_rem(TEST_LABEL, "FAIL")];
        let waits = vec![
            CandidateMainWait::builder()
                .check_name("unrelated-lint")
                .failing_main_sha("1111111111111111111111111111111111111111")
                .failing_main_build_url("https://buildkite.com/spinyfin/mono/builds/100#j1")
                .build(),
            CandidateMainWait::builder()
                .check_name("bazel-build-test")
                .failing_main_sha("2222222222222222222222222222222222222222")
                .failing_main_build_url("https://buildkite.com/spinyfin/mono/builds/200#j1")
                .build(),
            // Duplicate URL must not be probed again.
            CandidateMainWait::builder()
                .check_name("bazel-build-test")
                .failing_main_sha("2222222222222222222222222222222222222222")
                .failing_main_build_url("https://buildkite.com/spinyfin/mono/builds/200#j1")
                .build(),
            // Extra wait after candidate is already evidenced must not be probed.
            CandidateMainWait::builder()
                .check_name("bazel-build-test")
                .failing_main_sha("3333333333333333333333333333333333333333")
                .failing_main_build_url("https://buildkite.com/spinyfin/mono/builds/300#j1")
                .build(),
        ];
        let probe = RecordingProbe::new(
            vec![
                MainTargetFailure::builder()
                    .target(TEST_LABEL)
                    .check_name("bazel-build-test")
                    .url("https://buildkite.com/spinyfin/mono/builds/200#j1")
                    .commit_sha("2222222222222222222222222222222222222222")
                    .summary("recent main failure")
                    .failed_at_epoch(NOW - 300)
                    .build(),
            ],
            Some(false),
        );
        let input = BrokenMainEvaluationInput {
            pr_url: PR,
            approved_head: APPROVED,
            repaired_head: FIXED,
            out_of_scope_files: &files,
            self_remediations: &self_rems,
            other_remediations: &[],
            main_waits: &waits,
            now_epoch: NOW,
        };
        assert!(matches!(
            evaluate_broken_main_evidence(&input, &probe).await,
            BrokenMainEligibility::Qualified { .. }
        ));
        assert_eq!(
            *probe.probed_urls.lock().unwrap(),
            vec!["https://buildkite.com/spinyfin/mono/builds/200#j1".to_owned()]
        );
    }

    #[tokio::test]
    async fn flaky_only_self_remediation_does_not_qualify() {
        let files = vec!["tools/boss/engine/core/src/other_test.rs".to_owned()];
        let self_rems = vec![self_rem(TEST_LABEL, "FLAKY")];
        let other_rems = vec![other_rem(OTHER_PR, OTHER_SHA, TEST_LABEL, "FAIL")];
        let probe = RecordingProbe::new(vec![], Some(false));
        let input = BrokenMainEvaluationInput {
            pr_url: PR,
            approved_head: APPROVED,
            repaired_head: FIXED,
            out_of_scope_files: &files,
            self_remediations: &self_rems,
            other_remediations: &other_rems,
            main_waits: &[],
            now_epoch: NOW,
        };
        match evaluate_broken_main_evidence(&input, &probe).await {
            BrokenMainEligibility::NotMet { detail } => {
                assert!(detail.contains("Condition 2 not met"), "{detail}");
            }
            BrokenMainEligibility::Qualified { .. } => panic!("FLAKY-only remediation must not qualify"),
        }
    }
}
