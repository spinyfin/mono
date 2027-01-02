//! Attribute successful ref updates observed in publication tool results.
use super::*;

/// A successful Cube push emits this receipt only after the transport reports
/// an actual update. Read-only head announcements are deliberately insufficient.
fn publication_ref_update(output: &str) -> Option<(&str, &str)> {
    let mut receipts = output.lines().filter_map(|line| {
        let mut words = line.strip_prefix("cube ref-update ")?.split_whitespace();
        let before = words.next()?;
        let after = words.next()?;
        let full_sha = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
        (words.next().is_none() && full_sha(before) && full_sha(after) && before != after).then_some((before, after))
    });
    let receipt = receipts.next()?;
    receipts.next().is_none().then_some(receipt)
}

impl WorkerCompletionHandler {
    pub(super) fn verified_push_evidence_enabled(&self) -> bool {
        self.work_db
            .merge_intent_failed_repair_push_evidence_enabled()
            .unwrap_or(false)
    }

    /// The progress-event adapter supplies the observed command status and
    /// transport receipt, rather than interpreting workspace ancestry as a push.
    pub async fn verify_publication_after_capture(
        &self,
        execution_id: &str,
        output: &str,
        succeeded: bool,
        pr_url: &str,
    ) -> Option<crate::work::ExecutionVerifiedPush> {
        if !succeeded || !self.verified_push_evidence_enabled() {
            return None;
        }
        let (before, after) = publication_ref_update(output)?;
        self.verify_and_record_push_after_capture(execution_id, Some(after), Some(pr_url), Some(before))
            .await
    }

    pub(super) async fn verify_and_record_push_after_capture(
        &self,
        execution_id: &str,
        announced_head: Option<&str>,
        observed_pr_url: Option<&str>,
        replaced_head: Option<&str>,
    ) -> Option<crate::work::ExecutionVerifiedPush> {
        if !self.verified_push_evidence_enabled() {
            return None;
        }
        let after = announced_head.filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
        let before = replaced_head.filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
        if before == after {
            return None;
        }
        let execution = self.work_db.get_execution(execution_id).ok()?;
        // A remote host's free-text claim has no engine-controlled transport
        // observation. Until that host provides one, fail closed even with a SHA.
        if execution
            .host_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|h| !h.is_empty() && h != "local")
        {
            return None;
        }
        let pr_url = self.resolve_bound_pr_url(&execution)?;
        if boss_github::pr_url::canonical_pr_url(observed_pr_url?) != boss_github::pr_url::canonical_pr_url(&pr_url) {
            return None;
        }
        let repo_slug = parse_repo_slug(&execution.repo_remote_url).ok()?;
        let pr_number = pr_number_from_url(&pr_url)?;
        let workspace = Path::new(execution.workspace_path.as_deref()?);
        if !self
            .workspace_diff_verifier
            .workspace_holds_pushed_commit(workspace, after)
            .await
            .ok()?
        {
            return None;
        }
        // GitHub can briefly serve the old head after a successful transport.
        // Retry both errors and mismatches, without accepting a different head.
        for attempt in 0..3 {
            if !self.verified_push_evidence_enabled() {
                return None;
            }
            if self
                .branch_verifier
                .fetch_pr_head_oid_fresh(&repo_slug, pr_number)
                .await
                .is_ok_and(|head| head.trim() == after)
            {
                let recorded = self
                    .work_db
                    .record_verified_execution_ref_update(execution_id, &pr_url, before, after)
                    .ok()??;
                self.retire_pre_push_unpublished_nudge(execution_id);
                return Some(recorded);
            }
            if attempt < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        None
    }
}
