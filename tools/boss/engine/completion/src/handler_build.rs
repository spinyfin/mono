//! Split out of `completion.rs`. Inherent methods on
//! [`WorkerCompletionHandler`]. Structural move only — no behavioural
//! change; see [`super`] for the handler struct, shared types, traits,
//! and free helpers this module reaches via `use super::*`.

use super::*;

impl WorkerCompletionHandler {
    pub fn new(
        work_db: Arc<WorkDb>,
        pr_detector: Arc<dyn PrDetector>,
        cube_client: Arc<dyn CubeClient>,
        publisher: Arc<dyn ExecutionPublisher>,
        pane_releaser: Arc<dyn WorkerPaneReleaser>,
        probe_queuer: Arc<dyn ProbeQueuer>,
        collaborators: CompletionCollaborators,
    ) -> Self {
        // Build a local registry for tests that never call `with_metrics`.
        // Pre-register the PR-capture handles so `.inc()` never panics on
        // "counter not registered" in a test context.
        let local_metrics = Arc::new(Registry::new());
        register_metrics(&local_metrics);
        crate::answer_agent_observability::register_metrics(&local_metrics);
        let wait_registry = Arc::new(crate::wait_registry::WaitRegistry::with_work_db(Arc::clone(&work_db)));
        Self {
            stop_locks: Default::default(),
            pending_no_op_completions: Default::default(),
            pr_base_refusal_next_check: Default::default(),
            work_db,
            pr_detector,
            workspace_diff_verifier: Arc::new(CommandWorkspaceDiffVerifier),
            cube_client,
            publisher,
            pane_releaser,
            probe_queuer,
            dispatch_events: Arc::new(NoopDispatchEventSink),
            staged_pr_urls: Arc::new(crate::pr_url_capture::StagedPrUrlCache::new()),
            verified_signal_reports: std::sync::Mutex::new(std::collections::HashSet::new()),
            live_worker_states: None,
            recovery_liveness: Arc::new(crate::recovery::UnknownRecoveryLiveness),
            staged_pr_mid_turn_defer_secs: DEFAULT_STAGED_PR_MID_TURN_DEFER_SECS,
            staged_revision_pushes: Arc::new(crate::pr_url_capture::StagedRevisionPushCache::new()),
            staged_proposal_channel_errors: Arc::new(crate::proposal_channel_error::ProposalChannelErrorTracker::new()),
            staged_unobserved_commands: Arc::new(crate::codex_unobserved_command::UnobservedCommandTracker::new()),
            feature_flags: Arc::new(crate::feature_flags::FeatureFlagsStore::new(std::path::PathBuf::new())),
            branch_verifier: Arc::new(CommandBranchVerifier::new()),
            merge_queue_timeline: None,
            queue_ci_job_verifier: None,
            queue_ci_github: Arc::new(boss_github::gh_runner::CommandGhRunner),
            branch_verifier_overridden: false,
            metrics: local_metrics,
            review_guide_waits: Default::default(),
            single_call_guides: Default::default(),
            merge_probe: Arc::new(NoopMergeProbe),
            pr_poll_state_writer: Arc::new(NoopPrPollStateWriter),
            conflict_unknown_backoff: conflict_stop_gate::DEFAULT_UNKNOWN_RETRY_BACKOFF,
            nudge_breaker: Arc::new(NudgeBreaker::new()),
            max_unproductive_nudges: DEFAULT_MAX_UNPRODUCTIVE_NUDGES,
            build_wait_tracker: Arc::new(BuildWaitTracker::new()),
            build_wait_horizon_secs: DEFAULT_BUILD_WAIT_HORIZON_SECS,
            background_activity_probe: Arc::new(crate::background_children::NoopBackgroundActivityProbe),
            background_children_tracker: Arc::new(BackgroundNudgeTracker::new(Arc::new(BuildWaitTracker::new()))),
            owed_nudge_deliveries: Default::default(),
            background_children_horizon_secs: crate::background_children::DEFAULT_BACKGROUND_CHILDREN_HORIZON_SECS,
            run_done_silence_tracker: Arc::new(BuildWaitTracker::new()),
            worker_signal_hold_limit_secs: crate::signal_hold::DEFAULT_WORKER_SIGNAL_HOLD_LIMIT_SECS,
            stuck_asks: Default::default(),
            hold_registry: Arc::new(crate::hold_registry::HoldRegistry::new()),
            wait_registry,
            teardown_registry: Arc::new(crate::teardown_registry::TeardownRegistry::new()),
            max_review_cycles: boss_engine_storage_values::pool_policy::DEFAULT_MAX_REVIEW_CYCLES,
            min_review_changed_lines: boss_engine_storage_values::pool_policy::DEFAULT_MIN_REVIEW_CHANGED_LINES,
            enable_revision_triggered_reviews: false,
            pr_state_checker: Arc::new(crate::work::GhPrStateChecker),
            structured_output_dir: crate::structured_output::default_dir(),
            host_adapter_provider: Arc::new(std::sync::RwLock::new(None)),
            execution_cubes: Arc::new(std::sync::RwLock::new(None)),
            now_fn: Arc::new(std::time::Instant::now),
            review_batch_enqueuer: Arc::new(GhReviewBatchEnqueuer),
            review_pool_size: boss_execution_contracts::DEFAULT_REVIEW_POOL_SIZE,
            source_packet_collector: crate::review_guide_capture::github_source_packet_collector(),
            collaborators,
        }
    }

