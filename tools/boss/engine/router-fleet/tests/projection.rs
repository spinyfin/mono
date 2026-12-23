use boss_engine_driver::kiro::credit_rate_limit::MESSAGE;
use boss_engine_router_fleet::load_fleet_snapshot;
use boss_protocol::{
    CreateChoreInput, CreateExecutionInput, CreateProductInput, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE,
    DRIVER_SLUG_KIRO, ExecutionKind, ExecutionStatus,
};
use boss_work_db::WorkDb;
use boss_work_db_fixtures::WorkDbFixtures;

fn running_execution(db: &WorkDb, driver: &str) -> String {
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name(format!("product {driver}"))
                .repo_remote_url("https://github.com/test/repo")
                .build(),
        )
        .unwrap();
    let chore = db
        .fixture_chore(CreateChoreInput::builder().product_id(product.id).name("chore").build())
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_execution_run(&execution.id, "agent", "repo", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    db.record_execution_launch_config(&execution.id, driver, "model", None)
        .unwrap();
    execution.id
}

#[test]
fn snapshot_carries_live_limiter_state_for_bedrock_and_kiro() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = WorkDb::open(dir.path().join("work.db")).unwrap();

    let idle = load_fleet_snapshot(&db, wall_clock_now()).unwrap();
    let bedrock = idle.drivers[DRIVER_SLUG_BEDROCK].concurrency.as_ref().unwrap();
    assert_eq!((bedrock.limit, bedrock.occupancy), (1, 0));
    assert_eq!(bedrock.next_eligible_at, None);
    assert_eq!(idle.drivers[DRIVER_SLUG_KIRO].concurrency, None, "Kiro is uncapped");
    assert_eq!(idle.drivers[DRIVER_SLUG_CLAUDE].concurrency, None);

    running_execution(&db, DRIVER_SLUG_BEDROCK);
    let kiro = running_execution(&db, DRIVER_SLUG_KIRO);
    let observed = wall_clock_now();
    db.record_live_provider_refusal(DRIVER_SLUG_KIRO, &kiro, MESSAGE, observed + 300, observed, true)
        .unwrap();

    let now = wall_clock_now();
    let busy = load_fleet_snapshot(&db, now).unwrap();
    for driver in [DRIVER_SLUG_BEDROCK, DRIVER_SLUG_KIRO] {
        let cap = busy.drivers[driver].concurrency.as_ref().unwrap();
        assert_eq!((cap.limit, cap.occupancy), (1, 1), "{driver}");
        assert!(cap.at_limit());
        assert_eq!(cap.next_eligible_at, Some(now + 60));
        assert!(cap.reason.as_deref().unwrap().contains("(1/1)"), "{cap:?}");
    }
    let kiro_reason = busy.drivers[DRIVER_SLUG_KIRO]
        .concurrency
        .as_ref()
        .unwrap()
        .reason
        .clone();
    assert!(kiro_reason.unwrap().contains(MESSAGE));

    db.set_bedrock_concurrency_cap(false).unwrap();
    let uncapped = load_fleet_snapshot(&db, now).unwrap();
    assert_eq!(uncapped.drivers[DRIVER_SLUG_BEDROCK].concurrency, None);
}

/// The limiter recovers on the wall clock, so the signal must be current.
fn wall_clock_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
