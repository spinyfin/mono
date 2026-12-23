//! Extract the remediation's own diff between an approved PR head and a repaired
//! PR head (each compared against its own merge base), excluding upstream `main`
//! changes and generated lockfile regenerations, and classify whether a review
//! finding falls inside that remediation diff.

use std::collections::BTreeSet;

mod line_scope;

use boss_engine_unified_patch::parse_hunk_header;
use serde::{Deserialize, Serialize};

use crate::source::{FilePatch, RangeDiff, SourceError, SourceFetcher};
use crate::{AuthoredFile, MAX_COMPARISON_BYTES, rename, reviewable_authored_files, source, upstream};

/// Context margin (in lines) around a changed hunk's new-file span when matching
/// reviewer-reported line numbers.
const FINDING_LINE_MARGIN: u64 = 5;

/// Inclusive 1-based line span in the repaired (`target_sha`) file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedLineSpan {
    pub start: u64,
    pub end: u64,
}

/// Remediation-diff coverage for one file changed between `approved_head` and
/// `repaired_head` (each compared against its own merge base, excluding
/// base-branch changes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemediationFileScope {
    /// Repo-relative path at `repaired_head` (or at `approved_head` when the
    /// file's PR changes were dropped).
    pub path: String,
    /// Repo-relative path at `approved_head` when renamed across the
    /// remediation or on `main`.
    pub previous_path: Option<String>,
    /// True when any finding anywhere in this file counts as inside the
    /// remediation diff (file added or dropped by the remediation, binary or
    /// patchless change).
    pub whole_file: bool,
    /// Repaired-head lines changed relative to the approved contribution,
    /// including deletion points for approved edits that were dropped.
    pub changed_spans: Vec<ChangedLineSpan>,
}

/// Deterministic remediation-only diff and finding-scope classifier between
/// `approved_head` and `repaired_head`, excluding changes brought in solely by
/// `main` and generated lockfile regenerations.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RemediationDiff {
    pub approved_head: String,
    pub repaired_head: String,
    pub approved_merge_base: String,
    pub repaired_merge_base: String,
    /// Sorted repo-relative paths whose authored PR contribution changed in the
    /// remediation.
    #[builder(default)]
    pub changed_files: Vec<String>,
    /// Per-file scope entries used by [`Self::contains_finding`].
    #[builder(default)]
    pub files: Vec<RemediationFileScope>,
    /// Standard unified diff containing only the remediation-changed hunks at
    /// `repaired_head` (safe for `scan_diff_added_lines` and prompt embedding).
    #[builder(default)]
    pub unified_diff: String,
    /// Optional human-readable reference block showing approved PR hunks that
    /// were replaced or dropped by the remediation.
    #[builder(default)]
    pub approved_hunks_reference: String,
}

impl RemediationDiff {
    /// True when no authored PR changes differ between `approved_head` and
    /// `repaired_head` outside base-branch changes and generated lockfiles.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Unified diff text suitable for embedding into a reviewer prompt's diff
    /// fence.
    pub fn rendered_prompt_diff(&self) -> String {
        if !self.unified_diff.is_empty() {
            return self.unified_diff.clone();
        }
        String::new()
    }

    /// Check whether a finding naming `file` and optional `location` falls
    /// inside the remediation's own diff.
    ///
    /// - Files outside [`Self::files`] (whose authored PR contribution did not
    ///   change between `approved_head` and `repaired_head`) return `false`.
    /// - Files marked `whole_file` or findings without an explicit line number
    ///   in `location` return `true` conservatively when the file changed.
    /// - Findings with explicit line numbers (`~L42`, `L10-L20`, `lines 10-20`,
    ///   `:42`) match only when at least one cited range overlaps a changed
    ///   remediation hunk (with [`FINDING_LINE_MARGIN`] context lines).
    pub fn contains_finding(&self, file: &str, location: Option<&str>) -> bool {
        let norm = normalize_repo_path(file);
        if norm.is_empty() {
            return false;
        }
        let matching: Vec<&RemediationFileScope> = self
            .files
            .iter()
            .filter(|entry| {
                normalize_repo_path(&entry.path) == norm
                    || entry
                        .previous_path
                        .as_deref()
                        .is_some_and(|prev| normalize_repo_path(prev) == norm)
            })
            .collect();
        if matching.is_empty() {
            return false;
        }
        let ranges = location.map(parse_location_line_ranges).unwrap_or_default();
        for entry in matching {
            if entry.whole_file || entry.changed_spans.is_empty() || ranges.is_empty() {
                return true;
            }
            let overlaps = ranges.iter().any(|&(loc_start, loc_end)| {
                entry.changed_spans.iter().any(|span| {
                    let low = span.start.saturating_sub(FINDING_LINE_MARGIN);
                    let high = span.end.saturating_add(FINDING_LINE_MARGIN);
                    loc_start <= high && loc_end >= low
                })
            });
            if overlaps {
                return true;
            }
        }
        false
    }
}

fn normalize_repo_path(path: &str) -> &str {
    let mut trimmed = path.trim();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    while let Some(rest) = trimmed.strip_prefix('/') {
        trimmed = rest;
    }
    trimmed
}

#[derive(Debug, Clone)]
struct PositionedHunk {
    raw: String,
}

impl PositionedHunk {
    /// Interleaved hunk body (everything after the `@@ ... @@` header line).
    fn body(&self) -> &str {
        self.raw.split_once('\n').map_or("", |(_, body)| body)
    }
}

