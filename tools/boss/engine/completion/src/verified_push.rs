//! Push-time verification and durable recording of worker-pushed commits.
//!
//! When a worker runs a publishing command (`cube pr create`, `cube pr update`,
//! or `jj git push` on a revision), the engine independently checks GitHub for
//! the current pull request head OID and checks the execution's leased local
//! workspace (`::@`) for that commit before persisting an
//! [`crate::work::ExecutionVerifiedPush`] row. Neither worker text claims,
//! timing, nor branch names alone can manufacture push evidence.

use super::*;

fn same_pr_url(left: &str, right: &str) -> bool {
    let left_trimmed = left.trim();
    let right_trimmed = right.trim();
    let left_norm = boss_github::pr_url::canonical_pr_url(left_trimmed);
    let right_norm = boss_github::pr_url::canonical_pr_url(right_trimmed);
    left_norm.as_deref().unwrap_or(left_trimmed) == right_norm.as_deref().unwrap_or(right_trimmed)
}

fn announced_head_matches(announced: &str, live_head: &str) -> bool {
    let announced = announced.trim();
    let live_head = live_head.trim();
    !announced.is_empty()
        && !live_head.is_empty()
        && (live_head.eq_ignore_ascii_case(announced)
            || (announced.len() >= 7
                && live_head.len() >= announced.len()
                && live_head[..announced.len()].eq_ignore_ascii_case(announced)))
}

impl WorkerCompletionHandler {
    /// Independently verify and durably record a commit just pushed by
    /// `execution_id`, retiring any stale pre-push revision nudges on success.
    pub async fn verify_and_record_push_after_capture(
        &self,
        execution_id: &str,
        announced_head: Option<&str>,
        observed_pr_url: Option<&str>,
    ) -> Option<crate::work::ExecutionVerifiedPush> {
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) => execution,
            Err(err) => {
                tracing::debug!(
                    execution_id,
                    ?err,
                    "verified_push: execution unknown; skipping push verification",
                );
                return None;
            }
        };

        let pr_url = if matches!(
            execution.kind,
            ExecutionKind::RevisionImplementation | ExecutionKind::CiRemediation | ExecutionKind::ConflictResolution
        ) {
            let Some(bound) = self.resolve_bound_pr_url(&execution) else {
                tracing::debug!(
                    execution_id,
                    "verified_push: revision execution has no bound PR URL; skipping",
                );
                return None;
            };
            if let Some(observed) = observed_pr_url.map(str::trim).filter(|s| !s.is_empty())
                && !same_pr_url(observed, &bound)
            {
                tracing::warn!(
                    execution_id,
                    observed_pr_url = observed,
                    bound_pr_url = %bound,
                    "verified_push: observed PR URL does not match revision's bound PR; refusing push record",
                );
                return None;
            }
            bound
        } else if let Some(verified) = self
            .verified_staged_pr_url(execution_id, &execution, "push-time commit verification")
            .await
        {
            verified
        } else {
            self.resolve_bound_pr_url(&execution)?
        };

        let repo_slug = match parse_repo_slug(&execution.repo_remote_url).or_else(|_| parse_repo_slug(&pr_url)) {
            Ok(slug) => slug,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    pr_url = %pr_url,
                    ?err,
                    "verified_push: could not parse repo slug; skipping push verification",
                );
                return None;
            }
        };
        let Some(pr_number) = pr_number_from_url(&pr_url) else {
            tracing::warn!(
                execution_id,
                pr_url = %pr_url,
                "verified_push: could not parse PR number; skipping push verification",
            );
            return None;
        };

        let live_head = match self
            .branch_verifier
            .fetch_pr_head_oid_fresh(&repo_slug, pr_number)
            .await
        {
            Ok(oid) => oid.trim().to_owned(),
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    pr_url = %pr_url,
                    ?err,
                    "verified_push: live PR head OID query failed; refusing unverified push record",
                );
                return None;
            }
        };
        if live_head.is_empty() {
            return None;
        }

        if let Some(announced) = announced_head.map(str::trim).filter(|s| !s.is_empty())
            && !announced_head_matches(announced, &live_head)
        {
            tracing::warn!(
                execution_id,
                pr_url = %pr_url,
                announced_head = announced,
                live_head = %live_head,
                "verified_push: announced push SHA does not match live GitHub PR head; refusing push record",
            );
            return None;
        }

        let is_local = execution
            .host_id
            .as_deref()
            .map(str::trim)
            .is_none_or(|host| host.is_empty() || host == "local");
        if is_local {
            let Some(workspace_path) = execution
                .workspace_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                tracing::warn!(
                    execution_id,
                    pr_url = %pr_url,
                    "verified_push: local execution has no workspace_path; refusing push record",
                );
                return None;
            };
            match self
                .workspace_diff_verifier
                .workspace_holds_pushed_commit(Path::new(workspace_path), &live_head)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(
                        execution_id,
                        pr_url = %pr_url,
                        live_head = %live_head,
                        workspace_path,
                        "verified_push: live PR head is not in this execution's workspace ancestry; refusing push record",
                    );
                    return None;
                }
                Err(err) => {
                    tracing::warn!(
                        execution_id,
                        pr_url = %pr_url,
                        live_head = %live_head,
                        workspace_path,
                        ?err,
                        "verified_push: workspace ancestry verification failed; refusing push record",
                    );
                    return None;
                }
            }
        } else {
            // Remote host workspaces cannot be read locally: require the
            // worker's publication command output to name the exact SHA GitHub
            // now reports on the PR head.
            let Some(announced) = announced_head.map(str::trim).filter(|s| !s.is_empty()) else {
                tracing::debug!(
                    execution_id,
                    pr_url = %pr_url,
                    host_id = ?execution.host_id,
                    "verified_push: remote push had no announced commit SHA; skipping",
                );
                return None;
            };
            if !announced_head_matches(announced, &live_head) {
                return None;
            }
        }

        match self
            .work_db
            .record_verified_execution_push(execution_id, &pr_url, &live_head)
        {
            Ok(Some(recorded)) => {
                self.retire_pre_push_unpublished_nudge(execution_id);
                tracing::info!(
                    execution_id,
                    pr_url = %recorded.pr_url,
                    head_before = ?recorded.head_before,
                    head_after = %recorded.head_after,
                    start_replaced = recorded.start_replaced,
                    "verified_push: recorded durable engine-verified execution push",
                );
                Some(recorded)
            }
            Ok(None) => {
                tracing::debug!(
                    execution_id,
                    pr_url = %pr_url,
                    live_head = %live_head,
                    "verified_push: PR head did not advance from prior recorded head; nothing recorded",
                );
                None
            }
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    pr_url = %pr_url,
                    live_head = %live_head,
                    ?err,
                    "verified_push: failed to persist verified execution push",
                );
                None
            }
        }
    }
}
