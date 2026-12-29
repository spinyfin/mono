//! Bedrock overflow-only routing, driven through the real allocation path.

use boss_protocol::{
    BedrockRoutingMode, ClaudeUsageCredits, DriverCreditState, DriverQuotaEntry, DriverQuotaLimit, DriverQuotaOutcome,
    DriverQuotaReading, DriverQuotaSnapshot, DriverQuotaWindow,
};
use tempfile::TempDir;

use super::launch_tests::decision_snapshot;
use super::*;
use crate::driver_exhaustion_tests::{now, quota};
use crate::test_support::{create_ready_chore_execution, create_test_chore_manual, create_test_product, open_db};

struct Fixture {
    _dir: TempDir,
    db: WorkDb,
    product_id: String,
}

/// Claude and Codex share the split; Bedrock is configured for 40% of it.
fn fixture(mode: BedrockRoutingMode) -> Fixture {
    let (dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit {
        bedrock: 40,
        ..DriverTrafficSplit::new(0, 30, 30, 0)
    })
    .unwrap();
    db.set_bedrock_routing_mode(mode).unwrap();
    let product_id = create_test_product(&db).id;
    Fixture {
        _dir: dir,
        db,
        product_id,
    }
}

fn overflow_fixture() -> Fixture {
    fixture(BedrockRoutingMode::OverflowOnly)
}

fn kiro_overflow_fixture() -> Fixture {
    let (dir, db) = open_db();
    db.set_driver_traffic_split(DriverTrafficSplit {
        bedrock: 40,
        kiro: 30,
        ..DriverTrafficSplit::new(0, 30, 0, 0)
    })
    .unwrap();
    db.set_bedrock_routing_mode(BedrockRoutingMode::OverflowOnly).unwrap();
    let product_id = create_test_product(&db).id;
    Fixture {
        _dir: dir,
        db,
        product_id,
    }
}

fn set_task_column(db: &WorkDb, task_id: &str, column: &str, value: &str) {
    db.connect()
        .unwrap()
        .execute(
            &format!("UPDATE tasks SET {column}=?2 WHERE id=?1"),
            params![task_id, value],
        )
        .unwrap();
}

/// A standard-reasoning, small-effort chore: work overflow may take.
fn routine_chore(fx: &Fixture, name: &str) -> boss_protocol::Task {
    let chore = create_test_chore_manual(&fx.db, &fx.product_id, name);
    set_task_column(&fx.db, &chore.id, "effort_level", "small");
    chore
}

fn exhaust(db: &WorkDb, driver: &str) {
    db.record_driver_exhaustion(driver, "another_execution", &quota(Some(now() + 3600)), now())
        .unwrap();
}

fn exhaust_subscriptions(db: &WorkDb) {
    exhaust(db, "claude");
    exhaust(db, "codex");
}

fn reach_bedrock_monthly_limit(fx: &Fixture, limit_usd: u32) {
    fx.db.set_bedrock_monthly_budget_usd(limit_usd).unwrap();
    let observed = now();
    let chore = create_test_chore_manual(&fx.db, &fx.product_id, format!("Bedrock spend {limit_usd}"));
    fx.db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET driver='bedrock' WHERE id=?1", [&chore.id])
        .unwrap();
    let execution = create_ready_chore_execution(&fx.db, &chore.id);
    let (_, run) = fx
        .db
        .start_execution_run(&execution.id, "agent-bedrock", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    let month_key = boss_engine_utils::format_local::local_month_key(observed).unwrap();
    fx.db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO bedrock_monthly_usage
                (run_id, month_key, model, input_tokens, output_tokens,
                 cache_creation_tokens, cache_read_tokens, recorded_at)
             VALUES (?1, ?2, 'global.amazon.ergo-1.0', ?3, 0, 0, 0, ?4)",
            params![run.id, month_key, i64::from(limit_usd) * 1_000_000, observed],
        )
        .unwrap();
    fx.db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET status='completed', finished_at=?2 WHERE id=?1",
            params![run.id, observed.to_string()],
        )
        .unwrap();
    fx.db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='completed', finished_at=?2 WHERE id=?1",
            params![execution.id, observed.to_string()],
        )
        .unwrap();
}

fn launch(fx: &Fixture, name: &str) -> WorkExecution {
    let chore = routine_chore(fx, name);
    create_ready_chore_execution(&fx.db, &chore.id)
}

fn placement(db: &WorkDb, execution_id: &str) -> (Option<String>, String) {
    let decision = db.get_execution_driver_decision(execution_id).unwrap().unwrap();
    (decision.driver, decision.reason.to_string())
}

