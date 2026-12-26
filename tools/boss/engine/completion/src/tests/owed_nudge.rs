//! Nudges an idle worker is still owed: sent by the recurring recheck, with no
//! further Stop, including after an engine restart.

use super::*;

const WAITING: &str = "Waiting for the build to finish.";
const UNCONFIRMED_COMMAND: &str = "a command in this run has no confirmed result";

/// One turn made of several assistant messages, in order.
fn write_turn(db: &WorkDb, workspace: &Path, execution_id: &str, messages: &[&str]) {
    let jsonl: String = messages
        .iter()
        .map(|text| {
            let entry = serde_json::json!({
                "type": "assistant",
                "message": { "content": [{"type": "text", "text": text}] }
            });
            format!("{entry}\n")
        })
        .collect();
    let path = workspace.join(format!("transcript-{execution_id}.jsonl"));
    std::fs::write(&path, jsonl).unwrap();
    db.set_run_transcript_path_if_unset(execution_id, path.to_str().unwrap())
        .unwrap();
}

/// Leave the next no-changes-needed claim resting on an unconfirmed command.
fn claim_that_will_be_refused(db: &WorkDb, handler: &WorkerCompletionHandler, execution_id: &str) {
    declare_no_changes_needed(db, execution_id);
    handler
        .staged_unobserved_commands
        .record(execution_id, "bazel test //tools/boss/...");
}

fn held(execution_id: &str) -> Arc<crate::hold_registry::HoldRegistry> {
    let registry = Arc::new(crate::hold_registry::HoldRegistry::new());
    registry.hold(execution_id, Some("debugging by hand".to_owned()), 0);
    registry
}

fn refusal(execution_id: &str) -> [(String, String); 1] {
    [(
        execution_id.to_owned(),
        format!(
            "{}\n\nCalls with no confirmed result:\n- bazel test //tools/boss/...",
            refused_no_op_probe(UNCONFIRMED_COMMAND),
        ),
    )]
}

#[tokio::test]
async fn build_wait_wording_in_an_earlier_message_does_not_suppress_the_nudge() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    write_turn(
        &db,
        workspace.path(),
        &execution_id,
        &[WAITING, "The build passed. I have reported the result."],
    );
    let TestHarness { handler, probes, .. } = TestHarness::new(db, StubPrDetector::ok(None));

    assert_eq!(handler.on_stop(&execution_id).await, StopOutcome::AwaitingInput);
    assert_eq!(probes.snapshot(), [(execution_id, PROBE_NO_PR.to_owned())]);
}

#[tokio::test]
async fn build_wait_limit_expires_without_another_stop() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    write_turn(&db, workspace.path(), &execution_id, &["Started the build.", WAITING]);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));

    assert!(matches!(
        handler.on_stop(&execution_id).await,
        StopOutcome::BuildWaitPending { .. }
    ));
    assert_eq!(
        handler.pending_background_nudge_execution_ids(),
        [execution_id.as_str()]
    );
    assert!(matches!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::BuildWaitPending { .. })
    ));
    assert!(
        probes.snapshot().is_empty(),
        "within the limit: {:?}",
        probes.snapshot()
    );

    let handler = handler.with_build_wait_horizon_secs(0);
    assert_eq!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::AwaitingInput)
    );
    assert_eq!(probes.snapshot(), [(execution_id.clone(), PROBE_NO_PR.to_owned())]);

    // Delivered: the recorded wait is retired on the next pass.
    handler.recheck_background_nudge(&execution_id).await;
    assert_eq!(db.owed_nudge(&execution_id).unwrap(), None);
}

#[tokio::test]
async fn build_wait_survives_an_engine_restart_and_keeps_its_first_sighting() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    write_turn(&db, workspace.path(), &execution_id, &[WAITING]);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    handler.on_stop(&execution_id).await;
    drop(handler);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    assert_eq!(
        handler.pending_background_nudge_execution_ids(),
        [execution_id.as_str()]
    );
    assert!(matches!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::BuildWaitPending { .. })
    ));
    assert!(probes.snapshot().is_empty());
    drop(handler);

    // Age the wait past the limit while "down": the next engine measures from
    // the recorded first sighting, not from its own start.
    let mut nudge = db.owed_nudge(&execution_id).unwrap().unwrap();
    nudge.build_wait_since_epoch = nudge
        .build_wait_since_epoch
        .map(|since| since - crate::build_wait_tracker::DEFAULT_BUILD_WAIT_HORIZON_SECS);
    db.upsert_owed_nudge(&nudge).unwrap();

    let TestHarness { handler, probes, .. } = TestHarness::new(db, StubPrDetector::ok(None));
    assert_eq!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::AwaitingInput)
    );
    assert_eq!(probes.snapshot(), [(execution_id, PROBE_NO_PR.to_owned())]);
}

#[tokio::test]
async fn refused_declaration_is_reported_despite_build_wait_wording_and_background_children() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    write_turn(&db, workspace.path(), &execution_id, &[WAITING]);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_background_activity_probe(Arc::new(FixedDescendantProbe(2)));
    claim_that_will_be_refused(&db, &handler, &execution_id);

    assert_eq!(handler.on_stop(&execution_id).await, StopOutcome::AwaitingInput);
    assert_eq!(probes.snapshot(), refusal(&execution_id));
}