    /// Replace the engine-host collaborators the handler was built with.
    /// Fixtures that exercise design-doc scanning, attention extraction or
    /// review-guide validation against the engine's real implementations use
    /// this; the crate's own fixtures start from [`CompletionCollaborators::noop`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_collaborators(mut self, collaborators: CompletionCollaborators) -> Self {
        self.collaborators = collaborators;
        self
    }

    /// Replace the publisher the handler announces transitions through.
    /// Fixtures use this to observe state at the instant of publication.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_publisher(mut self, publisher: Arc<dyn ExecutionPublisher>) -> Self {
        self.publisher = publisher;
        self
    }

    /// Share the engine's structured dispatch-event sink with completion and
    /// merge-cancellation paths. Tests keep the no-op default unless they
    /// need to assert the terminal timeline.
    pub fn with_dispatch_events(mut self, sink: Arc<dyn DispatchEventSink>) -> Self {
        self.dispatch_events = sink;
        self
    }

    /// Record the merge poller's intentional cancellation of a revision
    /// execution after its parent PR merged. This is emitted only after the
    /// durable cancellation succeeds.
    pub(crate) async fn record_parent_pr_merge_cancellation(
        &self,
        execution: &crate::work::WorkExecution,
        prior_status: ExecutionStatus,
        chain_root_id: &str,
    ) {
        if let Ok(crate::work::WorkItem::Task(task) | crate::work::WorkItem::Chore(task)) =
            self.work_db.get_work_item(chain_root_id)
            && let Some(pr_url) = task.pr_url.as_deref()
        {
            super::pr_transition::fill_ci_repair_bandaid_for_execution(
                &self.work_db,
                self.branch_verifier.as_ref(),
                execution,
                pr_url,
            )
            .await;
        }
        self.dispatch_events
            .emit(
                DispatchEvent::new(Stage::ExecutionCancelled, DispatchOutcome::Ok, &execution.id)
                    .with_work_item(&execution.work_item_id)
                    .with_details(serde_json::json!({
                        "reason": "parent_pr_merged",
                        "prior_status": prior_status.as_str(),
                        "chain_root_id": chain_root_id,
                    })),
            )
            .await;
    }

    /// Point structured-output reads at `dir` instead of the process-wide
    /// [`crate::structured_output::default_dir`]. Tests use this to seed the
    /// per-execution artifact in a tempdir; production leaves the default.
    pub fn with_structured_output_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.structured_output_dir = dir;
        self
    }

    /// Install the same provider the coordinator uses so every completion
    /// route can collect remote artifacts immediately before reading them.
    pub fn set_host_adapter_provider(&self, provider: Arc<dyn boss_execution_contracts::HostAdapterProvider>) {
        *self
            .host_adapter_provider
            .write()
            .expect("host adapter provider lock poisoned") = Some(Arc::clone(&provider));
        let cubes: Arc<dyn boss_execution_contracts::ExecutionCubes> =
            Arc::new(crate::remote_host::HostRoutedCubes::new(
                Arc::clone(&self.work_db),
                provider,
                Arc::clone(&self.cube_client),
            ));
        *self.execution_cubes.write().expect("execution cubes lock poisoned") = Some(cubes);
    }

    /// Wire an externally-owned [`StagedRevisionPushCache`] into this handler.
    /// Called by `app.rs` so the PostToolUse dispatcher and on_stop_inner share
    /// the same cache instance.
    pub fn with_staged_revision_pushes(mut self, cache: Arc<crate::pr_url_capture::StagedRevisionPushCache>) -> Self {
        self.staged_revision_pushes = cache;
        self
    }

    /// Wire an externally-owned [`crate::proposal_channel_error::ProposalChannelErrorTracker`]
    /// into this handler. Called by `app.rs` so the PostToolUse dispatcher
    /// and `on_stop`'s proposal-channel-error pass share the same instance.
    pub fn with_staged_proposal_channel_errors(
        mut self,
        tracker: Arc<crate::proposal_channel_error::ProposalChannelErrorTracker>,
    ) -> Self {
        self.staged_proposal_channel_errors = tracker;
        self
    }

    /// Wire an externally-owned [`crate::codex_unobserved_command::UnobservedCommandTracker`]
    /// into this handler. Called by `app.rs` so the worker-event dispatcher
    /// and `on_stop`'s unobserved-command pass share the same instance.
    pub fn with_staged_unobserved_commands(
        mut self,
        tracker: Arc<crate::codex_unobserved_command::UnobservedCommandTracker>,
    ) -> Self {
        self.staged_unobserved_commands = tracker;
        self
    }

    /// Wire an externally-owned [`NudgeBreaker`] into this handler.
    /// `app.rs` does not need to call this — each handler owns its own
    /// breaker. Tests use it to share / inspect breaker state.
    pub fn with_nudge_breaker(mut self, breaker: Arc<NudgeBreaker>) -> Self {
        self.nudge_breaker = breaker;
        self
    }

    /// Override the consecutive-unproductive-nudge cap. Tests set this
    /// low to trip the breaker deterministically; production uses the
    /// default.
    pub fn with_max_unproductive_nudges(mut self, max: u32) -> Self {
        self.max_unproductive_nudges = max;
        self
    }

    /// Wire an externally-owned [`BuildWaitTracker`] into this handler.
    /// Tests use it to share / inspect tracker state.
    pub fn with_build_wait_tracker(mut self, tracker: Arc<BuildWaitTracker>) -> Self {
        self.build_wait_tracker = tracker;
        self
    }

    /// Override the build-wait suppression horizon. Tests set this low (or
    /// to `0`) to exercise the post-expiry fallback to the normal
    /// nudge/park flow deterministically; production uses the default.
    pub fn with_build_wait_horizon_secs(mut self, horizon_secs: i64) -> Self {
        self.build_wait_horizon_secs = horizon_secs;
        self
    }

    /// Wire a [`crate::background_children::BackgroundActivityProbe`] into
    /// this handler. `app.rs` wires in
    /// [`crate::background_children::RegistryBackgroundActivityProbe`], which
    /// reports a count from fresh native-task evidence (driving nudge
    /// suppression, the run-done hold, and recovery authority), and reports
    /// indeterminate without fresh evidence or when
    /// `native_background_worker_activity` is off. Tests inject a fixed-count
    /// stub instead, to exercise the suppression path deterministically
    /// without a real process tree.
    pub fn with_background_activity_probe(
        mut self,
        probe: Arc<dyn crate::background_children::BackgroundActivityProbe>,
    ) -> Self {
        self.background_activity_probe = probe;
        self
    }

    /// Override the background-children suppression horizon. Tests set this
    /// low (or to `0`) to exercise the post-expiry fallback to the normal
    /// nudge/park flow deterministically; production uses the default.
    pub fn with_background_children_horizon_secs(mut self, horizon_secs: i64) -> Self {
        self.background_children_horizon_secs = horizon_secs;
        self
    }

    /// Override how long a quiet run is held for an unresolved worker signal.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_worker_signal_hold_limit_secs(mut self, limit_secs: i64) -> Self {
        self.worker_signal_hold_limit_secs = limit_secs;
        self
    }

    /// Wire an externally-owned run-done silence tracker into this
    /// handler. Tests use it to drive [`crate::run_done_backstop::decide`]
    /// deterministically — seed it with a past `first_seen_epoch` to reach
    /// the ask without waiting out a real horizon.
    pub fn with_run_done_silence_tracker(mut self, tracker: Arc<BuildWaitTracker>) -> Self {
        self.run_done_silence_tracker = tracker;
        self
    }

    /// Wire an externally-owned [`crate::hold_registry::HoldRegistry`] into
    /// this handler. `app.rs` shares one instance between this handler,
    /// the RPC handlers that set/clear holds, and
    /// `stale_worker_sweep::run_one_pass`.
    pub fn with_hold_registry(mut self, registry: Arc<crate::hold_registry::HoldRegistry>) -> Self {
        self.hold_registry = registry;
        self
    }

    /// Wire an externally-owned [`crate::wait_registry::WaitRegistry`] into
    /// this handler. `app.rs` shares one instance with the SubmitProposal
    /// RPC so a wait granted on the verb is visible at the next Stop.
    pub fn with_wait_registry(mut self, registry: Arc<crate::wait_registry::WaitRegistry>) -> Self {
        self.wait_registry = registry;
        self
    }

    /// Wire an externally-owned
    /// [`crate::teardown_registry::TeardownRegistry`] into this handler.
    /// `app.rs` shares ONE instance between this handler (which marks a
    /// teardown in flight) and `terminal_work_sweep::run_one_pass`
    /// (which must respect the mark). A handler left on the default
    /// private registry still functions — it just protects nothing,
    /// because no sweep is reading its marks.
    pub fn with_teardown_registry(mut self, registry: Arc<crate::teardown_registry::TeardownRegistry>) -> Self {
        self.teardown_registry = registry;
        self
    }

    /// Override the automated-reviewer cycle cap.
    /// Production wires in `WorkConfig.max_review_cycles` via `app.rs`;
    /// tests that need to exercise the cycle-bound path set it low.
    pub fn with_max_review_cycles(mut self, max: usize) -> Self {
        self.max_review_cycles = max;
        self
    }

    /// Turn revision-triggered reviewer passes on (2026-07-01 experiment).
    /// Production wires in `WorkConfig.enable_revision_triggered_reviews`
    /// (default `true`) via `app.rs`; tests that exercise the new behaviour
    /// opt in explicitly since the bare handler defaults to `false`.
    pub fn with_enable_revision_triggered_reviews(mut self, enabled: bool) -> Self {
        self.enable_revision_triggered_reviews = enabled;
        self
    }

    /// Override the trivial-diff skip threshold.
    /// Production wires in `WorkConfig.min_review_changed_lines` via `app.rs`;
    /// tests that exercise the trivial-diff path set it to a small value.
    pub fn with_min_review_changed_lines(mut self, min: u64) -> Self {
        self.min_review_changed_lines = min;
        self
    }

    /// Override the PR state checker used by `finalize_pr_review_pass` when
    /// creating a revision. Tests inject
    /// `FakePrStateChecker::always(Open)` to avoid live `gh` calls.
    pub fn with_pr_state_checker(mut self, checker: Arc<dyn crate::work::PrStateChecker>) -> Self {
        self.pr_state_checker = checker;
        self
    }

    /// Wire the engine-global metrics registry into this handler. `app.rs`
    /// calls this once after `init_all` has registered the PR-capture
    /// counter handles. Tests that omit this call use a pre-seeded local
    /// registry (created in `new`) so counter increments never panic.
    pub fn with_metrics(mut self, metrics: Arc<Registry>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Wire an externally-owned [`StagedPrUrlCache`] into this
    /// handler so the events-socket dispatcher and the on-Stop
    /// resolver share the same map. `app.rs` calls this once after
    /// construction; tests that want to exercise the staged-URL
    /// path can call it with their own cache. Tests that don't
    /// invoke it get the default empty cache from `new` and follow
    /// the legacy detector path — preserving the pre-change
    /// behaviour without a signature break.
    pub fn with_staged_pr_urls(mut self, cache: Arc<crate::pr_url_capture::StagedPrUrlCache>) -> Self {
        self.staged_pr_urls = cache;
        self
    }

    /// Share the app's live worker registry for mid-turn reap detection.
    pub fn with_live_worker_states(mut self, states: Arc<crate::live_worker_state::LiveWorkerStateRegistry>) -> Self {
        self.live_worker_states = Some(states);
        self
    }

    /// Wire the host's restart-robust liveness probe. `Unknown` is a safe
    /// answer: recovery must never turn it into proof of death.
    pub fn with_recovery_liveness(mut self, liveness: Arc<dyn crate::recovery::RecoveryLivenessProbe>) -> Self {
        self.recovery_liveness = liveness;
        self
    }

    /// Override the staged-PR mid-turn deferral horizon for deterministic
    /// tests. Production uses [`DEFAULT_STAGED_PR_MID_TURN_DEFER_SECS`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_staged_pr_mid_turn_defer_secs(mut self, horizon_secs: i64) -> Self {
        self.staged_pr_mid_turn_defer_secs = horizon_secs;
        self
    }

    /// Override the working-copy diff verifier. Tests use this to exercise
    /// the no-op completion gate without spawning `jj`.
    pub fn with_workspace_diff_verifier(mut self, verifier: Arc<dyn WorkspaceDiffVerifier>) -> Self {
        self.workspace_diff_verifier = verifier;
        self
    }

    /// Wire an externally-owned [`BranchVerifier`] into this handler
    /// for Layer-2 staged-URL branch validation. Replaces the default
    /// [`CommandBranchVerifier`], including any merge-queue timeline
    /// already applied to it. `app.rs` does not need to call this — the
    /// default `CommandBranchVerifier` is correct for production. Tests
    /// that exercise the staged-URL path must call this with a stub to
    /// avoid live `gh pr view` calls. A custom verifier that still needs
    /// queue-dequeue evidence must attach the timeline itself;
    /// [`Self::with_merge_queue_timeline`] will not overwrite this
    /// injection.
    pub fn with_branch_verifier(mut self, verifier: Arc<dyn BranchVerifier>) -> Self {
        self.branch_verifier = verifier;
        self.branch_verifier_overridden = true;
        self
    }

    /// Wire an externally-owned [`FeatureFlagsStore`] into this
    /// handler so engine-wide flag toggles are observed by the
    /// completion path. `app.rs` calls this once at startup with the
    /// store loaded from `~/Library/Application Support/Boss/feature-flags.toml`.
    /// Tests that don't invoke it get the default store (every flag
    /// at its registry default), preserving the pre-change behaviour.
    pub fn with_feature_flags(mut self, flags: Arc<crate::feature_flags::FeatureFlagsStore>) -> Self {
        self.feature_flags = flags;
        self
    }

    /// Override the pre-merge review-batch enqueuer. Tests inject a stub
    /// that skips `gh pr view` so admission deferral can be driven through
    /// [`Self::finalize_pr_transition`] hermetically.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_review_batch_enqueuer(mut self, enqueuer: Arc<dyn ReviewBatchEnqueuer>) -> Self {
        self.review_batch_enqueuer = enqueuer;
        self
    }

    /// Whether the rung-1 engine-direct mechanical rebase is enabled on the
    /// conflict-watch path. Read by the merge poller's conflict sweep to
    /// decide whether to hand `on_conflict_detected` a live `CubeClient` for
    /// the escalation ladder. Enabled by default; setting the flag to false disables it.
    pub fn mechanical_rebase_enabled(&self) -> bool {
        self.feature_flags.is_enabled("conflict_ladder_mechanical_rebase")
    }

    /// Queue the rollout-gated immutable source capture after a lifecycle
    /// seam has already verified and bound a PR to this execution. The
    /// reconciler resolves revision executions to the owning root series.
    /// Returns the spawned capture task, if one was spawned, so a caller
    /// that needs to know the outcome (tests) can await it deterministically
    /// instead of guessing how long collection takes.
    pub(crate) fn reconcile_review_guide_source_for_execution(
        &self,
        execution_id: &str,
        pr_url: &str,
        trigger: crate::work::PrSourceCaptureTrigger,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let waiting_root = self.work_db.review_guide_source_root_for_execution(execution_id);
        if waiting_root.is_ok_and(|root| self.guide_waits_for_ci(&root)) {
            return None;
        }
        let capture = crate::review_guide_capture::reconcile_review_guide_source_for_execution_with_collector(
            self.work_db.clone(),
            self.feature_flags.clone(),
            execution_id,
            pr_url,
            trigger,
            None,
            self.source_packet_collector.clone(),
        )?;
        let db = self.work_db.clone();
        let publisher = self.publisher.clone();
        let execution_id = execution_id.to_owned();
        let single_call = self.single_call_context();
        Some(boss_task_scope::spawn(async move {
            if let Err(error) = capture.await {
                tracing::warn!(?error, "review-guide capture task failed");
            }
            // A treated family's capture may have started a single-call guide.
            single_call.run_pending();
            if let Ok(root) = db.review_guide_source_root_for_execution(&execution_id) {
                crate::execution_publisher::notify_review_guide_changed(
                    &db,
                    &publisher,
                    &root,
                    "review_guide_revision_update",
                )
                .await;
            }
        }))
    }

    /// A PR waiting on CI is not ready for a review guide.
    fn guide_waits_for_ci(&self, root_task_id: &str) -> bool {
        self.work_db
            .ci_continuation_blocks_review(root_task_id)
            .unwrap_or(false)
    }

    /// Queue a source capture from the merge poller's successful, already
    /// current probe without issuing a second endpoint observation.
    pub(crate) fn reconcile_review_guide_source_from_probe(
        &self,
        root_task_id: &str,
        pr_url: &str,
        observed: boss_pr_review_sources::PinnedComparison,
        observation_sequence: i64,
    ) {
        if self.guide_waits_for_ci(root_task_id) {
            return;
        }
        let capture = crate::review_guide_capture::reconcile_review_guide_source_with_collector(
            self.work_db.clone(),
            self.feature_flags.clone(),
            crate::review_guide_capture::SourceCaptureRequest::builder()
                .root_task_id(root_task_id)
                .pr_url(pr_url)
                .trigger(crate::work::PrSourceCaptureTrigger::Poller)
                .observed(observed)
                .observation_sequence(observation_sequence)
                .build(),
            self.source_packet_collector.clone(),
        );
        // The poller visits every open PR on every pass, which makes this the
        // sweep that also re-runs single-call guides an engine restart
        // interrupted; a capture that stores a new comparison may start one.
        let single_call = self.single_call_context();
        single_call.run_pending();
        if let Some(capture) = capture {
            boss_task_scope::spawn(async move {
                let _ = capture.await;
                single_call.run_pending();
            });
        }
    }

    /// The merge poller has seen `pr_url` open at `head_sha` with green
    /// required checks and nothing in flight on it: the moment the PR's guide
    /// is generated (see
    /// [`crate::review_guide_capture::enqueue_review_guide_when_ready`]).
    pub(crate) fn review_guide_ready_from_probe(&self, root_task_id: &str, pr_url: &str, head_sha: &str) {
        if self.guide_waits_for_ci(root_task_id) {
            return;
        }
        let admitted = crate::review_guide_capture::enqueue_review_guide_when_ready(
            &self.work_db,
            &self.feature_flags,
            root_task_id,
            pr_url,
            head_sha,
        );
        if !admitted {
            return;
        }
        // A treated family's ready guide may be a single call.
        self.run_pending_single_call_guides();
        let db = self.work_db.clone();
        let publisher = self.publisher.clone();
        let root_task_id = root_task_id.to_owned();
        boss_task_scope::spawn(async move {
            crate::execution_publisher::notify_review_guide_changed(
                &db,
                &publisher,
                &root_task_id,
                "review_guide_ready_queued",
            )
            .await;
        });
    }

    pub(crate) fn review_guide_conflicting_ready_enabled(&self) -> bool {
        self.feature_flags
            .is_enabled(boss_feature_flags::REVIEW_GUIDE_CONFLICTING_READY_FLAG)
    }

    /// The pieces a single-call guide run needs, owned so spawned tasks can
    /// outlive the caller.
    pub(crate) fn single_call_context(&self) -> crate::review_guide_single_call::SingleCallContext {
        crate::review_guide_single_call::SingleCallContext::builder()
            .work_db(self.work_db.clone())
            .publisher(self.publisher.clone())
            .waits(self.review_guide_waits.clone())
            .metrics(self.metrics.clone())
            .guides(self.single_call_guides.clone())
            .feature_flags(self.feature_flags.clone())
            .build()
    }

    /// Start a task for every started-but-unfinished single-call guide attempt
    /// (the `review_guide_single_call` experiment) that this process has not
    /// already claimed. Idempotent and cheap when there are none. Returns the
    /// spawned tasks so a test can await them.
    pub fn run_pending_single_call_guides(&self) -> Vec<tokio::task::JoinHandle<()>> {
        self.single_call_context().run_pending()
    }

    /// Replace the model the single-call guide runner sends its call to. Tests
    /// use this to run the runner without a network.
    pub fn with_review_guide_model(mut self, model: Arc<dyn crate::review_guide_single_call::GuideModel>) -> Self {
        self.single_call_guides.model = model;
        self
    }

    pub async fn capture_review_guide_source_manually(&self, root_task_id: &str, pr_url: &str) -> Result<()> {
        crate::review_guide_capture::capture_review_guide_source_manually(
            &self.work_db,
            root_task_id,
            pr_url,
            &self.source_packet_collector,
        )
        .await
    }

    /// Inject a source-packet collector. Tests use this to spy on capture
    /// without calling GitHub; production keeps the default GitHub collector.
    pub fn with_source_packet_collector(
        mut self,
        collector: crate::review_guide_capture::SourcePacketCollector,
    ) -> Self {
        self.source_packet_collector = collector;
        self
    }

    /// Configured review-pool size used as weighted-admission capacity.
    pub fn review_pool_size(&self) -> usize {
        self.review_pool_size
    }

    /// Wire the live `BOSS_REVIEW_POOL_SIZE` / `WorkConfig.review_pool_size`
    /// into admission accounting.
    pub fn with_review_pool_size(mut self, size: usize) -> Self {
        self.review_pool_size = size.min(boss_execution_contracts::MAX_REVIEW_POOL_SIZE);
        self
    }

    /// Whether the speculative conflict-prediction sweep is enabled (Layer 4).
    /// Read by the merge poller's periodic loop to decide whether to
    /// run `speculative_conflict::run_speculative_pass` alongside
    /// the normal full sweep. Default OFF (see the flag registry).
    pub fn speculative_conflict_prediction_enabled(&self) -> bool {
        self.feature_flags.is_enabled("speculative_conflict_prediction")
    }

    /// Whether the stacked-PR auto-structuring sweep is enabled (Layer 4).
    /// Read by the merge poller's periodic loop to decide whether to
    /// run `stacked_pr_structuring::run_stacking_pass` alongside the
    /// normal full sweep. Default OFF (see the flag registry).
    pub fn stacked_pr_auto_structuring_enabled(&self) -> bool {
        self.feature_flags.is_enabled("stacked_pr_auto_structuring")
    }

    /// Wire the shared [`MergeProbe`] for the on-transition CI pre-fetch.
    /// `app.rs` passes the same [`CommandMergeProbe`] used by the merge
    /// poller so both paths share probe logic. Tests that do not need the
    /// CI-fetch path can omit this call and rely on the default
    /// [`NoopMergeProbe`].
    pub fn with_merge_probe(mut self, probe: Arc<dyn MergeProbe>) -> Self {
        self.merge_probe = probe;
        self
    }

    /// Store the merge-queue timeline used by the default
    /// [`CommandBranchVerifier`]. Applied whenever that default is in
    /// use; does not replace a verifier installed via
    /// [`Self::with_branch_verifier`].
    pub fn with_merge_queue_timeline(mut self, timeline: Arc<dyn MergeQueueTimeline>) -> Self {
        self.merge_queue_timeline = Some(timeline);
        self.apply_merge_queue_timeline_to_default_verifier();
        self
    }

    /// Inject the CI provider lookup used to check queue-CI evidence in a
    /// completion report the engine files for a run at its submission limit.
    pub fn with_queue_ci_job_verifier(
        mut self,
        verifier: Arc<dyn boss_work_db::queue_ci_success::QueueCiJobVerifier>,
    ) -> Self {
        self.queue_ci_job_verifier = Some(verifier);
        self
    }

    /// Inject the GitHub reads used by queue-CI verification, so a test can
    /// move from a transient provider failure to a successful lookup.
    pub fn with_queue_ci_github(mut self, github: Arc<dyn boss_github::gh_runner::GhRunner>) -> Self {
        self.queue_ci_github = github;
        self
    }

    fn apply_merge_queue_timeline_to_default_verifier(&mut self) {
        if self.branch_verifier_overridden {
            return;
        }
        let mut verifier = CommandBranchVerifier::new();
        if let Some(timeline) = self.merge_queue_timeline.clone() {
            verifier = verifier.with_queue_timeline(timeline);
        }
        self.branch_verifier = Arc::new(verifier);
    }

    /// Configure the writer for completion's on-transition CI pre-fetch.
    pub fn with_pr_poll_state_writer(mut self, writer: Arc<dyn PrPollStateWriter>) -> Self {
        self.pr_poll_state_writer = writer;
        self
    }

    /// Review-batch enqueuer used by the merge poller's deferred-admission
    /// sweep. Production is [`GhReviewBatchEnqueuer`].
    pub fn review_batch_enqueuer(&self) -> &dyn ReviewBatchEnqueuer {
        self.review_batch_enqueuer.as_ref()
    }

    /// Admission-time `delta_rereview` decision for an automatic pre-merge
    /// review of `work_item_id`.
    pub fn delta_rereview_decision(
        &self,
        work_db: &WorkDb,
        work_item_id: &str,
    ) -> boss_observation_contracts::DeltaRereviewDecision {
        crate::delta_rereview_decision(work_db, work_item_id)
    }

    /// Whether an automatic pre-merge review for `work_item_id` should use the
    /// single-reviewer Light-tier delta re-review path.
    pub fn should_use_delta_rereview(&self, work_db: &WorkDb, work_item_id: &str) -> bool {
        self.delta_rereview_decision(work_db, work_item_id)
            .single_reviewer_light
    }

    /// Whether the `single_review_pass` treatment leaves `head` of
    /// `work_item_id`'s PR family without an automated review: an unreviewed
    /// review fix, or a rebase of one.
    pub async fn single_review_pass_exempts_admission(
        &self,
        work_db: &WorkDb,
        work_item_id: &str,
        pr_url: &str,
        head: &str,
    ) -> bool {
        let root = work_db.review_cycle_root_id(work_item_id);
        crate::single_review_pass::exempts_admission(
            work_db,
            &self.feature_flags,
            self.branch_verifier.as_ref(),
            &root,
            pr_url,
            head,
        )
        .await
    }

    /// Shrink the conflict stop gate's `mergeable=UNKNOWN` re-probe
    /// backoff. Tests pass [`std::time::Duration::ZERO`] so exercising the
    /// indeterminate path costs no wall clock; production keeps the
    /// default.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_conflict_unknown_backoff(mut self, backoff: std::time::Duration) -> Self {
        self.conflict_unknown_backoff = backoff;
        self
    }

    /// Override the clock the auto-nudge debounce guard
    /// ([`crate::nudge_breaker::MIN_RENUDGE_INTERVAL`]) reads. See the
    /// `now_fn` field doc. `app.rs` does not need to call this — the
    /// default real wall clock is correct for production.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_now_fn(mut self, now_fn: Arc<dyn Fn() -> std::time::Instant + Send + Sync>) -> Self {
        self.now_fn = now_fn;
        self
    }
}

