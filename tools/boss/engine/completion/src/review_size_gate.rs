//! Shared automatic re-review gate.
use crate::{BranchVerifier, parse_repo_slug};
use boss_github::pr_url::pr_number_from_url;

pub(crate) struct NoopSkipOutcome {
    pub(crate) reason: Option<&'static str>,
    pub(crate) head_sha: Option<String>,
}

/// Free-function body of [`crate::WorkerCompletionHandler::check_noop_skip_outcome`] — see
/// `check_noop_skip_outcome`'s doc for the four-rule description. Shared with the
/// declared-delivery completion path
/// ([`super::run_done_declaration::maybe_enqueue_declared_delivery_reviewer`])
/// so a future change to the skip rules cannot silently apply to only one of
/// the two completion paths.
pub(crate) async fn noop_skip_outcome(
    branch_verifier: &dyn BranchVerifier,
    pr_url: &str,
    producing: &crate::work::WorkExecution,
    review_cycle: i64,
    last_reviewed_sha: Option<&str>,
    head_oid_hint: Option<String>,
    min_review_changed_lines: u64,
) -> NoopSkipOutcome {
    let Some(last_sha) = last_reviewed_sha else {
        return NoopSkipOutcome {
            reason: None,
            head_sha: head_oid_hint,
        }; // first review
    };
    if review_cycle == 0 {
        return NoopSkipOutcome {
            reason: None,
            head_sha: head_oid_hint,
        }; // first review (belt-and-suspenders; last_sha is None when cycle=0)
    }

    // Parse repo slug and PR number for GitHub API calls.
    let repo_slug = match parse_repo_slug(&producing.repo_remote_url) {
        Ok(slug) => slug,
        Err(err) => {
            tracing::warn!(
                repo_remote_url = %producing.repo_remote_url,
                ?err,
                "pr_review noop gate: cannot parse repo slug; proceeding with review",
            );
            return NoopSkipOutcome {
                reason: None,
                head_sha: head_oid_hint,
            };
        }
    };
    let Some(pr_number) = pr_number_from_url(pr_url) else {
        tracing::warn!(
            pr_url,
            "pr_review noop gate: cannot parse PR number; proceeding with review",
        );
        return NoopSkipOutcome {
            reason: None,
            head_sha: head_oid_hint,
        };
    };

    // Fetch current PR head SHA, unless the pure-rebase gate already
    // fetched it this cycle.
    let current_head = match head_oid_hint {
        Some(sha) => sha,
        None => match branch_verifier.fetch_pr_head_oid(&repo_slug, pr_number).await {
            Ok(sha) => sha,
            Err(err) => {
                tracing::warn!(
                    pr_url,
                    ?err,
                    "pr_review noop gate: cannot fetch PR head OID; proceeding with review",
                );
                return NoopSkipOutcome {
                    reason: None,
                    head_sha: None,
                };
            }
        },
    };

    // Rule 2: exact SHA match — nothing changed since last review.
    if current_head == last_sha {
        return NoopSkipOutcome {
            reason: Some(boss_work_db::ReviewSkipReason::ShaUnchanged.as_str()),
            head_sha: Some(current_head),
        };
    }

    // Rules 3 & 4: compare effective diff between last-reviewed head and
    // current head. Fail open on API errors.
    let diff_lines = match branch_verifier
        .fetch_diff_line_count(&repo_slug, last_sha, &current_head)
        .await
    {
        Ok(n) => n,
        Err(err) => {
            tracing::warn!(
                pr_url,
                last_reviewed_sha = last_sha,
                current_head = %current_head,
                ?err,
                "pr_review noop gate: cannot fetch diff line count; proceeding with review",
            );
            return NoopSkipOutcome {
                reason: None,
                head_sha: Some(current_head),
            };
        }
    };

    if diff_lines == 0 {
        return NoopSkipOutcome {
            reason: Some(boss_work_db::ReviewSkipReason::EmptyDiff.as_str()),
            head_sha: Some(current_head),
        };
    }

    if min_review_changed_lines > 0 && diff_lines < min_review_changed_lines {
        return NoopSkipOutcome {
            reason: Some(boss_work_db::ReviewSkipReason::TrivialDiff.as_str()),
            head_sha: Some(current_head),
        };
    }

    NoopSkipOutcome {
        reason: None,
        head_sha: Some(current_head),
    }
}
