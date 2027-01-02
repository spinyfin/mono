use super::*;
use crate::runbooks::*;

#[test]
fn runbooks_explicit_nonpass_keeps_action_and_proposal() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    let proposal = r#"{"target":"release"}"#;
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: proposal.into(),
        },
    )
    .unwrap();
    let mut attempt_id = None;
    for running in [false, true] {
        if running {
            attempt_id = db
                .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
                .unwrap();
        }
        for outcome in [CheckOutcome::NotYetPresent, CheckOutcome::FailMalformed] {
            let mut check = result(&db, &id, "check", outcome);
            check.reason = CheckReason::Explicit;
            db.record_runbook_check(&run, "check", &check).unwrap();
            let observed = state(&db, &id, "check");
            assert_eq!(
                observed.state,
                if running {
                    StepState::AgentRunning
                } else {
                    StepState::AwaitingApproval
                }
            );
            assert_eq!(observed.pending_proposal_json.as_deref(), Some(proposal));
            assert!(
                db.record_runbook_action(
                    &run,
                    "check",
                    &digest,
                    &RunbookActionUpdate::AwaitingApproval {
                        proposal_json: proposal.into(),
                    }
                )
                .is_err()
            );
        }
    }
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::Finished {
            attempt_id: attempt_id.unwrap(),
        },
    )
    .unwrap();
    let mut check = result(&db, &id, "check", CheckOutcome::NotYetPresent);
    db.record_runbook_check(&run, "check", &check).unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::Checking);
    assert!(
        db.record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .is_err()
    );
    check.reason = CheckReason::PostAction;
    db.record_runbook_check(&run, "check", &check).unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::Failed);
}

#[test]
fn runbooks_prose_edit_preserves_handback_and_running_can_cancel() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = checked_step("check");
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    let attempt_id = db
        .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
        .unwrap()
        .unwrap();
    db.reconcile_runbook(&id, &source.replace("Setup", "Updated instructions"), None)
        .unwrap();
    let handback = r#"{"error":"service unavailable"}"#;
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::Failed {
            attempt_id: attempt_id.clone(),
            handback_json: handback.into(),
        },
    )
    .unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::Failed);
    assert_eq!(state(&db, &id, "check").handback_json.as_deref(), Some(handback));
    let events = db.runbook_step_events(&run).unwrap();
    let event = events.last().unwrap();
    assert_eq!(event.event_kind, "action_failed");
    assert!(event.detail_json.as_ref().unwrap().contains("service unavailable"));
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: "{}".into(),
        },
    )
    .unwrap();
    let retry_attempt = db
        .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
        .unwrap()
        .unwrap();
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::Cancelled {
            attempt_id: Some(retry_attempt.clone()),
        },
    )
    .unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::Ready);
    assert!(
        db.record_runbook_action(
            &run,
            "check",
            &digest,
            &RunbookActionUpdate::Finished {
                attempt_id: retry_attempt,
            },
        )
        .is_err()
    );
}

#[test]
fn runbooks_action_claim_does_not_shadow_running_contract() {
    for terminal in ["finished", "failed", "cancelled"] {
        let (_dir, db) = open_db();
        let id = task(&db);
        let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
        let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
        let attempt_id = db
            .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .unwrap()
            .unwrap();
        db.record_runbook_claim(
            &run,
            "check",
            &StepClaim {
                actor: "action".into(),
                at: "100".into(),
                note: "Action claim".into(),
            },
        )
        .unwrap();
        assert!(
            db.record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
                .is_err()
        );
        let update = match terminal {
            "finished" => RunbookActionUpdate::Finished { attempt_id },
            "failed" => RunbookActionUpdate::Failed {
                attempt_id,
                handback_json: "{}".into(),
            },
            _ => RunbookActionUpdate::Cancelled {
                attempt_id: Some(attempt_id),
            },
        };
        db.record_runbook_action(&run, "check", &digest, &update).unwrap();
        assert_ne!(state(&db, &id, "check").state, StepState::AgentRunning);
    }
}

#[test]
fn runbooks_cancelled_attempt_late_report_cannot_close_retry() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    let first = db
        .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
        .unwrap()
        .unwrap();
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::Cancelled {
            attempt_id: Some(first.clone()),
        },
    )
    .unwrap();
    let second = db
        .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
        .unwrap()
        .unwrap();
    assert_ne!(first, second);
    for late in [
        RunbookActionUpdate::Finished {
            attempt_id: first.clone(),
        },
        RunbookActionUpdate::Failed {
            attempt_id: first.clone(),
            handback_json: "{}".into(),
        },
        RunbookActionUpdate::Cancelled {
            attempt_id: Some(first.clone()),
        },
    ] {
        assert!(db.record_runbook_action(&run, "check", &digest, &late).is_err());
    }
    assert_eq!(state(&db, &id, "check").state, StepState::AgentRunning);
    assert!(
        db.record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .is_err()
    );
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::Finished { attempt_id: second },
    )
    .unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::Checking);
}

