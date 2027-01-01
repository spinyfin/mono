//! Engine-host services the poller's sweep drives but does not own.
//!
//! The sweep decides *when* a PR observation calls for conflict handling,
//! design-doc pointer maintenance or project population; the engine carries
//! each out against the services that own the behaviour (conflict watch and
//! its escalation ladder, the design detector, the Populator). Those services
//! sit above the poller — they consume its probe types — so the poller sees
//! them only through the traits below, which the engine's composition root
//! implements and injects. Nothing here depends on the engine, the completion
//! service or the dispatch coordinator.
//!
//! Every method keeps the result and ordering of the call it replaced: the
//! sweep awaits the same futures at the same points and reads the same
//! boolean / count back.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use async_trait::async_trait;
use boss_execution_contracts::{CubeClient, ExecutionPublisher};
use boss_metrics::Registry;
use boss_observation_contracts::{DesignDetection, PrLifecycleProbe};
use boss_work_db::{CiContinuation, DraftWatch, PendingMergeCheck, PrStateChecker, WorkDb};

/// What the sweep knows about *how* a freshly observed conflict may be
/// remediated, before the host chooses between its remediators.
///
/// The sweep is the detection path: it must never await the escalation ladder
/// (a cube lease plus a real rebase) on its own task. Whether the ladder runs
/// at all, and whether it runs on the host's bounded background remediator or
/// inline, is the host's decision; these are only the inputs the sweep owns.
#[derive(Clone, Copy)]
pub struct ConflictResponse<'a> {
    /// The mechanical-rebase ladder is enabled (the `conflict_ladder_mechanical_rebase`
    /// flag as the completion service reports it). `false` takes the worker-only
    /// path: the conflict revision is spawned directly.
    pub ladder_enabled: bool,
    /// The cube client the sweep was given, for a host with no background
    /// remediator wired to fall back to running the ladder inline. `None` (and no
    /// remediator) leaves the ladder disabled.
    pub cube_client: Option<&'a dyn CubeClient>,
}

impl ConflictResponse<'_> {
    /// Detection that is not a fresh conflict (a recovery re-arm): never the ladder.
    pub const WORKER_ONLY: ConflictResponse<'static> = ConflictResponse {
        ladder_enabled: false,
        cube_client: None,
    };
}

/// The probe evidence that a recorded conflict has cleared.
#[derive(Clone, Copy)]
pub struct ConflictCleared<'a> {
    /// The PR's labels (an opt-out label gates the whole flow).
    pub labels: &'a [String],
    /// GitHub's raw `mergeable` value, quoted into the retire audit.
    pub raw_mergeable: &'a str,
    /// GitHub's raw `mergeStateStatus` value, quoted into the retire audit.
    pub raw_merge_state_status: &'a str,
}

/// What the conflict lane did with a PR the merge queue evicted for a merge
/// conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueConflictHandoff {
    /// A merge-conflict revision was created for the eviction.
    RevisionSpawned,
    /// A conflict remediation is already live on the PR (a revision still
    /// being worked, or a mechanical rebase in flight): nothing was added.
    AlreadyInFlight,
    /// A durable policy refusal prevented starting remediation (maintenance
    /// turned off, churn guard tripped, or the PR is no longer open).
    /// `reason` says why in plain words, fit to show the repo owner.
    NotStarted { reason: String },
    /// A transient error prevented starting remediation (DB read/write error,
    /// or a transient probe/spawn failure). The caller must not mark the
    /// eviction handled; it should retry on the next sweep.
    RetryableFailure { reason: String },
}

