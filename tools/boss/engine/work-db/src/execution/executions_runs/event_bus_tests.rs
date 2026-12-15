//! Event-bus coverage for execution cancel, orphan, and run-start paths.

use boss_event_bus::TopicFilter;

use super::*;
use crate::CreateChoreInput;
use crate::test_support::{create_ready_chore_execution, create_test_product, open_db};

fn ready_execution(db: &WorkDb) -> WorkExecution {
    let product = create_test_product(db);
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id)
                .name("test chore")
                .build(),
        )
        .unwrap();
    create_ready_chore_execution(db, chore.id)
}

#[test]
fn launch_config_is_frozen_per_execution_without_backfilling_unrecorded_rows() {
    let (_dir, db) = open_db();
    let execution = ready_execution(&db);

    assert_eq!(
        execution.model, None,
        "newly queued work has not launched yet; driver may already be allocated"
    );
    assert_eq!(
        execution.driver.as_deref(),
        Some("claude"),
        "default split allocates the engine default driver at insert"
    );
    let recorded = db
        .record_execution_launch_config(&execution.id, "codex", "gpt-5.5-codex", Some(EffortLevel::Large))
        .unwrap();
    assert_eq!(recorded.driver.as_deref(), Some("codex"));
    assert_eq!(recorded.model.as_deref(), Some("gpt-5.5-codex"));
    assert_eq!(recorded.effort_level, Some(EffortLevel::Large));

    let reloaded = db
        .record_execution_launch_config(&execution.id, "claude", "opus", Some(EffortLevel::Small))
        .unwrap();
    assert_eq!(reloaded.driver.as_deref(), Some("codex"));
    assert_eq!(reloaded.model.as_deref(), Some("gpt-5.5-codex"));
    assert_eq!(reloaded.effort_level, Some(EffortLevel::Large));
}

#[tokio::test]
async fn cancel_execution_publishes_execution_terminal() {
    let (_dir, db) = open_db();
    let execution = ready_execution(&db);
    let mut sub = db
        .event_bus()
        .subscribe(TopicFilter::kind(boss_event_bus::EventKind::ExecutionTerminal));

    db.cancel_execution(&execution.id).unwrap();

    let event = sub.recv().await.expect("ExecutionTerminal published after cancel");
    assert_eq!(
        event,
        Event::ExecutionTerminal {
            execution_id: execution.id.clone(),
            task_id: execution.work_item_id.clone(),
            host_id: "local".to_owned(),
            pool_claim: None,
        }
    );
}

#[tokio::test]
async fn mark_execution_orphaned_publishes_execution_terminal() {
    let (_dir, db) = open_db();
    let execution = ready_execution(&db);
    let mut sub = db
        .event_bus()
        .subscribe(TopicFilter::kind(boss_event_bus::EventKind::ExecutionTerminal));

    db.mark_execution_orphaned(&execution.id, "worker pane died").unwrap();

    let event = sub.recv().await.expect("ExecutionTerminal published after orphan reap");
    assert_eq!(
        event,
        Event::ExecutionTerminal {
            execution_id: execution.id.clone(),
            task_id: execution.work_item_id.clone(),
            host_id: "local".to_owned(),
            pool_claim: None,
        }
    );
}

#[tokio::test]
async fn cancel_execution_does_not_publish_on_error() {
    // Cancelling an already-terminal execution bails before ever
    // touching the DB, so this test covers only the reject-before-any-write
    // path: a failed call must not leave a stray event on the bus. It does
    // NOT exercise "a staged event is dropped when the enclosing
    // transaction rolls back after staging" for a real `work/` producer —
    // that guarantee is covered generically (against a synthetic
    // producer) by `event_publish.rs`'s own `drops_events_when_commit_fails`
    // / `drops_events_when_commit_never_runs` tests.
    let (_dir, db) = open_db();
    let execution = ready_execution(&db);
    db.mark_execution_orphaned(&execution.id, "reap").unwrap();

    let mut sub = db
        .event_bus()
        .subscribe(TopicFilter::kind(boss_event_bus::EventKind::ExecutionTerminal));
    assert!(
        db.cancel_execution(&execution.id).is_err(),
        "cancelling a terminal execution must fail"
    );

    // Give any errant publish a chance to land before asserting absence.
    tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
        .await
        .expect_err("no ExecutionTerminal should be published when cancel_execution errors");
}

