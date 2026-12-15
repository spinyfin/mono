//! Post-start driver failure streaks and progression-strike suppression tests.

use super::*;
use crate::progression_ladder::LadderReason;
use crate::test_support::{create_test_chore_manual, create_test_product};
use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus, FailureStreakPhase};

const HOUR: i64 = 3600;
const ENOTFOUND_ERROR: &str = "api_error (auto-resume attempt 1/3): API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)";

fn now() -> i64 {
    boss_engine_utils::epoch_time::now_epoch_secs()
}

struct Fx {
    db: WorkDb,
    product: String,
}

fn fx() -> Fx {
    let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
    let product = create_test_product(&db).id;
    Fx { db, product }
}

impl Fx {
    fn sql(&self, sql: &str) {
        self.db.connect().unwrap().execute_batch(sql).unwrap();
    }

    /// A chore stuck in `blocked: merge_conflict` past the progression grace window.
    fn stuck_chore(&self, name: &str) -> String {
        let id = create_test_chore_manual(&self.db, &self.product, name).id;
        self.sql(&format!(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'merge_conflict' WHERE id = '{id}';
             UPDATE task_status_audit SET changed_at = CAST(changed_at AS INTEGER) - {} WHERE work_item_id = '{id}';",
            3 * HOUR
        ));
        id
    }

    /// Insert a finished post-start execution of `kind` with `driver`, `status`,
    /// optional `last_error`, and epoch timestamp `at_epoch`.
    fn post_start_run(
        &self,
        work_item_id: &str,
        kind: ExecutionKind,
        driver: &str,
        status: &str,
        error: Option<&str>,
        at_epoch: i64,
    ) -> String {
        let id = self
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(work_item_id)
                    .kind(kind)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap()
            .id;
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions
                 SET status = ?2, driver = ?3, created_at = ?4, started_at = ?4, finished_at = ?4,
                     last_error = ?5, launch_failed = 0, pre_start_failure_count = 0
                 WHERE id = ?1",
                params![id, status, driver, at_epoch.to_string(), error],
            )
            .unwrap();
        id
    }

    fn progression_run(&self, work_item_id: &str, driver: &str, status: &str, error: Option<&str>, at: i64) -> String {
        let id = self.post_start_run(work_item_id, ExecutionKind::Progression, driver, status, error, at);
        self.db
            .record_progression_episode(&id, "fp_1", "S5_merge_conflict")
            .unwrap();
        id
    }

    fn open_question(&self, work_item_id: &str) -> Option<boss_protocol::OperatorQuestionRecord> {
        self.db
            .list_operator_questions(work_item_id)
            .unwrap()
            .into_iter()
            .find(|q| q.status == boss_protocol::OperatorQuestionStatus::Open)
    }
}

