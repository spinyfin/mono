use super::*;

/// [`poll_tier_for_probe`] classification (doc §9 item 3): CI in
/// flight, a merge-queued PR, and an unresolved/conflicting
/// mergeability all count as "actively changing" (`Hot`); a clean,
/// mergeable, non-queued PR is steady-state (`Cold`); a terminal
/// (merged/closed) PR yields `None` so it is dropped from the adaptive
/// schedule instead of re-probed.
#[test]
fn poll_tier_classifies_open_pr_signals() {
    let base = |state: PrLifecycleState, in_merge_queue: bool| {
        PrLifecycleProbe::builder()
            .url("https://github.com/foo/bar/pull/1")
            .state(state)
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .in_merge_queue(in_merge_queue)
            .build()
    };

    assert_eq!(
        poll_tier_for_probe(&base(PrLifecycleState::Open(OpenPrStatus::clean()), false)),
        Some(PollTier::Cold)
    );
    assert_eq!(
        poll_tier_for_probe(&base(PrLifecycleState::Open(OpenPrStatus::clean()), true)),
        Some(PollTier::Hot),
        "merge-queued PRs must poll fast",
    );
    assert_eq!(
        poll_tier_for_probe(&base(
            PrLifecycleState::Open(OpenPrStatus {
                mergeability: OpenPrMergeability::Clean,
                ci: OpenPrCiStatus::InFlight,
            }),
            false
        )),
        Some(PollTier::Hot),
        "in-flight CI must poll fast",
    );
    assert_eq!(
        poll_tier_for_probe(&base(PrLifecycleState::Open(OpenPrStatus::conflict_only()), false)),
        Some(PollTier::Hot),
        "conflicting mergeability must poll fast",
    );
    assert_eq!(
        poll_tier_for_probe(&base(
            PrLifecycleState::Open(OpenPrStatus::unknown_mergeability()),
            false
        )),
        Some(PollTier::Hot),
        "unresolved mergeability must poll fast",
    );
    assert_eq!(
        poll_tier_for_probe(&base(PrLifecycleState::Merged, false)),
        None,
        "merged PRs are terminal — drop them from the adaptive schedule",
    );
    assert_eq!(
        poll_tier_for_probe(&base(PrLifecycleState::ClosedUnmerged, false)),
        None,
        "closed PRs are terminal — drop them from the adaptive schedule",
    );
}

/// [`PrPollSchedule`]: a sweep's observations must not clobber a due time
/// already set by a real probe outcome, `drain_due_within` must return
/// exactly (and only) the entries due by the given instant, and
/// rescheduling with `None` must stop tracking a PR entirely.
///
/// A 600 s sweep interval here so both tiers still poll faster than the
/// sweep and hold slots — the tier-vs-sweep predicate has its own tests in
/// `adaptive_tests.rs`.
#[test]
fn pr_poll_schedule_observe_drain_and_reschedule() {
    let mut schedule = PrPollSchedule::default();
    let now = Instant::now();
    let sweep = Duration::from_secs(600);

    // A real probe already scheduled pr1 as Cold (long interval).
    schedule.reschedule("pr1", Some(PollTier::Cold), now, sweep);
    // A sweep observing both must not override that — pr1 stays
    // Cold-scheduled, far in the future — while pr2 (never seen) gets a
    // fresh Hot slot.
    schedule.apply_sweep_observations(
        &[
            ("pr1".to_owned(), Some(PollTier::Cold)),
            ("pr2".to_owned(), Some(PollTier::Hot)),
        ],
        now,
        sweep,
    );

    // Only pr2's Hot (40 s) slot should be due at now + 45s; pr1's Cold
    // (180 s) slot is not.
    let due = schedule.drain_due_within(now + Duration::from_secs(45), Duration::ZERO);
    assert_eq!(due, vec!["pr2".to_owned()]);

    // pr1 is still tracked (its Cold slot hasn't arrived yet).
    assert!(schedule.next_due().is_some());
    let due_later = schedule.drain_due_within(now + Duration::from_secs(200), Duration::ZERO);
    assert_eq!(due_later, vec!["pr1".to_owned()]);
    assert!(schedule.next_due().is_none());

    // Rescheduling with `None` stops tracking immediately.
    schedule.reschedule("pr3", Some(PollTier::Hot), now, sweep);
    assert!(schedule.next_due().is_some());
    schedule.reschedule("pr3", None, now, sweep);
    assert!(schedule.next_due().is_none());
}

