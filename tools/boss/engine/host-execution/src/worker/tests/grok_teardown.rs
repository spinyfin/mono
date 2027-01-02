use super::{
    FakeTmux, GrokEnv, ListingCube, MemoryStore, grok_env, grok_spawn_command, grok_supervisor, live, run_id,
    session_name, spawn_token, stop_command, stored,
};
use crate::homes;
use crate::worker::Supervisor;
use crate::worker::grok_teardown::{
    last_settle_diag, override_first_poll_delay, override_lookup_budget, override_lookup_delay, override_settle_window,
};
use boss_engine_driver::grok::{GROK_TEARDOWN_SETTLE_WINDOW, GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON};
use boss_protocol_spoke::v1::ResultCode;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn grok_turn_completed_line(prompt_id: &str) -> String {
    serde_json::json!({
        "timestamp": 1785193977,
        "method": "_x.ai/session/update",
        "params": {
            "sessionId": "sess-grok-1",
            "update": {
                "sessionUpdate": "turn_completed",
                "prompt_id": prompt_id,
                "stopReason": "cancelled",
                "usage": {
                    "inputTokens": 13600,
                    "outputTokens": 33,
                    "cachedReadTokens": 13440,
                    "modelCalls": 2,
                    "modelUsage": {
                        "grok-4.6": {
                            "inputTokens": 13600,
                            "outputTokens": 33,
                            "cachedReadTokens": 13440,
                            "totalTokens": 13632
                        }
                    }
                }
            }
        }
    })
    .to_string()
}

fn write_open_turn(events: &std::path::Path, updates: &std::path::Path) {
    if let Some(parent) = events.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(
        events,
        concat!(
            r#"{"type":"turn_started","session_id":"sess-grok-1","turn_number":0}"#,
            "\n",
        ),
    )
    .unwrap();
    std::fs::write(
        updates,
        concat!(
            r#"{"method":"session/update","params":{"sessionId":"sess-grok-1","update":{"sessionUpdate":"tool_call","toolCallId":"call-1","title":"run_terminal_command"}}}"#,
            "\n",
        ),
    )
    .unwrap();
}

async fn spawned_grok(
    root: &tempfile::TempDir,
    fake: Arc<FakeTmux>,
) -> (Supervisor<ListingCube, MemoryStore>, GrokEnv) {
    let supervisor = grok_supervisor(root.path(), fake.clone()).await;
    *fake.delivered_home.lock().unwrap() = Some(
        homes::grok_root(&supervisor.homes_root)
            .join(run_id())
            .join("grok-home"),
    );
    let env = grok_env(&homes::grok_root(&supervisor.homes_root), root.path());
    let result = supervisor.execute(&grok_spawn_command(), false, 1).await;
    assert_eq!(result.code, ResultCode::Ok as i32, "{}", result.reason);
    (supervisor, env)
}

fn session_files(supervisor: &Supervisor<ListingCube, MemoryStore>) -> (std::path::PathBuf, std::path::PathBuf) {
    let home = stored(&supervisor.store).home.expect("grok home");
    boss_engine_driver::grok::session_files_for_home(&home).expect("session files")
}

#[tokio::test]
async fn grok_stop_cancels_open_turn_and_waits_for_usage_before_kill() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let (supervisor, _env) = spawned_grok(&root, fake.clone()).await;
    let (events, updates) = session_files(&supervisor);
    write_open_turn(&events, &updates);
    let updates_for_cb = updates.clone();
    *fake.on_send_keys.lock().unwrap() = Some(Arc::new(move || {
        let mut file = std::fs::OpenOptions::new().append(true).open(&updates_for_cb).unwrap();
        writeln!(file, "{}", grok_turn_completed_line("prompt-spoke")).unwrap();
        let mut events_file = std::fs::OpenOptions::new()
            .append(true)
            .open(updates_for_cb.with_file_name("events.jsonl"))
            .unwrap();
        writeln!(events_file, r#"{{"type":"turn_ended","outcome":"cancelled"}}"#).unwrap();
    }));

    let started = Instant::now();
    let stopped = supervisor.execute(&stop_command(), false, 1).await;
    let elapsed = started.elapsed();
    assert_eq!(stopped.code, ResultCode::Ok as i32, "{}", stopped.reason);
    assert!(stopped.reason.is_empty(), "{}", stopped.reason);
    assert!(
        elapsed < Duration::from_secs(2),
        "stop should finish once turn_completed arrives, not wait out the settle bound (elapsed={elapsed:?})"
    );

    let sent = fake.sent.lock().unwrap().clone();
    assert!(
        sent.iter()
            .any(|args| args.iter().any(|arg| arg == "send-keys") && args.last().map(String::as_str) == Some("Escape")),
        "Grok stop must send the interrupt gesture: {sent:?}"
    );
    assert!(
        !fake.killed.lock().unwrap().is_empty(),
        "Grok stop must still kill the session after capturing usage"
    );
    let body = std::fs::read_to_string(&updates).unwrap();
    assert!(
        body.contains("turn_completed"),
        "turn_completed must land before kill so usage can be journaled: {body}"
    );
    assert!(
        body.contains("\"inputTokens\":13600") || body.contains("\"inputTokens\": 13600"),
        "cancelled-turn usage must be on disk before kill: {body}"
    );
}

