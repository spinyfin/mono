use serde::Serialize;
use serde_json::Value;

/// Why a comparison could not be built. Fetch failures are transient; incomplete
/// GitHub evidence is deterministic and must never look like an unchanged patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SourceError {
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
        Self::Fetch(err.to_string())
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
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct FilePatch {
    pub path: String,
    pub previous_path: Option<String>,
    pub status: String,
    pub patch: String,
}

#[derive(Debug, Serialize)]
pub struct RangeDiff {
    pub before: PrDiff,
    pub after: PrDiff,
}

pub(super) async fn load(pr_url: &str, approved: &str, repaired: &str) -> Result<RangeDiff, SourceError> {
    let metadata = boss_github::pr_files::fetch_pr_comparison_metadata(pr_url)
        .await
        .map_err(SourceError::fetch)?;
    if metadata.head_sha != repaired {
        return Err(SourceError::fetch("PR changed while collecting its repair review"));
    }
    // Comparing the same pinned base tip with each immutable head asks GitHub
    // for each head's own merge base, including across force-pushed rebases.
    let before = load_diff(&metadata.base_repository, &metadata.base_sha, approved).await?;
    let after = load_diff(&metadata.base_repository, &metadata.base_sha, repaired).await?;
    if after.files.len() as u64 != metadata.changed_files {
        return Err(SourceError::incomplete("incomplete repaired PR inventory"));
    }
    Ok(RangeDiff { before, after })
}

async fn load_diff(repository: &str, base: &str, head: &str) -> Result<PrDiff, SourceError> {
    let json = boss_github::compare::gh_compare_jq(repository, base, head, ".")
        .await
        .map_err(SourceError::fetch)?;
    let value = serde_json::from_str(&json).map_err(SourceError::incomplete)?;
    parse_diff(&value, head)
}

pub(super) fn parse_diff(value: &Value, head: &str) -> Result<PrDiff, SourceError> {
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
    let mut patches = Vec::new();
    for file in inventory {
        let patch = match file.patch {
            Some(patch) => patch,
            None if file.status == "renamed" && file.additions == 0 && file.deletions == 0 => String::new(),
            None => {
                return Err(SourceError::incomplete(format!(
                    "no complete text patch for {}",
                    file.filename
                )));
            }
        };
        let additions = patch.lines().filter(|line| line.starts_with('+')).count() as u64;
        let deletions = patch.lines().filter(|line| line.starts_with('-')).count() as u64;
        if additions != file.additions || deletions != file.deletions {
            return Err(SourceError::incomplete(format!(
                "truncated patch for {}",
                file.filename
            )));
        }
        // Line-number movement alone is not a change to the PR. Keep context
        // and hunk headings so similar edits in different functions still differ.
        let patch = patch
            .lines()
            .map(|line| {
                if let Some(hunk) = line.strip_prefix("@@ ") {
                    hunk.split_once(" @@").map_or(line, |(_, context)| context)
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        patches.push(FilePatch {
            path: file.filename,
            previous_path: file.previous_filename,
            status: file.status,
            patch,
        });
    }
    patches.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(PrDiff {
        merge_base: merge_base.into(),
        head: head.into(),
        files: patches,
    })
}
