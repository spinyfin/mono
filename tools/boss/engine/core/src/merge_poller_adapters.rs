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

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use boss_engine_merge_poller::{
    ConflictCleared, ConflictHandling, ConflictResponse, LoopPasses, PopulationRequest, PopulationRequests,
    QueueConflictHandoff, SweepPasses,
};
use boss_execution_contracts::{CubeClient, ExecutionPublisher};
use boss_feature_flags::{ConflictDeferralArm, FeatureFlagsStore};
use boss_observation_contracts::{DesignDetection, PrLifecycleProbe};

use crate::completion_adapters::CoreDocDetection;
use crate::conflict_deferral;
use crate::conflict_remediation::{ConflictRemediationQueue, LadderRemediationJob};
use crate::conflict_watch::{self, ConflictRemediationMode};
use crate::metrics::Registry;
use crate::populator;
use crate::speculative_conflict::{self, SpeculativeCheckSchedule};
use crate::stacked_pr_structuring::{self, GhPrChangedFiles, StackingSchedule};
use crate::work::{PendingMergeCheck, PrStateChecker, WorkDb};

/// The sweep host a production merge-poller loop runs against.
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
    design: CoreDocDetection,
    merge: MergeServices,
    /// Where the just-in-time conflict-resolution flags are read on every
    /// detection. `None` (tests, and any host built without flags) resolves
    /// every conflict on detection.
    feature_flags: Option<Arc<FeatureFlagsStore>>,
}

struct MergeServices {
    executor: Arc<dyn crate::merge_when_ready::DirectMergeExecutor>,
    review: Arc<dyn boss_engine_merge_intent_review::RepairReview>,
    lockfile_verifier: Option<Arc<dyn boss_engine_merge_intent_review::LockfileVerifier>>,
    custom_review: bool,
}

impl MergeServices {
    fn rebuild_live_review(&mut self, feature_flags: Option<&Arc<FeatureFlagsStore>>) {
        if self.custom_review {
            return;
        }
        let mut live = boss_engine_merge_intent_review::LiveRepairReview::new();
        if let Some(flags) = feature_flags.cloned() {
            live = live.with_lockfile_verification_enabled(move || {
                flags.is_enabled(boss_feature_flags::MERGE_INTENT_LOCKFILE_VERIFICATION_FLAG)
            });
        }
        if let Some(verifier) = self.lockfile_verifier.clone() {
            live = live.with_lockfile_verifier(verifier);
        }
        self.review = Arc::new(live);
    }
}

#[cfg(test)]
type WorkspaceLockfileRunner = Arc<
    dyn Fn(&std::path::Path, &str, &[String]) -> boss_engine_merge_intent_review::LockfileVerification + Send + Sync,
>;

struct CubeLockfileVerifier {
    cube_client: Arc<dyn CubeClient>,
    #[cfg(test)]
    workspace_runner: Option<WorkspaceLockfileRunner>,
}

impl CubeLockfileVerifier {
    fn new(cube_client: Arc<dyn CubeClient>) -> Self {
        Self {
            cube_client,
            #[cfg(test)]
            workspace_runner: None,
        }
    }

    async fn lease_workspace(
        &self,
        repo_id: &str,
        task_label: &str,
    ) -> anyhow::Result<boss_host_execution::types::CubeWorkspaceLease> {
        match self
            .cube_client
            .lease_workspace(repo_id, task_label, None, false, &[])
            .await
        {
            Ok(lease) => Ok(lease),
            Err(first_err) => self
                .cube_client
                .lease_workspace(repo_id, task_label, None, false, &[])
                .await
                .map_err(|second_err| second_err.context(format!("first lease attempt also failed: {first_err:#}"))),
        }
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
            crate::conflict_ladder::RUNG1_TASK_LABEL_PREFIX,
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

        crate::ladder_lease_registry::register(&lease);
        let outcome = match self
            .position_at_repaired_head(&lease.workspace_path, &request.pr_url, &request.repaired_head)
            .await
        {
            Ok(()) => {
                #[cfg(test)]
                if let Some(runner) = &self.workspace_runner {
                    runner(&lease.workspace_path, &request.merge_base, &request.lockfiles)
                } else {
                    boss_engine_merge_intent_review::verify_lockfiles_at_merge_base(
                        &lease.workspace_path,
                        &request.merge_base,
                        &request.lockfiles,
                    )
                    .await
                }
                #[cfg(not(test))]
                {
                    boss_engine_merge_intent_review::verify_lockfiles_at_merge_base(
                        &lease.workspace_path,
                        &request.merge_base,
                        &request.lockfiles,
                    )
                    .await
                }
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
        };

        if let Err(err) = self.cube_client.release_workspace(&lease.lease_id).await {
            tracing::debug!(
                lease_id = %lease.lease_id,
                ?err,
                "merge_poller_adapters: releasing lockfile-verification workspace failed (likely already released)",
            );
        }
        crate::ladder_lease_registry::unregister(&lease.lease_id);
        outcome
    }
}

impl CoreSweepHost {
    /// The production host: conflict remediation is handed to a bounded
    /// background queue that drives the escalation ladder.
    pub fn new(work_db: Arc<WorkDb>, publisher: Arc<dyn ExecutionPublisher>, cube_client: Arc<dyn CubeClient>) -> Self {
        let verifier_cube = cube_client.clone();
        let job = LadderRemediationJob::new(work_db, publisher, cube_client);
        let slot = job.host_adapter_slot();
        let mut host = Self::with_remediation(Some(ConflictRemediationQueue::new(Arc::new(job))));
        host.host_adapters = Some(slot);
        host.merge.lockfile_verifier = Some(Arc::new(CubeLockfileVerifier::new(verifier_cube)));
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
            design: CoreDocDetection,
            merge: MergeServices {
                executor: Arc::new(crate::merge_when_ready::CommandDirectMergeExecutor),
                review: Arc::new(boss_engine_merge_intent_review::LiveRepairReview::new()),
                lockfile_verifier: None,
                custom_review: false,
            },
            feature_flags: None,
        }
    }