#[test]
fn fires_at_five_consecutive_cross_item_failures_and_clears_on_success() {
    let fx = fx();
    let item_a = fx.stuck_chore("Item A");
    let item_b = fx.stuck_chore("Item B");
    let item_c = fx.stuck_chore("Item C");
    let t0 = now() - 10 * HOUR;

    // 4 failures across 2 items: still below threshold of 5.
    fx.progression_run(&item_a, "agy", "failed", Some("no disposition"), t0);
    fx.progression_run(&item_b, "agy", "orphaned", Some("worker lost"), t0 + 100);
    fx.progression_run(&item_a, "agy", "abandoned", Some("session died"), t0 + 200);
    fx.progression_run(&item_b, "agy", "failed", Some("no disposition"), t0 + 300);
    assert!(
        fx.db.active_post_start_failure_streaks().unwrap().is_empty(),
        "4 cross-item failures must not fire"
    );

    // 5th consecutive failure: fires with full metadata.
    let fifth = fx.progression_run(&item_c, "agy", "failed", None, t0 + 400);
    // Simulate `fail_progression_execution`, which records error on work_runs.error_text.
    fx.db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO work_runs (id, execution_id, agent_id, status, error_text, created_at)
             VALUES ('run_5', ?1, 'progression-1', 'failed', 'no disposition', ?2)",
            params![fifth, (t0 + 400).to_string()],
        )
        .unwrap();

    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    let alert = &alerts[0];
    assert_eq!(alert.driver, "agy");
    assert_eq!(alert.worker_kind, "progression");
    assert_eq!(alert.phase, FailureStreakPhase::PostStart);
    assert_eq!(alert.consecutive_failures, 5);
    assert_eq!(alert.distinct_work_items, Some(3));
    assert_eq!(alert.first_failure_epoch_s, t0);
    assert_eq!(alert.latest_failure_epoch_s, t0 + 400);
    assert_eq!(alert.latest_execution_id, fifth);
    assert_eq!(alert.latest_error, "no disposition");

    // A 6th failure increments the live count and updates the latest error.
    let sixth = fx.progression_run(&item_a, "agy", "failed", Some("driver crashed"), t0 + 500);
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].consecutive_failures, 6);
    assert_eq!(alerts[0].first_failure_epoch_s, t0);
    assert_eq!(alerts[0].latest_failure_epoch_s, t0 + 500);
    assert_eq!(alerts[0].latest_execution_id, sixth);
    assert_eq!(alerts[0].latest_error, "driver crashed");

    // Success for a DIFFERENT worker kind (`standard`) on the same driver must NOT clear it.
    fx.post_start_run(
        &item_a,
        ExecutionKind::TaskImplementation,
        "agy",
        "completed",
        None,
        t0 + 600,
    );
    assert_eq!(
        fx.db.active_post_start_failure_streaks().unwrap().len(),
        1,
        "agy implementation success must not clear agy progression alert"
    );

    // Success for a DIFFERENT driver (`codex`) on `progression` must NOT clear it.
    fx.progression_run(&item_a, "codex", "completed", None, t0 + 650);
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 1);

    // Next successful run for `(agy, progression)` clears the alert immediately.
    fx.progression_run(&item_c, "agy", "completed", None, t0 + 700);
    assert!(
        fx.db.active_post_start_failure_streaks().unwrap().is_empty(),
        "a successful run for the same (driver, worker kind) must clear the alert"
    );
}

#[test]
fn five_failures_on_a_single_work_item_do_not_trip_driver_alert() {
    let fx = fx();
    let item_a = fx.stuck_chore("Broken Item A");
    let item_b = fx.stuck_chore("Item B");
    let t0 = now() - 10 * HOUR;

    for i in 0..5 {
        fx.post_start_run(
            &item_a,
            ExecutionKind::RevisionImplementation,
            "codex",
            "failed",
            Some("build failed"),
            t0 + i * 60,
        );
    }
    assert!(
        fx.db.active_post_start_failure_streaks().unwrap().is_empty(),
        "5 failures on a single work item must not blame the driver"
    );

    // Once a second distinct work item also fails, the 6-run cross-item streak fires.
    fx.post_start_run(
        &item_b,
        ExecutionKind::TaskImplementation,
        "codex",
        "failed",
        Some("build failed on B"),
        t0 + 5 * 60,
    );
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0].driver, "codex");
    assert_eq!(alerts[0].worker_kind, "standard");
    assert_eq!(alerts[0].consecutive_failures, 6);
    assert_eq!(alerts[0].distinct_work_items, Some(2));
}