#[test]
fn runbooks_running_action_cancels_with_current_digest_after_prose_edit() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = checked_step("check");
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    let started = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    let attempt_id = db
        .record_runbook_action(&run, "check", &started, &RunbookActionUpdate::Running)
        .unwrap()
        .unwrap();
    db.reconcile_runbook(&id, &source.replace("Setup", "Updated instructions"), None)
        .unwrap();
    let current = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    assert_ne!(started, current);
    db.record_runbook_action(
        &run,
        "check",
        &current,
        &RunbookActionUpdate::Cancelled {
            attempt_id: Some(attempt_id),
        },
    )
    .unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::Ready);
}

#[test]
fn runbooks_cancelling_running_action_preserves_regression_and_failure() {
    {
        let (_dir, db) = open_db();
        let id = task(&db);
        let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
        let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
        let attempt_id = db
            .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .unwrap()
            .unwrap();
        db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
            .unwrap();
        db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::NotYetPresent))
            .unwrap();
        assert_eq!(state(&db, &id, "check").state, StepState::Regressed);
        db.record_runbook_action(
            &run,
            "check",
            &digest,
            &RunbookActionUpdate::Cancelled {
                attempt_id: Some(attempt_id),
            },
        )
        .unwrap();
        assert_eq!(state(&db, &id, "check").state, StepState::Regressed);
    }
    {
        let (_dir, db) = open_db();
        let id = task(&db);
        let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
        let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
        let attempt_id = db
            .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .unwrap()
            .unwrap();
        let mut failed = result(&db, &id, "check", CheckOutcome::NotYetPresent);
        failed.reason = CheckReason::PostAction;
        db.record_runbook_check(&run, "check", &failed).unwrap();
        assert_eq!(state(&db, &id, "check").state, StepState::Failed);
        db.record_runbook_action(
            &run,
            "check",
            &digest,
            &RunbookActionUpdate::Cancelled {
                attempt_id: Some(attempt_id),
            },
        )
        .unwrap();
        assert_eq!(state(&db, &id, "check").state, StepState::Failed);
    }
    {
        let (_dir, db) = open_db();
        let id = task(&db);
        let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
        let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
        db.record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .unwrap();
        db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
            .unwrap();
        db.reconcile_runbook(
            &id,
            &checked_step("check").replace("query: ready", "query: changed"),
            None,
        )
        .unwrap();
        db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::NotYetPresent))
            .unwrap();
        let regressed = state(&db, &id, "check");
        assert_eq!(regressed.state, StepState::Regressed);
        assert!(regressed.satisfied_at.is_some());
        let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
        db.record_runbook_action(
            &run,
            "check",
            &digest,
            &RunbookActionUpdate::AwaitingApproval {
                proposal_json: "{}".into(),
            },
        )
        .unwrap();
        let attempt_id = db
            .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .unwrap()
            .unwrap();
        db.record_runbook_action(
            &run,
            "check",
            &digest,
            &RunbookActionUpdate::Cancelled {
                attempt_id: Some(attempt_id),
            },
        )
        .unwrap();
        let cancelled = state(&db, &id, "check");
        assert_eq!(cancelled.state, StepState::Regressed);
        assert_eq!(cancelled.satisfied_at, regressed.satisfied_at);
    }
}

#[test]
fn runbooks_passing_check_keeps_late_action_outcomes_in_audit() {
    for failed in [false, true] {
        let (_dir, db) = open_db();
        let id = task(&db);
        let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
        let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
        let attempt_id = db
            .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .unwrap()
            .unwrap();
        db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
            .unwrap();
        let before = state(&db, &id, "check");
        let update = if failed {
            RunbookActionUpdate::Failed {
                attempt_id,
                handback_json: r#"{"error":"late failure"}"#.into(),
            }
        } else {
            RunbookActionUpdate::Finished { attempt_id }
        };
        db.record_runbook_action(&run, "check", &digest, &update).unwrap();
        let after = state(&db, &id, "check");
        assert_eq!(after.state, StepState::Checked);
        assert_eq!(after.satisfied_at, before.satisfied_at);
        assert_eq!(after.evidence_summary, before.evidence_summary);
        let events = db.runbook_step_events(&run).unwrap();
        assert_eq!(
            events.last().unwrap().event_kind,
            match update {
                RunbookActionUpdate::Finished { .. } => "action_finished",
                _ => "action_failed",
            }
        );
        assert!(db.record_runbook_action(&run, "check", &digest, &update).is_err());
    }
}

#[test]
fn runbooks_manual_action_returns_to_owner_confirmation() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = manual_step() + "\n  ```runbook-act\n  kind: buildkite.upsert_pipeline\n  target: release\n  ```\n";
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    let attempt_id = db
        .record_runbook_action(&run, "cable", &digest, &RunbookActionUpdate::Running)
        .unwrap()
        .unwrap();
    db.record_runbook_action(&run, "cable", &digest, &RunbookActionUpdate::Finished { attempt_id })
        .unwrap();
    assert_eq!(state(&db, &id, "cable").state, StepState::Ready);
    db.mark_unverifiable_step_done(&run, "cable", true).unwrap();
    db.update_work_item(&id, WorkItemPatch::builder().parked(true).build())
        .unwrap();
    assert!(!projection(&db, &id).unwrap().can_complete);
    assert!(db.complete_owner_confirmed_runbook(&run).is_err());
    db.update_work_item(&id, WorkItemPatch::builder().parked(false).build())
        .unwrap();
    assert!(projection(&db, &id).unwrap().can_complete);
    db.complete_owner_confirmed_runbook(&run).unwrap();
    assert_eq!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
}

