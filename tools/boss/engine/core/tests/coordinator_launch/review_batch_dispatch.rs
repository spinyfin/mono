//! Review-batch fan-out — within one batch and across batches of one cycle
//! root — must preserve the in-flight duplicate and writer guards.

use super::helpers::*;
use boss_engine_runtime::work::{ReviewBatchCreateInput, ReviewBatchDispatch};
use boss_protocol::{ReviewBatchPhase, ReviewClassification, ReviewLanguageBucket, ReviewProfile};

const REPO: &str = "git@github.com:spinyfin/mono.git";

fn batch(db: &WorkDb) -> Vec<WorkExecution> {
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, product.id, "review target");
    batch_at(db, &root.id, "head-sha")
}

pub(super) fn batch_at(db: &WorkDb, root_id: &str, target_sha: &str) -> Vec<WorkExecution> {
    batch_at_profile(db, root_id, target_sha, ReviewProfile::Light)
}

fn batch_at_profile(db: &WorkDb, root_id: &str, target_sha: &str, profile: ReviewProfile) -> Vec<WorkExecution> {
    let classification = ReviewClassification::builder()
        .changed_files(vec!["src/lib.rs".to_owned()])
        .complexity_flags(vec![])
        .has_production_code(true)
        .metadata_missing(vec![])
        .production_languages(vec![ReviewLanguageBucket::Rust])
        .profile(profile)
        .subsystem_buckets(vec!["src".to_owned()])
        .build();
    let input = ReviewBatchCreateInput::builder()
        .cycle_root_id(root_id)
        .base_sha("base-sha")
        .classification(classification)
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(42)
        .pr_url("https://github.com/spinyfin/mono/pull/42")
        .target_sha(target_sha)
        .build();
    match db.create_pre_merge_review_batch(input, REPO).unwrap() {
        ReviewBatchDispatch::Created { executions, .. } => executions,
        other => panic!("expected a new batch: {other:?}"),
    }
}

#[tokio::test]
async fn weekly_quota_hold_dispatches_only_after_resolving_a_healthy_driver() {
    for profile in [ReviewProfile::Light, ReviewProfile::Standard, ReviewProfile::Deep] {
        for fallback in [false, true] {
            let dir = tempdir().unwrap();
            let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
            db.set_metadata("review_current_pair_fallback", &fallback.to_string())
                .unwrap();
            for driver in ["claude", "codex"] {
                boss_engine_test_support::insert_host_capability(&db, "local", &format!("driver={driver}"), "auto");
            }
            let product = create_test_product(&db);
            let root = create_test_chore_manual(&db, product.id, "review quota hold");
            let executions = batch_at_profile(&db, &root.id, "head-sha", profile);
            let claude = executions
                .iter()
                .find(|execution| {
                    db.review_batch_member_for_execution(&execution.id)
                        .unwrap()
                        .unwrap()
                        .requested_driver
                        == "claude"
                })
                .unwrap();
            // The other leaf has finished; only the exhausted reviewer remains.
            for execution in executions.iter().filter(|execution| execution.id != claude.id) {
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET status='completed' WHERE id=?1",
                        [&execution.id],
                    )
                    .unwrap();
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE pr_review_batch_members SET status='reported' WHERE execution_id=?1",
                        [&execution.id],
                    )
                    .unwrap();
            }
            let observed = boss_engine_utils::epoch_time::now_epoch_secs();
            let reset = observed + 46 * 3600;
            db.record_quota_snapshot(
                &boss_protocol::DriverQuotaSnapshot {
                    entries: vec![boss_protocol::DriverQuotaEntry {
                        driver: "claude".into(),
                        observed_at_epoch_s: observed,
                        outcome: boss_protocol::DriverQuotaOutcome::Reading(
                            boss_protocol::DriverQuotaReading::from_windows(
                                vec![
                                    boss_protocol::DriverQuotaLimit::builder()
                                        .id("weekly-all-models")
                                        .label("Current week (all models)")
                                        .applies_to_dispatch(true)
                                        .used_percent(100.0)
                                        .window(boss_protocol::DriverQuotaWindow::Weekly)
                                        .resets_at_epoch_s(reset)
                                        .source("fixture")
                                        .build(),
                                ],
                                0,
                            ),
                        ),
                    }],
                    ..Default::default()
                },
                observed,
            )
            .unwrap();
            // Keep the asynchronous launch at workspace preparation while we
            // inspect the claimed execution and its dispatch reservation.
            let cube = Arc::new(FakeCubeClient {
                slow_ensure_origin: Some(REPO.to_owned()),
                slow_ensure_delay: Duration::from_secs(600),
                ..Default::default()
            });
            let runner = Arc::new(FakeExecutionRunner {
                pending: true,
                ..Default::default()
            });
            let mut coordinator =
                ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone());
            coordinator.set_review_pool(WorkerPool::new_review(3));
            let coordinator = Arc::new(coordinator);
            coordinator.drain_ready_queue_for_test().await;
            if fallback {
                let member = db.review_batch_member_for_execution(&claude.id).unwrap().unwrap();
                assert_eq!(member.requested_driver, "codex");
                assert_eq!(db.get_execution(&claude.id).unwrap().status, ExecutionStatus::Claimed);
                assert_eq!(
                    db.get_execution_driver_decision(&claude.id)
                        .unwrap()
                        .unwrap()
                        .driver
                        .as_deref(),
                    Some("codex")
                );
                assert!(coordinator.inflight_dispatches().blocks_execution(claude, &db));
                continue;
            }
            assert!(
                runner.calls.lock().await.is_empty(),
                "quota-held reviewer must not spawn"
            );
            assert!(
                cube.ensure_calls.lock().await.is_empty(),
                "quota-held reviewer must not prepare a workspace"
            );
            assert!(coordinator.inflight_dispatches().is_empty());
            let held = db.get_execution(&claude.id).unwrap();
            assert_eq!(held.status, ExecutionStatus::Ready);
            let reason = held.dispatch_wait_reason.unwrap();
            assert!(reason.contains("claude"), "{reason}");
            assert!(
                !reason.contains(&boss_engine_utils::iso8601::format_epoch_iso8601(reset)),
                "{reason}"
            );
            assert_eq!(held.dispatch_not_before.as_deref(), Some(reset.to_string().as_str()));
        }
    }
}