#[test]
fn excludes_environment_unreachable_pre_start_launch_failures_and_cancellations() {
    let fx = fx();
    let item_a = fx.stuck_chore("Item A");
    let item_b = fx.stuck_chore("Item B");
    let t0 = now() - 10 * HOUR;

    // 5 host-unreachable failures across 2 items must NOT trigger a driver alert.
    for (i, item) in [&item_a, &item_b, &item_a, &item_b, &item_a].iter().enumerate() {
        fx.progression_run(item, "agy", "failed", Some(ENOTFOUND_ERROR), t0 + i as i64 * 60);
    }
    assert!(
        fx.db.active_post_start_failure_streaks().unwrap().is_empty(),
        "environment-unreachable failures must be excluded from post-start streaks"
    );

    // 4 genuine failures + 1 launch failure + 1 cancelled + 1 env failure = still only 4 genuine.
    fx.progression_run(&item_a, "codex", "failed", Some("no disposition"), t0);
    fx.progression_run(&item_b, "codex", "failed", Some("no disposition"), t0 + 10);
    let launch_fail = fx.progression_run(&item_a, "codex", "failed", Some("hook trust"), t0 + 20);
    fx.sql(&format!(
        "UPDATE work_executions SET launch_failed = 1 WHERE id = '{launch_fail}'"
    ));
    fx.progression_run(&item_b, "codex", "cancelled", None, t0 + 30);
    fx.progression_run(&item_a, "codex", "failed", Some(ENOTFOUND_ERROR), t0 + 40);
    fx.progression_run(&item_a, "codex", "failed", Some("no disposition"), t0 + 50);
    fx.progression_run(&item_b, "codex", "failed", Some("no disposition"), t0 + 60);
    assert!(
        fx.db.active_post_start_failure_streaks().unwrap().is_empty(),
        "excluded runs must not count toward threshold"
    );

    // 5th genuine failure completes the streak (excluded runs in between did not break it).
    fx.progression_run(&item_a, "codex", "failed", Some("no disposition"), t0 + 70);
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0].consecutive_failures, 5);
    assert_eq!(alerts[0].distinct_work_items, Some(2));
}

/// Cross-item post-start driver failure streak raises one driver alert and zero
/// per-item "could not unstick" cards, even when multiple items each failed
/// twice. After a successful run clears the alert, those outage failures still
/// do not blame the items, and fresh post-recovery failures resume accruing
/// item strikes normally.
#[test]
fn cross_item_streak_raises_one_alert_and_no_item_cards_and_strikes_resume_after_clear() {
    let fx = fx();
    let item_1 = fx.stuck_chore("Stuck item 1");
    let item_2 = fx.stuck_chore("Stuck item 2");
    let item_3 = fx.stuck_chore("Stuck item 3");
    let item_4 = fx.stuck_chore("Stuck item 4");
    let t0 = now() - 24 * HOUR;

    // Simulate the incident: `agy` fails 6 progression runs across 3 items (2
    // failures each on item_1, item_2, item_3), all outside the 6h cooldown.
    for (idx, item) in [&item_1, &item_2, &item_3, &item_1, &item_2, &item_3]
        .iter()
        .enumerate()
    {
        fx.progression_run(item, "agy", "failed", Some("no disposition"), t0 + idx as i64 * 60);
    }

    // One fleet-level driver alert is active.
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0].driver, "agy");
    assert_eq!(alerts[0].worker_kind, "progression");
    assert_eq!(alerts[0].consecutive_failures, 6);
    assert_eq!(alerts[0].distinct_work_items, Some(3));

    // None of the three items are marked `infrastructure_failing`, and a
    // progression sweep raises ZERO per-item "could not unstick" cards.
    for item in [&item_1, &item_2, &item_3] {
        let clauses = fx.db.progression_clauses(item).unwrap().unwrap();
        assert!(
            !clauses.infrastructure_failing,
            "item {item} must not accrue strikes during an active driver streak: {clauses:?}"
        );
        let state = fx.db.progression_ladder_state(item, "S5_merge_conflict").unwrap();
        assert!(
            state.runs.iter().all(|run| run.driver_streak_failed),
            "every outage run must be tagged driver_streak_failed: {state:?}"
        );
    }
    let pass = fx.db.mint_progression_executions().unwrap();
    assert!(
        pass.asked.is_empty(),
        "no per-item 'could not unstick' cards may be filed while the driver streak is active: {pass:?}"
    );
    for item in [&item_1, &item_2, &item_3] {
        assert!(fx.open_question(item).is_none(), "{item} must have no card");
    }

    // Cancel the freshly minted ready runs so we can simulate recovery cleanly.
    fx.sql("UPDATE work_executions SET status = 'cancelled' WHERE status = 'ready'");

    // Driver recovers: a successful progression run on item_4 clears the alert.
    fx.progression_run(&item_4, "agy", "completed", None, now() - 12 * HOUR);
    assert!(
        fx.db.active_post_start_failure_streaks().unwrap().is_empty(),
        "recovery run must clear the driver alert"
    );

    // Earlier outage failures must NOT retroactively file item cards after recovery.
    for item in [&item_1, &item_2, &item_3] {
        assert!(
            !fx.db.progression_clauses(item).unwrap().unwrap().infrastructure_failing,
            "outage runs on {item} must not become retroactive strikes after recovery"
        );
    }

    // Strikes resume counting normally once the alert has cleared: two fresh
    // failures on item_1 while the driver is healthy DO raise item_1's card.
    fx.progression_run(&item_1, "agy", "failed", Some("timeout on item 1"), now() - 10 * HOUR);
    assert!(
        !fx.db
            .progression_clauses(&item_1)
            .unwrap()
            .unwrap()
            .infrastructure_failing,
        "one post-recovery failure is below the 2-strike item cap"
    );
    fx.progression_run(&item_1, "agy", "failed", Some("timeout on item 1"), now() - 9 * HOUR);
    assert!(
        fx.db
            .progression_clauses(&item_1)
            .unwrap()
            .unwrap()
            .infrastructure_failing,
        "two post-recovery failures on one item must trip infrastructure_failing"
    );
    let after_recovery = fx.db.mint_progression_executions().unwrap();
    assert_eq!(after_recovery.asked.len(), 1, "{after_recovery:?}");
    assert_eq!(after_recovery.asked[0].work_item_id, item_1);
    assert_eq!(after_recovery.asked[0].reason, LadderReason::InfrastructureFailure);
    assert!(fx.open_question(&item_1).is_some());
    assert!(fx.open_question(&item_2).is_none());
    assert!(fx.open_question(&item_3).is_none());
}

