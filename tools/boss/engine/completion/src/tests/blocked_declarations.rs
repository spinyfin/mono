//! A worker that cannot finish says so, and the engine acts on it: the run is
//! recorded as blocked, its slot is released, and nothing is left waiting on an
//! event that already happened.

use super::*;
use boss_protocol::{ProposalKind, ProposalState, StopReason, WorkerEvent};

const PR: &str = "https://github.com/spinyfin/mono/pull/5642";
const BLOCKER_PR: &str = "https://github.com/spinyfin/mono/pull/5675";

fn propose(
    db: &WorkDb,
    execution_id: &str,
    work_item_id: &str,
    kind: ProposalKind,
    payload: &str,
    key: &str,
) -> boss_protocol::WorkerProposal {
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id,
        work_item_id,
        kind,
        payload_json: payload,
        idempotency_key: key,
    })
    .unwrap()
    .unwrap()
    .proposal
}

fn chore(db: &WorkDb, id: &str) -> crate::work::Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Chore(task) | WorkItem::Task(task) => task,
        other => panic!("expected a task row, got {other:?}"),
    }
}

/// The harness with the shipped flag defaults, including the live completion
/// protocol that [`TestHarness::new`] leaves off.
fn shipped_harness(db: &Arc<WorkDb>, workspace: &Path) -> TestHarness {
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.join("feature-flags.toml"),
    ));
    let mut harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    harness.handler = harness.handler.with_feature_flags(flags);
    harness
}

/// Turn `revision` into the fix for a merge-queue rejection, which is what
/// puts the CI verification gate on its declarations.
fn add_merge_queue_failure(db: &WorkDb, product_id: &str, revision_id: &str) {
    let attempt = db
        .insert_ci_remediation_with_queue_base(
            crate::work::CiRemediationInsertInput {
                product_id: product_id.to_owned(),
                work_item_id: revision_id.to_owned(),
                pr_url: PR.into(),
                pr_number: 5642,
                head_branch: "feature".into(),
                head_sha_at_trigger: "b".repeat(40),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: r#"[{"name":"bazel-build-test","target_url":""}]"#.into(),
                failure_kind: "merge_queue_rebounce".into(),
                before_commit_sha: Some("c".repeat(40)),
            },
            Some(&"d".repeat(40)),
        )
        .unwrap()
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, revision_id)
        .unwrap();
}

#[tokio::test]
async fn a_merge_queue_fix_blocked_on_another_pr_waits_for_it_and_resumes_when_it_merges() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, revision_id, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    add_merge_queue_failure(&db, &product_id, &revision_id);
    let owner = create_test_chore_manual(&db, product_id.clone(), "Fix the test that fails on main");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![owner.id, BLOCKER_PR],
        )
        .unwrap();

    // Claiming the repair without verification is still refused.
    let delivered = propose(
        &db,
        &execution_id,
        &revision_id,
        ProposalKind::RunDone,
        r#"{"outcome":"delivered","summary":"Fixed."}"#,
        "delivered",
    );
    assert_eq!(delivered.state, ProposalState::Rejected);
    assert!(
        delivered
            .decision_reason
            .unwrap()
            .contains("Merge-queue CI verification required")
    );

    let declaration = serde_json::json!({
        "outcome": "blocked",
        "summary": "The failing test also fails on main; the fix is already open.",
        "question": {
            "answer_type": {"kind": "link_prerequisite_task", "existing_pr": BLOCKER_PR},
            "explanation": "The fix is already in review."
        }
    });
    let blocked = propose(
        &db,
        &execution_id,
        &revision_id,
        ProposalKind::RunDone,
        &declaration.to_string(),
        "blocked",
    );
    assert_eq!(blocked.state, ProposalState::Applied, "{:?}", blocked.decision_reason);

    // Accepting the declaration finishes the run; the app does this at submit.
    let TestHarness {
        handler, probes, cube, ..
    } = shipped_harness(&db, workspace.path());
    handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Blocked)
        .await;

    assert!(!db.get_execution(&execution_id).unwrap().status.is_live());
    assert_eq!(cube.release_calls.lock().await.len(), 1, "the slot's lease is released");
    assert!(probes.snapshot().is_empty());
    let waiting = chore(&db, &revision_id);
    assert_eq!(waiting.status, TaskStatus::Blocked);
    assert!(waiting.operator_question.is_some(), "the card says what it waits for");
    assert!(!db.try_unblock_dependency_if_resolved(&revision_id).unwrap());

    // The other PR merges, with nobody having answered anything.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&owner.id])
        .unwrap();
    let candidates = db.list_dependency_blocked_candidates().unwrap();
    assert!(
        candidates.iter().any(|(id, _)| id == &revision_id),
        "the sweep must nominate the waiting item: {candidates:?}"
    );
    assert!(db.try_unblock_dependency_if_resolved(&revision_id).unwrap());
    let resumed = chore(&db, &revision_id);
    assert_ne!(resumed.status, TaskStatus::Blocked);
    assert_eq!(resumed.blocked_reason, None);
}