#[tokio::test]
async fn both_review_batch_members_are_handed_off_in_one_drain_pass() {
    assert_single_pass_fanout(false).await;
}

#[tokio::test]
async fn existing_review_batch_reservation_does_not_filter_out_its_peers() {
    assert_single_pass_fanout(true).await;
}

async fn assert_single_pass_fanout(first_already_dispatching: bool) {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    for driver in ["claude", "codex"] {
        boss_engine_test_support::insert_host_capability(&db, "local", &format!("driver={driver}"), "auto");
    }
    let executions = batch(&db);
    assert_eq!(executions.len(), 2);
    let cube = Arc::new(FakeCubeClient {
        slow_ensure_origin: Some(REPO.to_owned()),
        slow_ensure_delay: Duration::from_secs(600),
        ..FakeCubeClient::default()
    });
    let mut coordinator = ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube,
        Arc::new(FakeExecutionRunner {
            pending: true,
            ..FakeExecutionRunner::default()
        }),
    );
    coordinator.set_review_pool(WorkerPool::new_review(3));
    let coordinator = Arc::new(coordinator);
    let _existing = first_already_dispatching.then(|| {
        assert_eq!(
            db.claim_execution_for_dispatch(&executions[0].id).unwrap(),
            DispatchClaimOutcome::Won
        );
        coordinator
            .inflight_dispatches()
            .try_reserve(&executions[0], &db)
            .unwrap()
    });

    // No kick or heartbeat: the slow tails keep every reservation held for
    // the entire single pass, so sequential run completion cannot mask this.
    coordinator.drain_ready_queue_for_test().await;
    for execution in &executions {
        assert_eq!(
            db.get_execution(&execution.id).unwrap().status,
            ExecutionStatus::Claimed
        );
        assert!(coordinator.inflight_dispatches().blocks_execution(execution, &db));
    }
}

