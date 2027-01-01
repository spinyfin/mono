//! A PR that changes an approved design's implementation breakdown must carry an
//! updated project plan. This fetches the breakdown at the PR's base and head;
//! `boss_work_db` decides whether a plan covers the change.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;

use crate::work::WorkExecution;
use crate::work::project_plans::ChangedBreakdown;
use crate::{StopOutcome, WorkerCompletionHandler};

const BREAKDOWN_HEADING: &str = "## Proposed implementation task breakdown";

/// The two ends of a PR and the files it changes.
#[derive(Debug, Clone)]
pub struct PrRevisions {
    /// Merge-base commit of the PR, not the current tip of the base branch.
    pub base_sha: String,
    pub head_sha: String,
    pub files: Vec<String>,
}

/// GitHub reads the gate needs.
#[async_trait]
pub trait BreakdownSource: Send + Sync {
    async fn revisions(&self, pr_url: &str) -> Result<PrRevisions>;
    /// `Ok(None)` when the path does not exist at `sha`.
    async fn file_at(&self, pr_url: &str, path: &str, sha: &str) -> Result<Option<String>>;
}

/// [`BreakdownSource`] backed by `gh`.
pub struct GhBreakdownSource;

#[async_trait]
impl BreakdownSource for GhBreakdownSource {
    async fn revisions(&self, pr_url: &str) -> Result<PrRevisions> {
        let view = boss_github::pr_files::fetch_pr_view_json(pr_url, "baseRefOid,headRefOid,files").await?;
        let sha = |key: &str| {
            view.get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .with_context(|| format!("PR view of {pr_url} has no `{key}`"))
        };
        let base_ref = sha("baseRefOid")?;
        let head_sha = sha("headRefOid")?;
        let repo = boss_github::pr_url::repo_from_pr_url(pr_url)
            .with_context(|| format!("`{pr_url}` is not a GitHub pull request URL"))?;
        let base_sha = boss_github::compare::fetch_merge_base(repo, &base_ref, &head_sha).await?;
        Ok(PrRevisions {
            base_sha,
            head_sha,
            files: boss_github::pr_files::parse_changed_file_paths(&view),
        })
    }

    async fn file_at(&self, pr_url: &str, path: &str, sha: &str) -> Result<Option<String>> {
        let mut parts = pr_url.trim_start_matches("https://github.com/").split('/');
        let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
            anyhow::bail!("`{pr_url}` is not a GitHub pull request URL");
        };
        let bytes = boss_github::contents::fetch_repo_file_bytes(owner, repo, path, sha).await?;
        Ok(bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }
}

/// The breakdown section of a design document; empty when it has none.
fn breakdown_section(document: &str) -> String {
    let mut lines = document
        .lines()
        .skip_while(|line| !line.trim_end().eq_ignore_ascii_case(BREAKDOWN_HEADING));
    let Some(heading) = lines.next() else {
        return String::new();
    };
    let mut section = vec![heading.trim_end()];
    section.extend(lines.take_while(|line| !line.starts_with("## ")).map(str::trim_end));
    section.join("\n").trim_end().to_owned()
}

/// Markdown files of the PR whose breakdown section differs between its ends.
async fn changed_breakdowns(
    source: &Arc<dyn BreakdownSource>,
    pr_url: &str,
) -> Result<(String, Vec<ChangedBreakdown>)> {
    let revisions = source.revisions(pr_url).await?;
    let mut changed = Vec::new();
    for path in revisions.files.iter().filter(|path| path.ends_with(".md")) {
        let base = source.file_at(pr_url, path, &revisions.base_sha).await?;
        let head = source.file_at(pr_url, path, &revisions.head_sha).await?;
        let base = base.as_deref().map(breakdown_section).unwrap_or_default();
        let head = head.as_deref().map(breakdown_section).unwrap_or_default();
        // A document that did not have a breakdown is not an approved design.
        if !base.is_empty() && base != head {
            changed.push(ChangedBreakdown { base, head });
        }
    }
    Ok((revisions.head_sha, changed))
}