fn parse_positioned_hunks(patch: &str) -> Option<Vec<PositionedHunk>> {
    if patch.trim().is_empty() {
        return Some(Vec::new());
    }
    let mut hunks = Vec::new();
    let mut current_lines: Vec<String> = Vec::new();
    let mut in_hunk = false;

    let flush = |hunks: &mut Vec<PositionedHunk>, current_lines: &mut Vec<String>, in_hunk: &mut bool| {
        if std::mem::take(in_hunk) {
            hunks.push(PositionedHunk {
                raw: current_lines.join("\n"),
            });
            current_lines.clear();
        }
    };

    for raw_line in patch.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() && !in_hunk {
            continue;
        }
        if parse_hunk_header(line).ok()?.is_some() {
            flush(&mut hunks, &mut current_lines, &mut in_hunk);
            in_hunk = true;
            current_lines.push(line.to_owned());
            continue;
        }
        if !in_hunk {
            return None;
        }
        match line.as_bytes().first() {
            Some(b' ' | b'-' | b'+' | b'\\') => current_lines.push(line.to_owned()),
            _ => return None,
        }
    }
    flush(&mut hunks, &mut current_lines, &mut in_hunk);
    Some(hunks)
}

/// Return `(matched_before, matched_after)` boolean masks using Longest Common
/// Subsequence over interleaved hunk bodies (raw hunk minus the header line).
/// Any hunk whose interleaved context and authored lines match in order was
/// untouched by both `main` and the remediation.
fn match_unchanged_hunks(before: &[PositionedHunk], after: &[PositionedHunk]) -> (Vec<bool>, Vec<bool>) {
    let n = before.len();
    let m = after.len();
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            if before[i].body() == after[j].body() {
                dp[i][j] = 1 + dp[i + 1][j + 1];
            } else {
                dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
            }
        }
    }
    let mut matched_before = vec![false; n];
    let mut matched_after = vec![false; m];
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if before[i].body() == after[j].body() {
            matched_before[i] = true;
            matched_after[j] = true;
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    (matched_before, matched_after)
}

fn find_file_patch<'a>(files: &'a [FilePatch], path: &str) -> Option<&'a FilePatch> {
    files.iter().find(|f| f.path == path)
}

fn positioned_or_normalized_patch<'a>(diff: &'a source::PrDiff, path: &str) -> Option<&'a str> {
    diff.positioned_patches
        .get(path)
        .map(String::as_str)
        .or_else(|| find_file_patch(&diff.files, path).map(|f| f.patch.as_str()))
        .filter(|p| !p.trim().is_empty())
}

fn append_unified_entry(out: &mut String, old_path: Option<&str>, new_path: Option<&str>, hunks: &[&str]) {
    if hunks.is_empty() {
        return;
    }
    let a_header = old_path.map_or_else(|| "/dev/null".to_owned(), |p| format!("a/{p}"));
    let b_header = new_path.map_or_else(|| "/dev/null".to_owned(), |p| format!("b/{p}"));
    let git_a = old_path.or(new_path).unwrap_or("unknown");
    let git_b = new_path.or(old_path).unwrap_or("unknown");
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("diff --git a/{git_a} b/{git_b}\n"));
    out.push_str(&format!("--- {a_header}\n"));
    out.push_str(&format!("+++ {b_header}\n"));
    for hunk in hunks {
        out.push_str(hunk);
        if !hunk.ends_with('\n') {
            out.push('\n');
        }
    }
}