/// A run that has not delivered a turn boundary reads back as `None`.
#[test]
fn turn_boundary_is_absent_until_one_is_recorded() {
    let (_dir, db) = open_db();
    let execution = ready_execution(&db);
    db.start_execution_run(&execution.id, "agent", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();

    assert_eq!(db.latest_run_turn_boundary_for_execution(&execution.id).unwrap(), None);
}

/// Last-write-wins: a driver that serves several turns from one process
/// leaves the newest boundary, which is the one that matters.
#[test]
fn recording_a_turn_boundary_round_trips_and_overwrites() {
    let (_dir, db) = open_db();
    let execution = ready_execution(&db);
    db.start_execution_run(&execution.id, "agent", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();

    assert!(
        db.record_run_turn_boundary_for_execution(&execution.id, "2026-07-28T00:10:00Z")
            .unwrap()
    );
    assert_eq!(
        db.latest_run_turn_boundary_for_execution(&execution.id).unwrap(),
        Some("2026-07-28T00:10:00Z".to_owned()),
    );

    db.record_run_turn_boundary_for_execution(&execution.id, "2026-07-28T00:16:58Z")
        .unwrap();
    assert_eq!(
        db.latest_run_turn_boundary_for_execution(&execution.id).unwrap(),
        Some("2026-07-28T00:16:58Z".to_owned()),
    );
}

/// A boundary reported before any run row exists cannot be attributed to a
/// process, so it is dropped rather than misfiled — reported as `false`,
/// not an error, since a hook racing the run insert is benign.
#[test]
fn recording_a_turn_boundary_with_no_run_row_is_a_benign_no_op() {
    let (_dir, db) = open_db();
    let execution = ready_execution(&db);

    assert!(
        !db.record_run_turn_boundary_for_execution(&execution.id, "2026-07-28T00:16:58Z")
            .unwrap()
    );
    assert_eq!(db.latest_run_turn_boundary_for_execution(&execution.id).unwrap(), None);
}

#[test]
fn fail_execution_start_records_last_error_and_live_cancel_preserves_reason_on_run() {
    let (_dir, db) = open_db();
    let start_fail = ready_execution(&db);
    let (failed_exec, failed_run) = db
        .fail_execution_start(&start_fail.id, "recovery", None, "recovery predecessor timed out")
        .unwrap();
    assert!(failed_exec.finished_at.is_some());
    assert_eq!(
        failed_exec.last_error.as_deref(),
        Some("recovery predecessor timed out")
    );
    assert_eq!(failed_run.error_text.as_deref(), Some("recovery predecessor timed out"));

    let live_exec = ready_execution(&db);
    let (_started, _run) = db
        .start_execution_run(&live_exec.id, "agent", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    let cancelled = db
        .cancel_execution_with(
            &live_exec.id,
            CancelExecutionOpts::builder().reason("parent PR merged").build(),
        )
        .unwrap();
    assert_eq!(
        cancelled.last_error, None,
        "benign live cancel must still leave work_executions.last_error unset"
    );
    let runs = db.list_runs(&live_exec.id).unwrap();
    assert_eq!(runs.last().unwrap().error_text.as_deref(), Some("parent PR merged"));
}

#[test]
fn cancel_execution_opts_defaults_and_builder_match() {
    let default_opts = CancelExecutionOpts::default();
    let built_default = CancelExecutionOpts::builder().build();
    assert_eq!(default_opts.reason, None);
    assert!(!default_opts.queued_only);
    assert!(!default_opts.record_failure_reason);
    assert!(!default_opts.keep_work_item_schedulable);
    assert_eq!(default_opts.actor, StatusActor::Engine);
    assert_eq!(default_opts.peer_pid, None);

    assert_eq!(built_default.reason, default_opts.reason);
    assert_eq!(built_default.queued_only, default_opts.queued_only);
    assert_eq!(built_default.record_failure_reason, default_opts.record_failure_reason);
    assert_eq!(
        built_default.keep_work_item_schedulable,
        default_opts.keep_work_item_schedulable
    );
    assert_eq!(built_default.actor, default_opts.actor);
    assert_eq!(built_default.peer_pid, default_opts.peer_pid);

    let custom = CancelExecutionOpts::builder()
        .reason("operator stop")
        .queued_only(true)
        .record_failure_reason(true)
        .keep_work_item_schedulable(true)
        .actor(StatusActor::Human)
        .peer_pid(4242)
        .build();
    assert_eq!(custom.reason.as_deref(), Some("operator stop"));
    assert!(custom.queued_only);
    assert!(custom.record_failure_reason);
    assert!(custom.keep_work_item_schedulable);
    assert_eq!(custom.actor, StatusActor::Human);
    assert_eq!(custom.peer_pid, Some(4242));
}

#[test]
fn resume_allocation_preserves_recovery_timing_with_and_without_provider() {
    use boss_engine_driver::{ProviderLimitKind, ProviderLimitSignal};
    for (provider, exhausted) in [(false, false), (false, true), (true, false), (true, true)] {
        let (_dir, db) = open_db();
        let execution = ready_execution(&db);
        let observed = boss_engine_utils::epoch_time::now_epoch_secs();
        let signal = ProviderLimitSignal {
            kind: if exhausted {
                ProviderLimitKind::QuotaExhausted
            } else {
                ProviderLimitKind::RateLimit
            },
            provider_message: "quota exhausted".into(),
            reset_epoch_s: if exhausted { Some(observed + 3600) } else { None },
            retry_after_secs: if exhausted { None } else { Some(8) },
        };
        // Both routes must preserve their own retry timing even when allocation waits.
        db.record_driver_exhaustion("claude", &execution.id, &signal, observed)
            .unwrap();
        let successor = if provider {
            db.requeue_provider_limit(&execution.id, "claude", &signal, observed, "quota exhausted")
                .unwrap()
                .successor()
                .unwrap()
        } else {
            db.request_resume_execution(&execution.id, 1, observed + 60, "transient failure")
                .unwrap()
                .unwrap()
        };
        let source: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
                [&successor.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            source.as_deref(),
            Some(if !provider {
                "failure_backoff"
            } else if exhausted {
                "driver_quota"
            } else {
                "provider_rate_limit"
            })
        );
        let expected_deadline = observed
            + if !provider {
                60
            } else if exhausted {
                3600
            } else {
                8
            };
        assert_eq!(
            successor.dispatch_not_before.as_deref(),
            Some(expected_deadline.to_string().as_str())
        );
        assert_eq!(successor.dispatch_wait_reason.is_some(), provider);
        let decision = db.get_execution_driver_decision(&successor.id).unwrap().unwrap();
        assert_eq!(decision.driver.is_none(), exhausted);
        assert_eq!(successor.driver, decision.driver);
        if !exhausted {
            assert_eq!(successor.driver.as_deref(), Some("claude"));
        }
    }
}