#[async_trait]
impl CompletionRequests for WorkerCompletionHandler {
    fn pending_background_nudge_execution_ids(&self) -> Vec<String> {
        WorkerCompletionHandler::pending_background_nudge_execution_ids(self)
    }

    async fn recheck_background_nudge(&self, execution_id: &str) -> Option<StopOutcome> {
        WorkerCompletionHandler::recheck_background_nudge(self, execution_id).await
    }

    fn review_pool_size(&self) -> usize {
        WorkerCompletionHandler::review_pool_size(self)
    }

    async fn force_release(&self, execution_id: &str) {
        let _ = WorkerCompletionHandler::force_release(self, execution_id).await;
    }

    async fn record_parent_pr_merge_cancellation(
        &self,
        execution: &boss_protocol::WorkExecution,
        prior_status: ExecutionStatus,
        chain_root_id: &str,
    ) {
        WorkerCompletionHandler::record_parent_pr_merge_cancellation(self, execution, prior_status, chain_root_id)
            .await;
    }

    async fn force_stop_execution(&self, execution_id: &str) {
        WorkerCompletionHandler::force_stop_execution(self, execution_id).await;
    }

    async fn recheck_for_pr(&self, execution_id: &str) -> StopOutcome {
        WorkerCompletionHandler::recheck_for_pr(self, execution_id).await
    }