#[tokio::test]
async fn grok_stop_times_out_within_bound_when_turn_completed_never_arrives() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let (supervisor, _env) = spawned_grok(&root, fake.clone()).await;
    let (events, updates) = session_files(&supervisor);
    write_open_turn(&events, &updates);
    let _guard = override_settle_window(Duration::from_millis(80));
    let _lookup = override_lookup_budget(GROK_TEARDOWN_SETTLE_WINDOW);

    let started = Instant::now();
    let stopped = supervisor.execute(&stop_command(), false, 1).await;
    let elapsed = started.elapsed();
    let sent = fake.sent.lock().unwrap().clone();
    let escape_sent = sent
        .iter()
        .any(|args| args.last().map(String::as_str) == Some("Escape"));
    let failed = stopped.code != ResultCode::Ok as i32
        || elapsed < Duration::from_millis(50)
        || elapsed >= Duration::from_millis(800)
        || !escape_sent;
    if failed {
        match last_settle_diag() {
            Some(diag) => {
                eprintln!(
                    "{}",
                    diag.line("grok_stop_times_out_within_bound_when_turn_completed_never_arrives")
                );
            }
            None => {
                eprintln!(
                    "HOST_EXEC_FLAKE_DIAG grok_stop_times_out_within_bound_when_turn_completed_never_arrives \
                     window=80ms keys_sent={sent:?} elapsed={elapsed:?} (no settle diag)"
                );
            }
        }
    }
    assert_eq!(stopped.code, ResultCode::Ok as i32, "{}", stopped.reason);
    assert!(stopped.reason.is_empty(), "{}", stopped.reason);
    assert_eq!(
        stored(&supervisor.store).usage_unavailable_reason.as_deref(),
        Some(GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON)
    );
    assert!(
        elapsed >= Duration::from_millis(50),
        "stop should wait out the settle bound (elapsed={elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_millis(800),
        "stop must not overrun the advertised settle bound (elapsed={elapsed:?})"
    );
    assert!(escape_sent, "Escape must still be sent: {sent:?}");
    assert!(
        !fake.killed.lock().unwrap().is_empty(),
        "session must still be killed after the bound"
    );
}

/// Session-file lookup shares the settle window in production, so a lookup
/// that exceeds the window times out before Escape can be sent.
#[tokio::test]
async fn grok_stop_skips_escape_when_lookup_exhausts_the_settle_window() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let (supervisor, _env) = spawned_grok(&root, fake.clone()).await;
    let (events, updates) = session_files(&supervisor);
    write_open_turn(&events, &updates);
    let _window = override_settle_window(Duration::from_millis(80));
    let _delay = override_lookup_delay(Duration::from_millis(120));

    let started = Instant::now();
    let stopped = supervisor.execute(&stop_command(), false, 1).await;
    let elapsed = started.elapsed();
    let sent = fake.sent.lock().unwrap().clone();
    let escape_sent = sent
        .iter()
        .any(|args| args.last().map(String::as_str) == Some("Escape"));
    if escape_sent && let Some(diag) = last_settle_diag() {
        eprintln!(
            "{}",
            diag.line("grok_stop_skips_escape_when_lookup_exhausts_the_settle_window")
        );
    }
    assert_eq!(stopped.code, ResultCode::Ok as i32, "{}", stopped.reason);
    assert!(
        !escape_sent,
        "Escape is skipped when session-file lookup exhausts the shared settle window: {sent:?}"
    );
    assert_eq!(
        stored(&supervisor.store).usage_unavailable_reason.as_deref(),
        Some(GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON)
    );
    assert!(
        elapsed < Duration::from_millis(800),
        "stop must not overrun the advertised settle bound (elapsed={elapsed:?})"
    );
    assert!(!fake.killed.lock().unwrap().is_empty());
}