    /// Use `executor` for the merge continuation and for turning auto-merge
    /// off, so the poller and the merge handler share one executor.
    pub fn with_merge_executor(mut self, executor: Arc<dyn crate::merge_when_ready::DirectMergeExecutor>) -> Self {
        self.merge.executor = executor;
        self
    }

    /// Supply a repair reviewer with the same pinned-head contract as production.
    pub fn with_merge_review(mut self, review: Arc<dyn boss_engine_merge_intent_review::RepairReview>) -> Self {
        self.merge.review = review;
        self.merge.custom_review = true;
        self
    }

    /// Read the conflict-deferral and merge-intent lockfile-verification flags
    /// from `feature_flags`, so runtime flag changes take effect on the next
    /// probe or assessment without restarting the engine.
    pub fn with_feature_flags(mut self, feature_flags: Arc<FeatureFlagsStore>) -> Self {
        self.merge.rebuild_live_review(Some(&feature_flags));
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
        let mode = match (response.ladder_enabled, self.remediation.as_ref(), response.cube_client) {
            (false, Some(queue), _) => ConflictRemediationMode::WorkerOnly(queue),
            (false, None, _) => ConflictRemediationMode::Disabled,
            (true, Some(queue), _) => ConflictRemediationMode::Deferred(queue),
            // No background remediator (tests, or a host built with
            // `with_remediation(None)`): run the ladder inline on the sweep task
            // when a cube client is supplied, rather than drop it.
            (true, None, Some(cube)) => ConflictRemediationMode::Inline(cube),
            (true, None, None) => ConflictRemediationMode::Disabled,
        };
        let deferral = self.feature_flags.as_deref().map_or(ConflictDeferralArm::Off, |flags| {
            conflict_deferral::arm_for(flags, candidate)
        });
        conflict_watch::on_conflict_detected_with(work_db, publisher, mode, pr_checker, candidate, probe, deferral)
            .await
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
        conflict_watch::on_queue_conflict_eviction(work_db, publisher, pr_checker, candidate, probe, colliding_pr).await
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
        crate::merge_when_ready::resume_after_conflict(work_db, publisher, candidate, self.merge.executor.as_ref())
            .await;
        // The same clean probe is when a merge request that outlived its
        // attempt can be settled: requested again if it still stands, ended
        // with its reason if not. It runs second so a merge the line above
        // just re-requested is seen as the live submission it is.
        crate::merge_intent::settle_after_clean_probe(
            work_db,
            publisher,
            candidate,
            self.merge.executor.as_ref(),
            self.merge.review.as_ref(),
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

impl boss_engine_merge_poller::SweepHost for CoreSweepHost {
    fn emit_merge_intent_audit(&self, work_db: &WorkDb) {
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
                lease_id: "lock-verify-lease-1".to_owned(),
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
            workspace_runner: Some(Arc::new(move |ws, base, files| {
                let tracked = crate::ladder_lease_registry::snapshot()
                    .iter()
                    .any(|(lease_id, _)| lease_id == "lock-verify-lease-1");
                *cube_for_runner.active_during_run.lock().unwrap() = tracked;
                assert_eq!(ws, dir.path());
                assert_eq!(base, "55eb8f643c");
                assert_eq!(files, &["MODULE.bazel.lock".to_owned()]);
                LockfileVerification::Verified
            })),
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
        assert!(leased_tasks[0].starts_with(crate::conflict_ladder::RUNG1_TASK_LABEL_PREFIX));
        assert_eq!(*cube.goto_prs.lock().unwrap(), vec![3839]);
        assert_eq!(
            *cube.positioned_revs.lock().unwrap(),
            vec!["d73635507185c029f275b86269eadfc027b71da2".to_owned()]
        );
        assert_eq!(*cube.released.lock().unwrap(), vec!["lock-verify-lease-1".to_owned()]);
        assert!(
            !crate::ladder_lease_registry::snapshot()
                .iter()
                .any(|(lease_id, _)| lease_id == "lock-verify-lease-1")
        );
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
}
