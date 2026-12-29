//! Rollback regression for an old worker that opened its PR, wrote the PR-URL artifact and
//! went quiet without declaring done, on a driver that never reported the turn
//! boundary the completion question waits for.

use super::nudge_delivery::HandClock;
use super::*;
use crate::nudge_breaker::NUDGE_DELIVERY_DEADLINE;
use crate::run_done_backstop::STUCK_RUN_HORIZON_SECS;

use boss_protocol::{ExecutionStatus, WorkerEvent};

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/7001";

/// The incident shape on `agy`: `cube pr create` opened the PR and the worker
/// wrote `pr-url.json`. Its last command outlived the tool's wait and became a
/// background task, so that call's `PreToolUse` is still unbalanced, and the
/// parent's `Stop{fullyIdle:false}` never reached the engine as a boundary. The
/// worker then sits at its prompt without running `boss propose done`.
struct StuckRun {
    harness: TestHarness,
    clock: HandClock,
    chore_id: String,
    execution_id: String,
    _dirs: [TempDir; 4],
}

fn stuck_agy_run(stuck_run_backstop: bool) -> StuckRun {
    let workspace = tempdir().unwrap();
    let (db_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    let out_dir = tempdir().unwrap();
    std::fs::write(
        crate::structured_output::path_for(
            out_dir.path(),
            &execution_id,
            crate::structured_output::StructuredOutputKind::PrUrl,
        ),
        serde_json::json!({ "pr_url": PR_URL }).to_string(),
    )
    .unwrap();
    let states = Arc::new(crate::live_worker_state::LiveWorkerStateRegistry::new());
    states.register_spawn(1, &execution_id, "agy", 42, None);
    states.apply_event(
        1,
        &WorkerEvent::PreToolUse {
            session_id: "parent".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": "gh pr checks 7001 --watch" }),
        },
    );
    let flags_dir = tempdir().unwrap();
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    // This historical incident exercises compatibility for a worker whose
    // prompt taught the artifact channel. Proposal-based liveness is covered
    // by run_done_backstop and run_done_close under the normal protocol.
    flags.set("proposal_only_pr_reports", false).unwrap();
    flags.set("worker_proposals", true).unwrap();
    flags.set("run_done_proposals_seam", true).unwrap();
    flags.set("run_done_stuck_run_backstop", stuck_run_backstop).unwrap();
    let clock = HandClock::new();
    let mut harness = TestHarness::new(db, StubPrDetector::ok(None));
    harness.handler = harness
        .handler
        .with_structured_output_dir(out_dir.path().to_path_buf())
        .with_live_worker_states(states)
        .with_feature_flags(flags)
        .with_now_fn(clock.now_fn())
        .with_branch_verifier(StubBranchVerifier::ok(&expected_branch_name(
            &execution_id,
            &BranchNaming::BossExecPrefix,
            None,
        )));
    StuckRun {
        harness,
        clock,
        chore_id,
        execution_id,
        _dirs: [workspace, db_dir, out_dir, flags_dir],
    }
}

impl StuckRun {
    fn db(&self) -> &WorkDb {
        &self.harness.handler.work_db
    }

    fn states(&self) -> &crate::live_worker_state::LiveWorkerStateRegistry {
        self.harness
            .handler
            .live_worker_states
            .as_deref()
            .expect("live states are wired")
    }

    /// No hook from the driver for `secs`.
    fn silent_for(&self, secs: i64) {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        self.states()
            .set_declaration_activity_at_for_test(1, boss_engine_utils::iso8601::format_epoch_iso8601(now - secs));
    }

    /// One merge-poller pass, the only path that reaches a run with no Stop.
    async fn sweep(&self) -> StopOutcome {
        self.harness.handler.recheck_for_pr(&self.execution_id).await
    }

    fn undeclared_attention(&self) -> Vec<crate::work::WorkAttentionItem> {
        self.db()
            .list_attention_items(&self.execution_id)
            .unwrap()
            .into_iter()
            .filter(|item| item.kind == RUN_UNDECLARED_ATTENTION_KIND && item.status != "resolved")
            .collect()
    }

    fn status(&self) -> ExecutionStatus {
        self.db().get_execution(&self.execution_id).unwrap().status
    }

    fn assert_pr_not_bound(&self) {
        match self.db().get_work_item(&self.chore_id).unwrap() {
            WorkItem::Chore(task) => {
                assert_eq!(task.status, TaskStatus::Active);
                assert_eq!(task.pr_url, None, "the artifact is not a completion declaration");
            }
            other => panic!("expected chore, got {other:?}"),
        }
    }
}

/// The behaviour the kill switch restores: the question waits for a Stop that
/// never comes, so the run is held with no question, no strike and no signal.
#[tokio::test]
async fn with_the_switch_off_a_run_that_never_reports_a_boundary_is_held_silently() {
    let run = stuck_agy_run(false);
    run.silent_for(STUCK_RUN_HORIZON_SECS * 2);
    for _ in 0..5 {
        assert!(matches!(
            run.sweep().await,
            StopOutcome::AwaitingRunDoneDeclaration { .. }
        ));
        run.clock.advance(NUDGE_DELIVERY_DEADLINE);
    }
    assert!(run.harness.probes.snapshot().is_empty());
    assert_eq!(run.harness.probes.without_turn_boundary_asks(), 0);
    assert_eq!(run.harness.handler.nudge_breaker.counts(&run.execution_id), None);
    assert!(run.undeclared_attention().is_empty());
    assert_eq!(run.status(), ExecutionStatus::Running);
}

#[tokio::test]
async fn pr_artifact_then_silence_without_a_stop_is_asked_then_parked_visibly() {
    let run = stuck_agy_run(true);
    // Inside the bound an in-flight tool still holds the question.
    run.silent_for(STUCK_RUN_HORIZON_SECS - 60);
    assert!(matches!(
        run.sweep().await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert!(run.harness.probes.snapshot().is_empty());

    run.silent_for(STUCK_RUN_HORIZON_SECS + 1);
    let asked = run.sweep().await;
    assert!(
        matches!(asked, StopOutcome::AwaitingRunDoneDeclaration { ref reason } if reason.contains("no Stop")),
        "{asked:?}"
    );
    assert_eq!(run.harness.probes.without_turn_boundary_asks(), 1);
    let probes = run.harness.probes.snapshot();
    assert_eq!(probes.len(), 1);
    assert!(probes[0].1.contains("boss propose done"));
    assert_eq!(
        run.harness.handler.nudge_breaker.counts(&run.execution_id),
        Some((1, 1))
    );
    assert_eq!(run.status(), ExecutionStatus::Running);
    run.assert_pr_not_bound();

    // The worker is given the delivery deadline to answer; no second ask.
    run.clock
        .advance(NUDGE_DELIVERY_DEADLINE - std::time::Duration::from_secs(1));
    assert!(matches!(
        run.sweep().await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert_eq!(run.harness.probes.snapshot().len(), 1);
    assert!(run.undeclared_attention().is_empty());

    // Nothing came back from the driver: park with a visible attention,
    // keeping the lease and pane, and never as a completion.
    run.clock.advance(std::time::Duration::from_secs(1));
    assert!(matches!(run.sweep().await, StopOutcome::RunUndeclaredParked { .. }));
    let execution = run.db().get_execution(&run.execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::WaitingHuman);
    assert!(execution.finished_at.is_none());
    assert!(run.db().execution_run_undeclared(&run.execution_id).unwrap());
    assert_eq!(run.db().execution_run_done_outcome(&run.execution_id).unwrap(), None);
    let attention = run.undeclared_attention();
    assert_eq!(attention.len(), 1);
    assert_eq!(attention[0].title, "Worker went silent without declaring itself done");
    assert!(attention[0].body_markdown.contains("never reported a turn boundary"));
    assert!(run.harness.pane.calls.lock().await.is_empty());
    assert!(run.harness.cube.release_calls.lock().await.is_empty());
    run.assert_pr_not_bound();

    run.clock.advance(NUDGE_DELIVERY_DEADLINE);
    assert!(matches!(run.sweep().await, StopOutcome::RunUndeclaredParked { .. }));
    assert_eq!(run.harness.probes.snapshot().len(), 1);
    assert_eq!(run.undeclared_attention().len(), 1);
}

/// A worker that reacts to the question is working again, not stuck.
#[tokio::test]
async fn driver_activity_after_the_ask_holds_the_run_instead_of_parking_it() {
    let run = stuck_agy_run(true);
    run.silent_for(STUCK_RUN_HORIZON_SECS + 1);
    run.sweep().await;
    assert_eq!(run.harness.probes.snapshot().len(), 1);
    run.states().apply_event(
        1,
        &WorkerEvent::PostToolUse {
            session_id: "parent".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
            tool_response: serde_json::json!({}),
        },
    );
    run.clock.advance(NUDGE_DELIVERY_DEADLINE * 2);
    for _ in 0..3 {
        assert!(matches!(
            run.sweep().await,
            StopOutcome::AwaitingRunDoneDeclaration { .. }
        ));
    }
    assert_eq!(run.harness.probes.snapshot().len(), 1);
    assert!(run.undeclared_attention().is_empty());
    assert_eq!(run.status(), ExecutionStatus::Running);
}

/// No silent pass when the question cannot even be queued.
#[tokio::test]
async fn an_ask_that_cannot_be_delivered_still_ends_in_a_visible_park() {
    let run = stuck_agy_run(true);
    run.harness.probes.refuse_without_turn_boundary(true);
    run.silent_for(STUCK_RUN_HORIZON_SECS + 1);
    assert!(matches!(
        run.sweep().await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert_eq!(run.harness.probes.without_turn_boundary_asks(), 1);
    assert!(run.harness.probes.snapshot().is_empty());
    run.clock.advance(NUDGE_DELIVERY_DEADLINE);
    assert!(matches!(run.sweep().await, StopOutcome::RunUndeclaredParked { .. }));
    let attention = run.undeclared_attention();
    assert_eq!(attention.len(), 1);
    assert!(attention[0].body_markdown.contains("could not deliver"));
    assert_eq!(run.status(), ExecutionStatus::WaitingHuman);
}

/// A declared wait answers the question, with or without a boundary.
#[tokio::test]
async fn a_declared_wait_still_suppresses_the_ask_without_a_boundary() {
    let run = stuck_agy_run(true);
    run.silent_for(STUCK_RUN_HORIZON_SECS + 1);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    run.harness
        .handler
        .wait_registry
        .declare(&run.execution_id, "CI running".into(), None, 1800, now)
        .unwrap();
    assert!(matches!(run.sweep().await, StopOutcome::WorkerWaitPending { .. }));
    assert_eq!(run.harness.probes.without_turn_boundary_asks(), 0);
    assert_eq!(run.harness.handler.nudge_breaker.counts(&run.execution_id), None);
}

#[tokio::test]
async fn a_transient_queue_refusal_is_retried_without_spending_a_strike() {
    let run = stuck_agy_run(true);
    run.silent_for(STUCK_RUN_HORIZON_SECS + 1);
    run.harness.probes.refuse_without_turn_boundary(true);
    run.sweep().await;
    assert_eq!(
        run.harness.handler.nudge_breaker.counts(&run.execution_id),
        Some((0, 0))
    );
    run.harness.probes.refuse_without_turn_boundary(false);
    run.clock.advance(crate::nudge_breaker::MIN_RENUDGE_INTERVAL);
    run.sweep().await;
    assert_eq!(run.harness.probes.snapshot().len(), 1);
    assert_eq!(
        run.harness.handler.nudge_breaker.counts(&run.execution_id),
        Some((1, 1))
    );
    assert!(run.undeclared_attention().is_empty());
}

#[tokio::test]
async fn a_hold_forgets_an_old_ask_and_starts_a_fresh_deadline_when_lifted() {
    let run = stuck_agy_run(true);
    run.silent_for(STUCK_RUN_HORIZON_SECS + 1);
    run.sweep().await;
    run.harness
        .handler
        .hold_registry
        .hold(&run.execution_id, Some("inspection".into()), 0);
    run.clock.advance(NUDGE_DELIVERY_DEADLINE);
    assert!(matches!(run.sweep().await, StopOutcome::Held { .. }));
    run.harness.handler.hold_registry.release(&run.execution_id);
    assert!(matches!(
        run.sweep().await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert_eq!(run.harness.probes.snapshot().len(), 2);
    assert!(run.undeclared_attention().is_empty());
}

#[tokio::test]
async fn accepted_but_unconfirmed_ask_parks_as_undelivered_and_refunds_the_strike() {
    let run = stuck_agy_run(true);
    run.silent_for(STUCK_RUN_HORIZON_SECS + 1);
    run.sweep().await;
    run.harness.probes.set_delivery(NudgeDelivery::Pending {
        nudge_id: "unwritten-question".into(),
    });
    run.clock.advance(NUDGE_DELIVERY_DEADLINE);
    assert!(matches!(run.sweep().await, StopOutcome::RunUndeclaredParked { .. }));
    assert_eq!(
        run.harness.handler.nudge_breaker.counts(&run.execution_id),
        Some((0, 0))
    );
    let attention = run.undeclared_attention();
    assert!(attention[0].body_markdown.contains("never confirmed"));
    assert!(!attention[0].body_markdown.contains("driver sent nothing back"));
}

#[tokio::test]
async fn an_escalation_forgets_the_old_stuck_ask() {
    let run = stuck_agy_run(true);
    run.silent_for(STUCK_RUN_HORIZON_SECS + 1);
    run.sweep().await;
    // An effort-escalation hold still suppresses the stuck ask. A leftover
    // worker blocker on a run that already published its PR does not.
    run.db()
        .create_attention_item(boss_protocol::CreateAttentionItemInput {
            execution_id: Some(run.execution_id.clone()),
            work_item_id: None,
            kind: crate::worker_escalation::WORKER_ESCALATION_ATTENTION_KIND.into(),
            status: None,
            title: "External decision".into(),
            body_markdown: "Needs attention".into(),
            resolved_at: None,
        })
        .unwrap();
    run.clock.advance(NUDGE_DELIVERY_DEADLINE);
    assert!(matches!(run.sweep().await, StopOutcome::EscalationPending { .. }));
    run.db()
        .resolve_worker_signal_attentions_for_execution(&run.execution_id)
        .unwrap();
    assert!(matches!(
        run.sweep().await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert_eq!(run.harness.probes.snapshot().len(), 2);
    assert!(run.undeclared_attention().is_empty());
}

#[tokio::test]
async fn a_queued_ask_survives_the_next_pass_and_is_delivered_without_another_strike() {
    let run = stuck_agy_run(true);
    run.silent_for(STUCK_RUN_HORIZON_SECS + 1);
    run.harness.probes.set_delivery(NudgeDelivery::Pending {
        nudge_id: run.execution_id.clone(),
    });
    run.sweep().await;
    assert_eq!(
        run.harness.handler.nudge_breaker.counts(&run.execution_id),
        Some((1, 1))
    );
    assert!(matches!(
        run.harness.probes.nudge_delivery(&run.execution_id),
        NudgeDelivery::Pending { .. }
    ));
    run.clock.advance(std::time::Duration::from_secs(60));
    run.sweep().await;
    assert_eq!(
        run.harness.probes.deliver_calls.lock().unwrap().as_slice(),
        [run.execution_id.as_str()]
    );
    assert_eq!(
        run.harness.probes.nudge_delivery(&run.execution_id),
        NudgeDelivery::Settled
    );
    assert_eq!(run.harness.probes.snapshot().len(), 1);
    assert_eq!(
        run.harness.handler.nudge_breaker.counts(&run.execution_id),
        Some((1, 1))
    );
    run.clock.advance(NUDGE_DELIVERY_DEADLINE);
    assert!(matches!(run.sweep().await, StopOutcome::RunUndeclaredParked { .. }));
    assert!(
        run.undeclared_attention()[0]
            .body_markdown
            .contains("driver sent nothing back")
    );
    assert_eq!(
        run.harness.handler.nudge_breaker.counts(&run.execution_id),
        Some((1, 1))
    );
}