/// Conflict detection and retirement, owned by the engine's conflict watch.
#[async_trait]
pub trait ConflictHandling: Send + Sync {
    /// The merge queue evicted this PR for a merge conflict. The evidence is
    /// the queue's own, so the host must not consult `probe`'s mergeability:
    /// GitHub reads the head as `MERGEABLE` whenever the conflict is with the
    /// queue's merge base rather than the target branch as GitHub last saw
    /// it. `colliding_pr` names the queued sibling PR when Trunk's eviction
    /// comment identified one. Ensures exactly one live conflict remediation
    /// exists for the PR and reports what it did. The default starts nothing —
    /// a host with no conflict lane.
    async fn on_queue_conflict_eviction(
        &self,
        _work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        _pr_checker: &dyn PrStateChecker,
        _candidate: &PendingMergeCheck,
        _probe: &PrLifecycleProbe,
        _colliding_pr: Option<u64>,
    ) -> QueueConflictHandoff {
        QueueConflictHandoff::NotStarted {
            reason: "this engine has no conflict remediation wired to the merge queue".to_owned(),
        }
    }

    /// A PR the sweep just probed is `CONFLICTING`. Records the attempt, publishes,
    /// and hands remediation to the host's remediator. Returns whether a conflict
    /// was flagged this call.
    async fn on_conflict_detected(
        &self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        response: ConflictResponse<'_>,
        pr_checker: &dyn PrStateChecker,
        candidate: &PendingMergeCheck,
        probe: &PrLifecycleProbe,
    ) -> bool;

    /// A PR with a recorded conflict probed definitively `MERGEABLE`. Retires the
    /// attempt and unblocks the parent. Returns whether anything was retired.
    async fn on_conflict_resolved(
        &self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        cube_client: Option<&dyn CubeClient>,
        candidate: &PendingMergeCheck,
        cleared: ConflictCleared<'_>,
    ) -> bool;

    /// Reconcile an engine-held request using this pass's live GitHub observation.
    /// Returns `true` when this pass handed a newly discovered conflict to
    /// conflict resolution (so the sweep must not immediately resume the merge
    /// using the older clean probe from this same pass).
    async fn resume_waiting_merge(
        &self,
        _work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        _candidate: &PendingMergeCheck,
        _probe: &PrLifecycleProbe,
    ) -> bool {
        false
    }

    /// Continue a human-requested merge after a definitive clean probe.
    async fn resume_merge_after_conflict(
        &self,
        _work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        _candidate: &PendingMergeCheck,
    ) {
    }

    /// Turn off GitHub auto-merge for a merge request that conflict resolution
    /// stopped while it was armed.
    async fn disarm_stopped_merge(
        &self,
        _work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        _candidate: &PendingMergeCheck,
    ) {
    }

    /// Archives conflict-fix revisions that are moot now the PR is mergeable.
    /// Returns how many were closed.
    fn retire_moot_conflict_revisions(
        &self,
        work_db: &WorkDb,
        candidate: &PendingMergeCheck,
        labels: &[String],
    ) -> usize;
}

/// A merged design PR whose project the Populator should now fill with tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopulationRequest {
    pub project_id: String,
    pub product_id: String,
    pub design_task_id: String,
    pub pr_url: String,
}

/// Auto-population of a project's implementation tasks from a merged design doc.
pub trait PopulationRequests: Send + Sync {
    /// Enqueue the Populator for `request`. Cheap and synchronous: materialisation
    /// runs on a background task so the poller loop never blocks on it.
    fn enqueue_from_merge(&self, work_db: &WorkDb, request: PopulationRequest);
}

/// The optional passes that ride the loop's full-sweep cadence — speculative
/// conflict prediction and stacked-PR auto-structuring. Each keeps its own
/// throttle schedule, so the loop owns one runner for its lifetime.
#[async_trait]
pub trait SweepPasses: Send {
    /// Predict conflicts for `candidates` (the caller has checked the feature flag).
    async fn run_speculative_pass(
        &mut self,
        work_db: &WorkDb,
        cube_client: &dyn CubeClient,
        metrics: &Registry,
        candidates: &[PendingMergeCheck],
    );

    /// Whether the stacking pass's own throttle allows a pass at `now`. The loop
    /// asks before reading candidates, so throttled ticks cost no database read.
    fn stacking_pass_due(&self, now: Instant) -> bool;

