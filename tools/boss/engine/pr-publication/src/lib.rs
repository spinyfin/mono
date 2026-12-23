//! Publishes the draft pull requests the engine owns, one observation at a
//! time.
//!
//! [`DraftPrPublisher::reconcile`] takes a PR observation a caller already
//! holds and does at most one `markPullRequestReadyForReview` mutation. It
//! starts no loop and reads nothing from GitHub: retries happen when a caller
//! next reconciles. Ownership, delivery, manual mode and retry state live in
//! [`WorkDb`], which callers update as PRs are created and delivered.
//!
//! It reads no creation setting, so turning draft creation off later does not
//! strand drafts the engine already owns.

use std::sync::Arc;

use anyhow::Result;
use boss_github::gh_runner::GhRunner;
use boss_observation_contracts::{PrLifecycleProbe, PrLifecycleState};
use boss_work_db::{DraftAttemptFailure, DraftBlocker, DraftClaim, WorkDb};

mod checks;
mod github;

pub use checks::{RequiredChecks, required_checks};
pub use github::MARK_READY_MUTATION;
use github::MarkReadyError;

/// How long a claimed attempt holds off other callers.
const CLAIM_LEASE_SECS: i64 = 300;
const FIRST_RETRY_SECS: i64 = 60;
const RATE_LIMIT_RETRY_SECS: i64 = 900;
const MAX_RETRY_SECS: i64 = 3600;
/// Attempts per delivered head when the failure may clear by itself.
const MAX_TRANSIENT_ATTEMPTS: u32 = 8;
/// Attempts per delivered head when GitHub refuses the request.
const MAX_REFUSED_ATTEMPTS: u32 = 3;

/// What one reconcile pass established. The text is plain language, fit to show
/// a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicationOutcome {
    /// The engine does not own publication of this PR.
    NotOwned,
    /// The PR is no longer a draft.
    Published,
    /// The PR closed without being published.
    Closed,
    /// Something other than GitHub's answer has to change first.
    Waiting(String),
    /// An attempt failed; a later pass tries again.
    RetryLater(String),
    /// No further attempt until a new head is delivered.
    Stopped(String),
}

pub struct DraftPrPublisher {
    db: Arc<WorkDb>,
    github: Arc<dyn GhRunner>,
}

impl DraftPrPublisher {
    pub fn new(db: Arc<WorkDb>, github: Arc<dyn GhRunner>) -> Self {
        Self { db, github }
    }

    /// Reconcile the PR `probe` describes with its stored publication state.
    /// `now` is in epoch seconds.
    pub async fn reconcile(&self, probe: &PrLifecycleProbe, now: i64) -> Result<PublicationOutcome> {
        let url = probe.url.as_str();
        let Some(row) = self.db.draft_publication(url)? else {
            return Ok(PublicationOutcome::NotOwned);
        };
        let head = probe.head_ref_oid.as_deref().filter(|head| !head.is_empty());
        // Checked before anything else: this is how a publication that
        // succeeded on GitHub but was never recorded here is recovered.
        if probe.is_draft == Some(false) {
            self.db
                .record_draft_pr_published(url, head, "draft_publication_observed")?;
            return Ok(PublicationOutcome::Published);
        }
        if row.published_at.is_some() {
            return Ok(PublicationOutcome::Published);
        }
        if !matches!(probe.state, PrLifecycleState::Open(_)) {
            return Ok(PublicationOutcome::Closed);
        }
        if probe.is_draft.is_none() {
            return self.waiting(url, "GitHub did not say whether the pull request is a draft");
        }
        if row.manual {
            return self.waiting(url, blocker_reason(DraftBlocker::Manual));
        }
        let (Some(node_id), Some(head)) = (probe.node_id.as_deref(), head) else {
            return self.waiting(url, "GitHub did not identify the pull request and its latest commit");
        };
        match required_checks(probe.ci_checks.as_ref()) {
            RequiredChecks::NoneRequired | RequiredChecks::Passed => {}
            RequiredChecks::Pending => return self.waiting(url, "Required checks are still running"),
            RequiredChecks::Failed => return self.waiting(url, "Required checks failed"),
            RequiredChecks::Unknown => return self.waiting(url, "The full check results are not known yet"),
        }

        let attempt = match self
            .db
            .claim_draft_publication(url, head, now, now + CLAIM_LEASE_SECS)?
        {
            DraftClaim::Claimed { attempt } => attempt,
            DraftClaim::Blocked(blocker) => return self.blocked(url, blocker),
        };
        match github::mark_ready(self.github.as_ref(), node_id).await {
            Ok(()) => {
                // A failure here leaves the claim in place; the next
                // observation shows a published PR and records it above.
                self.db
                    .record_draft_pr_published(url, Some(head), "draft_publication_marked_ready")?;
                Ok(PublicationOutcome::Published)
            }
            Err(error) => self.failed(url, head, attempt, now, error),
        }
    }