#[test]
fn activation_kick_quiesce_absorbs_rapid_repeats() {
    // Anchor `now` ahead of process start so subtracting the age does
    // not depend on host uptime.
    let now = Instant::now() + Duration::from_secs(10);
    let last_run_at = now - Duration::from_millis(50);
    let quiesce_window = Duration::from_millis(200);
    assert!(
        !kick_clears_quiesce(last_run_at, now, quiesce_window),
        "kick within the quiesce window must be absorbed",
    );
}

/// A kick that arrives after the quiesce window has elapsed triggers
/// an immediate pass.
#[test]
fn activation_kick_after_quiesce_window_triggers_pass() {
    let now = Instant::now() + Duration::from_secs(10);
    let last_run_at = now - Duration::from_millis(100);
    let quiesce_window = Duration::from_millis(1);
    assert!(
        kick_clears_quiesce(last_run_at, now, quiesce_window),
        "kick after the quiesce window must start a sweep",
    );
}

/// The production keyed path must probe immediately after a sweep and
/// stop polling the subscription after closure.
#[tokio::test]
async fn pr_reconcile_requests_arm_reconciles_once_and_parks_after_close() {
    use boss_event_bus::{Event, EventBus, EventKind, TopicFilter};
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/example/repo/pull/1";
    make_chore_in_review(&db, "keyed request", pr);
    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Open(OpenPrStatus::clean()));
    let publisher = RecordingPublisher::default();
    let metrics = Registry::new();
    crate::init(&metrics);
    run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;
    let last_sweep = Instant::now();
    probe.calls.lock().unwrap().clear();
    let bus = EventBus::new();
    let mut sub = bus.subscribe(TopicFilter::kind(EventKind::PrReconcileRequested));
    bus.publish(Event::PrReconcileRequested { pr_url: pr.into() });
    drop(bus);
    let mut closed = false;
    let mut none_branch_hits = 0;
    let mut parked = 0;
    for _ in 0..8 {
        tokio::select! {
            biased;
            event = sub.recv(), if !closed => {
                none_branch_hits += u32::from(event.is_none());
                handle_pr_reconcile_request(
                    event, &mut closed,
                    PrReconcileServices::builder()
                        .work_db(&db).probe(probe.as_ref()).publisher(&publisher).build(),
                    &metrics,
                ).await;
            }
            _ = tokio::task::yield_now(), if closed => { parked += 1; }
        }
    }
    assert!(!kick_clears_quiesce(
        last_sweep,
        Instant::now(),
        Duration::from_secs(15)
    ));
    assert_eq!(*probe.calls.lock().unwrap(), [pr.to_owned()]);
    assert_eq!(none_branch_hits, 1);
    assert_eq!(parked, 6);
}

// ── Pass budget ────────────────────────────────────────────────────────
//
// A detection pass that runs past its own cadence used to be completely
// silent: the only evidence of the 32-minute blackout was the *absence* of
// `merge_poller` lines in the trace. These guard both halves of the fix —
// the pass is bounded, and an overrun is loud.

#[tokio::test]
async fn pass_budget_is_sized_off_the_interval_with_a_floor() {
    // Well above the floor: three cadences.
    assert_eq!(pass_budget(Duration::from_secs(60)), Duration::from_secs(180));
    // Below the floor: a short configured interval must not produce a
    // budget a normal pass would trip.
    assert_eq!(pass_budget(Duration::from_secs(5)), MIN_PASS_TIMEOUT);
}

#[tokio::test]
async fn a_pass_within_budget_returns_its_outcome_unchanged() {
    let metrics = Registry::new();
    crate::init(&metrics);
    let expected = SweepOutcome {
        merged: 3,
        ..SweepOutcome::default()
    };
    let out = run_pass_within_budget(
        "test",
        Duration::from_secs(30),
        Duration::from_secs(30),
        &metrics,
        &PassTrace::default(),
        async move { expected },
    )
    .await;
    assert_eq!(out, Some(expected));
    assert_eq!(metrics.counter_value("merge_poller.pass_timed_out"), Some(0));
    assert_eq!(metrics.counter_value("merge_poller.pass_overrun"), Some(0));
}

#[tokio::test(start_paused = true)]
async fn an_overrunning_pass_is_abandoned_and_counted() {
    let metrics = Registry::new();
    crate::init(&metrics);
    let out = run_pass_within_budget(
        "test",
        Duration::from_secs(180),
        Duration::from_secs(60),
        &metrics,
        &PassTrace::default(),
        async {
            // The 32-minute inline-remediation pass, in miniature.
            tokio::time::sleep(Duration::from_secs(32 * 60)).await;
            SweepOutcome::default()
        },
    )
    .await;
    assert_eq!(out, None, "a pass past its budget must be dropped, not awaited");
    assert_eq!(
        metrics.counter_value("merge_poller.pass_timed_out"),
        Some(1),
        "the abandoned pass must be counted",
    );
    assert_eq!(
        metrics.counter_value("merge_poller.pass_overrun"),
        Some(1),
        "an abandoned pass is also an overrun",
    );
}