#[tokio::test]
async fn a_reported_blocker_is_recorded_when_the_turn_ends() {
    for coordinator in [false, true] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
        propose(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            r#"{"reason":"the fix this needs is in another open PR"}"#,
            "blocked",
        );
        let TestHarness {
            handler, probes, cube, ..
        } = shipped_harness(&db, workspace.path());
        handler
            .feature_flags
            .set("background_coordinator", coordinator)
            .unwrap();

        let outcome = handler.on_stop(&execution_id).await;

        assert!(
            matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
            "got {outcome:?}"
        );
        let execution = db.get_execution(&execution_id).unwrap();
        assert!(!execution.status.is_live());
        assert!(execution.last_error.unwrap().contains("in another open PR"));
        assert_eq!(cube.release_calls.lock().await.len(), 1);
        assert!(probes.snapshot().is_empty());
        let task = chore(&db, &chore_id);
        assert_eq!(task.status, TaskStatus::Blocked, "coordinator={coordinator}");
        assert!(task.blocked_reason.is_some(), "coordinator={coordinator}");
        assert_eq!(
            !db.list_gatekeeper_events_for_item(&chore_id).unwrap().is_empty(),
            coordinator,
            "the coordinator, when on, is handed the blocker"
        );
    }
}

/// Nothing sends another Stop and the engine has restarted, so only the
/// recorded signal is left to find the run by.
#[tokio::test]
async fn an_unanswered_signal_is_escalated_at_the_limit_even_after_a_restart() {
    for (kind, payload) in [
        (ProposalKind::Blocked, r#"{"reason":"cannot continue"}"#),
        (
            ProposalKind::EffortEscalation,
            r#"{"requested_level":"large","reason":"multi-subsystem race"}"#,
        ),
    ] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
        if kind == ProposalKind::EffortEscalation {
            as_ci_remediation_run(&db, &execution_id, PR);
        }
        propose(&db, &execution_id, &chore_id, kind, payload, "signal");
        let TestHarness { handler, cube, .. } = shipped_harness(&db, workspace.path());

        assert!(handler.pending_background_nudge_execution_ids().contains(&execution_id));
        assert_eq!(handler.recheck_background_nudge(&execution_id).await, None, "{kind:?}");
        assert!(db.get_execution(&execution_id).unwrap().status.is_live());

        let handler = handler.with_worker_signal_hold_limit_secs(0);
        let outcome = handler.recheck_background_nudge(&execution_id).await;

        assert!(
            matches!(outcome, Some(StopOutcome::RunDoneDeclaredWithoutDelivery { .. })),
            "{kind:?}: got {outcome:?}"
        );
        assert!(!db.get_execution(&execution_id).unwrap().status.is_live());
        assert_eq!(chore(&db, &chore_id).status, TaskStatus::Blocked, "{kind:?}");
        assert_eq!(cube.release_calls.lock().await.len(), 1);
        assert!(!handler.pending_background_nudge_execution_ids().contains(&execution_id));
        assert!(open_signals(&db, &execution_id).is_empty(), "{kind:?}");
    }
}

fn open_signals(db: &WorkDb, execution_id: &str) -> Vec<String> {
    db.list_attention_items(execution_id)
        .unwrap()
        .into_iter()
        .filter(|item| {
            item.status != "resolved"
                && (item.kind == worker_escalation::WORKER_BLOCKED_ATTENTION_KIND
                    || item.kind == worker_escalation::WORKER_ESCALATION_ATTENTION_KIND)
        })
        .map(|item| item.kind)
        .collect()
}

/// Backdate every attention item, as if the signal had been waiting that long.
fn age_signals(db: &WorkDb, execution_id: &str, secs: i64) {
    let raised_at = boss_engine_utils::epoch_time::now_epoch_secs() - secs;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_attention_items SET created_at = ?2 WHERE execution_id = ?1",
            rusqlite::params![execution_id, raised_at.to_string()],
        )
        .unwrap();
}

