//! Opt-in live test of the coordinator chat backend against the real
//! `boss-agent-host`, the real `@agentclientprotocol/claude-agent-acp` adapter,
//! the real `claude` CLI, and a private isolated tmux server.
//!
//! Tagged `manual` and `requires-credentials` in `BUILD.bazel` because it
//! requires a logged-in Claude session and an installed ACP adapter
//! (`BOSS_COORDINATOR_ACP_ADAPTER_CMD` or `claude-agent-acp` on `PATH`).
//!
//! Run explicitly with:
//! ```sh
//! bazel test --test_env=BOSS_COORDINATOR_ACP_ADAPTER_CMD \
//!   --test_output=streamed //tools/boss/engine/core:coordinator_chat_live_test
//! ```

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use boss_engine::config::WorkConfig;
use boss_engine::coordinator_tmux::chat_backend::{
    ChatHealth, ChatLaunchContext, inspect_chat_health, reject_claude_temp_session_dir,
};
use boss_engine::coordinator_tmux::{
    CoordinatorSpawn, CoordinatorSupervisorOutcome, RealClaudeVersionProbe, ensure_for_attach_with_chat,
    restart_if_dead_with_chat,
};
use boss_engine::work::WorkDb;
use boss_protocol::{
    CoordinatorBackend, CoordinatorChatConnectionPhase, CoordinatorChatItemKind, CoordinatorChatMessageRole,
};
use boss_tmux::Tmux;

fn configured_adapter_cmd(temp_dir: &std::path::Path) -> Option<Vec<String>> {
    let db_path = temp_dir.join("state.db");
    WorkConfig::load_from(|key| match key {
        "BOSS_DB_PATH" => Some(db_path.clone().into_os_string()),
        other => std::env::var_os(other),
    })
    .ok()
    .and_then(|cfg| cfg.coordinator_acp_adapter_cmd)
}

fn find_child_claude_pid(pane_pid: i32) -> Option<i32> {
    let output = std::process::Command::new("pgrep")
        .args(["-P", &pane_pid.to_string()])
        .output()
        .ok()?;
    let mut queue: Vec<i32> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<i32>().ok())
        .collect();
    while let Some(pid) = queue.pop() {
        let comm = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .unwrap_or_default();
        if comm.contains("claude") {
            return Some(pid);
        }
        if let Ok(children) = std::process::Command::new("pgrep")
            .args(["-P", &pid.to_string()])
            .output()
        {
            for line in String::from_utf8_lossy(&children.stdout).lines() {
                if let Ok(child) = line.trim().parse::<i32>() {
                    queue.push(child);
                }
            }
        }
    }
    None
}

