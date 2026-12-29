//! Publishes the draft pull requests the engine owns, one observation at a
//! time.
//!
//! [`DraftPrPublisher::reconcile`] takes a PR observation a caller already
//! holds and does at most one `markPullRequestReadyForReview` mutation. Before
//! mutating it claims an attempt, then reads the PR's current head and the base branch's required
//! checks. It starts no loop: retries happen when a caller next reconciles.
//! Ownership, delivery, manual mode and retry state live in
//! [`WorkDb`], which callers update as PRs are created and delivered.
//!
//! It reads no creation setting, so turning draft creation off later does not
//! strand drafts the engine already owns. [`DraftPrPublisher::publish_ready`]
//! runs it over every watched PR, deriving delivery from execution history.

use std::time::Duration;

use anyhow::Result;
use boss_engine_storage_values::draft_publication::{MARKED_READY_BASIS, OBSERVED_BASIS};
use boss_github::gh_runner::{GhRunner, GhRunnerError};
use boss_observation_contracts::{PrLifecycleProbe, PrLifecycleState};
use boss_work_db::{DraftAttemptFailure, DraftBlocker, DraftClaim, WorkDb};

mod checks;
mod continuation;
mod continuation_diagnostics;
mod github;
mod pass;

pub use checks::{RequiredChecks, RequiredContexts, required_checks};
pub use continuation::{CI_STALL_SECS, ContinuationReport};
use github::CallError;
pub use github::{MARK_READY_MUTATION, PR_TARGET_QUERY};
pub use pass::PassReport;

/// How long a claimed attempt holds off other callers.
const CLAIM_LEASE_SECS: i64 = 300;
/// How long the mutation may take, well inside the claim's lease.
const MARK_READY_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the reads before it may take, also inside the lease.
const TARGET_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// How long before asking again after the required checks could not be proven.
const UNPROVEN_RETRY_SECS: i64 = 300;
const FIRST_RETRY_SECS: i64 = 60;
const RATE_LIMIT_RETRY_SECS: i64 = 900;
/// First delay after GitHub refuses a read. A missing permission does not clear
/// quickly, and every retry costs up to three requests.
const REFUSED_READ_RETRY_SECS: i64 = 900;
const MAX_RETRY_SECS: i64 = 3600;
/// Attempts per delivered head when the failure may clear by itself.
const MAX_TRANSIENT_ATTEMPTS: u32 = 8;
/// Attempts per delivered head when GitHub refuses the request.
const MAX_REFUSED_ATTEMPTS: u32 = 3;
/// Why a draft with a failed required check is waiting.
const CHECKS_FAILED: &str = "Required checks failed";
const CHECKS_PENDING: &str = "Required checks are still running";
const CHECKS_UNPROVEN: &str = "The full check results are not known yet";
const UNIDENTIFIED: &str = "GitHub did not identify the pull request and its latest commit";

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

/// The GitHub call an attempt failed on.
#[derive(Clone, Copy)]
enum Call {
    ReadTarget,
    MarkReady,
}

/// Holds no state of its own: claims and retry timing live in [`WorkDb`].
pub struct DraftPrPublisher<'a> {
    db: &'a WorkDb,
    github: &'a dyn GhRunner,
    adopt_branch_gate: bool,
}

impl<'a> DraftPrPublisher<'a> {
    pub fn new(db: &'a WorkDb, github: &'a dyn GhRunner) -> Self {
        Self {
            db,
            github,
            adopt_branch_gate: true,
        }
    }

    /// Control whether intent adoption requires the PR head branch to match the
    /// requesting run's branch identity. Defaults to `true`.
    pub fn with_adopt_branch_gate(mut self, enabled: bool) -> Self {
        self.adopt_branch_gate = enabled;
        self
    }

    /// Reconcile the PR `probe` describes with its stored publication state.
    /// `head_generation` is the owning item's
    /// [`WorkDb::pr_head_observation_generation`], read before `probe` was
    /// requested. `now` is in epoch seconds. A newer run must declare its
    /// delivery not to supersede an earlier one.
    pub async fn reconcile(
        &self,
        probe: &PrLifecycleProbe,
        head_generation: i64,
        now: i64,
    ) -> Result<PublicationOutcome> {
        self.reconcile_for(probe, head_generation, true, now).await
    }

