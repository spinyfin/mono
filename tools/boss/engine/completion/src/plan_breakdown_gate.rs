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
        Ok(PrRevisions {
            base_sha: sha("baseRefOid")?,
            head_sha: sha("headRefOid")?,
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
            if changed.is_empty() {
                return Ok(None);
            }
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