#[tokio::test]
async fn live_chat_backend_launch_adopt_and_s16_recovery() {
    let temp = tempfile::Builder::new()
        .prefix("boss-chat-live-")
        .tempdir_in("/tmp")
        .expect("create isolated temp dir under /tmp");
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    reject_claude_temp_session_dir(&session_dir).expect("session dir must be outside /private/tmp/claude-<uid>/");
    std::fs::write(
        session_dir.join("CLAUDE.md"),
        "Reply briefly with one short sentence confirming you received the brief.\n",
    )
    .unwrap();

    let tmux_bin = tmux_fixture::declared_tmux_binary().expect("host tmux runfile must be present");
    let tmux_socket = temp.path().join("tmux.sock");
    let _tmux_guard = tmux_fixture::TmuxServerGuard::new(tmux_bin.clone(), tmux_socket.clone());
    let tmux = Tmux::from_path_with_socket(tmux_bin, tmux_socket).expect("create isolated tmux handle");
    let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
    let docs = Arc::new(boss_engine_design_docs::DesignDocsService::new(
        temp.path().join("docs-cache"),
    ));
    let adapter_cmd = configured_adapter_cmd(temp.path());
    let chat_ctx = ChatLaunchContext::builder()
        .maybe_adapter_cmd(adapter_cmd)
        .setup_timeout(Duration::from_secs(45))
        .service_live_timeout(Duration::from_secs(20))
        .build();

    // 1. Launch on the chat backend: preflight -> boss-agent-host -> initialize
    //    (version >= 0.110.0 + Air capabilities) -> session/new
    //    (allowDangerouslySkipPermissions: false, verifying bypassPermissions
    //    is absent) -> model -> auto -> brief queued from private input home.
    let started = ensure_for_attach_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&RealClaudeVersionProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&chat_ctx)
            .build(),
    )
    .await
    .expect("chat backend launch must succeed against the real adapter");

    assert_eq!(started.record.backend, CoordinatorBackend::Chat);
    let service = started.chat_service.expect("live ChatService");

    // Wait for the session-start brief turn to produce an assistant message.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    loop {
        let snapshot = service.fetch(0).await.unwrap();
        let has_reply = snapshot.items.iter().any(|item| {
            matches!(
                &item.kind,
                CoordinatorChatItemKind::Message(msg) if msg.role == CoordinatorChatMessageRole::Coordinator && !msg.text.trim().is_empty()
            )
        });
        if has_reply {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for assistant reply to session-start brief; state={:?}",
            snapshot.state
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // 2. Simulate an engine restart: shut down ChatService while the tmux pane
    //    and boss-agent-host keep running, then adopt via restart_if_dead_with_chat.
    service.shutdown().await;
    let adopted = match restart_if_dead_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&RealClaudeVersionProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&chat_ctx)
            .build(),
        0,
    )
    .await
    .expect("adoption must succeed")
    {
        CoordinatorSupervisorOutcome::AdoptedChat { record, chat_service } => {
            assert_eq!(record.spawn_token, started.record.spawn_token);
            chat_service
        }
        other => panic!("expected AdoptedChat, got {other:?}"),
    };
    assert_eq!(inspect_chat_health(&adopted).await, ChatHealth::Healthy);

    // 3. Spike S16: kill the Claude Code child process under the live adapter,
    //    send a prompt so the adapter surfaces the dead-child error, and verify
    //    the supervisor kills and recreates a fresh generation.
    let pane_pid = boss_engine::coordinator_tmux::pane_pid(&tmux, &started.record)
        .await
        .expect("read coordinator pane pid");
    if let Some(claude_pid) = find_child_claude_pid(pane_pid) {
        let _ = std::process::Command::new("kill")
            .args(["-9", &claude_pid.to_string()])
            .status();
        let _ = adopted
            .send_operator_message("ping after claude crash".to_owned(), "s16-probe-1".to_owned())
            .await;
        let fail_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let fetched = adopted.fetch(0).await.unwrap();
            if matches!(fetched.state.phase, CoordinatorChatConnectionPhase::Failed { .. }) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < fail_deadline,
                "dead Claude child did not transition phase to Failed: {:?}",
                fetched.state
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let mut supervisor_ctx = chat_ctx.clone();
        supervisor_ctx.live_service = Some(adopted);
        let recreated = match restart_if_dead_with_chat(
            &CoordinatorSpawn::builder()
                .work_db(&db)
                .tmux(&tmux)
                .create_tmux(&tmux)
                .model("opus")
                .working_directory(&session_dir)
                .version_probe(&RealClaudeVersionProbe)
                .design_docs(&docs)
                .backend(CoordinatorBackend::Chat)
                .chat(&supervisor_ctx)
                .build(),
            0,
        )
        .await
        .expect("supervisor recreate after S16 must succeed")
        {
            CoordinatorSupervisorOutcome::Recreated(outcome) => outcome,
            other => panic!("expected Recreated after S16 failure, got {other:?}"),
        };
        assert_ne!(recreated.record.spawn_token, started.record.spawn_token);
        if let Some(svc) = recreated.chat_service {
            svc.shutdown().await;
        }
        let _ = tmux
            .kill_session_verified(&recreated.record.session_name, &recreated.record.spawn_token)
            .await;
    } else {
        adopted.shutdown().await;
        let _ = tmux
            .kill_session_verified(&started.record.session_name, &started.record.spawn_token)
            .await;
    }
}