#[test]
fn runbooks_changed_action_contract_rejects_old_handback() {
    for (from, to) in [
        ("query: ready", "query: replacement"),
        ("target: release", "target: staging"),
    ] {
        let (_dir, db) = open_db();
        let id = task(&db);
        let source =
            checked_step("check") + "\n  ```runbook-act\n  kind: buildkite.upsert_pipeline\n  target: release\n  ```\n";
        let run = db.reconcile_runbook(&id, &source, None).unwrap();
        let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
        let attempt_id = db
            .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .unwrap()
            .unwrap();
        db.reconcile_runbook(&id, &source.replace(from, to), None).unwrap();
        assert!(
            db.record_runbook_action(
                &run,
                "check",
                &digest,
                &RunbookActionUpdate::Failed {
                    attempt_id,
                    handback_json: "{}".into(),
                }
            )
            .is_err()
        );
        assert!(state(&db, &id, "check").handback_json.is_none());
    }
}

#[test]
fn runbooks_regression_after_mid_action_pass_does_not_permit_duplicate_action() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db
        .reconcile_runbook(&id, &(checked_step("check") + &manual_step()), None)
        .unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    let attempt_id = db
        .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
        .unwrap()
        .unwrap();
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::NotYetPresent))
        .unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::Regressed);
    assert!(
        db.record_runbook_action(
            &run,
            "check",
            &digest,
            &RunbookActionUpdate::AwaitingApproval {
                proposal_json: "{}".into(),
            }
        )
        .is_err()
    );
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::Failed {
            attempt_id,
            handback_json: "{}".into(),
        },
    )
    .unwrap();
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: "{}".into(),
        },
    )
    .unwrap();
}

fn task(db: &WorkDb) -> String {
    let product = make_revision_product(db, "runbooks");
    db.create_chore(
        CreateChoreInput::builder()
            .product_id(product)
            .name("Release setup")
            .description("Setup runbook")
            .human_driven(true)
            .build(),
    )
    .unwrap()
    .id
}

fn checked_step(id: &str) -> String {
    format!(
        "- [ ] Setup {{#{id} who=person after=none}}\n\n  ```runbook-check\n  kind: engine_state\n  query: ready\n  ```\n"
    )
}

fn manual_step() -> String {
    "- [ ] Seat the cable {#cable who=person after=none}\n\n  ```runbook-check\n  kind: none\n  reason: Cable seating has no observable sensor\n  ```\n".into()
}

fn result(db: &WorkDb, task: &str, step: &str, outcome: CheckOutcome) -> RunbookCheckResult {
    let state = db
        .get_runbook(task)
        .unwrap()
        .unwrap()
        .steps
        .into_iter()
        .find(|s| s.step_id == step)
        .unwrap();
    RunbookCheckResult::builder()
        .check_fingerprint_sha256(state.check_fingerprint_sha256)
        .outcome(outcome)
        .reason(CheckReason::Passive)
        .summary("Observed public state")
        .build()
}

fn state(db: &WorkDb, task: &str, step: &str) -> RunbookStepState {
    db.get_runbook(task)
        .unwrap()
        .unwrap()
        .steps
        .into_iter()
        .find(|s| s.step_id == step)
        .unwrap()
}

fn projection(db: &WorkDb, id: &str) -> Option<boss_protocol::NavigatorRunbook> {
    let conn = db.connect().unwrap();
    crate::runbook_projection::project(&conn, &query_task(&conn, id).unwrap().unwrap()).unwrap()
}

