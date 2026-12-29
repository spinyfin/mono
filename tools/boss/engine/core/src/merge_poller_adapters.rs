//! Engine-host implementations of the services the merge poller's sweep requests
//! but does not own: conflict handling with its bounded background remediator,
//! design-doc pointer maintenance, and project population.
//!
//! The poller decides *when* a PR observation calls for each of them
//! ([`boss_engine_merge_poller::SweepHost`]); this module carries the decision
//! out against conflict watch and its escalation ladder, the design detector and
//! the Populator, all of which sit above the poller because they consume its
//! probe types. [`CoreSweepHost`] is the one place production and the engine's
//! integration tests assemble them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use boss_engine_merge_intent_review_runner::{BackgroundRepairReview, BackgroundReviewRuntimeHandle, ReviewFinished};
use boss_engine_merge_poller::{
    ConflictCleared, ConflictHandling, ConflictResponse, LoopPasses, PopulationRequest, PopulationRequests,
    QueueConflictHandoff, SweepPasses,
};
use boss_engine_pr_publication::DraftPrPublisher;
use boss_execution_contracts::{CubeClient, ExecutionPublisher};
use boss_feature_flags::{ConflictDeferralArm, FeatureFlagsStore};
use boss_github::gh_runner::{CommandGhRunner, GhRunner};
use boss_observation_contracts::{DesignDetection, PrLifecycleProbe};

use crate::completion_adapters::CoreDocDetection;
use crate::conflict_deferral;
use crate::conflict_remediation::{ConflictRemediationQueue, LadderRemediationJob};
use crate::conflict_watch::{self, ConflictRemediationMode, ConflictSignal};
use crate::merge_conflict_handoff::ConflictSource;
use crate::metrics::Registry;
use crate::populator;
use crate::speculative_conflict::{self, SpeculativeCheckSchedule};
use crate::stacked_pr_structuring::{self, GhPrChangedFiles, StackingSchedule};
use crate::work::{DraftWatch, PendingMergeCheck, PrStateChecker, WorkDb};

/// The sweep host a production merge-poller loop runs against.
#[derive(bon::Builder)]
#[builder(on(String, into), builder_type(vis = ""))]
pub struct CoreSweepHost {
    /// Conflict remediation runs HERE — on its own bounded tasks — not on the
    /// detection path. See [`crate::conflict_remediation`] for why: the escalation
    /// ladder leases a cube workspace and rebases, which awaited inline turned a
    /// 60-second sweep into a 32-minute detection blackout. `None` runs the
    /// ladder inline on the sweep's task when the sweep has a cube client.
    remediation: Option<ConflictRemediationQueue>,
    /// Filled once the execution coordinator's host adapters exist; lets the
    /// remediation job probe a failed workspace on the host that refused it.
    host_adapters: Option<Arc<std::sync::OnceLock<Arc<dyn boss_execution_contracts::HostAdapterProvider>>>>,
    /// Shared slot giving the remediation job live access to feature flags.
    remediation_feature_flags: Option<Arc<std::sync::OnceLock<Arc<FeatureFlagsStore>>>>,
    design: CoreDocDetection,
    merge: MergeServices,
    /// Where the just-in-time conflict-resolution flags are read on every
    /// detection. `None` (tests, and any host built without flags) resolves
    /// every conflict on detection.
    feature_flags: Option<Arc<FeatureFlagsStore>>,
}

#[derive(bon::Builder)]
struct MergeServices {
    executor: Arc<dyn crate::merge_when_ready::DirectMergeExecutor>,
    review: Arc<dyn boss_engine_merge_intent_review::RepairReview>,
    delta_review: Arc<dyn crate::merge_intent::DeltaReviewDispatcher>,
    live: Option<Arc<boss_engine_merge_intent_review::LiveRepairReview>>,
    lockfile_verifier: Option<Arc<dyn boss_engine_merge_intent_review::LockfileVerifier>>,
    // `required` disables bon's implicit Option handling so the default is explicit.
    #[builder(required, default = None)]
    main_snapshot_source: Option<Arc<dyn boss_engine_merge_intent_review::MainSnapshotSource>>,
    #[builder(required, default = None)]
    repair_review_agent: Option<Arc<dyn boss_engine_merge_intent_review::RepairReviewAgent>>,
    custom_review: bool,
    /// Production runs reviews on bounded background tasks. `None` keeps the
    /// synchronous reviewer used by tests and one-shot tools.
    background_review: Option<BackgroundReviewRuntimeHandle>,
    /// Where draft publication reads required checks and marks PRs ready.
    draft_github: Arc<dyn GhRunner>,
}

impl MergeServices {
    fn rebuild_live_review(&mut self, feature_flags: Option<&Arc<FeatureFlagsStore>>) {
        if self.custom_review {
            return;
        }
        let mut live = boss_engine_merge_intent_review::LiveRepairReview::new();
        if let Some(flags) = feature_flags.cloned() {
            let workspace_flags = flags.clone();
            live = live.with_workspace_snapshots_enabled(move || {
                workspace_flags.is_enabled(boss_feature_flags::MERGE_WORKSPACE_SNAPSHOTS_FLAG)
            });
            let snapshot_flags = flags.clone();
            live = live.with_main_snapshot_recovery_enabled(move || {
                snapshot_flags.is_enabled(boss_feature_flags::MERGE_MAIN_SNAPSHOT_RECOVERY_FLAG)
            });
            let main_flags = flags.clone();
            live = live.with_main_aware_enabled(move || {
                main_flags.is_enabled(boss_feature_flags::MERGE_INTENT_MAIN_AWARE_REVIEW_FLAG)
            });
            let rename_flags = flags.clone();
            live = live.with_rename_comparison_enabled(move || {
                rename_flags.is_enabled(boss_feature_flags::MERGE_INTENT_COMPARE_RENAMES_FLAG)
            });
            live = live.with_lockfile_verification_enabled(move || {
                flags.is_enabled(boss_feature_flags::MERGE_INTENT_LOCKFILE_VERIFICATION_FLAG)
            });
        }
        if let Some(verifier) = self.lockfile_verifier.clone() {
            live = live.with_lockfile_verifier(verifier);
        }
        if let Some(source) = self.main_snapshot_source.clone() {
            live = live.with_main_snapshot_source(source);
        }
        if let Some(agent) = self.repair_review_agent.clone() {
            live = live.with_repair_review_agent(agent);
        }
        let live = Arc::new(live);
        self.live = Some(live.clone());
        self.review = self.in_background(live, feature_flags);
    }

    fn in_background(
        &self,
        review: Arc<dyn boss_engine_merge_intent_review::RepairReview>,
        feature_flags: Option<&Arc<FeatureFlagsStore>>,
    ) -> Arc<dyn boss_engine_merge_intent_review::RepairReview> {
        let Some(runtime) = self.background_review.clone() else {
            return review;
        };
        let background = BackgroundRepairReview::new(review, runtime);
        Arc::new(match feature_flags.cloned() {
            Some(flags) => background
                .with_enabled(move || flags.is_enabled(boss_feature_flags::MERGE_INTENT_BACKGROUND_REVIEW_FLAG)),
            None => background,
        })
    }
}

