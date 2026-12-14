//! Automatic-merge observation, immutable evidence capture, deterministic
//! eligibility, head-bound admission/submission, live kill switch, and
//! restart/observation reconciliation.
//!
//! # Safety invariants
//! - `automatic_merge_intent` defaults OFF and is checked live before admission
//!   and before/after external submission.
//! - Repository policy (`BOSS_AUTO_MERGE.json`) is read live from the default
//!   branch HEAD; stale/cached policy copies never authorize a merge.
//! - GitHub automatic submissions NEVER arm GitHub auto-merge
//!   (`enablePullRequestAutoMerge` / `gh pr merge --auto`). They submit only
//!   after required checks pass on the reviewed head via
//!   `enqueuePullRequest(expectedHeadOid)` (or direct head-pinned squash merge
//!   when no merge queue exists).
//! - Trunk automatic submissions require the Boss-owned per-head authorization
//!   gate (`boss/auto-merge-head-authorization`) as a required check on the
//!   target branch, approve by default, deny replacement heads while active or
//!   cancelling, and reset to approve-everything on confirmed cancellation or
//!   kill switch.
//! - Every dequeue/eviction/head move/writer start is final for that head.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use boss_auto_merge_policy::{
    Category, Change, ChangedFile, Effort, Evaluation, FileKind, Input, Inventory, Mode, Policy, Reason, Repair,
    RootKind, Verdict,
};
use boss_engine_design_docs::DesignDocsService;
use boss_event_bus::{Event, EventBus};
use boss_execution_contracts::ExecutionPublisher;
use boss_feature_flags::{AUTOMATIC_MERGE_INTENT_FLAG, FeatureFlagsStore};
use boss_github::gh_runner::{
    AUTO_MERGE_AUTH_GATE_CONTEXT, CommandGhRunner, GhRunner, PrMergeQueueSnapshot, branch_requires_status_check,
    post_commit_status, pr_merge_queue_snapshot, read_commit_status_state,
};
use boss_github::pr_url::{canonical_pr_url, parse_pr_url_parts};
use boss_observation_contracts::{
    OpenPrCiStatus, OpenPrMergeability, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};
use boss_protocol::CreateAttentionItemInput;
use sha2::{Digest, Sha256};

use crate::coordinator_guidance::{
    AUTO_MERGE_POLICY_FETCH_BUDGET, AutoMergePolicyLoad, FreshAutoMergePolicy, load_fresh_auto_merge_policy,
};
use crate::merge_mechanism::MergeMechanism;
use crate::merge_when_ready::{DirectMergeExecutor, MergeNotAnswered};
use crate::work::{
    AUTO_MERGE_EVENT_DISARMED, AUTO_MERGE_EVENT_SUBMISSION_ATTEMPTED, AUTO_MERGE_EVENT_SUBMISSION_FAILED,
    AUTO_MERGE_EVENT_SUBMISSION_UNCERTAIN, AUTO_MERGE_MODE_ENFORCE, AUTO_MERGE_MODE_OBSERVE,
    AUTO_MERGE_STATUS_ACCEPTED, AUTO_MERGE_STATUS_ARMED, AUTO_MERGE_STATUS_MERGED, AUTO_MERGE_VERDICT_DECLINE,
    AUTO_MERGE_VERDICT_PROPOSE, AcceptAutoMergeInput, AutoMergeAccept, AutoMergeAcceptError, AutoMergeCurrent,
    AutoMergeDecision, AutoMergeReadinessFacts, GithubMergeIntentInsertInput, PendingMergeCheck,
    RecordAutoMergeDecisionInput, RevokedAutoMerge, TrunkMergeIntentInsertInput, WorkDb,
};

/// Attention kind filed when the per-head authorization gate cannot be
/// published or repaired during startup/active reconciliation.
pub use boss_engine_storage_values::attention_kinds::AUTO_MERGE_AUTH_GATE_FAILED_ATTENTION_KIND as AUTO_MERGE_GATE_FAILURE_ATTENTION_KIND;

// ── Immutable evidence capture ───────────────────────────────────────────────

/// Per-file diff metadata extracted from the immutable PR unified diff.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CapturedFileEvidence {
    pub path: String,
    pub previous_path: Option<String>,
    pub change: Change,
    pub kind: FileKind,
    pub additions: u64,
    pub deletions: u64,
    pub patch_complete: bool,
    pub patch: Option<String>,
}

/// Complete, immutable PR evidence bundle bound to exact `(base_sha, head_sha)`
/// verified identical before and after paginated inventory + diff capture.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CapturedPrEvidence {
    pub pr_url: String,
    pub owner_repo: String,
    pub pr_number: u64,
    pub base_sha: String,
    pub head_sha: String,
    pub diff_digest: String,
    pub complete: bool,
    pub reported_files: u64,
    pub files: Vec<CapturedFileEvidence>,
}

impl CapturedPrEvidence {
    pub fn to_policy_inventory(&self) -> Inventory {
        Inventory {
            complete: self.complete,
            reported_files: self.reported_files,
            files: self
                .files
                .iter()
                .map(|file| {
                    ChangedFile::builder()
                        .path(&file.path)
                        .maybe_previous_path(file.previous_path.clone())
                        .change(file.change)
                        .kind(file.kind)
                        .additions(file.additions)
                        .deletions(file.deletions)
                        .patch_complete(file.patch_complete)
                        .build()
                })
                .collect(),
        }
    }
}

/// Captures complete PR file inventory and unified diff pinned to immutable
/// `(base_sha, head_sha)`. Injectable for deterministic unit tests.
#[async_trait]
pub trait PrEvidenceSource: Send + Sync {
    async fn capture_evidence(&self, pr_url: &str, expected_head_sha: Option<&str>) -> Result<CapturedPrEvidence>;
}

/// Production PR evidence source built over `boss_github::{pr_files, compare}`.
#[derive(Debug, Default)]
pub struct GithubPrEvidenceSource;

#[async_trait]
impl PrEvidenceSource for GithubPrEvidenceSource {
    async fn capture_evidence(&self, pr_url: &str, expected_head_sha: Option<&str>) -> Result<CapturedPrEvidence> {
        let canonical = canonical_pr_url(pr_url).context("PR URL is not a canonical GitHub pull request")?;
        let before = boss_github::pr_files::fetch_pr_comparison_metadata(&canonical).await?;
        if let Some(expected) = expected_head_sha.filter(|s| !s.is_empty())
            && before.head_sha != expected
        {
            bail!(
                "PR head moved before evidence capture (expected {expected}, observed {})",
                before.head_sha
            );
        }
        let entries = boss_github::pr_files::fetch_complete_pr_file_inventory(
            &before.base_repository,
            before.number,
            before.changed_files,
        )
        .await?;
        let diff =
            boss_github::compare::gh_compare_diff(&before.base_repository, &before.base_sha, &before.head_sha).await?;
        let after = boss_github::pr_files::fetch_pr_comparison_metadata(&canonical).await?;
        if before.head_sha != after.head_sha
            || before.base_sha != after.base_sha
            || before.changed_files != after.changed_files
            || before.base_repository != after.base_repository
        {
            bail!(
                "PR endpoints changed during evidence capture (before {}..{}, after {}..{})",
                before.base_sha,
                before.head_sha,
                after.base_sha,
                after.head_sha
            );
        }
        Ok(build_captured_evidence(
            &CapturedPrRef {
                canonical_pr_url: &canonical,
                owner_repo: &before.base_repository,
                pr_number: before.number,
                base_sha: &before.base_sha,
                head_sha: &before.head_sha,
            },
            before.changed_files,
            &entries,
            &diff,
        ))
    }
}

#[derive(Default)]
struct DiffFileMeta {
    kind: Option<FileKind>,
    patch: String,
    is_generated: bool,
}

/// Parse git unified diff sections per path to detect mode changes, symlinks,
/// submodules, binary payloads, generated markers, and full text hunks.
fn parse_unified_diff_metadata(diff: &str) -> HashMap<String, DiffFileMeta> {
    let mut sections: HashMap<String, DiffFileMeta> = HashMap::new();
    let mut current_path: Option<String> = None;
    let mut current = DiffFileMeta::default();

    let flush = |sections: &mut HashMap<String, DiffFileMeta>, path: Option<String>, meta: DiffFileMeta| {
        if let Some(path) = path {
            sections.insert(path, meta);
        }
    };

    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush(&mut sections, current_path.take(), std::mem::take(&mut current));
            current_path = parse_diff_git_b_path(rest);
            continue;
        }
        if current_path.is_none() {
            continue;
        }
        if line.starts_with("GIT binary patch") || (line.starts_with("Binary files ") && line.ends_with(" differ")) {
            current.kind = Some(FileKind::Binary);
        } else if line.starts_with("old mode ") || line.starts_with("new mode ") {
            let mode = line.split_whitespace().last().unwrap_or("");
            current.kind = Some(match mode {
                "120000" => FileKind::Symlink,
                "160000" => FileKind::Submodule,
                _ => FileKind::ModeChanged,
            });
        } else if let Some(mode) = line
            .strip_prefix("new file mode ")
            .or_else(|| line.strip_prefix("deleted file mode "))
        {
            match mode.trim() {
                "120000" => current.kind = Some(FileKind::Symlink),
                "160000" => current.kind = Some(FileKind::Submodule),
                "100644" => {}
                _ => current.kind = Some(FileKind::ModeChanged),
            }
        }
        if (line.starts_with("@@") || line.starts_with('+') || line.starts_with('-') || line.starts_with(' '))
            && !line.starts_with("+++ ")
            && !line.starts_with("--- ")
        {
            if !current.patch.is_empty() {
                current.patch.push('\n');
            }
            current.patch.push_str(line);
            if has_generated_marker(line) {
                current.is_generated = true;
            }
        }
    }
    flush(&mut sections, current_path.take(), current);
    sections
}

fn parse_diff_git_b_path(rest: &str) -> Option<String> {
    let (_, b_part) = rest.rsplit_once(" b/")?;
    let trimmed = b_part.trim().trim_matches('"');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn has_generated_marker(line: &str) -> bool {
    let lowered = line.to_ascii_lowercase();
    lowered.contains("@generated")
        || lowered.contains("do not edit")
        || lowered.contains("code generated by")
        || lowered.contains("automatically generated")
}

fn is_generated_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".pb.rs")
        || lower.ends_with(".pb.go")
        || lower.ends_with(".generated.rs")
        || lower.ends_with(".generated.ts")
        || lower.ends_with(".snap")
        || lower.contains("/generated/")
}

/// Identifying endpoints for a captured pull request diff.
#[derive(Debug, Clone, Copy)]
pub struct CapturedPrRef<'a> {
    pub canonical_pr_url: &'a str,
    pub owner_repo: &'a str,
    pub pr_number: u64,
    pub base_sha: &'a str,
    pub head_sha: &'a str,
}