impl WorkerCompletionHandler {
    /// Refuse completing a PR that changes an approved breakdown without an
    /// updated plan for that PR and head. Fails closed when GitHub cannot be
    /// read. `None` lets completion continue.
    pub(crate) async fn stop_for_unplanned_breakdown_change(
        &self,
        execution: &WorkExecution,
        pr_url: &str,
    ) -> Option<StopOutcome> {
        match self.work_db.project_plan_breakdown_gate_applies(&execution.id) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(err) => {
                tracing::error!(execution_id = %execution.id, ?err, "breakdown gate: could not read work state");
                return Some(StopOutcome::DbError);
            }
        }
        let checked = async {
            let (head_sha, changed) = changed_breakdowns(&self.breakdown_source, pr_url).await?;
            self.work_db
                .refuse_project_plan_breakdown_without_plan(&execution.id, pr_url, &head_sha, &changed)
        }
        .await;
        match checked {
            Ok(None) => None,
            Ok(Some(refusal)) => Some(
                self.stop_for_missing_project_plan(&execution.id, &anyhow::anyhow!(refusal))
                    .await,
            ),
            Err(err) => {
                let err: anyhow::Error = err;
                let reason = anyhow::anyhow!(
                    "Could not check whether {pr_url} changes an approved implementation breakdown: {err:#}. \
                     Completion is refused until the check can run."
                );
                Some(self.stop_for_missing_project_plan(&execution.id, &reason).await)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    struct MapSource {
        revisions: PrRevisions,
        files: HashMap<(String, String), String>,
    }

    #[async_trait]
    impl BreakdownSource for MapSource {
        async fn revisions(&self, _pr_url: &str) -> Result<PrRevisions> {
            Ok(self.revisions.clone())
        }

        async fn file_at(&self, _pr_url: &str, path: &str, sha: &str) -> Result<Option<String>> {
            Ok(self.files.get(&(path.to_owned(), sha.to_owned())).cloned())
        }
    }

    fn design(section: &str) -> String {
        format!("# Design\n\n## Proposed implementation task breakdown\n\n{section}\n")
    }

    #[tokio::test]
    async fn compares_the_breakdown_at_the_reported_base_sha() {
        let source: Arc<dyn BreakdownSource> = Arc::new(MapSource {
            revisions: PrRevisions {
                base_sha: "merge-base".into(),
                head_sha: "head".into(),
                files: vec!["docs/design.md".into()],
            },
            files: HashMap::from([
                (
                    ("docs/design.md".into(), "merge-base".into()),
                    design("### Implement storage"),
                ),
                (
                    ("docs/design.md".into(), "head".into()),
                    design("### Implement storage"),
                ),
                (
                    ("docs/design.md".into(), "base-branch-tip".into()),
                    design("### Implement storage and an index"),
                ),
            ]),
        });
        let (_, changed) = changed_breakdowns(&source, "https://github.com/o/r/pull/1")
            .await
            .unwrap();
        assert!(
            changed.is_empty(),
            "the merge-base section matches the head; a later base-branch tip must not refuse"
        );
    }

    #[tokio::test]
    async fn reports_a_breakdown_that_differs_from_the_merge_base() {
        let source: Arc<dyn BreakdownSource> = Arc::new(MapSource {
            revisions: PrRevisions {
                base_sha: "merge-base".into(),
                head_sha: "head".into(),
                files: vec!["docs/design.md".into()],
            },
            files: HashMap::from([
                (
                    ("docs/design.md".into(), "merge-base".into()),
                    design("### Implement storage"),
                ),
                (
                    ("docs/design.md".into(), "head".into()),
                    design("### Implement storage and an index"),
                ),
            ]),
        });
        let (_, changed) = changed_breakdowns(&source, "https://github.com/o/r/pull/1")
            .await
            .unwrap();
        assert_eq!(changed.len(), 1);
    }
}
