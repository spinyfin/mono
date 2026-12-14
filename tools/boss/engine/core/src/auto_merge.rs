//! Automatic-merge observation, immutable evidence capture, deterministic
//! eligibility, head-bound admission/submission, live kill switch, and
//! restart/observation reconciliation.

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
use boss_engine_merge_poller::{CommandMergeProbe, MergeProbe};
use boss_event_bus::{Event, EventBus};
use boss_execution_contracts::ExecutionPublisher;
use boss_feature_flags::{AUTOMATIC_MERGE_INTENT_FLAG, AUTOMATIC_MERGE_OBSERVATION_FLAG, FeatureFlagsStore};
use boss_github::gh_runner::{
    AUTO_MERGE_AUTH_GATE_CONTEXT, CommandGhRunner, GhRunner, PrMergeQueueSnapshot, branch_requires_status_check,
    fetch_file_content_at_ref, fetch_pr_repository_identity, post_commit_status, pr_merge_queue_snapshot,
    read_commit_status_state,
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
    AutoMergeDecision, AutoMergeReadinessFacts, PendingMergeCheck, RecordAutoMergeDecisionInput, RevokedAutoMerge,
    TrunkMergeIntentInsertInput, WorkDb,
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
    pub before_content: Option<String>,
    pub after_content: Option<String>,
}

/// Complete, immutable PR evidence bundle bound to exact `(base_sha, head_sha)`
/// verified identical before and after paginated inventory + diff capture.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CapturedPrEvidence {
    pub pr_url: String,
    pub owner_repo: String,
    pub head_repository: Option<String>,
    pub base_ref_name: Option<String>,
    pub base_default_branch: Option<String>,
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
        let before = fetch_pr_repository_identity(&canonical).await?;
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
        let mut evidence = build_captured_evidence(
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
        );
        evidence.head_repository = Some(before.head_repository.clone());
        evidence.base_ref_name = Some(before.base_ref_name.clone());
        evidence.base_default_branch = Some(before.base_default_branch.clone());

        // Fetch full before/after JSON documents for parsed dashboard verification.
        for file in &mut evidence.files {
            if file.path.ends_with(".json") {
                let before_path = file.previous_path.as_deref().unwrap_or(&file.path);
                if file.change != Change::Added {
                    file.before_content =
                        fetch_file_content_at_ref(&before.base_repository, before_path, &before.base_sha)
                            .await
                            .ok()
                            .flatten();
                }
                if file.change != Change::Deleted {
                    file.after_content =
                        fetch_file_content_at_ref(&before.head_repository, &file.path, &before.head_sha)
                            .await
                            .ok()
                            .flatten();
                }
            }
        }

        let after = fetch_pr_repository_identity(&canonical).await?;
        if before.head_sha != after.head_sha
            || before.base_sha != after.base_sha
            || before.changed_files != after.changed_files
            || before.base_repository != after.base_repository
            || before.head_repository != after.head_repository
            || before.base_ref_name != after.base_ref_name
            || before.base_default_branch != after.base_default_branch
        {
            bail!(
                "PR endpoints changed during evidence capture (before {}..{}, after {}..{})",
                before.base_sha,
                before.head_sha,
                after.base_sha,
                after.head_sha
            );
        }
        Ok(evidence)
    }
}

fn parse_hunk_range(text: &str, prefix: char) -> std::result::Result<(u64, u64), &'static str> {
    let text = text.strip_prefix(prefix).ok_or("bad range")?;
    let (start, count) = text.split_once(',').unwrap_or((text, "1"));
    let parse_u64 = |v: &str| {
        if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
            return Err("bad number");
        }
        v.parse::<u64>().map_err(|_| "overflow")
    };
    let (start, count) = (parse_u64(start)?, parse_u64(count)?);
    if start == 0 && count != 0 {
        return Err("zero start");
    }
    start.checked_add(count).ok_or("range overflow")?;
    Ok((start, count))
}

fn parse_hunk_header(line: &str) -> std::result::Result<Option<(u64, u64, u64, u64)>, &'static str> {
    let Some(header) = line.strip_prefix("@@ ") else {
        return Ok(None);
    };
    let (ranges, heading) = header.split_once(" @@").ok_or("missing @@")?;
    if !heading.is_empty() && !heading.starts_with(' ') {
        return Err("bad heading");
    }
    let (old, new) = ranges.split_once(' ').ok_or("missing space")?;
    let (os, oc) = parse_hunk_range(old, '-')?;
    let (ns, nc) = parse_hunk_range(new, '+')?;
    if oc == 0 && nc == 0 {
        return Err("empty hunk");
    }
    Ok(Some((os, oc, ns, nc)))
}

fn validate_unified_patch_counts(patch: &str, expected_additions: u64, expected_deletions: u64) -> bool {
    let (mut rem, mut prev_ends, mut added, mut deleted, mut can_nl) = (None, None, 0u64, 0u64, false);
    for raw in patch.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let structural = line.strip_suffix('\r').unwrap_or(line);
        match parse_hunk_header(structural) {
            Ok(Some((os, oc, ns, nc))) => {
                if rem.is_some_and(|c| c != (0, 0)) || prev_ends.is_some_and(|(oe, ne)| os < oe || ns < ne) {
                    return false;
                }
                prev_ends = Some((os + oc, ns + nc));
                rem = Some((oc, nc));
                can_nl = false;
                continue;
            }
            Err(_) => return false,
            Ok(None) => {}
        }
        if structural == r"\ No newline at end of file" && can_nl {
            can_nl = false;
            continue;
        }
        let Some((old, new)) = rem.as_mut() else { return false };
        let (co, cn) = match line.as_bytes().first() {
            Some(b' ') => (1, 1),
            Some(b'-') => {
                deleted += 1;
                (1, 0)
            }
            Some(b'+') => {
                added += 1;
                (0, 1)
            }
            _ => return false,
        };
        let (Some(no), Some(nn)) = (old.checked_sub(co), new.checked_sub(cn)) else {
            return false;
        };
        *old = no;
        *new = nn;
        can_nl = true;
    }
    rem == Some((0, 0)) && added == expected_additions && deleted == expected_deletions
}

#[derive(Default)]
struct DiffFileMeta {
    kind: Option<FileKind>,
    patch_lines: Vec<String>,
    remaining: (u64, u64),
    is_generated: bool,
}