fn dispatch_source(db: &WorkDb, execution_id: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT dispatch_not_before_source FROM work_executions WHERE id=?1",
            [execution_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn placed_driver(db: &WorkDb, execution_id: &str) -> String {
    let (driver, reason) = placement(db, execution_id);
    driver.unwrap_or_else(|| panic!("the run is not placed on a driver: {reason}"))
}

fn held(db: &WorkDb, execution_id: &str) -> DriverAllocationWait {
    let error = db.refresh_execution_driver_decision(execution_id).unwrap_err();
    error
        .downcast_ref::<DriverAllocationWait>()
        .unwrap_or_else(|| panic!("expected an allocation wait, got {error:#}"))
        .clone()
}

/// Held for the subscriptions alone: Bedrock was not considered.
fn assert_waits_for_subscriptions(db: &WorkDb, execution_id: &str) {
    let wait = held(db, execution_id);
    assert!(wait.overflow_from.is_empty(), "{wait}");
    assert!(!wait.drivers.iter().any(|driver| driver == "bedrock"), "{wait}");
    assert_eq!(placement(db, execution_id).1, REASON_ALLOCATION_WAIT);
}

fn claude_window_full(observed: i64, payable: bool) -> DriverQuotaSnapshot {
    let mut reading = DriverQuotaReading::from_windows(
        vec![
            DriverQuotaLimit::builder()
                .id("Current session")
                .label("Current session")
                .applies_to_dispatch(true)
                .used_percent(100.0)
                .window(DriverQuotaWindow::from_minutes(300))
                .resets_at_epoch_s(observed + 7200)
                .source("claude -p /usage")
                .build(),
        ],
        0,
    );
    reading.credits = Some(DriverCreditState {
        codex: None,
        enabled: Some(payable),
        remaining_credits: None,
        claude: Some(ClaudeUsageCredits {
            remaining_usd_cents: Some(if payable { 50_000 } else { 0 }),
            payable: Some(payable),
        }),
    });
    DriverQuotaSnapshot {
        entries: vec![DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: observed,
            outcome: DriverQuotaOutcome::Reading(reading),
        }],
        ..Default::default()
    }
}

#[test]
fn bedrock_takes_no_part_in_the_split_while_subscriptions_are_available() {
    let fx = overflow_fixture();
    for i in 0..30 {
        let execution = launch(&fx, &format!("available {i}"));
        assert_ne!(placed_driver(&fx.db, &execution.id), "bedrock");
        let exclusions = decision_snapshot(&fx.db, &execution.id)["exclusions"].to_string();
        assert!(exclusions.contains("bedrock excluded: overflow only"), "{exclusions}");
    }
}

#[test]
fn an_exhausted_subscription_redistributes_to_the_others_not_to_bedrock() {
    let fx = overflow_fixture();
    exhaust(&fx.db, "claude");
    for i in 0..20 {
        let execution = launch(&fx, &format!("one exhausted {i}"));
        assert_eq!(placed_driver(&fx.db, &execution.id), "codex");
    }
}

#[test]
fn routine_work_overflows_once_every_subscription_is_exhausted() {
    let fx = overflow_fixture();
    exhaust_subscriptions(&fx.db);
    for effort in ["trivial", "small", "medium"] {
        let chore = routine_chore(&fx, effort);
        set_task_column(&fx.db, &chore.id, "effort_level", effort);
        let execution = create_ready_chore_execution(&fx.db, &chore.id);
        assert_eq!(
            placement(&fx.db, &execution.id),
            (Some("bedrock".into()), REASON_SUBSCRIPTION_OVERFLOW.into()),
            "{effort}"
        );
        let mut exhausted: Vec<String> =
            serde_json::from_value(decision_snapshot(&fx.db, &execution.id)["exhausted_subscriptions"].clone())
                .unwrap();
        exhausted.sort();
        assert_eq!(exhausted, ["claude", "codex"]);
    }
}

#[test]
fn usable_credits_are_spent_before_overflow() {
    let fx = overflow_fixture();
    exhaust(&fx.db, "codex");
    let observed = now();
    fx.db
        .record_quota_snapshot(&claude_window_full(observed - 2, true), observed)
        .unwrap();
    let funded = launch(&fx, "covered by credits");
    assert_eq!(placed_driver(&fx.db, &funded.id), "claude");

    fx.db
        .record_quota_snapshot(&claude_window_full(observed - 1, false), observed)
        .unwrap();
    let spent = launch(&fx, "credits spent");
    assert_eq!(
        placement(&fx.db, &spent.id),
        (Some("bedrock".into()), REASON_SUBSCRIPTION_OVERFLOW.into())
    );
}

#[test]
fn a_full_bedrock_holds_the_run_and_says_why() {
    let fx = overflow_fixture();
    fx.db.set_bedrock_max_workers(1).unwrap();
    exhaust_subscriptions(&fx.db);
    let running = launch(&fx, "holds the only Bedrock slot");
    fx.db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status='running', driver='bedrock' WHERE id=?1",
            [&running.id],
        )
        .unwrap();

    let queued = launch(&fx, "waits for Bedrock");
    let wait = held(&fx.db, &queued.id);
    let label = wait.to_string();
    assert!(label.contains("Bedrock concurrency"), "{label}");
    assert!(label.contains("subscriptions exhausted: "), "{label}");
    assert_eq!(
        fx.db.get_execution(&queued.id).unwrap().dispatch_wait_reason.as_deref(),
        Some(label.as_str())
    );
}