/// Asks the poller to reconcile a PR once its background review has a result.
struct ReconcileOnReview(Arc<dyn ExecutionPublisher>);

#[async_trait]
impl ReviewFinished for ReconcileOnReview {
    async fn review_finished(&self, pr_url: &str) {
        self.0.request_pr_reconcile(pr_url).await;
    }
}

/// How long positioning plus lockfile regeneration may run inside a merge
/// review. The review runs on a background task with its own overall deadline
/// (or, with that switched off, inline under a shorter one); this budget
/// maps a still-running regeneration to [`LockfileVerification::Transient`]
/// so cleanup can run instead of stranding the lease.
const LOCKFILE_VERIFY_TIMEOUT: Duration = Duration::from_secs(120);

#[async_trait]
trait WorkspaceLockfileRun: Send + Sync {
    async fn run(
        &self,
        workspace_path: &std::path::Path,
        merge_base: &str,
        lockfiles: &[String],
    ) -> boss_engine_merge_intent_review::LockfileVerification;
}

struct DefaultWorkspaceLockfileRun;

#[async_trait]
impl WorkspaceLockfileRun for DefaultWorkspaceLockfileRun {
    async fn run(
        &self,
        workspace_path: &std::path::Path,
        merge_base: &str,
        lockfiles: &[String],
    ) -> boss_engine_merge_intent_review::LockfileVerification {
        boss_engine_merge_intent_review::verify_lockfiles_at_merge_base(workspace_path, merge_base, lockfiles).await
    }
}

/// Releases the cube lease and unregisters it even if the caller future is
/// dropped mid-verification (poller timeout / cancellation).
struct LockfileLeaseGuard {
    cube_client: Arc<dyn CubeClient>,
    lease_id: String,
    released: bool,
}

impl LockfileLeaseGuard {
    fn arm(cube_client: Arc<dyn CubeClient>, lease: &boss_host_execution::types::CubeWorkspaceLease) -> Self {
        crate::ladder_lease_registry::register(lease);
        Self {
            cube_client,
            lease_id: lease.lease_id.clone(),
            released: false,
        }
    }

    async fn release(mut self) {
        crate::ladder_lease_registry::unregister(&self.lease_id);
        if let Err(err) = self.cube_client.release_workspace_with_reset(&self.lease_id).await {
            tracing::debug!(
                lease_id = %self.lease_id,
                ?err,
                "merge_poller_adapters: releasing lockfile-verification workspace failed (likely already released)",
            );
        }
        self.released = true;
    }
}

impl Drop for LockfileLeaseGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        crate::ladder_lease_registry::unregister(&self.lease_id);
        let cube_client = self.cube_client.clone();
        let lease_id = self.lease_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(err) = cube_client.release_workspace_with_reset(&lease_id).await {
                    tracing::warn!(
                        lease_id = %lease_id,
                        ?err,
                        "merge_poller_adapters: cancellation cleanup failed to release lockfile-verification workspace",
                    );
                }
            });
        } else {
            tracing::error!(
                lease_id = %self.lease_id,
                "merge_poller_adapters: dropped lockfile-verification lease with no tokio runtime; startup reap must recover it",
            );
        }
    }
}

struct CubeLockfileVerifier {
    cube_client: Arc<dyn CubeClient>,
    workspace_runner: Arc<dyn WorkspaceLockfileRun>,
    timeout: Duration,
}

impl CubeLockfileVerifier {
    fn new(cube_client: Arc<dyn CubeClient>) -> Self {
        Self {
            cube_client,
            workspace_runner: Arc::new(DefaultWorkspaceLockfileRun),
            timeout: LOCKFILE_VERIFY_TIMEOUT,
        }
    }

    async fn lease_workspace(
        &self,
        repo_id: &str,
        task_label: &str,
    ) -> anyhow::Result<boss_host_execution::types::CubeWorkspaceLease> {
        crate::conflict_ladder::lease_workspace_with_one_retry(self.cube_client.as_ref(), repo_id, task_label).await
    }

    async fn position_at_repaired_head(
        &self,
        workspace_path: &std::path::Path,
        pr_url: &str,
        repaired_head: &str,
    ) -> anyhow::Result<()> {
        if let Err(rev_err) = self
            .cube_client
            .goto_workspace_revision(workspace_path, repaired_head)
            .await
        {
            // A fork-headed PR's commit may not be in the shared store after
            // fetching `origin` alone; `goto_workspace` imports the fork / pull
            // ref without mutating local bookmarks on fork PRs, after which
            // `goto_workspace_revision` pins directly onto `repaired_head`.
            let Some((_, _, pr_number)) = boss_github::pr_url::parse_pr_url_parts(pr_url) else {
                return Err(rev_err);
            };
            self.cube_client
                .goto_workspace(workspace_path, pr_number)
                .await
                .map_err(|goto_err| goto_err.context(format!("revision goto first failed: {rev_err:#}")))?;
            self.cube_client
                .goto_workspace_revision(workspace_path, repaired_head)
                .await?;
        }
        Ok(())
    }

    async fn verify_in_lease(
        &self,
        lease: &boss_host_execution::types::CubeWorkspaceLease,
        request: &boss_engine_merge_intent_review::LockfileVerifyRequest,
    ) -> boss_engine_merge_intent_review::LockfileVerification {
        use boss_engine_merge_intent_review::LockfileVerification;

        match self
            .position_at_repaired_head(&lease.workspace_path, &request.pr_url, &request.repaired_head)
            .await
        {
            Ok(()) => {
                self.workspace_runner
                    .run(&lease.workspace_path, &request.merge_base, &request.lockfiles)
                    .await
            }
            Err(err) => {
                let detail = format!(
                    "could not position workspace at {} to verify {}: {err:#}",
                    request.repaired_head,
                    request.lockfiles.join(", ")
                );
                if err
                    .downcast_ref::<boss_host_execution::cube::CubeCliError>()
                    .is_some_and(|cube_err| cube_err.retryable())
                {
                    LockfileVerification::Transient(detail)
                } else {
                    LockfileVerification::Rejected(detail)
                }
            }
        }
    }
}

#[async_trait]
impl boss_engine_merge_intent_review::LockfileVerifier for CubeLockfileVerifier {
    async fn verify(
        &self,
        request: &boss_engine_merge_intent_review::LockfileVerifyRequest,
    ) -> boss_engine_merge_intent_review::LockfileVerification {
        use boss_engine_merge_intent_review::LockfileVerification;

        let repo = match self.cube_client.ensure_repo(&request.base_repository).await {
            Ok(repo) => repo,
            Err(err) => {
                let detail = format!(
                    "could not prepare repository {} to verify {}: {err:#}",
                    request.base_repository,
                    request.lockfiles.join(", ")
                );
                return if err
                    .downcast_ref::<boss_host_execution::cube::CubeCliError>()
                    .is_some_and(|cube_err| cube_err.retryable())
                {
                    LockfileVerification::Transient(detail)
                } else {
                    LockfileVerification::Rejected(detail)
                };
            }
        };

        let task_label = format!(
            "{}{} merge-intent-lockfile-verify",
            crate::conflict_ladder::LOCKFILE_VERIFY_TASK_LABEL_PREFIX,
            crate::ladder_lease_reap::engine_install_id()
        );
        let lease = match self.lease_workspace(&repo.repo_id, &task_label).await {
            Ok(lease) => lease,
            Err(err) => {
                return LockfileVerification::Transient(format!(
                    "could not lease workspace to verify {}: {err:#}",
                    request.lockfiles.join(", ")
                ));
            }
        };

        let guard = LockfileLeaseGuard::arm(self.cube_client.clone(), &lease);
        let outcome = match tokio::time::timeout(self.timeout, self.verify_in_lease(&lease, request)).await {
            Ok(outcome) => outcome,
            Err(_) => LockfileVerification::Transient(format!(
                "lockfile verification timed out after {}s for {}",
                self.timeout.as_secs(),
                request.lockfiles.join(", ")
            )),
        };
        guard.release().await;
        outcome
    }
}

