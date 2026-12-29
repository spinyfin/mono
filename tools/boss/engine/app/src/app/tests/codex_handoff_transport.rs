//! Qualified Codex -> real boss CLI -> isolated frontend -> durable handoff.
use super::*;
use boss_engine_runtime::coordinator_tmux::{
    codex_policy::probe::{adversarial_handoff, drive_handoff_command},
    handoff_write_recipe::inline_write_command,
};
use std::path::{Path, PathBuf};

fn server_state() -> (Arc<ServerState>, tempfile::TempDir) {
    let (cfg, temp) = boss_engine_test_support::frontend::handoff_config();
    let state =
        ServerState::new_arc_with_app_pid_and_merge_probe(cfg, None, None, ServerStateOverrides::default()).unwrap();
    state.set_boss_pid(std::process::id() as libc::pid_t);
    boss_engine_test_support::frontend::seed_handoff(&state.work_db);
    (state, temp)
}

async fn readback(boss: &Path, socket: &Path) -> serde_json::Value {
    let output = tokio::process::Command::new(boss)
        .env_clear()
        .env("HOME", socket.parent().unwrap())
        .env("BOSS_SOCKET_PATH", socket)
        .env("BOSS_ENGINE_AUTOSTART", "0")
        .args(["handoff", "show", "--json"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qualified_codex_persists_handoff_and_rejects_invalid_credential() {
    let Some(codex) = std::env::var_os("BOSS_HANDOFF_QUALIFIED_CODEX") else {
        eprintln!("run //tools/boss/engine/core:codex_handoff_transport_test for qualified CLI coverage");
        return;
    };
    let codex = PathBuf::from(codex).canonicalize().unwrap();
    let boss = PathBuf::from(std::env::var_os("BOSS_PROTOCOL_TEST_BINARY").unwrap())
        .canonicalize()
        .unwrap();
    let (state, dir) = server_state();
    let socket = dir.path().join("handoff.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = state.clone();
    let accept = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let pid = peer_pid(&stream).expect("kernel must identify the real CLI caller");
            assert!(server.classify_peer(Some(pid)).is_interactive_coordinator());
            tokio::spawn(handle_frontend_connection(stream, server.clone(), Some(pid)));
        }
    });
    let authorization = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    for minimum in [200, 16_000] {
        let body = adversarial_handoff(minimum);
        assert!(body.trim().len() <= boss_engine_runtime::coordinator_handoff::MAX_HANDOFF_BYTES);
        for valid in [true, false] {
            let before = readback(&boss, &socket).await;
            let stored_before = state.work_db.get_metadata(boss_work_db::HANDOFF_METADATA_KEY).unwrap();
            let rejected_body = format!("REJECT THIS MUTATION\n{body}");
            let command = inline_write_command(
                if valid { &authorization } else { "invalid-credential" },
                if valid { &body } else { &rejected_body },
            );
            let completed = qualified_command(&codex, &boss, &socket, &command).await;
            assert_eq!(completed["exit_code"].as_i64() == Some(0), valid, "{completed}");
            let output = completed["aggregated_output"].as_str().unwrap();
            assert!(
                output.contains(if valid {
                    "Coordinator handoff written:"
                } else {
                    "handoff write rejected:"
                }),
                "{completed}"
            );
            let after = readback(&boss, &socket).await;
            if valid {
                let shown = qualified_command(&codex, &boss, &socket, "boss handoff show --json").await;
                assert_eq!(shown["exit_code"], 0, "{shown}");
                let from_codex: serde_json::Value =
                    serde_json::from_str(shown["aggregated_output"].as_str().unwrap()).unwrap();
                // The accepted text is the caller's own session notes; the legacy
                // `handoff` body is the rollback mirror that wraps them.
                let notes = body.trim();
                let mirror = format!("## Session notes (main)\n{notes}");
                assert_eq!(from_codex["structured"]["working_notes"]["body"], notes);
                assert_eq!(after["structured"]["working_notes"]["body"], notes);
                assert_eq!(after["structured"]["working_notes"]["writer_spawn_token"], "test-token");
                assert_eq!(after["structured"]["working_notes"]["written_by_current_session"], true);
                assert_eq!(from_codex["handoff"]["body"], mirror);
                assert_eq!(after["handoff"]["body"], mirror);
                let reopened =
                    boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
                let stored: serde_json::Value = serde_json::from_str(
                    &reopened
                        .get_metadata(boss_work_db::HANDOFF_METADATA_KEY)
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(stored["body"], mirror);
            } else {
                assert_eq!(
                    state.work_db.get_metadata(boss_work_db::HANDOFF_METADATA_KEY).unwrap(),
                    stored_before
                );
                assert_eq!(after["handoff"]["body"], before["handoff"]["body"]);
                assert_eq!(after["handoff"]["written_at"], before["handoff"]["written_at"]);
                for field in ["body", "written_at"] {
                    assert_eq!(
                        after["structured"]["working_notes"][field],
                        before["structured"]["working_notes"][field]
                    );
                }
            }
        }
    }
    accept.abort();
    let _ = accept.await;
}

async fn qualified_command(codex: &Path, boss: &Path, socket: &Path, command: &str) -> serde_json::Value {
    let (codex, boss, socket) = (codex.to_owned(), boss.to_owned(), socket.to_owned());
    let command = command.to_owned();
    let (stdout, stderr) = tokio::task::spawn_blocking(move || drive_handoff_command(&codex, &boss, &socket, &command))
        .await
        .unwrap();
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        events
            .iter()
            .all(|event| !event["type"].as_str().unwrap_or_default().contains("approval")),
        "{stdout}"
    );
    let completed = events
        .iter()
        .filter(|event| event["type"] == "item.completed")
        .filter_map(|event| event.get("item"))
        .find(|item| item["type"] == "command_execution" && item.get("exit_code").is_some())
        .unwrap_or_else(|| panic!("command never completed unattended: {stdout}\n{stderr}"));
    completed.clone()
}