#[test]
fn the_monthly_spending_limit_holds_overflow_work() {
    let fx = overflow_fixture();
    fx.db.set_bedrock_monthly_budget_usd(0).unwrap();
    exhaust_subscriptions(&fx.db);
    let execution = launch(&fx, "over the limit");

    let wait = held(&fx.db, &execution.id);
    assert!(wait.bedrock_budget.is_some(), "{wait}");
    let mut from = wait.overflow_from.clone();
    from.sort();
    assert_eq!(from, ["claude", "codex"]);
    assert!(wait.to_string().contains("subscriptions exhausted: "), "{wait}");
    assert_eq!(placement(&fx.db, &execution.id).1, REASON_ALLOCATION_WAIT);
}

#[test]
fn a_bedrock_budget_wait_returns_to_a_subscription_that_recovers_early() {
    let fx = overflow_fixture();
    reach_bedrock_monthly_limit(&fx, 1);
    let observed = now();
    let far_reset = observed + 365 * 24 * 3600;
    fx.db
        .record_driver_exhaustion("claude", "another_execution", &quota(Some(far_reset)), observed)
        .unwrap();
    fx.db
        .record_driver_exhaustion("codex", "another_execution", &quota(Some(far_reset)), observed)
        .unwrap();

    let queued = launch(&fx, "parked on Bedrock budget");
    let wait = held(&fx.db, &queued.id);
    assert!(wait.bedrock_budget.is_some(), "{wait}");
    let parked = fx.db.get_execution(&queued.id).unwrap();
    assert_eq!(dispatch_source(&fx.db, &queued.id).as_deref(), Some("bedrock_budget"));
    assert!(parked.dispatch_not_before.is_some(), "{parked:?}");

    assert!(fx.db.clear_driver_refusal("claude").unwrap());

    let recovered = fx.db.get_execution(&queued.id).unwrap();
    assert_eq!(placed_driver(&fx.db, &queued.id), "claude");
    assert!(recovered.dispatch_not_before.is_none(), "{recovered:?}");
    assert!(dispatch_source(&fx.db, &queued.id).is_none());
}

#[test]
fn a_busy_subscription_does_not_trigger_overflow() {
    let fx = kiro_overflow_fixture();
    let live: Vec<String> = (0..4)
        .map(|i| {
            let chore = routine_chore(&fx, &format!("live Kiro {i}"));
            set_task_column(&fx.db, &chore.id, "driver", "kiro");
            let execution = create_ready_chore_execution(&fx.db, &chore.id);
            fx.db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status='running', driver='kiro' WHERE id=?1",
                    [&execution.id],
                )
                .unwrap();
            execution.id
        })
        .collect();
    let observed = now();
    fx.db
        .record_live_provider_refusal(
            "kiro",
            &live[0],
            boss_engine_driver::kiro::credit_rate_limit::MESSAGE,
            observed + 300,
            observed,
            true,
        )
        .unwrap();
    exhaust(&fx.db, "claude");

    let queued = launch(&fx, "waits for the busy subscription");
    let wait = held(&fx.db, &queued.id);
    assert!(wait.kiro_concurrency, "{wait}");
    assert!(wait.overflow_from.is_empty(), "{wait}");
    assert!(!wait.drivers.iter().any(|driver| driver == "bedrock"), "{wait}");
    assert_eq!(placement(&fx.db, &queued.id).1, REASON_ALLOCATION_WAIT);
}

#[test]
fn a_cli_refused_subscription_does_not_trigger_overflow() {
    let fx = overflow_fixture();
    fx.db
        .record_driver_cli_admission("claude", Some("CLI admission refused"))
        .unwrap();
    exhaust(&fx.db, "codex");

    let queued = launch(&fx, "waits for the CLI-refused subscription");
    assert_waits_for_subscriptions(&fx.db, &queued.id);
}