/// A healthy driver with an isolated item failure pair (2 consecutive failures
/// on 1 item) raises no driver alert and still raises the per-item "could not
/// unstick" card.
#[test]
fn healthy_driver_with_isolated_item_failure_pair_still_raises_item_card() {
    let fx = fx();
    let healthy_item = fx.stuck_chore("Healthy item");
    let failing_item = fx.stuck_chore("Isolated failing item");
    let t0 = now() - 20 * HOUR;

    fx.progression_run(&healthy_item, "agy", "completed", None, t0);
    fx.progression_run(&failing_item, "agy", "failed", Some("no disposition"), t0 + 100);
    fx.progression_run(&failing_item, "agy", "failed", Some("no disposition"), t0 + 200);

    assert!(
        fx.db.active_post_start_failure_streaks().unwrap().is_empty(),
        "an isolated item failure pair must not trip the driver alert"
    );
    let pass = fx.db.mint_progression_executions().unwrap();
    assert_eq!(pass.asked.len(), 1, "{pass:?}");
    assert_eq!(pass.asked[0].work_item_id, failing_item);
    assert_eq!(pass.asked[0].reason, LadderReason::InfrastructureFailure);
    assert!(fx.open_question(&failing_item).is_some());
}

/// If a sweep pass filed an item card after runs 1-2 failed on item_1, and
/// runs 3-5 subsequently fail on other items revealing a cross-item driver
/// streak, the next pass withdraws that premature card automatically.
#[test]
fn premature_item_card_is_withdrawn_once_cross_item_driver_streak_trips() {
    let fx = fx();
    let item_1 = fx.stuck_chore("Item 1");
    let item_2 = fx.stuck_chore("Item 2");
    let item_3 = fx.stuck_chore("Item 3");
    let item_4 = fx.stuck_chore("Item 4");
    let t0 = now() - 20 * HOUR;

    // Runs 1-2 fail on item_1 alone -> looks isolated, so pass files a card.
    fx.progression_run(&item_1, "agy", "failed", Some("no disposition"), t0);
    fx.progression_run(&item_1, "agy", "failed", Some("no disposition"), t0 + 60);
    let first_pass = fx.db.mint_progression_executions().unwrap();
    assert_eq!(first_pass.asked.len(), 1);
    assert_eq!(first_pass.asked[0].work_item_id, item_1);
    assert!(fx.open_question(&item_1).is_some());
    fx.sql("UPDATE work_executions SET status = 'cancelled' WHERE status = 'ready'");

    // Runs 3-5 fail on items 2, 3, 4 -> now it is a 5-run cross-item streak.
    fx.progression_run(&item_2, "agy", "failed", Some("no disposition"), t0 + 120);
    fx.progression_run(&item_3, "agy", "failed", Some("no disposition"), t0 + 180);
    fx.progression_run(&item_4, "agy", "failed", Some("no disposition"), t0 + 240);

    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 1);
    let second_pass = fx.db.mint_progression_executions().unwrap();
    assert_eq!(
        second_pass.retracted,
        vec![item_1.clone()],
        "premature card must be withdrawn once the cross-item streak trips: {second_pass:?}"
    );
    assert!(fx.open_question(&item_1).is_none());
}