#[async_trait]
impl boss_engine_merge_intent_review::MainSnapshotSource for CubeLockfileVerifier {
    async fn snapshot(
        &self,
        request: &boss_engine_merge_intent_review::SnapshotRequest<'_>,
    ) -> Result<String, boss_engine_merge_intent_review::SourceError> {
        use boss_engine_merge_intent_review::{SourceError, read_workspace_snapshot};
        let classify = |error: anyhow::Error| {
            let detail = format!("could not prepare main snapshot workspace: {error:#}");
            if error
                .downcast_ref::<boss_host_execution::cube::CubeCliError>()
                .is_some_and(|error| !error.retryable())
            {
                SourceError::Incomplete(detail)
            } else {
                SourceError::Fetch(detail)
            }
        };
        let repo = self
            .cube_client
            .ensure_repo(request.repository)
            .await
            .map_err(classify)?;
        // Reuse the registered, cancellation-safe verification lease lifecycle.
        let label = format!(
            "{}{} main-snapshot",
            crate::conflict_ladder::LOCKFILE_VERIFY_TASK_LABEL_PREFIX,
            crate::ladder_lease_reap::engine_install_id()
        );
        let lease = self.lease_workspace(&repo.repo_id, &label).await.map_err(classify)?;
        let guard = LockfileLeaseGuard::arm(self.cube_client.clone(), &lease);
        let result = tokio::time::timeout(self.timeout, async {
            self.position_at_repaired_head(&lease.workspace_path, request.pr_url, request.head)
                .await
                .map_err(classify)?;
            read_workspace_snapshot(&lease.workspace_path, request.base, request.head, request.paths).await
        })
        .await
        .unwrap_or_else(|_| Err(SourceError::Fetch("main snapshot workspace timed out".into())));
        guard.release().await;
        result
    }
}

impl CoreSweepHost {
    /// The production host: conflict remediation is handed to a bounded
    /// background queue that drives the escalation ladder.
    pub fn new(work_db: Arc<WorkDb>, publisher: Arc<dyn ExecutionPublisher>, cube_client: Arc<dyn CubeClient>) -> Self {
        let verifier_cube = cube_client.clone();
        let job = LadderRemediationJob::new(work_db.clone(), publisher.clone(), cube_client);
        let slot = job.host_adapter_slot();
        let flags_slot = job.feature_flags_slot();
        let mut host = Self::with_remediation(Some(ConflictRemediationQueue::new(Arc::new(job))));
        host.host_adapters = Some(slot);
        host.remediation_feature_flags = Some(flags_slot);
        host.merge.background_review = Some(BackgroundReviewRuntimeHandle::new(
            work_db,
            Arc::new(ReconcileOnReview(publisher)),
        ));
        let verifier = Arc::new(CubeLockfileVerifier::new(verifier_cube));
        host.merge.lockfile_verifier = Some(verifier.clone());
        host.merge.main_snapshot_source = Some(verifier);
        host.merge.rebuild_live_review(host.feature_flags.as_ref());
        host
    }

    /// Give conflict-workspace recovery the host adapters, so a remote host's
    /// refusal is probed on that host. No-op for hosts built without a job.
    pub fn set_host_adapter_provider(&self, provider: Arc<dyn boss_execution_contracts::HostAdapterProvider>) {
        if let Some(slot) = &self.host_adapters {
            let _ = slot.set(provider);
        }
    }

    /// A host with the given remediator — `None` runs the ladder inline when the
    /// sweep has a cube client (tests and pre-queue wiring), and a test can pass a
    /// queue over a job double to observe what the detection path hands it.
    pub fn with_remediation(remediation: Option<ConflictRemediationQueue>) -> Self {
        Self {
            remediation,
            host_adapters: None,
            remediation_feature_flags: None,
            design: CoreDocDetection,
            merge: MergeServices {
                executor: Arc::new(crate::merge_when_ready::CommandDirectMergeExecutor),
                review: Arc::new(boss_engine_merge_intent_review::LiveRepairReview::new()),
                delta_review: Arc::new(crate::merge_intent::LiveDeltaReviewDispatcher::new(
                    boss_engine_storage_values::pool_policy::DEFAULT_REVIEW_POOL_SIZE,
                )),
                live: None,
                lockfile_verifier: None,
                main_snapshot_source: None,
                repair_review_agent: None,
                custom_review: false,
                background_review: None,
                draft_github: Arc::new(CommandGhRunner),
            },
            feature_flags: None,
        }
    }

    /// Publish drafts through `github` instead of the `gh` command.
    pub fn with_draft_github(mut self, github: Arc<dyn GhRunner>) -> Self {
        self.merge.draft_github = github;
        self
    }

    /// Use `executor` for the merge continuation and for turning auto-merge
    /// off, so the poller and the merge handler share one executor.
    pub fn with_merge_executor(mut self, executor: Arc<dyn crate::merge_when_ready::DirectMergeExecutor>) -> Self {
        self.merge.executor = executor;
        self
    }

    /// Let live repair review answer through a short agent run while `agent`
    /// reports itself enabled.
    pub fn with_repair_review_agent(
        mut self,
        agent: Arc<dyn boss_engine_merge_intent_review::RepairReviewAgent>,
    ) -> Self {
        self.merge.repair_review_agent = Some(agent);
        self.merge.rebuild_live_review(self.feature_flags.as_ref());
        self
    }

    /// Supply a repair reviewer with the same pinned-head contract as production.
    pub fn with_merge_review(mut self, review: Arc<dyn boss_engine_merge_intent_review::RepairReview>) -> Self {
        self.merge.review = review;
        self.merge.live = None;
        self.merge.custom_review = true;
        self.merge.background_review = None;
        self
    }

    /// [`Self::with_merge_review`], keeping the background execution and kill
    /// switch a host from [`Self::new`] puts around the live reviewer.
    #[cfg(test)]
    pub(crate) fn with_background_merge_review(
        mut self,
        review: Arc<dyn boss_engine_merge_intent_review::RepairReview>,
    ) -> Self {
        self.merge.review = self.merge.in_background(review, self.feature_flags.as_ref());
        self.merge.live = None;
        self.merge.custom_review = true;
        self
    }

