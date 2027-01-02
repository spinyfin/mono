//! Closed set of merge presentations. Every builder chooses a state here;
//! the invariant fixtures match it exhaustively, so adding a presentation
//! requires a deterministic row rather than hoping random sampling reaches it.
use boss_protocol::MergePopoverStage;

macro_rules! presentations {
    ($($name:ident => ($stage:ident, $summary:literal)),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(super) enum Presentation { $($name),+ }
        impl Presentation {
            #[cfg(test)]
            pub(super) const ALL: &[Self] = &[$(Self::$name),+];
            pub(super) fn stage(self) -> MergePopoverStage {
                match self { $(Self::$name => MergePopoverStage::$stage),+ }
            }
            pub(super) fn summary(self) -> &'static str {
                match self { $(Self::$name => $summary),+ }
            }
        }
    };
}

presentations! {
    ReviewFindingsNeedAttention => (Ended, "Merge: review findings need attention"),
    AutomaticRepairReviewNeedsAttention => (Ended, "Merge: automatic repair review needs attention"),
    PlanReviewPending => (HumanReview, "Merge: plan review pending"),
    ConflictCleared => (Unrequested, "Merge: conflict cleared"),
    ReviewNeeded => (Ended, "Merge: review needed"),
    AwaitingBackgroundReview => (AiReview, "Merge: awaiting background review"),
    ParentPullRequest => (Unrequested, "Merge: parent pull request"),
    NoPullRequest => (Unrequested, "Merge: no pull request"),
    CouldNotPauseMerging => (Ended, "Merge: could not pause merging"),
    Merged => (Merged, "Merge: merged"),
    MergedBeforePause => (Merged, "Merge: merged before pause"),
    CouldNotResumeMerging => (Ended, "Merge: could not resume merging"),
    ConflictFixStopped => (Ended, "Merge: conflict fix stopped"),
    ResolvingConflicts => (ConflictResolution, "Merge: resolving conflicts"),
    Paused => (Ended, "Merge: paused"),
    WaitingToResolveConflicts => (ConflictResolution, "Merge: waiting to resolve conflicts"),
    ConflictFixFailed => (Ended, "Merge: conflict fix failed"),
    ConflictNeedsAttention => (Ended, "Merge: conflict needs attention"),
    WaitingOnAnotherChange => (Revision, "Merge: waiting on another change"),
    WaitingForRevision => (Revision, "Merge: waiting for revision"),
    ChangesNeedAttention => (Ended, "Merge: changes need attention"),
    HeldForReviewFix => (Revision, "Merge: held for review fix"),
    UpdatingThePullRequest => (BaseUpdate, "Merge: updating the pull request"),
    RepairingChecks => (CiRepair, "Merge: repairing checks"),
    RetryingChecks => (CiRepair, "Merge: retrying checks"),
    ChecksFailed => (Ended, "Merge: checks failed"),
    ChangesRequested => (Ended, "Merge: changes requested"),
    AiReviewNeedsAttention => (Ended, "Merge: AI review needs attention"),
    AiReviewHasNotStarted => (AiReview, "Merge: AI review has not started"),
    WaitingForAiReview => (AiReview, "Merge: waiting for AI review"),
    ReviewingAutomaticFix => (AiReview, "Merge: reviewing automatic fix"),
    WaitingForBoss => (Requested, "Merge: waiting for Boss"),
    NeedsAttention => (Ended, "Merge: needs attention"),
    QueueRejected => (Ended, "Merge: queue rejected"),
    RequeuedAfterFailure => (InQueue, "Merge: requeued after failure"),
    InQueue => (InQueue, "Merge: in queue"),
    ApprovalRequired => (HumanReview, "Merge: approval required"),
    GithubRateLimit => (GithubRetry, "Merge: GitHub rate limit"),
    GithubUnavailable => (GithubRetry, "Merge: GitHub unavailable"),
    Continued => (Requested, "Merge: continued"),
    WaitingForChecks => (Checks, "Merge: waiting for checks"),
    Requested => (Requested, "Merge: requested"),
    NoConflicts => (Unrequested, "Merge: no conflicts"),
    NotRequested => (Unrequested, "Merge: not requested"),
    RequestEnded => (Ended, "Merge: request ended"),
    RetryLimitReached => (Ended, "Merge: retry limit reached"),
    RemovedFromQueue => (Ended, "Merge: removed from queue"),
    RequestAgain => (Ended, "Merge: request again"),
    CannotVerifyRebaseEquivalence => (Ended, "Merge: can't verify rebase equivalence"),
    RecordedRequestEnded => (Ended, "Merge: request ended"),
    ReviewFixNeedsAttention => (Revision, "Merge: needs attention"),
    CheckingRebase => (BaseUpdate, "Merge: checking rebase"),
}