    fn waiting(&self, url: &str, reason: &str) -> Result<PublicationOutcome> {
        self.db.set_draft_publication_reason(url, reason)?;
        Ok(PublicationOutcome::Waiting(reason.to_owned()))
    }

    fn blocked(&self, url: &str, blocker: DraftBlocker) -> Result<PublicationOutcome> {
        match blocker {
            DraftBlocker::NotOwned => Ok(PublicationOutcome::NotOwned),
            DraftBlocker::AlreadyPublished => Ok(PublicationOutcome::Published),
            // Keep the stored failure reason: it says why we are here.
            DraftBlocker::Stopped | DraftBlocker::BackingOff => {
                let reason = self
                    .db
                    .draft_publication(url)?
                    .and_then(|row| row.reason)
                    .unwrap_or_else(|| blocker_reason(blocker).to_owned());
                Ok(match blocker {
                    DraftBlocker::Stopped => PublicationOutcome::Stopped(reason),
                    _ => PublicationOutcome::RetryLater(reason),
                })
            }
            _ => self.waiting(url, blocker_reason(blocker)),
        }
    }

    fn failed(
        &self,
        url: &str,
        head: &str,
        attempt: u32,
        now: i64,
        error: MarkReadyError,
    ) -> Result<PublicationOutcome> {
        let delay = |first: i64| {
            let factor = 1_i64 << attempt.saturating_sub(1).min(10);
            now + first.saturating_mul(factor).min(MAX_RETRY_SECS)
        };
        let (failure, reason) = match &error {
            MarkReadyError::Paused => (DraftAttemptFailure::NotSent, "GitHub traffic is paused".to_owned()),
            MarkReadyError::RateLimited(_) if attempt < MAX_TRANSIENT_ATTEMPTS => (
                DraftAttemptFailure::RetryAt(delay(RATE_LIMIT_RETRY_SECS)),
                "GitHub is rate limiting requests".to_owned(),
            ),
            MarkReadyError::Transient(message) if attempt < MAX_TRANSIENT_ATTEMPTS => (
                DraftAttemptFailure::RetryAt(delay(FIRST_RETRY_SECS)),
                format!("GitHub could not be reached: {message}"),
            ),
            MarkReadyError::Refused(message) if attempt < MAX_REFUSED_ATTEMPTS => (
                DraftAttemptFailure::RetryAt(delay(FIRST_RETRY_SECS)),
                format!("GitHub refused to publish the pull request: {message}"),
            ),
            MarkReadyError::RateLimited(message)
            | MarkReadyError::Transient(message)
            | MarkReadyError::Refused(message) => (
                DraftAttemptFailure::Stop,
                format!("Gave up publishing after {attempt} attempts: {message}"),
            ),
        };
        tracing::warn!(pr_url = url, attempt, ?failure, %reason, "draft publication attempt failed");
        self.db.record_draft_publication_failure(url, head, failure, &reason)?;
        Ok(match failure {
            DraftAttemptFailure::Stop => PublicationOutcome::Stopped(reason),
            DraftAttemptFailure::RetryAt(_) | DraftAttemptFailure::NotSent => PublicationOutcome::RetryLater(reason),
        })
    }
}

fn blocker_reason(blocker: DraftBlocker) -> &'static str {
    match blocker {
        DraftBlocker::NotOwned => "The engine does not publish this pull request",
        DraftBlocker::AlreadyPublished => "The pull request is already published",
        DraftBlocker::Manual => "Left as a draft for a person to publish",
        DraftBlocker::NotDelivered => "The work has not been delivered yet",
        DraftBlocker::StaleHead => "The latest commit has not been delivered",
        DraftBlocker::ProducerActive => "Another run is still working on this pull request",
        DraftBlocker::Stopped => "Publishing has stopped until new work is delivered",
        DraftBlocker::BackingOff => "Waiting before trying to publish again",
    }
}

#[cfg(test)]
mod tests;
