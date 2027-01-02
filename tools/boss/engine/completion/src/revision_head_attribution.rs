//! Attribution of a revision's finishing PR head to a commit the run is
//! known to have published.
//!
//! A revision worker pushes to the chain root's existing PR, which a
//! concurrently-active parent worker also writes to. Comparing the live PR
//! head with the moving nudge baseline alone cannot tell the revision's own
//! commit from an outside push. This module checks the live head against the
//! run's publication evidence — the pushed ref SHAs parsed from its push
//! output, resolved against the execution workspace or its bookmarks, or a
//! previously stamped contribution — and absorbs an unmatched head into the
//! nudge baseline so no later confirmation gate credits it to the run.

use super::*;

/// How a revision's live PR head was attributed to the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RevisionHeadAttribution {
    /// Live head matches a commit this run is known to have published.
    OwnPush,
    /// Live head is someone else's; the nudge baseline absorbed it.
    Absorbed,
    /// Live head equals the nudge baseline and is not a known publication.
    Unchanged,
    /// The live head or its attribution evidence could not be read; retryable.
    Unread,
    /// The attribution kill switch is off: legacy behavior, proceed as before.
    LegacyProceed,
}

/// Whether `sha` looks like an abbreviated or full hex commit id.
fn is_push_sha(sha: &str) -> bool {
    let sha = sha.trim();
    (6..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

impl WorkerCompletionHandler {
    /// The retained contributed head when durable push evidence is enabled.
    pub(super) fn retained_revision_contributed_head(&self, execution_id: &str) -> Result<Option<String>> {
        if !self
            .feature_flags
            .is_enabled(&crate::flags::RETAIN_REPAIR_PUSH_EVIDENCE)
        {
            return Ok(None);
        }
        let head = self.work_db.get_revision_stop_contributed_head(execution_id)?;
        Ok(head.map(|head| head.trim().to_owned()).filter(|head| !head.is_empty()))
    }

    /// Commits present in the execution's workspace: working copy, its
    /// parent, and the execution's publication bookmarks. Empty when the
    /// workspace is missing or `jj` cannot answer; lookup errors and timeouts
    /// are logged rather than silently treated as a non-match.
    ///
    /// These are only candidate commits. [`Self::revision_head_is_known_publication`]
    /// credits one only when it also matches a ref this run pushed, so a
    /// merely checked-out parent (`@-`) is never evidence by itself.
    async fn local_published_heads(&self, execution: &crate::work::WorkExecution) -> Vec<String> {
        let Some(path) = execution.workspace_path.as_deref().filter(|path| !path.is_empty()) else {
            return Vec::new();
        };
        let path = std::path::Path::new(path);
        if !path.is_dir() {
            return Vec::new();
        }
        let mut revsets = vec!["@".to_owned(), "@-".to_owned()];
        for branch in self.work_item_branches(execution) {
            if !revsets.contains(&branch) {
                revsets.push(branch);
            }
        }
        const LOCAL_HEAD_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        let lookup = async {
            use boss_engine_recovery::execution_bookmark::{Jj, LocalJj};
            let mut heads = Vec::new();
            for revset in &revsets {
                match LocalJj
                    .run(
                        path,
                        &[
                            "log",
                            "-r",
                            revset,
                            "--no-graph",
                            "-T",
                            "commit_id",
                            "--ignore-working-copy",
                        ],
                    )
                    .await
                {
                    Ok(sha) => {
                        let sha = sha.trim();
                        if !sha.is_empty() && !heads.iter().any(|head| head == sha) {
                            heads.push(sha.to_owned());
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            execution_id = %execution.id,
                            workspace = %path.display(),
                            revset = %revset,
                            ?err,
                            "revision head attribution: jj commit lookup failed",
                        );
                    }
                }
            }
            heads
        };
        match tokio::time::timeout(LOCAL_HEAD_LOOKUP_TIMEOUT, lookup).await {
            Ok(heads) => heads,
            Err(_) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    workspace = %path.display(),
                    "revision head attribution: jj commit lookup timed out",
                );
                Vec::new()
            }
        }
    }

    /// Whether `live_head` is a commit this run is known to have published.
    ///
    /// Evidence is the ref SHA(s) parsed from the run's own push output
    /// (`push_heads`), resolved against the execution workspace or its
    /// bookmarks so an abbreviated pushed ref matches its full local commit,
    /// plus a previously stamped contribution. A workspace commit by itself
    /// is not publication evidence.
    pub(super) async fn revision_head_is_known_publication(
        &self,
        execution: &crate::work::WorkExecution,
        live_head: &str,
        push_heads: &[String],
        retained_head: Option<&str>,
    ) -> bool {
        let live_head = live_head.trim();
        if live_head.is_empty() {
            return false;
        }
        if retained_head.is_some_and(|head| head.trim() == live_head) {
            return true;
        }
        if push_heads.iter().any(|head| head.trim() == live_head) {
            return true;
        }
        let abbreviated: Vec<&str> = push_heads
            .iter()
            .map(|head| head.trim())
            .filter(|head| is_push_sha(head))
            .collect();
        if abbreviated.is_empty() {
            return false;
        }
        self.local_published_heads(execution).await.iter().any(|local| {
            local == live_head
                && abbreviated
                    .iter()
                    .any(|pushed| local.to_ascii_lowercase().starts_with(&pushed.to_ascii_lowercase()))
        })
    }

    /// Attribute `live_head` to this run, absorbing a moved unmatched head
    /// into the nudge baseline. Returns [`RevisionHeadAttribution::Unread`]
    /// when the database cannot answer so the caller can retry rather than
    /// absorb.
    pub(super) async fn attribute_revision_head_to_known_publication(
        &self,
        execution_id: &str,
        execution: &crate::work::WorkExecution,
        live_head: &str,
        push_heads: &[String],
        retained_head: Option<&str>,
    ) -> RevisionHeadAttribution {
        if self
            .revision_head_is_known_publication(execution, live_head, push_heads, retained_head)
            .await
        {
            return RevisionHeadAttribution::OwnPush;
        }
        let baseline = match self.work_db.execution_pr_nudge_baseline(execution_id) {
            Ok(head) => head,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    ?err,
                    "revision head attribution: could not read nudge baseline",
                );
                return RevisionHeadAttribution::Unread;
            }
        };
        if baseline.as_deref() == Some(live_head) {
            tracing::info!(
                execution_id,
                head = %live_head,
                "revision head attribution: live head is unchanged and not this run's publication",
            );
            return RevisionHeadAttribution::Unchanged;
        }
        if let Err(err) = self.work_db.absorb_execution_pr_nudge_baseline(execution_id, live_head) {
            tracing::warn!(
                execution_id,
                ?err,
                head = %live_head,
                "revision head attribution: could not record unattributed head movement",
            );
            return RevisionHeadAttribution::Unread;
        }
        tracing::info!(
            execution_id,
            head = %live_head,
            "revision head attribution: live head is not this run's publication; absorbing",
        );
        RevisionHeadAttribution::Absorbed
    }
}