#[tokio::test]
async fn time_waited_before_an_engine_restart_counts_toward_the_limit() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::Blocked,
        r#"{"reason":"cannot continue"}"#,
        "blocked",
    );
    age_signals(
        &db,
        &execution_id,
        crate::signal_hold::DEFAULT_WORKER_SIGNAL_HOLD_LIMIT_SECS,
    );

    // A newly built handler with the shipped limit.
    let TestHarness { handler, .. } = shipped_harness(&db, workspace.path());
    let outcome = handler.recheck_background_nudge(&execution_id).await;

    assert!(
        matches!(outcome, Some(StopOutcome::RunDoneDeclaredWithoutDelivery { .. })),
        "got {outcome:?}"
    );
}

#[tokio::test]
async fn a_tool_in_flight_protects_a_signalled_run_only_until_its_driver_goes_silent() {
    use boss_engine_live_worker_state::LiveWorkerStateRegistry;

    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::Blocked,
        r#"{"reason":"cannot continue"}"#,
        "blocked",
    );
    age_signals(&db, &execution_id, 2 * crate::run_done_backstop::STUCK_RUN_HORIZON_SECS);
    let live = Arc::new(LiveWorkerStateRegistry::new());
    live.register_spawn(1, &execution_id, "agy", 0, None);
    live.apply_event(
        1,
        &boss_protocol::WorkerEvent::PreToolUse {
            session_id: "s".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
        },
    );
    let TestHarness { handler, .. } = shipped_harness(&db, workspace.path());
    let handler = handler.with_live_worker_states(live.clone());

    assert_eq!(handler.recheck_background_nudge(&execution_id).await, None);
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());

    let silent_since =
        boss_engine_utils::epoch_time::now_epoch_secs() - crate::run_done_backstop::STUCK_RUN_HORIZON_SECS;
    live.set_declaration_activity_at_for_test(1, boss_engine_utils::iso8601::format_epoch_iso8601(silent_since));
    let outcome = handler.recheck_background_nudge(&execution_id).await;

    assert!(
        matches!(outcome, Some(StopOutcome::RunDoneDeclaredWithoutDelivery { .. })),
        "got {outcome:?}"
    );
    assert!(!db.get_execution(&execution_id).unwrap().status.is_live());
}

#[tokio::test]
async fn a_timed_out_escalation_says_what_was_asked_for() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    as_ci_remediation_run(&db, &execution_id, PR);
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::EffortEscalation,
        r#"{"requested_level":"large","reason":"multi-subsystem race"}"#,
        "escalation",
    );
    let TestHarness { handler, .. } = shipped_harness(&db, workspace.path());
    let handler = handler.with_worker_signal_hold_limit_secs(0);
    handler.feature_flags.set("background_coordinator", true).unwrap();

    handler.recheck_background_nudge(&execution_id).await;

    let expected = "effort escalation to `large`: multi-subsystem race";
    let detail = chore(&db, &chore_id).blocked_detail.unwrap_or_default();
    assert!(detail.contains(expected), "{detail}");
    let events = db.list_gatekeeper_events_for_item(&chore_id).unwrap();
    let handoff = events
        .iter()
        .find(|event| event.trigger_kind == boss_protocol::GatekeeperTriggerKind::DeclaredBlocked)
        .expect("the coordinator is handed the blocker");
    assert!(handoff.original_payload_json.contains(expected), "{handoff:?}");
}

/// A published PR takes precedence over an open blocker from the same primary run.
#[tokio::test]
async fn a_stale_blocker_does_not_override_a_branch_verified_pr() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::Blocked,
        r#"{"reason":"the fix this needs is in another open PR"}"#,
        "blocked",
    );
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::PrCreated,
        &serde_json::json!({"pr_url": PR}).to_string(),
        "pr-created",
    );
    age_blocker(&db, &execution_id);
    let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
    staged.record_if_unset(&execution_id, PR);
    staged.mark_branch_verified(&execution_id, PR);
    let live = Arc::new(crate::live_worker_state::LiveWorkerStateRegistry::new());
    live.register_spawn(1, &execution_id, "agy", 0, None);
    live.apply_event(
        1,
        &WorkerEvent::Stop {
            session_id: "s".into(),
            stop_reason: StopReason::Completed,
            stop_hook_active: false,
        },
    );
    let TestHarness { handler, cube, .. } = shipped_harness(&db, workspace.path());
    let handler = handler
        .with_staged_pr_urls(staged)
        .with_live_worker_states(live)
        .with_max_review_cycles(0)
        .with_branch_verifier(StubBranchVerifier::ok(&expected_branch_name(
            &execution_id,
            &BranchNaming::BossExecPrefix,
            None,
        )));

    let stop = handler.on_stop(&execution_id).await;
    assert!(
        matches!(stop, StopOutcome::AwaitingRunDoneDeclaration { .. }),
        "Stop must keep the published PR on the declaration backstop rather than settling the stale blocker; got {stop:?}"
    );
    let recheck = handler.recheck_background_nudge(&execution_id).await;
    assert!(
        !matches!(recheck, Some(StopOutcome::RunDoneDeclaredWithoutDelivery { .. })),
        "recheck at a turn boundary must not settle the leftover blocker; got {recheck:?}"
    );
    assert_ne!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
    assert_ne!(chore(&db, &chore_id).status, TaskStatus::Blocked);

    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::RunDone,
        r#"{"outcome":"delivered","summary":"Published."}"#,
        "done",
    );
    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(
            outcome,
            StopOutcome::ReviewerEnqueued { ref pr_url } | StopOutcome::PrDetected { ref pr_url } if pr_url == PR
        ),
        "a delivered declaration must still finalize the published PR; got {outcome:?}"
    );
    let execution = db.get_execution(&execution_id).unwrap();
    assert_ne!(execution.status, ExecutionStatus::Failed);
    let task = chore(&db, &chore_id);
    assert_ne!(task.status, TaskStatus::Blocked);
    assert_eq!(task.pr_url.as_deref(), Some(PR));
    assert_eq!(cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}