    /// Size of the review pool used when merge-intent settlement dispatches a
    /// delta AI review batch with the normal reviewer pair.
    pub fn with_review_pool_size(mut self, review_pool_size: usize) -> Self {
        self.merge.delta_review = Arc::new(crate::merge_intent::LiveDeltaReviewDispatcher::new(review_pool_size));
        self
    }

    /// Supply a delta AI review dispatcher for merge-intent settlement tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_delta_review_dispatcher(
        mut self,
        dispatcher: Arc<dyn crate::merge_intent::DeltaReviewDispatcher>,
    ) -> Self {
        self.merge.delta_review = dispatcher;
        self
    }

    /// Attach the workspace-backed lockfile verifier used by live repair
    /// review. Production [`Self::new`] already supplies [`CubeLockfileVerifier`];
    /// tests inject a recording double to observe flag dispatch.
    #[cfg(test)]
    pub(crate) fn with_lockfile_verifier(
        mut self,
        verifier: Arc<dyn boss_engine_merge_intent_review::LockfileVerifier>,
    ) -> Self {
        self.merge.lockfile_verifier = Some(verifier);
        self.merge.rebuild_live_review(self.feature_flags.as_ref());
        self
    }

    /// Read the conflict-deferral and merge-intent lockfile-verification flags
    /// from `feature_flags`, so runtime flag changes take effect on the next
    /// probe or assessment without restarting the engine.
    pub fn with_feature_flags(mut self, feature_flags: Arc<FeatureFlagsStore>) -> Self {
        self.merge.rebuild_live_review(Some(&feature_flags));
        if let Some(slot) = &self.remediation_feature_flags {
            let _ = slot.set(feature_flags.clone());
        }
        self.feature_flags = Some(feature_flags);
        self
    }
}

#[async_trait]
impl ConflictHandling for CoreSweepHost {
    async fn on_conflict_detected(
        &self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        response: ConflictResponse<'_>,
        pr_checker: &dyn PrStateChecker,
        candidate: &PendingMergeCheck,
        probe: &PrLifecycleProbe,
    ) -> bool {
        let carry_policy =
            crate::conflict_ladder::DraftCarryForwardPolicy::from_feature_flags(self.feature_flags.as_deref());
        let mode = match (response.ladder_enabled, self.remediation.as_ref(), response.cube_client) {
            (false, Some(queue), _) => ConflictRemediationMode::WorkerOnly(queue),
            (false, None, _) => ConflictRemediationMode::Disabled,
            (true, Some(queue), _) => ConflictRemediationMode::Deferred(queue),
            // No background remediator (tests, or a host built with
            // `with_remediation(None)`): run the ladder inline on the sweep task
            // when a cube client is supplied, rather than drop it.
            (true, None, Some(cube)) => ConflictRemediationMode::Inline { cube, carry_policy },
            (true, None, None) => ConflictRemediationMode::Disabled,
        };
        let deferral = self
            .feature_flags
            .as_deref()
            .map_or(ConflictDeferralArm::Off, |flags| flags.conflict_deferral_arm());
        let signal = ConflictSignal::Mergeability {
            remediation: mode,
            deferral,
        };
        conflict_watch::resolve_conflict(work_db, publisher, pr_checker, candidate, probe, signal)
            .await
            .changed()
    }

    async fn on_queue_conflict_eviction(
        &self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        pr_checker: &dyn PrStateChecker,
        candidate: &PendingMergeCheck,
        probe: &PrLifecycleProbe,
        colliding_pr: Option<u64>,
    ) -> QueueConflictHandoff {
        let signal = ConflictSignal::Verdict {
            source: ConflictSource::TrunkQueueEviction,
            colliding_pr,
        };
        conflict_watch::resolve_conflict(work_db, publisher, pr_checker, candidate, probe, signal)
            .await
            .into_handoff()
    }

    async fn on_conflict_resolved(
        &self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        cube_client: Option<&dyn CubeClient>,
        candidate: &PendingMergeCheck,
        cleared: ConflictCleared<'_>,
    ) -> bool {
        conflict_watch::on_resolved(
            work_db,
            publisher,
            cube_client,
            candidate,
            cleared.labels,
            cleared.raw_mergeable,
            cleared.raw_merge_state_status,
        )
        .await
    }

    async fn resume_waiting_merge(
        &self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        candidate: &PendingMergeCheck,
        probe: &PrLifecycleProbe,
    ) -> bool {
        // A conflict nothing has resolved yet comes before any merge retry.
        if conflict_watch::resume_owed_resolution(work_db, publisher, candidate, probe).await {
            return true;
        }
        crate::merge_when_ready::resume_waiting_merge(
            work_db,
            publisher,
            candidate,
            probe,
            self.merge.executor.as_ref(),
        )
        .await
    }

    async fn resume_merge_after_conflict(
        &self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        candidate: &PendingMergeCheck,
    ) {
        if self
            .feature_flags
            .as_deref()
            .is_none_or(|flags| flags.is_enabled(boss_feature_flags::MERGE_REPAIR_RETURN_TO_READY_FLAG))
        {
            match work_db.claim_merge_ending_comparison(&candidate.work_item_id) {
                Ok(Some((id, pr, note))) if !note.approved_head.is_empty() => {
                    match self
                        .merge
                        .review
                        .ending_comparison(&pr, &note.approved_head, &note.repaired_head)
                        .await
                    {
                        Ok(Some(comparison)) => {
                            if let Err(err) = work_db.record_merge_ending_comparison(&id, &comparison) {
                                tracing::warn!(?err, "could not store automatic-fix comparison");
                            }
                        }
                        Err(err) => tracing::warn!(?err, "could not recover automatic-fix comparison"),
                        _ => {}
                    }
                }
                Err(err) => tracing::warn!(?err, "could not read automatic-fix comparison"),
                _ => {}
            }
        }
        crate::merge_when_ready::resume_after_conflict(work_db, publisher, candidate, self.merge.executor.as_ref())
            .await;
        // The same clean probe is when a merge request that outlived its
        // attempt can be settled: requested again if it still stands, ended
        // with its reason if not. It runs second so a merge the line above
        // just re-requested is seen as the live submission it is.
        let keep_minor_review_fix = self
            .feature_flags
            .as_deref()
            .is_some_and(|flags| flags.is_enabled(boss_feature_flags::MERGE_INTENT_KEEP_MINOR_REVIEW_FIX_FLAG));
        let delta_ai_review = self
            .feature_flags
            .as_deref()
            .is_none_or(|flags| flags.is_enabled(boss_feature_flags::MERGE_INTENT_DELTA_AI_REVIEW_FLAG));
        if let Some(flags) = self.feature_flags.as_deref() {
            let _ = work_db.set_merge_intent_review_fix_settlement(
                flags.is_enabled(boss_feature_flags::MERGE_INTENT_REVIEW_FIX_SETTLEMENT_FLAG),
            );
        }
        let remediation_diff_review = self
            .feature_flags
            .as_deref()
            .is_none_or(|flags| flags.is_enabled(boss_feature_flags::MERGE_INTENT_REMEDIATION_DIFF_REVIEW_FLAG));
        crate::merge_intent::settle_after_clean_probe_with_remediation_review(
            work_db,
            publisher,
            candidate,
            self.merge.executor.as_ref(),
            self.merge.review.as_ref(),
            Some(self.merge.delta_review.as_ref()),
            crate::merge_intent::RemediationSettleOptions {
                settle: crate::merge_intent::SettleOptions {
                    auto_review_bounce: self
                        .feature_flags
                        .as_deref()
                        .is_none_or(|flags| flags.is_enabled(boss_feature_flags::MERGE_BOUNCE_AUTO_REVIEW_FLAG)),
                    repair_return_to_ready: self
                        .feature_flags
                        .as_deref()
                        .is_none_or(|flags| flags.is_enabled(boss_feature_flags::MERGE_REPAIR_RETURN_TO_READY_FLAG)),
                    keep_minor_review_fix,
                    delta_ai_review,
                    review_wakeup: self
                        .feature_flags
                        .as_deref()
                        .is_none_or(|flags| flags.is_enabled(boss_feature_flags::MERGE_FLOW_REVIEW_WAKEUP_FLAG)),
                },
                remediation_diff_review,
            },
        )
        .await;
    }

