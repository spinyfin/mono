//! Reuse the compare client and complete-hunk validator to compare PR patches.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};

use crate::{BranchVerifier, DiffSignatureFile};

pub(crate) async fn fetch(
    verifier: &dyn BranchVerifier,
    repo: &str,
    pr_number: u64,
    reviewed: &str,
    head: &str,
) -> Result<u64> {
    ensure!(
        !reviewed.trim().is_empty() && !head.trim().is_empty(),
        "missing head SHA"
    );
    let base = verifier.fetch_pr_base_ref(repo, pr_number).await?;
    ensure!(!base.trim().is_empty(), "missing PR base branch");
    // Comparing a ref with itself resolves its tip. Pin it once so main cannot
    // move between the two patch reads. Compare's three-dot semantics then
    // give P(H) = diff(merge-base(base_tip, H), H) for each immutable head.
    let base_tip = verifier.fetch_merge_base(repo, &base, &base).await?;
    ensure!(!base_tip.trim().is_empty(), "missing PR base SHA");
    let before = verifier.fetch_compare_files_json(repo, &base_tip, reviewed).await?;
    let after = verifier.fetch_compare_files_json(repo, &base_tip, head).await?;
    line_count(&before, &after)
}

// File, sign/content, occurrence count. A multiset counts repeated identical
// lines individually; context, hunk positions and order do not enter the metric.
type PatchLines = BTreeMap<(String, String), u64>;

fn patch_lines(json: &str) -> Result<PatchLines> {
    let files: Vec<DiffSignatureFile> = serde_json::from_str(json).context("invalid compare files")?;
    // GitHub caps this array at 300 without a truncation bit. At the boundary
    // completeness is unknowable, so conservatively review even exactly 300.
    ensure!(files.len() < 300, "compare reached the 300-file limit");
    let mut seen = BTreeSet::new();
    let mut lines = PatchLines::new();
    for file in files {
        ensure!(
            !file.filename.is_empty() && seen.insert(file.filename.clone()),
            "missing or duplicate file path"
        );
        ensure!(
            matches!(file.status.as_str(), "added" | "removed" | "modified"),
            "unsupported file change: {}",
            file.status
        );
        let patch = file
            .patch
            .as_deref()
            .filter(|p| !p.is_empty())
            .context("patch omitted (binary or metadata-only change)")?;
        let expected = boss_engine_unified_patch::ExpectedCounts {
            additions: file.counts.additions.context("missing additions count")?,
            deletions: file.counts.deletions.context("missing deletions count")?,
        };
        ensure!(
            expected.additions + expected.deletions > 0,
            "no comparable content lines"
        );
        let normalized = boss_engine_unified_patch::normalize(patch, Some(expected))?;
        let mut previous = None;
        for line in normalized.split('\n') {
            if line.starts_with('+') || line.starts_with('-') {
                let key = (file.filename.clone(), line.to_owned());
                *lines.entry(key.clone()).or_default() += 1;
                previous = Some(key);
            } else if line.trim_end_matches('\r') == r"\ No newline at end of file" {
                // Newline presence is content too; annotate its +/- line
                // without counting the patch marker as an extra changed line.
                if let Some(key) = previous.take() {
                    *lines.get_mut(&key).expect("just inserted") -= 1;
                    *lines.entry((key.0, format!("{}\nno-newline", key.1))).or_default() += 1;
                }
            } else {
                previous = None;
            }
        }
    }
    Ok(lines)
}

pub(crate) fn line_count(before: &str, after: &str) -> Result<u64> {
    let mut before = patch_lines(before)?;
    let after = patch_lines(after)?;
    let mut count = 0;
    for (line, occurrences) in after {
        count += occurrences.abs_diff(before.remove(&line).unwrap_or_default());
    }
    Ok(count + before.values().sum::<u64>())
}