#[test]
fn in_progress_preserves_verified_truth_and_active_action_states() {
    for reason in [CheckReason::Passive, CheckReason::Explicit, CheckReason::PostAction] {
        let (_dir, db) = open_db();
        let id = task(&db);
        let source = checked_step("release") + &manual_step();
        let run = db.reconcile_runbook(&id, &source, None).unwrap();
        let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
        let mut progress = result(&db, &id, "release", CheckOutcome::InProgress);
        progress.reason = reason;
        progress.summary = "Build is running".into();

        db.record_runbook_action(
            &run,
            "release",
            &digest,
            &RunbookActionUpdate::AwaitingApproval {
                proposal_json: r#"{"target":"release"}"#.into(),
            },
        )
        .unwrap();
        db.record_runbook_check(&run, "release", &progress).unwrap();
        let awaiting = state(&db, &id, "release");
        assert_eq!(awaiting.state, StepState::AwaitingApproval);
        assert!(awaiting.pending_proposal_json.is_some());

        let attempt_id = db
            .record_runbook_action(&run, "release", &digest, &RunbookActionUpdate::Running)
            .unwrap()
            .unwrap();
        db.record_runbook_check(&run, "release", &progress).unwrap();
        assert_eq!(state(&db, &id, "release").state, StepState::AgentRunning);
        db.record_runbook_action(&run, "release", &digest, &RunbookActionUpdate::Finished { attempt_id })
            .unwrap();
        db.record_runbook_check(&run, "release", &progress).unwrap();
        let expected = if reason == CheckReason::Passive {
            StepState::Checking
        } else {
            StepState::Ready
        };
        assert_eq!(state(&db, &id, "release").state, expected);

        db.record_runbook_check(&run, "release", &result(&db, &id, "release", CheckOutcome::Pass))
            .unwrap();
        let checked = state(&db, &id, "release");
        db.record_runbook_check(&run, "release", &progress).unwrap();
        let refreshed = state(&db, &id, "release");
        assert_eq!(refreshed.state, StepState::Checked);
        assert_eq!(refreshed.satisfied_at, checked.satisfied_at);
        assert_eq!(refreshed.evidence_summary.as_deref(), Some("Build is running"));
        assert!(refreshed.failure_reason.is_none());
    }
}

#[test]
fn runbooks_in_progress_after_definition_change_keeps_stale_and_does_not_unlock_dependents() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = checked_step("setup") + &checked_step("release").replace("after=none", "after=setup");
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    db.record_runbook_check(&run, "setup", &result(&db, &id, "setup", CheckOutcome::Pass))
        .unwrap();
    assert_eq!(state(&db, &id, "setup").state, StepState::Checked);
    assert_eq!(state(&db, &id, "release").state, StepState::Ready);

    let changed = checked_step("setup").replace("query: ready", "query: new_contract")
        + &checked_step("release").replace("after=none", "after=setup");
    db.reconcile_runbook(&id, &changed, None).unwrap();
    assert!(state(&db, &id, "setup").check_stale);
    assert_eq!(state(&db, &id, "release").state, StepState::Blocked);

    db.record_runbook_check(&run, "setup", &result(&db, &id, "setup", CheckOutcome::InProgress))
        .unwrap();
    let stale_in_progress = state(&db, &id, "setup");
    assert_eq!(stale_in_progress.state, StepState::Checked);
    assert!(stale_in_progress.check_stale);
    assert_eq!(state(&db, &id, "release").state, StepState::Blocked);
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );

    db.record_runbook_check(&run, "setup", &result(&db, &id, "setup", CheckOutcome::Pass))
        .unwrap();
    let reverified = state(&db, &id, "setup");
    assert_eq!(reverified.state, StepState::Checked);
    assert!(!reverified.check_stale);
    assert_eq!(state(&db, &id, "release").state, StepState::Ready);
}

#[test]
fn runbooks_reconcile_preserves_truth_and_claims_are_not_truth() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = checked_step("signing") + &manual_step();
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    db.record_runbook_claim(
        &run,
        "signing",
        &StepClaim {
            actor: "action".into(),
            at: "100".into(),
            note: "Action finished".into(),
        },
    )
    .unwrap();
    assert_eq!(state(&db, &id, "signing").state, StepState::Ready);
    assert_eq!(projection(&db, &id).unwrap().checked, 0);
    let mut pass = result(&db, &id, "signing", CheckOutcome::Pass);
    pass.detail = Some(StepEvidenceDetail {
        signing: None,
        verified_build: Some(VerifiedBuild {
            marketing_version: "1.0.0".into(),
            buildkite_build_number: 41,
            testflight_build_numbers: vec!["42".into()],
        }),
    });
    db.record_runbook_check(&run, "signing", &pass).unwrap();
    db.mark_unverifiable_step_done(&run, "cable", true).unwrap();
    let before = state(&db, &id, "signing");
    let reordered = manual_step() + &checked_step("signing").replace("Setup", "New prose");
    assert_eq!(db.reconcile_runbook(&id, &reordered, Some("runbook.md")).unwrap(), run);
    assert_eq!(state(&db, &id, "signing"), before);
    assert_eq!(state(&db, &id, "cable").state, StepState::UnverifiableDone);
    let changed = reordered.replace("query: ready", "query: new_contract");
    db.reconcile_runbook(&id, &changed, None).unwrap();
    assert!(state(&db, &id, "signing").check_stale);
    assert_eq!(state(&db, &id, "signing").satisfied_at, before.satisfied_at);
    assert!(!projection(&db, &id).unwrap().can_complete);
    assert!(db.record_runbook_check(&run, "signing", &pass).is_err());
    let fail = result(&db, &id, "signing", CheckOutcome::NotYetPresent);
    db.record_runbook_check(&run, "signing", &fail).unwrap();
    let regressed = state(&db, &id, "signing");
    assert_eq!(regressed.state, StepState::Regressed);
    assert!(regressed.regressed_at.is_some());
    assert_eq!(regressed.evidence_detail, before.evidence_detail);
    assert_eq!(projection(&db, &id).unwrap().regressed, 1);
    db.reconcile_runbook(&id, &manual_step(), None).unwrap();
    assert!(!state(&db, &id, "signing").active);
    let projected = projection(&db, &id).unwrap();
    assert_eq!(projected.applicable_total, 1);
    assert_eq!(projected.regressed, 0);
    assert!(projected.can_complete);
}