/// Parse git unified diff sections per path using `boss_engine_unified_patch`
/// hunk header validation so truncated hunks or embedded `diff --git` lines
/// inside hunk bodies cannot produce false-complete patches.
fn parse_unified_diff_metadata(diff: &str) -> std::result::Result<HashMap<String, DiffFileMeta>, &'static str> {
    let mut sections: HashMap<String, DiffFileMeta> = HashMap::new();
    let mut current_path: Option<String> = None;
    let mut current = DiffFileMeta::default();
    let mut hunks_started = false;
    let mut can_mark_no_newline = false;

    let flush = |sections: &mut HashMap<String, DiffFileMeta>,
                 path: Option<String>,
                 meta: DiffFileMeta|
     -> std::result::Result<(), &'static str> {
        if let Some(path) = path {
            if meta.remaining != (0, 0) {
                return Err("truncated unified diff hunk");
            }
            if sections.insert(path, meta).is_some() {
                return Err("duplicate path in unified diff");
            }
        }
        Ok(())
    };

    for raw_line in diff.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let structural = line.strip_suffix('\r').unwrap_or(line);

        let at_hunk_boundary = current_path.is_none() || current.remaining == (0, 0);
        if at_hunk_boundary && let Some(rest) = structural.strip_prefix("diff --git ") {
            flush(&mut sections, current_path.take(), std::mem::take(&mut current))?;
            hunks_started = false;
            can_mark_no_newline = false;
            current_path = parse_diff_git_b_path(rest);
            if current_path.is_none() {
                return Err("malformed diff --git header");
            }
            continue;
        }
        if current_path.is_none() {
            if structural.is_empty() {
                continue;
            }
            return Err("unexpected content before diff --git header");
        }

        if current.remaining == (0, 0) {
            if let Some((_, old_count, _, new_count)) =
                parse_hunk_header(structural).map_err(|_| "invalid hunk header")?
            {
                hunks_started = true;
                current.remaining = (old_count, new_count);
                can_mark_no_newline = false;
                current.patch_lines.push(line.to_owned());
                continue;
            }
            if structural == r"\ No newline at end of file" && can_mark_no_newline {
                current.patch_lines.push(line.to_owned());
                can_mark_no_newline = false;
                continue;
            }
            if hunks_started {
                return Err("unexpected trailing line after hunk");
            }
            if structural.starts_with("GIT binary patch")
                || (structural.starts_with("Binary files ") && structural.ends_with(" differ"))
            {
                current.kind = Some(FileKind::Binary);
            } else if structural.starts_with("old mode ") || structural.starts_with("new mode ") {
                let mode = structural.split_whitespace().last().unwrap_or("");
                current.kind = Some(match mode {
                    "120000" => FileKind::Symlink,
                    "160000" => FileKind::Submodule,
                    _ => FileKind::ModeChanged,
                });
            } else if let Some(mode) = structural
                .strip_prefix("new file mode ")
                .or_else(|| structural.strip_prefix("deleted file mode "))
            {
                match mode.trim() {
                    "120000" => current.kind = Some(FileKind::Symlink),
                    "160000" => current.kind = Some(FileKind::Submodule),
                    "100644" | "100755" => {}
                    _ => current.kind = Some(FileKind::ModeChanged),
                }
            } else if let Some(rest) = structural.strip_prefix("rename to ") {
                let trimmed = rest.trim().trim_matches('"');
                if !trimmed.is_empty() {
                    current_path = Some(trimmed.to_owned());
                }
            } else if let Some(rest) = structural.strip_prefix("+++ ")
                && rest != "/dev/null"
                && let Some(path) = rest
                    .split('\t')
                    .next()
                    .unwrap_or(rest)
                    .trim_matches('"')
                    .strip_prefix("b/")
                && !path.is_empty()
            {
                current_path = Some(path.to_owned());
            }
            continue;
        }

        if structural == r"\ No newline at end of file" && can_mark_no_newline {
            current.patch_lines.push(line.to_owned());
            can_mark_no_newline = false;
            continue;
        }
        let (consume_old, consume_new) = match line.as_bytes().first() {
            Some(b' ') => (1, 1),
            Some(b'-') => (1, 0),
            Some(b'+') => (0, 1),
            _ => return Err("unexpected line inside hunk body"),
        };
        current.remaining.0 = current
            .remaining
            .0
            .checked_sub(consume_old)
            .ok_or("hunk old line count overflow")?;
        current.remaining.1 = current
            .remaining
            .1
            .checked_sub(consume_new)
            .ok_or("hunk new line count overflow")?;
        can_mark_no_newline = true;
        if has_generated_marker(line) {
            current.is_generated = true;
        }
        current.patch_lines.push(line.to_owned());
    }
    flush(&mut sections, current_path.take(), current)?;
    Ok(sections)
}

fn parse_diff_git_b_path(rest: &str) -> Option<String> {
    let (_, b_part) = rest.rsplit_once(" b/")?;
    let trimmed = b_part.trim().trim_matches('"');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn has_generated_marker(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    [
        "@generated",
        "do not edit",
        "code generated by",
        "automatically generated",
    ]
    .iter()
    .any(|m| l.contains(m))
}

fn is_generated_path(path: &str) -> bool {
    let l = path.to_ascii_lowercase();
    [".pb.rs", ".pb.go", ".generated.rs", ".generated.ts", ".snap"]
        .iter()
        .any(|s| l.ends_with(s))
        || l.contains("/generated/")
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
    let (diff_valid, diff_meta) = match parse_unified_diff_metadata(unified_diff) {
        Ok(sections) => (true, sections),
        Err(_) => (false, HashMap::new()),
    };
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
        let meta_patch = meta
            .filter(|m| !m.patch_lines.is_empty())
            .map(|m| m.patch_lines.join("\n"));
        // Only accept a patch (from the unified diff or REST fallback) when
        // complete, non-overlapping hunks match the inventory's exact addition
        // and deletion counts.
        let validated_patch = meta_patch
            .filter(|p| validate_unified_patch_counts(p, entry.additions, entry.deletions))
            .or_else(|| {
                entry
                    .patch
                    .clone()
                    .filter(|p| validate_unified_patch_counts(p, entry.additions, entry.deletions))
            });
        let zero_line_change = entry.additions == 0 && entry.deletions == 0;
        let explicit_kind = meta.and_then(|m| m.kind);
        let patch_complete = if zero_line_change && explicit_kind.is_none() {
            diff_valid && meta.is_some()
        } else {
            validated_patch.is_some()
        };
        let kind = if let Some(explicit) = explicit_kind {
            explicit
        } else if is_generated_path(&entry.filename)
            || meta.is_some_and(|m| m.is_generated)
            || validated_patch.as_deref().is_some_and(has_generated_marker)
        {
            FileKind::Generated
        } else if validated_patch.is_some() || (zero_line_change && meta.is_some()) {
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
                .maybe_patch(validated_patch)
                .build(),
        );
    }

    let all_patches_complete = files
        .iter()
        .all(|file| file.patch_complete || file.kind != FileKind::RegularText);

    CapturedPrEvidence::builder()
        .pr_url(pr_ref.canonical_pr_url)
        .owner_repo(pr_ref.owner_repo)
        .pr_number(pr_ref.pr_number)
        .base_sha(pr_ref.base_sha)
        .head_sha(pr_ref.head_sha)
        .diff_digest(diff_digest)
        .complete(diff_valid && entries.len() as u64 == reported_files && all_patches_complete)
        .reported_files(reported_files)
        .files(files)
        .build()
}

// ── Deterministic category content analyzers ─────────────────────────────────

/// Space-separated presentation-only JSON keys allowed in `dashboard_presentation` diffs.
const DASHBOARD_PRESENTATION_KEYS: &str = "title description gridPos x y w h legend displayMode placement showLegend calcs unit decimals color mode fixedColor tooltip collapsed transparent sortBy textSize orientation reduceOptions lineWidth fillOpacity pointSize showPoints spanNulls stacking axisLabel axisPlacement";

/// Space-separated keys explicitly disallowed in `dashboard_presentation` diffs.
const DASHBOARD_FORBIDDEN_KEYS: &str = "expr rawSql query targets datasource alert alerting conditions evaluator notifications templating ruleGroup annotations for uid refId thresholds links actions provisioning transformations";

fn is_dashboard_presentation_key(key: &str) -> bool {
    DASHBOARD_PRESENTATION_KEYS.split_whitespace().any(|k| k == key)
}