#[test]
fn duplicate_ready_review_execution_never_gets_a_second_reservation() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let executions = batch(&db);
    let inflight = InflightDispatches::new();
    let first = inflight.try_reserve(&executions[0], &db).unwrap();
    // The helper alone admits a leaf compared with itself. Reservation
    // identity must take precedence over that role-based exemption.
    assert!(
        db.are_admissible_concurrent_review_batch_pair(&executions[0].id, &executions[0].id)
            .unwrap()
    );
    assert!(inflight.try_reserve(&executions[0].clone(), &db).is_none());
    assert!(inflight.blocks_execution(&executions[0], &db));
    let second = inflight.try_reserve(&executions[1], &db).unwrap();
    drop(first);
    assert!(inflight.try_reserve(&executions[1], &db).is_none());
    drop(second);
    assert!(inflight.is_empty());
}

#[test]
fn ordinary_duplicate_and_other_root_batch_cannot_share_a_reservation() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let executions = batch(&db);
    let inflight = InflightDispatches::new();
    let _first = inflight.try_reserve(&executions[0], &db).unwrap();
    let mut duplicate = executions[0].clone();
    duplicate.id = "orphan-sweep-duplicate".to_owned();
    assert!(inflight.blocks_execution(&duplicate, &db));
    assert!(inflight.try_reserve(&duplicate, &db).is_none());
    // A batch member of a DIFFERENT cycle root whose execution row claims
    // this work item is not a reviewer of this root, whatever it says.
    let mut other_root_batch = batch(&db).remove(0);
    other_root_batch.work_item_id = executions[0].work_item_id.clone();
    assert!(inflight.blocks_execution(&other_root_batch, &db));
    assert!(inflight.try_reserve(&other_root_batch, &db).is_none());
}

/// A new head's batch on the SAME cycle root is not a duplicate of the
/// previous head's batch: its leaves must be handed off while the previous
/// batch's members are still in flight. Holding them would abandon the
/// latest head's reviewers as "redundant" against the previous batch's live
/// supervisor (mono PR #3110).
#[test]
fn a_new_heads_batch_on_the_same_cycle_root_shares_the_reservation() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let previous = batch(&db);
    let next = batch_at(&db, &previous[0].work_item_id, "next-head-sha");
    let inflight = InflightDispatches::new();
    let _previous = inflight.try_reserve(&previous[0], &db).unwrap();
    assert!(!inflight.blocks_execution(&next[0], &db));
    let _next = inflight.try_reserve(&next[0], &db).unwrap();
    assert!(!inflight.blocks_execution(&next[1], &db));
    assert!(inflight.try_reserve(&next[1], &db).is_some());
}

/// The spawn-time double-spawn guard (`schedule_execution`) is the second
/// place the redundancy decision is made; it must reach the same answer as
/// the drain pre-filter above. With the previous head's supervisor live on
/// the work item, a new head's leaf must proceed past the guard — never be
/// marked `abandoned` with a `redundant_spawn` timeline event.
#[tokio::test]
async fn spawn_guard_does_not_abandon_a_new_heads_leaf_behind_a_live_supervisor() {
    let dir = tempdir().unwrap();
    let db = Arc::new(
        boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db"))
            .unwrap()
            .with_pr_state_checker(Arc::new(
                boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open)
                    .with_head_sha("next-head-sha"),
            )),
    );
    for driver in ["claude", "codex"] {
        boss_engine_test_support::insert_host_capability(&db, "local", &format!("driver={driver}"), "auto");
    }
    let previous = batch(&db);
    let root_id = previous[0].work_item_id.clone();
    // Reach `supervising` for the previous head through the real quorum
    // path, then make the supervisor the live execution on the work item.
    let previous_batch_id = db
        .review_batch_member_for_execution(&previous[0].id)
        .unwrap()
        .unwrap()
        .batch_id;
    for (index, execution) in previous.iter().enumerate() {
        db.submit_worker_proposal(boss_engine_runtime::work::SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &root_id,
            kind: boss_protocol::ProposalKind::ReviewReport,
            payload_json: &format!(
                r#"{{"batch_id":"{previous_batch_id}","target_sha":"head-sha","report":{{"batch_id":"{previous_batch_id}","pr_url":"https://github.com/spinyfin/mono/pull/42","target_sha":"head-sha","phase":"pre_merge","summary":"Clean.","coverage":{{"files_inspected":[],"files_omitted":[],"limitations":[]}},"findings":[]}}}}"#
            ),
            idempotency_key: &format!("report-{index}"),
        })
        .unwrap()
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                rusqlite::params![execution.id],
            )
            .unwrap();
    }
    let supervisor_id = db
        .review_batch_members(&previous_batch_id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == boss_protocol::ReviewBatchMemberRole::Supervisor)
        .and_then(|member| member.execution_id)
        .expect("quorum must create a supervisor execution");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running', started_at = ?2 WHERE id = ?1",
            rusqlite::params![
                supervisor_id,
                boss_engine_utils::epoch_time::now_epoch_secs().to_string()
            ],
        )
        .unwrap();

    let next = batch_at(&db, &root_id, "next-head-sha");
    let leaf = next[0].clone();
    assert_eq!(
        db.claim_execution_for_dispatch(&leaf.id).unwrap(),
        DispatchClaimOutcome::Won
    );

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let mut coordinator = ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner)
        .with_dispatch_events(recording.clone())
        .with_pre_start_retry_delays(Vec::new());
    coordinator.set_review_pool(WorkerPool::new_review(3));
    let coordinator = Arc::new(coordinator);
    let worker_id = coordinator
        .worker_pool()
        .claim_worker(&leaf.id, None)
        .await
        .expect("worker pool slot available");

    let _ = coordinator
        .schedule_execution_for_test(&leaf, &worker_id, DispatchAdmission::Queued)
        .await;

    let events = recording.events_for(&leaf.id).await;
    assert!(
        !events
            .iter()
            .any(|e| e.details.get("reason").and_then(|v| v.as_str()) == Some("redundant_spawn")),
        "a new head's leaf must not be judged redundant against the previous head's supervisor; got {events:#?}",
    );
    assert_ne!(
        db.get_execution(&leaf.id).unwrap().status,
        ExecutionStatus::Abandoned,
        "the new head's leaf must not be abandoned at dispatch",
    );
    assert_eq!(
        db.get_execution(&supervisor_id).unwrap().status,
        ExecutionStatus::Running,
        "the previous head's supervisor must be left alone",
    );
}