#[tokio::test(start_paused = true)]
async fn a_pass_slower_than_its_cadence_is_counted_even_when_it_completes() {
    let metrics = Registry::new();
    crate::init(&metrics);
    let out = run_pass_within_budget(
        "test",
        Duration::from_secs(180),
        Duration::from_secs(60),
        &metrics,
        &PassTrace::default(),
        async {
            tokio::time::sleep(Duration::from_secs(90)).await;
            SweepOutcome::default()
        },
    )
    .await;
    assert!(out.is_some(), "still under the budget, so the outcome is kept");
    assert_eq!(
        metrics.counter_value("merge_poller.pass_overrun"),
        Some(1),
        "exceeding its own cadence must be loud even when the pass finishes",
    );
    assert_eq!(metrics.counter_value("merge_poller.pass_timed_out"), Some(0));
}

#[tokio::test(start_paused = true)]
async fn an_overrunning_targeted_reconcile_is_abandoned() {
    let metrics = Registry::new();
    crate::init(&metrics);
    let urls = vec!["https://github.com/foo/bar/pull/1".to_owned()];
    let out = reconcile_batch_within_budget(
        &metrics,
        async {
            tokio::time::sleep(RECONCILE_ONE_TIMEOUT * 4).await;
            (SweepOutcome::default(), Vec::new())
        },
        &urls,
    )
    .await;
    assert!(
        out.is_none(),
        "a targeted reconcile must not hold the wait loop past its budget",
    );
    assert_eq!(metrics.counter_value("merge_poller.pass_timed_out"), Some(1));
}

/// A batch's budget grows with the local per-candidate work it carries but
/// never reaches a full pass's: its GitHub cost is two round trips whether
/// it holds 1 PR or 40.
#[test]
fn reconcile_batch_budget_grows_with_size_and_is_capped() {
    assert_eq!(reconcile_batch_budget(1), RECONCILE_ONE_TIMEOUT);
    assert_eq!(
        reconcile_batch_budget(0),
        RECONCILE_ONE_TIMEOUT,
        "an empty batch must not underflow the per-PR term",
    );
    assert_eq!(
        reconcile_batch_budget(4),
        RECONCILE_ONE_TIMEOUT + RECONCILE_BATCH_TIMEOUT_PER_PR * 3,
    );
    assert_eq!(
        reconcile_batch_budget(500),
        MAX_RECONCILE_BATCH_TIMEOUT,
        "a large due set must not hold the wait loop longer than a full pass may",
    );
    assert!(
        reconcile_batch_budget(2) >= RECONCILE_ONE_TIMEOUT + RECONCILE_BATCH_TIMEOUT_PER_PR,
        "one PR using the whole review budget must not consume the next PR's allowance",
    );
}

// ── Sweep kill switch ──────────────────────────────────────────────────

/// With the `merge_poller_sweep` flag off, the full sweep and adaptive
/// polling stand down, while keyed reconcile requests (merge requests) and
/// the merge-queue observer keep running.
#[test]
fn sweep_flag_off_stops_sweep_and_adaptive_but_not_requested_or_merge_queue() {
    let off = loop_arms(false);
    assert!(!off.full_sweep);
    assert!(!off.adaptive);
    assert!(off.requested, "merge requests must still reconcile");
    assert!(off.merge_queue, "merge-queue observation must keep running");

    let on = loop_arms(true);
    assert!(on.full_sweep && on.adaptive && on.requested && on.merge_queue);
}

/// The flag mirror is read live, so a flip takes effect without a restart.
#[test]
fn sweep_flag_mirror_reads_back_the_latest_value() {
    set_sweep_enabled(false);
    assert!(!sweep_enabled());
    set_sweep_enabled(true);
    assert!(sweep_enabled());
}

/// `merge_poller_error_backoff` is mirrored the same way: a flip is visible
/// on the next consumer check without a restart.
#[test]
fn error_backoff_flag_mirror_reads_back_the_latest_value() {
    set_error_backoff_enabled(false);
    assert!(!error_backoff_enabled());
    set_error_backoff_enabled(true);
    assert!(error_backoff_enabled());
}

