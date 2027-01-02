//! Attribution of a revision's finishing PR head to a commit the run is
//! known to have published.
//!
//! A revision worker pushes to the chain root's existing PR, which a
//! concurrently-active parent worker also writes to. Comparing the live PR
//! head with the moving nudge baseline alone cannot tell the revision's own
//! commit from an outside push. This module checks the live head against the
//! run's publication evidence — the pushed ref SHAs parsed from its push
//! output, including abbreviated ref SHAs, or a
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

/// The commit this run published, when the live PR head is someone else's: the
/// latest pushed ref SHA, else the retained contribution, that is not the
/// commit the run started from.
pub(super) fn run_publication_under_live_head(
    execution: &crate::work::WorkExecution,
    push_heads: &[String],
    retained_head: Option<&str>,
) -> Option<String> {
    let start = execution.pr_head_before.as_deref().unwrap_or_default().trim();
    let start = start.to_ascii_lowercase();
    push_heads
        .iter()
        .rev()
        .map(String::as_str)
        .chain(retained_head)
        .map(str::trim)
        .find(|sha| is_push_sha(sha) && !start.starts_with(&sha.to_ascii_lowercase()))
        .map(str::to_owned)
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

    /// Whether `live_head` is a commit this run is known to have published.
    ///
    /// Evidence is the ref SHA(s) parsed from the run's own push output
    /// (`push_heads`), matching abbreviated refs directly against the live head,
    /// plus a previously stamped contribution. A workspace commit by itself
    /// is not publication evidence.
    pub(super) async fn revision_head_is_known_publication(
        &self,
        _execution: &crate::work::WorkExecution,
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
        push_heads.iter().map(|head| head.trim()).any(|pushed| {
            is_push_sha(pushed) && live_head.to_ascii_lowercase().starts_with(&pushed.to_ascii_lowercase())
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
