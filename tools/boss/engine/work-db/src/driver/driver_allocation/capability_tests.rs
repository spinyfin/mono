use super::*;
use crate::driver_exhaustion_tests::{now, quota};
use crate::test_support::{create_test_chore, create_test_product, open_db};

#[test]
fn capability_pin_quota_hold_is_visible_on_card_and_recovers_at_zero_share() {
    for opencode in [false, true] {
        let _switch = boss_engine_driver::test_support::bedrock_opencode_override(opencode);
        for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
            for claude_share in [0, 100] {
                for exhausted_before_insert in [true, false] {
                    let (_dir, db) = open_db();
                    db.set_driver_traffic_split(DriverTrafficSplit::new(0, claude_share, 100 - claude_share, 0))
                        .unwrap();
                    let product = create_test_product(&db);
                    let task = create_test_chore(&db, &product.id, "capability quota hold");
                    let reset = now() + 3600;
                    let exhaust = || {
                        db.record_driver_exhaustion("claude", "another_execution", &quota(Some(reset)), now())
                            .unwrap();
                    };
                    if exhausted_before_insert {
                        exhaust();
                    }
                    let execution = db
                        .create_execution(
                            CreateExecutionInput::builder()
                                .work_item_id(&task.id)
                                .kind(kind.clone())
                                .status(ExecutionStatus::Ready)
                                .build(),
                        )
                        .unwrap();
                    if !exhausted_before_insert {
                        assert_eq!(
                            db.claim_execution_for_dispatch(&execution.id).unwrap(),
                            DispatchClaimOutcome::Won
                        );
                        exhaust();
                    }
                    let err = db.refresh_execution_driver_decision(&execution.id).unwrap_err();
                    let wait = err.downcast_ref::<DriverAllocationWait>().unwrap();
                    assert_eq!(wait.drivers, ["claude"]);
                    assert_eq!(wait.until_epoch_s, reset);
                    let parked = db.get_execution(&execution.id).unwrap();
                    assert_eq!(parked.status, ExecutionStatus::Ready);
                    assert_eq!(parked.dispatch_wait_reason.as_deref(), Some(wait.to_string().as_str()));
                    assert_eq!(
                        db.claim_execution_for_dispatch(&execution.id).unwrap(),
                        DispatchClaimOutcome::Rejected
                    );
                    assert_eq!(
                        db.get_execution_driver_decision(&execution.id).unwrap().unwrap().reason,
                        REASON_ALLOCATION_WAIT,
                    );
                    let runtime = db.get_task_runtime(&task.id).unwrap();
                    assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("driver_quota"));
                    assert_eq!(runtime.dispatch_wait_label.as_deref(), Some(wait.to_string().as_str()));
                    assert!(runtime.queued_display.unwrap().text.contains(&wait.to_string()));

                    assert!(db.clear_driver_refusal("claude").unwrap());
                    assert_eq!(
                        db.claim_execution_for_dispatch(&execution.id).unwrap(),
                        DispatchClaimOutcome::Won
                    );
                    let decision = db.refresh_execution_driver_decision(&execution.id).unwrap().unwrap();
                    // With opencode live, Claude is one of two capable drivers;
                    // at 0% the deterministic capability fallback picks it, at
                    // 100% ordinary allocation lands on the only funded one.
                    let expected_reason = if opencode && claude_share == 100 {
                        REASON_ALLOCATION
                    } else {
                        REASON_CAPABILITY
                    };
                    assert_eq!(decision.reason, expected_reason);
                    assert_eq!(decision.driver.as_deref(), Some("claude"));
                    assert_eq!(db.get_execution(&execution.id).unwrap().dispatch_wait_reason, None);
                }
            }
        }
    }
}

#[test]
fn capability_pin_survives_bedrock_traffic_allocation_kill_switch() {
    let _switch = boss_engine_driver::test_support::bedrock_opencode_override(true);
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    db.set_metadata("bedrock_traffic_allocation", "false").unwrap();
    let product = create_test_product(&db);
    for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
        let task = create_test_chore(
            &db,
            &product.id,
            format!("capability pin with bedrock disabled for {kind}"),
        );
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(task.id.clone())
                    .kind(kind.clone())
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(decision.reason, REASON_CAPABILITY, "{kind}");
        assert_eq!(decision.driver.as_deref(), Some("claude"), "{kind}");
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Won,
            "{kind}"
        );
    }
}

#[test]
fn capability_pin_never_overrides_incompatible_model() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
        let task = create_test_chore(&db, &product.id, format!("incompatible capability model for {kind}"));
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                model_override: Some("gpt-6.1-codex".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let err = decide_execution_driver(&db.connect().unwrap(), &task.id, kind).unwrap_err();
        assert!(err.is::<DriverAllocationRefused>(), "{err}");
    }
}

#[test]
fn zero_share_capability_fallback_kill_switch_restores_strict_zero_means_zero() {
    let _switch = boss_engine_driver::test_support::bedrock_opencode_override(true);
    for flag in ["true", "false"] {
        let (_dir, db) = open_db();
        db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
            .unwrap();
        db.set_metadata("zero_share_capability_fallback", flag).unwrap();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "zero share fallback switch");
        if flag == "true" {
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(task.id.clone())
                        .kind(ExecutionKind::ConflictResolution)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
            assert_eq!(decision.reason, REASON_CAPABILITY, "flag={flag}");
        } else {
            let err = decide_execution_driver(&db.connect().unwrap(), &task.id, ExecutionKind::ConflictResolution)
                .unwrap_err();
            assert!(err.is::<DriverAllocationRefused>(), "flag={flag}: {err}");
        }
    }
}

/// A stuck item whose implementation ran on opencode Bedrock must get its
/// progression runs on a driver whose launcher accepts them, and an item
/// that already failed to launch recovers on its next attempt.
#[test]
fn progression_after_a_bedrock_run_is_allocated_to_a_launchable_driver() {
    let _harness = boss_engine_driver::test_support::bedrock_opencode_override(true);
    let (_dir, db) = open_db();
    let mut split = DriverTrafficSplit::new(0, 10, 0, 0);
    split.bedrock = 90;
    db.set_driver_traffic_split(split).unwrap();
    let product = create_test_product(&db);
    let run = |work_item_id: &str, kind: ExecutionKind| {
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(work_item_id.to_owned())
                    .kind(kind)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        decision.driver.unwrap()
    };
    let item = (0..64)
        .map(|i| create_test_chore(&db, &product.id, format!("stuck item {i}")))
        .find(|task| run(&task.id, ExecutionKind::ChoreImplementation) == "bedrock")
        .expect("a 90% share lands on bedrock");

    // With the gate off the progression run inherits nothing, but the
    // deterministic split puts it on Bedrock again.
    {
        let _gate = boss_engine_driver::test_support::restricted_posture_gate_override(false);
        assert_eq!(run(&item.id, ExecutionKind::Progression), "bedrock");
    }

    assert_eq!(run(&item.id, ExecutionKind::Progression), "claude");
    assert_eq!(run(&item.id, ExecutionKind::ChoreImplementation), "bedrock");

    // A run already queued on Bedrock is moved when dispatch claims it.
    let queued = {
        let _gate = boss_engine_driver::test_support::restricted_posture_gate_override(false);
        db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(item.id.clone())
                .kind(ExecutionKind::Progression)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap()
    };
    assert_eq!(queued.driver.as_deref(), Some("bedrock"));
    assert!(matches!(
        db.claim_execution_for_dispatch(&queued.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    assert_eq!(db.get_execution(&queued.id).unwrap().driver.as_deref(), Some("claude"));
}
