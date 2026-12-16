//! Startup history must protect retention without hiding a surviving terminal.
use super::*;

async fn attach_while_history_is_held(enabled: bool) {
    let f = fixture(Duration::from_millis(500)).await;
    f.state
        .feature_flags
        .set(
            boss_feature_flags::COORDINATOR_ATTACH_DURING_HISTORY_IMPORT_FLAG,
            enabled,
        )
        .unwrap();
    f.state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", TOKEN, "opus", None)
        .unwrap();
    f.state.work_db.record_coordinator_tmux_session_created(TOKEN).unwrap();
    // Hold the actual import barrier, independent of transcript size or CPU
    // speed. Release only after proving attachment's dependency on it.
    let history = f.state.coordinator.history_import_lock.lock().await;
    let (engine, app) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, f.state.clone(), None));
    let (read, mut write) = app.into_split();
    let mut read = BufReader::new(read);
    let start = std::time::Instant::now();
    send_frame(
        &mut write,
        "register",
        serde_json::json!({"type": "register_app_session"}),
    )
    .await;
    read_frame_where(&mut read, |f| f["payload"]["type"] == "app_session_registered").await;
    let attached = |f: &serde_json::Value| f["payload"]["request"]["kind"] == "attach_coordinator_pane";
    if !enabled {
        assert!(
            tokio::time::timeout(Duration::from_millis(200), read_frame_where(&mut read, attached))
                .await
                .is_err(),
            "rollback must wait for the import barrier"
        );
    }
    // ON: the import is still held when the descriptor arrives. OFF: release
    // it first, proving the rollback restores the previous ordering.
    let history = if enabled {
        Some(history)
    } else {
        drop(history);
        None
    };
    let frame = tokio::time::timeout(Duration::from_secs(5), read_frame_where(&mut read, attached))
        .await
        .expect("live terminal attachment should complete without scanning historical transcripts");
    assert_eq!(frame["payload"]["request"]["spawn_token"], TOKEN);
    assert!(
        !f.runner
            .calls()
            .iter()
            .any(|args| args.iter().any(|arg| arg == "new-session"))
    );
    eprintln!(
        "coordinator startup attach: concurrent={enabled} elapsed_ms={}",
        start.elapsed().as_millis()
    );
    drop(history);
    connection.abort();
    let _ = connection.await;
}

#[tokio::test]
async fn live_terminal_attaches_before_history_import_finishes() {
    attach_while_history_is_held(true).await;
}

#[tokio::test]
async fn disabling_concurrent_attach_restores_history_wait() {
    attach_while_history_is_held(false).await;
}