    async fn reconcile_for(
        &self,
        probe: &PrLifecycleProbe,
        head_generation: i64,
        declarations_required: bool,
        now: i64,
    ) -> Result<PublicationOutcome> {
        let url = probe.url.as_str();
        let Some(row) = self.db.draft_publication(url)? else {
            return Ok(PublicationOutcome::NotOwned);
        };
        let head = probe.head_ref_oid.as_deref().filter(|head| !head.is_empty());
        // Checked before anything else: this is how a publication that
        // succeeded on GitHub but was never recorded here is recovered.
        if probe.is_draft == Some(false) {
            self.db.record_draft_pr_published_at(url, head, OBSERVED_BASIS, now)?;
            return Ok(PublicationOutcome::Published);
        }
        if row.published_at.is_some() {
            return Ok(PublicationOutcome::Published);
        }
        if !matches!(probe.state, PrLifecycleState::Open(_)) {
            return Ok(PublicationOutcome::Closed);
        }
        if probe.is_draft.is_none() {
            return self.waiting(url, now, "GitHub did not say whether the pull request is a draft");
        }
        if row.manual {
            return self.waiting(url, now, blocker_reason(DraftBlocker::Manual));
        }
        let (Some(node_id), Some(head)) = (probe.node_id.as_deref(), head) else {
            return self.waiting(url, now, UNIDENTIFIED);
        };
        // What the observation alone rules out costs nothing to answer.
        match required_checks(probe.ci_checks.as_ref(), &RequiredContexts::Unknown) {
            RequiredChecks::Pending => return self.waiting(url, now, CHECKS_PENDING),
            RequiredChecks::Failed => return self.waiting(url, now, CHECKS_FAILED),
            _ => {}
        }
        if let Some(blocker) =
            self.db
                .draft_publication_blocker(url, head, head_generation, now, declarations_required)?
        {
            return self.blocked(url, now, blocker);
        }
        // Claimed before the reads, so that a failing or hung read is recorded
        // and backs off just as a failing mutation does.
        let (attempt, token) = match self.claim(url, head, head_generation, declarations_required, now)? {
            DraftClaim::Claimed { attempt, token } => (attempt, token),
            DraftClaim::Blocked(blocker) => return self.blocked(url, now, blocker),
        };
        let target = tokio::time::timeout(TARGET_READ_TIMEOUT, github::publication_target(self.github, node_id))
            .await
            .unwrap_or_else(|_| Err(GhRunnerError::transient("the request timed out")));
        let target = match target {
            Ok(target) => target,
            Err(error) => return self.failed(url, token, attempt, now, Call::ReadTarget, github::classify(error)),
        };
        if target.head != head {
            let reason = blocker_reason(DraftBlocker::StaleObservation);
            return self.release(url, token, DraftAttemptFailure::NotSent, reason);
        }
        let held = match required_checks(probe.ci_checks.as_ref(), &target.required) {
            RequiredChecks::NoneRequired | RequiredChecks::Passed => None,
            RequiredChecks::Pending => Some((DraftAttemptFailure::NotSent, CHECKS_PENDING)),
            RequiredChecks::Failed => Some((DraftAttemptFailure::NotSent, CHECKS_FAILED)),
            RequiredChecks::Unknown => Some((DraftAttemptFailure::Defer(now + UNPROVEN_RETRY_SECS), CHECKS_UNPROVEN)),
        };
        if let Some((failure, reason)) = held {
            return self.release(url, token, failure, reason);
        }
        self.note_mark_ready(url, true, now);
        let marked = tokio::time::timeout(MARK_READY_TIMEOUT, github::mark_ready(self.github, node_id))
            .await
            .unwrap_or_else(|_| Err(CallError::Transient("the request timed out".to_owned())));
        match marked {
            Ok(()) => {
                // A failure here leaves the claim in place; the next
                // observation shows a published PR and records it above.
                self.db
                    .record_draft_pr_published_at(url, Some(head), MARKED_READY_BASIS, now)?;
                Ok(PublicationOutcome::Published)
            }
            Err(error) => {
                // A timeout or lost connection may still have published it.
                if !matches!(error, CallError::Transient(_)) {
                    self.note_mark_ready(url, false, now);
                }
                self.failed(url, token, attempt, now, Call::MarkReady, error)
            }
        }
    }

