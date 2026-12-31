//! The facade must build and drive the production completion handler, and the
//! handler must act on the very staged-command and hold objects the caller owns.

use std::sync::Arc;

use boss_completion_service_fixtures::{StubPrDetector, TestHarness};
use boss_engine_completion::StopOutcome;
use boss_engine_completion::codex_unobserved_command::UnobservedCommandTracker;
use boss_engine_completion::hold_registry::HoldRegistry;
use boss_work_db_test_support::{
    create_ready_chore_execution, create_test_chore, create_test_product, open_with_cached_schema,
};

#[tokio::test]
async fn production_handler_shares_the_callers_staged_commands_and_holds() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Detect worker stop");
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    db.start_execution_run(
        &execution.id,
        "worker-1",
        "mono",
        "lease-1",
        "mono-agent-001",
        dir.path().to_str().unwrap(),
    )
    .unwrap();

    let staged = Arc::new(UnobservedCommandTracker::default());
    let holds = Arc::new(HoldRegistry::new());
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_staged_unobserved_commands(staged.clone())
        .with_hold_registry(holds.clone());

    holds.hold(&execution.id, Some("operator".to_owned()), 0);
    staged.record(&execution.id, "boss propose done --outcome delivered");
    assert_eq!(
        handler.on_stop(&execution.id).await,
        StopOutcome::Held {
            reason: Some("operator".to_owned())
        }
    );
    assert!(probes.snapshot().is_empty());
    assert!(staged.has_unobserved_proposal(&execution.id));

    assert!(holds.release(&execution.id));
    assert_eq!(handler.on_stop(&execution.id).await, StopOutcome::AwaitingInput);
    assert_eq!(probes.snapshot().len(), 1);
    assert!(!staged.has_unobserved_proposal(&execution.id));
}
