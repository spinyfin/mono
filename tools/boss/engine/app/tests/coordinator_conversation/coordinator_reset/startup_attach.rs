//! Startup history must protect retention without hiding a surviving terminal.
use super::*;

async fn attach_while_history_is_held() {
    let f = fixture(Duration::from_millis(500)).await;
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
    // The import is still held when the descriptor arrives.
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
    eprintln!("coordinator startup attach: elapsed_ms={}", start.elapsed().as_millis());
    drop(history);
    connection.abort();
    let _ = connection.await;
}

#[tokio::test]
async fn live_terminal_attaches_before_history_import_finishes() {
    attach_while_history_is_held().await;
}