/// A first transcript poll that outlasts the settle window still sends Escape
/// before kill (best-effort; settle does not wait for `turn_completed`).
#[tokio::test]
async fn grok_stop_sends_escape_when_first_poll_exhausts_the_short_settle_window() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let (supervisor, _env) = spawned_grok(&root, fake.clone()).await;
    let (events, updates) = session_files(&supervisor);
    write_open_turn(&events, &updates);
    let _window = override_settle_window(Duration::from_millis(80));
    let _lookup = override_lookup_budget(GROK_TEARDOWN_SETTLE_WINDOW);
    let _delay = override_first_poll_delay(Duration::from_millis(120));

    let started = Instant::now();
    let stopped = supervisor.execute(&stop_command(), false, 1).await;
    let elapsed = started.elapsed();
    let sent = fake.sent.lock().unwrap().clone();
    let escape_sent = sent
        .iter()
        .any(|args| args.last().map(String::as_str) == Some("Escape"));
    if !escape_sent && let Some(diag) = last_settle_diag() {
        eprintln!(
            "{}",
            diag.line("grok_stop_sends_escape_when_first_poll_exhausts_the_short_settle_window")
        );
    }
    assert_eq!(stopped.code, ResultCode::Ok as i32, "{}", stopped.reason);
    assert!(
        escape_sent,
        "Escape must still be sent after a slow first poll: {sent:?}"
    );
    assert!(
        elapsed < Duration::from_millis(800),
        "stop must not overrun the advertised settle bound (elapsed={elapsed:?})"
    );
    assert!(!fake.killed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn grok_stop_replay_after_terminal_save_still_reports_usage_unavailable() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let (supervisor, _env) = spawned_grok(&root, fake.clone()).await;
    let (events, updates) = session_files(&supervisor);
    write_open_turn(&events, &updates);
    let _guard = override_settle_window(Duration::from_millis(80));
    let _lookup = override_lookup_budget(GROK_TEARDOWN_SETTLE_WINDOW);

    let first = supervisor.execute(&stop_command(), false, 1).await;
    assert_eq!(first.code, ResultCode::Ok as i32, "{}", first.reason);
    let record = stored(&supervisor.store);
    assert_eq!(record.phase, crate::worker::Phase::Terminal);
    assert_eq!(
        record.usage_unavailable_reason.as_deref(),
        Some(GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON)
    );

    let replayed = supervisor.execute(&stop_command(), false, 2).await;
    assert_eq!(replayed.code, ResultCode::Ok as i32, "{}", replayed.reason);
    assert!(replayed.reason.is_empty(), "{}", replayed.reason);
    assert_eq!(
        supervisor
            .persisted_usage_unavailable(&stop_command().run.unwrap())
            .unwrap()
            .as_deref(),
        Some(GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON)
    );
}

#[tokio::test]
async fn grok_stop_with_foreign_live_token_sends_no_keys_and_refuses_kill() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let (supervisor, _env) = spawned_grok(&root, fake.clone()).await;
    let (events, updates) = session_files(&supervisor);
    write_open_turn(&events, &updates);
    fake.sessions
        .lock()
        .unwrap()
        .insert(session_name(&spawn_token()), "other-token".into());

    let started = Instant::now();
    let stopped = supervisor.execute(&stop_command(), false, 1).await;
    let elapsed = started.elapsed();
    assert_eq!(stopped.code, ResultCode::Rejected as i32, "{}", stopped.reason);
    assert!(stopped.reason.contains("live token"), "{}", stopped.reason);
    assert!(
        elapsed < Duration::from_millis(500),
        "foreign token must not enter settle wait (elapsed={elapsed:?})"
    );
    let sent = fake.sent.lock().unwrap().clone();
    assert!(
        !sent.iter().any(|args| args.iter().any(|arg| arg == "send-keys")),
        "foreign live token must never receive send-keys: {sent:?}"
    );
    assert!(fake.killed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn grok_stop_on_exited_pane_skips_send_keys_and_settle_delay() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    live(&fake);
    let (supervisor, _env) = spawned_grok(&root, fake.clone()).await;
    let (events, updates) = session_files(&supervisor);
    write_open_turn(&events, &updates);
    fake.pane_dead
        .lock()
        .unwrap()
        .insert(session_name(&spawn_token()), ("1".into(), Some(0)));

    let started = Instant::now();
    let stopped = supervisor.execute(&stop_command(), false, 1).await;
    let elapsed = started.elapsed();
    assert_eq!(stopped.code, ResultCode::Ok as i32, "{}", stopped.reason);
    assert!(stopped.reason.is_empty(), "{}", stopped.reason);
    assert!(
        elapsed < Duration::from_millis(500),
        "exited pane must skip the 5s settle wait (elapsed={elapsed:?})"
    );
    let sent = fake.sent.lock().unwrap().clone();
    assert!(
        !sent.iter().any(|args| args.iter().any(|arg| arg == "send-keys")),
        "exited pane must not receive send-keys: {sent:?}"
    );
    assert!(!fake.killed.lock().unwrap().is_empty());
}