#[test]
fn excludes_provider_limit_requeues_using_structured_terminal_cause() {
    let fx = fx();
    let item_a = fx.stuck_chore("Item A");
    let item_b = fx.stuck_chore("Item B");
    let t0 = now() - 10 * HOUR;

    // 1. A run of 6 provider-limit requeues across 2 items must NOT raise an alert.
    let signal = boss_engine_driver::ProviderLimitSignal {
        kind: boss_engine_driver::ProviderLimitKind::RateLimit,
        reset_epoch_s: Some(t0 + HOUR),
        retry_after_secs: Some(3600),
        provider_message: "kiro quota exhausted: ThrottlingException CREDIT_CONSUMPTION_RATE_EXCEEDED".to_owned(),
    };
    for (i, item) in [&item_a, &item_b, &item_a, &item_b, &item_a, &item_b]
        .iter()
        .enumerate()
    {
        let exec_id = fx.post_start_run(
            item,
            ExecutionKind::TaskImplementation,
            "kiro",
            "running",
            None,
            t0 + i as i64 * 60,
        );
        fx.db
            .requeue_provider_limit(
                &exec_id,
                "kiro",
                &signal,
                t0 + i as i64 * 60 + 5,
                "Requeued after kiro provider limit: kiro quota exhausted: ThrottlingException",
            )
            .unwrap();
    }
    assert!(
        fx.db.active_post_start_failure_streaks().unwrap().is_empty(),
        "provider-limit requeues must not raise a post-start failure streak"
    );

    // 2. Structured classification governs, not message text:
    //    - An execution with `terminal_cause = 'provider_limit'` and an arbitrary
    //      non-quota message is still excluded.
    let non_quota_msg_exec = fx.post_start_run(
        &item_a,
        ExecutionKind::TaskImplementation,
        "kiro",
        "orphaned",
        Some("arbitrary error text"),
        t0 + 500,
    );
    fx.sql(&format!(
        "UPDATE work_executions SET terminal_cause = 'provider_limit' WHERE id = '{non_quota_msg_exec}'"
    ));
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());

    // 3. Mixed real failures and provider-limit requeues:
    //    4 genuine failures + 2 provider-limit requeues in between = still 4
    //    (requeues neither increment nor reset the streak).
    let mut real_failures = Vec::new();
    real_failures.push(fx.post_start_run(
        &item_a,
        ExecutionKind::TaskImplementation,
        "codex",
        "failed",
        Some("worker crashed"),
        t0 + 600,
    ));
    real_failures.push(fx.post_start_run(
        &item_b,
        ExecutionKind::TaskImplementation,
        "codex",
        "orphaned",
        Some("hung and orphaned"),
        t0 + 610,
    ));
    let requeued_mid = fx.post_start_run(
        &item_a,
        ExecutionKind::TaskImplementation,
        "codex",
        "running",
        None,
        t0 + 620,
    );
    fx.db
        .requeue_provider_limit(
            &requeued_mid,
            "codex",
            &signal,
            t0 + 625,
            "Requeued after codex provider limit",
        )
        .unwrap();
    real_failures.push(fx.post_start_run(
        &item_a,
        ExecutionKind::TaskImplementation,
        "codex",
        "abandoned",
        Some("permission relay failure"),
        t0 + 630,
    ));
    real_failures.push(fx.post_start_run(
        &item_b,
        ExecutionKind::TaskImplementation,
        "codex",
        "failed",
        Some("unrecoverable driver error"),
        t0 + 640,
    ));
    assert!(
        fx.db.active_post_start_failure_streaks().unwrap().is_empty(),
        "4 genuine failures + requeues must still be below threshold"
    );

    // 5th genuine failure trips the alert with count=5 and counted_runs listing
    // ONLY the 5 genuine failures (newest first), excluding `requeued_mid`.
    real_failures.push(fx.post_start_run(
        &item_a,
        ExecutionKind::TaskImplementation,
        "codex",
        "failed",
        Some("second crash"),
        t0 + 650,
    ));
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    let alert = &alerts[0];
    assert_eq!(alert.driver, "codex");
    assert_eq!(alert.worker_kind, "standard");
    assert_eq!(alert.consecutive_failures, 5);
    assert_eq!(alert.distinct_work_items, Some(2));
    let counted_ids: Vec<&str> = alert.counted_runs.iter().map(|r| r.execution_id.as_str()).collect();
    let expected_ids: Vec<&str> = real_failures.iter().rev().map(String::as_str).collect();
    assert_eq!(counted_ids, expected_ids);
    assert!(!counted_ids.contains(&requeued_mid.as_str()));
    assert_eq!(alert.counted_runs[0].reason, "second crash");
    assert_eq!(alert.counted_runs[0].status, "failed");
    assert_eq!(alert.counted_runs[0].work_item_id, item_a);

    // 4. Updating `terminal_cause` on an already-terminal counted run removes it
    //    via the `post_start_execution_classification` trigger, dropping count to 4.
    let fifth_id = &real_failures[4];
    fx.sql(&format!(
        "UPDATE work_executions SET terminal_cause = 'engine_requeue' WHERE id = '{fifth_id}'"
    ));
    assert!(
        fx.db.active_post_start_failure_streaks().unwrap().is_empty(),
        "setting terminal_cause on a counted run must remove it from the streak"
    );
}