    /// Offer stacked-PR restructuring for `candidates` (the caller has checked the
    /// feature flag and [`Self::stacking_pass_due`]).
    async fn run_stacking_pass(
        &mut self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        metrics: &Registry,
        candidates: &[PendingMergeCheck],
    );
}

/// Hands the loop its pass runner.
pub trait LoopPasses: Send + Sync {
    /// Fresh pass state for one loop. Called once, as the loop starts.
    fn start_passes(&self) -> Box<dyn SweepPasses>;
}

/// The active products: the product selected in the app plus any named by
/// dispatch focus, so the poller can spend its full probes where they will
/// be acted on.
///
/// The poller probes a PR in an active product in full every pass, and a PR in
/// any other product only for merge or close, on a slower cadence (see
/// `probe_tier`). Nothing is dropped: every tracked PR in every product is
/// still watched for merge and close.
#[async_trait]
pub trait ActiveProducts: Send + Sync {
    /// The product ids to treat as active, or `None` when none is singled
    /// out (no app connected, nothing selected, no dispatch focus), which
    /// makes every product active. Called once before each pass, so it must be
    /// cheap and must not block on the poller.
    async fn active_product_ids(&self) -> Option<HashSet<String>>;
}

/// No product is singled out: every product is active, so every in-review PR
/// that is not parked or dormant is probed in full every pass.
#[derive(Debug, Default, Clone, Copy)]
pub struct EveryProductActive;

#[async_trait]
impl ActiveProducts for EveryProductActive {
    async fn active_product_ids(&self) -> Option<HashSet<String>> {
        None
    }
}

/// Everything the sweep needs from the engine host: conflict handling, design-doc
/// pointer maintenance (the same [`DesignDetection`] contract the completion
/// service consumes), project population, draft PR publication and the loop's
/// optional passes.
#[async_trait]
pub trait SweepHost: ConflictHandling + DesignDetection + PopulationRequests + LoopPasses {
    /// The standing-merge-request submit path, when this host has one. The
    /// merge poller uses it to requeue a failed merge-queue construction once
    /// before minting a repair. Hosts without a merge path return `None`,
    /// leaving the ordinary repair behavior in place.
    fn queue_requeuer(&self) -> Option<&dyn crate::queue_ci_contract::QueueRequeuer> {
        None
    }

    /// Whether this PR family uses the size-based post-merge eligibility experiment.
    fn post_merge_size_eligibility(&self, _cycle_root_id: &str) -> bool {
        false
    }

    /// Copy committed lifecycle observations into the host forensic log.
    fn emit_merge_intent_audit(&self, _work_db: &WorkDb) {}

    /// Judge the deliveries waiting on CI against this pass's observations.
    /// Returns those that passed and are still owed a review.
    ///
    /// When `expected_urls` is `Some`, only those URLs are treated as missing a
    /// probe if absent from `probes`, avoiding false `probe_absent` diagnostics
    /// on targeted passes.
    async fn reconcile_ci_continuations(
        &self,
        _work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        _probes: &HashMap<String, Result<PrLifecycleProbe, String>>,
        _expected_urls: Option<&std::collections::HashSet<String>>,
    ) -> Vec<CiContinuation> {
        Vec::new()
    }

    /// Publish the draft PRs the engine owns against this pass's
    /// observations. `watches` is every draft being watched, read before the
    /// PRs were probed; a PR absent from `probes` was not observed this time.
    /// When `expected_urls` is `Some`, only those URLs are treated as missing a
    /// probe if absent from `probes`.
    async fn publish_ready_drafts(
        &self,
        _work_db: &WorkDb,
        _publisher: &dyn ExecutionPublisher,
        _watches: &[DraftWatch],
        _probes: &HashMap<String, Result<PrLifecycleProbe, String>>,
        _expected_urls: Option<&std::collections::HashSet<String>>,
    ) {
    }
}