pub fn build_captured_evidence(
    pr_ref: &CapturedPrRef<'_>,
    reported_files: u64,
    entries: &[boss_github::pr_files::PrFileInventoryEntry],
    unified_diff: &str,
) -> CapturedPrEvidence {
    let diff_meta = parse_unified_diff_metadata(unified_diff);
    let diff_digest = format!("sha256:{:x}", Sha256::digest(unified_diff.as_bytes()));
    let mut files = Vec::with_capacity(entries.len());

    for entry in entries {
        let change = match entry.status.as_str() {
            "added" => Change::Added,
            "modified" => Change::Modified,
            "removed" => Change::Deleted,
            "renamed" => Change::Renamed,
            _ => Change::Unknown,
        };
        let meta = diff_meta.get(&entry.filename);
        let patch = meta
            .filter(|m| !m.patch.is_empty())
            .map(|m| m.patch.clone())
            .or_else(|| entry.patch.clone());
        let patch_complete = patch.is_some();
        let kind = if let Some(explicit) = meta.and_then(|m| m.kind) {
            explicit
        } else if is_generated_path(&entry.filename)
            || meta.is_some_and(|m| m.is_generated)
            || patch.as_deref().is_some_and(has_generated_marker)
        {
            FileKind::Generated
        } else if patch.is_some() {
            FileKind::RegularText
        } else {
            FileKind::Unknown
        };
        files.push(
            CapturedFileEvidence::builder()
                .path(&entry.filename)
                .maybe_previous_path(entry.previous_filename.clone())
                .change(change)
                .kind(kind)
                .additions(entry.additions)
                .deletions(entry.deletions)
                .patch_complete(patch_complete)
                .maybe_patch(patch)
                .build(),
        );
    }

    CapturedPrEvidence::builder()
        .pr_url(pr_ref.canonical_pr_url)
        .owner_repo(pr_ref.owner_repo)
        .pr_number(pr_ref.pr_number)
        .base_sha(pr_ref.base_sha)
        .head_sha(pr_ref.head_sha)
        .diff_digest(diff_digest)
        .complete(entries.len() as u64 == reported_files)
        .reported_files(reported_files)
        .files(files)
        .build()
}

// ── Deterministic category content analyzers ─────────────────────────────────

/// Presentation-only JSON keys allowed in `dashboard_presentation` diffs.
const DASHBOARD_PRESENTATION_KEYS: &[&str] = &[
    "title",
    "description",
    "gridPos",
    "x",
    "y",
    "w",
    "h",
    "legend",
    "displayMode",
    "placement",
    "showLegend",
    "calcs",
    "unit",
    "decimals",
    "color",
    "mode",
    "fixedColor",
    "thresholds",
    "tooltip",
    "collapsed",
    "fieldConfig",
    "defaults",
    "custom",
    "options",
    "mappings",
    "overrides",
    "transparent",
    "links",
    "sortBy",
    "textSize",
    "orientation",
    "reduceOptions",
    "lineWidth",
    "fillOpacity",
    "pointSize",
    "showPoints",
    "spanNulls",
    "stacking",
    "axisLabel",
    "axisPlacement",
];

/// Keys explicitly disallowed in `dashboard_presentation` diffs because they
/// alter queries, datasources, expressions, alerts, or rules.
const DASHBOARD_FORBIDDEN_KEYS: &[&str] = &[
    "expr",
    "rawSql",
    "query",
    "targets",
    "datasource",
    "alert",
    "conditions",
    "evaluator",
    "notifications",
    "templating",
    "ruleGroup",
    "annotations",
    "for",
    "uid",
    "refId",
];

/// Verify deterministic per-category content constraints against captured diffs.
/// Always fails closed when a diff is missing or contains disallowed tokens.
pub fn verify_category_content(policy: &Policy, evidence: &CapturedPrEvidence) -> Vec<DeterministicBlocker> {
    let mut blockers = Vec::new();
    for file in &evidence.files {
        let single_inventory = Inventory {
            complete: true,
            reported_files: 1,
            files: vec![
                ChangedFile::builder()
                    .path(&file.path)
                    .maybe_previous_path(file.previous_path.clone())
                    .change(file.change)
                    .kind(file.kind)
                    .additions(file.additions)
                    .deletions(file.deletions)
                    .patch_complete(file.patch_complete)
                    .build(),
            ],
        };
        let eval = policy.evaluate_inventory(&single_inventory);
        let [category] = eval.categories.as_slice() else {
            continue;
        };
        let Some(patch) = file.patch.as_deref() else {
            blockers.push(DeterministicBlocker::CategoryContentRejected {
                path: file.path.clone(),
                reason: "missing patch content for category verification".to_owned(),
            });
            continue;
        };
        match category {
            Category::Documentation => {}
            Category::DashboardPresentation => {
                if let Err(reason) = verify_dashboard_presentation_patch(patch) {
                    blockers.push(DeterministicBlocker::CategoryContentRejected {
                        path: file.path.clone(),
                        reason,
                    });
                }
            }
            Category::SourceComments => {
                if let Err(reason) = verify_source_comments_only_patch(&file.path, patch) {
                    blockers.push(DeterministicBlocker::CategoryContentRejected {
                        path: file.path.clone(),
                        reason,
                    });
                }
            }
            Category::TestStrengthening => {
                if let Err(reason) = verify_test_strengthening_patch(patch) {
                    blockers.push(DeterministicBlocker::CategoryContentRejected {
                        path: file.path.clone(),
                        reason,
                    });
                }
            }
        }
    }
    blockers
}

fn diff_changed_lines(patch: &str) -> impl Iterator<Item = (char, &str)> {
    patch.lines().filter_map(|line| {
        if line.starts_with("+++ ") || line.starts_with("--- ") || line.starts_with("@@") {
            return None;
        }
        let mut chars = line.chars();
        let sign = chars.next()?;
        if matches!(sign, '+' | '-') {
            Some((sign, chars.as_str()))
        } else {
            None
        }
    })
}

fn verify_dashboard_presentation_patch(patch: &str) -> std::result::Result<(), String> {
    let mut saw_change = false;
    for (_, content) in diff_changed_lines(patch) {
        let trimmed = content.trim();
        if trimmed.is_empty() || matches!(trimmed, "{" | "}" | "}," | "[" | "]" | "],") {
            continue;
        }
        saw_change = true;
        if let Some(key) = extract_json_key(trimmed) {
            if DASHBOARD_FORBIDDEN_KEYS.contains(&key) {
                return Err(format!(
                    "dashboard change touches forbidden non-presentation key `{key}`"
                ));
            }
            if !DASHBOARD_PRESENTATION_KEYS.contains(&key) {
                return Err(format!("dashboard change touches non-presentation key `{key}`"));
            }
        } else {
            return Err("dashboard change includes non-keyed JSON value outside presentation keys".to_owned());
        }
    }
    if !saw_change {
        return Err("dashboard diff had no verifiable presentation changes".to_owned());
    }
    Ok(())
}

fn extract_json_key(trimmed: &str) -> Option<&str> {
    let rest = trimmed.strip_prefix('"')?;
    let (key, after) = rest.split_once('"')?;
    after.trim_start().starts_with(':').then_some(key)
}

fn verify_source_comments_only_patch(path: &str, patch: &str) -> std::result::Result<(), String> {
    let hash_comments = path.ends_with(".py")
        || path.ends_with(".bzl")
        || path.ends_with(".bazel")
        || path.ends_with(".sh")
        || path.ends_with(".yaml")
        || path.ends_with(".yml")
        || path.ends_with(".toml");
    let mut saw_comment = false;
    for (_, content) in diff_changed_lines(patch) {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Reject lint/compiler suppression directives masquerading as comments.
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("swiftlint:disable")
            || lower.contains("noqa")
            || lower.contains("clippy::")
            || lower.contains("allow(")
            || lower.starts_with("//go:")
            || lower.starts_with("#!")
        {
            return Err("source comment change modifies a directive or lint suppression".to_owned());
        }
        let is_comment = if hash_comments {
            trimmed.starts_with('#')
        } else {
            trimmed.starts_with("//")
                || trimmed.starts_with("/*")
                || trimmed.starts_with('*')
                || trimmed.starts_with("*/")
        };
        if !is_comment {
            return Err(format!("source comment diff contains non-comment token: `{trimmed}`"));
        }
        saw_comment = true;
    }
    if !saw_comment {
        return Err("source comment diff contains no comment lines".to_owned());
    }
    Ok(())
}

fn verify_test_strengthening_patch(patch: &str) -> std::result::Result<(), String> {
    for (sign, content) in diff_changed_lines(patch) {
        if sign != '+' {
            continue;
        }
        let lower = content.trim().to_ascii_lowercase();
        for forbidden in [
            "#[ignore",
            "pytest.mark.skip",
            "pytest.mark.xfail",
            "xctskip",
            ".skip(",
            "t.skip(",
            "swiftlint:disable",
            "# noqa",
        ] {
            if lower.contains(forbidden) {
                return Err(format!("test change adds forbidden skip/suppression `{forbidden}`"));
            }
        }
    }
    Ok(())
}

// ── Per-head authorization gate (Trunk & contingency) ────────────────────────

/// Boss-owned per-head GitHub commit status gate (`boss/auto-merge-head-authorization`).
///
/// Semantics:
/// - Approves by default (`success`) for ordinary PRs, human merges, and when
///   the kill switch is OFF.
/// - Required on base branch for Trunk-backed repos (where `submitPullRequest`
///   has no `expectedHeadOid`).
/// - Posts `failure` on replacement heads while an automatic submission or
///   cancellation is open, and resets to `success` once cancellation confirms
///   or the kill switch turns OFF.
#[async_trait]
pub trait AutoMergeAuthorizationGate: Send + Sync {
    async fn verify_required_on_base_branch(&self, owner_repo: &str, base_branch: &str) -> Result<bool>;
    async fn publish_approved(&self, owner_repo: &str, head_sha: &str, description: &str) -> Result<()>;
    async fn publish_denied(&self, owner_repo: &str, head_sha: &str, description: &str) -> Result<()>;
    async fn read_status(&self, owner_repo: &str, head_sha: &str) -> Result<Option<String>>;
}

/// Production authorization gate backed by `boss_github::gh_runner`.
pub struct GithubAuthorizationGate {
    runner: Arc<dyn GhRunner>,
}

impl Default for GithubAuthorizationGate {
    fn default() -> Self {
        Self {
            runner: Arc::new(CommandGhRunner),
        }
    }
}

impl GithubAuthorizationGate {
    pub fn with_runner(runner: Arc<dyn GhRunner>) -> Self {
        Self { runner }
    }
}

#[async_trait]
impl AutoMergeAuthorizationGate for GithubAuthorizationGate {
    async fn verify_required_on_base_branch(&self, owner_repo: &str, base_branch: &str) -> Result<bool> {
        branch_requires_status_check(
            self.runner.as_ref(),
            owner_repo,
            base_branch,
            AUTO_MERGE_AUTH_GATE_CONTEXT,
        )
        .await
    }

    async fn publish_approved(&self, owner_repo: &str, head_sha: &str, description: &str) -> Result<()> {
        post_commit_status(
            self.runner.as_ref(),
            owner_repo,
            head_sha,
            AUTO_MERGE_AUTH_GATE_CONTEXT,
            "success",
            description,
        )
        .await
    }

