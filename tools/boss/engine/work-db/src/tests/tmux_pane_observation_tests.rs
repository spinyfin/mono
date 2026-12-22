//! Durable token-verified `#{pane_dead}` observation on `work_runs`.

use super::*;

use crate::{TmuxPaneObservationKind, TmuxPaneObservationRecord};

fn dead_record() -> TmuxPaneObservationRecord {
    TmuxPaneObservationRecord {
        kind: TmuxPaneObservationKind::Dead,
        pane_dead: Some(true),
        pane_dead_status: Some("0".to_owned()),
        session_name: "boss-worker-1".to_owned(),
        run_id: None,
        observed_at: None,
    }
}

#[test]
fn pane_observation_survives_identity_clear() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("tmux-pane-observation")).unwrap();
    let (execution_id, token) = start_tmux_run(&db);
    let record = dead_record();

    let outcome = db
        .record_tmux_pane_observation(&execution_id, &token, &record)
        .unwrap()
        .expect("the spawned run must match");
    assert!(
        outcome.run_id.starts_with("run_"),
        "persist must return the work_runs id, got {}",
        outcome.run_id
    );
    assert!(outcome.written, "first observation on the row must be written");
    assert_eq!(outcome.previous_kind, None, "row had no prior observation");

    assert!(
        db.clear_tmux_identity_for_execution(&execution_id, &token).unwrap(),
        "identity clear is the reap write this record has to outlive",
    );
    assert!(
        db.tmux_identity_for_execution(&execution_id).unwrap().is_none(),
        "precondition: live identity is gone after reap",
    );

    let stored = db
        .tmux_pane_observation_for_execution(&execution_id)
        .unwrap()
        .expect("observation must remain after identity columns are nulled");
    assert_eq!(stored.kind, record.kind);
    assert_eq!(stored.pane_dead, record.pane_dead);
    assert_eq!(stored.pane_dead_status, record.pane_dead_status);
    assert_eq!(stored.session_name, record.session_name);
    assert_eq!(
        stored.run_id.as_deref(),
        Some(outcome.run_id.as_str()),
        "the durable record must name the run it was matched against",
    );
    assert!(
        stored.observed_at.is_some(),
        "the durable record must carry when the observation was taken",
    );
}

#[test]
fn unreadable_observation_is_not_an_observed_dead_pane() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("tmux-pane-observation-unreadable")).unwrap();
    let (execution_id, token) = start_tmux_run(&db);
    let unreadable = TmuxPaneObservationRecord {
        kind: TmuxPaneObservationKind::Unreadable,
        pane_dead: None,
        pane_dead_status: None,
        session_name: "boss-worker-1".to_owned(),
        run_id: None,
        observed_at: None,
    };
    db.record_tmux_pane_observation(&execution_id, &token, &unreadable)
        .unwrap();

    let stored = db
        .tmux_pane_observation_for_execution(&execution_id)
        .unwrap()
        .expect("unreadable must be recorded, not left as never-observed");
    assert_eq!(stored.kind, TmuxPaneObservationKind::Unreadable);
    assert_eq!(stored.pane_dead, None);
    assert_ne!(
        stored.kind,
        TmuxPaneObservationKind::Dead,
        "we could not tell must not look like we observed a clean exit",
    );
}

#[test]
fn session_missing_observation_is_not_an_observed_dead_pane() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("tmux-pane-observation-absent")).unwrap();
    let (execution_id, token) = start_tmux_run(&db);
    let absent = TmuxPaneObservationRecord {
        kind: TmuxPaneObservationKind::SessionMissing,
        pane_dead: None,
        pane_dead_status: None,
        session_name: "boss-worker-1".to_owned(),
        run_id: None,
        observed_at: None,
    };
    db.record_tmux_pane_observation(&execution_id, &token, &absent).unwrap();

    let stored = db.tmux_pane_observation_for_execution(&execution_id).unwrap().unwrap();
    assert_eq!(stored.kind, TmuxPaneObservationKind::SessionMissing);
    assert_eq!(stored.pane_dead, None);
}

#[test]
fn stale_spawn_token_matches_no_row_and_writes_nothing() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("tmux-pane-observation-stale-token")).unwrap();
    let (execution_id, _token) = start_tmux_run(&db);

    // A token that changed between probe and write (e.g. a resume minted a
    // new one) matches no `(execution_id, tmux_spawn_token)` row.
    let outcome = db
        .record_tmux_pane_observation(&execution_id, "stale-tok", &dead_record())
        .unwrap();
    assert!(
        outcome.is_none(),
        "a stale spawn token must match no row, not silently write against the wrong one",
    );
    assert_eq!(
        db.tmux_pane_observation_for_execution(&execution_id).unwrap(),
        None,
        "no observation may be recorded when the token didn't match",
    );
}

#[test]
fn latest_run_without_an_observation_does_not_fall_back_to_an_older_run() {
    let db =
        crate::test_support::open_with_cached_schema(temp_db_path("tmux-pane-observation-current-run-only")).unwrap();
    let (execution_id, token) = start_tmux_run(&db);
    db.record_tmux_pane_observation(&execution_id, &token, &dead_record())
        .unwrap()
        .expect("the original run must accept its observation");

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'ready' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();

    db.start_execution_run(
        &execution_id,
        "worker-2",
        "mono",
        "lease-2",
        "mono-agent-002",
        "/tmp/mono-agent-002",
    )
    .unwrap();

    assert_eq!(
        db.tmux_pane_observation_for_execution(&execution_id).unwrap(),
        None,
        "a new run without a probe must not inherit an older run's Dead observation",
    );
}

#[test]
fn dead_observation_is_not_clobbered_by_a_later_alive_poll() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("tmux-pane-observation-dead-guard")).unwrap();
    let (execution_id, token) = start_tmux_run(&db);

    let dead_outcome = db
        .record_tmux_pane_observation(&execution_id, &token, &dead_record())
        .unwrap()
        .expect("the spawned run must match");
    assert!(dead_outcome.written, "the first Dead observation must be written");

    let alive = TmuxPaneObservationRecord {
        kind: TmuxPaneObservationKind::Alive,
        pane_dead: Some(false),
        pane_dead_status: None,
        session_name: "boss-worker-1".to_owned(),
        run_id: None,
        observed_at: None,
    };
    let alive_outcome = db
        .record_tmux_pane_observation(&execution_id, &token, &alive)
        .unwrap()
        .expect("the row still matches");
    assert!(
        !alive_outcome.written,
        "a weaker Alive poll must not overwrite an already-recorded Dead observation",
    );
    assert_eq!(alive_outcome.previous_kind, Some(TmuxPaneObservationKind::Dead));

    let stored = db
        .tmux_pane_observation_for_execution(&execution_id)
        .unwrap()
        .expect("the Dead record must still be present");
    let expected = dead_record();
    assert_eq!(stored.kind, expected.kind);
    assert_eq!(stored.pane_dead, expected.pane_dead);
    assert_eq!(stored.pane_dead_status, expected.pane_dead_status);
    assert_eq!(
        stored.session_name, expected.session_name,
        "the durable row must still read as the original Dead observation",
    );

    // A second Dead observation (e.g. the reap's own probe re-confirming
    // the same exit) is idempotent, not a "weaker kind" refusal.
    let redead_outcome = db
        .record_tmux_pane_observation(&execution_id, &token, &dead_record())
        .unwrap()
        .expect("the row still matches");
    assert!(redead_outcome.written, "re-recording Dead over Dead is not a clobber");
}
