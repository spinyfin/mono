//! Traffic edits end current streaks without deleting failure history.
use super::*;
use boss_protocol::DriverTrafficSplit;

#[test]
fn restored_traffic_and_flag_replay_preserve_reset_boundaries() {
    let fx = fx();
    let items = [fx.stuck_chore("First"), fx.stuck_chore("Second")];
    for n in 0..6 {
        fx.post_start_run(
            &items[n % 2],
            ExecutionKind::TaskImplementation,
            "bedrock",
            "failed",
            None,
            now(),
        );
    }
    fx.db
        .set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    fx.db
        .set_driver_traffic_split(DriverTrafficSplit {
            bedrock: 100,
            ..DriverTrafficSplit::new(0, 0, 0, 0)
        })
        .unwrap();
    for n in 0..4 {
        fx.post_start_run(
            &items[n % 2],
            ExecutionKind::TaskImplementation,
            "bedrock",
            "failed",
            None,
            now(),
        );
    }
    for enabled in [false, true, false, true] {
        fx.db.set_post_start_streak_intentional_outcomes(enabled).unwrap();
        assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
    }
    fx.post_start_run(
        &items[0],
        ExecutionKind::TaskImplementation,
        "bedrock",
        "failed",
        None,
        now(),
    );
    assert_eq!(
        fx.db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
        5
    );
}

#[test]
fn zero_share_ends_all_worker_streaks_and_ramp_up_starts_fresh() {
    let fx = fx();
    let items = [fx.stuck_chore("First"), fx.stuck_chore("Second")];
    let funded = DriverTrafficSplit {
        bedrock: 50,
        codex: 50,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    };
    fx.db.set_driver_traffic_split(funded).unwrap();
    let kinds = [ExecutionKind::TaskImplementation, ExecutionKind::Progression];
    let t0 = now() - HOUR;
    let mut old_failures = Vec::new();
    for driver in ["bedrock", "codex"] {
        for kind in &kinds {
            for n in 0..5 {
                old_failures.push(fx.post_start_run(
                    &items[n % 2],
                    kind.clone(),
                    driver,
                    "failed",
                    Some("old failure"),
                    t0 + n as i64,
                ));
            }
        }
    }
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 4);

    // Invalid edits must leave the active conditions untouched.
    assert!(
        fx.db
            .set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 0, 0))
            .is_err()
    );
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 4);
    let disabled = DriverTrafficSplit::new(0, 0, 100, 0);
    // Switching off the reset retains the previous lifecycle.
    fx.db
        .set_driver_traffic_split_with_streak_reset(disabled, false)
        .unwrap();
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 4);
    fx.db.set_driver_traffic_split(disabled).unwrap();
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 2);
    assert!(alerts.iter().all(|alert| alert.driver == "codex"));

    fx.db.set_driver_traffic_split(funded).unwrap();
    assert!(
        fx.db
            .active_post_start_failure_streaks()
            .unwrap()
            .iter()
            .all(|alert| alert.driver == "codex")
    );
    // A new failure is recorded, but cannot revive the old streak.
    for n in 0..5 {
        let latest = fx.post_start_run(
            &items[n % 2],
            ExecutionKind::TaskImplementation,
            "bedrock",
            "failed",
            Some("new failure"),
            t0 + 100 + n as i64,
        );
        let alerts = fx.db.active_post_start_failure_streaks().unwrap();
        let fresh = alerts.iter().find(|alert| alert.driver == "bedrock");
        if n < 4 {
            assert!(fresh.is_none());
        } else {
            let fresh = fresh.unwrap();
            assert_eq!(fresh.consecutive_failures, 5);
            assert_eq!(fresh.first_failure_epoch_s, t0 + 100);
            assert_eq!(fresh.latest_execution_id, latest);
            assert_eq!(fresh.latest_error, "new failure");
        }
    }
    // Clearing a condition must preserve the durable execution evidence.
    for id in old_failures {
        assert_eq!(fx.db.get_execution(&id).unwrap().status, ExecutionStatus::Failed);
    }
}

#[test]
fn startup_reset_clears_zero_share_streaks_only_when_enabled() {
    let fx = fx();
    let items = [fx.stuck_chore("First"), fx.stuck_chore("Second")];
    let t0 = now() - HOUR;
    let mut bedrock_failures = Vec::new();
    for kind in [ExecutionKind::TaskImplementation, ExecutionKind::Progression] {
        for n in 0..5 {
            bedrock_failures.push(fx.post_start_run(
                &items[n % 2],
                kind.clone(),
                "bedrock",
                "failed",
                Some("bedrock failure"),
                t0 + n as i64,
            ));
            fx.post_start_run(
                &items[n % 2],
                kind.clone(),
                "codex",
                "failed",
                Some("codex failure"),
                t0 + n as i64,
            );
        }
    }
    // Persist a split with bedrock at 0% and codex at 100% without resetting streaks,
    // simulating a DB from before the reset or after a disabled reset.
    fx.db
        .set_driver_traffic_split_with_streak_reset(DriverTrafficSplit::new(0, 0, 100, 0), false)
        .unwrap();
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 4);

    assert_eq!(fx.db.reset_zero_share_post_start_streaks(false).unwrap(), 0);
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 4);

    assert!(fx.db.reset_zero_share_post_start_streaks(true).unwrap() > 0);
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 2);
    assert!(alerts.iter().all(|alert| alert.driver == "codex"));
    for id in bedrock_failures {
        assert_eq!(fx.db.get_execution(&id).unwrap().status, ExecutionStatus::Failed);
    }
}

#[test]
fn fresh_database_does_not_infer_legacy_reset_boundaries_on_traffic_edit() {
    let fx = fx();
    let item = fx.stuck_chore("Fresh boundary stamp");
    let t0 = now() - HOUR;
    for n in 0..3 {
        fx.post_start_run(
            &item,
            ExecutionKind::TaskImplementation,
            "bedrock",
            "failed",
            Some("failure island"),
            t0 + n,
        );
    }
    // Remove the pair row directly without recording a reset. Because a fresh
    // database already carries `post_start_reset_boundaries = 'true'`, the
    // traffic edit below must not run legacy boundary recovery.
    fx.db
        .connect()
        .unwrap()
        .execute("DELETE FROM post_start_pairs WHERE driver = 'bedrock'", [])
        .unwrap();
    fx.db
        .set_driver_traffic_split(DriverTrafficSplit {
            bedrock: 50,
            codex: 50,
            ..DriverTrafficSplit::new(0, 0, 0, 0)
        })
        .unwrap();
    let resets: i64 = fx
        .db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM post_start_resets", [], |row| row.get(0))
        .unwrap();
    assert_eq!(resets, 0);
}