fn find_dashboard_forbidden_key(key: &str) -> Option<&'static str> {
    DASHBOARD_FORBIDDEN_KEYS.split_whitespace().find(|&k| k == key)
}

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
        let check_res = match category {
            Category::Documentation => Ok(()),
            Category::DashboardPresentation => verify_dashboard_presentation_file(file),
            Category::SourceComments => file
                .patch
                .as_deref()
                .ok_or_else(|| "missing patch content for category verification".to_owned())
                .and_then(|p| verify_source_comments_only_patch(&file.path, p)),
            Category::TestStrengthening => file
                .patch
                .as_deref()
                .ok_or_else(|| "missing patch content for category verification".to_owned())
                .and_then(verify_test_strengthening_patch),
        };
        if let Err(reason) = check_res {
            blockers.push(DeterministicBlocker::CategoryContentRejected {
                path: file.path.clone(),
                reason,
            });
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

fn verify_dashboard_presentation_file(file: &CapturedFileEvidence) -> std::result::Result<(), String> {
    let (Some(before_raw), Some(after_raw)) = (file.before_content.as_deref(), file.after_content.as_deref()) else {
        return Err("dashboard presentation verification requires parsed before and after JSON documents".to_owned());
    };
    let before: serde_json::Value = serde_json::from_str(before_raw)
        .map_err(|err| format!("dashboard before document is not valid JSON: {err}"))?;
    let after: serde_json::Value =
        serde_json::from_str(after_raw).map_err(|err| format!("dashboard after document is not valid JSON: {err}"))?;
    verify_dashboard_presentation_json(&before, &after)
}

fn verify_dashboard_presentation_json(
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> std::result::Result<(), String> {
    let mut saw_change = false;
    diff_dashboard_json(before, after, &mut saw_change)?;
    if !saw_change {
        return Err("dashboard diff had no verifiable presentation changes".to_owned());
    }
    Ok(())
}

fn json_subtree_contains_forbidden_key(value: &serde_json::Value) -> Option<&'static str> {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if let Some(forbidden) = find_dashboard_forbidden_key(k) {
                    return Some(forbidden);
                }
                if let Some(found) = json_subtree_contains_forbidden_key(v) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(items) => items.iter().find_map(json_subtree_contains_forbidden_key),
        _ => None,
    }
}

fn diff_dashboard_json(
    before: &serde_json::Value,
    after: &serde_json::Value,
    saw_change: &mut bool,
) -> std::result::Result<(), String> {
    if before == after {
        return Ok(());
    }
    match (before, after) {
        (serde_json::Value::Object(b_map), serde_json::Value::Object(a_map)) => {
            let mut keys: HashSet<&str> = b_map.keys().map(String::as_str).collect();
            keys.extend(a_map.keys().map(String::as_str));
            for key in keys {
                let bv = b_map.get(key);
                let av = a_map.get(key);
                if bv == av {
                    continue;
                }
                if find_dashboard_forbidden_key(key).is_some() {
                    return Err(format!(
                        "dashboard change touches forbidden non-presentation key `{key}`"
                    ));
                }
                if is_dashboard_presentation_key(key) {
                    if let Some(v) = av
                        && let Some(forbidden) = json_subtree_contains_forbidden_key(v)
                    {
                        return Err(format!(
                            "dashboard presentation key `{key}` contains forbidden key `{forbidden}`"
                        ));
                    }
                    *saw_change = true;
                    continue;
                }
                match (bv, av) {
                    (Some(bv @ serde_json::Value::Object(_)), Some(av @ serde_json::Value::Object(_)))
                    | (Some(bv @ serde_json::Value::Array(_)), Some(av @ serde_json::Value::Array(_))) => {
                        diff_dashboard_json(bv, av, saw_change)?;
                    }
                    _ => {
                        return Err(format!("dashboard change touches non-presentation key `{key}`"));
                    }
                }
            }
            Ok(())
        }
        (serde_json::Value::Array(b_arr), serde_json::Value::Array(a_arr)) => {
            if b_arr.len() != a_arr.len() {
                return Err("dashboard change adds or removes array elements outside presentation keys".to_owned());
            }
            for (bv, av) in b_arr.iter().zip(a_arr.iter()) {
                diff_dashboard_json(bv, av, saw_change)?;
            }
            Ok(())
        }
        _ => Err("dashboard change modifies value outside presentation keys".to_owned()),
    }
}

fn has_comment_directive(trimmed: &str) -> bool {
    let l = trimmed.to_ascii_lowercase();
    ["swiftlint:disable", "noqa", "clippy::", "allow("]
        .iter()
        .any(|d| l.contains(d))
        || l.starts_with("//go:")
        || l.starts_with("#!")
}

fn strip_c_comments_from_line(line: &str, in_block: &mut bool) -> String {
    let bytes = line.as_bytes();
    let (mut i, mut code) = (0, String::new());
    while i < bytes.len() {
        if *in_block {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block = true;
            i += 2;
            continue;
        }
        let Some(ch) = line[i..].chars().next() else { break };
        code.push(ch);
        i += ch.len_utf8();
    }
    code
}

fn verify_source_comments_only_patch(path: &str, patch: &str) -> std::result::Result<(), String> {
    let hash_comments = [".py", ".bzl", ".bazel", ".sh", ".yaml", ".yml", ".toml"]
        .iter()
        .any(|ext| path.ends_with(ext));
    let (mut saw_comment, mut old_in_block, mut new_in_block) = (false, false, false);
    for line in patch.lines() {
        if line.starts_with("+++ ") || line.starts_with("--- ") {
            continue;
        }
        if line.starts_with("@@") {
            if old_in_block != new_in_block {
                return Err("source comment diff leaves unbalanced block comment across hunk".to_owned());
            }
            old_in_block = false;
            new_in_block = false;
            continue;
        }
        let mut chars = line.chars();
        let Some(sign) = chars.next() else { continue };
        let content = chars.as_str();
        if sign == ' ' {
            if !hash_comments {
                let _ = strip_c_comments_from_line(content, &mut old_in_block);
                let _ = strip_c_comments_from_line(content, &mut new_in_block);
            }
            continue;
        }
        if !matches!(sign, '+' | '-') {
            continue;
        }
        let trimmed = content.trim();
        if trimmed.is_empty() {
            continue;
        }
        if has_comment_directive(trimmed) {
            return Err("source comment change modifies a directive or lint suppression".to_owned());
        }
        if hash_comments {
            if !trimmed.starts_with('#') {
                return Err(format!("source comment diff contains non-comment token: `{trimmed}`"));
            }
        } else {
            let state = if sign == '-' {
                &mut old_in_block
            } else {
                &mut new_in_block
            };
            let remaining = strip_c_comments_from_line(content, state);
            if !remaining.trim().is_empty() {
                return Err(format!(
                    "source comment diff contains non-comment code: `{}`",
                    remaining.trim()
                ));
            }
        }
        saw_comment = true;
    }
    if old_in_block != new_in_block {
        return Err("source comment diff leaves unbalanced block comment".to_owned());
    }
    if !saw_comment {
        return Err("source comment diff contains no comment lines".to_owned());
    }
    Ok(())
}

fn verify_test_strengthening_patch(patch: &str) -> std::result::Result<(), String> {
    const FORBIDDEN: &str =
        "#[ignore|pytest.mark.skip|pytest.mark.xfail|xctskip|.skip(|t.skip(|swiftlint:disable|# noqa";
    for (sign, content) in diff_changed_lines(patch) {
        if sign != '+' {
            continue;
        }
        let lower = content.trim().to_ascii_lowercase();
        if let Some(forbidden) = FORBIDDEN.split('|').find(|f| lower.contains(f)) {
            return Err(format!("test change adds forbidden skip/suppression `{forbidden}`"));
        }
    }
    Ok(())
}

// ── Per-head authorization gate (Trunk & contingency) ────────────────────────