    async fn publish_denied(&self, owner_repo: &str, head_sha: &str, description: &str) -> Result<()> {
        post_commit_status(
            self.runner.as_ref(),
            owner_repo,
            head_sha,
            AUTO_MERGE_AUTH_GATE_CONTEXT,
            "failure",
            description,
        )
        .await
    }

    async fn read_status(&self, owner_repo: &str, head_sha: &str) -> Result<Option<String>> {
        read_commit_status_state(self.runner.as_ref(), owner_repo, head_sha, AUTO_MERGE_AUTH_GATE_CONTEXT).await
    }
}

// ── Trunk & GitHub live backend seams ────────────────────────────────────────

/// Live Trunk entry state observed during crash/restart reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrunkPrObservation {
    pub state: String,
    pub pr_sha: Option<String>,
}

/// Injectable Trunk submission/cancellation/lookup seam so `boss-engine-runtime`
/// stays decoupled from `boss-trunk-client` while `app` supplies the real
/// `TrunkClient` adapter.
#[async_trait]
pub trait AutoMergeTrunkBackend: Send + Sync {
    async fn submit_pull_request(&self, owner_repo: &str, pr_number: u64, target_branch: &str) -> Result<()>;
    async fn cancel_pull_request(&self, owner_repo: &str, pr_number: u64, target_branch: &str) -> Result<()>;
    async fn lookup_pull_request(
        &self,
        owner_repo: &str,
        pr_number: u64,
        target_branch: &str,
    ) -> Result<Option<TrunkPrObservation>>;
}

/// Injectable GitHub merge-queue state reader used during crash/restart
/// reconciliation of uncertain GitHub submissions.
#[async_trait]
pub trait GithubQueueStateReader: Send + Sync {
    async fn probe_merge_queue(&self, pr_url: &str) -> Result<PrMergeQueueSnapshot>;
}

#[derive(Debug, Default)]
pub struct CommandGithubQueueStateReader;

#[async_trait]
impl GithubQueueStateReader for CommandGithubQueueStateReader {
    async fn probe_merge_queue(&self, pr_url: &str) -> Result<PrMergeQueueSnapshot> {
        let (owner, repo, number) = parse_pr_url_parts(pr_url).ok_or_else(|| anyhow!("invalid PR URL: {pr_url}"))?;
        pr_merge_queue_snapshot(owner, repo, number).await
    }
}

// ── Eligibility observation & admission types ────────────────────────────────

/// Every deterministic engine or policy reason that blocks automatic merge.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeterministicBlocker {
    PolicyUnavailable { reason: String },
    PolicyMissing,
    PolicyInvalid { error: String },
    EvidenceCaptureFailed { reason: String },
    WorkItemMissing,
    NotRootItem,
    TaskNotInReview { status: String },
    TaskParkedOrDeleted,
    TaskBlocked { reason: String },
    PrUrlMismatch,
    PrNotUniquelyOwned,
    HeadMismatch { observed: String, stored: Option<String> },
    NoExactHeadCleanReview,
    LiveReviewBatchInFlight,
    UnresolvedReviewFindings,
    OpenOwnerQuestion,
    BlockingAttentionOpen,
    LiveWriterOrRevision,
    PendingRemediation,
    HumanIntentActive,
    PrVetoActive { generation: i64 },
    RepositoryHoldActive { generation: i64 },
    PrNotOpen,
    PrDraft,
    PrChangesRequested,
    PrReviewRequired,
    PrNotMergeable,
    PrCiNotGreen,
    PolicyRejected { reasons: Vec<Reason> },
    CategoryContentRejected { path: String, reason: String },
    TrunkBackendUnavailable,
    TrunkAuthorizationGateNotRequired { target_branch: String },
    TrunkAuthorizationGateUnreadable { reason: String },
    InvalidMergeMechanism { reason: String },
}

/// Complete result of read-only deterministic eligibility observation.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct EligibilityObservation {
    pub work_item_id: String,
    pub pr_url: String,
    pub head_sha: Option<String>,
    pub base_sha: Option<String>,
    pub diff_digest: Option<String>,
    pub policy_version: Option<String>,
    pub policy_digest: Option<String>,
    pub policy_bytes: Option<String>,
    pub policy_mode: Option<Mode>,
    pub categories: Vec<Category>,
    pub eligible: bool,
    pub blockers: Vec<DeterministicBlocker>,
    pub readiness: Option<AutoMergeReadinessFacts>,
    pub evidence: Option<CapturedPrEvidence>,
    pub policy_evaluation: Option<Evaluation>,
    pub mechanism: Option<MergeMechanism>,
}

/// Candidate proposal handed into the engine's admission service (by a future
/// coordinator gatekeeper or by engine tests).
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct AutomaticMergeProposal {
    pub work_item_id: String,
    pub pr_url: String,
    pub expected_head_sha: String,
    pub expected_policy_digest: String,
    pub expected_evidence_generation: i64,
    pub verdict: String,
    pub category: Option<String>,
    pub reason: String,
    pub evaluator_session_id: Option<String>,
    pub evaluator_model: Option<String>,
    pub prompt_version: Option<String>,
}

/// Outcome of calling [`AutoMergeService::admit_and_submit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomaticAdmissionOutcome {
    /// Feature flag `automatic_merge_intent` is off; nothing was admitted.
    KillSwitchDisabled,
    /// Repository policy is in `observe` mode; recorded observation decision only.
    ObservedOnly { decision_id: String },
    /// Deterministic engine/policy checks declined admission.
    Declined {
        decision_id: Option<String>,
        blockers: Vec<DeterministicBlocker>,
    },
    /// Proposal snapshot (head, policy digest, evidence generation, or control
    /// epoch) was stale when admission ran.
    Stale { reason: String },
    /// Storage CAS rejected admission (veto, hold, human intent, stale epoch).
    AdmissionRejected(AutoMergeAcceptError),
    /// Identical `(pr_url, head_sha, policy_digest, evidence_generation)` was
    /// already submitted/armed; returned idempotently without resubmitting.
    AlreadySubmitted { decision_id: String, intent_id: String },
    /// Submitted to GitHub merge queue or Trunk and durably marked `armed`.
    Armed {
        decision_id: String,
        intent_id: String,
        receipt: String,
    },
    /// Merged immediately via head-pinned direct squash merge (non-queue repo).
    MergedImmediately { decision_id: String, intent_id: String },
    /// Submission succeeded externally, but authorization was revoked mid-flight;
    /// durable cancellation (`disarm_pending` / `boss:withdraw`) was queued.
    RevokedAfterLateSuccess { decision_id: String, intent_id: String },
    /// Transport/timeout error made backend outcome uncertain; recorded
    /// `submission_uncertain` for restart/observation reconciliation.
    SubmissionUncertain {
        decision_id: String,
        intent_id: String,
        detail: String,
    },
    /// Definitive backend refusal; automatic authorization ended cleanly.
    SubmissionFailed {
        decision_id: String,
        intent_id: String,
        detail: String,
    },
}

/// Summary returned by [`AutoMergeService::reconcile_startup`].
#[derive(Debug, Default, Clone, PartialEq, Eq, bon::Builder)]
pub struct StartupReconcileReport {
    #[builder(default)]
    pub revoked_for_kill_switch: usize,
    #[builder(default)]
    pub reconciled_armed: usize,
    #[builder(default)]
    pub reconciled_merged: usize,
    #[builder(default)]
    pub reconciled_failed: usize,
    #[builder(default)]
    pub reconciled_disarm_queued: usize,
    #[builder(default)]
    pub gate_repaired: usize,
    #[builder(default)]
    pub gate_alerts_filed: usize,
}

// ── Shared service ───────────────────────────────────────────────────────────

/// Shared automatic-merge admission, observation, revocation, and
/// reconciliation service.
#[derive(bon::Builder)]
pub struct AutoMergeService {
    work_db: Arc<WorkDb>,
    design_docs: Arc<DesignDocsService>,
    feature_flags: Arc<FeatureFlagsStore>,
    direct_executor: Arc<dyn DirectMergeExecutor>,
    #[builder(default = Arc::new(GithubPrEvidenceSource))]
    evidence_source: Arc<dyn PrEvidenceSource>,
    #[builder(default = Arc::new(GithubAuthorizationGate::default()))]
    auth_gate: Arc<dyn AutoMergeAuthorizationGate>,
    #[builder(default = Arc::new(CommandGithubQueueStateReader))]
    queue_reader: Arc<dyn GithubQueueStateReader>,
    trunk_backend: Option<Arc<dyn AutoMergeTrunkBackend>>,
    publisher: Option<Arc<dyn ExecutionPublisher>>,
    event_bus: Option<Arc<EventBus>>,
    #[builder(default = AUTO_MERGE_POLICY_FETCH_BUDGET)]
    policy_fetch_budget: Duration,
    /// Shared read lock for per-PR admissions; exclusive write lock for the
    /// live kill-switch stop so no admission races across a kill-switch flip.
    #[builder(default = tokio::sync::RwLock::new(()))]
    kill_switch_gate: tokio::sync::RwLock<()>,
    /// Per-canonical-PR serialization locks.
    #[builder(default)]
    pr_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Heads that this process denied via the per-head authorization gate,
    /// keyed by canonical PR URL -> `(owner_repo, denied_head_shas)`, so
    /// confirmed cancellation or kill-switch stop clears every denial back to
    /// `success`.
    #[builder(default)]
    denied_heads: Mutex<HashMap<String, (String, HashSet<String>)>>,
    /// Deduplicates read-only sweep observations per `(pr_url, head_sha, evidence_generation)`.
    #[builder(default)]
    observed_sweep_keys: Mutex<HashSet<(String, String, i64)>>,
}

impl AutoMergeService {
    pub fn new(
        work_db: Arc<WorkDb>,
        design_docs: Arc<DesignDocsService>,
        feature_flags: Arc<FeatureFlagsStore>,
        direct_executor: Arc<dyn DirectMergeExecutor>,
    ) -> Self {
        Self::builder()
            .work_db(work_db)
            .design_docs(design_docs)
            .feature_flags(feature_flags)
            .direct_executor(direct_executor)
            .build()
    }

    pub fn with_evidence_source(mut self, source: Arc<dyn PrEvidenceSource>) -> Self {
        self.evidence_source = source;
        self
    }

    pub fn with_authorization_gate(mut self, gate: Arc<dyn AutoMergeAuthorizationGate>) -> Self {
        self.auth_gate = gate;
        self
    }

    pub fn with_queue_reader(mut self, reader: Arc<dyn GithubQueueStateReader>) -> Self {
        self.queue_reader = reader;
        self
    }

    pub fn with_trunk_backend(mut self, trunk: Arc<dyn AutoMergeTrunkBackend>) -> Self {
        self.trunk_backend = Some(trunk);
        self
    }

    pub fn with_publisher(mut self, publisher: Arc<dyn ExecutionPublisher>) -> Self {
        self.publisher = Some(publisher);
        self
    }