    fn claim(
        &self,
        url: &str,
        head: &str,
        head_generation: i64,
        declarations_required: bool,
        now: i64,
    ) -> Result<DraftClaim> {
        self.db.claim_draft_publication(
            url,
            head,
            head_generation,
            now,
            now + CLAIM_LEASE_SECS,
            declarations_required,
        )
    }

    /// Give back a claim that sent no mutation.
    fn release(&self, url: &str, token: i64, failure: DraftAttemptFailure, reason: &str) -> Result<PublicationOutcome> {
        self.db.record_draft_publication_failure(url, token, failure, reason)?;
        Ok(PublicationOutcome::Waiting(reason.to_owned()))
    }

    fn waiting(&self, url: &str, now: i64, reason: &str) -> Result<PublicationOutcome> {
        self.db.set_draft_publication_reason(url, reason, now)?;
        Ok(PublicationOutcome::Waiting(reason.to_owned()))
    }

    fn blocked(&self, url: &str, now: i64, blocker: DraftBlocker) -> Result<PublicationOutcome> {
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
            _ => self.waiting(url, now, blocker_reason(blocker)),
        }
    }

    /// Attribution for the history only, so a failure never stops publication.
    fn note_mark_ready(&self, url: &str, sent: bool, now: i64) {
        if let Err(err) = self.db.note_draft_mark_ready(url, sent, now) {
            tracing::warn!(%url, ?err, "failed to note the publication request");
        }
    }

    fn failed(
        &self,
        url: &str,
        token: i64,
        attempt: u32,
        now: i64,
        call: Call,
        error: CallError,
    ) -> Result<PublicationOutcome> {
        let delay = |first: i64| {
            let delay = boss_backoff::exponential_delay(
                Duration::from_secs(first.unsigned_abs()),
                Duration::from_secs(MAX_RETRY_SECS.unsigned_abs()),
                attempt.saturating_sub(1),
            );
            now + delay.as_secs() as i64
        };
        // How long to wait first, and how many attempts this failure allows.
        let (retry, reason) = match &error {
            CallError::Paused => (None, "GitHub traffic is paused".to_owned()),
            CallError::RateLimited(message) => (
                Some((RATE_LIMIT_RETRY_SECS, MAX_TRANSIENT_ATTEMPTS)),
                format!("GitHub is rate limiting requests: {message}"),
            ),
            CallError::Transient(message) => (
                Some((FIRST_RETRY_SECS, MAX_TRANSIENT_ATTEMPTS)),
                format!("GitHub could not be reached: {message}"),
            ),
            CallError::Refused(message) => {
                let (first, refused) = match call {
                    Call::ReadTarget => (REFUSED_READ_RETRY_SECS, "say which checks are required"),
                    Call::MarkReady => (FIRST_RETRY_SECS, "publish the pull request"),
                };
                (
                    Some((first, MAX_REFUSED_ATTEMPTS)),
                    format!("GitHub refused to {refused}: {message}"),
                )
            }
        };
        let (failure, reason) = match retry {
            None => (DraftAttemptFailure::NotSent, reason),
            Some((first, limit)) if attempt < limit => (DraftAttemptFailure::RetryAt(delay(first)), reason),
            Some(_) => (
                DraftAttemptFailure::Stop,
                format!("Gave up publishing after {attempt} attempts: {reason}"),
            ),
        };
        tracing::warn!(pr_url = url, attempt, ?failure, %reason, "draft publication attempt failed");
        if !self.db.record_draft_publication_failure(url, token, failure, &reason)? {
            return Ok(PublicationOutcome::RetryLater(
                "A newer attempt has replaced this one".to_owned(),
            ));
        }
        Ok(match failure {
            DraftAttemptFailure::Stop => PublicationOutcome::Stopped(reason),
            _ => PublicationOutcome::RetryLater(reason),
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
        DraftBlocker::StaleObservation => "The pull request has newer commits than this observation",
        DraftBlocker::ProducerActive => "Another run is still working on this pull request",
        DraftBlocker::Superseded => "A newer run stopped without delivering its work",
        DraftBlocker::Stopped => "Publishing has stopped until new work is delivered",
        DraftBlocker::BackingOff => "Waiting before trying to publish again",
    }
}

#[cfg(test)]
mod tests;