    async fn disarm_stopped_merge(
        &self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        candidate: &PendingMergeCheck,
    ) {
        crate::merge_when_ready::disarm_stopped_merge(work_db, publisher, candidate, self.merge.executor.as_ref())
            .await;
    }

    fn retire_moot_conflict_revisions(
        &self,
        work_db: &WorkDb,
        candidate: &PendingMergeCheck,
        labels: &[String],
    ) -> usize {
        // A definitive clean probe also ends a deferred conflict that went
        // away on its own. That is a fact about the PR, not upkeep, so it is
        // recorded whether or not the product has opted out of maintenance.
        usize::from(conflict_deferral::on_conflict_cleared(work_db, candidate))
            + conflict_watch::retire_moot_conflict_revisions(work_db, candidate, labels)
    }
}

#[async_trait]
impl DesignDetection for CoreSweepHost {
    async fn on_task_doc_pr_detected(&self, work_db: &WorkDb, task_id: &str, product_id: &str, pr_url: &str) {
        self.design
            .on_task_doc_pr_detected(work_db, task_id, product_id, pr_url)
            .await;
    }

    async fn on_task_doc_pr_merged(
        &self,
        work_db: &WorkDb,
        task_id: &str,
        product_id: &str,
        pr_url: &str,
        base_ref_name: Option<&str>,
    ) {
        self.design
            .on_task_doc_pr_merged(work_db, task_id, product_id, pr_url, base_ref_name)
            .await;
    }

    async fn on_design_pr_detected(
        &self,
        work_db: &WorkDb,
        task_id: &str,
        product_id: &str,
        project_id: &str,
        pr_url: &str,
    ) {
        self.design
            .on_design_pr_detected(work_db, task_id, product_id, project_id, pr_url)
            .await;
    }

    async fn on_design_pr_merged(
        &self,
        work_db: &WorkDb,
        task_id: &str,
        product_id: &str,
        project_id: &str,
        pr_url: &str,
        base_ref_name: Option<&str>,
    ) {
        self.design
            .on_design_pr_merged(work_db, task_id, product_id, project_id, pr_url, base_ref_name)
            .await;
    }
}

impl PopulationRequests for CoreSweepHost {
    fn enqueue_from_merge(&self, work_db: &WorkDb, request: PopulationRequest) {
        populator::enqueue_from_merge(
            work_db,
            populator::PopulateContext {
                project_id: request.project_id,
                product_id: request.product_id,
                design_task_id: request.design_task_id,
                pr_url: request.pr_url,
            },
        );
    }
}

#[async_trait]
impl boss_engine_merge_poller::SweepHost for CoreSweepHost {
    async fn reconcile_ci_continuations(
        &self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        probes: &HashMap<String, Result<PrLifecycleProbe, String>>,
        expected_urls: Option<&std::collections::HashSet<String>>,
    ) -> Vec<crate::work::CiContinuation> {
        let report = DraftPrPublisher::new(work_db, self.merge.draft_github.as_ref())
            .reconcile_ci_continuations_for(probes, expected_urls, boss_engine_utils::epoch_time::now_epoch_secs())
            .await;
        for (product_id, work_item_id) in report.changed_items {
            publisher
                .publish_work_item_changed(&product_id, &work_item_id, "pr_ci_continuation")
                .await;
        }
        report.review_due
    }

    async fn publish_ready_drafts(
        &self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        watches: &[DraftWatch],
        probes: &HashMap<String, Result<PrLifecycleProbe, String>>,
        expected_urls: Option<&std::collections::HashSet<String>>,
    ) {
        // Without declared outcomes nothing records delivery, so the pass
        // infers it from a run that stopped successfully.
        let declarations_required = self.feature_flags.as_deref().is_none_or(|flags| {
            let policy = flags.worker_terminal_policy();
            policy.run_done && policy.inference_recovery_only
        });
        let adopt_branch_gate = self
            .feature_flags
            .as_deref()
            .is_none_or(|flags| flags.is_enabled(boss_feature_flags::DRAFT_PR_ADOPTION_BRANCH_GATE_FLAG));
        let report = DraftPrPublisher::new(work_db, self.merge.draft_github.as_ref())
            .with_adopt_branch_gate(adopt_branch_gate)
            .publish_ready_for(
                watches,
                probes,
                expected_urls,
                declarations_required,
                boss_engine_utils::epoch_time::now_epoch_secs(),
            )
            .await;
        for (product_id, work_item_id) in report.changed_items {
            publisher
                .publish_work_item_changed(&product_id, &work_item_id, "pr_draft_publication")
                .await;
        }
        // Publication moves what GitHub reports about the PR; look again now
        // rather than on the next full sweep.
        for pr_url in report.published {
            publisher.request_pr_reconcile(&pr_url).await;
        }
    }

    fn post_merge_size_eligibility(&self, cycle_root_id: &str) -> bool {
        let key = boss_feature_flags::POST_MERGE_SIZE_ELIGIBILITY_EXPERIMENT;
        self.feature_flags
            .as_ref()
            .is_some_and(|flags| flags.is_experiment_treated(key, crate::work::experiment_bucket(cycle_root_id, key)))
    }

    fn emit_merge_intent_audit(&self, work_db: &WorkDb) {
        if self
            .feature_flags
            .as_deref()
            .is_none_or(|flags| flags.is_enabled(boss_feature_flags::MERGE_REPAIR_RETURN_TO_READY_FLAG))
            && let Err(err) = work_db.migrate_merge_repair_questions()
        {
            tracing::warn!(?err, "could not return merge repair questions to Ready");
        }
        if let Err(err) = work_db.emit_merge_intent_audit(crate::audit::record_merge_intent_event) {
            tracing::warn!(?err, "could not emit merge intent audit");
        }
    }
}

impl LoopPasses for CoreSweepHost {
    fn start_passes(&self) -> Box<dyn SweepPasses> {
        Box::new(CorePasses::default())
    }
}

