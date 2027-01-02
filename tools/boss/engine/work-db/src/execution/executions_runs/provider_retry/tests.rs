//! Exhaustion of an execution that is not bound to a work item.

use boss_event_bus::TopicFilter;

use super::*;
use crate::test_support::{create_test_product, open_db};

#[tokio::test]
async fn exhausted_automation_triage_with_stall_moves_disabled_fails_and_settles_its_run() {
    let (_dir, db) = open_db();
    db.set_provider_stall_move(false).unwrap();
    let product = create_test_product(&db);
    let automation = db
        .create_automation(boss_protocol::CreateAutomationInput {
            product_id: product.id.clone(),
            name: "clippy sweep".to_owned(),
            repo_remote_url: None,
            trigger: boss_protocol::AutomationTrigger::Schedule {
                cron: "0 3 * * *".to_owned(),
                timezone: "UTC".to_owned(),
            },
            standing_instruction: "Fix any clippy warnings.".to_owned(),
            open_task_limit: 1,
            catch_up_window_secs: None,
            enabled: true,
            created_via: None,
        })
        .unwrap();
    let execution = db
        .create_automation_triage_execution(&automation.id, "git@github.com:spinyfin/mono.git")
        .unwrap();
    db.record_automation_run_and_advance(
        crate::AutomationFireRecord::builder()
            .automation_id(automation.id.clone())
            .scheduled_for(1_700_000_000)
            .started_at(1_700_000_000)
            .outcome(boss_protocol::AUTOMATION_OUTCOME_FAILED_WILL_RETRY)
            .triage_execution_id(execution.id.clone())
            .next_due_at(1_700_086_400)
            .build(),
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', transient_failure_count=?2 WHERE id=?1",
            params![execution.id, MAX_BEDROCK_RETRIES],
        )
        .unwrap();
    let signal = boss_engine_driver::ProviderLimitSignal {
        kind: boss_engine_driver::ProviderLimitKind::RateLimit,
        provider_message: "ThrottlingException: Too many requests".to_owned(),
        reset_epoch_s: None,
        retry_after_secs: None,
    };
    let mut terminal = db
        .event_bus()
        .subscribe(TopicFilter::kind(boss_event_bus::EventKind::ExecutionTerminal));

    let outcome = db
        .requeue_provider_limit(
            &execution.id,
            boss_protocol::DRIVER_SLUG_BEDROCK,
            &signal,
            1_700_000_100,
            "bedrock provider limit: throttled",
        )
        .unwrap();

    assert!(matches!(outcome, ProviderLimitRequeue::RetryBudgetExhausted));
    assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Failed);
    let executions: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1",
            [&automation.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(executions, 1, "no successor is created");
    let run = db.automation_run_for_triage_execution(&execution.id).unwrap().unwrap();
    assert_eq!(run.outcome, boss_protocol::AUTOMATION_OUTCOME_FAILED_GAVE_UP);
    assert!(run.finished_at.is_some());
    assert!(
        db.list_attention_items_for_work_item(&product.id)
            .unwrap()
            .iter()
            .any(|item| item.kind == ATTENTION_KIND_RECOVERY_EXHAUSTED)
    );
    assert!(matches!(
        terminal.recv().await,
        Some(Event::ExecutionTerminal { execution_id, .. }) if execution_id == execution.id
    ));
}