#[test]
fn runbooks_owner_done_undo_and_completion_are_distinct_from_checks() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db
        .reconcile_runbook(&id, &(checked_step("check") + &manual_step()), None)
        .unwrap();
    assert!(db.mark_unverifiable_step_done(&run, "check", true).is_err());
    assert!(db.mark_unverifiable_step_done(&run, "check", false).is_err());
    assert!(
        db.record_runbook_check(&run, "cable", &result(&db, &id, "cable", CheckOutcome::Pass))
            .is_err()
    );
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    db.mark_unverifiable_step_done(&run, "cable", true).unwrap();
    assert!(projection(&db, &id).unwrap().can_complete);
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
    db.mark_unverifiable_step_done(&run, "cable", false).unwrap();
    assert_eq!(state(&db, &id, "cable").state, StepState::Ready);
    assert!(!projection(&db, &id).unwrap().can_complete);
    assert!(db.complete_owner_confirmed_runbook(&run).is_err());
    assert!(
        db.runbook_step_events(&run)
            .unwrap()
            .iter()
            .any(|e| e.event_kind == "owner_undo")
    );
    db.mark_unverifiable_step_done(&run, "cable", true).unwrap();
    db.complete_owner_confirmed_runbook(&run).unwrap();
    assert_eq!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
}

#[test]
fn runbooks_checks_complete_and_switch_rejects_late_writes() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let pass = result(&db, &id, "check", CheckOutcome::Pass);
    db.set_runbook_surface(false).unwrap();
    assert!(db.require_runbook_surface().is_err());
    assert!(db.get_runbook(&id).is_err());
    assert!(projection(&db, &id).is_none());
    assert!(db.record_runbook_check(&run, "check", &pass).is_err());
    assert!(db.reconcile_runbook(&id, &checked_step("check"), None).is_err());
    assert!(db.mark_unverifiable_step_done(&run, "check", false).is_err());
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
    db.set_runbook_surface(true).unwrap();
    db.record_runbook_check(&run, "check", &pass).unwrap();
    let done = db.get_task_including_deleted(&id).unwrap().unwrap();
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.completion_summary.unwrap().contains("verified"));
}

#[test]
fn runbooks_passive_missing_is_quiet_but_explicit_failure_is_not() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = checked_step("first") + &checked_step("second").replace("after=none", "after=first");
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    assert_eq!(state(&db, &id, "second").state, StepState::Blocked);
    let mut absent = result(&db, &id, "second", CheckOutcome::NotYetPresent);
    db.record_runbook_check(&run, "second", &absent).unwrap();
    assert_eq!(state(&db, &id, "second").state, StepState::Blocked);
    absent.reason = CheckReason::Explicit;
    db.record_runbook_check(&run, "second", &absent).unwrap();
    assert_eq!(state(&db, &id, "second").state, StepState::Failed);
    absent.reason = CheckReason::Passive;
    db.record_runbook_check(&run, "second", &absent).unwrap();
    assert_eq!(state(&db, &id, "second").state, StepState::Failed);
    db.record_runbook_check(&run, "second", &result(&db, &id, "second", CheckOutcome::Pass))
        .unwrap();
    assert_eq!(state(&db, &id, "second").state, StepState::Checked);
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
}

#[test]
fn runbooks_upgrade_and_restart_retain_state_and_audit() {
    let (dir, path) = disk_db_path("runbooks-upgrade");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch("DROP TABLE runbook_step_events; DROP TABLE runbook_step_states; DROP TABLE runbook_runs;")
            .unwrap();
        conn.execute(
            "DELETE FROM schema_migrations WHERE id = ?1",
            [crate::runbook_schema::MIGRATION_ID],
        )
        .unwrap();
    }
    drop(db);
    let db = WorkDb::open(path.clone()).unwrap();
    let id = task(&db);
    let run = db
        .reconcile_runbook(&id, &(checked_step("signing") + &manual_step()), None)
        .unwrap();
    let mut pass = result(&db, &id, "signing", CheckOutcome::Pass);
    pass.detail = Some(StepEvidenceDetail {
        signing: Some(
            LocalSigningFacts::builder()
                .cert_subject_cn("Apple Distribution")
                .cert_team_id("TEAM")
                .cert_sha1_hex("public-fingerprint")
                .cert_not_after_ms(2000)
                .profile_name("Distribution")
                .profile_uuid("profile")
                .profile_team_id("TEAM")
                .profile_app_id("TEAM.app")
                .profile_get_task_allow(false)
                .profile_device_count(0)
                .profile_cert_sha1s(vec!["public-fingerprint".into()])
                .profile_expires_at_ms(3000)
                .build(),
        ),
        verified_build: Some(VerifiedBuild {
            marketing_version: "1.0.0".into(),
            buildkite_build_number: 42,
            testflight_build_numbers: vec!["42".into()],
        }),
    });
    db.record_runbook_check(&run, "signing", &pass).unwrap();
    db.mark_unverifiable_step_done(&run, "cable", true).unwrap();
    let before = db.get_runbook(&id).unwrap().unwrap();
    let events = db.runbook_step_events(&run).unwrap();
    drop(db);
    let reopened = WorkDb::open(path).unwrap();
    assert_eq!(reopened.get_runbook(&id).unwrap().unwrap(), before);
    assert_eq!(reopened.runbook_step_events(&run).unwrap(), events);
    reopened.mark_unverifiable_step_done(&run, "cable", false).unwrap();
    assert_eq!(state(&reopened, &id, "cable").state, StepState::Ready);
    drop(dir);
}

