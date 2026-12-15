use super::*;
use crate::driver::kiro::turn_failure::NETWORK_MESSAGE;

#[tokio::test]
async fn native_display_network_error_retries_without_matching_pane_or_provider_prose() {
    let f = Fixture::new(&[
        NORMAL_LINE,
        r#"{"id":"start","payload":{"type":"turn_start","turnId":"failed"}}"#,
        r#"{"id":"error","payload":{"type":"session_metadata","message":"displayError","value":{"errorType":"ClientNetworkError","message":"A network error occurred"}}}"#,
        r#"{"id":"end","payload":{"type":"turn_end","turnId":"failed","stopReason":"error"}}"#,
        r#"{"id":"blank","payload":{"type":"user","content":[]}}"#,
    ]).await;
    let mut nudger = f.nudger(false);
    nudger.pane = "> ask a question or describe a task".into();
    assert_eq!(f.pass(&nudger, 0).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 29).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 30).await.nudged, 1);
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_claim_held(&f.coordinator, &f.exec).await;
    nudger.verified = false;
    assert_eq!(f.pass(&nudger, 210).await.nudged, 0);
    assert!(
        f.db.get_metadata(&format!("kiro_credit_recovery.{}", f.exec))
            .unwrap()
            .is_none()
    );
}

fn network_nudger(f: &Fixture, fail: bool) -> KiroNudger {
    KiroNudger {
        pane: refusal_pane().replace(MESSAGE, NETWORK_MESSAGE),
        ..f.nudger(fail)
    }
}

#[tokio::test]
async fn network_error_then_progress_resumes_same_worker_without_holding_kiro() {
    let f = Fixture::new(&[]).await;
    let mut nudger = network_nudger(&f, false);
    assert_eq!(f.pass(&nudger, 0).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 29).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 30).await.nudged, 1);
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
    assert_claim_held(&f.coordinator, &f.exec).await;
    std::fs::write(&f.transcript, NORMAL_LINE).unwrap();
    nudger.pane = "Kiro is working".into();
    f.pass(&nudger, 90).await;
    nudger.pane = "> ask a question or describe a task".into();
    assert_eq!(f.pass(&nudger, 900).await.resumed, 0);
    assert_eq!(*nudger.nudged.lock().await, vec![f.exec.clone()]);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);
}

#[tokio::test]
async fn repeated_network_failures_exhaust_in_place_backoff_then_escalate_without_requeue() {
    let f = Fixture::new(&[]).await;
    let mut nudger = network_nudger(&f, false);
    f.pass(&nudger, 0).await;
    for (attempt, due) in [30, 210, 570].into_iter().enumerate() {
        assert_eq!(f.pass(&nudger, due - 1).await.nudged, 0);
        assert_eq!(f.pass(&nudger, due).await.nudged, 1);
        // Every new turn fails with a distinct native error. Admission and
        // changing error identities must not reset the persisted attempt count.
        let rows = format!(
            "{}\n{}\n",
            serde_json::json!({"id":format!("start-{attempt}"), "payload":{"type":"turn_start", "turnId":format!("turn-{attempt}")}}),
            serde_json::json!({"id":format!("error-{attempt}"), "payload":{"type":"error", "message":NETWORK_MESSAGE}})
        );
        std::fs::write(&f.transcript, rows).unwrap();
        assert!(f.reaper.reaped_ids().await.is_empty());
    }
    assert_eq!(f.pass(&nudger, 629).await.resumed, 0);
    assert_eq!(f.pass(&nudger, 630).await.escalated, 1);
    assert_eq!(f.pass(&nudger, 900).await.escalated, 0);
    assert_eq!(nudger.nudged.lock().await.len(), 3);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
    let executions =
        f.db.list_executions(Some(&f.db.get_execution(&f.exec).unwrap().work_item_id))
            .unwrap();
    assert_eq!(executions.len(), 1, "recovery preserves the original execution");
    let attention =
        f.db.list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::KIRO_NETWORK_RECOVERY_ATTENTION_KIND,
        )
        .unwrap();
    assert_eq!(attention.len(), 1);
    assert!(
        attention[0]
            .body_markdown
            .contains("same worker and workspace are preserved")
    );
    std::fs::write(&f.transcript, NORMAL_LINE).unwrap();
    nudger.pane = "Kiro is working".into();
    f.pass(&nudger, 960).await;
    assert!(
        f.db.list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::KIRO_NETWORK_RECOVERY_ATTENTION_KIND,
        )
        .unwrap()
        .is_empty()
    );
}