#[test]
fn a_signed_out_subscription_does_not_trigger_overflow() {
    let fx = overflow_fixture();
    fx.db
        .record_driver_credential_failure(&boss_engine_driver::DriverCredentialsUnavailable::new(
            "claude",
            "credentials missing",
        ))
        .unwrap();
    exhaust(&fx.db, "codex");

    let queued = launch(&fx, "waits for the signed-out subscription");
    assert_waits_for_subscriptions(&fx.db, &queued.id);
}

#[test]
fn work_that_is_not_routine_waits_for_its_subscription() {
    let fx = overflow_fixture();
    exhaust_subscriptions(&fx.db);
    for (column, value) in [
        ("effort_level", "large"),
        ("effort_level", "max"),
        ("effort_level", ""),
        ("reasoning", "investigation"),
        // A pin is a choice: pinned work waits for that subscription.
        ("driver", "claude"),
    ] {
        let chore = routine_chore(&fx, &format!("{column}={value}"));
        set_task_column(&fx.db, &chore.id, column, value);
        let execution = create_ready_chore_execution(&fx.db, &chore.id);
        assert_waits_for_subscriptions(&fx.db, &execution.id);
    }

    let chore = routine_chore(&fx, "CI remediation");
    let execution = fx
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::CiRemediation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    assert_waits_for_subscriptions(&fx.db, &execution.id);
}

#[test]
fn new_work_returns_to_a_recovered_subscription_and_running_work_stays() {
    let fx = overflow_fixture();
    exhaust_subscriptions(&fx.db);
    // Both are placed before either takes a Bedrock concurrency slot.
    let running = launch(&fx, "started during overflow");
    let queued = launch(&fx, "queued during overflow");
    assert_eq!(placed_driver(&fx.db, &queued.id), "bedrock");
    assert_eq!(
        fx.db.claim_execution_for_dispatch(&running.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    assert_eq!(
        fx.db.get_execution_driver_slug(&running.id).unwrap().as_deref(),
        Some("bedrock")
    );

    assert!(fx.db.clear_driver_refusal("claude").unwrap());

    let fresh = launch(&fx, "after recovery");
    assert_eq!(placed_driver(&fx.db, &fresh.id), "claude");
    fx.db.refresh_execution_driver_decision(&queued.id).unwrap();
    assert_eq!(placed_driver(&fx.db, &queued.id), "claude");
    assert_eq!(
        fx.db.get_execution_driver_slug(&running.id).unwrap().as_deref(),
        Some("bedrock")
    );
    assert_eq!(
        placement(&fx.db, &running.id),
        (Some("bedrock".into()), REASON_SUBSCRIPTION_OVERFLOW.into())
    );
}

#[test]
fn share_of_split_stays_the_default_and_behaves_as_before() {
    let (_dir, db) = open_db();
    let setting = db.bedrock_routing_setting().unwrap();
    assert_eq!(setting.mode, BedrockRoutingMode::ShareOfSplit);
    assert!(!setting.overflow_only());

    let fx = fixture(BedrockRoutingMode::ShareOfSplit);
    let drivers: std::collections::BTreeSet<String> = (0..40)
        .map(|i| placed_driver(&fx.db, &launch(&fx, &format!("split {i}")).id))
        .collect();
    assert!(drivers.contains("bedrock"), "{drivers:?}");

    // At 0% share Bedrock receives nothing, even with every subscription out.
    fx.db
        .set_driver_traffic_split(DriverTrafficSplit::new(0, 50, 50, 0))
        .unwrap();
    exhaust_subscriptions(&fx.db);
    let execution = launch(&fx, "no overflow by default");
    assert_waits_for_subscriptions(&fx.db, &execution.id);
}

#[test]
fn either_kill_switch_stops_overflow() {
    // The overflow switch off ignores the stored mode: Bedrock is a split share again.
    let fx = overflow_fixture();
    fx.db.set_bedrock_overflow_enforcement(false).unwrap();
    assert!(!fx.db.bedrock_routing_setting().unwrap().overflow_only());
    let drivers: std::collections::BTreeSet<String> = (0..40)
        .map(|i| placed_driver(&fx.db, &launch(&fx, &format!("switched off {i}")).id))
        .collect();
    assert!(drivers.contains("bedrock"), "{drivers:?}");

    // Bedrock traffic off keeps it away from overflow too.
    let fx = overflow_fixture();
    fx.db.set_metadata("bedrock_traffic_allocation", "false").unwrap();
    exhaust_subscriptions(&fx.db);
    let execution = launch(&fx, "Bedrock disabled");
    assert_waits_for_subscriptions(&fx.db, &execution.id);
}