/// The keyed request path itself ignores the sweep flag: a merge request
/// still probes its PR while the sweep is off.
#[tokio::test]
async fn requested_reconcile_still_probes_while_sweep_is_off() {
    use boss_event_bus::Event;
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/example/repo/pull/7";
    make_chore_in_review(&db, "requested while sweep off", pr);
    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Open(OpenPrStatus::clean()));
    let publisher = RecordingPublisher::default();
    let metrics = Registry::new();
    crate::init(&metrics);
    let mut closed = false;
    let arms = loop_arms(false);
    assert!(arms.requested);
    handle_pr_reconcile_request(
        Some(Event::PrReconcileRequested { pr_url: pr.into() }),
        &mut closed,
        PrReconcileServices::builder()
            .work_db(&db)
            .probe(probe.as_ref())
            .publisher(&publisher)
            .build(),
        &metrics,
    )
    .await;
    assert_eq!(*probe.calls.lock().unwrap(), [pr.to_owned()]);
}

/// Full, Adaptive and keyed passes are catalogued for fixture drivers and
/// each pass attributes real statements, including open-PR dequeue reads.
#[tokio::test]
async fn fixture_passes_attribute_statements_and_keyed_requests_bypass_probe_backoff() {
    use std::time::Duration;

    use crate::trunk_queue_poller::TrunkQueueApi;
    use boss_engine_callback_registry::{CallbackRegistry, FixtureDriver, StatementCoverage};
    use boss_event_bus::{EventBus, EventKind, TopicFilter};
    use boss_observation_contracts::{CompletionRequests, ReviewBatchEnqueuer, StopOutcome};
    use boss_protocol::WorkExecution;
    use boss_trunk_client::{
        GetQueueRequest, ListPullRequestsRequest, ListPullRequestsResponse, SubmitPullRequestRequest, TrunkError,
        TrunkPrLookup, TrunkPullRequest, TrunkQueue,
    };

    struct FakeDequeueRunner(AtomicUsize);
    #[async_trait]
    impl DequeueRunner for FakeDequeueRunner {
        async fn output(&self, query: &str) -> std::io::Result<std::process::Output> {
            use std::os::unix::process::ExitStatusExt;
            assert!(query.contains("RemovedFromMergeQueueEvent"));
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: br#"{"data":{}}"#.to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    struct NoopCompletion;
    struct NoopEnqueuer;
    struct NoopTrunk;

    #[async_trait]
    impl ReviewBatchEnqueuer for NoopEnqueuer {
        async fn enqueue(
            &self,
            _work_db: &WorkDb,
            _work_item_id: &str,
            _repo_remote_url: &str,
            _pr_url: &str,
            _review_pool_size: usize,
        ) -> anyhow::Result<boss_work_db::ReviewBatchDispatch> {
            unreachable!("review batch admission is not exercised in this fixture")
        }
    }

    #[async_trait]
    impl CompletionRequests for NoopCompletion {
        fn pending_background_nudge_execution_ids(&self) -> Vec<String> {
            Vec::new()
        }
        async fn recheck_background_nudge(&self, _execution_id: &str) -> Option<StopOutcome> {
            None
        }
        fn review_pool_size(&self) -> usize {
            0
        }
        async fn force_release(&self, _execution_id: &str) {}
        async fn record_parent_pr_merge_cancellation(
            &self,
            _execution: &WorkExecution,
            _prior_status: ExecutionStatus,
            _chain_root_id: &str,
        ) {
        }
        async fn force_stop_execution(&self, _execution_id: &str) {}
        async fn recheck_for_pr(&self, _execution_id: &str) -> StopOutcome {
            StopOutcome::AwaitingInput
        }
        async fn recheck_for_pr_late(&self, _candidate: &crate::work::LatePrCandidate) -> StopOutcome {
            StopOutcome::AwaitingInput
        }
        fn reconcile_review_guide_source_from_probe(
            &self,
            _root_task_id: &str,
            _pr_url: &str,
            _base_sha: &str,
            _head_sha: &str,
            _observation_sequence: i64,
        ) {
        }
        fn review_batch_enqueuer(&self) -> &dyn ReviewBatchEnqueuer {
            &NoopEnqueuer
        }
    }

    #[async_trait]
    impl TrunkQueueApi for NoopTrunk {
        async fn get_queue(&self, _: &GetQueueRequest) -> std::result::Result<TrunkQueue, TrunkError> {
            Err(TrunkError::NotFound("noop".into()))
        }
        async fn get_submitted_pull_request(
            &self,
            _: &TrunkPrLookup,
        ) -> std::result::Result<TrunkPullRequest, TrunkError> {
            Err(TrunkError::NotFound("noop".into()))
        }
        async fn list_pull_requests(
            &self,
            _: &ListPullRequestsRequest,
        ) -> std::result::Result<ListPullRequestsResponse, TrunkError> {
            Err(TrunkError::NotFound("noop".into()))
        }
        async fn submit_pull_request(&self, _: &SubmitPullRequestRequest) -> std::result::Result<(), TrunkError> {
            Ok(())
        }
        async fn cancel_pull_request(&self, _: &TrunkPrLookup) -> std::result::Result<(), TrunkError> {
            Ok(())
        }
    }

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let pr = "https://github.com/spinyfin/mono/pull/1";
    make_chore_in_review(&db, "fixture full pass", pr);
    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Open(OpenPrStatus::clean()));
    let dequeues = Arc::new(FakeDequeueRunner(AtomicUsize::new(0)));
    let metrics = Registry::new();
    crate::init(&metrics);
    let kick = Arc::new(tokio::sync::Notify::new());
    let bus = EventBus::new();
    let sub = bus.subscribe(TopicFilter::kind(EventKind::PrReconcileRequested));
    let registry = CallbackRegistry::for_fixtures();
    let handle = registry.sync_scope(|| {
        spawn_loop(
            db.clone(),
            probe.clone(),
            Arc::new(RecordingPublisher::default()),
            LoopServices::builder()
                .cube_client(Arc::new(NoopCubeClient))
                .completion_handler(Arc::new(NoopCompletion))
                .trunk_queue_api(Arc::new(NoopTrunk))
                .host(Arc::new(NoopSweepHost::default()))
                .active_products(Arc::new(EveryProductActive))
                .detection_stall(detection_stall_signal())
                .rate_limit_budget(Arc::new(NoopRateLimitBudget))
                .dequeue_runner(dequeues.clone())
                .pr_state_checker(Arc::new(crate::work::StaticPrStateChecker(
                    crate::work::PrOpenState::Open,
                )))
                .build(),
            Duration::from_secs(60),
            Arc::new(metrics),
            (kick, sub),
        )
    });
    let coverage = Arc::new(StatementCoverage::new());
    let driver = FixtureDriver::new(registry.clone(), coverage.clone());
    let full = registry
        .find_by_name("merge_poller_full")
        .pop()
        .expect("full pass registration");
    let adaptive = registry
        .find_by_name("merge_poller_adaptive")
        .pop()
        .expect("adaptive registration");
    let requested = registry
        .find_by_name("merge_poller_requested")
        .pop()
        .expect("keyed registration");
    for registration in [&full, &adaptive, &requested] {
        probe.calls.lock().unwrap().clear();
        let before = dequeues.0.load(Ordering::SeqCst);
        let completion = driver.invoke(registration.id()).await.unwrap();
        assert!(completion.outcome.error.is_none());
        assert!(
            coverage.statement_count(registration.id()) > 0,
            "pass must attribute work-db statements"
        );
        assert_eq!(*probe.calls.lock().unwrap(), [pr.to_owned()]);
        assert!(
            dequeues.0.load(Ordering::SeqCst) > before,
            "open PR must use the fake dequeue transport"
        );
    }

    // A real failed full probe arms permanent backoff in the shared pass state.
    probe.set_err(
        pr,
        &format!("{} inaccessible", crate::probe::INACCESSIBLE_PROBE_ERROR_PREFIX),
    );
    assert!(driver.invoke(full.id()).await.unwrap().outcome.error.is_none());
    probe.set(pr, PrLifecycleState::Open(OpenPrStatus::clean()));
    probe.calls.lock().unwrap().clear();
    assert!(driver.invoke(adaptive.id()).await.unwrap().outcome.error.is_none());
    assert!(
        probe.calls.lock().unwrap().is_empty(),
        "adaptive request must respect armed backoff"
    );
    assert!(driver.invoke(requested.id()).await.unwrap().outcome.error.is_none());
    assert_eq!(
        *probe.calls.lock().unwrap(),
        [pr.to_owned()],
        "keyed request must bypass backoff"
    );
    probe.calls.lock().unwrap().clear();
    assert!(driver.invoke(adaptive.id()).await.unwrap().outcome.error.is_none());
    assert!(
        probe.calls.lock().unwrap().is_empty(),
        "keyed success must not clear shared backoff memory"
    );
    handle.abort();
    let _ = handle.await;
    drop(bus);
}