fn append_approved_reference(out: &mut String, label: &str, path: &str, hunks: &[&str]) {
    if hunks.is_empty() {
        return;
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("#### `{path}` ({label})\n\n```diff\n"));
    for (idx, hunk) in hunks.iter().enumerate() {
        if idx > 0 && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(hunk);
        if !hunk.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str("```\n");
}

/// Deterministically extract [`RemediationDiff`] from a [`RangeDiff`].
pub fn extract_remediation_diff(comparison: &RangeDiff) -> RemediationDiff {
    let before = reviewable_authored_files(&comparison.before.files);
    let after = reviewable_authored_files(&comparison.after.files);
    let main_renames = rename::applicable_main_renames(comparison);
    let same_base = comparison.before.merge_base == comparison.after.merge_base;

    let mut changed_files_set = BTreeSet::new();
    let mut file_scopes = Vec::new();
    let mut unified_diff = String::new();
    let mut approved_reference = String::new();

    let Ok(mut pairs) = rename::pair_files(&before, &after, &main_renames) else {
        // Ambiguous rename pairing: fail closed by including all reviewable files
        // as whole-file remediation scope so no potentially in-diff defect is missed.
        for file in before.iter().chain(&after) {
            changed_files_set.insert(file.path.clone());
        }
        for path in &changed_files_set {
            if let Some(patch) = positioned_or_normalized_patch(&comparison.after, path) {
                append_unified_entry(&mut unified_diff, Some(path), Some(path), &[patch]);
            }
            file_scopes.push(RemediationFileScope {
                path: path.clone(),
                previous_path: None,
                whole_file: true,
                changed_spans: Vec::new(),
            });
        }
        return RemediationDiff {
            approved_head: comparison.before.head.clone(),
            repaired_head: comparison.after.head.clone(),
            approved_merge_base: comparison.before.merge_base.clone(),
            repaired_merge_base: comparison.after.merge_base.clone(),
            changed_files: changed_files_set.into_iter().collect(),
            files: file_scopes,
            unified_diff,
            approved_hunks_reference: approved_reference,
        };
    };

    pairs.sort_by(|left, right| {
        let l_key = left
            .after
            .as_ref()
            .or(left.before.as_ref())
            .map(|f| f.path.as_str())
            .unwrap_or("");
        let r_key = right
            .after
            .as_ref()
            .or(right.before.as_ref())
            .map(|f| f.path.as_str())
            .unwrap_or("");
        l_key.cmp(r_key)
    });

    for pair in pairs {
        match (pair.before.as_ref(), pair.after.as_ref()) {
            (Some(b), Some(a))
                if rename::preserves_identity(b, a, &main_renames)
                    && rename::same_contribution(b, a, same_base)
                    && (b.identity.is_binary
                        || a.identity.is_binary
                        || !comparison.before.positioned_patches.contains_key(&b.path)
                        || !comparison.after.positioned_patches.contains_key(&a.path)) =>
            {
                continue;
            }
            (Some(b), None) if upstream::file_dropped_changes_accounted_by_main(comparison, b, None) => {
                continue;
            }
            (None, Some(a)) => {
                changed_files_set.insert(a.path.clone());
                if let Some(patch) = positioned_or_normalized_patch(&comparison.after, &a.path) {
                    let old_path =
                        (a.status != "added").then_some(a.previous_path.as_deref().unwrap_or(a.path.as_str()));
                    let new_path = (a.status != "removed").then_some(a.path.as_str());
                    append_unified_entry(&mut unified_diff, old_path, new_path, &[patch]);
                }
                file_scopes.push(RemediationFileScope {
                    path: a.path.clone(),
                    previous_path: a.previous_path.clone(),
                    whole_file: true,
                    changed_spans: Vec::new(),
                });
            }
            (Some(b), None) => {
                changed_files_set.insert(b.path.clone());
                if let Some(patch) = positioned_or_normalized_patch(&comparison.before, &b.path) {
                    append_approved_reference(
                        &mut approved_reference,
                        "approved PR changes omitted in repaired head",
                        &b.path,
                        &[patch],
                    );
                }
                file_scopes.push(RemediationFileScope {
                    path: b.path.clone(),
                    previous_path: b.previous_path.clone(),
                    whole_file: true,
                    changed_spans: Vec::new(),
                });
            }
            (Some(b), Some(a)) => {
                record_modified_pair(
                    comparison,
                    b,
                    a,
                    &mut changed_files_set,
                    &mut file_scopes,
                    &mut unified_diff,
                    &mut approved_reference,
                );
            }
            (None, None) => {}
        }
    }

    RemediationDiff {
        approved_head: comparison.before.head.clone(),
        repaired_head: comparison.after.head.clone(),
        approved_merge_base: comparison.before.merge_base.clone(),
        repaired_merge_base: comparison.after.merge_base.clone(),
        changed_files: changed_files_set.into_iter().collect(),
        files: file_scopes,
        unified_diff,
        approved_hunks_reference: approved_reference,
    }
}

fn build_base_line_map(
    comparison: &RangeDiff,
    before_file: &AuthoredFile,
    after_file: &AuthoredFile,
) -> line_scope::BaseLineMap {
    if comparison.before.merge_base == comparison.after.merge_base {
        return line_scope::BaseLineMap::Identity;
    }
    let Some(main) = &comparison.current_main else {
        return line_scope::BaseLineMap::Unavailable;
    };
    if main.merge_base != comparison.before.merge_base || main.head != comparison.after.merge_base {
        return line_scope::BaseLineMap::Unavailable;
    }
    let Some(upstream_file) = main.files.iter().find(|f| {
        f.path == after_file.path
            || f.path == before_file.path
            || f.previous_path.as_deref() == Some(before_file.path.as_str())
    }) else {
        return line_scope::BaseLineMap::Identity;
    };
    if upstream_file.evidence.blob_sha.is_some() {
        return line_scope::BaseLineMap::Unavailable;
    }
    let Some(patch) = main.positioned_patches.get(&upstream_file.path) else {
        return line_scope::BaseLineMap::Unavailable;
    };
    match parse_positioned_hunks(patch) {
        Some(hunks) => line_scope::BaseLineMap::Hunks(hunks),
        None => line_scope::BaseLineMap::Unavailable,
    }
}

fn record_modified_pair(
    comparison: &RangeDiff,
    before_file: &AuthoredFile,
    after_file: &AuthoredFile,
    changed_files_set: &mut BTreeSet<String>,
    file_scopes: &mut Vec<RemediationFileScope>,
    unified_diff: &mut String,
    approved_reference: &mut String,
) {
    let previous_path = (before_file.path != after_file.path)
        .then(|| before_file.path.clone())
        .or_else(|| after_file.previous_path.clone());

    let before_patch = comparison.before.positioned_patches.get(&before_file.path);
    let after_patch = comparison.after.positioned_patches.get(&after_file.path);

    let parsed = match (before_patch, after_patch) {
        (Some(bp), Some(ap)) if !before_file.identity.is_binary && !after_file.identity.is_binary => {
            parse_positioned_hunks(bp).zip(parse_positioned_hunks(ap))
        }
        _ => None,
    };

    if let Some((before_hunks, after_hunks)) = parsed {
        let (matched_before, matched_after) = match_unchanged_hunks(&before_hunks, &after_hunks);
        let changed_after: Vec<&PositionedHunk> = after_hunks
            .iter()
            .enumerate()
            .filter_map(|(idx, h)| (!matched_after[idx]).then_some(h))
            .collect();
        let unabsorbed_before: Vec<&PositionedHunk> = before_hunks
            .iter()
            .enumerate()
            .filter_map(|(idx, h)| {
                (!matched_before[idx] && !upstream::hunk_absorbed_by_main(comparison, &before_file.path, &h.raw))
                    .then_some(h)
            })
            .collect();

        let base_map = build_base_line_map(comparison, before_file, after_file);
        let scope = line_scope::changed_spans(
            &before_hunks,
            &after_hunks,
            &matched_before,
            &matched_after,
            &unabsorbed_before,
            &base_map,
        );
        let status_changed = before_file.status != after_file.status;
        if scope.changed_spans.is_empty() && !scope.whole_file && !status_changed {
            return;
        }

        changed_files_set.insert(after_file.path.clone());
        let after_raws: Vec<&str> = changed_after.iter().map(|h| h.raw.as_str()).collect();
        let old_header =
            (after_file.status != "added").then_some(previous_path.as_deref().unwrap_or(after_file.path.as_str()));
        let new_header = (after_file.status != "removed").then_some(after_file.path.as_str());
        append_unified_entry(unified_diff, old_header, new_header, &after_raws);

        if !unabsorbed_before.is_empty() {
            let before_raws: Vec<&str> = unabsorbed_before.iter().map(|h| h.raw.as_str()).collect();
            append_approved_reference(
                approved_reference,
                "approved PR hunk(s) replaced or omitted in repaired head",
                &before_file.path,
                &before_raws,
            );
        }

        let whole_file = scope.whole_file || status_changed || after_file.status == "removed";
        file_scopes.push(RemediationFileScope {
            path: after_file.path.clone(),
            previous_path,
            whole_file,
            changed_spans: scope.changed_spans,
        });
        return;
    }

    // Fallback when positioned unified hunks are unavailable (binary, status-only,
    // or normalized-only patch): include the full file patch conservatively.
    changed_files_set.insert(after_file.path.clone());
    if let Some(patch) = positioned_or_normalized_patch(&comparison.after, &after_file.path) {
        let old_header =
            (after_file.status != "added").then_some(previous_path.as_deref().unwrap_or(after_file.path.as_str()));
        let new_header = (after_file.status != "removed").then_some(after_file.path.as_str());
        append_unified_entry(unified_diff, old_header, new_header, &[patch]);
    }
    file_scopes.push(RemediationFileScope {
        path: after_file.path.clone(),
        previous_path,
        whole_file: true,
        changed_spans: Vec::new(),
    });
}

/// Load [`RemediationDiff`] between `approved` and `repaired` on `pr_url` using
/// `fetcher`, incorporating `current_main` so base-branch changes are excluded.
pub async fn load_remediation_diff_with(
    fetcher: &dyn SourceFetcher,
    pr_url: &str,
    approved: &str,
    repaired: &str,
) -> Result<RemediationDiff, SourceError> {
    let mut comparison = source::load_remediation_using(fetcher, pr_url, approved, repaired).await?;
    if comparison.before.merge_base != comparison.after.merge_base {
        match source::load_main_snapshot(fetcher, pr_url, &mut comparison, false).await {
            Ok(()) => {
                if upstream::serialize(&comparison).map_or(true, |value| value.len() > MAX_COMPARISON_BYTES) {
                    comparison.current_main = None;
                }
            }
            Err(SourceError::Incomplete(_) | SourceError::MainSnapshotInvalid(_)) => comparison.current_main = None,
            Err(error @ (SourceError::Fetch(_) | SourceError::MainSnapshotUnavailable(_))) => return Err(error),
        }
    }
    Ok(extract_remediation_diff(&comparison))
}

/// Load [`RemediationDiff`] from GitHub for `(pr_url, approved, repaired)`.
pub async fn load_remediation_diff(
    pr_url: &str,
    approved: &str,
    repaired: &str,
) -> Result<RemediationDiff, SourceError> {
    load_remediation_diff_with(&source::GithubFetcher, pr_url, approved, repaired).await
}

/// Extract explicit 1-based `(start, end)` line ranges from a finding's
/// `location` string (for example `"fn foo, ~L42"`, `"L10-L20"`, `"lines 10-20"`,
/// or `"src/lib.rs:42"`), ignoring embedded digits in identifiers such as
/// `parse_v2` or `Sha256`.
pub fn parse_location_line_ranges(location: &str) -> Vec<(u64, u64)> {
    let mut ranges = Vec::new();
    let bytes = location.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let prev_is_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if (bytes[i] == b'L' || bytes[i] == b'l') && !prev_is_ident {
            if let Some((start, end, next_i)) = try_parse_prefixed_range(location, i + 1) {
                ranges.push((start, end));
                i = next_i;
                continue;
            }
            if let Some(after_word) = strip_line_keyword(&location[i..])
                && let Some((start, end, consumed)) = try_parse_prefixed_range(after_word, 0)
            {
                ranges.push((start, end));
                i += (location[i..].len() - after_word.len()) + consumed;
                continue;
            }
        } else if bytes[i] == b':' {
            // Match `:42` or `:42-58`, but not `::` (Rust path separator).
            let prev_colon = i > 0 && bytes[i - 1] == b':';
            let next_colon = i + 1 < bytes.len() && bytes[i + 1] == b':';
            if !prev_colon
                && !next_colon
                && let Some((start, end, next_i)) = try_parse_prefixed_range(location, i + 1)
            {
                ranges.push((start, end));
                i = next_i;
                continue;
            }
        }
        i += 1;
    }
    ranges
}