/// Boss-owned per-head GitHub commit status gate (`boss/auto-merge-head-authorization`).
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
    PolicyUnavailable {
        reason: String,
    },
    PolicyMissing,
    PolicyInvalid {
        error: String,
    },
    EvidenceCaptureFailed {
        reason: String,
    },
    WorkItemMissing,
    NotRootItem,
    TaskNotInReview {
        status: String,
    },
    TaskParkedOrDeleted,
    TaskBlocked {
        reason: String,
    },
    PrUrlMismatch,
    PrNotUniquelyOwned,
    HeadMismatch {
        observed: String,
        stored: Option<String>,
    },
    NoExactHeadCleanReview,
    LiveReviewBatchInFlight,
    UnresolvedReviewFindings,
    OpenOwnerQuestion,
    BlockingAttentionOpen,
    LiveWriterOrRevision,
    PendingRemediation,
    HumanIntentActive,
    PrVetoActive {
        generation: i64,
    },
    RepositoryHoldActive {
        generation: i64,
    },
    PrNotOpen,
    PrDraft,
    PrChangesRequested,
    PrReviewRequired,
    PrNotMergeable,
    PrCiNotGreen,
    LiveProbeUnavailable {
        reason: String,
    },
    ForkHeadNotAllowed {
        base_repository: String,
        head_repository: Option<String>,
    },
    NonDefaultBaseBranch {
        base_ref: Option<String>,
        default_branch: Option<String>,
    },
    PolicyRejected {
        reasons: Vec<Reason>,
    },
    CategoryContentRejected {
        path: String,
        reason: String,
    },
    TrunkBackendUnavailable,
    TrunkAuthorizationGateNotRequired {
        target_branch: String,
    },
    TrunkAuthorizationGateUnreadable {
        reason: String,
    },
    InvalidMergeMechanism {
        reason: String,
    },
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
    KillSwitchDisabled,
    ObservedOnly {
        decision_id: String,
    },
    Declined {
        decision_id: Option<String>,
        blockers: Vec<DeterministicBlocker>,
    },
    Stale {
        reason: String,
    },
    AdmissionRejected(AutoMergeAcceptError),
    AlreadySubmitted {
        decision_id: String,
        intent_id: String,
    },
    Armed {
        decision_id: String,
        intent_id: String,
        receipt: String,
    },
    MergedImmediately {
        decision_id: String,
        intent_id: String,
    },
    RevokedAfterLateSuccess {
        decision_id: String,
        intent_id: String,
    },
    SubmissionUncertain {
        decision_id: String,
        intent_id: String,
        detail: String,
    },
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
    #[builder(default = Arc::new(CommandMergeProbe::default()))]
    pr_probe: Arc<dyn MergeProbe>,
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
    /// Heads for which this process has already confirmed or published
    /// `boss/auto-merge-head-authorization = success`, keyed by `(owner_repo, head_sha)`.
    /// Removed immediately whenever a head is denied so restoration always republishes.
    #[builder(default)]
    approved_gate_heads: Mutex<HashSet<(String, String)>>,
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
    pub fn with_pr_probe(mut self, probe: Arc<dyn MergeProbe>) -> Self {
        self.pr_probe = probe;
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
    pub fn is_observation_enabled(&self) -> bool {
        self.feature_flags.is_enabled(AUTOMATIC_MERGE_OBSERVATION_FLAG)
    }

    fn pr_lock(&self, canonical_pr: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.pr_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(canonical_pr.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn has_denied_heads(&self, canonical_pr: &str) -> bool {
        self.work_db
            .auto_merge_denied_heads(Some(canonical_pr))
            .is_ok_and(|items| !items.is_empty())
    }

    async fn deny_head_durably(&self, decision_id: &str, owner_repo: &str, head_sha: &str, description: &str) {
        self.approved_gate_heads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(owner_repo.to_owned(), head_sha.to_owned()));
        if let Err(err) = self
            .work_db
            .record_auto_merge_head_denied(decision_id, owner_repo, head_sha)
        {
            tracing::warn!(decision_id = %decision_id, head = %head_sha, ?err, "auto_merge: failed to persist denied head");
        }
        if let Err(err) = self.auth_gate.publish_denied(owner_repo, head_sha, description).await {
            tracing::warn!(owner_repo = %owner_repo, head = %head_sha, ?err, "auto_merge: failed to deny replacement head on auth gate");
        }
    }

    async fn ensure_head_approved_by_default(&self, owner_repo: &str, head_sha: &str, description: &str) {
        if owner_repo.is_empty() || head_sha.is_empty() {
            return;
        }
        let key = (owner_repo.to_owned(), head_sha.to_owned());
        if self
            .approved_gate_heads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&key)
        {
            return;
        }
        if let Ok(Some(state)) = self.auth_gate.read_status(owner_repo, head_sha).await
            && state == "success"
        {
            self.approved_gate_heads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key);
            return;
        }
        match self.auth_gate.publish_approved(owner_repo, head_sha, description).await {
            Ok(()) => {
                self.approved_gate_heads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key);
            }
            Err(err) => {
                tracing::warn!(owner_repo = %owner_repo, head = %head_sha, ?err, "auto_merge: failed to publish approve-by-default auth gate status");
            }
        }
    }

    async fn revoke_repo_for_non_valid_policy(&self, owner_repo: Option<&str>, reason: &str, detail: &str) {
        let Some(repo) = owner_repo.filter(|s| !s.is_empty()) else {
            return;
        };
        if let Ok(revoked) = self.work_db.invalidate_auto_merge_for_repo(repo, reason, detail)
            && !revoked.is_empty()
        {
            self.notify_revocations(&revoked, "auto_merge_policy_invalidated").await;
        }
    }

    async fn load_and_sync_policy(
        &self,
        repo_remote: Option<&str>,
        fallback_repo_slug: Option<&str>,
    ) -> std::result::Result<FreshAutoMergePolicy, DeterministicBlocker> {
        match load_fresh_auto_merge_policy(self.design_docs.as_ref(), repo_remote, self.policy_fetch_budget).await {
            AutoMergePolicyLoad::Loaded(fresh) => {
                if let Ok(revoked) = self
                    .work_db
                    .invalidate_auto_merge_for_policy_change(&fresh.owner_repo, fresh.policy.digest())
                {
                    self.notify_revocations(&revoked, "auto_merge_policy_changed").await;
                }
                Ok(*fresh)
            }
            AutoMergePolicyLoad::Missing { owner_repo, .. } => {
                self.revoke_repo_for_non_valid_policy(
                    Some(&owner_repo),
                    "policy_missing",
                    "Automatic merge ended: BOSS_AUTO_MERGE.json is missing from the default branch.",
                )
                .await;
                Err(DeterministicBlocker::PolicyMissing)
            }
            AutoMergePolicyLoad::Invalid { owner_repo, error, .. } => {
                self.revoke_repo_for_non_valid_policy(
                    Some(&owner_repo),
                    "policy_invalid",
                    "Automatic merge ended: BOSS_AUTO_MERGE.json is invalid.",
                )
                .await;
                Err(DeterministicBlocker::PolicyInvalid { error })
            }
            AutoMergePolicyLoad::OverCap {
                owner_repo,
                bytes,
                cap_bytes,
                ..
            } => {
                self.revoke_repo_for_non_valid_policy(
                    Some(&owner_repo),
                    "policy_invalid",
                    "Automatic merge ended: BOSS_AUTO_MERGE.json exceeds size cap.",
                )
                .await;
                Err(DeterministicBlocker::PolicyInvalid {
                    error: format!("policy exceeds size cap ({bytes} > {cap_bytes})"),
                })
            }
            AutoMergePolicyLoad::Unavailable { owner_repo, reason, .. } => {
                self.revoke_repo_for_non_valid_policy(
                    owner_repo.as_deref().or(fallback_repo_slug),
                    "policy_unavailable",
                    "Automatic merge ended: BOSS_AUTO_MERGE.json could not be read from the default branch.",
                )
                .await;
                Err(DeterministicBlocker::PolicyUnavailable { reason })
            }
            AutoMergePolicyLoad::NotConfigured | AutoMergePolicyLoad::NotGitHub { .. } => {
                self.revoke_repo_for_non_valid_policy(
                    fallback_repo_slug,
                    "policy_unavailable",
                    "Automatic merge ended: repository is not a configured GitHub repository.",
                )
                .await;
                Err(DeterministicBlocker::PolicyUnavailable {
                    reason: "repository is not a configured GitHub repository".to_owned(),
                })
            }
        }
    }

    fn uncertain_submission(
        &self,
        decision: &AutoMergeDecision,
        intent_id: &str,
        err: &anyhow::Error,
    ) -> Result<AutomaticAdmissionOutcome> {
        let detail = format!("{err:#}");
        self.work_db
            .record_auto_merge_submission_uncertain(&decision.id, intent_id, &detail)?;
        Ok(AutomaticAdmissionOutcome::SubmissionUncertain {
            decision_id: decision.id.clone(),
            intent_id: intent_id.to_owned(),
            detail,
        })
    }

    async fn publish_pre_submit_gate(
        &self,
        decision: &AutoMergeDecision,
        intent_id: &str,
        evidence: &CapturedPrEvidence,
    ) -> Result<Option<AutomaticAdmissionOutcome>> {
        let gate_desc = format!("Automatic merge authorized for {}", short_sha(&evidence.head_sha));
        if let Err(err) = self
            .auth_gate
            .publish_approved(&evidence.owner_repo, &evidence.head_sha, &gate_desc)
            .await
        {
            return Ok(Some(self.fail_submission(
                decision,
                intent_id,
                "auth_gate_publish_failed",
                format!("could not publish per-head authorization gate status: {err:#}"),
            )?));
        }
        self.approved_gate_heads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((evidence.owner_repo.clone(), evidence.head_sha.clone()));
        Ok(None)
    }

    fn fail_submission(
        &self,
        decision: &AutoMergeDecision,
        intent_id: &str,
        reason: &str,
        detail: String,
    ) -> Result<AutomaticAdmissionOutcome> {
        self.work_db
            .record_auto_merge_submission_failed(&decision.pr_url, &decision.id, intent_id, reason, &detail)?;
        Ok(AutomaticAdmissionOutcome::SubmissionFailed {
            decision_id: decision.id.clone(),
            intent_id: intent_id.to_owned(),
            detail,
        })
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

        let repo_slug = parse_pr_url_parts(&canonical).map(|(owner, repo, _)| format!("{owner}/{repo}"));
        let repo_remote = initial_readiness
            .repo_remote_url
            .clone()
            .or_else(|| repo_slug.as_ref().map(|slug| format!("https://github.com/{slug}.git")));

        let fresh_policy = match self
            .load_and_sync_policy(repo_remote.as_deref(), repo_slug.as_deref())
            .await
        {
            Ok(fresh) => fresh,
            Err(blocker) => {
                return Ok(observation_without_policy(
                    work_item_id,
                    &canonical,
                    initial_readiness,
                    blocker,
                ));
            }
        };

        // Always require a fresh live PR probe; if the caller did not supply
        // one, fetch it directly and fail closed on error.
        let fetched_probe: std::result::Result<Option<PrLifecycleProbe>, String> = match live_probe {
            Some(_) => Ok(None),
            None => match self.pr_probe.probe(&canonical).await {
                Ok(probe) => Ok(Some(probe)),
                Err(err) => Err(format!("{err:#}")),
            },
        };
        let (effective_probe, probe_error): (Option<&PrLifecycleProbe>, Option<&str>) = match &fetched_probe {
            Ok(Some(p)) => (Some(p), None),
            Ok(None) => (live_probe, None),
            Err(err) => (None, Some(err.as_str())),
        };
        let effective_expected_head = effective_probe
            .and_then(|probe| probe.head_ref_oid.as_deref())
            .filter(|s| !s.is_empty());

        let evidence = match self
            .evidence_source
            .capture_evidence(&canonical, effective_expected_head)
            .await
        {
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
            return Ok(observation_without_readiness(work_item_id, &canonical, evidence));
        };

        self.evaluate_with_loaded_policy(
            work_item_id,
            &canonical,
            evidence,
            readiness,
            &fresh_policy,
            effective_probe,
            probe_error,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn evaluate_with_loaded_policy(
        &self,
        work_item_id: &str,
        canonical_pr: &str,
        evidence: CapturedPrEvidence,
        readiness: AutoMergeReadinessFacts,
        fresh_policy: &FreshAutoMergePolicy,
        live_probe: Option<&PrLifecycleProbe>,
        probe_error: Option<&str>,
    ) -> Result<EligibilityObservation> {
        let mut blockers = Vec::new();

        for (blocked, blocker) in [
            (!readiness.is_root_item, DeterministicBlocker::NotRootItem),
            (
                readiness.deleted || readiness.parked,
                DeterministicBlocker::TaskParkedOrDeleted,
            ),
            (
                readiness.review_required_state.as_deref() == Some("changes_requested"),
                DeterministicBlocker::PrChangesRequested,
            ),
            (
                readiness.stored_pr_url.as_deref().and_then(canonical_pr_url).as_deref() != Some(canonical_pr),
                DeterministicBlocker::PrUrlMismatch,
            ),
            (
                !readiness.unique_live_pr_owner,
                DeterministicBlocker::PrNotUniquelyOwned,
            ),
            (
                !readiness.exact_head_clean_review,
                DeterministicBlocker::NoExactHeadCleanReview,
            ),
            (
                readiness.has_live_review_batch,
                DeterministicBlocker::LiveReviewBatchInFlight,
            ),
            (
                readiness.has_unresolved_review_findings,
                DeterministicBlocker::UnresolvedReviewFindings,
            ),
            (
                readiness.has_open_owner_question,
                DeterministicBlocker::OpenOwnerQuestion,
            ),
            (
                readiness.has_blocking_attention,
                DeterministicBlocker::BlockingAttentionOpen,
            ),
            (
                readiness.has_live_writer_or_revision,
                DeterministicBlocker::LiveWriterOrRevision,
            ),
            (
                readiness.has_pending_remediation,
                DeterministicBlocker::PendingRemediation,
            ),
            (
                readiness.has_active_human_intent,
                DeterministicBlocker::HumanIntentActive,
            ),
        ] {
            if blocked {
                blockers.push(blocker);
            }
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
        if readiness.pr_head_sha.as_deref() != Some(evidence.head_sha.as_str()) {
            blockers.push(DeterministicBlocker::HeadMismatch {
                observed: evidence.head_sha.clone(),
                stored: readiness.pr_head_sha.clone(),
            });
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

        if !evidence
            .head_repository
            .as_deref()
            .is_some_and(|head_repo| head_repo.eq_ignore_ascii_case(&evidence.owner_repo))
        {
            blockers.push(DeterministicBlocker::ForkHeadNotAllowed {
                base_repository: evidence.owner_repo.clone(),
                head_repository: evidence.head_repository.clone(),
            });
        }
        match (
            evidence.base_ref_name.as_deref().filter(|s| !s.is_empty()),
            evidence.base_default_branch.as_deref().filter(|s| !s.is_empty()),
        ) {
            (Some(base_ref), Some(default_branch)) if base_ref == default_branch => {}
            _ => {
                blockers.push(DeterministicBlocker::NonDefaultBaseBranch {
                    base_ref: evidence.base_ref_name.clone(),
                    default_branch: evidence.base_default_branch.clone(),
                });
            }
        }

        match live_probe {
            Some(probe) => match &probe.state {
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
            },
            None => {
                blockers.push(DeterministicBlocker::LiveProbeUnavailable {
                    reason: probe_error
                        .unwrap_or("live PR readiness probe is required for automatic merge admission")
                        .to_owned(),
                });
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
                let gate_branch: Option<&str> = match &mech {
                    MergeMechanism::TrunkQueue { target_branch } => {
                        if self.trunk_backend.is_none() {
                            blockers.push(DeterministicBlocker::TrunkBackendUnavailable);
                            None
                        } else {
                            Some(target_branch.as_str())
                        }
                    }
                    MergeMechanism::Direct => evidence
                        .base_ref_name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| evidence.base_default_branch.as_deref().filter(|s| !s.is_empty())),
                };
                if let Some(branch) = gate_branch {
                    match self
                        .auth_gate
                        .verify_required_on_base_branch(&evidence.owner_repo, branch)
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => blockers.push(DeterministicBlocker::TrunkAuthorizationGateNotRequired {
                            target_branch: branch.to_owned(),
                        }),
                        Err(err) => blockers.push(DeterministicBlocker::TrunkAuthorizationGateUnreadable {
                            reason: format!("{err:#}"),
                        }),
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

        let (Some(policy_mode), Some(evidence), Some(readiness)) = (
            observation.policy_mode,
            observation.evidence.as_ref(),
            observation.readiness.as_ref(),
        ) else {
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
        if let Some(failed) = self
            .publish_pre_submit_gate(decision, &accepted.intent.id, evidence)
            .await?
        {
            return Ok(failed);
        }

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
                let detail = boss_engine_storage_values::merge_queue_section::queued_no_position_detail_with_url(None);
                if receipt.merged_immediately {
                    self.work_db.record_github_auto_merge_armed(
                        &decision.id,
                        &accepted.intent.id,
                        &decision.work_item_id,
                        &decision.pr_url,
                        &receipt.head_sha,
                        &receipt_desc,
                        &detail,
                        true,
                    )?;
                    self.publish_item_change(&readiness.product_id, &decision.work_item_id, "auto_merge_submitted")
                        .await;
                    return Ok(AutomaticAdmissionOutcome::MergedImmediately {
                        decision_id: decision.id.clone(),
                        intent_id: accepted.intent.id.clone(),
                    });
                }

                let still_enabled = self.is_enabled();
                let armed_ok = still_enabled
                    && self.work_db.record_github_auto_merge_armed(
                        &decision.id,
                        &accepted.intent.id,
                        &decision.work_item_id,
                        &decision.pr_url,
                        &receipt.head_sha,
                        &receipt_desc,
                        &detail,
                        false,
                    )?;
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

                self.request_pr_reconcile(&decision.pr_url);
                self.publish_item_change(&readiness.product_id, &decision.work_item_id, "auto_merge_submitted")
                    .await;
                Ok(AutomaticAdmissionOutcome::Armed {
                    decision_id: decision.id.clone(),
                    intent_id: accepted.intent.id.clone(),
                    receipt: receipt_desc,
                })
            }
            Err(err) if err.is::<MergeNotAnswered>() => self.uncertain_submission(decision, &accepted.intent.id, &err),
            Err(err) => self.fail_submission(
                decision,
                &accepted.intent.id,
                "github_submission_refused",
                format!("{err:#}"),
            ),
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
            return self.fail_submission(
                decision,
                &accepted.intent.id,
                "trunk_backend_unavailable",
                "Trunk backend client is not configured".to_owned(),
            );
        };

        // Re-check live GitHub readiness on the exact approved head immediately
        // before submitting to Trunk (fail closed if unavailable or changed).
        match self.pr_probe.probe(&decision.pr_url).await {
            Ok(probe) => {
                if let Err(reason) = verify_probe_ready_for_head(&probe, &evidence.head_sha) {
                    return self.fail_submission(decision, &accepted.intent.id, "trunk_live_readiness_failed", reason);
                }
            }
            Err(err) => {
                return self.fail_submission(
                    decision,
                    &accepted.intent.id,
                    "trunk_live_probe_unavailable",
                    format!("live PR readiness probe unavailable before Trunk submit: {err:#}"),
                );
            }
        }

        if let Some(failed) = self
            .publish_pre_submit_gate(decision, &accepted.intent.id, evidence)
            .await?
        {
            return Ok(failed);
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
                self.uncertain_submission(decision, &accepted.intent.id, &err)
            }
            Err(err) => {
                let _ = self.work_db.delete_trunk_merge_intent(&trunk_row.id);
                self.fail_submission(
                    decision,
                    &accepted.intent.id,
                    "trunk_submission_refused",
                    format!("{err:#}"),
                )
            }
        }
    }

    /// Live kill-switch handler: turning `automatic_merge_intent` OFF revokes
    /// active automatic state immediately; turning it ON bumps `control_epoch`.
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
    async fn publish_approved_for_revoked(&self, revoked: &[RevokedAutoMerge], description: &str) {
        for item in revoked {
            if let Some((owner, repo, _)) = parse_pr_url_parts(&item.pr_url)
                && !item.head_sha.is_empty()
            {
                let slug = format!("{owner}/{repo}");
                if let Err(err) = self
                    .auth_gate
                    .publish_approved(&slug, &item.head_sha, description)
                    .await
                {
                    tracing::warn!(pr_url = %item.pr_url, ?err, "auto_merge: failed to publish approve-everything status");
                } else {
                    self.approved_gate_heads
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((slug, item.head_sha.clone()));
                }
            }
        }
    }

    pub async fn enforce_kill_switch_stop(&self, reason: &str) -> Result<Vec<RevokedAutoMerge>> {
        let _guard = self.kill_switch_gate.write().await;
        let detail = "Automatic merge stopped: automatic_merge_intent kill switch is off.";
        let revoked = self.work_db.revoke_all_automatic_merges(reason, detail)?;
        self.restore_denied_heads(None, "Automatic merge kill switch off: approved by default.")
            .await;
        self.publish_approved_for_revoked(&revoked, "Automatic merge kill switch off: approved.")
            .await;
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
            && is_active_decision_status(&current.status)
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

    /// Reconcile automatic-merge state on every PR probe observation.
    pub async fn reconcile_observed_pr(&self, candidate: &PendingMergeCheck, probe: &PrLifecycleProbe) {
        let canonical = canonical_pr_url(&candidate.pr_url).unwrap_or_else(|| candidate.pr_url.clone());
        let current = match self.work_db.current_auto_merge(&canonical) {
            Ok(current) => current,
            Err(err) => {
                tracing::warn!(pr_url = %canonical, ?err, "auto_merge: failed to read current state on probe");
                return;
            }
        };

        let mut head_denied = false;

        if let Some(ref active) = current {
            if is_active_decision_status(&active.status) && !self.is_enabled() {
                let _ = self.enforce_kill_switch_stop("observed_while_kill_switch_off").await;
            }

            // Always reconcile unresolved submissions regardless of decision status.
            if self
                .work_db
                .has_unresolved_auto_merge_submission(&candidate.work_item_id, &canonical)
                .unwrap_or(false)
            {
                let _ = self.reconcile_uncertain_decision(active).await;
            }

            // Refresh the active decision's repository policy independently of
            // head changes so policy edits or removal revoke armed merges.
            let still_active = self
                .work_db
                .current_auto_merge(&canonical)
                .ok()
                .flatten()
                .is_some_and(|c| is_active_decision_status(&c.status));
            if still_active && let Some((owner, repo, _)) = parse_pr_url_parts(&canonical) {
                let slug = format!("{owner}/{repo}");
                let repo_remote = format!("https://github.com/{slug}.git");
                let _ = self.load_and_sync_policy(Some(&repo_remote), Some(&slug)).await;
            }

            let refreshed = self.work_db.current_auto_merge(&canonical).ok().flatten();
            let active = refreshed.as_ref().unwrap_or(active);
            let is_active = is_active_decision_status(&active.status);

            match &probe.state {
                PrLifecycleState::Open(_) => {
                    let has_active_gh = self
                        .work_db
                        .get_active_github_merge_intent(&candidate.work_item_id, &canonical)
                        .ok()
                        .flatten()
                        .is_some();
                    let has_active_trunk = self
                        .work_db
                        .get_active_trunk_merge_intent(&candidate.work_item_id)
                        .ok()
                        .flatten()
                        .is_some();
                    let has_disarm_pending = self
                        .work_db
                        .merge_disarm_pending(&candidate.work_item_id, &canonical)
                        .unwrap_or(false);
                    let still_cancelling = has_disarm_pending || has_active_gh || has_active_trunk;

                    if !is_active {
                        for (active_backend, is_trunk, detail) in [
                            (
                                has_active_gh,
                                false,
                                "Automatic merge invalidated while GitHub queue entry was active; queued disarm.",
                            ),
                            (
                                has_active_trunk,
                                true,
                                "Automatic merge invalidated while Trunk entry was active; queued withdraw.",
                            ),
                        ] {
                            if active_backend {
                                let _ = self.work_db.enqueue_auto_merge_late_disarm(
                                    &candidate.work_item_id,
                                    &canonical,
                                    &active.head_sha,
                                    &active.decision_id,
                                    detail,
                                    is_trunk,
                                );
                            }
                        }
                    }

                    if let Some(obs_head) = probe.head_ref_oid.as_deref().filter(|s| !s.is_empty())
                        && obs_head != active.head_sha
                    {
                        if is_active || still_cancelling {
                            head_denied = true;
                            if let Some((owner, repo, _)) = parse_pr_url_parts(&canonical) {
                                let slug = format!("{owner}/{repo}");
                                let desc = format!(
                                    "Automatic merge revoked: head moved from {} to {} before cancellation confirmed.",
                                    short_sha(&active.head_sha),
                                    short_sha(obs_head)
                                );
                                self.deny_head_durably(&active.decision_id, &slug, obs_head, &desc)
                                    .await;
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
                    } else if !is_active && !still_cancelling && self.has_denied_heads(&canonical) {
                        self.on_disarm_confirmed(&canonical, probe.head_ref_oid.as_deref())
                            .await;
                    }
                }
                PrLifecycleState::Merged | PrLifecycleState::ClosedUnmerged => {
                    if matches!(probe.state, PrLifecycleState::Merged) {
                        let _ = self.work_db.record_auto_merge_merged(
                            &candidate.work_item_id,
                            &canonical,
                            &active.decision_id,
                            active.intent_id.as_deref(),
                        );
                    }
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

        // Approve-by-default publication on the per-head authorization gate for
        // EVERY observed open head that is not explicitly denied (ordinary PRs,
        // human-requested PRs, and flag-off PRs alike).
        if !head_denied
            && matches!(probe.state, PrLifecycleState::Open(_))
            && let Some(obs_head) = probe.head_ref_oid.as_deref().filter(|s| !s.is_empty())
            && let Some((owner, repo, _)) = parse_pr_url_parts(&canonical)
        {
            let slug = format!("{owner}/{repo}");
            self.ensure_head_approved_by_default(
                &slug,
                obs_head,
                "Approved by default: no conflicting automatic merge.",
            )
            .await;
        }

        // Read-only observation path on clean, mergeable open PRs: gated by
        // `automatic_merge_observation` (default ON) and deduplicated per
        // `(pr_url, head_sha, evidence_generation)`.
        if self.is_observation_enabled()
            && let PrLifecycleState::Open(open) = &probe.state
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
        let desc = "Automatic merge cancellation confirmed: approved by default.";
        self.restore_denied_heads(Some(&canonical), desc).await;
        if let Some(head) = current_head_sha.filter(|s| !s.is_empty())
            && let Some((owner, repo, _)) = parse_pr_url_parts(&canonical)
        {
            let slug = format!("{owner}/{repo}");
            self.ensure_head_approved_by_default(&slug, head, desc).await;
        }
    }

    /// Finish the async half of a synchronous boot-time kill-switch revocation:
    /// reset per-head authorization gate statuses to approve-everything and
    /// publish revocation notifications.
    pub async fn finish_startup_revocations(&self, revoked: &[RevokedAutoMerge]) {
        self.restore_denied_heads(None, "Automatic merge kill switch off: approved by default.")
            .await;
        self.publish_approved_for_revoked(revoked, "Automatic merge kill switch off: approved.")
            .await;
        self.notify_revocations(revoked, "auto_merge_kill_switch_stopped").await;
    }

    /// Boot-time reconciliation for crash recovery and restart safety:
    /// - Enforces kill-switch stop if `automatic_merge_intent` is off on boot
    ///   (no-op when no active automatic state, unresolved submissions, or
    ///   persisted denied heads exist).
    /// - Reconciles EVERY `submission_attempted` / `submission_uncertain`
    ///   decision regardless of decision status against live GitHub/Trunk state
    ///   without blindly resubmitting.
    /// - Verifies the per-head authorization gate status on active automatic
    ///   submissions and alerts if missing status cannot be repaired.
    async fn reconcile_all_unresolved(&self, report: &mut StartupReconcileReport) -> Result<()> {
        for unresolved in self.work_db.list_unresolved_auto_merge_submissions()? {
            match self.reconcile_uncertain_decision(&unresolved).await? {
                UncertainResolution::Armed => report.reconciled_armed += 1,
                UncertainResolution::Merged => report.reconciled_merged += 1,
                UncertainResolution::Failed => report.reconciled_failed += 1,
                UncertainResolution::DisarmQueued => report.reconciled_disarm_queued += 1,
                UncertainResolution::None => {}
            }
        }
        Ok(())
    }

    pub async fn reconcile_startup(&self) -> Result<StartupReconcileReport> {
        let mut report = StartupReconcileReport::default();
        if !self.is_enabled() {
            if !self.work_db.has_pending_auto_merge_work()? {
                return Ok(report);
            }
            let revoked = self.enforce_kill_switch_stop("startup_kill_switch_off").await?;
            report.revoked_for_kill_switch = revoked.len();
            self.reconcile_all_unresolved(&mut report).await?;
            return Ok(report);
        }
        self.reconcile_all_unresolved(&mut report).await?;

        let active_rows = self.work_db.list_current_auto_merge()?;
        for current in active_rows {
            if current.status == AUTO_MERGE_STATUS_ARMED
                && let Some((owner, repo, _)) = parse_pr_url_parts(&current.pr_url)
            {
                let slug = format!("{owner}/{repo}");
                match self.auth_gate.read_status(&slug, &current.head_sha).await {
                    Ok(Some(state)) if state == "success" => {
                        self.approved_gate_heads
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert((slug, current.head_sha.clone()));
                    }
                    Ok(_) | Err(_) => {
                        let desc = format!(
                            "Automatic merge authorized for {} (repaired on restart)",
                            short_sha(&current.head_sha)
                        );
                        match self.auth_gate.publish_approved(&slug, &current.head_sha, &desc).await {
                            Ok(()) => {
                                self.approved_gate_heads
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert((slug, current.head_sha.clone()));
                                report.gate_repaired += 1;
                            }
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
                || ev.event == crate::work::AUTO_MERGE_EVENT_DISARM_PENDING
        });
        if !needs_reconcile {
            return Ok(UncertainResolution::None);
        }

        let still_authorized = self.is_enabled() && current.status == AUTO_MERGE_STATUS_ACCEPTED;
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
                    let _ = self.work_db.record_auto_merge_merged(
                        &current.work_item_id,
                        &current.pr_url,
                        &current.decision_id,
                        current.intent_id.as_deref(),
                    );
                    Ok(UncertainResolution::Merged)
                }
                Some(obs)
                    if !obs.state.eq_ignore_ascii_case("cancelled") && !obs.state.eq_ignore_ascii_case("failed") =>
                {
                    if still_authorized
                        && let Some(intent_id) = current.intent_id.as_deref()
                        && obs.pr_sha.as_deref() == Some(current.head_sha.as_str())
                    {
                        let receipt = format!("reconciled_trunk_live@{}", current.head_sha);
                        let _ = self
                            .work_db
                            .record_auto_merge_armed(&current.decision_id, intent_id, &receipt)?;
                        Ok(UncertainResolution::Armed)
                    } else {
                        if let Some(bad_sha) = obs.pr_sha.as_deref().filter(|s| !s.is_empty())
                            && bad_sha != current.head_sha
                        {
                            self.deny_head_durably(
                                &current.decision_id,
                                &trunk_row.repo,
                                bad_sha,
                                "Automatic merge revoked: Trunk head mismatched during restart reconciliation.",
                            )
                            .await;
                        }
                        let _ = self.work_db.invalidate_auto_merge_for_pr(
                            &current.pr_url,
                            "reconcile_head_or_auth_mismatch",
                            Some("Automatic merge ended: Trunk entry was live after revocation or head mismatch."),
                        );
                        self.work_db.enqueue_auto_merge_late_disarm(
                            &current.work_item_id,
                            &current.pr_url,
                            &current.head_sha,
                            &current.decision_id,
                            "Trunk entry live for revoked or mismatched automatic decision during reconciliation.",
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
                    self.work_db.record_auto_merge_submission_reconciled_not_submitted(
                        &current.pr_url,
                        &current.decision_id,
                        current.intent_id.as_deref(),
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
                let _ = self.work_db.record_auto_merge_merged(
                    &current.work_item_id,
                    &current.pr_url,
                    &current.decision_id,
                    current.intent_id.as_deref(),
                );
                return Ok(UncertainResolution::Merged);
            }
            if snapshot.entry.is_some() || snapshot.auto_merge {
                if still_authorized
                    && let Some(intent_id) = current.intent_id.as_deref()
                    && snapshot.head_oid == current.head_sha
                    && !snapshot.auto_merge
                {
                    let receipt = format!(
                        "reconciled_github_queued:{}@{}",
                        snapshot.entry_id.as_deref().unwrap_or("entry"),
                        snapshot.head_oid
                    );
                    let detail =
                        boss_engine_storage_values::merge_queue_section::queued_no_position_detail_with_url(None);
                    let armed = self.work_db.record_github_auto_merge_armed(
                        &current.decision_id,
                        intent_id,
                        &current.work_item_id,
                        &current.pr_url,
                        &snapshot.head_oid,
                        &receipt,
                        &detail,
                        false,
                    )?;
                    if armed {
                        return Ok(UncertainResolution::Armed);
                    }
                }
                if let Some((owner, repo, _)) = parse_pr_url_parts(&current.pr_url)
                    && !snapshot.head_oid.is_empty()
                    && snapshot.head_oid != current.head_sha
                {
                    let slug = format!("{owner}/{repo}");
                    self.deny_head_durably(
                        &current.decision_id,
                        &slug,
                        &snapshot.head_oid,
                        "Automatic merge revoked: head mismatch discovered during restart reconciliation.",
                    )
                    .await;
                }
                let _ = self.work_db.invalidate_auto_merge_for_pr(
                    &current.pr_url,
                    "reconcile_head_or_mode_mismatch",
                    Some("Automatic merge ended: GitHub merge state did not match head-bound authorization."),
                );
                self.work_db.enqueue_auto_merge_late_disarm(
                    &current.work_item_id,
                    &current.pr_url,
                    &current.head_sha,
                    &current.decision_id,
                    "GitHub queue/auto-merge state live for revoked or mismatched decision during reconciliation.",
                    false,
                )?;
                self.request_pr_reconcile(&current.pr_url);
                Ok(UncertainResolution::DisarmQueued)
            } else {
                self.work_db.record_auto_merge_submission_reconciled_not_submitted(
                    &current.pr_url,
                    &current.decision_id,
                    current.intent_id.as_deref(),
                    "reconciled_not_submitted",
                    "GitHub had no merge queue entry for uncertain submission; ended without resubmitting.",
                )?;
                Ok(UncertainResolution::Failed)
            }
        }
    }

    async fn restore_denied_heads(&self, pr_url: Option<&str>, description: &str) {
        let pending = match self.work_db.auto_merge_denied_heads(pr_url) {
            Ok(items) => items,
            Err(err) => {
                tracing::warn!(?err, "auto_merge: failed to read persisted denied heads");
                return;
            }
        };
        for item in pending {
            if item.owner_repo.is_empty() || item.head_sha.is_empty() {
                continue;
            }
            match self
                .auth_gate
                .publish_approved(&item.owner_repo, &item.head_sha, description)
                .await
            {
                Ok(()) => {
                    if let Err(err) = self.work_db.record_auto_merge_head_denial_cleared(
                        &item.decision_id,
                        &item.owner_repo,
                        &item.head_sha,
                    ) {
                        tracing::warn!(
                            pr_url = %item.pr_url,
                            head = %item.head_sha,
                            ?err,
                            "auto_merge: failed to record cleared denied head"
                        );
                    }
                    self.approved_gate_heads
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((item.owner_repo, item.head_sha));
                }
                Err(err) => {
                    tracing::warn!(
                        pr_url = %item.pr_url,
                        head = %item.head_sha,
                        ?err,
                        "auto_merge: failed to clear denied auth-gate status; keeping pending for retry"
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

fn observation_without_readiness(
    work_item_id: &str,
    canonical_pr: &str,
    evidence: CapturedPrEvidence,
) -> EligibilityObservation {
    EligibilityObservation::builder()
        .work_item_id(work_item_id)
        .pr_url(canonical_pr)
        .head_sha(&evidence.head_sha)
        .base_sha(&evidence.base_sha)
        .diff_digest(&evidence.diff_digest)
        .categories(Vec::new())
        .eligible(false)
        .blockers(vec![DeterministicBlocker::WorkItemMissing])
        .evidence(evidence)
        .build()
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
    let l = format!("{err:#}").to_ascii_lowercase();
    "timeout|timed out|connection reset|eof|network|502|503|504|transport"
        .split('|')
        .any(|k| l.contains(k))
}

fn verify_probe_ready_for_head(probe: &PrLifecycleProbe, expected_head_sha: &str) -> std::result::Result<(), String> {
    let PrLifecycleState::Open(open) = &probe.state else {
        return Err("PR is no longer open before Trunk submit".to_owned());
    };
    if probe.head_ref_oid.as_deref() != Some(expected_head_sha) {
        return Err(format!(
            "PR head changed before Trunk submit (expected {expected_head_sha}, observed {:?})",
            probe.head_ref_oid
        ));
    }
    if probe.raw_merge_state_status.eq_ignore_ascii_case("DRAFT") {
        return Err("PR is a draft".to_owned());
    }
    if matches!(probe.review, PrReviewState::ChangesRequested { .. }) {
        return Err("PR has changes requested".to_owned());
    }
    if probe.review == PrReviewState::Required {
        return Err("PR still requires review".to_owned());
    }
    if open.mergeability != OpenPrMergeability::Clean {
        return Err(format!("PR mergeability is not clean ({:?})", open.mergeability));
    }
    if open.ci != OpenPrCiStatus::Clean {
        return Err(format!("PR CI is not green ({:?})", open.ci));
    }
    Ok(())
}

fn is_active_decision_status(status: &str) -> bool {
    matches!(
        status,
        crate::work::AUTO_MERGE_STATUS_PROPOSED | AUTO_MERGE_STATUS_ACCEPTED | AUTO_MERGE_STATUS_ARMED
    )
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

#[cfg(test)]
#[path = "auto_merge_tests.rs"]
mod tests;
