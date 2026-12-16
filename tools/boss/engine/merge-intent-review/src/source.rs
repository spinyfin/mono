use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;

use crate::lockfile::{LockfileVerification, LockfileVerifier, LockfileVerifyRequest};

/// Why a comparison could not be built. Retryable fetch failures are transient; incomplete
/// GitHub evidence is deterministic and must never look like an unchanged patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    Fetch(String),
    Incomplete(String),
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fetch(detail) | Self::Incomplete(detail) => f.write_str(detail),
        }
    }
}

impl SourceError {
    fn fetch(err: impl std::fmt::Display) -> Self {
        classify_fetch_error(&err.to_string())
    }

    fn incomplete(err: impl std::fmt::Display) -> Self {
        Self::Incomplete(err.to_string())
    }
}

/// A complete, pinned contribution of one PR head relative to its merge base.
#[derive(Debug, Serialize)]
pub struct PrDiff {
    pub merge_base: String,
    pub head: String,
    pub files: Vec<FilePatch>,
    #[serde(skip)]
    pub positioned_patches: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct FilePatch {
    pub path: String,
    pub previous_path: Option<String>,
    pub status: String,
    pub patch: String,
    #[serde(flatten)]
    pub evidence: FileEvidence,
}

/// Content identity and classification for files without a text patch.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct FileEvidence {
    pub blob_sha: Option<String>,
    pub binary: Option<BinaryChange>,
    /// True only when unified-diff headers positively confirmed a 100% pure,
    /// non-binary, unchanged-mode rename or copy for a patchless entry.
    #[serde(skip)]
    pub pure_rename_verified: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BinaryChange {
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct RangeDiff {
    #[serde(rename = "original_pr_change")]
    pub before: PrDiff,
    #[serde(rename = "conflict_fix_result")]
    pub after: PrDiff,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub verified_lockfiles: Vec<String>,
    /// Preserve generated-file evidence for people without sending it to the model.
    #[serde(skip)]
    pub verified_patches: VerifiedFilePatches,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_main: Option<PrDiff>,
}

#[derive(Debug, Default)]
pub struct VerifiedFilePatches {
    pub before: Vec<FilePatch>,
    pub after: Vec<FilePatch>,
}

impl RangeDiff {
    pub fn new(before: PrDiff, after: PrDiff) -> Self {
        Self {
            before,
            after,
            verified_lockfiles: Vec::new(),
            verified_patches: VerifiedFilePatches::default(),
            current_main: None,
        }
    }
}

#[async_trait::async_trait]
pub trait SourceFetcher: Sync {
    async fn metadata(&self, pr_url: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError>;
    async fn compare(&self, repository: &str, base: &str, head: &str) -> Result<Value, SourceError>;
    async fn compare_diff(&self, repository: &str, base: &str, head: &str) -> Result<String, SourceError> {
        let _ = (repository, base, head);
        Err(SourceError::incomplete("unified diff fallback is unavailable"))
    }
}

pub(super) struct GithubFetcher;

#[async_trait::async_trait]
impl SourceFetcher for GithubFetcher {
    async fn metadata(&self, pr_url: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        boss_github::pr_files::fetch_pr_comparison_metadata(pr_url)
            .await
            .map_err(|err| SourceError::fetch(format!("{err:#}")))
    }

    async fn compare(&self, repository: &str, base: &str, head: &str) -> Result<Value, SourceError> {
        load_diff(repository, base, head).await
    }

    async fn compare_diff(&self, repository: &str, base: &str, head: &str) -> Result<String, SourceError> {
        boss_github::compare::gh_compare_diff(repository, base, head)
            .await
            .map_err(|err| SourceError::fetch(format!("{err:#}")))
    }
}

/// Comparison with generated-lockfile verification switched off.
///
/// GitHub's JSON compare leaves `files[].patch` out for a large text change,
/// while the unified diff media type still carries the full text. An ordinary
/// file's omitted patch is therefore recovered from the unified diff here too:
/// that recovery is not lockfile verification, and a large source file must
/// not send the merge to a human on either path. Generated lockfiles keep
/// requiring an inline patch while their verification is off, because
/// regeneration is the only evidence this gate accepts for them.
pub(super) async fn load_using(
    fetcher: &dyn SourceFetcher,
    pr_url: &str,
    approved: &str,
    repaired: &str,
) -> Result<RangeDiff, SourceError> {
    load_unverified(fetcher, pr_url, approved, repaired, false).await
}

/// Remediation review excludes eligible generated lockfiles before completeness checks.
pub(super) async fn load_remediation_using(
    fetcher: &dyn SourceFetcher,
    pr_url: &str,
    approved: &str,
    repaired: &str,
) -> Result<RangeDiff, SourceError> {
    load_unverified(fetcher, pr_url, approved, repaired, true).await
}

async fn load_unverified(
    fetcher: &dyn SourceFetcher,
    pr_url: &str,
    approved: &str,
    repaired: &str,
    ignore_generated_lockfiles: bool,
) -> Result<RangeDiff, SourceError> {
    let metadata = fetcher.metadata(pr_url).await?;
    let (repository, base, heads) = comparison_endpoints(&metadata, approved, repaired)?;
    // Both comparisons use the pinned base tip; GitHub computes each head's
    // own merge base, including across force-pushed rebases.
    let before = fetcher.compare(repository, base, heads[0]).await?;
    let after = fetcher.compare(repository, base, heads[1]).await?;

    let (mut before_raw, mut after_raw) = parse_comparison_pair(&metadata, approved, repaired, &before, &after)?;
    if ignore_generated_lockfiles {
        let eligible: BTreeSet<String> = before_raw
            .entries
            .iter()
            .chain(&after_raw.entries)
            .map(|entry| entry.file.filename.clone())
            .filter(|path| is_eligible_lockfile_path(&before_raw, &after_raw, path))
            .collect();
        before_raw
            .entries
            .retain(|entry| !eligible.contains(&entry.file.filename));
        after_raw
            .entries
            .retain(|entry| !eligible.contains(&entry.file.filename));
    }
    let mut omitted = collect_missing_text_patch_paths(&before_raw, &after_raw);
    omitted.retain(|path| !is_eligible_lockfile_path(&before_raw, &after_raw, path));
    recover_omitted_text_patches(fetcher, repository, &mut before_raw, &mut after_raw, &omitted).await?;

    Ok(RangeDiff::new(
        finalize_raw_diff(before_raw)?,
        finalize_raw_diff(after_raw)?,
    ))
}

pub(super) async fn load_verified(
    fetcher: &dyn SourceFetcher,
    lockfile_verifier: Option<&dyn LockfileVerifier>,
    pr_url: &str,
    approved: &str,
    repaired: &str,
) -> Result<RangeDiff, SourceError> {
    let metadata = fetcher.metadata(pr_url).await?;
    let (repository, base, heads) = comparison_endpoints(&metadata, approved, repaired)?;
    let before = fetcher.compare(repository, base, heads[0]).await?;
    let after = fetcher.compare(repository, base, heads[1]).await?;

    let (mut before_raw, mut after_raw) = parse_comparison_pair(&metadata, approved, repaired, &before, &after)?;

    let lockfiles_to_verify = select_lockfiles_for_verification(&before_raw, &after_raw);
    let mut verified_lockfiles = Vec::new();
    let mut verified_before = Vec::new();
    let mut verified_after = Vec::new();
    if !lockfiles_to_verify.is_empty()
        && let Some(verifier) = lockfile_verifier
    {
        let request = LockfileVerifyRequest {
            pr_url: pr_url.to_owned(),
            base_repository: metadata.base_repository.clone(),
            merge_base: after_raw.merge_base.clone(),
            repaired_head: repaired.to_owned(),
            lockfiles: lockfiles_to_verify.clone(),
        };
        match verifier.verify(&request).await {
            LockfileVerification::Verified => {
                reject_lockfile_mode_or_type_changes(
                    fetcher,
                    repository,
                    &before_raw,
                    &after_raw,
                    &lockfiles_to_verify,
                )
                .await?;
                let verified_set: BTreeSet<&str> = lockfiles_to_verify.iter().map(String::as_str).collect();
                verified_before = take_verified_patches(&mut before_raw, &verified_set);
                verified_after = take_verified_patches(&mut after_raw, &verified_set);
                verified_lockfiles = lockfiles_to_verify;
            }
            LockfileVerification::Rejected(detail) => return Err(SourceError::Incomplete(detail)),
            LockfileVerification::Transient(detail) => return Err(SourceError::Fetch(detail)),
        }
    }

    let omitted = collect_missing_text_patch_paths(&before_raw, &after_raw);
    recover_omitted_text_patches(fetcher, repository, &mut before_raw, &mut after_raw, &omitted).await?;

    Ok(RangeDiff {
        before: finalize_raw_diff(before_raw)?,
        after: finalize_raw_diff(after_raw)?,
        verified_lockfiles,
        verified_patches: VerifiedFilePatches {
            before: verified_before,
            after: verified_after,
        },
        current_main: None,
    })
}

/// Collect main's changes from the approved merge base, pinned to one metadata read.
/// Keep only PR paths before validating text patches, so unrelated binary files do
/// not prevent a comparison. Inventory truncation and relevant missing patches still fail closed.
pub(super) async fn load_current_main(
    fetcher: &dyn SourceFetcher,
    pr_url: &str,
    comparison: &mut RangeDiff,
) -> Result<(), SourceError> {
    let metadata = fetcher.metadata(pr_url).await?;
    let (repository, base, _) = comparison_endpoints(&metadata, &comparison.before.head, &comparison.after.head)?;
    let value = fetcher.compare(repository, &comparison.before.merge_base, base).await?;
    let mut raw = parse_raw_diff(&value, base)?;
    if raw.merge_base != comparison.before.merge_base {
        return Err(SourceError::incomplete(
            "main no longer descends from the approved merge base",
        ));
    }
    let paths: BTreeSet<&str> = comparison
        .before
        .files
        .iter()
        .chain(&comparison.after.files)
        .flat_map(|file| std::iter::once(file.path.as_str()).chain(file.previous_path.as_deref()))
        .collect();
    raw.entries.retain(|entry| {
        paths.contains(entry.file.filename.as_str())
            || entry
                .file
                .previous_filename
                .as_deref()
                .is_some_and(|path| paths.contains(path))
    });
    let missing = collect_missing_text_patch_paths(&raw, &raw);
    if !missing.is_empty() {
        populate_missing_patches_from_diff(fetcher, repository, &mut raw, &missing).await?;
    }
    comparison.current_main = Some(finalize_raw_diff(raw)?);
    Ok(())
}

pub(super) fn comparison_endpoints<'a>(
    metadata: &'a boss_github::pr_files::PrComparisonMetadata,
    approved: &'a str,
    repaired: &'a str,
) -> Result<(&'a str, &'a str, [&'a str; 2]), SourceError> {
    if metadata.head_sha != repaired {
        return Err(SourceError::Incomplete(
            "PR changed while collecting its repair review".into(),
        ));
    }
    Ok((&metadata.base_repository, &metadata.base_sha, [approved, repaired]))
}

/// Parses both sides of a comparison and checks the repaired side against the
/// PR's own changed-file count, so a short inventory can never pass for a
/// complete one.
fn parse_comparison_pair(
    metadata: &boss_github::pr_files::PrComparisonMetadata,
    approved: &str,
    repaired: &str,
    before: &Value,
    after: &Value,
) -> Result<(RawDiff, RawDiff), SourceError> {
    let before = parse_raw_diff(before, approved)?;
    let after = parse_raw_diff(after, repaired)?;
    if after.entries.len() as u64 != metadata.changed_files {
        return Err(SourceError::incomplete("incomplete repaired PR inventory"));
    }
    Ok((before, after))
}

/// Assembles a comparison from inline JSON patches alone, with no fetcher to
/// recover an omitted patch from. Unit tests use it to exercise inventory
/// parsing and normalization directly.
#[cfg(test)]
pub(super) fn assemble(
    metadata: &boss_github::pr_files::PrComparisonMetadata,
    approved: &str,
    repaired: &str,
    before: &Value,
    after: &Value,
) -> Result<RangeDiff, SourceError> {
    comparison_endpoints(metadata, approved, repaired)?;
    let (before, after) = parse_comparison_pair(metadata, approved, repaired, before, after)?;
    Ok(RangeDiff::new(finalize_raw_diff(before)?, finalize_raw_diff(after)?))
}

async fn load_diff(repository: &str, base: &str, head: &str) -> Result<Value, SourceError> {
    let json = boss_github::compare::gh_compare_jq(repository, base, head, ".")
        .await
        .map_err(|err| SourceError::fetch(format!("{err:#}")))?;
    serde_json::from_str(&json).map_err(SourceError::incomplete)
}

/// The shared helpers return untyped errors. Recognize explicit retry signals
/// at this boundary; unknown or malformed responses require human review.
pub(super) fn classify_fetch_error(detail: &str) -> SourceError {
    let lower = detail.to_ascii_lowercase();
    if [
        "failed to parse",
        "metadata is missing",
        "requires a canonical github pr url",
    ]
    .iter()
    .any(|signal| lower.contains(signal))
    {
        return SourceError::Incomplete(detail.into());
    }
    let status = boss_github::gh_runner::parse_http_status_from_stderr(detail);
    let retryable = match status {
        Some(code) => {
            code == 429
                || (500..=599).contains(&code)
                || (code == 403 && (lower.contains("rate limit") || lower.contains("secondary rate")))
        }
        None => boss_github::availability::is_unanswered_failure(detail),
    };
    if retryable {
        SourceError::Fetch(detail.into())
    } else {
        SourceError::Incomplete(detail.into())
    }
}

struct RawEntry {
    file: boss_github::pr_files::PrFileInventoryEntry,
    blob_sha: Option<String>,
    binary: Option<BinaryChange>,
    size_bytes: Option<u64>,
    pure_rename_verified: bool,
}

struct RawDiff {
    merge_base: String,
    head: String,
    entries: Vec<RawEntry>,
}

fn take_verified_patches(raw: &mut RawDiff, paths: &BTreeSet<&str>) -> Vec<FilePatch> {
    let patches = raw
        .entries
        .iter()
        .filter(|entry| paths.contains(entry.file.filename.as_str()))
        .map(|entry| FilePatch {
            path: entry.file.filename.clone(),
            previous_path: entry.file.previous_filename.clone(),
            status: entry.file.status.clone(),
            patch: entry.file.patch.clone().unwrap_or_default(),
            evidence: FileEvidence {
                blob_sha: entry.blob_sha.clone(),
                binary: entry.binary.clone(),
                pure_rename_verified: entry.pure_rename_verified,
            },
        })
        .collect();
    raw.entries
        .retain(|entry| !paths.contains(entry.file.filename.as_str()));
    patches
}

fn parse_raw_diff(value: &Value, head: &str) -> Result<RawDiff, SourceError> {
    let merge_base = value
        .pointer("/merge_base_commit/sha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SourceError::incomplete("comparison has no merge base"))?;
    let files = value
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| SourceError::incomplete("comparison has no file inventory"))?;
    // GitHub caps compare responses at 300 files, including on paginated calls.
    // Reaching the cap is ambiguous; partial evidence can never authorize merge.
    if files.len() >= 300 {
        return Err(SourceError::incomplete("PR comparison reached GitHub's 300-file cap"));
    }
    let inventory = boss_github::pr_files::parse_paginated_pr_file_inventory(&serde_json::json!([files]))
        .map_err(SourceError::incomplete)?;
    let mut entries = Vec::with_capacity(inventory.len());
    for file in inventory {
        if is_rename_or_copy(&file.status)
            && file
                .previous_filename
                .as_deref()
                .is_none_or(|path| path.trim().is_empty())
        {
            return Err(SourceError::incomplete("rename has no previous filename"));
        }
        let metadata = files
            .iter()
            .find(|entry| entry["filename"].as_str() == Some(&file.filename));
        let is_binary = metadata.is_some_and(|entry| entry["binary"].as_bool() == Some(true));
        let blob_sha = if file.patch.is_none() || is_binary {
            Some(
                files
                    .iter()
                    .find(|entry| entry["filename"].as_str() == Some(&file.filename))
                    .and_then(|entry| entry["sha"].as_str())
                    .filter(|sha| !sha.trim().is_empty())
                    .ok_or_else(|| SourceError::incomplete("patchless file has no blob SHA"))?
                    .to_owned(),
            )
        } else {
            None
        };
        let size_bytes = metadata.and_then(|entry| entry["size"].as_u64());
        let binary = is_binary.then_some(BinaryChange { size_bytes });
        entries.push(RawEntry {
            file,
            blob_sha,
            binary,
            size_bytes,
            pure_rename_verified: false,
        });
    }
    Ok(RawDiff {
        merge_base: merge_base.into(),
        head: head.into(),
        entries,
    })
}

fn finalize_raw_diff(raw: RawDiff) -> Result<PrDiff, SourceError> {
    let mut patches = Vec::with_capacity(raw.entries.len());
    let mut positioned_patches = BTreeMap::new();
    for entry in raw.entries {
        let file = entry.file;
        if let Some(patch) = &file.patch {
            positioned_patches.insert(file.filename.clone(), patch.clone());
        }
        let patch = match file.patch {
            _ if entry.binary.is_some() => String::new(),
            None if is_pure_rename_or_copy(&file) && entry.pure_rename_verified => String::new(),
            None if is_pure_rename_or_copy(&file) => {
                return Err(SourceError::incomplete(format!(
                    "could not compare renamed file {}: missing unified diff evidence",
                    file.filename
                )));
            }
            Some(patch) => boss_engine_unified_patch::normalize(
                &patch,
                Some(boss_engine_unified_patch::ExpectedCounts {
                    additions: file.additions,
                    deletions: file.deletions,
                }),
            )
            .map_err(SourceError::incomplete)?,
            None => {
                return Err(SourceError::incomplete(format!(
                    "no complete text patch for {}",
                    file.filename
                )));
            }
        };
        patches.push(FilePatch {
            path: file.filename,
            previous_path: file.previous_filename,
            status: file.status,
            patch,
            evidence: FileEvidence {
                blob_sha: entry.blob_sha,
                binary: entry.binary,
                pure_rename_verified: entry.pure_rename_verified,
            },
        });
    }
    patches.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(PrDiff {
        merge_base: raw.merge_base,
        head: raw.head,
        files: patches,
        positioned_patches,
    })
}

/// One side from inline JSON patches alone; see [`assemble`].
#[cfg(test)]
pub(super) fn parse_diff(value: &Value, head: &str) -> Result<PrDiff, SourceError> {
    finalize_raw_diff(parse_raw_diff(value, head)?)
}

/// One side from JSON inventory plus a unified diff for patchless entries.
#[cfg(test)]
pub(super) fn parse_diff_with_unified(value: &Value, head: &str, diff_text: &str) -> Result<PrDiff, SourceError> {
    let mut raw = parse_raw_diff(value, head)?;
    let missing = collect_missing_text_patch_paths(&raw, &raw);
    if !missing.is_empty() {
        apply_unified_diff_to_raw(&mut raw, &missing, diff_text)?;
    }
    finalize_raw_diff(raw)
}

fn is_rename_or_copy(status: &str) -> bool {
    matches!(status, "renamed" | "copied")
}

fn is_pure_rename_or_copy(file: &boss_github::pr_files::PrFileInventoryEntry) -> bool {
    is_rename_or_copy(&file.status) && file.additions == 0 && file.deletions == 0
}

fn is_eligible_lockfile_entry(entry: &RawEntry) -> bool {
    entry.file.previous_filename.is_none() && matches!(entry.file.status.as_str(), "added" | "modified" | "removed")
}

fn is_eligible_lockfile_path(before: &RawDiff, after: &RawDiff, path: &str) -> bool {
    if !boss_deterministic_resolvers::is_generated_lockfile(path) {
        return false;
    }
    let before_entry = before.entries.iter().find(|entry| entry.file.filename == path);
    let after_entry = after.entries.iter().find(|entry| entry.file.filename == path);
    before_entry.is_none_or(is_eligible_lockfile_entry) && after_entry.is_none_or(is_eligible_lockfile_entry)
}

fn lockfile_status_is_mode_change(entry: &RawEntry) -> bool {
    entry.file.status == "changed"
}

fn needs_independent_mode_check(entry: &RawEntry) -> bool {
    // GitHub's JSON compare omits mode headers. Any patchless lockfile —
    // including large +N/−N omissions — must consult unified-diff headers,
    // not only the mode-only 0/0 shape.
    lockfile_status_is_mode_change(entry) || entry.file.patch.is_none()
}

/// Byte-equal regeneration cannot prove file mode or git object type. GitHub's
/// JSON compare omits mode headers, so a mode-only lockfile flip would otherwise
/// be stripped after a content match. Fail closed on unexplained mode/type
/// changes, using inventory status and unified-diff headers.
async fn reject_lockfile_mode_or_type_changes(
    fetcher: &dyn SourceFetcher,
    repository: &str,
    before: &RawDiff,
    after: &RawDiff,
    lockfiles: &[String],
) -> Result<(), SourceError> {
    for path in lockfiles {
        for raw in [before, after] {
            if let Some(entry) = raw.entries.iter().find(|entry| entry.file.filename == *path)
                && lockfile_status_is_mode_change(entry)
            {
                return Err(SourceError::incomplete(format!(
                    "file mode changed without complete mode evidence for {path}"
                )));
            }
        }
    }

    inspect_lockfile_modes_in_diff(fetcher, repository, before, lockfiles).await?;
    inspect_lockfile_modes_in_diff(fetcher, repository, after, lockfiles).await?;
    Ok(())
}

async fn inspect_lockfile_modes_in_diff(
    fetcher: &dyn SourceFetcher,
    repository: &str,
    raw: &RawDiff,
    lockfiles: &[String],
) -> Result<(), SourceError> {
    let suspects: Vec<&RawEntry> = raw
        .entries
        .iter()
        .filter(|entry| {
            lockfiles.iter().any(|path| path == &entry.file.filename) && needs_independent_mode_check(entry)
        })
        .collect();
    if suspects.is_empty() {
        return Ok(());
    }
    let diff_text = fetcher.compare_diff(repository, &raw.merge_base, &raw.head).await?;
    let parsed = crate::diff_text::parse_unified_diff(&diff_text)?;
    for entry in suspects {
        let path = entry.file.filename.as_str();
        match parsed.get(path) {
            Some(section) if section.mode_changed => {
                return Err(SourceError::incomplete(format!(
                    "file mode changed without complete mode evidence for {path}"
                )));
            }
            Some(_) => {}
            None => {
                return Err(SourceError::incomplete(format!(
                    "file mode changed without complete mode evidence for {path}"
                )));
            }
        }
    }
    Ok(())
}

fn normalized_entry(entry: &RawEntry) -> Option<(&str, String)> {
    let patch = entry.file.patch.as_deref()?;
    let normalized = boss_engine_unified_patch::normalize(
        patch,
        Some(boss_engine_unified_patch::ExpectedCounts {
            additions: entry.file.additions,
            deletions: entry.file.deletions,
        }),
    )
    .ok()?;
    Some((entry.file.status.as_str(), normalized))
}

fn select_lockfiles_for_verification(before: &RawDiff, after: &RawDiff) -> Vec<String> {
    let rename_origins: BTreeSet<&str> = before
        .entries
        .iter()
        .chain(&after.entries)
        .filter_map(|entry| entry.file.previous_filename.as_deref())
        .collect();

    let candidates: BTreeSet<&str> = before
        .entries
        .iter()
        .chain(&after.entries)
        .map(|entry| entry.file.filename.as_str())
        .filter(|path| boss_deterministic_resolvers::is_generated_lockfile(path) && !rename_origins.contains(path))
        .collect();

    let mut verify = Vec::new();
    let mut identical_lockfiles = Vec::new();
    let mut approx_lockfile_bytes = 0usize;

    for path in candidates {
        let before_entry = before.entries.iter().find(|entry| entry.file.filename == path);
        let after_entry = after.entries.iter().find(|entry| entry.file.filename == path);
        if before_entry.is_some_and(|e| !is_eligible_lockfile_entry(e))
            || after_entry.is_some_and(|e| !is_eligible_lockfile_entry(e))
        {
            continue;
        }
        match (
            before_entry.and_then(normalized_entry),
            after_entry.and_then(normalized_entry),
        ) {
            (Some(b), Some(a)) if b == a => {
                approx_lockfile_bytes += b.1.len().saturating_mul(2);
                identical_lockfiles.push(path.to_owned());
            }
            _ => verify.push(path.to_owned()),
        }
    }

    // If non-lockfile changes need model review and carrying large identical
    // lockfile patches alongside them would risk exceeding MAX_COMPARISON_BYTES,
    // verify those lockfiles positively by regeneration as well.
    let total_patch_bytes: usize = before
        .entries
        .iter()
        .chain(&after.entries)
        .filter_map(|entry| entry.file.patch.as_ref().map(String::len))
        .sum();
    if !identical_lockfiles.is_empty()
        && approx_lockfile_bytes > 0
        && total_patch_bytes.saturating_add(4096) > crate::MAX_COMPARISON_BYTES
    {
        verify.extend(identical_lockfiles);
        verify.sort();
        verify.dedup();
    }

    verify
}

/// Files whose text changed but whose patch GitHub left out of the JSON
/// compare response. A pure rename (no line changes) legitimately has no
/// patch; a file with no counted line changes is binary and stays unrecovered.
fn collect_missing_text_patch_paths(before: &RawDiff, after: &RawDiff) -> BTreeSet<String> {
    before
        .entries
        .iter()
        .chain(&after.entries)
        .filter(|entry| entry.binary.is_none() && entry.file.patch.is_none())
        .map(|entry| entry.file.filename.clone())
        .collect()
}

/// Fills in the omitted patches for `paths` on both sides from each side's own
/// unified diff (merge base to head). Whatever cannot be recovered completely
/// stays patchless and fails closed when the side is finalized: a missing
/// patch is never read as "no change".
async fn recover_omitted_text_patches(
    fetcher: &dyn SourceFetcher,
    repository: &str,
    before: &mut RawDiff,
    after: &mut RawDiff,
    paths: &BTreeSet<String>,
) -> Result<(), SourceError> {
    if paths.is_empty() {
        return Ok(());
    }
    populate_missing_patches_from_diff(fetcher, repository, before, paths).await?;
    populate_missing_patches_from_diff(fetcher, repository, after, paths).await
}

async fn populate_missing_patches_from_diff(
    fetcher: &dyn SourceFetcher,
    repository: &str,
    raw: &mut RawDiff,
    fallback_paths: &BTreeSet<String>,
) -> Result<(), SourceError> {
    if !raw
        .entries
        .iter()
        .any(|entry| fallback_paths.contains(&entry.file.filename))
    {
        return Ok(());
    }
    let diff_text = fetcher.compare_diff(repository, &raw.merge_base, &raw.head).await?;
    apply_unified_diff_to_raw(raw, fallback_paths, &diff_text)
}

fn apply_unified_diff_to_raw(
    raw: &mut RawDiff,
    fallback_paths: &BTreeSet<String>,
    diff_text: &str,
) -> Result<(), SourceError> {
    let parsed = crate::diff_text::parse_unified_diff(diff_text)?;
    for entry in &mut raw.entries {
        if !fallback_paths.contains(&entry.file.filename) {
            continue;
        }
        let Some(section) = parsed.get(&entry.file.filename) else {
            if is_pure_rename_or_copy(&entry.file) {
                return Err(SourceError::incomplete(format!(
                    "could not compare renamed file {}: missing unified diff evidence",
                    entry.file.filename
                )));
            }
            continue;
        };
        if section.mode_changed {
            return Err(SourceError::incomplete(format!(
                "file mode changed without complete mode evidence for {}",
                entry.file.filename
            )));
        }
        if section.is_binary {
            entry.binary = Some(BinaryChange {
                size_bytes: entry.size_bytes,
            });
            continue;
        }
        if let Some(patch) = &section.patch {
            entry.file.patch = Some(patch.clone());
            entry.blob_sha = None;
        } else if is_pure_rename_or_copy(&entry.file) {
            if section.similarity == Some(100) {
                entry.pure_rename_verified = true;
            } else {
                return Err(SourceError::incomplete(format!(
                    "could not compare renamed file {}: unified diff did not confirm a 100% pure rename",
                    entry.file.filename
                )));
            }
        }
    }
    Ok(())
}
