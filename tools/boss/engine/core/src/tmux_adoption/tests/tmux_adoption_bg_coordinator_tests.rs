use boss_work_db::bg_coordinator::BgCoordinatorRecord;

use super::*;

#[tokio::test]
async fn owned_bg_coordinator_session_is_not_classified_as_untracked_leak() {
    let (_dir, db) = open_db_arc();
    db.save_bg_coordinator_record(
        &BgCoordinatorRecord::builder()
            .spawn_token("bg-live-token")
            .generation_id("gen-live")
            .model("opus")
            .started_at(1_800_000_000)
            .build(),
    )
    .unwrap();

    let (tmux, tmux_server) = fake_tmux(FakeTmuxServer {
        sessions: vec![crate::bg_coordinator::lifecycle::SESSION.to_owned()],
        tokens: HashMap::from([(
            crate::bg_coordinator::lifecycle::SESSION.to_owned(),
            "bg-live-token".to_owned(),
        )]),
        pane_pids: HashMap::from([(crate::bg_coordinator::lifecycle::SESSION.to_owned(), "4242".to_owned())]),
        ..Default::default()
    });
    let coordinator = coordinator_with_one_slot(db.clone());
    let spawner = RecordingSpawner::default();
    let convergence = RecordingConvergence::default();
    let sink = RecordingDispatchEventSink::new();

    let boot_outcome = run_boot_time_adoption(
        &db,
        &tmux,
        &coordinator,
        &spawner,
        &convergence,
        &sink,
        &FixedEngineOwnerProbe(Some(true)),
    )
    .await;
    assert_eq!(boot_outcome.owned_bg_coordinator, 1);
    assert!(boot_outcome.untracked_sessions.is_empty());
    assert!(boot_outcome.adopted_execution_ids.is_empty());
    assert_eq!(boot_outcome.terminal_handoffs, 0);

    for _ in 0..4 {
        let periodic = run_adoption_pass(&db, &tmux, &coordinator, &spawner, &convergence, &sink).await;
        assert_eq!(periodic.owned_bg_coordinator, 1);
        assert!(periodic.untracked_sessions.is_empty());
    }

    assert!(sink.events_for(ENGINE_BOOT_EXECUTION_ID).await.is_empty());
    assert!(tmux_server.killed_sessions.lock().unwrap().is_empty());
    assert!(convergence.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stale_retired_and_unrecorded_bg_coordinator_sessions_are_classified_as_untracked() {
    let (_dir, db) = open_db_arc();
    let coordinator = coordinator_with_one_slot(db.clone());
    let spawner = RecordingSpawner::default();
    let convergence = RecordingConvergence::default();

    // 1. No BgCoordinatorRecord at all: session name `boss-bg-coordinator`
    // alone never exempts a session from leak detection.
    {
        let (tmux, _) = fake_tmux(FakeTmuxServer {
            sessions: vec![crate::bg_coordinator::lifecycle::SESSION.to_owned()],
            tokens: HashMap::from([(
                crate::bg_coordinator::lifecycle::SESSION.to_owned(),
                "bg-orphan-token".to_owned(),
            )]),
            ..Default::default()
        });
        let sink = RecordingDispatchEventSink::new();
        let outcome = run_adoption_pass(&db, &tmux, &coordinator, &spawner, &convergence, &sink).await;
        assert_eq!(outcome.owned_bg_coordinator, 0);
        assert_eq!(
            outcome.untracked_sessions,
            vec![UntrackedTmuxSession {
                session_name: crate::bg_coordinator::lifecycle::SESSION.to_owned(),
                spawn_token: "bg-orphan-token".to_owned(),
            }]
        );
        let events = sink.events_for(ENGINE_BOOT_EXECUTION_ID).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, Stage::TmuxLeakDetected.as_str());
        assert_eq!(events[0].details["reason"], "spawn_token_not_found");
    }

    // 2. Stale generation token: DB owns `bg-current-token`, tmux carries `bg-stale-token`.
    db.save_bg_coordinator_record(
        &BgCoordinatorRecord::builder()
            .spawn_token("bg-current-token")
            .generation_id("gen-current")
            .model("opus")
            .started_at(1_800_000_010)
            .build(),
    )
    .unwrap();
    {
        let (tmux, _) = fake_tmux(FakeTmuxServer {
            sessions: vec![crate::bg_coordinator::lifecycle::SESSION.to_owned()],
            tokens: HashMap::from([(
                crate::bg_coordinator::lifecycle::SESSION.to_owned(),
                "bg-stale-token".to_owned(),
            )]),
            ..Default::default()
        });
        let sink = RecordingDispatchEventSink::new();
        let outcome = run_adoption_pass(&db, &tmux, &coordinator, &spawner, &convergence, &sink).await;
        assert_eq!(outcome.owned_bg_coordinator, 0);
        assert_eq!(
            outcome.untracked_sessions,
            vec![UntrackedTmuxSession {
                session_name: crate::bg_coordinator::lifecycle::SESSION.to_owned(),
                spawn_token: "bg-stale-token".to_owned(),
            }]
        );
        let events = sink.events_for(ENGINE_BOOT_EXECUTION_ID).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].details["reason"], "spawn_token_not_found");
    }

    // 3. Retired generation: engine retired `bg-current-token`, tmux session lingered.
    db.retire_bg_coordinator_record(1_800_000_020).unwrap();
    {
        let (tmux, _) = fake_tmux(FakeTmuxServer {
            sessions: vec![crate::bg_coordinator::lifecycle::SESSION.to_owned()],
            tokens: HashMap::from([(
                crate::bg_coordinator::lifecycle::SESSION.to_owned(),
                "bg-current-token".to_owned(),
            )]),
            ..Default::default()
        });
        let sink = RecordingDispatchEventSink::new();
        let outcome = run_adoption_pass(&db, &tmux, &coordinator, &spawner, &convergence, &sink).await;
        assert_eq!(outcome.owned_bg_coordinator, 0);
        assert_eq!(
            outcome.untracked_sessions,
            vec![UntrackedTmuxSession {
                session_name: crate::bg_coordinator::lifecycle::SESSION.to_owned(),
                spawn_token: "bg-current-token".to_owned(),
            }]
        );
        let events = sink.events_for(ENGINE_BOOT_EXECUTION_ID).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].details["reason"], "bg_coordinator_retired");
    }
}
