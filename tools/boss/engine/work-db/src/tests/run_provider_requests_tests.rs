//! Per-run model-gateway figures are replaced by each sync of the execution's
//! request log, so reading a log again never counts it twice.

use super::*;

use boss_engine_storage_values::provider_requests::ProviderRequestRecord;

fn running_execution(label: &str) -> (WorkDb, String, String) {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("provider-requests")).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), label);
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    let (_, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            "/tmp/mono-agent-001",
        )
        .unwrap();
    (db, execution.id, run.id)
}

fn provider(name: &str, requests: i64) -> ProviderRequestRecord {
    ProviderRequestRecord::builder()
        .serving_provider(name)
        .requests(requests)
        .throttled(1)
        .failed(2)
        .uncosted(3)
        .prompt_tokens(100)
        .cached_tokens(60)
        .cache_write_tokens(5)
        .completion_tokens(20)
        .reported_cost_nanos(123_450)
        .build()
}

#[test]
fn a_sync_replaces_the_rows_and_a_repeat_changes_nothing() {
    let (db, execution_id, run_id) = running_execution("replace");
    let first = [provider("Morph", 4), provider("", 1)];

    assert!(db.sync_provider_requests(&execution_id, &first).unwrap());
    assert!(!db.sync_provider_requests(&execution_id, &first).unwrap());
    assert_eq!(
        db.provider_requests_for_execution(&execution_id).unwrap(),
        vec![
            (run_id.clone(), provider("", 1)),
            (run_id.clone(), provider("Morph", 4))
        ]
    );

    assert!(
        db.sync_provider_requests(&execution_id, &[provider("Morph", 6)])
            .unwrap()
    );
    assert_eq!(
        db.provider_requests_for_execution(&execution_id).unwrap(),
        vec![(run_id, provider("Morph", 6))]
    );
}

#[test]
fn an_execution_without_a_run_row_records_nothing() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("provider-requests-unrun")).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "unrun");
    let execution = create_ready_chore_execution(&db, chore.id.clone());

    assert!(
        !db.sync_provider_requests(&execution.id, &[provider("Morph", 1)])
            .unwrap()
    );
    assert!(db.provider_requests_for_execution(&execution.id).unwrap().is_empty());
}