    pub fn with_event_bus(mut self, event_bus: Arc<EventBus>) -> Self {
        self.event_bus = Some(event_bus);
        self
    }

    pub fn with_policy_fetch_budget(mut self, budget: Duration) -> Self {
        self.policy_fetch_budget = budget;
        self
    }

    pub fn is_enabled(&self) -> bool {
        self.feature_flags.is_enabled(AUTOMATIC_MERGE_INTENT_FLAG)
    }

    fn pr_lock(&self, canonical_pr: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.pr_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(canonical_pr.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn has_any_denied_heads(&self) -> bool {
        !self.denied_heads.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    fn has_denied_heads(&self, canonical_pr: &str) -> bool {
        self.denied_heads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(canonical_pr)
    }

    fn remember_denied_head(&self, canonical_pr: &str, owner_repo: &str, head_sha: &str) {
        let mut map = self.denied_heads.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .entry(canonical_pr.to_owned())
            .or_insert_with(|| (owner_repo.to_owned(), HashSet::new()));
        entry.1.insert(head_sha.to_owned());
    }

    /// Exercise read-only eligibility observation without setting merge intent
    /// or calling any external merge backend. Runs safely when the kill switch
    /// is off or `BOSS_AUTO_MERGE.json` is in `observe` mode.
    pub async fn observe_eligibility(
        &self,
        work_item_id: &str,
        pr_url: &str,
        live_probe: Option<&PrLifecycleProbe>,
    ) -> Result<EligibilityObservation> {
        let canonical = canonical_pr_url(pr_url).unwrap_or_else(|| pr_url.to_owned());
        let expected_head = live_probe
            .and_then(|probe| probe.head_ref_oid.as_deref())
            .filter(|s| !s.is_empty());

        let initial_readiness =
            match self
                .work_db
                .auto_merge_readiness_facts(work_item_id, &canonical, expected_head.unwrap_or(""))?
            {
                Some(readiness) => readiness,
                None => {
                    return Ok(EligibilityObservation::builder()
                        .work_item_id(work_item_id)
                        .pr_url(&canonical)
                        .categories(Vec::new())
                        .eligible(false)
                        .blockers(vec![DeterministicBlocker::WorkItemMissing])
                        .build());
                }
            };

        let repo_remote = initial_readiness.repo_remote_url.clone().or_else(|| {
            parse_pr_url_parts(&canonical).map(|(owner, repo, _)| format!("https://github.com/{owner}/{repo}.git"))
        });

        let fresh_policy = match load_fresh_auto_merge_policy(
            self.design_docs.as_ref(),
            repo_remote.as_deref(),
            self.policy_fetch_budget,
        )
        .await
        {
            AutoMergePolicyLoad::Loaded(fresh) => fresh,
            AutoMergePolicyLoad::Missing { .. } => {
                return Ok(observation_without_policy(
                    work_item_id,
                    &canonical,
                    initial_readiness,
                    DeterministicBlocker::PolicyMissing,
                ));
            }
            AutoMergePolicyLoad::Invalid { error, .. } => {
                return Ok(observation_without_policy(
                    work_item_id,
                    &canonical,
                    initial_readiness,
                    DeterministicBlocker::PolicyInvalid { error },
                ));
            }
            AutoMergePolicyLoad::OverCap { bytes, cap_bytes, .. } => {
                return Ok(observation_without_policy(
                    work_item_id,
                    &canonical,
                    initial_readiness,
                    DeterministicBlocker::PolicyInvalid {
                        error: format!("policy exceeds size cap ({bytes} > {cap_bytes})"),
                    },
                ));
            }
            AutoMergePolicyLoad::Unavailable { reason, .. } => {
                return Ok(observation_without_policy(
                    work_item_id,
                    &canonical,
                    initial_readiness,
                    DeterministicBlocker::PolicyUnavailable { reason },
                ));
            }
            AutoMergePolicyLoad::NotConfigured | AutoMergePolicyLoad::NotGitHub { .. } => {
                return Ok(observation_without_policy(
                    work_item_id,
                    &canonical,
                    initial_readiness,
                    DeterministicBlocker::PolicyUnavailable {
                        reason: "repository is not a configured GitHub repository".to_owned(),
                    },
                ));
            }
        };

        // Policy updates invalidate older-digest active decisions immediately.
        if let Ok(revoked) = self
            .work_db
            .invalidate_auto_merge_for_policy_change(&fresh_policy.owner_repo, fresh_policy.policy.digest())
        {
            self.notify_revocations(&revoked, "auto_merge_policy_changed").await;
        }

        let evidence = match self.evidence_source.capture_evidence(&canonical, expected_head).await {
            Ok(evidence) => evidence,
            Err(err) => {
                return Ok(EligibilityObservation::builder()
                    .work_item_id(work_item_id)
                    .pr_url(&canonical)
                    .policy_version(&fresh_policy.policy.document().criteria_version)
                    .policy_digest(fresh_policy.policy.digest())
                    .policy_mode(fresh_policy.policy.document().mode)
                    .categories(Vec::new())
                    .eligible(false)
                    .blockers(vec![DeterministicBlocker::EvidenceCaptureFailed {
                        reason: format!("{err:#}"),
                    }])
                    .readiness(initial_readiness)
                    .build());
            }
        };

        let Some(readiness) = self
            .work_db
            .auto_merge_readiness_facts(work_item_id, &canonical, &evidence.head_sha)?
        else {
            return Ok(EligibilityObservation::builder()
                .work_item_id(work_item_id)
                .pr_url(&canonical)
                .head_sha(&evidence.head_sha)
                .base_sha(&evidence.base_sha)
                .diff_digest(&evidence.diff_digest)
                .categories(Vec::new())
                .eligible(false)
                .blockers(vec![DeterministicBlocker::WorkItemMissing])
                .evidence(evidence)
                .build());
        };

        self.evaluate_with_loaded_policy(work_item_id, &canonical, evidence, readiness, &fresh_policy, live_probe)
            .await
    }

    async fn evaluate_with_loaded_policy(
        &self,
        work_item_id: &str,
        canonical_pr: &str,
        evidence: CapturedPrEvidence,
        readiness: AutoMergeReadinessFacts,
        fresh_policy: &FreshAutoMergePolicy,
        live_probe: Option<&PrLifecycleProbe>,
    ) -> Result<EligibilityObservation> {
        let mut blockers = Vec::new();

        if !readiness.is_root_item {
            blockers.push(DeterministicBlocker::NotRootItem);
        }
        if readiness.deleted || readiness.parked {
            blockers.push(DeterministicBlocker::TaskParkedOrDeleted);
        }
        if readiness.task_status != "in_review" {
            blockers.push(DeterministicBlocker::TaskNotInReview {
                status: readiness.task_status.clone(),
            });
        }
        if let Some(reason) = readiness.blocked_reason.as_deref().filter(|s| !s.is_empty()) {
            blockers.push(DeterministicBlocker::TaskBlocked {
                reason: reason.to_owned(),
            });
        }
        if readiness.review_required_state.as_deref() == Some("changes_requested") {
            blockers.push(DeterministicBlocker::PrChangesRequested);
        }
        if readiness.stored_pr_url.as_deref().and_then(canonical_pr_url).as_deref() != Some(canonical_pr) {
            blockers.push(DeterministicBlocker::PrUrlMismatch);
        }
        if !readiness.unique_live_pr_owner {
            blockers.push(DeterministicBlocker::PrNotUniquelyOwned);
        }
        if readiness.pr_head_sha.as_deref() != Some(evidence.head_sha.as_str()) {
            blockers.push(DeterministicBlocker::HeadMismatch {
                observed: evidence.head_sha.clone(),
                stored: readiness.pr_head_sha.clone(),
            });
        }
        if !readiness.exact_head_clean_review {
            blockers.push(DeterministicBlocker::NoExactHeadCleanReview);
        }
        if readiness.has_live_review_batch {
            blockers.push(DeterministicBlocker::LiveReviewBatchInFlight);
        }
        if readiness.has_unresolved_review_findings {
            blockers.push(DeterministicBlocker::UnresolvedReviewFindings);
        }
        if readiness.has_open_owner_question {
            blockers.push(DeterministicBlocker::OpenOwnerQuestion);
        }
        if readiness.has_blocking_attention {
            blockers.push(DeterministicBlocker::BlockingAttentionOpen);
        }
        if readiness.has_live_writer_or_revision {
            blockers.push(DeterministicBlocker::LiveWriterOrRevision);
        }
        if readiness.has_pending_remediation {
            blockers.push(DeterministicBlocker::PendingRemediation);
        }
        if readiness.has_active_human_intent {
            blockers.push(DeterministicBlocker::HumanIntentActive);
        }
        if let Some(veto) = readiness.controls.veto.as_ref().filter(|v| v.active) {
            blockers.push(DeterministicBlocker::PrVetoActive {
                generation: veto.generation,
            });
        }
        if let Some(hold) = readiness.controls.hold.as_ref().filter(|h| h.active) {
            blockers.push(DeterministicBlocker::RepositoryHoldActive {
                generation: hold.generation,
            });
        }

        if let Some(probe) = live_probe {
            match &probe.state {
                PrLifecycleState::Open(open) => {
                    if probe.raw_merge_state_status.eq_ignore_ascii_case("DRAFT") {
                        blockers.push(DeterministicBlocker::PrDraft);
                    }
                    if matches!(probe.review, PrReviewState::ChangesRequested { .. }) {
                        blockers.push(DeterministicBlocker::PrChangesRequested);
                    }
                    if probe.review == PrReviewState::Required {
                        blockers.push(DeterministicBlocker::PrReviewRequired);
                    }
                    if open.mergeability != OpenPrMergeability::Clean {
                        blockers.push(DeterministicBlocker::PrNotMergeable);
                    }
                    if open.ci != OpenPrCiStatus::Clean {
                        blockers.push(DeterministicBlocker::PrCiNotGreen);
                    }
                    if let Some(head) = probe.head_ref_oid.as_deref().filter(|s| !s.is_empty())
                        && head != evidence.head_sha
                    {
                        blockers.push(DeterministicBlocker::HeadMismatch {
                            observed: head.to_owned(),
                            stored: Some(evidence.head_sha.clone()),
                        });
                    }
                }
                PrLifecycleState::Merged | PrLifecycleState::ClosedUnmerged => {
                    blockers.push(DeterministicBlocker::PrNotOpen);
                }
            }
        }

        let policy_input = build_policy_input(&evidence, &readiness);
        let policy_eval = fresh_policy.policy.evaluate(&policy_input);
        if policy_eval.verdict != Verdict::EligibleForFurtherReview {
            blockers.push(DeterministicBlocker::PolicyRejected {
                reasons: policy_eval.reasons.clone(),
            });
        } else {
            blockers.extend(verify_category_content(&fresh_policy.policy, &evidence));
        }

        let mechanism = match MergeMechanism::parse(readiness.merge_mechanism.as_deref()) {
            Ok(mech) => {
                if let MergeMechanism::TrunkQueue { ref target_branch } = mech {
                    if self.trunk_backend.is_none() {
                        blockers.push(DeterministicBlocker::TrunkBackendUnavailable);
                    } else {
                        match self
                            .auth_gate
                            .verify_required_on_base_branch(&evidence.owner_repo, target_branch)
                            .await
                        {
                            Ok(true) => {}
                            Ok(false) => blockers.push(DeterministicBlocker::TrunkAuthorizationGateNotRequired {
                                target_branch: target_branch.clone(),
                            }),
                            Err(err) => blockers.push(DeterministicBlocker::TrunkAuthorizationGateUnreadable {
                                reason: format!("{err:#}"),
                            }),
                        }
                    }
                }
                Some(mech)
            }
            Err(err) => {
                blockers.push(DeterministicBlocker::InvalidMergeMechanism {
                    reason: format!("{err:#}"),
                });
                None
            }
        };

        let policy_bytes = String::from_utf8_lossy(fresh_policy.policy.bytes()).into_owned();
        let categories = policy_eval.categories.clone();
        let eligible = blockers.is_empty();

        Ok(EligibilityObservation::builder()
            .work_item_id(work_item_id)
            .pr_url(canonical_pr)
            .head_sha(&evidence.head_sha)
            .base_sha(&evidence.base_sha)
            .diff_digest(&evidence.diff_digest)
            .policy_version(&fresh_policy.policy.document().criteria_version)
            .policy_digest(fresh_policy.policy.digest())
            .policy_bytes(policy_bytes)
            .policy_mode(fresh_policy.policy.document().mode)
            .categories(categories)
            .eligible(eligible)
            .blockers(blockers)
            .readiness(readiness)
            .evidence(evidence)
            .policy_evaluation(policy_eval)
            .maybe_mechanism(mechanism)
            .build())
    }

    /// Admit an automatic-merge proposal through fresh policy, deterministic
    /// engine checks, atomic CAS, and backend head-bound submission.
    pub async fn admit_and_submit(
        &self,
        proposal: AutomaticMergeProposal,
        live_probe: Option<&PrLifecycleProbe>,
    ) -> Result<AutomaticAdmissionOutcome> {
        let _kill_guard = self.kill_switch_gate.read().await;
        if !self.is_enabled() {
            return Ok(AutomaticAdmissionOutcome::KillSwitchDisabled);
        }
        let canonical = canonical_pr_url(&proposal.pr_url).unwrap_or_else(|| proposal.pr_url.clone());
        let pr_mutex = self.pr_lock(&canonical);
        let _pr_guard = pr_mutex.lock().await;

        if !self.is_enabled() {
            return Ok(AutomaticAdmissionOutcome::KillSwitchDisabled);
        }

        let observation = self
            .observe_eligibility(&proposal.work_item_id, &canonical, live_probe)
            .await?;

        let Some(policy_mode) = observation.policy_mode else {
            return Ok(AutomaticAdmissionOutcome::Declined {
                decision_id: None,
                blockers: observation.blockers,
            });
        };
        let Some(evidence) = observation.evidence.as_ref() else {
            return Ok(AutomaticAdmissionOutcome::Declined {
                decision_id: None,
                blockers: observation.blockers,
            });
        };
        let Some(readiness) = observation.readiness.as_ref() else {
            return Ok(AutomaticAdmissionOutcome::Declined {
                decision_id: None,
                blockers: observation.blockers,
            });
        };
        let policy_digest = observation.policy_digest.as_deref().unwrap_or("");
        let policy_version = observation.policy_version.as_deref().unwrap_or("");
        let policy_bytes = observation.policy_bytes.as_deref().unwrap_or("");

        if evidence.head_sha != proposal.expected_head_sha {
            return Ok(AutomaticAdmissionOutcome::Stale {
                reason: format!(
                    "head moved from {} to {}",
                    proposal.expected_head_sha, evidence.head_sha
                ),
            });
        }
        if policy_digest != proposal.expected_policy_digest {
            return Ok(AutomaticAdmissionOutcome::Stale {
                reason: format!(
                    "policy digest changed from {} to {}",
                    proposal.expected_policy_digest, policy_digest
                ),
            });
        }
        if readiness.evidence_generation != proposal.expected_evidence_generation {
            return Ok(AutomaticAdmissionOutcome::Stale {
                reason: format!(
                    "evidence generation changed from {} to {}",
                    proposal.expected_evidence_generation, readiness.evidence_generation
                ),
            });
        }

        let mode_str = match policy_mode {
            Mode::Observe => AUTO_MERGE_MODE_OBSERVE,
            Mode::Enforce => AUTO_MERGE_MODE_ENFORCE,
        };
        let criterion_results_json = serde_json::to_string(&serde_json::json!({
            "eligible": observation.eligible,
            "categories": observation.categories,
            "blockers": observation.blockers,
            "policy_evaluation": observation.policy_evaluation,
        }))?;
        let evidence_refs_json = serde_json::to_string(&serde_json::json!({
            "owner_repo": evidence.owner_repo,
            "pr_number": evidence.pr_number,
            "reported_files": evidence.reported_files,
            "diff_digest": evidence.diff_digest,
        }))?;

        let verdict = if observation.eligible && proposal.verdict == AUTO_MERGE_VERDICT_PROPOSE {
            AUTO_MERGE_VERDICT_PROPOSE
        } else {
            AUTO_MERGE_VERDICT_DECLINE
        };
        let category = proposal
            .category
            .clone()
            .or_else(|| observation.categories.first().map(|c| format!("{c:?}").to_lowercase()));

        let decision = self.work_db.record_auto_merge_decision(
            RecordAutoMergeDecisionInput::builder()
                .work_item_id(&proposal.work_item_id)
                .pr_url(&canonical)
                .head_sha(&evidence.head_sha)
                .base_sha(&evidence.base_sha)
                .diff_digest(&evidence.diff_digest)
                .policy_version(policy_version)
                .policy_digest(policy_digest)
                .policy_bytes(policy_bytes)
                .criterion_results_json(criterion_results_json)
                .verdict(verdict)
                .maybe_category(category)
                .reason(&proposal.reason)
                .evidence_refs_json(evidence_refs_json)
                .maybe_evaluator_session_id(proposal.evaluator_session_id.clone())
                .maybe_evaluator_model(proposal.evaluator_model.clone())
                .maybe_prompt_version(proposal.prompt_version.clone())
                .mode(mode_str)
                .evidence_generation(readiness.evidence_generation)
                .build(),
        )?;

        if policy_mode == Mode::Observe {
            return Ok(AutomaticAdmissionOutcome::ObservedOnly {
                decision_id: decision.id,
            });
        }
        if !observation.eligible || verdict != AUTO_MERGE_VERDICT_PROPOSE {
            return Ok(AutomaticAdmissionOutcome::Declined {
                decision_id: Some(decision.id),
                blockers: observation.blockers,
            });
        }
        if !self.is_enabled() {
            let _ = self.work_db.invalidate_auto_merge_for_pr(
                &canonical,
                "kill_switch_disabled",
                Some("Automatic merge stopped: kill switch disabled."),
            );
            return Ok(AutomaticAdmissionOutcome::KillSwitchDisabled);
        }

        let accept_input = AcceptAutoMergeInput::builder()
            .decision_id(&decision.id)
            .expected_head_sha(&evidence.head_sha)
            .expected_policy_digest(policy_digest)
            .expected_evidence_generation(readiness.evidence_generation)
            .expected_veto_generation(readiness.controls.veto_generation)
            .expected_hold_generation(readiness.controls.hold_generation)
            .expected_control_epoch(readiness.controls.control_epoch)
            .build();
        let accepted = match self.work_db.accept_auto_merge_decision(accept_input)? {
            Ok(accepted) => accepted,
            Err(err) => return Ok(AutomaticAdmissionOutcome::AdmissionRejected(err)),
        };

        let mechanism = observation
            .mechanism
            .ok_or_else(|| anyhow!("missing merge mechanism for eligible observation"))?;
        self.submit_accepted_decision(&decision, &accepted, evidence, readiness, &mechanism)
            .await
    }

    async fn submit_accepted_decision(
        &self,
        decision: &AutoMergeDecision,
        accepted: &AutoMergeAccept,
        evidence: &CapturedPrEvidence,
        readiness: &AutoMergeReadinessFacts,
        mechanism: &MergeMechanism,
    ) -> Result<AutomaticAdmissionOutcome> {
        // Idempotent retry protection: if this exact decision was already
        // armed or already attempted, never blindly double-submit.
        let lifecycle = self.work_db.auto_merge_lifecycle(&decision.id)?;
        let already_armed = lifecycle
            .iter()
            .any(|ev| ev.event == AUTO_MERGE_STATUS_ARMED || ev.event == AUTO_MERGE_STATUS_MERGED);
        if already_armed {
            return Ok(AutomaticAdmissionOutcome::AlreadySubmitted {
                decision_id: decision.id.clone(),
                intent_id: accepted.intent.id.clone(),
            });
        }
        let has_unreconciled_attempt = lifecycle.iter().any(|ev| {
            ev.event == AUTO_MERGE_EVENT_SUBMISSION_ATTEMPTED || ev.event == AUTO_MERGE_EVENT_SUBMISSION_UNCERTAIN
        }) && !lifecycle
            .iter()
            .any(|ev| ev.event == AUTO_MERGE_EVENT_SUBMISSION_FAILED || ev.event == AUTO_MERGE_EVENT_DISARMED);
        if accepted.reused && has_unreconciled_attempt {
            return Ok(AutomaticAdmissionOutcome::SubmissionUncertain {
                decision_id: decision.id.clone(),
                intent_id: accepted.intent.id.clone(),
                detail: "previous submission attempt is awaiting backend reconciliation".to_owned(),
            });
        }

        let backend_label = match mechanism {
            MergeMechanism::Direct => "github_head_bound",
            MergeMechanism::TrunkQueue { .. } => "trunk_queue_gated",
        };
        if !self.is_enabled()
            || !self
                .work_db
                .record_auto_merge_submission_attempted(&decision.id, &accepted.intent.id, backend_label)?
        {
            return Ok(AutomaticAdmissionOutcome::KillSwitchDisabled);
        }

        match mechanism {
            MergeMechanism::Direct => {
                self.submit_github_head_bound(decision, accepted, evidence, readiness)
                    .await
            }
            MergeMechanism::TrunkQueue { target_branch } => {
                self.submit_trunk_gated(decision, accepted, evidence, readiness, target_branch)
                    .await
            }
        }
    }

    async fn submit_github_head_bound(
        &self,
        decision: &AutoMergeDecision,
        accepted: &AutoMergeAccept,
        evidence: &CapturedPrEvidence,
        readiness: &AutoMergeReadinessFacts,
    ) -> Result<AutomaticAdmissionOutcome> {
        let submit_result = self
            .direct_executor
            .submit_automatic_head_bound(&decision.pr_url, &evidence.head_sha)
            .await;

        match submit_result {
            Ok(receipt) => {
                let receipt_desc = match (&receipt.queue_entry_id, receipt.merged_immediately) {
                    (Some(entry_id), _) => format!("enqueuePullRequest:{entry_id}@{}", receipt.head_sha),
                    (None, true) => format!("direct_squash_merged@{}", receipt.head_sha),
                    (None, false) => format!("submitted@{}", receipt.head_sha),
                };
                if receipt.merged_immediately {
                    let _ = self
                        .work_db
                        .record_auto_merge_armed(&decision.id, &accepted.intent.id, &receipt_desc);
                    self.publish_item_change(&readiness.product_id, &decision.work_item_id, "auto_merge_submitted")
                        .await;
                    return Ok(AutomaticAdmissionOutcome::MergedImmediately {
                        decision_id: decision.id.clone(),
                        intent_id: accepted.intent.id.clone(),
                    });
                }

                let still_enabled = self.is_enabled();
                let armed_ok = still_enabled
                    && self
                        .work_db
                        .record_auto_merge_armed(&decision.id, &accepted.intent.id, &receipt_desc)?;
                if !armed_ok {
                    // Late external success after revocation or kill switch:
                    // immediately queue durable disarm and request reconcile.
                    self.work_db.enqueue_auto_merge_late_disarm(
                        &decision.work_item_id,
                        &decision.pr_url,
                        &receipt.head_sha,
                        &decision.id,
                        "GitHub accepted automatic merge after revocation; queued dequeuePullRequest.",
                        false,
                    )?;
                    self.request_pr_reconcile(&decision.pr_url);
                    return Ok(AutomaticAdmissionOutcome::RevokedAfterLateSuccess {
                        decision_id: decision.id.clone(),
                        intent_id: accepted.intent.id.clone(),
                    });
                }

                let detail = boss_engine_storage_values::merge_queue_section::queued_no_position_detail_with_url(None);
                self.work_db.record_github_merge_intent(
                    GithubMergeIntentInsertInput::builder()
                        .work_item_id(&decision.work_item_id)
                        .pr_url(&decision.pr_url)
                        .head_sha(&receipt.head_sha)
                        .build(),
                    &detail,
                )?;
                self.request_pr_reconcile(&decision.pr_url);
                self.publish_item_change(&readiness.product_id, &decision.work_item_id, "auto_merge_submitted")
                    .await;
                Ok(AutomaticAdmissionOutcome::Armed {
                    decision_id: decision.id.clone(),
                    intent_id: accepted.intent.id.clone(),
                    receipt: receipt_desc,
                })
            }
            Err(err) if err.is::<MergeNotAnswered>() => {
                let detail = format!("{err:#}");
                self.work_db
                    .record_auto_merge_submission_uncertain(&decision.id, &accepted.intent.id, &detail)?;
                Ok(AutomaticAdmissionOutcome::SubmissionUncertain {
                    decision_id: decision.id.clone(),
                    intent_id: accepted.intent.id.clone(),
                    detail,
                })
            }
            Err(err) => {
                let detail = format!("{err:#}");
                self.work_db.record_auto_merge_submission_failed(
                    &decision.pr_url,
                    &decision.id,
                    &accepted.intent.id,
                    "github_submission_refused",
                    &detail,
                )?;
                Ok(AutomaticAdmissionOutcome::SubmissionFailed {
                    decision_id: decision.id.clone(),
                    intent_id: accepted.intent.id.clone(),
                    detail,
                })
            }
        }
    }

    async fn submit_trunk_gated(
        &self,
        decision: &AutoMergeDecision,
        accepted: &AutoMergeAccept,
        evidence: &CapturedPrEvidence,
        readiness: &AutoMergeReadinessFacts,
        target_branch: &str,
    ) -> Result<AutomaticAdmissionOutcome> {
        let Some(trunk) = self.trunk_backend.as_ref() else {
            let detail = "Trunk backend client is not configured".to_owned();
            self.work_db.record_auto_merge_submission_failed(
                &decision.pr_url,
                &decision.id,
                &accepted.intent.id,
                "trunk_backend_unavailable",
                &detail,
            )?;
            return Ok(AutomaticAdmissionOutcome::SubmissionFailed {
                decision_id: decision.id.clone(),
                intent_id: accepted.intent.id.clone(),
                detail,
            });
        };

        // Publish per-head authorization gate (`success`) on the exact approved
        // head BEFORE calling Trunk's `submitPullRequest`.
        let gate_desc = format!("Automatic merge authorized for {}", short_sha(&evidence.head_sha));
        if let Err(err) = self
            .auth_gate
            .publish_approved(&evidence.owner_repo, &evidence.head_sha, &gate_desc)
            .await
        {
            let detail = format!("could not publish per-head authorization gate status: {err:#}");
            self.work_db.record_auto_merge_submission_failed(
                &decision.pr_url,
                &decision.id,
                &accepted.intent.id,
                "auth_gate_publish_failed",
                &detail,
            )?;
            return Ok(AutomaticAdmissionOutcome::SubmissionFailed {
                decision_id: decision.id.clone(),
                intent_id: accepted.intent.id.clone(),
                detail,
            });
        }

        // Persist Trunk tracking row before submitting so a crash mid-request
        // still enters TrunkQueueProbe reconciliation.
        let inserted = self.work_db.insert_trunk_merge_intent(
            TrunkMergeIntentInsertInput::builder()
                .work_item_id(&decision.work_item_id)
                .pr_url(&decision.pr_url)
                .pr_number(evidence.pr_number as i64)
                .repo(&evidence.owner_repo)
                .target_branch(target_branch)
                .build(),
        )?;
        let Some(trunk_row) = inserted else {
            return Ok(AutomaticAdmissionOutcome::AlreadySubmitted {
                decision_id: decision.id.clone(),
                intent_id: accepted.intent.id.clone(),
            });
        };

        match trunk
            .submit_pull_request(&evidence.owner_repo, evidence.pr_number, target_branch)
            .await
        {
            Ok(()) => {
                let receipt_desc = format!(
                    "trunk_submitPullRequest:{}#{}->{}@{}",
                    evidence.owner_repo, evidence.pr_number, target_branch, evidence.head_sha
                );
                let still_enabled = self.is_enabled();
                let armed_ok = still_enabled
                    && self
                        .work_db
                        .record_auto_merge_armed(&decision.id, &accepted.intent.id, &receipt_desc)?;
                if !armed_ok {
                    self.work_db.enqueue_auto_merge_late_disarm(
                        &decision.work_item_id,
                        &decision.pr_url,
                        &evidence.head_sha,
                        &decision.id,
                        "Trunk accepted automatic merge after revocation; queued cancelPullRequest.",
                        true,
                    )?;
                    return Ok(AutomaticAdmissionOutcome::RevokedAfterLateSuccess {
                        decision_id: decision.id.clone(),
                        intent_id: accepted.intent.id.clone(),
                    });
                }
                let detail = boss_engine_merge_poller::trunk_merge::optimistic_pending_detail_json_for_task(
                    self.work_db.as_ref(),
                    &decision.work_item_id,
                    Some(&evidence.owner_repo),
                    Some(target_branch),
                );
                let _ = self.work_db.set_task_merge_queue_state(
                    &decision.work_item_id,
                    Some(boss_engine_merge_poller::trunk_queue_poller::MERGE_QUEUE_STATE_QUEUED),
                    Some(&detail),
                );
                self.publish_item_change(&readiness.product_id, &decision.work_item_id, "auto_merge_submitted")
                    .await;
                Ok(AutomaticAdmissionOutcome::Armed {
                    decision_id: decision.id.clone(),
                    intent_id: accepted.intent.id.clone(),
                    receipt: receipt_desc,
                })
            }
            Err(err) if is_uncertain_backend_error(&err) => {
                let detail = format!("{err:#}");
                self.work_db
                    .record_auto_merge_submission_uncertain(&decision.id, &accepted.intent.id, &detail)?;
                Ok(AutomaticAdmissionOutcome::SubmissionUncertain {
                    decision_id: decision.id.clone(),
                    intent_id: accepted.intent.id.clone(),
                    detail,
                })
            }
            Err(err) => {
                let detail = format!("{err:#}");
                let _ = self.work_db.delete_trunk_merge_intent(&trunk_row.id);
                self.work_db.record_auto_merge_submission_failed(
                    &decision.pr_url,
                    &decision.id,
                    &accepted.intent.id,
                    "trunk_submission_refused",
                    &detail,
                )?;
                Ok(AutomaticAdmissionOutcome::SubmissionFailed {
                    decision_id: decision.id.clone(),
                    intent_id: accepted.intent.id.clone(),
                    detail,
                })
            }
        }
    }

    /// Live kill-switch handler: turning `automatic_merge_intent` OFF takes
    /// immediate effect, revokes all active automatic decisions/intents, queues
    /// backend cancellation (`disarm_pending` / `boss:withdraw`), leaves human
    /// merge requests untouched, and resets per-head authorization gate denials
    /// to approve-everything (`success`). Turning it ON bumps `control_epoch`
    /// so previously invalidated decisions are never resurrected.
    pub async fn on_flag_changed(&self, enabled: bool) -> Result<Vec<RevokedAutoMerge>> {
        if enabled {
            let _guard = self.kill_switch_gate.write().await;
            self.work_db.bump_auto_merge_control_epoch()?;
            return Ok(Vec::new());
        }
        self.enforce_kill_switch_stop("feature_flag_disabled").await
    }

    /// Immediately halt all automatic-merge activity, revoke active automatic
    /// authorizations, queue durable disarm/withdraw, and reset authorization
    /// gate statuses to approve-everything (`success`).
    pub async fn enforce_kill_switch_stop(&self, reason: &str) -> Result<Vec<RevokedAutoMerge>> {
        let _guard = self.kill_switch_gate.write().await;
        let detail = "Automatic merge stopped: automatic_merge_intent kill switch is off.";
        let revoked = self.work_db.revoke_all_automatic_merges(reason, detail)?;
        self.approve_everything_denied_heads("Automatic merge kill switch off: approved by default.")
            .await;
        for item in &revoked {
            if let Some((owner, repo, _)) = parse_pr_url_parts(&item.pr_url)
                && !item.head_sha.is_empty()
            {
                let slug = format!("{owner}/{repo}");
                if let Err(err) = self
                    .auth_gate
                    .publish_approved(&slug, &item.head_sha, "Automatic merge kill switch off: approved.")
                    .await
                {
                    tracing::warn!(
                        pr_url = %item.pr_url,
                        ?err,
                        "auto_merge: failed to publish approve-everything status during kill switch stop"
                    );
                }
            }
        }
        self.notify_revocations(&revoked, "auto_merge_kill_switch_stopped")
            .await;
        Ok(revoked)
    }

    /// Coordinate with a human `MergeWhenReady` click: bump control epoch,
    /// invalidate any active automatic proposal/authorization (without clearing
    /// an active PR veto), and clear any authorization-gate denial on the PR's
    /// head so a human merge is never blocked by the gate.
    pub async fn on_human_merge_requested(&self, work_item_id: &str, pr_url: &str) {
        let canonical = canonical_pr_url(pr_url).unwrap_or_else(|| pr_url.to_owned());
        let pr_mutex = self.pr_lock(&canonical);
        let _pr_guard = pr_mutex.lock().await;
        let _ = self.work_db.bump_auto_merge_control_epoch();
        if let Ok(Some(current)) = self.work_db.current_auto_merge(&canonical)
            && matches!(
                current.status.as_str(),
                crate::work::AUTO_MERGE_STATUS_PROPOSED | AUTO_MERGE_STATUS_ACCEPTED | AUTO_MERGE_STATUS_ARMED
            )
        {
            let _ = self.work_db.invalidate_auto_merge_for_pr(
                &canonical,
                "human_merge_requested",
                Some("Automatic merge superseded by a human merge request."),
            );
        }
        let head = self
            .work_db
            .get_pr_status_snapshot(work_item_id)
            .ok()
            .flatten()
            .and_then(|snap| snap.head_sha);
        self.on_disarm_confirmed(&canonical, head.as_deref()).await;
    }

    /// Reconcile automatic-merge state on every PR probe observation:
    /// - If the kill switch is OFF while active automatic state exists, enforce
    ///   kill-switch stop immediately.
    /// - If the observed PR head moved away from an active automatic decision
    ///   or pending cancellation, deny the replacement head via the per-head
    ///   authorization gate and queue durable backend withdrawal.
    /// - If an accepted decision has an uncertain submission, reconcile it
    ///   against live backend state.
    /// - Run read-only eligibility observation once per `(pr_url, head_sha,
    ///   evidence_generation)` when a PR is open, mergeable, and CI-green.
    pub async fn reconcile_observed_pr(&self, candidate: &PendingMergeCheck, probe: &PrLifecycleProbe) {
        let canonical = canonical_pr_url(&candidate.pr_url).unwrap_or_else(|| candidate.pr_url.clone());
        let current = match self.work_db.current_auto_merge(&canonical) {
            Ok(current) => current,
            Err(err) => {
                tracing::warn!(pr_url = %canonical, ?err, "auto_merge: failed to read current state on probe");
                return;
            }
        };

        if let Some(ref active) = current {
            let is_active = matches!(
                active.status.as_str(),
                crate::work::AUTO_MERGE_STATUS_PROPOSED | AUTO_MERGE_STATUS_ACCEPTED | AUTO_MERGE_STATUS_ARMED
            );
            if is_active && !self.is_enabled() {
                let _ = self.enforce_kill_switch_stop("observed_while_kill_switch_off").await;
                return;
            }
            match &probe.state {
                PrLifecycleState::Open(_) => {
                    if let Some(obs_head) = probe.head_ref_oid.as_deref().filter(|s| !s.is_empty())
                        && obs_head != active.head_sha
                    {
                        let still_cancelling = self
                            .work_db
                            .merge_disarm_pending(&candidate.work_item_id, &canonical)
                            .unwrap_or(false)
                            || self
                                .work_db
                                .get_active_trunk_merge_intent(&candidate.work_item_id)
                                .ok()
                                .flatten()
                                .is_some();
                        if is_active || still_cancelling {
                            if let Some((owner, repo, _)) = parse_pr_url_parts(&canonical) {
                                let slug = format!("{owner}/{repo}");
                                let desc = format!(
                                    "Automatic merge revoked: head moved from {} to {} before cancellation confirmed.",
                                    short_sha(&active.head_sha),
                                    short_sha(obs_head)
                                );
                                self.remember_denied_head(&canonical, &slug, obs_head);
                                if let Err(err) = self.auth_gate.publish_denied(&slug, obs_head, &desc).await {
                                    tracing::warn!(pr_url = %canonical, ?err, "auto_merge: failed to deny replacement head on auth gate");
                                }
                            }
                            if is_active {
                                let _ = self.work_db.invalidate_auto_merge_for_pr(
                                    &canonical,
                                    "head_moved",
                                    Some("Automatic merge ended: PR head changed on GitHub."),
                                );
                            }
                        } else if self.has_denied_heads(&canonical) {
                            self.on_disarm_confirmed(&canonical, Some(obs_head)).await;
                        }
                    } else if active.status == AUTO_MERGE_STATUS_ACCEPTED {
                        let _ = self.reconcile_uncertain_decision(active).await;
                    } else if !is_active
                        && self.has_denied_heads(&canonical)
                        && !self
                            .work_db
                            .merge_disarm_pending(&candidate.work_item_id, &canonical)
                            .unwrap_or(false)
                        && self
                            .work_db
                            .get_active_trunk_merge_intent(&candidate.work_item_id)
                            .ok()
                            .flatten()
                            .is_none()
                    {
                        self.on_disarm_confirmed(&canonical, probe.head_ref_oid.as_deref())
                            .await;
                    }
                }
                PrLifecycleState::Merged | PrLifecycleState::ClosedUnmerged => {
                    let event = if matches!(probe.state, PrLifecycleState::Merged) {
                        AUTO_MERGE_STATUS_MERGED
                    } else {
                        AUTO_MERGE_EVENT_DISARMED
                    };
                    let _ = self
                        .work_db
                        .record_auto_merge_disarm_confirmed(&candidate.work_item_id, &canonical, event);
                    self.on_disarm_confirmed(&canonical, probe.head_ref_oid.as_deref())
                        .await;
                }
            }
        }

        // Read-only observation path on clean, mergeable open PRs: runs at most
        // once per `(pr_url, head_sha, evidence_generation)` so routine sweeps
        // do not repeat diff fetches for unchanged PR heads.
        if let PrLifecycleState::Open(open) = &probe.state
            && open.mergeability == OpenPrMergeability::Clean
            && open.ci == OpenPrCiStatus::Clean
            && let Some(head) = probe.head_ref_oid.as_deref().filter(|s| !s.is_empty())
        {
            let generation = self
                .work_db
                .pr_head_observation_generation(&candidate.work_item_id)
                .unwrap_or(0);
            let key = (canonical.clone(), head.to_owned(), generation);
            let first_time = self
                .observed_sweep_keys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key);
            if first_time {
                match self
                    .observe_eligibility(&candidate.work_item_id, &canonical, Some(probe))
                    .await
                {
                    Ok(obs) => {
                        tracing::debug!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %canonical,
                            eligible = obs.eligible,
                            blockers = obs.blockers.len(),
                            mode = ?obs.policy_mode,
                            "auto_merge: read-only eligibility observed"
                        );
                    }
                    Err(err) => {
                        tracing::debug!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %canonical,
                            ?err,
                            "auto_merge: read-only eligibility observation failed"
                        );
                    }
                }
            }
        }
    }