#[test]
fn migration_cleans_up_preexisting_terminal_cause_members() {
    let fx = fx();
    let item_a = fx.stuck_chore("Item A");
    let item_b = fx.stuck_chore("Item B");
    let t0 = now() - 10 * HOUR;

    let mut execs = Vec::new();
    for (i, item) in [&item_a, &item_b, &item_a, &item_b, &item_a].iter().enumerate() {
        execs.push(fx.post_start_run(
            item,
            ExecutionKind::TaskImplementation,
            "kiro",
            "orphaned",
            Some("Requeued after kiro provider limit"),
            t0 + i as i64 * 60,
        ));
    }
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 1);

    // Simulate legacy rows that had `terminal_cause` set before the trigger
    // excluded them by inserting directly into `post_start_members` / bypassing trigger.
    let requeued = &execs[0];
    fx.sql(&format!(
        "DROP TRIGGER IF EXISTS post_start_execution_classification;
         UPDATE work_executions SET terminal_cause = 'provider_limit' WHERE id = '{requeued}';"
    ));
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 1);

    // Running the migration removes the stale member and drops the streak below 5.
    {
        let conn = fx.db.connect().unwrap();
        migrate_exclude_terminal_cause(&conn).unwrap();
    }
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
}

#[path = "post_start_streak_regression_tests.rs"]
mod regressions;

#[path = "post_start_streak_traffic_tests.rs"]
mod traffic_split;