    async fn recheck_for_pr_late(&self, candidate: &crate::work::LatePrCandidate) -> StopOutcome {
        WorkerCompletionHandler::recheck_for_pr_late(self, candidate).await
    }

    fn reconcile_review_guide_source_from_probe(
        &self,
        root_task_id: &str,
        pr_url: &str,
        base_sha: &str,
        head_sha: &str,
        observation_sequence: i64,
    ) {
        WorkerCompletionHandler::reconcile_review_guide_source_from_probe(
            self,
            root_task_id,
            pr_url,
            boss_pr_review_sources::PinnedComparison {
                base_sha: base_sha.into(),
                head_sha: head_sha.into(),
            },
            observation_sequence,
        );
    }

    fn review_guide_ready_from_probe(&self, root_task_id: &str, pr_url: &str, head_sha: &str) {
        WorkerCompletionHandler::review_guide_ready_from_probe(self, root_task_id, pr_url, head_sha);
    }

    fn review_guide_conflicting_ready_enabled(&self) -> bool {
        WorkerCompletionHandler::review_guide_conflicting_ready_enabled(self)
    }

    async fn reconcile_observed_head_review(
        &self,
        root: &str,
        pr_url: &str,
        head: &str,
        observed_generation: Option<i64>,
    ) {
        WorkerCompletionHandler::reconcile_observed_head_review(self, root, pr_url, head, observed_generation).await;
    }

