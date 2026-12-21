use super::*;

#[test]
fn audit_excerpts_are_single_line_bounded_and_show_omissions() {
    let fx = fx();
    let items = [fx.stuck_chore("First"), fx.stuck_chore("Second")];
    let mut ids = Vec::new();
    for n in 0..15 {
        let error = match n {
            13 => " \n\t".to_owned(),
            14 => format!("first line\n\nsecond line {}", "é".repeat(400)),
            _ => "failed".to_owned(),
        };
        ids.push(fx.post_start_run(
            &items[n % 2],
            ExecutionKind::TaskImplementation,
            "kiro",
            "failed",
            Some(&error),
            now(),
        ));
    }
    let alert = fx.db.active_post_start_failure_streaks().unwrap().remove(0);
    assert_eq!(alert.consecutive_failures, 15);
    assert_eq!(alert.counted_runs[0], "5 earlier runs omitted");
    assert_eq!(alert.counted_runs.len(), 11);
    assert!(alert.counted_runs[1].contains(&ids[5]));
    assert!(alert.counted_runs[9].ends_with("(no error recorded)"));
    let latest = &alert.counted_runs[10];
    assert!(latest.contains("first line second line"));
    assert!(latest.ends_with('…'));
    assert!(latest.chars().count() < 400);
    assert!(alert.counted_runs.iter().all(|line| !line.contains('\n')));
}

#[test]
fn provider_requeues_neither_increment_nor_reset_genuine_failures() {
    let fx = fx();
    let a = fx.stuck_chore("First item");
    let b = fx.stuck_chore("Second item");
    let signal = boss_engine_driver::ProviderLimitSignal {
        kind: boss_engine_driver::ProviderLimitKind::RateLimit,
        provider_message: "credit consumption limited".into(),
        retry_after_secs: Some(3600),
        reset_epoch_s: None,
    };
    for i in 0..10 {
        let item = if i % 2 == 0 { &a } else { &b };
        let id = fx.post_start_run(item, ExecutionKind::TaskImplementation, "kiro", "running", None, now());
        fx.db
            .requeue_provider_limit(&id, "kiro", &signal, now(), "intentional hold")
            .unwrap();
    }
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());

    let mut counted = Vec::new();
    for (i, (status, error)) in [
        ("failed", "driver crashed"),
        ("orphaned", "worker hung and was reaped"),
        ("failed", "unrecoverable driver error"),
        ("failed", "permission relay failed"),
        ("abandoned", "session died"),
    ]
    .into_iter()
    .enumerate()
    {
        let item = if i % 2 == 0 { &a } else { &b };
        let id = fx.post_start_run(
            item,
            ExecutionKind::TaskImplementation,
            "kiro",
            status,
            Some(error),
            now(),
        );
        counted.push((id, error));
        let excluded = fx.post_start_run(
            item,
            ExecutionKind::TaskImplementation,
            "kiro",
            "orphaned",
            Some("no matching provider text"),
            now(),
        );
        // Classification may arrive after terminal status, and must remove membership.
        fx.sql(&format!(
            "UPDATE work_executions SET terminal_cause = 'provider_limit' WHERE id = '{excluded}'"
        ));
        if i < 4 {
            assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
        }
    }
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].consecutive_failures, 5);
    for ((id, reason), audit) in counted.iter().zip(&alerts[0].counted_runs) {
        assert!(audit.contains(id) && audit.contains(reason), "{audit}");
    }
    assert_eq!(alerts[0].counted_runs.len(), counted.len());

    // Intentional completed holds must not clear a real failure streak.
    let hold = fx.post_start_run(&a, ExecutionKind::TaskImplementation, "kiro", "running", None, now());
    fx.sql(&format!("UPDATE work_executions SET run_done_outcome = 'waiting_prerequisites', status = 'completed' WHERE id = '{hold}'"));
    assert_eq!(
        fx.db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
        5
    );
    fx.post_start_run(&b, ExecutionKind::TaskImplementation, "kiro", "completed", None, now());
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
}

#[test]
fn upgrade_replay_and_runtime_toggle_reclassify_existing_history() {
    let fx = fx();
    let a = fx.stuck_chore("First item");
    let b = fx.stuck_chore("Second item");
    fx.db.set_post_start_streak_intentional_outcomes(false).unwrap();
    for i in 0..6 {
        let id = fx.post_start_run(
            if i % 2 == 0 { &a } else { &b },
            ExecutionKind::TaskImplementation,
            "kiro",
            "orphaned",
            Some("held"),
            now(),
        );
        fx.sql(&format!(
            "UPDATE work_executions SET terminal_cause = 'provider_limit' WHERE id = '{id}'"
        ));
    }
    assert_eq!(
        fx.db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
        6
    );
    fx.db.set_post_start_streak_intentional_outcomes(true).unwrap();
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
    fx.db.set_post_start_streak_intentional_outcomes(false).unwrap();
    assert_eq!(
        fx.db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
        6
    );
    fx.sql("DELETE FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'");
    let conn = fx.db.connect().unwrap();
    super::super::schema::rebuild_intentional_outcomes(&conn).unwrap();
    super::super::schema::rebuild_intentional_outcomes(&conn).unwrap();
    drop(conn);
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
}

#[test]
fn named_upgrade_removes_previously_counted_provider_requeues() {
    let (_dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    let product = create_test_product(&db).id;
    let fx = Fx { db, product };
    let a = fx.stuck_chore("First item");
    let b = fx.stuck_chore("Second item");
    fx.db.set_post_start_streak_intentional_outcomes(false).unwrap();
    for i in 0..6 {
        let id = fx.post_start_run(
            if i % 2 == 0 { &a } else { &b },
            ExecutionKind::TaskImplementation,
            "kiro",
            "orphaned",
            None,
            now(),
        );
        fx.sql(&format!(
            "UPDATE work_executions SET terminal_cause = 'provider_limit' WHERE id = '{id}'"
        ));
    }
    fx.sql(
        "DELETE FROM metadata WHERE key = 'post_start_streak_intentional_outcomes';
        DELETE FROM schema_migrations WHERE id = '20261215_1200_post_start_streak_intentional_outcomes'",
    );
    drop(fx);
    let upgraded = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    assert!(upgraded.active_post_start_failure_streaks().unwrap().is_empty());
    drop(upgraded);
    assert!(
        crate::test_support::open_with_cached_schema(path)
            .unwrap()
            .active_post_start_failure_streaks()
            .unwrap()
            .is_empty()
    );
}