#[tokio::test]
async fn an_unassociated_pr_created_url_does_not_override_a_blocker() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::Blocked,
        r#"{"reason":"cannot continue"}"#,
        "blocked",
    );
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::PrCreated,
        &serde_json::json!({"pr_url": PR}).to_string(),
        "pr-created",
    );
    age_blocker(&db, &execution_id);
    let live = Arc::new(crate::live_worker_state::LiveWorkerStateRegistry::new());
    live.register_spawn(1, &execution_id, "agy", 0, None);
    live.apply_event(
        1,
        &WorkerEvent::Stop {
            session_id: "s".into(),
            stop_reason: StopReason::Completed,
            stop_hook_active: false,
        },
    );
    let TestHarness { handler, .. } = shipped_harness(&db, workspace.path());
    let handler = handler
        .with_live_worker_states(live)
        .with_branch_verifier(StubBranchVerifier::ok("someone-elses-branch"));

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
        "a URL the finalizer would reject must not suppress blocker settlement; got {outcome:?}"
    );
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
    assert_eq!(chore(&db, &chore_id).status, TaskStatus::Blocked);
}

#[tokio::test]
async fn an_open_blocker_never_completes_a_run_as_delivered() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, revision_id, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    propose(
        &db,
        &execution_id,
        &revision_id,
        ProposalKind::Blocked,
        r#"{"reason":"cannot continue"}"#,
        "blocked",
    );
    let TestHarness { handler, .. } = shipped_harness(&db, workspace.path());

    handler.on_stop(&execution_id).await;

    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
    assert_eq!(chore(&db, &revision_id).status, TaskStatus::Blocked);
}

#[tokio::test]
async fn the_kill_switch_restores_the_unbounded_hold() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::Blocked,
        r#"{"reason":"cannot continue"}"#,
        "blocked",
    );
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::PrCreated,
        &serde_json::json!({"pr_url": PR}).to_string(),
        "pr-created",
    );
    age_blocker(&db, &execution_id);
    let TestHarness { handler, .. } = shipped_harness(&db, workspace.path());
    let handler = handler.with_worker_signal_hold_limit_secs(0);
    handler
        .feature_flags
        .set(boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG, false)
        .unwrap();

    let outcome = handler.on_stop(&execution_id).await;

    assert!(
        matches!(outcome, StopOutcome::EscalationPending { .. }),
        "got {outcome:?}"
    );
    assert!(handler.pending_background_nudge_execution_ids().is_empty());
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
}

// Separate timestamps make ordering deterministic without sleeping or racing
// the epoch-second clock used by durable proposals and attention items.
fn age_blocker(db: &WorkDb, execution_id: &str) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_attention_items SET created_at = '1' WHERE execution_id = ?1 AND kind = ?2",
        rusqlite::params![execution_id, worker_escalation::WORKER_BLOCKED_ATTENTION_KIND],
    )
    .unwrap();
    conn.execute(
        "UPDATE worker_proposals SET created_at = '1' WHERE execution_id = ?1 AND kind = 'blocked'",
        [execution_id],
    )
    .unwrap();
}

