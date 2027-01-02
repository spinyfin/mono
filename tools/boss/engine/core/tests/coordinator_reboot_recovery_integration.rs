//! End-to-end regression coverage for the post-reboot coordinator state.
//!
//! A host reboot clears `/tmp`, so the durable coordinator record survives
//! while its tmux server and socket file do not. Restarting the app cannot
//! produce that combination: it leaves the socket file behind, and tmux then
//! reports "no server running" instead of a connect error. This test
//! constructs the reboot state directly — a committed coordinator record, a
//! private socket path that has never existed, and the real engine — and
//! asserts that the engine recreates the coordinator session.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use boss_engine::app::{ServeOverrides, serve_with_overrides};
use boss_engine::config::WorkConfig;
use boss_engine::coordinator_tmux::COORDINATOR_SESSION_NAME;
use boss_engine::work::WorkDb;
use boss_tmux::{Session, Tmux};
use tmux_fixture::TmuxServerGuard;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const PRE_REBOOT_TOKEN: &str = "pre-reboot-coordinator-token";

async fn wait_for_socket(path: &Path, timeout: Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if tokio::net::UnixStream::connect(path).await.is_ok() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("engine never bound its frontend socket at {}", path.display());
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn wait_for_recreated_coordinator(tmux: &Tmux, timeout: Duration) -> Result<Session> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let sessions = tmux.list_sessions().await?;
        if let Some(session) = sessions
            .into_iter()
            .find(|session| session.name == COORDINATOR_SESSION_NAME && session.spawn_token.is_some())
        {
            return Ok(session);
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "engine did not recreate the coordinator session on {} within {timeout:?}",
                tmux.socket_path().expect("private socket").display()
            );
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn wait_for_committed_record(db_path: &Path, previous_token: &str, timeout: Duration) -> Result<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let db = WorkDb::open(db_path.to_path_buf())?;
        if let Some(record) = db.coordinator_tmux_record()?
            && record.spawn_state == "created"
            && record.spawn_token != previous_token
        {
            return Ok(record.spawn_token);
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("coordinator metadata was not recommitted with a fresh spawn token");
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[tokio::test]
async fn engine_recreates_coordinator_when_record_survives_without_tmux_server_or_socket() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db_path = temp.path().join("state.db");
    let tmux_socket = temp.path().join("tmux.sock");
    let frontend_socket = temp.path().join("engine.sock");

    // The post-reboot precondition: no tmux server and, critically, no socket
    // file at the path the engine will use.
    assert!(!tmux_socket.exists(), "test must start with no tmux socket file");

    let tmux_binary = std::env::var_os("TEST_TMUX_BIN")
        .map(PathBuf::from)
        .context("TEST_TMUX_BIN must point at the declared tmux binary")
        .and_then(|path| std::fs::canonicalize(&path).with_context(|| format!("resolving {}", path.display())))?;
    let tmux_dir = tmux_binary
        .parent()
        .ok_or_else(|| anyhow!("declared tmux binary has no parent directory"))?;

    // Keep the real coordinator command away from any host Claude install:
    // this test is about tmux recovery, not a live model. The symlink also
    // satisfies the engine's `claude --version` probe.
    let fixture_bin = temp.path().join("bin");
    std::fs::create_dir(&fixture_bin)?;
    std::os::unix::fs::symlink("/usr/bin/true", fixture_bin.join("claude"))?;

    let mut path = fixture_bin.into_os_string();
    path.push(":");
    path.push(tmux_dir);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    // SAFETY: this is the only test in this binary, so no other test can
    // observe the PATH change while the engine resolves tmux and claude.
    unsafe { std::env::set_var("PATH", &path) };

    let _tmux_guard = TmuxServerGuard::new(tmux_binary.clone(), tmux_socket.clone());
    let tmux = Tmux::from_path_with_socket(tmux_binary.clone(), &tmux_socket)?;
    assert!(
        tmux.list_sessions().await?.is_empty(),
        "the reboot precondition must be an empty tmux inventory"
    );
    assert!(!tmux_socket.exists(), "probing the missing socket must not create it");

    // Keep the coordinator on the terminal backend. The chat backend is the
    // production default and would require the bundled agent-host binary,
    // which this tmux-focused test does not need.
    std::fs::write(
        temp.path().join("feature-flags.toml"),
        "coordinator_native_chat = false\n",
    )?;

    // A coordinator record that was fully committed before the reboot.
    {
        let db = WorkDb::open(db_path.clone())?;
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, PRE_REBOOT_TOKEN, "opus", None)?;
        db.record_coordinator_tmux_session_created_with_pane(PRE_REBOOT_TOKEN, "%pre-reboot")?;
        let record = db
            .coordinator_tmux_record()?
            .context("seeded coordinator record must exist")?;
        assert_eq!(record.spawn_state, "created");
        assert_eq!(record.spawn_token, PRE_REBOOT_TOKEN);
    }

    let work = WorkConfig::builder()
        .cwd(temp.path().to_path_buf())
        .db_path(db_path.clone())
        .tmux_socket_path(tmux_socket.clone())
        .build();
    let cfg = Arc::new(boss_engine_test_isolation::runtime_config(work, None));
    let engine_socket = frontend_socket.clone();
    let engine = tokio::spawn(async move {
        serve_with_overrides(
            cfg,
            engine_socket,
            None,
            None,
            None,
            None,
            ServeOverrides {
                local_capabilities: Some(vec!["driver=claude".to_owned()]),
                skip_cli_admission_probes: true,
                ..Default::default()
            },
        )
        .await
    });

    wait_for_socket(&frontend_socket, STARTUP_TIMEOUT).await?;
    let session = wait_for_recreated_coordinator(&tmux, RECOVERY_TIMEOUT).await?;
    let session_token = session
        .spawn_token
        .clone()
        .context("recreated coordinator session must carry its spawn token")?;
    assert_ne!(session_token, PRE_REBOOT_TOKEN);
    assert!(
        tmux_socket.exists(),
        "recreating the coordinator must recreate the private tmux socket"
    );

    let committed_token = wait_for_committed_record(&db_path, PRE_REBOOT_TOKEN, RECOVERY_TIMEOUT).await?;
    assert_eq!(
        committed_token, session_token,
        "the durable coordinator record must name the recreated session"
    );

    engine.abort();
    let _ = engine.await;
    Ok(())
}
