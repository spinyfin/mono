use serde::Serialize;
use serde_json::Value;

/// Why a comparison could not be built. Retryable fetch failures are transient; incomplete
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
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct FilePatch {
    pub path: String,
    pub previous_path: Option<String>,
    pub status: String,
    pub patch: String,
    pub blob_sha: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RangeDiff {
    #[serde(rename = "original_pr_change")]
    pub before: PrDiff,
    #[serde(rename = "conflict_fix_result")]
    pub after: PrDiff,
}

#[async_trait::async_trait]
pub(super) trait SourceFetcher: Sync {
    async fn metadata(&self, pr_url: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError>;
    async fn compare(&self, repository: &str, base: &str, head: &str) -> Result<Value, SourceError>;
}

struct GithubFetcher;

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
}

pub(super) async fn load(pr_url: &str, approved: &str, repaired: &str) -> Result<RangeDiff, SourceError> {
    load_using(&GithubFetcher, pr_url, approved, repaired).await
}

pub(super) async fn load_using(
    fetcher: &dyn SourceFetcher,
    pr_url: &str,
    approved: &str,
    repaired: &str,
) -> Result<RangeDiff, SourceError> {
    let metadata = fetcher.metadata(pr_url).await?;
    let (repository, base, heads) = comparison_endpoints(&metadata, approved, repaired)?;
    // Both comparisons use the pinned base tip; GitHub computes each head's
    // own merge base, including across force-pushed rebases.
    let before = fetcher.compare(repository, base, heads[0]).await?;
    let after = fetcher.compare(repository, base, heads[1]).await?;
    assemble(&metadata, approved, repaired, &before, &after)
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

pub(super) fn assemble(
    metadata: &boss_github::pr_files::PrComparisonMetadata,
    approved: &str,
    repaired: &str,
    before: &Value,
    after: &Value,
) -> Result<RangeDiff, SourceError> {
    comparison_endpoints(metadata, approved, repaired)?;
    let before = parse_diff(before, approved)?;
    let after = parse_diff(after, repaired)?;
    if after.files.len() as u64 != metadata.changed_files {
        return Err(SourceError::incomplete("incomplete repaired PR inventory"));
    }
    Ok(RangeDiff { before, after })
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
        if file.status == "renamed"
            && file
                .previous_filename
                .as_deref()
                .is_none_or(|path| path.trim().is_empty())
        {
            return Err(SourceError::incomplete("rename has no previous filename"));
        }
        let blob_sha = if file.patch.is_none() {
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
        let patch = match file.patch {
            None if file.status == "renamed" && file.additions == 0 && file.deletions == 0 => String::new(),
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
            blob_sha,
        });
    }
    patches.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(PrDiff {
        merge_base: merge_base.into(),
        head: head.into(),
        files: patches,
    })
}