    async fn release_ci_continuation(&self, row: &crate::work::CiContinuation) {
        WorkerCompletionHandler::release_ci_continuation(self, row).await;
    }

    fn speculative_conflict_prediction_enabled(&self) -> bool {
        WorkerCompletionHandler::speculative_conflict_prediction_enabled(self)
    }

    fn stacked_pr_auto_structuring_enabled(&self) -> bool {
        WorkerCompletionHandler::stacked_pr_auto_structuring_enabled(self)
    }

    fn mechanical_rebase_enabled(&self) -> bool {
        WorkerCompletionHandler::mechanical_rebase_enabled(self)
    }

    fn review_batch_enqueuer(&self) -> &dyn ReviewBatchEnqueuer {
        WorkerCompletionHandler::review_batch_enqueuer(self)
    }

    fn delta_rereview_decision(
        &self,
        work_db: &WorkDb,
        work_item_id: &str,
    ) -> boss_observation_contracts::DeltaRereviewDecision {
        WorkerCompletionHandler::delta_rereview_decision(self, work_db, work_item_id)
    }

    async fn single_review_pass_exempts_admission(
        &self,
        work_db: &WorkDb,
        work_item_id: &str,
        pr_url: &str,
        head: &str,
    ) -> bool {
        WorkerCompletionHandler::single_review_pass_exempts_admission(self, work_db, work_item_id, pr_url, head).await
    }

    fn should_use_delta_rereview(&self, work_db: &WorkDb, work_item_id: &str) -> bool {
        WorkerCompletionHandler::should_use_delta_rereview(self, work_db, work_item_id)
    }
}