#[tokio::test]
async fn delivery_failures_are_bounded_even_without_a_native_transcript_error() {
    let f = Fixture::new(&[]).await;
    let nudger = network_nudger(&f, true);
    for time in [0, 30, 210, 570] {
        assert_eq!(f.pass(&nudger, time).await.resumed, 0);
    }
    assert_eq!(f.pass(&nudger, 630).await.escalated, 1);
    assert_eq!(f.pass(&nudger, 900).await.escalated, 0);
    assert_eq!(nudger.nudged.lock().await.len(), 3);
}

#[tokio::test]
async fn admitted_retry_is_not_killed_while_still_working_without_a_new_error() {
    let f = Fixture::new(&[]).await;
    let mut nudger = network_nudger(&f, false);
    f.pass(&nudger, 0).await;
    f.pass(&nudger, 30).await;
    std::fs::write(
        &f.transcript,
        r#"{"id":"retry","payload":{"type":"turn_start","turnId":"retry"}}"#,
    )
    .unwrap();
    nudger.pane = "Kiro is working".into();
    assert_eq!(f.pass(&nudger, 900).await.resumed, 0);
    assert_eq!(nudger.nudged.lock().await.len(), 1);
    assert!(f.reaper.reaped_ids().await.is_empty());
    // A second pane-only failure after admission is still part of this outage.
    nudger.pane = refusal_pane().replace(MESSAGE, NETWORK_MESSAGE);
    assert_eq!(f.pass(&nudger, 960).await.nudged, 1);
}

#[tokio::test]
async fn admitted_retry_that_returns_to_idle_without_progress_is_retried_then_escalated() {
    let f = Fixture::new(&[]).await;
    let mut nudger = network_nudger(&f, false);
    f.pass(&nudger, 0).await;
    f.pass(&nudger, 30).await;
    std::fs::write(
        &f.transcript,
        r#"{"id":"retry","payload":{"type":"turn_start","turnId":"retry"}}"#,
    )
    .unwrap();
    nudger.pane = "> ask a question or describe a task".into();
    assert_eq!(f.pass(&nudger, 209).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 210).await.nudged, 1);
    assert_eq!(f.pass(&nudger, 569).await.resumed, 0);
    assert_eq!(f.pass(&nudger, 570).await.nudged, 1);
    assert_eq!(f.pass(&nudger, 629).await.resumed, 0);
    assert_eq!(f.pass(&nudger, 630).await.escalated, 1);
    assert_eq!(f.pass(&nudger, 900).await.escalated, 0);
    assert_eq!(nudger.nudged.lock().await.len(), 3);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);
}

#[tokio::test]
async fn structured_network_failure_does_not_require_visible_error_text() {
    let row = serde_json::json!({"id":"network", "payload":{"type":"runError", "data":{"message":NETWORK_MESSAGE}}})
        .to_string();
    let f = Fixture::new(&[&row]).await;
    let mut nudger = network_nudger(&f, false);
    nudger.pane.clear();
    f.pass(&nudger, 0).await;
    assert_eq!(f.pass(&nudger, 30).await.nudged, 1);
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
}

#[tokio::test]
async fn a_later_identical_pane_failure_after_recovery_gets_a_fresh_backoff() {
    let f = Fixture::new(&[]).await;
    let mut nudger = network_nudger(&f, false);
    f.pass(&nudger, 0).await;
    f.pass(&nudger, 30).await;
    std::fs::write(&f.transcript, NORMAL_LINE).unwrap();
    nudger.pane = "Kiro is working".into();
    f.pass(&nudger, 90).await;
    // No new native turn record: the exact same message/footer reappears
    // after we observed it disappear and substantive work resumed.
    nudger.pane = refusal_pane().replace(MESSAGE, NETWORK_MESSAGE);
    assert_eq!(f.pass(&nudger, 100).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 129).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 130).await.nudged, 1);
    assert_eq!(nudger.nudged.lock().await.len(), 2);
    assert!(f.reaper.reaped_ids().await.is_empty());
}

#[tokio::test]
async fn recovered_network_record_does_not_bypass_the_pane_capture_throttle() {
    let f = Fixture::new(&[]).await;
    let mut nudger = network_nudger(&f, false);
    f.pass(&nudger, 0).await;
    f.pass(&nudger, 30).await;
    std::fs::write(&f.transcript, NORMAL_LINE).unwrap();
    nudger.pane = "Kiro is working".into();
    f.pass(&nudger, 90).await;
    let captures = nudger.captures.load(std::sync::atomic::Ordering::SeqCst);
    let slot = f.live.snapshot()[0].slot_id;
    f.live.apply_event(
        slot,
        &WorkerEvent::PreToolUse {
            session_id: "s".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::Value::Null,
        },
    );
    assert_eq!(f.live.get(slot).unwrap().activity, WorkerActivity::Working);
    f.pass(&nudger, 91).await;
    f.pass(&nudger, 92).await;
    assert_eq!(nudger.captures.load(std::sync::atomic::Ordering::SeqCst), captures);
    f.live.apply_event(slot, &stop_event());
    nudger.pane = refusal_pane().replace(MESSAGE, NETWORK_MESSAGE);
    assert_eq!(f.pass(&nudger, 100).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 130).await.nudged, 1);
    assert_eq!(nudger.nudged.lock().await.len(), 2);
}