#[test]
fn runbooks_actions_project_without_verifying_and_definition_edits_cancel_approval() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: r#"{"target":"release"}"#.into(),
        },
    )
    .unwrap();
    assert_eq!(projection(&db, &id).unwrap().awaiting_approval, 1);
    db.reconcile_runbook(
        &id,
        &checked_step("check").replace("query: ready", "query: different"),
        None,
    )
    .unwrap();
    assert!(state(&db, &id, "check").pending_proposal_json.is_none());
    assert!(
        db.record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
            .is_err()
    );
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    db.record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
        .unwrap();
    assert_eq!(projection(&db, &id).unwrap().active_actions, 1);
    assert_eq!(projection(&db, &id).unwrap().checked, 0);
}

#[test]
fn runbooks_incremental_navigator_tracks_regressions_and_surface_toggle() {
    use super::board_projection_tests::check;
    let (_dir, db) = open_db();
    let id = task(&db);
    let product = db.get_task_including_deleted(&id).unwrap().unwrap().product_id;
    let run = db
        .reconcile_runbook(&id, &(checked_step("check") + &manual_step()), None)
        .unwrap();
    let mut model = None;
    check(&db, &product, &mut model, 100);
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    check(&db, &product, &mut model, 100);
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::NotYetPresent))
        .unwrap();
    check(&db, &product, &mut model, 100);
    let tree = model.as_ref().unwrap().tree();
    let card = tree.chores.iter().chain(&tree.tasks).find(|t| t.id == id).unwrap();
    let root = card.navigator.as_ref().unwrap().root.as_ref().unwrap();
    assert_eq!(root.section, boss_protocol::NavigatorSection::NeedsAttention);
    assert_eq!(root.runbook.as_ref().unwrap().regressed, 1);
    db.set_runbook_surface(false).unwrap();
    check(&db, &product, &mut model, 100);
    let tree = model.as_ref().unwrap().tree();
    let card = tree.chores.iter().chain(&tree.tasks).find(|t| t.id == id).unwrap();
    assert!(
        card.navigator
            .as_ref()
            .unwrap()
            .root
            .as_ref()
            .unwrap()
            .runbook
            .is_none()
    );
}

#[test]
fn runbooks_completion_respects_dependencies_and_parking() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let dep = task(&db);
    db.add_dependency(AddDependencyInput {
        prerequisite: dep.clone(),
        dependent: id.clone(),
        relation: None,
    })
    .unwrap();
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
    db.update_work_item(
        &dep,
        WorkItemPatch::builder()
            .status("done")
            .completion_summary("Ready")
            .build(),
    )
    .unwrap();
    db.update_work_item(&id, WorkItemPatch::builder().parked(true).build())
        .unwrap();
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    assert_ne!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
    db.update_work_item(&id, WorkItemPatch::builder().parked(false).build())
        .unwrap();
    db.record_runbook_check(&run, "check", &result(&db, &id, "check", CheckOutcome::Pass))
        .unwrap();
    assert_eq!(
        db.get_task_including_deleted(&id).unwrap().unwrap().status,
        TaskStatus::Done
    );
}