    /// Clear any per-head authorization gate denials recorded for `pr_url`
    /// once backend cancellation is confirmed (or when a human takes over).
    pub async fn on_disarm_confirmed(&self, pr_url: &str, current_head_sha: Option<&str>) {
        let canonical = canonical_pr_url(pr_url).unwrap_or_else(|| pr_url.to_owned());
        let removed = self
            .denied_heads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&canonical);
        let desc = "Automatic merge cancellation confirmed: approved by default.";
        if let Some((owner_repo, heads)) = removed {
            for head in heads {
                if let Err(err) = self.auth_gate.publish_approved(&owner_repo, &head, desc).await {
                    tracing::warn!(pr_url = %canonical, head = %head, ?err, "auto_merge: failed to clear auth-gate denial");
                }
            }
        }
        if let Some(head) = current_head_sha.filter(|s| !s.is_empty())
            && let Some((owner, repo, _)) = parse_pr_url_parts(&canonical)
        {
            let slug = format!("{owner}/{repo}");
            if let Ok(Some(state)) = self.auth_gate.read_status(&slug, head).await
                && state != "success"
            {
                let _ = self.auth_gate.publish_approved(&slug, head, desc).await;
            }
        }
    }

    /// Finish the async half of a synchronous boot-time kill-switch revocation:
    /// reset per-head authorization gate statuses to approve-everything and
    /// publish revocation notifications.
    pub async fn finish_startup_revocations(&self, revoked: &[RevokedAutoMerge]) {
        self.approve_everything_denied_heads("Automatic merge kill switch off: approved by default.")
            .await;
        for item in revoked {
            if let Some((owner, repo, _)) = parse_pr_url_parts(&item.pr_url)
                && !item.head_sha.is_empty()
            {
                let slug = format!("{owner}/{repo}");
                if let Err(err) = self
                    .auth_gate
                    .publish_approved(&slug, &item.head_sha, "Automatic merge kill switch off: approved.")
                    .await
                {
                    tracing::warn!(
                        pr_url = %item.pr_url,
                        ?err,
                        "auto_merge: failed to publish approve-everything status during startup kill switch stop"
                    );
                }
            }
        }
        self.notify_revocations(revoked, "auto_merge_kill_switch_stopped").await;
    }

    /// Boot-time reconciliation for crash recovery and restart safety:
    /// - Enforces kill-switch stop if `automatic_merge_intent` is off on boot
    ///   (no-op when no active automatic state or denied heads exist).
    /// - Reconciles any `submission_attempted` / `submission_uncertain`
    ///   decisions against live GitHub/Trunk state without blindly resubmitting.
    /// - Verifies the per-head authorization gate status on active automatic
    ///   submissions and alerts if missing status cannot be repaired.
    pub async fn reconcile_startup(&self) -> Result<StartupReconcileReport> {
        let mut report = StartupReconcileReport::default();
        if !self.is_enabled() {
            if !self.work_db.has_pending_auto_merge_work()? && !self.has_any_denied_heads() {
                return Ok(report);
            }
            let revoked = self.enforce_kill_switch_stop("startup_kill_switch_off").await?;
            report.revoked_for_kill_switch = revoked.len();
            return Ok(report);
        }

        let active_rows = self.work_db.list_current_auto_merge()?;
        for current in active_rows {
            if current.status == AUTO_MERGE_STATUS_ACCEPTED {
                match self.reconcile_uncertain_decision(&current).await? {
                    UncertainResolution::Armed => report.reconciled_armed += 1,
                    UncertainResolution::Merged => report.reconciled_merged += 1,
                    UncertainResolution::Failed => report.reconciled_failed += 1,
                    UncertainResolution::DisarmQueued => report.reconciled_disarm_queued += 1,
                    UncertainResolution::None => {}
                }
            } else if current.status == AUTO_MERGE_STATUS_ARMED
                && let Some((owner, repo, _)) = parse_pr_url_parts(&current.pr_url)
            {
                let slug = format!("{owner}/{repo}");
                match self.auth_gate.read_status(&slug, &current.head_sha).await {
                    Ok(Some(state)) if state == "success" => {}
                    Ok(_) | Err(_) => {
                        let desc = format!(
                            "Automatic merge authorized for {} (repaired on restart)",
                            short_sha(&current.head_sha)
                        );
                        match self.auth_gate.publish_approved(&slug, &current.head_sha, &desc).await {
                            Ok(()) => report.gate_repaired += 1,
                            Err(err) => {
                                report.gate_alerts_filed += 1;
                                self.file_gate_failure_attention(&current, &format!("{err:#}"));
                            }
                        }
                    }
                }
            }
        }
        Ok(report)
    }

    async fn reconcile_uncertain_decision(&self, current: &AutoMergeCurrent) -> Result<UncertainResolution> {
        let lifecycle = self.work_db.auto_merge_lifecycle(&current.decision_id)?;
        let needs_reconcile = lifecycle.iter().any(|ev| {
            ev.event == AUTO_MERGE_EVENT_SUBMISSION_ATTEMPTED || ev.event == AUTO_MERGE_EVENT_SUBMISSION_UNCERTAIN
        }) && !lifecycle.iter().any(|ev| {
            ev.event == AUTO_MERGE_STATUS_ARMED
                || ev.event == AUTO_MERGE_EVENT_SUBMISSION_FAILED
                || ev.event == AUTO_MERGE_EVENT_DISARMED
                || ev.event == AUTO_MERGE_STATUS_MERGED
        });
        if !needs_reconcile {
            return Ok(UncertainResolution::None);
        }

        let Some(intent_id) = current.intent_id.as_deref() else {
            return Ok(UncertainResolution::None);
        };

        let is_trunk = self
            .work_db
            .get_active_trunk_merge_intent(&current.work_item_id)?
            .is_some();

        if is_trunk {
            let Some(trunk_row) = self.work_db.get_active_trunk_merge_intent(&current.work_item_id)? else {
                return Ok(UncertainResolution::None);
            };
            let Some(trunk) = self.trunk_backend.as_ref() else {
                return Ok(UncertainResolution::None);
            };
            let lookup = trunk
                .lookup_pull_request(&trunk_row.repo, trunk_row.pr_number as u64, &trunk_row.target_branch)
                .await?;
            match lookup {
                Some(obs) if obs.state.eq_ignore_ascii_case("merged") => {
                    let _ = self.work_db.retire_trunk_merge_intent(&trunk_row.id, "merged");
                    let _ = self.work_db.record_auto_merge_disarm_confirmed(
                        &current.work_item_id,
                        &current.pr_url,
                        AUTO_MERGE_STATUS_MERGED,
                    );
                    Ok(UncertainResolution::Merged)
                }
                Some(obs)
                    if !obs.state.eq_ignore_ascii_case("cancelled") && !obs.state.eq_ignore_ascii_case("failed") =>
                {
                    if obs.pr_sha.as_deref() == Some(current.head_sha.as_str()) {
                        let receipt = format!("reconciled_trunk_live@{}", current.head_sha);
                        let _ = self
                            .work_db
                            .record_auto_merge_armed(&current.decision_id, intent_id, &receipt)?;
                        Ok(UncertainResolution::Armed)
                    } else {
                        if let Some(bad_sha) = obs.pr_sha.as_deref().filter(|s| !s.is_empty()) {
                            self.remember_denied_head(&current.pr_url, &trunk_row.repo, bad_sha);
                            let _ = self
                                .auth_gate
                                .publish_denied(
                                    &trunk_row.repo,
                                    bad_sha,
                                    "Automatic merge revoked: Trunk head mismatched during restart reconciliation.",
                                )
                                .await;
                        }
                        self.work_db.invalidate_auto_merge_for_pr(
                            &current.pr_url,
                            "reconcile_head_mismatch",
                            Some("Automatic merge ended: Trunk entry head mismatched after restart."),
                        )?;
                        self.work_db.enqueue_auto_merge_late_disarm(
                            &current.work_item_id,
                            &current.pr_url,
                            &current.head_sha,
                            &current.decision_id,
                            "Trunk entry mismatched authorized head during reconciliation.",
                            true,
                        )?;
                        let _ = trunk
                            .cancel_pull_request(&trunk_row.repo, trunk_row.pr_number as u64, &trunk_row.target_branch)
                            .await;
                        Ok(UncertainResolution::DisarmQueued)
                    }
                }
                _ => {
                    let _ = self.work_db.retire_trunk_merge_intent(&trunk_row.id, "cancelled");
                    self.work_db.record_auto_merge_submission_failed(
                        &current.pr_url,
                        &current.decision_id,
                        intent_id,
                        "reconciled_not_submitted",
                        "Trunk had no live queue entry for uncertain submission; ended without resubmitting.",
                    )?;
                    Ok(UncertainResolution::Failed)
                }
            }
        } else {
            let snapshot = self.queue_reader.probe_merge_queue(&current.pr_url).await?;
            if snapshot.pr_state.eq_ignore_ascii_case("MERGED") {
                let _ = self
                    .work_db
                    .retire_github_merge_intent(&current.work_item_id, &current.pr_url, "merged");
                return Ok(UncertainResolution::Merged);
            }
            if snapshot.entry.is_some() || snapshot.auto_merge {
                if snapshot.head_oid == current.head_sha && !snapshot.auto_merge {
                    let receipt = format!(
                        "reconciled_github_queued:{}@{}",
                        snapshot.entry_id.as_deref().unwrap_or("entry"),
                        snapshot.head_oid
                    );
                    let detail =
                        boss_engine_storage_values::merge_queue_section::queued_no_position_detail_with_url(None);
                    let _ = self.work_db.record_github_merge_intent(
                        GithubMergeIntentInsertInput::builder()
                            .work_item_id(&current.work_item_id)
                            .pr_url(&current.pr_url)
                            .head_sha(&snapshot.head_oid)
                            .build(),
                        &detail,
                    );
                    let _ = self
                        .work_db
                        .record_auto_merge_armed(&current.decision_id, intent_id, &receipt)?;
                    Ok(UncertainResolution::Armed)
                } else {
                    if let Some((owner, repo, _)) = parse_pr_url_parts(&current.pr_url)
                        && !snapshot.head_oid.is_empty()
                        && snapshot.head_oid != current.head_sha
                    {
                        let slug = format!("{owner}/{repo}");
                        self.remember_denied_head(&current.pr_url, &slug, &snapshot.head_oid);
                        let _ = self
                            .auth_gate
                            .publish_denied(
                                &slug,
                                &snapshot.head_oid,
                                "Automatic merge revoked: head mismatch discovered during restart reconciliation.",
                            )
                            .await;
                    }
                    self.work_db.invalidate_auto_merge_for_pr(
                        &current.pr_url,
                        "reconcile_head_or_mode_mismatch",
                        Some("Automatic merge ended: GitHub merge state did not match head-bound authorization."),
                    )?;
                    self.work_db.enqueue_auto_merge_late_disarm(
                        &current.work_item_id,
                        &current.pr_url,
                        &current.head_sha,
                        &current.decision_id,
                        "GitHub queue/auto-merge state mismatched authorized head during reconciliation.",
                        false,
                    )?;
                    Ok(UncertainResolution::DisarmQueued)
                }
            } else {
                self.work_db.record_auto_merge_submission_failed(
                    &current.pr_url,
                    &current.decision_id,
                    intent_id,
                    "reconciled_not_submitted",
                    "GitHub had no merge queue entry for uncertain submission; ended without resubmitting.",
                )?;
                Ok(UncertainResolution::Failed)
            }
        }
    }

    async fn approve_everything_denied_heads(&self, description: &str) {
        let entries: Vec<(String, String, HashSet<String>)> = {
            let mut map = self.denied_heads.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(pr, (repo, heads))| (pr, repo, heads)).collect()
        };
        for (pr_url, owner_repo, heads) in entries {
            for head in heads {
                if let Err(err) = self.auth_gate.publish_approved(&owner_repo, &head, description).await {
                    tracing::warn!(
                        pr_url = %pr_url,
                        head = %head,
                        ?err,
                        "auto_merge: failed to clear denied auth-gate status"
                    );
                }
            }
        }
    }

    fn file_gate_failure_attention(&self, current: &AutoMergeCurrent, error: &str) {
        if let Err(err) = self.work_db.create_attention_item(
            CreateAttentionItemInput::builder()
                .work_item_id(&current.work_item_id)
                .kind(AUTO_MERGE_GATE_FAILURE_ATTENTION_KIND)
                .title("Automatic merge authorization status check could not be repaired")
                .body_markdown(format!(
                    "Boss could not publish `{AUTO_MERGE_AUTH_GATE_CONTEXT}` on `{}` ({}) during startup reconciliation: {error}",
                    current.pr_url,
                    short_sha(&current.head_sha)
                ))
                .build(),
        ) {
            tracing::warn!(
                work_item_id = %current.work_item_id,
                pr_url = %current.pr_url,
                ?err,
                "auto_merge: failed to file auth gate failure attention item"
            );
        }
    }

    async fn notify_revocations(&self, revoked: &[RevokedAutoMerge], reason: &'static str) {
        for item in revoked {
            if item.disarm_queued {
                self.request_pr_reconcile(&item.pr_url);
            }
            if !item.product_id.is_empty() {
                self.publish_item_change(&item.product_id, &item.work_item_id, reason)
                    .await;
            }
        }
    }

    fn request_pr_reconcile(&self, pr_url: &str) {
        if let Some(bus) = self.event_bus.as_ref() {
            bus.publish(Event::PrReconcileRequested {
                pr_url: pr_url.to_owned(),
            });
        }
    }

    async fn publish_item_change(&self, product_id: &str, work_item_id: &str, reason: &'static str) {
        if let Some(publisher) = self.publisher.as_ref() {
            publisher
                .publish_work_item_changed(product_id, work_item_id, reason)
                .await;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UncertainResolution {
    None,
    Armed,
    Merged,
    Failed,
    DisarmQueued,
}

fn observation_without_policy(
    work_item_id: &str,
    canonical_pr: &str,
    readiness: AutoMergeReadinessFacts,
    blocker: DeterministicBlocker,
) -> EligibilityObservation {
    EligibilityObservation::builder()
        .work_item_id(work_item_id)
        .pr_url(canonical_pr)
        .categories(Vec::new())
        .eligible(false)
        .blockers(vec![blocker])
        .readiness(readiness)
        .build()
}

fn build_policy_input(evidence: &CapturedPrEvidence, readiness: &AutoMergeReadinessFacts) -> Input {
    let root_kind = match (readiness.root_kind.as_str(), readiness.project_id.is_some()) {
        ("chore", _) => RootKind::Chore,
        ("task", true) => RootKind::ProjectTask,
        ("task", false) => RootKind::Task,
        ("", _) => RootKind::Unknown,
        _ => RootKind::Other,
    };
    let effort = match readiness.effort_level.as_deref() {
        Some("trivial") => Effort::Trivial,
        Some("small") => Effort::Small,
        Some(_) => Effort::Other,
        None => Effort::Unknown,
    };
    let mut repairs = Vec::new();
    if readiness.has_ci_fix_repair {
        repairs.push(Repair::CiFix);
    }
    if readiness.has_conflict_repair {
        repairs.push(Repair::ConflictRemediation);
    }
    Input {
        inventory: evidence.to_policy_inventory(),
        root_kind,
        effort,
        repairs: Some(repairs),
    }
}

fn is_uncertain_backend_error(err: &anyhow::Error) -> bool {
    let lower = format!("{err:#}").to_ascii_lowercase();
    lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("connection reset")
        || lower.contains("eof")
        || lower.contains("network")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("transport")
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

#[cfg(test)]
#[path = "auto_merge_tests.rs"]
mod tests;
