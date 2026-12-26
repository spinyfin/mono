use super::*;
use boss_engine_driver_quota::{DriverQuotaProbe, QuotaCache};
use boss_protocol::{DriverCreditState, DriverQuotaOutcome, DriverQuotaReading};

struct CreditProbe;
#[async_trait::async_trait]
impl DriverQuotaProbe for CreditProbe {
    fn driver(&self) -> &'static str {
        "agy"
    }
    fn spends_model_tokens(&self) -> bool {
        false
    }
    async fn probe(&self) -> DriverQuotaOutcome {
        let mut reading = DriverQuotaReading::from_windows(
            vec![
                boss_protocol::DriverQuotaLimit::builder()
                    .id("gemini-weekly")
                    .label("Weekly")
                    .applies_to_dispatch(true)
                    .used_percent(100.0)
                    .window(boss_protocol::DriverQuotaWindow::Weekly)
                    .resets_at_epoch_s(boss_engine_utils::epoch_time::now_epoch_secs() + 271020)
                    .source("fixture")
                    .build(),
            ],
            0,
        );
        reading.credits = Some(DriverCreditState {
            codex: None,
            enabled: Some(true),
            remaining_credits: Some(20000),
            claude: None,
        });
        DriverQuotaOutcome::Reading(reading)
    }
}

#[tokio::test]
async fn background_credit_sample_readmits_parked_execution_without_client_request() {
    use boss_work_db::test_support::{create_ready_chore_execution, create_test_chore, create_test_product};
    let (state, _dir) = super::super::tests::test_server_state_with_fakes();
    // The sample wakes dispatch; keep the recovered row ready for inspection
    // instead of racing the fake runner's claim of the execution.
    state.execution_coordinator.pause_dispatch(
        1_700_000_000,
        boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
        boss_protocol::PauseReason::new("test: inspect quota readmission before dispatch").unwrap(),
    );
    let db = &state.work_db;
    let product = create_test_product(db);
    let task = create_test_chore(db, &product.id, "background credit recovery");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='agy' WHERE id=?1", [&task.id])
        .unwrap();
    let execution = create_ready_chore_execution(db, &task.id);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    db.record_driver_exhaustion(
        "agy",
        "old-worker",
        &boss_engine_driver::ProviderLimitSignal {
            provider_message: "HTTP 429 quota exhausted".into(),
            reset_epoch_s: Some(now + 271020),
            kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
            retry_after_secs: None,
        },
        now - 1,
    )
    .unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        boss_work_db::DispatchClaimOutcome::Rejected
    );
    let quota = QuotaCache::new(vec![Arc::new(CreditProbe)]);
    assert_eq!(sample_driver_quota(&state, &quota).await, 1);
    assert_eq!(db.get_execution(&execution.id).unwrap().dispatch_not_before, None);
    let conditions = super::super::conditions::build_current_conditions(&state);
    assert!(
        conditions
            .iter()
            .any(|c| c.kind == boss_protocol::ConditionKind::DriverCreditState
                && c.evidence.contains("Running on AI credits"))
    );
    assert!(
        !conditions
            .iter()
            .any(|c| c.kind == boss_protocol::ConditionKind::DriverQuotaExhausted)
    );
    assert!(db.list_ready_executions().unwrap().iter().any(|e| e.id == execution.id));
    assert!(
        db.driver_availability()
            .unwrap()
            .blocked
            .iter()
            .all(|b| b.driver != "agy")
    );
}