#[tokio::test]
async fn interrupted_connection_with_a_completed_native_turn_recovers_even_when_waiting_for_input() {
    let f = Fixture::new(&[
        r#"{"id":"start","payload":{"type":"turn_start","turnId":"first"}}"#,
        r#"{"id":"end","payload":{"type":"turn_end","turnId":"first"}}"#,
    ])
    .await;
    let nudger = KiroNudger {
        pane: "ran 105 commands · read 28 files · +3 more · 13 failed      2476.5s\nYour connection was interrupted. Please try again in a moment.\nCredits: turn 24.04 · session 24.04 | Time: 41m 41s\n> ask a question or describe a task".into(),
        ..f.nudger(false)
    };
    let slot = f.live.snapshot()[0].slot_id;
    f.live.apply_event(slot, &stop_event());
    f.db.set_execution_awaiting_human(&f.exec, true).unwrap();
    assert_eq!(
        f.db.get_execution(&f.exec).unwrap().status,
        ExecutionStatus::WaitingHuman
    );
    f.pass(&nudger, 0).await;
    assert_eq!(f.pass(&nudger, 30).await.nudged, 1);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_claim_held(&f.coordinator, &f.exec).await;
}

#[tokio::test]
async fn network_attention_resolves_after_a_later_credit_refusal_and_progress() {
    let f = Fixture::new(&[]).await;
    let mut nudger = network_nudger(&f, false);
    f.pass(&nudger, 0).await;
    for due in [30, 210, 570] {
        assert_eq!(f.pass(&nudger, due).await.nudged, 1);
        let rows = format!(
            "{}\n{}\n",
            serde_json::json!({"id":format!("start-{due}"), "payload":{"type":"turn_start", "turnId":format!("turn-{due}")}}),
            serde_json::json!({"id":format!("error-{due}"), "payload":{"type":"error", "message":NETWORK_MESSAGE}})
        );
        std::fs::write(&f.transcript, rows).unwrap();
    }
    assert_eq!(f.pass(&nudger, 630).await.escalated, 1);
    assert_eq!(
        f.db.list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::KIRO_NETWORK_RECOVERY_ATTENTION_KIND,
        )
        .unwrap()
        .len(),
        1
    );
    std::fs::write(
        &f.transcript,
        serde_json::json!({"id":"credit", "payload":{"type":"error", "message": MESSAGE}}).to_string(),
    )
    .unwrap();
    nudger.pane = refusal_pane();
    f.pass(&nudger, 631).await;
    std::fs::write(&f.transcript, NORMAL_LINE).unwrap();
    nudger.pane = "Kiro is working".into();
    f.pass(&nudger, 640).await;
    assert!(
        f.db.list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::KIRO_NETWORK_RECOVERY_ATTENTION_KIND,
        )
        .unwrap()
        .is_empty()
    );
}

#[tokio::test]
async fn flag_off_structured_connection_reset_uses_generic_transient_path() {
    let row = serde_json::json!({"id":"network", "payload":{"type":"error", "message":"connection reset"}}).to_string();
    let f = Fixture::new(&[&row]).await;
    let nudger = KiroNudger {
        verified: false,
        pane: String::new(),
        ..f.nudger(false)
    };
    let result = f.pass(&nudger, 0).await;
    assert_eq!(result.nudged, 1);
    assert!(
        f.db.get_metadata(&format!("kiro_credit_recovery.{}", f.exec))
            .unwrap()
            .is_none()
    );
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
    assert!(
        f.db.list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::KIRO_NETWORK_RECOVERY_ATTENTION_KIND,
        )
        .unwrap()
        .is_empty()
    );
}

#[tokio::test]
async fn kill_switch_restores_the_strict_detector() {
    let f = Fixture::new(&[NORMAL_LINE]).await;
    let nudger = KiroNudger {
        verified: false,
        pane: "Your connection was interrupted. Please try again in a moment.\nCredits: turn 24.04 · session 24.04 | Time: 41m 41s\n> ask a question or describe a task".into(),
        ..f.nudger(false)
    };
    f.pass(&nudger, 0).await;
    assert_eq!(f.pass(&nudger, 30).await.nudged, 0);
    assert!(
        f.db.get_metadata(&format!("kiro_credit_recovery.{}", f.exec))
            .unwrap()
            .is_none()
    );
}