#[tokio::test]
async fn held_refusal_is_sent_after_an_engine_restart() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_hold_registry(held(&execution_id));
    claim_that_will_be_refused(&db, &handler, &execution_id);
    assert!(matches!(handler.on_stop(&execution_id).await, StopOutcome::Held { .. }));
    assert!(probes.snapshot().is_empty());
    drop(handler);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    assert_eq!(
        handler.pending_background_nudge_execution_ids(),
        [execution_id.as_str()]
    );
    assert_eq!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::AwaitingInput)
    );
    assert_eq!(probes.snapshot(), refusal(&execution_id));
}

#[tokio::test]
async fn held_refusal_replaces_the_next_stops_generic_nudge() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let registry = held(&execution_id);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_hold_registry(registry.clone());
    claim_that_will_be_refused(&db, &handler, &execution_id);
    handler.on_stop(&execution_id).await;
    registry.release(&execution_id);
    write_turn(&db, workspace.path(), &execution_id, &[WAITING]);

    assert_eq!(handler.on_stop(&execution_id).await, StopOutcome::AwaitingInput);
    assert_eq!(probes.snapshot(), refusal(&execution_id));
}

#[tokio::test]
async fn refusal_that_never_arrived_is_sent_again() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    claim_that_will_be_refused(&db, &handler, &execution_id);
    handler.on_stop(&execution_id).await;
    probes.set_delivery(NudgeDelivery::Withdrawn {
        nudge_id: "nudge".to_owned(),
    });

    handler.recheck_background_nudge(&execution_id).await;
    let sent = probes.snapshot();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1], refusal(&execution_id)[0]);
}

#[tokio::test]
async fn held_refusal_is_dropped_once_the_worker_declares_again() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let registry = held(&execution_id);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_hold_registry(registry.clone());
    claim_that_will_be_refused(&db, &handler, &execution_id);
    handler.on_stop(&execution_id).await;
    registry.release(&execution_id);
    declare_no_changes_needed(&db, &execution_id);

    assert_eq!(handler.recheck_background_nudge(&execution_id).await, None);
    assert!(probes.snapshot().is_empty());
    assert_eq!(db.owed_nudge(&execution_id).unwrap(), None);
}

#[tokio::test]
async fn flag_off_leaves_a_build_wait_unrecorded() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    write_turn(&db, workspace.path(), &execution_id, &[WAITING, "Still going."]);
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("flags.toml"),
    ));
    flags.set("stranded_nudge_recovery", false).unwrap();
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_feature_flags(flags);

    assert!(matches!(
        handler.on_stop(&execution_id).await,
        StopOutcome::BuildWaitPending { .. }
    ));
    assert!(handler.pending_background_nudge_execution_ids().is_empty());
    assert_eq!(db.owed_nudge(&execution_id).unwrap(), None);
}

/// Run status is live and nothing has been sent.
fn assert_waiting_quietly(db: &WorkDb, probes: &RecordingProbeQueuer, execution_id: &str) {
    assert!(probes.snapshot().is_empty(), "{:?}", probes.snapshot());
    assert!(db.get_execution(execution_id).unwrap().status.is_live());
}

#[tokio::test]
async fn a_running_build_holds_a_final_message_wait_until_it_ends() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    write_turn(&db, workspace.path(), &execution_id, &["Started the build.", WAITING]);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_background_activity_probe(Arc::new(FixedDescendantProbe(1)));

    assert!(matches!(
        handler.on_stop(&execution_id).await,
        StopOutcome::BuildWaitPending { .. }
    ));
    assert_waiting_quietly(&db, &probes, &execution_id);
    assert!(matches!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::BuildWaitPending { .. })
    ));
    assert_waiting_quietly(&db, &probes, &execution_id);

    // Past the wording's limit, the build that is still running holds on.
    let handler = handler.with_build_wait_horizon_secs(0);
    assert!(matches!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::BackgroundChildrenPending { .. })
    ));
    assert_waiting_quietly(&db, &probes, &execution_id);

    // The build ends and the worker says nothing more.
    let handler = handler.with_background_activity_probe(Arc::new(FixedDescendantProbe(0)));
    assert_eq!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::AwaitingInput)
    );
    assert_eq!(probes.snapshot(), [(execution_id, PROBE_NO_PR.to_owned())]);
}

#[tokio::test]
async fn released_refusal_is_sent_by_the_sweep_despite_background_children() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let registry = held(&execution_id);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_hold_registry(registry.clone())
        .with_background_activity_probe(Arc::new(FixedDescendantProbe(2)));
    claim_that_will_be_refused(&db, &handler, &execution_id);
    assert!(matches!(handler.on_stop(&execution_id).await, StopOutcome::Held { .. }));
    registry.release(&execution_id);

    assert_eq!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::AwaitingInput)
    );
    assert_eq!(probes.snapshot(), refusal(&execution_id));
}

