use super::*;
use boss_engine_driver::ProgressIdentityStore;

fn start_run_on_host_for_test(db: &WorkDb, host_id: &str) -> String {
    let product = create_test_product_named(db, "p");
    let chore = create_test_chore_manual(db, product.id.clone(), "c");
    let execution = request_manual_execution(db, chore.id.clone());
    db.start_execution_run_on_host(
        &execution.id,
        "worker-1",
        "mono",
        "lease-1",
        "ws-1",
        "/tmp/ws-1",
        host_id,
    )
    .unwrap();
    execution.id
}

#[test]
fn launched_model_reads_execution_row() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("launched-model-store")).unwrap();
    assert_eq!(db.launched_model("missing-execution").unwrap(), None);

    let unset = start_run_on_host_for_test(&db, "local");
    assert_eq!(db.launched_model(&unset).unwrap(), None);

    let openrouter = start_run_on_host_for_test(&db, "local");
    db.record_execution_launch_config(&openrouter, "openrouter", "deepseek/deepseek-v4.1-flash-1214", None)
        .unwrap();
    assert_eq!(
        db.launched_model(&openrouter).unwrap().as_deref(),
        Some("deepseek/deepseek-v4.1-flash-1214"),
    );

    let bedrock = start_run_on_host_for_test(&db, "local");
    db.record_execution_launch_config(&bedrock, "bedrock", "global.amazon.ergo-1.0", None)
        .unwrap();
    assert_eq!(
        db.launched_model(&bedrock).unwrap().as_deref(),
        Some("global.amazon.ergo-1.0"),
    );
}