#[test]
fn runbooks_repeated_pass_preserves_satisfied_at_and_replacement_build_advances_it() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("release"), None).unwrap();
    let build = |number: u64| VerifiedBuild {
        marketing_version: "1.0.0".into(),
        buildkite_build_number: number,
        testflight_build_numbers: vec![number.to_string()],
    };
    let mut pass = result(&db, &id, "release", CheckOutcome::Pass);
    pass.detail = Some(StepEvidenceDetail {
        signing: None,
        verified_build: Some(build(42)),
    });
    db.record_runbook_check(&run, "release", &pass).unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE runbook_step_states SET satisfied_at = '2000-01-01T00:00:00Z',
        last_checked_at = '2000-01-01T00:00:00Z' WHERE run_id = ?1 AND step_id = ?2",
        params![run, "release"],
    )
    .unwrap();
    drop(conn);
    db.record_runbook_check(&run, "release", &pass).unwrap();
    let repeated = state(&db, &id, "release");
    assert_eq!(repeated.state, StepState::Checked);
    assert_eq!(repeated.satisfied_at.as_deref(), Some("2000-01-01T00:00:00Z"));
    assert_ne!(repeated.last_checked_at.as_deref(), Some("2000-01-01T00:00:00Z"));
    let changed = checked_step("release").replace("query: ready", "query: new_contract");
    db.reconcile_runbook(&id, &changed, None).unwrap();
    assert!(state(&db, &id, "release").check_stale);
    let mut stale_result = result(&db, &id, "release", CheckOutcome::Pass);
    stale_result.detail = pass.detail.clone();
    db.record_runbook_check(&run, "release", &stale_result).unwrap();
    let stale_pass = state(&db, &id, "release");
    assert_eq!(stale_pass.state, StepState::Checked);
    assert!(!stale_pass.check_stale);
    assert_eq!(stale_pass.satisfied_at.as_deref(), Some("2000-01-01T00:00:00Z"));
    let mut replacement = result(&db, &id, "release", CheckOutcome::Pass);
    replacement.detail = Some(StepEvidenceDetail {
        signing: None,
        verified_build: Some(build(43)),
    });
    db.record_runbook_check(&run, "release", &replacement).unwrap();
    let adopted = state(&db, &id, "release");
    assert_eq!(adopted.state, StepState::Checked);
    assert_ne!(adopted.satisfied_at.as_deref(), Some("2000-01-01T00:00:00Z"));
    assert_eq!(
        adopted
            .evidence_detail
            .unwrap()
            .verified_build
            .unwrap()
            .buildkite_build_number,
        43
    );
}

#[test]
fn runbooks_passive_nonpass_preserves_in_flight_approvals_and_actions() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    let proposal = r#"{"target":"release"}"#;
    let absent = result(&db, &id, "check", CheckOutcome::NotYetPresent);
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: proposal.into(),
        },
    )
    .unwrap();
    db.record_runbook_check(&run, "check", &absent).unwrap();
    let awaiting = state(&db, &id, "check");
    assert_eq!(awaiting.state, StepState::AwaitingApproval);
    assert_eq!(awaiting.pending_proposal_json.as_deref(), Some(proposal));
    assert_eq!(projection(&db, &id).unwrap().awaiting_approval, 1);
    let attempt_id = db
        .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
        .unwrap()
        .unwrap();
    db.record_runbook_check(&run, "check", &absent).unwrap();
    let running = state(&db, &id, "check");
    assert_eq!(running.state, StepState::AgentRunning);
    assert_eq!(projection(&db, &id).unwrap().active_actions, 1);
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::Failed {
            attempt_id,
            handback_json: r#"{"error":"failed"}"#.into(),
        },
    )
    .unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::Failed);
    assert_eq!(projection(&db, &id).unwrap().active_actions, 0);
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: proposal.into(),
        },
    )
    .unwrap();
    db.record_runbook_check(&run, "check", &absent).unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::AwaitingApproval);
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::Cancelled { attempt_id: None },
    )
    .unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::Ready);
    assert!(state(&db, &id, "check").pending_proposal_json.is_none());
    assert_eq!(projection(&db, &id).unwrap().awaiting_approval, 0);
}

#[test]
fn runbooks_actions_require_satisfied_prerequisites() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = checked_step("setup")
        + &checked_step("release").replace("after=none", "after=setup")
        + &manual_step().replace("after=none", "after=setup");
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    db.record_runbook_action(
        &run,
        "release",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: r#"{"target":"release"}"#.into(),
        },
    )
    .unwrap_err();
    db.record_runbook_check(&run, "setup", &result(&db, &id, "setup", CheckOutcome::Pass))
        .unwrap();
    assert_eq!(state(&db, &id, "release").state, StepState::Ready);
    db.record_runbook_action(
        &run,
        "release",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: r#"{"target":"release"}"#.into(),
        },
    )
    .unwrap();
    db.record_runbook_check(&run, "setup", &result(&db, &id, "setup", CheckOutcome::NotYetPresent))
        .unwrap();
    assert_eq!(state(&db, &id, "setup").state, StepState::Regressed);
    assert!(
        db.record_runbook_action(&run, "release", &digest, &RunbookActionUpdate::Running)
            .is_err()
    );
    let mut explicit = result(&db, &id, "release", CheckOutcome::NotYetPresent);
    explicit.reason = CheckReason::Explicit;
    db.record_runbook_check(&run, "release", &explicit).unwrap();
    assert_eq!(state(&db, &id, "release").state, StepState::AwaitingApproval);
    assert!(
        db.record_runbook_action(
            &run,
            "release",
            &digest,
            &RunbookActionUpdate::AwaitingApproval {
                proposal_json: r#"{"target":"release"}"#.into(),
            },
        )
        .is_err()
    );
}

