//! The completion-handler harness.

/// `TestHarness`, `auto_advancing_clock` and `harness_feature_flags`.
///
/// Requires in scope: every stub the other recipes expand, `MergeableInFlightProbe`,
/// `RecordingPublisher`, `Arc`, `WorkDb`, `PrDetector`, `ProbeQueuer`,
/// `WorkerCompletionHandler`, `CompletionCollaborators`, `FakePrStateChecker`,
/// `PrOpenState`, `MIN_RENUDGE_INTERVAL` and a `noop_collaborators()` function;
/// the expanding crate depends on `boss_feature_flags`.
#[macro_export]
macro_rules! completion_test_harness {
    () => {
        /// The standard completion-handler test harness: a
        /// [`WorkerCompletionHandler`] wired to the four recording stubs, bundled
        /// with the stub `Arc`s so post-run assertions can still reach them
        /// (`cube.release_calls`, `publisher.publish_calls`, `pane.calls`,
        /// `probes.snapshot()`).
        ///
        /// The PR detector varies across tests (`StubPrDetector::ok(None)`,
        /// `detector.clone()`, bespoke detectors, …), so it is a parameter rather
        /// than baked in. Tests that need extra wiring keep chaining the existing
        /// `.with_*()` builders on the returned `handler`.
        pub struct TestHarness {
            pub handler: WorkerCompletionHandler,
            pub cube: Arc<StubCubeClient>,
            pub publisher: Arc<RecordingPublisher>,
            pub pane: Arc<RecordingPaneReleaser>,
            pub probes: Arc<RecordingProbeQueuer>,
        }

        impl TestHarness {
            /// Build the harness with a default (`Reaped`) pane releaser.
            pub fn new(db: Arc<WorkDb>, detector: Arc<dyn PrDetector>) -> Self {
                Self::with_pane(db, detector, Arc::new(RecordingPaneReleaser::default()))
            }

            /// Same as [`TestHarness::new`] but with a caller-supplied pane
            /// releaser — for the few tests that wire a
            /// `PaneReleaseOutcome::NoLiveWorker` pane to exercise the
            /// lease-release gate.
            pub fn with_pane(db: Arc<WorkDb>, detector: Arc<dyn PrDetector>, pane: Arc<RecordingPaneReleaser>) -> Self {
                let probes = Arc::new(RecordingProbeQueuer::default());
                Self::build(db, detector, pane, probes.clone(), probes)
            }

            /// Same as [`TestHarness::new`] but nudging through a caller-supplied
            /// queuer — for tests that drive the real probe machinery end to end.
            /// The harness's own `probes` recorder then sees nothing.
            pub fn with_probe_queuer(
                db: Arc<WorkDb>,
                detector: Arc<dyn PrDetector>,
                queuer: Arc<dyn ProbeQueuer>,
            ) -> Self {
                Self::build(
                    db,
                    detector,
                    Arc::new(RecordingPaneReleaser::default()),
                    queuer,
                    Arc::new(RecordingProbeQueuer::default()),
                )
            }

            fn build(
                db: Arc<WorkDb>,
                detector: Arc<dyn PrDetector>,
                pane: Arc<RecordingPaneReleaser>,
                queuer: Arc<dyn ProbeQueuer>,
                probes: Arc<RecordingProbeQueuer>,
            ) -> Self {
                let cube = Arc::new(StubCubeClient::default());
                let publisher = Arc::new(RecordingPublisher::default());
                let handler = WorkerCompletionHandler::new(
                    db,
                    detector,
                    cube.clone(),
                    publisher.clone(),
                    pane.clone(),
                    queuer,
                    noop_collaborators(),
                )
                // Historical inference scenarios exercise the rollback contract explicitly.
                // Normal protocol tests replace this store with production defaults.
                .with_feature_flags(Arc::new(harness_feature_flags(std::path::PathBuf::new())))
                // PR-completion terminalization records a fresh head. Keep the shared
                // harness hermetic; tests that exercise branch-specific behaviour
                // replace this with their own verifier.
                .with_branch_verifier(StubBranchVerifier::ok("boss/test"))
                .with_pr_state_checker(Arc::new(FakePrStateChecker::always(PrOpenState::Open)))
                .with_workspace_diff_verifier(StubWorkspaceDiffVerifier::empty())
                // Revisions complete only on affirmative GitHub mergeability, so
                // the default probe reports a clean, CI-in-flight PR. Conflict,
                // UNKNOWN, and probe-failure tests inject their own probe.
                .with_merge_probe(Arc::new(MergeableInFlightProbe))
                // Auto-advancing by default: most tests drive several `on_stop`
                // calls back-to-back to exercise the circuit breaker's *count*,
                // not its timing, and a synchronous test loop would otherwise
                // spuriously hit the debounce guard on the second call (see
                // `auto_advancing_clock` doc). Tests that specifically exercise
                // debounce timing override with their own clock via
                // `.with_now_fn`.
                .with_now_fn(auto_advancing_clock());
                Self {
                    handler,
                    cube,
                    publisher,
                    pane,
                    probes,
                }
            }
        }

        /// Auto-advancing fake clock for the auto-nudge debounce guard
        /// ((`MIN_RENUDGE_INTERVAL`)). Each call to the
        /// returned closure yields a timestamp comfortably past the previous
        /// one, so a test that calls `on_stop` several times in a tight loop —
        /// the standard way this suite exercises the circuit breaker's *count*
        /// — never trips the debounce guard by accident: in production,
        /// consecutive Stops for one execution are seconds to minutes apart (a
        /// real worker turn); a synchronous test loop is not. Tests that
        /// specifically exercise debounce timing (nudge fires, then an
        /// immediate re-Stop must be suppressed) wire in their own clock via
        /// `with_now_fn` instead of this default.
        pub fn auto_advancing_clock() -> Arc<dyn Fn() -> std::time::Instant + Send + Sync> {
            let next = std::sync::Mutex::new(std::time::Instant::now());
            Arc::new(move || {
                let mut guard = next.lock().expect("auto_advancing_clock mutex poisoned");
                let now = *guard;
                *guard = now + MIN_RENUDGE_INTERVAL + std::time::Duration::from_secs(1);
                now
            })
        }

        /// Feature-flag store matching [`TestHarness`]: production defaults except the
        /// worker-terminal protocol seams, which stay off so historical inference
        /// remains the default. Tests that need the live protocol replace this store.
        pub fn harness_feature_flags(path: std::path::PathBuf) -> ::boss_feature_flags::FeatureFlagsStore {
            ::boss_feature_flags::FeatureFlagsStore::with_registries(
                path,
                ::boss_feature_flags::REGISTRY
                    .iter()
                    .cloned()
                    .map(|mut spec| {
                        if matches!(
                            spec.name,
                            "worker_terminal_protocol"
                                | "worker_proposals"
                                | "run_done_proposals_seam"
                                | "pr_created_proposals_seam"
                        ) {
                            spec.default_enabled = false;
                        }
                        spec
                    })
                    .collect(),
                ::boss_feature_flags::EXPERIMENT_REGISTRY.clone(),
            )
        }
    };
}