#[tokio::test]
async fn moved_head_never_reaches_the_review_spawn_runner() {
    let dir = tempdir().unwrap();
    let db = Arc::new(
        WorkDb::open(dir.path().join("boss.db"))
            .unwrap()
            .with_pr_state_checker(Arc::new(
                boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open).with_head_sha("new-head"),
            )),
    );
    for driver in ["claude", "codex"] {
        boss_engine_test_support::insert_host_capability(&db, "local", &format!("driver={driver}"), "auto");
    }
    let executions = batch(&db);
    let execution = &executions[0];
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/42' WHERE id = ?1",
            [&execution.work_item_id],
        )
        .unwrap();
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let mut coordinator = ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        runner.clone(),
    );
    coordinator.set_review_pool(WorkerPool::new_review(3));
    let coordinator = Arc::new(coordinator);
    assert!(
        coordinator
            .force_dispatch(&execution.id, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    let updated = db.get_execution(&execution.id).unwrap();
    assert_eq!(updated.status, ExecutionStatus::Abandoned);
    assert!(
        updated.started_at.is_none(),
        "retired review must never stamp started_at"
    );
    assert!(db.list_runs(&execution.id).unwrap().is_empty());
    assert!(db.active_runs_per_host().unwrap().is_empty());
    assert!(runner.calls.lock().await.is_empty());
    assert!(
        db.list_tasks_awaiting_pre_merge_review_admission()
            .unwrap()
            .iter()
            .any(|candidate| candidate.cycle_root_id == execution.work_item_id)
    );
}

#[tokio::test]
async fn unknown_head_defers_via_pre_start_retry_without_failing_reviewer_or_stamping_started_at() {
    let dir = tempdir().unwrap();
    let db = Arc::new(
        WorkDb::open(dir.path().join("boss.db"))
            .unwrap()
            .with_pr_state_checker(Arc::new(boss_work_db::FakePrStateChecker::always(
                boss_work_db::PrOpenState::Open,
            ))),
    );
    for driver in ["claude", "codex"] {
        boss_engine_test_support::insert_host_capability(&db, "local", &format!("driver={driver}"), "auto");
    }
    let executions = batch(&db);
    let execution = &executions[0];
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/42' WHERE id = ?1",
            [&execution.work_item_id],
        )
        .unwrap();
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let mut coordinator = ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        runner.clone(),
    );
    coordinator.set_review_pool(WorkerPool::new_review(3));
    let coordinator = Arc::new(coordinator);
    assert!(
        coordinator
            .force_dispatch(&execution.id, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    let updated = db.get_execution(&execution.id).unwrap();
    assert_eq!(updated.status, ExecutionStatus::Ready);
    assert_eq!(updated.pre_start_failure_count, 1);
    assert!(updated.dispatch_not_before.is_some());
    assert!(updated.started_at.is_none());
    assert!(db.list_runs(&execution.id).unwrap().is_empty());
    assert!(
        db.list_attention_items(&execution.id)
            .unwrap()
            .into_iter()
            .all(|item| item.kind != boss_engine_runtime::coordinator::PANE_SPAWN_FAILED_ATTENTION_KIND)
    );
    assert!(runner.calls.lock().await.is_empty());
}

struct GenerationAdvancingPrChecker {
    db: Arc<WorkDb>,
    root_id: String,
    head_sha: String,
}

impl boss_work_db::PrStateChecker for GenerationAdvancingPrChecker {
    fn check(&self, _pr_url: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
        Ok(boss_work_db::PrOpenState::Open)
    }

    fn inspect(&self, _pr_url: &str) -> anyhow::Result<boss_work_db::PrInspect> {
        // Simulate an ordinary poll-state update advancing pr_head_observation_generation
        // while the head SHA itself stays unchanged.
        self.db.set_pr_status_observation(
            &self.root_id,
            "mergeable",
            Some("CLEAN"),
            Some(&self.head_sha),
            "2026-12-18T00:00:01Z",
        )?;
        Ok(boss_work_db::PrInspect {
            open_state: boss_work_db::PrOpenState::Open,
            head_sha: Some(self.head_sha.clone()),
            head_ref_name: None,
        })
    }
}

#[tokio::test]
async fn observation_generation_race_defers_without_failing_reviewer_or_stamping_started_at() {
    let dir = tempdir().unwrap();
    let db = Arc::new(WorkDb::open(dir.path().join("boss.db")).unwrap());
    for driver in ["claude", "codex"] {
        boss_engine_test_support::insert_host_capability(&db, "local", &format!("driver={driver}"), "auto");
    }
    let executions = batch(&db);
    let execution = &executions[0];
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/42', pr_head_sha = 'head-sha' WHERE id = ?1",
            [&execution.work_item_id],
        )
        .unwrap();
    let db = Arc::new(
        WorkDb::open(dir.path().join("boss.db"))
            .unwrap()
            .with_pr_state_checker(Arc::new(GenerationAdvancingPrChecker {
                db: db.clone(),
                root_id: execution.work_item_id.clone(),
                head_sha: "head-sha".into(),
            })),
    );
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let mut coordinator = ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        runner.clone(),
    );
    coordinator.set_review_pool(WorkerPool::new_review(3));
    let coordinator = Arc::new(coordinator);
    assert!(
        coordinator
            .force_dispatch(&execution.id, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    let updated = db.get_execution(&execution.id).unwrap();
    assert_eq!(updated.status, ExecutionStatus::Ready);
    assert_eq!(updated.pre_start_failure_count, 1);
    assert!(updated.dispatch_not_before.is_some());
    assert!(updated.started_at.is_none());
    assert!(db.list_runs(&execution.id).unwrap().is_empty());
    assert!(
        db.list_attention_items(&execution.id)
            .unwrap()
            .into_iter()
            .all(|item| item.kind != boss_engine_runtime::coordinator::PANE_SPAWN_FAILED_ATTENTION_KIND)
    );
    assert!(runner.calls.lock().await.is_empty());
}

#[tokio::test]
async fn resumed_review_launch_closes_active_run_on_moved_head_and_defers_on_unknown_head() {
    // 1) Moved head on a resumed running review retires the batch and closes the active work_run.
    {
        let dir = tempdir().unwrap();
        let db = Arc::new(
            WorkDb::open(dir.path().join("boss.db"))
                .unwrap()
                .with_pr_state_checker(Arc::new(
                    boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open).with_head_sha("new-head"),
                )),
        );
        let executions = batch(&db);
        let execution = &executions[0];
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/42' WHERE id = ?1",
                [&execution.work_item_id],
            )
            .unwrap();
        let (started, run) = db
            .start_execution_run_on_host_with_tmux_hosting(
                &execution.id,
                "review-1",
                "repo-1",
                "lease-1",
                "ws-1",
                dir.path().to_str().unwrap(),
                "local",
                true,
            )
            .unwrap();
        assert_eq!(db.active_runs_per_host().unwrap().get("local").copied(), Some(1));
        let runner = Arc::new(FakeExecutionRunner::default());
        let mut coordinator = ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            Arc::new(FakeCubeClient::default()),
            runner.clone(),
        );
        coordinator.set_review_pool(WorkerPool::new_review(3));
        let coordinator = Arc::new(coordinator);
        coordinator
            .resume_pane_spawn_for_running_execution(&started)
            .await
            .unwrap();
        assert!(runner.calls.lock().await.is_empty());
        assert_eq!(
            db.get_execution(&execution.id).unwrap().status,
            ExecutionStatus::Abandoned
        );
        assert_eq!(db.active_runs_per_host().unwrap().get("local").copied(), None);
        let updated_run = db
            .list_runs(&execution.id)
            .unwrap()
            .into_iter()
            .find(|r| r.id == run.id)
            .unwrap();
        assert_eq!(updated_run.status, "cancelled");
        assert!(updated_run.finished_at.is_some());
    }

    // 2) Unknown head on a resumed running review returns Err without terminally failing it.
    {
        let dir = tempdir().unwrap();
        let db = Arc::new(
            WorkDb::open(dir.path().join("boss.db"))
                .unwrap()
                .with_pr_state_checker(Arc::new(boss_work_db::FakePrStateChecker::always(
                    boss_work_db::PrOpenState::Open,
                ))),
        );
        let executions = batch(&db);
        let execution = &executions[0];
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/42' WHERE id = ?1",
                [&execution.work_item_id],
            )
            .unwrap();
        let (started, _run) = db
            .start_execution_run_on_host_with_tmux_hosting(
                &execution.id,
                "review-1",
                "repo-1",
                "lease-1",
                "ws-1",
                dir.path().to_str().unwrap(),
                "local",
                true,
            )
            .unwrap();
        let original_started_at = started.started_at.clone();
        let runner = Arc::new(FakeExecutionRunner::default());
        let mut coordinator = ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            Arc::new(FakeCubeClient::default()),
            runner.clone(),
        );
        coordinator.set_review_pool(WorkerPool::new_review(3));
        let coordinator = Arc::new(coordinator);
        assert!(
            coordinator
                .resume_pane_spawn_for_running_execution(&started)
                .await
                .is_err()
        );
        assert!(runner.calls.lock().await.is_empty());
        let updated = db.get_execution(&execution.id).unwrap();
        assert_eq!(updated.status, ExecutionStatus::Running);
        assert_eq!(updated.started_at, original_started_at);
        assert!(
            db.list_attention_items(&execution.id)
                .unwrap()
                .into_iter()
                .all(|item| item.kind != boss_engine_runtime::coordinator::PANE_SPAWN_FAILED_ATTENTION_KIND)
        );
    }
}

#[test]
fn racing_ready_review_rows_have_exactly_one_reservation_owner() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let executions = batch(&db);
    let inflight = InflightDispatches::new();
    let start = std::sync::Barrier::new(8);
    let held = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        let attempts: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    let reservation = inflight.try_reserve(&executions[0], &db);
                    // Keep the winner alive until every competing caller has tried.
                    held.wait();
                    reservation.is_some()
                })
            })
            .collect();
        assert_eq!(
            attempts
                .into_iter()
                .map(|attempt| attempt.join().unwrap())
                .filter(|won| *won)
                .count(),
            1
        );
    });
    assert!(inflight.is_empty());
}

#[test]
fn unavailable_batch_membership_fails_closed() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let executions = batch(&db);
    let inflight = InflightDispatches::new();
    let _first = inflight.try_reserve(&executions[0], &db).unwrap();
    db.connect()
        .unwrap()
        .execute("ALTER TABLE pr_review_batch_members RENAME TO unavailable_members", [])
        .unwrap();
    assert!(inflight.blocks_execution(&executions[1], &db));
    assert!(inflight.try_reserve(&executions[1], &db).is_none());
    assert!(inflight.blocks_execution(&executions[0], &db));
}