#[test]
fn runbooks_actions_require_owner_confirmed_prerequisite() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = manual_step() + &checked_step("release").replace("after=none", "after=cable");
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    db.mark_unverifiable_step_done(&run, "cable", true).unwrap();
    assert_eq!(state(&db, &id, "release").state, StepState::Ready);
    db.record_runbook_action(
        &run,
        "release",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: r#"{"target":"release"}"#.into(),
        },
    )
    .unwrap();
    db.mark_unverifiable_step_done(&run, "cable", false).unwrap();
    assert!(
        db.record_runbook_action(&run, "release", &digest, &RunbookActionUpdate::Running)
            .is_err()
    );
    let mut explicit = result(&db, &id, "release", CheckOutcome::NotYetPresent);
    explicit.reason = CheckReason::Explicit;
    db.record_runbook_check(&run, "release", &explicit).unwrap();
    assert_eq!(state(&db, &id, "release").state, StepState::AwaitingApproval);
    assert!(
        db.record_runbook_action(
            &run,
            "release",
            &digest,
            &RunbookActionUpdate::AwaitingApproval {
                proposal_json: r#"{"target":"release"}"#.into(),
            },
        )
        .is_err()
    );
}

#[test]
fn runbooks_action_finish_enters_checking_for_projection() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    let attempt_id = db
        .record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
        .unwrap()
        .unwrap();
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::Finished {
            attempt_id: attempt_id.clone(),
        },
    )
    .unwrap();
    assert_eq!(state(&db, &id, "check").state, StepState::Checking);
    let projected = projection(&db, &id).unwrap();
    assert_eq!(projected.active_actions, 0);
    assert_eq!(projected.awaiting_approval, 0);
    assert_eq!(projected.checked, 0);
    assert_eq!(projected.applicable_total, 1);
    assert!(
        db.record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Finished { attempt_id },)
            .is_err()
    );
}

#[test]
fn runbooks_owner_done_and_undo_require_matching_state() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let source = checked_step("setup") + &manual_step().replace("after=none", "after=setup");
    let run = db.reconcile_runbook(&id, &source, None).unwrap();
    assert_eq!(state(&db, &id, "cable").state, StepState::Blocked);
    assert!(db.mark_unverifiable_step_done(&run, "cable", true).is_err());
    assert_eq!(state(&db, &id, "cable").state, StepState::Blocked);
    assert!(db.mark_unverifiable_step_done(&run, "cable", false).is_err());
    db.record_runbook_check(&run, "setup", &result(&db, &id, "setup", CheckOutcome::Pass))
        .unwrap();
    assert_eq!(state(&db, &id, "cable").state, StepState::Ready);
    assert!(db.mark_unverifiable_step_done(&run, "cable", false).is_err());
    assert!(
        !db.runbook_step_events(&run)
            .unwrap()
            .iter()
            .any(|e| e.event_kind == "owner_undo")
    );
}

#[test]
fn runbooks_retiring_step_resets_action_states() {
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: r#"{"target":"release"}"#.into(),
        },
    )
    .unwrap();
    assert_eq!(projection(&db, &id).unwrap().awaiting_approval, 1);
    db.reconcile_runbook(&id, &manual_step(), None).unwrap();
    let retired = state(&db, &id, "check");
    assert!(!retired.active);
    assert_eq!(retired.state, StepState::Ready);
    assert!(retired.pending_proposal_json.is_none());
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let readded = state(&db, &id, "check");
    assert!(readded.active);
    assert_eq!(readded.state, StepState::Ready);
    assert!(readded.pending_proposal_json.is_none());
    assert_eq!(projection(&db, &id).unwrap().awaiting_approval, 0);
    assert!(run.starts_with("rbr"));
}

#[test]
fn runbooks_action_events_record_proposal_sha_and_pending_proposal() {
    use sha2::{Digest, Sha256};
    let (_dir, db) = open_db();
    let id = task(&db);
    let run = db.reconcile_runbook(&id, &checked_step("check"), None).unwrap();
    let digest = db.get_runbook(&id).unwrap().unwrap().definition_sha256;
    let proposal = r#"{"target":"release"}"#;
    let expected_sha = format!("{:x}", Sha256::digest(proposal.as_bytes()));
    db.record_runbook_action(
        &run,
        "check",
        &digest,
        &RunbookActionUpdate::AwaitingApproval {
            proposal_json: proposal.into(),
        },
    )
    .unwrap();
    db.record_runbook_action(&run, "check", &digest, &RunbookActionUpdate::Running)
        .unwrap();
    let conn = db.connect().unwrap();
    let awaiting_sha: Option<String> = conn
        .query_row(
            "SELECT proposal_sha256 FROM runbook_step_events
            WHERE run_id = ?1 AND event_kind = 'AWAITING_APPROVAL'",
            [&run],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(awaiting_sha.as_deref(), Some(expected_sha.as_str()));
    let running_sha: Option<String> = conn
        .query_row(
            "SELECT proposal_sha256 FROM runbook_step_events
            WHERE run_id = ?1 AND event_kind = 'AGENT_RUNNING'",
            [&run],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(running_sha.as_deref(), Some(expected_sha.as_str()));
    let detail: String = conn
        .query_row(
            "SELECT detail_json FROM runbook_step_events
            WHERE run_id = ?1 AND event_kind = 'AGENT_RUNNING'",
            [&run],
            |r| r.get(0),
        )
        .unwrap();
    let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(detail["pending_proposal"]["target"], "release");
}