#[tokio::test]
async fn restarted_refusal_is_sent_despite_background_children() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_hold_registry(held(&execution_id));
    claim_that_will_be_refused(&db, &handler, &execution_id);
    handler.on_stop(&execution_id).await;
    drop(handler);

    let TestHarness { handler, probes, .. } = TestHarness::new(db, StubPrDetector::ok(None));
    let handler = handler.with_background_activity_probe(Arc::new(FixedDescendantProbe(2)));
    assert_eq!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::AwaitingInput)
    );
    assert_eq!(probes.snapshot(), refusal(&execution_id));
}

#[tokio::test]
async fn delivered_proposal_observation_nudge_leaves_the_refusal_owed() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let registry = held(&execution_id);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_hold_registry(registry.clone());
    claim_that_will_be_refused(&db, &handler, &execution_id);
    handler.on_stop(&execution_id).await;
    registry.release(&execution_id);

    handler
        .staged_unobserved_commands
        .record(&execution_id, "boss propose done --outcome delivered");
    assert_eq!(handler.on_stop(&execution_id).await, StopOutcome::AwaitingInput);
    let sent = probes.snapshot();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_ne!(sent[0], refusal(&execution_id)[0]);

    // The queuer reports that nudge delivered, which says nothing of the refusal.
    assert_eq!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::AwaitingInput)
    );
    let sent = probes.snapshot();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1], refusal(&execution_id)[0]);
}

#[tokio::test]
async fn turning_the_flag_off_drops_a_wait_already_on_the_sweep() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    write_turn(&db, workspace.path(), &execution_id, &[WAITING]);
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("flags.toml"),
    ));
    flags.set("stranded_nudge_recovery", true).unwrap();
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_feature_flags(flags.clone());
    handler.on_stop(&execution_id).await;
    assert_eq!(
        handler.pending_background_nudge_execution_ids(),
        [execution_id.as_str()]
    );

    flags.set("stranded_nudge_recovery", false).unwrap();
    let handler = handler.with_build_wait_horizon_secs(0);
    assert_eq!(handler.recheck_background_nudge(&execution_id).await, None);
    assert!(handler.pending_background_nudge_execution_ids().is_empty());
    assert!(probes.snapshot().is_empty());
}

#[tokio::test]
async fn build_wait_survives_the_done_report_already_in_force_when_it_was_held() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    write_turn(&db, workspace.path(), &execution_id, &[WAITING]);
    declare_no_changes_needed(&db, &execution_id);
    let execution = db.get_execution(&execution_id).unwrap();
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));

    let outcome = handler
        .nudge_or_park(
            &execution,
            PROBE_NO_PR,
            NO_PR_FINGERPRINT,
            None,
            StopOutcome::AwaitingInput,
        )
        .await;
    assert!(matches!(outcome, StopOutcome::BuildWaitPending { .. }), "{outcome:?}");

    let handler = handler.with_build_wait_horizon_secs(0);
    assert_eq!(
        handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::AwaitingInput)
    );
    assert_eq!(probes.snapshot(), [(execution_id, PROBE_NO_PR.to_owned())]);
}

#[tokio::test]
async fn dirty_workspace_no_op_report_is_refused_with_a_reason() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    write_turn(&db, workspace.path(), &execution_id, &[WAITING]);
    declare_no_changes_needed(&db, &execution_id);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_workspace_diff_verifier(StubWorkspaceDiffVerifier::dirty())
        .with_background_activity_probe(Arc::new(FixedDescendantProbe(2)));
    let expected = [(
        execution_id.clone(),
        refused_no_op_probe("the workspace still contains uncommitted or unpublished changes"),
    )];

    assert_eq!(handler.on_stop(&execution_id).await, StopOutcome::AwaitingInput);
    assert_eq!(probes.snapshot(), expected);
    assert_eq!(db.execution_run_done_outcome(&execution_id).unwrap(), None);

    // Still owed: a prompt that never arrives is sent again by the sweep.
    probes.set_delivery(NudgeDelivery::Withdrawn {
        nudge_id: "nudge".to_owned(),
    });
    let handler = handler.with_build_wait_horizon_secs(0);
    handler.recheck_background_nudge(&execution_id).await;
    let sent = probes.snapshot();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1], expected[0]);
}

#[tokio::test]
async fn a_later_different_nudge_retires_the_build_wait_nudge() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    write_turn(&db, workspace.path(), &execution_id, &[WAITING]);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    assert!(matches!(
        handler.on_stop(&execution_id).await,
        StopOutcome::BuildWaitPending { .. }
    ));

    write_turn(&db, workspace.path(), &execution_id, &["The build passed."]);
    let execution = db.get_execution(&execution_id).unwrap();
    handler
        .nudge_or_park(
            &execution,
            "Push the new commits.",
            "push_new_commits",
            None,
            StopOutcome::AwaitingInput,
        )
        .await;
    assert_eq!(db.owed_nudge(&execution_id).unwrap(), None);

    let handler = handler.with_build_wait_horizon_secs(0);
    handler.recheck_background_nudge(&execution_id).await;
    handler.recheck_background_nudge(&execution_id).await;
    assert_eq!(probes.snapshot(), [(execution_id, "Push the new commits.".to_owned())]);
}