fn strip_line_keyword(s: &str) -> Option<&str> {
    let lower_prefix = s.get(..5).map(str::to_ascii_lowercase);
    if lower_prefix.as_deref() == Some("lines") {
        let rest = &s[5..];
        if rest.starts_with(char::is_whitespace) {
            return Some(rest.trim_start());
        }
    }
    let lower_prefix4 = s.get(..4).map(str::to_ascii_lowercase);
    if lower_prefix4.as_deref() == Some("line") {
        let rest = &s[4..];
        if rest.starts_with(char::is_whitespace) {
            return Some(rest.trim_start());
        }
    }
    None
}

fn try_parse_prefixed_range(s: &str, start_idx: usize) -> Option<(u64, u64, usize)> {
    let bytes = s.as_bytes();
    let mut idx = start_idx;
    let start_digits = idx;
    while idx < bytes.len() && bytes[idx].is_ascii_digit() {
        idx += 1;
    }
    if idx == start_digits {
        return None;
    }
    // Reject identifier suffixes like `L42abc`.
    if idx < bytes.len() && (bytes[idx].is_ascii_alphabetic() || bytes[idx] == b'_') {
        return None;
    }
    let first: u64 = s[start_digits..idx].parse().ok()?;
    if first == 0 {
        return None;
    }

    let rest = &s[idx..];
    let sep_len = if rest.starts_with("..") {
        Some(2)
    } else if rest.starts_with('-') {
        Some(1)
    } else if rest.starts_with('–') {
        Some('–'.len_utf8())
    } else {
        None
    };

    if let Some(sep) = sep_len {
        let mut end_idx = idx + sep;
        if end_idx < bytes.len() && bytes[end_idx] == b'~' {
            end_idx += 1;
        }
        if end_idx < bytes.len() && (bytes[end_idx] == b'L' || bytes[end_idx] == b'l') {
            end_idx += 1;
        }
        let end_digits = end_idx;
        while end_idx < bytes.len() && bytes[end_idx].is_ascii_digit() {
            end_idx += 1;
        }
        if end_idx > end_digits
            && !(end_idx < bytes.len() && (bytes[end_idx].is_ascii_alphabetic() || bytes[end_idx] == b'_'))
            && let Ok(second) = s[end_digits..end_idx].parse::<u64>()
            && second > 0
        {
            return Some((first.min(second), first.max(second), end_idx));
        }
    }

    Some((first, first, idx))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::source::{FileEvidence, FilePatch, PrDiff, RangeDiff};

    fn file_patch(path: &str, status: &str, patch: &str) -> (FilePatch, (String, String)) {
        let fp = FilePatch {
            path: path.to_owned(),
            previous_path: None,
            status: status.to_owned(),
            patch: patch.to_owned(),
            evidence: FileEvidence::default(),
        };
        (fp, (path.to_owned(), patch.to_owned()))
    }

    fn pr_diff(merge_base: &str, head: &str, entries: Vec<(FilePatch, (String, String))>) -> PrDiff {
        let mut files = Vec::new();
        let mut positioned_patches = BTreeMap::new();
        for (fp, (path, pos)) in entries {
            files.push(fp);
            if !pos.is_empty() {
                positioned_patches.insert(path, pos);
            }
        }
        PrDiff {
            merge_base: merge_base.to_owned(),
            head: head.to_owned(),
            files,
            positioned_patches,
        }
    }

    #[test]
    fn excludes_untouched_pr_files_shifted_by_main_and_isolates_conflict_hunk() {
        let untouched_before = "\
@@ -10,4 +10,7 @@
 use crate::*;
+pub fn design_gate() -> bool {
+    true
+}
 ";
        // Main inserted 12 lines above `design_gate`, shifting hunk coordinates only.
        let untouched_after = "\
@@ -22,4 +22,7 @@
 use crate::*;
+pub fn design_gate() -> bool {
+    true
+}
 ";
        let shared_before = "\
@@ -40,5 +40,6 @@
 fn compute(x: i32) -> i32 {
-    x + 1
+    x + 2
 }
@@ -200,4 +201,5 @@
 fn earlier_round_helper() {
+    log_event();
 }";
        let shared_after = "\
@@ -40,5 +40,6 @@
 fn compute(x: i32) -> i32 {
-    x * 10
+    (x * 10) + 2
 }
@@ -215,4 +216,5 @@
 fn earlier_round_helper() {
+    log_event();
 }";

        let before = pr_diff(
            "base_old",
            "a217816baf",
            vec![
                file_patch(
                    "tools/boss/engine/work-db/src/project_plans.rs",
                    "modified",
                    untouched_before,
                ),
                file_patch(
                    "tools/boss/engine/completion/src/pr_transition.rs",
                    "modified",
                    shared_before,
                ),
            ],
        );
        let after = pr_diff(
            "base_new",
            "0530cd35ff",
            vec![
                file_patch(
                    "tools/boss/engine/work-db/src/project_plans.rs",
                    "modified",
                    untouched_after,
                ),
                file_patch(
                    "tools/boss/engine/completion/src/pr_transition.rs",
                    "modified",
                    shared_after,
                ),
            ],
        );
        let main_project_plans = format!(
            "@@ -1,2 +1,14 @@\n top\n{}\n bottom",
            (1..=12)
                .map(|i| format!("+main_pp_{i}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let main_pr_transition = format!(
            "@@ -40,3 +40,3 @@\n fn compute(x: i32) -> i32 {{\n-    x + 1\n+    x * 10\n }}\n@@ -100,2 +100,17 @@\n mid\n{}\n end",
            (1..=15)
                .map(|i| format!("+main_pt_{i}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let main = pr_diff(
            "base_old",
            "base_new",
            vec![
                file_patch(
                    "tools/boss/engine/work-db/src/project_plans.rs",
                    "modified",
                    &main_project_plans,
                ),
                file_patch(
                    "tools/boss/engine/completion/src/pr_transition.rs",
                    "modified",
                    &main_pr_transition,
                ),
            ],
        );
        let mut range = RangeDiff::new(before, after);
        range.current_main = Some(main);
        let diff = extract_remediation_diff(&range);

        assert_eq!(
            diff.changed_files,
            vec!["tools/boss/engine/completion/src/pr_transition.rs".to_owned()],
            "untouched PR file must be excluded from remediation diff"
        );
        assert!(!diff.unified_diff.contains("project_plans.rs"));
        assert!(!diff.unified_diff.contains("earlier_round_helper"));
        assert!(diff.unified_diff.contains("(x * 10) + 2"));

        // Findings in untouched PR files are outside the remediation diff.
        assert!(!diff.contains_finding(
            "tools/boss/engine/work-db/src/project_plans.rs",
            Some("fn design_gate, ~L23"),
        ));
        // Findings at an untouched hunk of a shared file are outside the remediation diff.
        assert!(!diff.contains_finding(
            "tools/boss/engine/completion/src/pr_transition.rs",
            Some("fn earlier_round_helper, ~L217"),
        ));
        // Findings at the conflict-resolution hunk are inside the remediation diff.
        assert!(diff.contains_finding(
            "tools/boss/engine/completion/src/pr_transition.rs",
            Some("fn compute, ~L42"),
        ));
        // Findings without line numbers in a changed file fail closed as inside.
        assert!(diff.contains_finding(
            "tools/boss/engine/completion/src/pr_transition.rs",
            Some("fn compute_v2"),
        ));
    }

    #[test]
    fn excludes_hunks_absorbed_verbatim_by_main() {
        let patch = "\
@@ -10,4 +10,5 @@
 fn init() {
+    setup();
 }";
        let before = pr_diff(
            "base_old",
            "approved",
            vec![file_patch("src/lib.rs", "modified", patch)],
        );
        let after = pr_diff("base_new", "repaired", vec![]);
        let main = pr_diff(
            "base_old",
            "base_new",
            vec![file_patch("src/lib.rs", "modified", patch)],
        );
        let mut range = RangeDiff::new(before, after);
        range.current_main = Some(main);

        let diff = extract_remediation_diff(&range);
        assert!(
            diff.is_empty(),
            "hunk absorbed by main is not a remediation diff: {diff:?}"
        );
        assert!(!diff.contains_finding("src/lib.rs", Some("~L11")));
    }

    #[test]
    fn one_line_repair_in_large_pr_added_file_does_not_claim_other_lines() {
        let before_patch = format!(
            "@@ -0,0 +1,1000 @@\n{}",
            (1..=1000).map(|i| format!("+line {i}")).collect::<Vec<_>>().join("\n")
        );
        let after_patch = before_patch.replace("+line 500\n", "+fixed line 500\n");
        let before = pr_diff(
            "base",
            "approved",
            vec![file_patch("src/new.rs", "added", &before_patch)],
        );
        let after = pr_diff(
            "base",
            "repaired",
            vec![file_patch("src/new.rs", "added", &after_patch)],
        );
        let main_project_plans = format!(
            "@@ -1,2 +1,14 @@\n top\n{}\n bottom",
            (1..=12)
                .map(|i| format!("+main_pp_{i}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let main_pr_transition = format!(
            "@@ -40,3 +40,3 @@\n fn compute(x: i32) -> i32 {{\n-    x + 1\n+    x * 10\n }}\n@@ -100,2 +100,17 @@\n mid\n{}\n end",
            (1..=15)
                .map(|i| format!("+main_pt_{i}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let main = pr_diff(
            "base_old",
            "base_new",
            vec![
                file_patch(
                    "tools/boss/engine/work-db/src/project_plans.rs",
                    "modified",
                    &main_project_plans,
                ),
                file_patch(
                    "tools/boss/engine/completion/src/pr_transition.rs",
                    "modified",
                    &main_pr_transition,
                ),
            ],
        );
        let mut range = RangeDiff::new(before, after);
        range.current_main = Some(main);
        let diff = extract_remediation_diff(&range);
        assert!(diff.contains_finding("src/new.rs", Some("L500")));
        assert!(!diff.contains_finding("src/new.rs", Some("L200")));
        assert!(!diff.contains_finding("src/new.rs", Some("L800")));
    }

    #[test]
    fn dropped_guard_and_separate_edit_both_belong_to_remediation() {
        let before_patch = "@@ -10,2 +10,3 @@\n start\n+guard();\n end\n@@ -100,2 +101,3 @@\n other\n+old();\n end";
        let after_patch = "@@ -100,2 +100,3 @@\n other\n+new();\n end";
        let before = pr_diff(
            "base",
            "approved",
            vec![file_patch("src/lib.rs", "modified", before_patch)],
        );
        let after = pr_diff(
            "base",
            "repaired",
            vec![file_patch("src/lib.rs", "modified", after_patch)],
        );
        let main_project_plans = format!(
            "@@ -1,2 +1,14 @@\n top\n{}\n bottom",
            (1..=12)
                .map(|i| format!("+main_pp_{i}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let main_pr_transition = format!(
            "@@ -40,3 +40,3 @@\n fn compute(x: i32) -> i32 {{\n-    x + 1\n+    x * 10\n }}\n@@ -100,2 +100,17 @@\n mid\n{}\n end",
            (1..=15)
                .map(|i| format!("+main_pt_{i}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let main = pr_diff(
            "base_old",
            "base_new",
            vec![
                file_patch(
                    "tools/boss/engine/work-db/src/project_plans.rs",
                    "modified",
                    &main_project_plans,
                ),
                file_patch(
                    "tools/boss/engine/completion/src/pr_transition.rs",
                    "modified",
                    &main_pr_transition,
                ),
            ],
        );
        let mut range = RangeDiff::new(before, after);
        range.current_main = Some(main);
        let diff = extract_remediation_diff(&range);
        assert!(diff.contains_finding("src/lib.rs", Some("L11")));
        assert!(diff.contains_finding("src/lib.rs", Some("L101")));
        assert!(!diff.contains_finding("src/lib.rs", Some("L60")));
    }

    #[test]
    fn dropped_guard_across_shifted_merge_bases_maps_through_main_or_fails_closed() {
        let main_patch = format!(
            "@@ -10,2 +10,42 @@\n top\n{}\n bottom",
            (1..=40)
                .map(|i| format!("+main_line_{i}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let before_patch =
            "@@ -100,2 +100,3 @@\n fn check() {\n+guard();\n }\n@@ -200,2 +201,3 @@\n fn other() {\n+old();\n }";
        let after_patch = "@@ -240,2 +240,3 @@\n fn other() {\n+new();\n }";

        let before = pr_diff(
            "base_old",
            "approved",
            vec![file_patch("src/lib.rs", "modified", before_patch)],
        );
        let after = pr_diff(
            "base_new",
            "repaired",
            vec![file_patch("src/lib.rs", "modified", after_patch)],
        );
        let main = pr_diff(
            "base_old",
            "base_new",
            vec![file_patch("src/lib.rs", "modified", &main_patch)],
        );
        let mut with_main = RangeDiff::new(before, after);
        with_main.current_main = Some(main);
        let diff = extract_remediation_diff(&with_main);
        assert!(
            diff.contains_finding("src/lib.rs", Some("L140")),
            "finding at shifted deletion point L140 must be in-diff: {diff:?}"
        );
        assert!(
            !diff.contains_finding("src/lib.rs", Some("L100")),
            "old unshifted base line L100 should not be recorded as the deletion point: {diff:?}"
        );
        assert!(diff.contains_finding("src/lib.rs", Some("L241")));
        assert!(!diff.contains_finding("src/lib.rs", Some("L180")));

        // Without current_main evidence, an unlocated dropped hunk across different merge bases fails closed.
        let before_no_main = pr_diff(
            "base_old",
            "approved",
            vec![file_patch("src/lib.rs", "modified", before_patch)],
        );
        let after_no_main = pr_diff(
            "base_new",
            "repaired",
            vec![file_patch("src/lib.rs", "modified", after_patch)],
        );
        let fallback_diff = extract_remediation_diff(&RangeDiff::new(before_no_main, after_no_main));
        assert!(
            fallback_diff
                .files
                .iter()
                .any(|f| f.path == "src/lib.rs" && f.whole_file)
        );
        assert!(fallback_diff.contains_finding("src/lib.rs", Some("L140")));
    }

    #[test]
    fn moving_added_line_between_hunks_is_recorded_in_remediation_scope() {
        let before_patch = "\
@@ -10,2 +10,3 @@
 fn foo() {
+    guard();
 }
@@ -50,2 +51,3 @@
 fn bar() {
+    other();
 }";
        // Conflict resolution moves `guard();` from `fn foo()` into `fn bar()` with identical text.
        let after_patch = "\
@@ -50,2 +50,4 @@
 fn bar() {
+    guard();
+    other();
 }";
        let before = pr_diff(
            "base",
            "approved",
            vec![file_patch("src/lib.rs", "modified", before_patch)],
        );
        let after = pr_diff(
            "base",
            "repaired",
            vec![file_patch("src/lib.rs", "modified", after_patch)],
        );
        let main_project_plans = format!(
            "@@ -1,2 +1,14 @@\n top\n{}\n bottom",
            (1..=12)
                .map(|i| format!("+main_pp_{i}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let main_pr_transition = format!(
            "@@ -40,3 +40,3 @@\n fn compute(x: i32) -> i32 {{\n-    x + 1\n+    x * 10\n }}\n@@ -100,2 +100,17 @@\n mid\n{}\n end",
            (1..=15)
                .map(|i| format!("+main_pt_{i}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let main = pr_diff(
            "base_old",
            "base_new",
            vec![
                file_patch(
                    "tools/boss/engine/work-db/src/project_plans.rs",
                    "modified",
                    &main_project_plans,
                ),
                file_patch(
                    "tools/boss/engine/completion/src/pr_transition.rs",
                    "modified",
                    &main_pr_transition,
                ),
            ],
        );
        let mut range = RangeDiff::new(before, after);
        range.current_main = Some(main);
        let diff = extract_remediation_diff(&range);
        assert_eq!(diff.changed_files, vec!["src/lib.rs".to_owned()]);
        assert!(
            diff.contains_finding("src/lib.rs", Some("L51")),
            "misplaced added line in fn bar() must be inside remediation scope: {diff:?}"
        );
        assert!(
            diff.contains_finding("src/lib.rs", Some("L11")),
            "dropped location in fn foo() must be inside remediation scope: {diff:?}"
        );
        assert!(!diff.contains_finding("src/lib.rs", Some("L30")));
    }

    #[test]
    fn moving_added_line_between_branches_in_overlapping_hunks_is_in_remediation_scope() {
        let before_patch = "\
@@ -10,5 +10,6 @@
 if cond {
+    guard();
     a();
 } else {
     b();
 }";
        // Same base: conflict resolution moves `guard();` from the `if` branch to `else`.
        let after_same_base = "\
@@ -10,5 +10,6 @@
 if cond {
     a();
 } else {
+    guard();
     b();
 }";
        let before = pr_diff(
            "base",
            "approved",
            vec![file_patch("src/lib.rs", "modified", before_patch)],
        );
        let after = pr_diff(
            "base",
            "repaired",
            vec![file_patch("src/lib.rs", "modified", after_same_base)],
        );
        let diff = extract_remediation_diff(&RangeDiff::new(before, after));
        assert_eq!(diff.changed_files, vec!["src/lib.rs".to_owned()]);
        assert!(
            diff.files.iter().any(|f| f.path == "src/lib.rs" && !f.whole_file),
            "shared-base branch move should have precise line spans: {diff:?}"
        );
        assert!(
            diff.contains_finding("src/lib.rs", Some("L14")),
            "misplaced guard in else branch must be in remediation scope: {diff:?}"
        );
        assert!(
            diff.contains_finding("src/lib.rs", Some("L11")),
            "dropped guard location in if branch must be in remediation scope: {diff:?}"
        );
        assert!(!diff.contains_finding("src/lib.rs", Some("L50")));

        // Shifted base: main inserts 20 lines above the if/else block AND the
        // resolution moves `guard();` from `if` into `else`.
        let main_patch = format!(
            "@@ -1,2 +1,22 @@\n top\n{}\n bottom",
            (1..=20)
                .map(|i| format!("+main_line_{i}();"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let after_shifted_base = "\
@@ -30,5 +30,6 @@
 if cond {
     a();
 } else {
+    guard();
     b();
 }";
        let before_shifted = pr_diff(
            "base_old",
            "approved",
            vec![file_patch("src/lib.rs", "modified", before_patch)],
        );
        let after_shifted = pr_diff(
            "base_new",
            "repaired",
            vec![file_patch("src/lib.rs", "modified", after_shifted_base)],
        );
        let main = pr_diff(
            "base_old",
            "base_new",
            vec![file_patch("src/lib.rs", "modified", &main_patch)],
        );
        let mut shifted_range = RangeDiff::new(before_shifted, after_shifted);
        shifted_range.current_main = Some(main);
        let shifted_diff = extract_remediation_diff(&shifted_range);
        assert_eq!(shifted_diff.changed_files, vec!["src/lib.rs".to_owned()]);
        assert!(
            shifted_diff
                .files
                .iter()
                .any(|f| f.path == "src/lib.rs" && !f.whole_file),
            "shifted-base branch move with current_main should have precise line spans: {shifted_diff:?}"
        );
        assert!(
            shifted_diff.contains_finding("src/lib.rs", Some("L34")),
            "shifted misplaced guard in else branch must be in remediation scope: {shifted_diff:?}"
        );
        assert!(
            shifted_diff.contains_finding("src/lib.rs", Some("L31")),
            "shifted dropped guard location in if branch must be in remediation scope: {shifted_diff:?}"
        );
        assert!(!shifted_diff.contains_finding("src/lib.rs", Some("L80")));
    }

    #[test]
    fn reordering_pr_line_across_main_insertion_at_same_point_is_in_remediation_scope() {
        let before_patch = "\
@@ -10,3 +10,4 @@
 fn run() {
+    pr_guard();
     body();
 }";
        let main_patch = "\
@@ -10,3 +10,4 @@
 fn run() {
+    main_setup();
     body();
 }";
        // Resolver placed `pr_guard();` before `main_setup();` instead of right before `body();`.
        let after_patch = "\
@@ -10,4 +10,5 @@
 fn run() {
+    pr_guard();
     main_setup();
     body();
 }";
        let before = pr_diff(
            "base_old",
            "approved",
            vec![file_patch("src/lib.rs", "modified", before_patch)],
        );
        let after = pr_diff(
            "base_new",
            "repaired",
            vec![file_patch("src/lib.rs", "modified", after_patch)],
        );
        let main = pr_diff(
            "base_old",
            "base_new",
            vec![file_patch("src/lib.rs", "modified", main_patch)],
        );
        let mut range = RangeDiff::new(before, after);
        range.current_main = Some(main);
        let diff = extract_remediation_diff(&range);
        assert_eq!(diff.changed_files, vec!["src/lib.rs".to_owned()]);
        assert!(diff.contains_finding("src/lib.rs", Some("L11")));
        assert!(!diff.contains_finding("src/lib.rs", Some("L60")));
    }

    #[test]
    fn dropped_hunk_without_main_evidence_fails_closed_even_when_generic_context_matches() {
        let before_patch = "\
@@ -10,4 +10,5 @@
 if enabled {
+    guard();
 } else {
     fallback();
 }
@@ -200,4 +201,5 @@
 if other {
+    old_call();
 } else {
     other_fallback();
 }";
        // Only the second hunk survives, sharing the generic `} else {` context line with the dropped hunk.
        let after_patch = "\
@@ -220,4 +220,5 @@
 if other {
+    new_call();
 } else {
     other_fallback();
 }";
        let before = pr_diff(
            "base_old",
            "approved",
            vec![file_patch("src/lib.rs", "modified", before_patch)],
        );
        let after = pr_diff(
            "base_new",
            "repaired",
            vec![file_patch("src/lib.rs", "modified", after_patch)],
        );
        let diff = extract_remediation_diff(&RangeDiff::new(before, after));
        assert!(
            diff.files.iter().any(|f| f.path == "src/lib.rs" && f.whole_file),
            "dropped hunk without current_main must fail closed to whole_file even when generic context matches: {diff:?}"
        );
        assert!(
            diff.contains_finding("src/lib.rs", Some("L30")),
            "finding at real dropped location must be inside remediation scope: {diff:?}"
        );
    }

    #[test]
    fn parses_reviewer_location_formats_without_matching_identifier_digits() {
        assert_eq!(parse_location_line_ranges("fn foo, ~L42"), vec![(42, 42)]);
        assert_eq!(parse_location_line_ranges("L10-L25"), vec![(10, 25)]);
        assert_eq!(parse_location_line_ranges("lines 80–95"), vec![(80, 95)]);
        assert_eq!(parse_location_line_ranges("src/foo.rs:12-18"), vec![(12, 18)]);
        assert!(parse_location_line_ranges("fn handle_v2::Sha256").is_empty());
    }
}