/// The speculative conflict-prediction and stacked-PR structuring passes, each with
/// the throttle schedule it keeps across the loop's ticks.
#[derive(Default)]
struct CorePasses {
    speculative: SpeculativeCheckSchedule,
    stacking: StackingSchedule,
}

#[async_trait]
impl SweepPasses for CorePasses {
    async fn run_speculative_pass(
        &mut self,
        work_db: &WorkDb,
        cube_client: &dyn CubeClient,
        metrics: &Registry,
        candidates: &[PendingMergeCheck],
    ) {
        speculative_conflict::run_speculative_pass(work_db, cube_client, metrics, &mut self.speculative, candidates)
            .await;
    }

    fn stacking_pass_due(&self, now: Instant) -> bool {
        self.stacking.pass_due(now)
    }

    async fn run_stacking_pass(
        &mut self,
        work_db: &WorkDb,
        publisher: &dyn ExecutionPublisher,
        metrics: &Registry,
        candidates: &[PendingMergeCheck],
    ) {
        stacked_pr_structuring::run_stacking_pass(
            work_db,
            publisher,
            &GhPrChangedFiles,
            metrics,
            &mut self.stacking,
            candidates,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use anyhow::{Result, anyhow};
    use boss_engine_merge_intent_review::{LockfileVerification, LockfileVerifier, LockfileVerifyRequest};
    use boss_host_execution::types::{CubeRepoHandle, CubeWorkspaceLease};

    use super::*;

    struct RecordingLockfileCube {
        workspace_path: PathBuf,
        fail_first_lease: Mutex<bool>,
        fail_first_rev_goto: Mutex<bool>,
        ensured_repos: Mutex<Vec<String>>,
        leased_tasks: Mutex<Vec<String>>,
        positioned_revs: Mutex<Vec<String>>,
        goto_prs: Mutex<Vec<u64>>,
        released: Mutex<Vec<String>>,
        active_during_run: Mutex<bool>,
    }

    impl RecordingLockfileCube {
        fn lease_id(&self) -> String {
            format!("verify-lease-{}", self.workspace_path.display())
        }
    }

    crate::stub_cube_client! { RecordingLockfileCube {
        async fn ensure_repo(&self, origin: &str) -> Result<CubeRepoHandle> {
            self.ensured_repos.lock().unwrap().push(origin.to_owned());
            Ok(CubeRepoHandle {
                repo_id: "mono".to_owned(),
            })
        }
        async fn lease_workspace(
            &self,
            _repo_id: &str,
            task: &str,
            _prefer_workspace_id: Option<&str>,
            _allow_dirty: bool,
            _exclude_workspace_ids: &[&str],
        ) -> Result<CubeWorkspaceLease> {
            self.leased_tasks.lock().unwrap().push(task.to_owned());
            let mut fail_first = self.fail_first_lease.lock().unwrap();
            if *fail_first {
                *fail_first = false;
                return Err(anyhow!("transient lease contention"));
            }
            Ok(CubeWorkspaceLease {
                lease_id: self.lease_id(),
                workspace_id: "mono-agent-verify".to_owned(),
                workspace_path: self.workspace_path.clone(),
                dirty_verified: None,
            })
        }
        async fn goto_workspace(&self, _workspace_path: &Path, pr: u64) -> Result<()> {
            self.goto_prs.lock().unwrap().push(pr);
            Ok(())
        }
        async fn goto_workspace_revision(&self, _workspace_path: &Path, sha: &str) -> Result<()> {
            let mut fail_first = self.fail_first_rev_goto.lock().unwrap();
            if *fail_first {
                *fail_first = false;
                return Err(anyhow!("commit missing until PR pull ref imported"));
            }
            self.positioned_revs.lock().unwrap().push(sha.to_owned());
            Ok(())
        }
        async fn release_workspace(&self, lease_id: &str) -> Result<()> {
            self.released.lock().unwrap().push(lease_id.to_owned());
            Ok(())
        }
    } }

    #[tokio::test]
    async fn cube_lockfile_verifier_retries_lease_registers_for_reap_falls_back_for_forks_and_releases() {
        let dir = tempfile::tempdir().unwrap();
        let cube = Arc::new(RecordingLockfileCube {
            workspace_path: dir.path().to_path_buf(),
            fail_first_lease: Mutex::new(true),
            fail_first_rev_goto: Mutex::new(true),
            ensured_repos: Mutex::new(Vec::new()),
            leased_tasks: Mutex::new(Vec::new()),
            positioned_revs: Mutex::new(Vec::new()),
            goto_prs: Mutex::new(Vec::new()),
            released: Mutex::new(Vec::new()),
            active_during_run: Mutex::new(false),
        });
        let cube_for_runner = cube.clone();
        let verifier = CubeLockfileVerifier {
            cube_client: cube.clone(),
            workspace_runner: Arc::new(ImmediateLockfileRun(move |ws: &Path, base: &str, files: &[String]| {
                let tracked = crate::ladder_lease_registry::snapshot()
                    .iter()
                    .any(|(lease_id, _)| lease_id == &cube_for_runner.lease_id());
                *cube_for_runner.active_during_run.lock().unwrap() = tracked;
                assert_eq!(ws, dir.path());
                assert_eq!(base, "55eb8f643c");
                assert_eq!(files, &["MODULE.bazel.lock".to_owned()]);
                LockfileVerification::Verified
            })),
            timeout: LOCKFILE_VERIFY_TIMEOUT,
        };

        let outcome = verifier
            .verify(&LockfileVerifyRequest {
                pr_url: "https://github.com/spinyfin/mono/pull/3839".to_owned(),
                base_repository: "spinyfin/mono".to_owned(),
                merge_base: "55eb8f643c".to_owned(),
                repaired_head: "d73635507185c029f275b86269eadfc027b71da2".to_owned(),
                lockfiles: vec!["MODULE.bazel.lock".to_owned()],
            })
            .await;

        assert_eq!(outcome, LockfileVerification::Verified);
        assert!(*cube.active_during_run.lock().unwrap());
        assert_eq!(*cube.ensured_repos.lock().unwrap(), vec!["spinyfin/mono".to_owned()]);
        let leased_tasks = cube.leased_tasks.lock().unwrap().clone();
        assert_eq!(leased_tasks.len(), 2, "initial lease error should retry once");
        assert!(leased_tasks[0].starts_with(crate::conflict_ladder::LOCKFILE_VERIFY_TASK_LABEL_PREFIX));
        assert_eq!(*cube.goto_prs.lock().unwrap(), vec![3839]);
        assert_eq!(
            *cube.positioned_revs.lock().unwrap(),
            vec!["d73635507185c029f275b86269eadfc027b71da2".to_owned()]
        );
        assert_eq!(*cube.released.lock().unwrap(), vec![cube.lease_id()]);
        assert!(
            !crate::ladder_lease_registry::snapshot()
                .iter()
                .any(|(lease_id, _)| lease_id == &cube.lease_id())
        );
    }

    struct ImmediateLockfileRun<F>(F);

    #[tokio::test]
    async fn workspace_snapshot_releases_its_lease_after_permanent_object_failure() {
        use boss_engine_merge_intent_review::{MainSnapshotSource, SnapshotRequest, SourceError};
        let dir = tempfile::tempdir().unwrap();
        let cube = Arc::new(RecordingLockfileCube {
            workspace_path: dir.path().to_path_buf(),
            fail_first_lease: Mutex::new(false),
            fail_first_rev_goto: Mutex::new(false),
            ensured_repos: Mutex::new(Vec::new()),
            leased_tasks: Mutex::new(Vec::new()),
            positioned_revs: Mutex::new(Vec::new()),
            goto_prs: Mutex::new(Vec::new()),
            released: Mutex::new(Vec::new()),
            active_during_run: Mutex::new(false),
        });
        let source = CubeLockfileVerifier::new(cube.clone());
        let paths = std::collections::BTreeSet::from(["feature.rs"]);
        let result = source
            .snapshot(&SnapshotRequest {
                pr_url: "https://github.com/acme/widget/pull/1",
                repository: "acme/widget",
                base: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                head: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                paths: &paths,
            })
            .await;
        assert!(matches!(result, Err(SourceError::Incomplete(_))), "{result:?}");
        assert_eq!(*cube.released.lock().unwrap(), [cube.lease_id()]);
        assert!(
            !crate::ladder_lease_registry::snapshot()
                .iter()
                .any(|(id, _)| id == &cube.lease_id())
        );
    }

    #[tokio::test]
    async fn workspace_snapshot_treats_non_cube_cli_ensure_repo_and_lease_failures_as_transient() {
        use boss_engine_merge_intent_review::{MainSnapshotSource, SnapshotRequest, SourceError};

        struct FailingCube {
            fail_ensure_repo: bool,
        }
        crate::stub_cube_client! { FailingCube {
            async fn ensure_repo(&self, _origin: &str) -> Result<CubeRepoHandle> {
                if self.fail_ensure_repo {
                    return Err(anyhow!("command timed out waiting for cube repo ensure"));
                }
                Ok(CubeRepoHandle { repo_id: "mono".to_owned() })
            }
            async fn lease_workspace(
                &self,
                _repo_id: &str,
                _task: &str,
                _prefer_workspace_id: Option<&str>,
                _allow_dirty: bool,
                _exclude_workspace_ids: &[&str],
            ) -> Result<CubeWorkspaceLease> {
                Err(anyhow!("failed to decode cube lease JSON"))
            }
        } }

        let paths = std::collections::BTreeSet::from(["feature.rs"]);
        let request = SnapshotRequest {
            pr_url: "https://github.com/acme/widget/pull/1",
            repository: "acme/widget",
            base: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            head: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            paths: &paths,
        };

        let ensure_err = CubeLockfileVerifier::new(Arc::new(FailingCube { fail_ensure_repo: true }))
            .snapshot(&request)
            .await;
        assert!(matches!(ensure_err, Err(SourceError::Fetch(_))), "{ensure_err:?}");

        let lease_err = CubeLockfileVerifier::new(Arc::new(FailingCube {
            fail_ensure_repo: false,
        }))
        .snapshot(&request)
        .await;
        assert!(matches!(lease_err, Err(SourceError::Fetch(_))), "{lease_err:?}");
    }

    #[async_trait]
    impl<F> WorkspaceLockfileRun for ImmediateLockfileRun<F>
    where
        F: Fn(&Path, &str, &[String]) -> LockfileVerification + Send + Sync,
    {
        async fn run(&self, workspace_path: &Path, merge_base: &str, lockfiles: &[String]) -> LockfileVerification {
            (self.0)(workspace_path, merge_base, lockfiles)
        }
    }

    struct HangUntilCancelled {
        started: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl WorkspaceLockfileRun for HangUntilCancelled {
        async fn run(&self, _workspace_path: &Path, _merge_base: &str, _lockfiles: &[String]) -> LockfileVerification {
            self.started.notify_one();
            std::future::pending().await
        }
    }

    #[derive(Default)]
    struct RecordingLockfileVerifier {
        requests: Mutex<Vec<LockfileVerifyRequest>>,
    }

    #[async_trait]
    impl LockfileVerifier for RecordingLockfileVerifier {
        async fn verify(&self, request: &LockfileVerifyRequest) -> LockfileVerification {
            self.requests.lock().unwrap().push(request.clone());
            LockfileVerification::Verified
        }
    }

    struct FlagDispatchFetcher {
        metadata: boss_github::pr_files::PrComparisonMetadata,
        before: serde_json::Value,
        after: serde_json::Value,
    }

    #[async_trait]
    impl boss_engine_merge_intent_review::SourceFetcher for FlagDispatchFetcher {
        async fn metadata(
            &self,
            _: &str,
        ) -> Result<boss_github::pr_files::PrComparisonMetadata, boss_engine_merge_intent_review::SourceError> {
            Ok(self.metadata.clone())
        }

        async fn compare(
            &self,
            _: &str,
            _: &str,
            head: &str,
        ) -> Result<serde_json::Value, boss_engine_merge_intent_review::SourceError> {
            if head == "approved" {
                Ok(self.before.clone())
            } else {
                Ok(self.after.clone())
            }
        }
    }

    #[tokio::test]
    async fn cube_lockfile_verifier_cancels_mid_run_unregisters_and_releases_lease() {
        let dir = tempfile::tempdir().unwrap();
        let cube = Arc::new(RecordingLockfileCube {
            workspace_path: dir.path().to_path_buf(),
            fail_first_lease: Mutex::new(false),
            fail_first_rev_goto: Mutex::new(false),
            ensured_repos: Mutex::new(Vec::new()),
            leased_tasks: Mutex::new(Vec::new()),
            positioned_revs: Mutex::new(Vec::new()),
            goto_prs: Mutex::new(Vec::new()),
            released: Mutex::new(Vec::new()),
            active_during_run: Mutex::new(false),
        });
        // Notify from release_workspace: wrap cube to signal. RecordingLockfileCube
        // already records `released`; poll that list after abort.
        let started = Arc::new(tokio::sync::Notify::new());
        let verifier = CubeLockfileVerifier {
            cube_client: cube.clone(),
            workspace_runner: Arc::new(HangUntilCancelled {
                started: started.clone(),
            }),
            timeout: Duration::from_secs(30),
        };
        let request = LockfileVerifyRequest {
            pr_url: "https://github.com/spinyfin/mono/pull/3839".to_owned(),
            base_repository: "spinyfin/mono".to_owned(),
            merge_base: "55eb8f643c".to_owned(),
            repaired_head: "d73635507185c029f275b86269eadfc027b71da2".to_owned(),
            lockfiles: vec!["MODULE.bazel.lock".to_owned()],
        };
        let handle = tokio::spawn(async move { verifier.verify(&request).await });
        started.notified().await;
        assert!(
            crate::ladder_lease_registry::snapshot()
                .iter()
                .any(|(lease_id, _)| lease_id == &cube.lease_id())
        );
        handle.abort();
        let _ = handle.await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let released_ids = cube.released.lock().unwrap().clone();
            let still_registered = crate::ladder_lease_registry::snapshot()
                .iter()
                .any(|(lease_id, _)| lease_id == &cube.lease_id());
            if released_ids == [cube.lease_id()] && !still_registered {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("lease still registered={still_registered} released={released_ids:?}");
            }
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn host_flag_off_does_not_invoke_lockfile_verifier() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FeatureFlagsStore::new(dir.path().join("feature-flags.toml")));
        store.load().unwrap();
        store
            .set(boss_feature_flags::MERGE_INTENT_LOCKFILE_VERIFICATION_FLAG, false)
            .unwrap();
        let verifier = Arc::new(RecordingLockfileVerifier::default());
        let host = CoreSweepHost::with_remediation(None)
            .with_lockfile_verifier(verifier.clone())
            .with_feature_flags(store.clone());
        let live = host.merge.live.clone().expect("live review wired through the host");
        let patchless = serde_json::json!({
            "merge_base_commit": {"sha": "new-main"},
            "files": [{
                "filename": "MODULE.bazel.lock",
                "status": "modified",
                "additions": 5,
                "deletions": 5,
                "sha": "002e0ef7d0c614a5f9153cf811e696a554aa143d"
            }]
        });
        let fetcher = FlagDispatchFetcher {
            metadata: boss_github::pr_files::PrComparisonMetadata::builder()
                .number(3839)
                .title("Fix retry backoff")
                .base_repository("spinyfin/mono")
                .head_repository("spinyfin/mono")
                .head_ref_name("boss/exec_retry")
                .base_sha("pinned-main")
                .head_sha("repaired")
                .changed_files(1)
                .build(),
            before: patchless.clone(),
            after: patchless,
        };
        let decision = live
            .assess_with(
                &fetcher,
                "https://github.com/spinyfin/mono/pull/3839",
                "approved",
                "repaired",
            )
            .await
            .unwrap();
        assert!(
            matches!(decision, boss_engine_merge_intent_review::Decision::ComparisonUnavailable { ref detail, retryable: false } if detail.contains("no complete text patch for MODULE.bazel.lock")),
            "PR comparison failures must stay ComparisonUnavailable rather than CannotVerifyRebase, got {decision:?}"
        );
        store
            .set(boss_feature_flags::MERGE_WORKSPACE_SNAPSHOTS_FLAG, false)
            .unwrap();
        let decision = live
            .assess_with(
                &fetcher,
                "https://github.com/spinyfin/mono/pull/3839",
                "approved",
                "repaired",
            )
            .await
            .unwrap();
        assert!(
            matches!(decision, boss_engine_merge_intent_review::Decision::ComparisonUnavailable { ref detail, retryable: false } if detail.contains("no complete text patch for MODULE.bazel.lock")),
            "flag-off must keep the legacy block, got {decision:?}"
        );
        assert!(
            verifier.requests.lock().unwrap().is_empty(),
            "production flag dispatch must not invoke the verifier when the flag is off"
        );
    }

    #[test]
    fn post_merge_size_policy_uses_family_bucket_and_live_flags() {
        use boss_engine_merge_poller::SweepHost;
        let dir = tempfile::tempdir().unwrap();
        let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
        flags.load().unwrap();
        let host = CoreSweepHost::with_remediation(None).with_feature_flags(flags.clone());
        let key = boss_feature_flags::POST_MERGE_SIZE_ELIGIBILITY_EXPERIMENT;
        for family in ["family-alpha", "family-beta", "family-gamma", "family-delta"] {
            assert!(!host.post_merge_size_eligibility(family));
        }
        flags.set(key, true).unwrap();
        for index in 0..100 {
            let family = format!("family-{index}");
            assert_eq!(
                host.post_merge_size_eligibility(&family),
                crate::work::experiment_bucket(&family, key) < 50
            );
        }
        flags.set("post_merge_size_eligibility_ab_split", false).unwrap();
        assert!(host.post_merge_size_eligibility("family-alpha"));
        flags.set(boss_feature_flags::TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert!(!host.post_merge_size_eligibility("family-alpha"));
    }

    #[test]
    fn feature_flag_is_registered_on_by_default_and_toggles_at_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let store = FeatureFlagsStore::new(dir.path().join("feature-flags.toml"));
        store.load().unwrap();
        assert!(store.is_enabled(boss_feature_flags::MERGE_INTENT_LOCKFILE_VERIFICATION_FLAG));
        store
            .set(boss_feature_flags::MERGE_INTENT_LOCKFILE_VERIFICATION_FLAG, false)
            .unwrap();
        assert!(!store.is_enabled(boss_feature_flags::MERGE_INTENT_LOCKFILE_VERIFICATION_FLAG));
        store
            .unset(boss_feature_flags::MERGE_INTENT_LOCKFILE_VERIFICATION_FLAG)
            .unwrap();
        assert!(store.is_enabled(boss_feature_flags::MERGE_INTENT_LOCKFILE_VERIFICATION_FLAG));
    }

    struct HangsThenAnswers(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl boss_engine_merge_intent_review::RepairReview for HangsThenAnswers {
        async fn assess(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<boss_engine_merge_intent_review::Decision, boss_engine_merge_intent_review::TransientFailure>
        {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                std::future::pending::<()>().await;
            }
            Ok(boss_engine_merge_intent_review::Decision::Equivalent("answered".into()))
        }
    }

    #[tokio::test]
    async fn background_merge_review_switch_is_read_after_the_host_is_built() {
        use boss_engine_merge_intent_review::{AssessmentKind, Decision, ReviewRunState};

        let dir = tempfile::tempdir().unwrap();
        let cube = Arc::new(RecordingLockfileCube {
            workspace_path: dir.path().to_path_buf(),
            fail_first_lease: Mutex::new(false),
            fail_first_rev_goto: Mutex::new(false),
            ensured_repos: Mutex::new(Vec::new()),
            leased_tasks: Mutex::new(Vec::new()),
            positioned_revs: Mutex::new(Vec::new()),
            goto_prs: Mutex::new(Vec::new()),
            released: Mutex::new(Vec::new()),
            active_during_run: Mutex::new(false),
        });
        let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
        flags.load().unwrap();
        let db = Arc::new(WorkDb::open(PathBuf::from(":memory:")).unwrap());
        let host = CoreSweepHost::new(db, Arc::new(boss_execution_contracts::NoopExecutionPublisher), cube)
            .with_feature_flags(flags.clone())
            .with_background_merge_review(Arc::new(HangsThenAnswers(Default::default())));
        let review = &host.merge.review;
        let state = || review.review_state("pr", "approved", "repaired", AssessmentKind::Repair);
        let assess = || review.assess("pr", "approved", "repaired");

        assert_eq!(assess().await.unwrap(), Decision::ReviewPending);
        // Let the background execution reach the reviewer and hang there.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(state(), ReviewRunState::Pending);

        flags
            .set(boss_feature_flags::MERGE_INTENT_BACKGROUND_REVIEW_FLAG, false)
            .unwrap();
        assert_eq!(state(), ReviewRunState::Idle);
        assert_eq!(assess().await.unwrap(), Decision::Equivalent("answered".into()));

        flags
            .set(boss_feature_flags::MERGE_INTENT_BACKGROUND_REVIEW_FLAG, true)
            .unwrap();
        assert_eq!(state(), ReviewRunState::Pending);
    }
}