#[tokio::test]
async fn a_blocker_reported_after_publication_still_settles_as_blocked() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::PrCreated,
        &serde_json::json!({"pr_url": PR}).to_string(),
        "pr-created",
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE worker_proposals SET created_at = '1' WHERE execution_id = ?1",
            [&execution_id],
        )
        .unwrap();
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::Blocked,
        r#"{"reason":"CI cannot be repaired"}"#,
        "blocked",
    );
    let TestHarness { handler, .. } = shipped_harness(&db, workspace.path());
    let handler = handler.with_branch_verifier(StubBranchVerifier::ok(&expected_branch_name(
        &execution_id,
        &BranchNaming::BossExecPrefix,
        None,
    )));
    assert!(
        handler
            .unresolved_worker_signal_reason(&db.get_execution(&execution_id).unwrap())
            .is_some()
    );
    assert!(matches!(
        handler.on_stop(&execution_id).await,
        StopOutcome::RunDoneDeclaredWithoutDelivery { .. }
    ));
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
    assert_eq!(chore(&db, &chore_id).status, TaskStatus::Blocked);
}

#[tokio::test]
async fn verified_delivery_drops_only_the_old_blocker_while_escalation_holds() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::Blocked,
        r#"{"reason":"old problem"}"#,
        "blocked",
    );
    age_blocker(&db, &execution_id);
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::PrCreated,
        &serde_json::json!({"pr_url": PR}).to_string(),
        "pr-created",
    );
    as_ci_remediation_run(&db, &execution_id, PR);
    propose(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::EffortEscalation,
        r#"{"requested_level":"large","reason":"needs attention"}"#,
        "escalation",
    );
    // Back to the chore run whose delivery is under test; the item stays open.
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET kind = 'chore_implementation' WHERE id = ?1",
        [&execution_id],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET pr_url = NULL WHERE id = ?1", [&chore_id])
        .unwrap();
    drop(conn);
    let TestHarness { handler, .. } = shipped_harness(&db, workspace.path());
    let handler = handler.with_branch_verifier(StubBranchVerifier::ok(&expected_branch_name(
        &execution_id,
        &BranchNaming::BossExecPrefix,
        None,
    )));
    assert!(matches!(
        handler.on_stop(&execution_id).await,
        StopOutcome::EscalationPending { .. }
    ));
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    let handler = handler.with_worker_signal_hold_limit_secs(0);
    assert!(
        handler
            .settle_worker_signal(&db.get_execution(&execution_id).unwrap(), true)
            .await
            .is_some(),
        "the escalation still has its bounded hold"
    );
}

#[tokio::test]
async fn association_verdict_controls_the_sync_blocker_veto() {
    for verdict in ["associated", "unassociated", "error"] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
        propose(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            r#"{"reason":"old problem"}"#,
            "blocked",
        );
        age_blocker(&db, &execution_id);
        propose(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::PrCreated,
            &serde_json::json!({"pr_url": PR}).to_string(),
            "pr-created",
        );
        let verifier = match verdict {
            "associated" => StubBranchVerifier::ok(&expected_branch_name(
                &execution_id,
                &BranchNaming::BossExecPrefix,
                None,
            )),
            "unassociated" => StubBranchVerifier::ok("someone-elses-branch"),
            _ => StubBranchVerifier::err("GitHub temporarily unavailable"),
        };
        let TestHarness { handler, .. } = shipped_harness(&db, workspace.path());
        let handler = handler
            .with_branch_verifier(verifier)
            .with_worker_signal_hold_limit_secs(i64::MAX);
        let execution = db.get_execution(&execution_id).unwrap();
        assert!(
            handler.unresolved_worker_signal_reason(&execution).is_some(),
            "unverified reports cannot lift a veto"
        );
        assert!(handler.settle_worker_signal(&execution, false).await.is_none());
        assert_eq!(
            handler.unresolved_worker_signal_reason(&execution).is_none(),
            verdict == "associated"
        );
        if verdict == "associated" {
            handler
                .feature_flags
                .set(boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG, false)
                .unwrap();
            assert!(
                handler.unresolved_worker_signal_reason(&execution).is_some(),
                "flag off restores the hold even with cached verification"
            );
            handler
                .feature_flags
                .set(boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG, true)
                .unwrap();
            propose(
                &db,
                &execution_id,
                &chore_id,
                ProposalKind::Blocked,
                r#"{"reason":"new problem after publication"}"#,
                "new-blocker",
            );
            assert!(
                handler.unresolved_worker_signal_reason(&execution).is_some(),
                "cached verification must not override a newer blocker"
            );
        }
        if verdict == "error" {
            assert!(handler.settle_worker_signal(&execution, true).await.is_none());
            assert!(matches!(
                handler.on_stop(&execution_id).await,
                StopOutcome::EscalationPending { .. }
            ));
            assert!(db.get_execution(&execution_id).unwrap().status.is_live());
            assert_ne!(chore(&db, &chore_id).status, TaskStatus::Blocked);
        }
    }
}
