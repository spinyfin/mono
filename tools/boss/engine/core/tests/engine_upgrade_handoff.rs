//! End-to-end integration tests for atomic app-driven engine upgrade handoff
//! vs. `boss` CLI auto-start.
//!
//! Exercises real OS processes (`engine_fixture_test` and the `boss` CLI binary)
//! across the exact 2026-12-14 race window:
//!   1. Old engine is running with a seeded task and control token.
//!   2. App publishes `<pid_file>.handoff` (when `engine_upgrade_handoff_gate`
//!      is enabled), sends the `Shutdown` RPC, and waits for the old engine to
//!      exit.
//!   3. While the socket is unreachable and no engine holds the instance lock,
//!      a `boss task show <id> --json` CLI process runs with auto-start enabled.
//!   4. The app spawns its replacement engine (`BOSS_APP_PID`,
//!      `BOSS_ENGINE_HANDOFF_TOKEN`).
//!
//! Verifies both:
//!   - Default ON (`engine_upgrade_handoff_gate = true`): the CLI call waits and
//!     succeeds against the replacement engine, the app's engine alone owns the
//!     instance lock, and `engine-audit.log` records zero `instance_lock_failed`
//!     or competing standalone starts.
//!   - Runtime kill switch OFF (`SetFeatureFlag` RPC before shutdown): restores
//!     the pre-fix behaviour where the CLI auto-starts a standalone engine in
//!     the gap and the app's engine loses the instance lock.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use boss_client::{
    BossClient, ENGINE_HANDOFF_TOKEN_ENV, ENGINE_UPGRADE_HANDOFF_GATE_FLAG, HandoffMarkerGuard, read_pid_file,
    wait_for_socket,
};
use boss_protocol::{CreateChoreInput, CreateProductInput, FrontendEvent, FrontendRequest, WorkItem};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

fn resolve_runfile(env_key: &str) -> Result<PathBuf> {
    let rel = std::env::var(env_key).with_context(|| format!("{env_key} must be set by BUILD.bazel"))?;
    let direct = PathBuf::from(&rel);
    if direct.is_file() {
        return Ok(std::fs::canonicalize(&direct).unwrap_or(direct));
    }
    if let Some(srcdir) = std::env::var_os("TEST_SRCDIR") {
        let workspace = std::env::var("TEST_WORKSPACE").unwrap_or_else(|_| "_main".into());
        let candidate = PathBuf::from(srcdir).join(workspace).join(&rel);
        if candidate.is_file() {
            return Ok(std::fs::canonicalize(&candidate).unwrap_or(candidate));
        }
    }
    bail!("could not locate runfile for {env_key}={rel}");
}

struct EngineProcess {
    child: Child,
    stderr_log: PathBuf,
}

impl EngineProcess {
    fn spawn(
        engine_bin: &Path,
        socket_path: &Path,
        audit_path: &Path,
        stderr_log: PathBuf,
        app_pid: Option<u32>,
        handoff_token: Option<&str>,
    ) -> Result<Self> {
        let stderr_file = std::fs::File::create(&stderr_log)
            .with_context(|| format!("create engine stderr log {}", stderr_log.display()))?;
        let mut cmd = Command::new(engine_bin);
        cmd.args(["--socket-path", socket_path.to_str().expect("utf-8 socket")])
            .env("BOSS_ENGINE_AUDIT_PATH", audit_path)
            .env_remove("BOSS_EVENTS_SOCKET")
            .env_remove("BOSS_DB_PATH")
            .env_remove("BOSS_ENGINE_PID_PATH")
            .env_remove("BOSS_ENGINE_CONTROL_TOKEN_PATH")
            .env_remove("BOSS_RUN_ID")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr_file));

        match app_pid {
            Some(pid) => {
                cmd.env("BOSS_APP_PID", pid.to_string());
            }
            None => {
                cmd.env_remove("BOSS_APP_PID");
            }
        }
        match handoff_token {
            Some(token) => {
                cmd.env(ENGINE_HANDOFF_TOKEN_ENV, token);
            }
            None => {
                cmd.env_remove(ENGINE_HANDOFF_TOKEN_ENV);
            }
        }

        let child = cmd.spawn().context("spawn engine_fixture_test")?;
        Ok(Self { child, stderr_log })
    }

    fn wait_until_listening(&mut self, socket_path: &Path) -> Result<()> {
        let expected = format!("boss-engine listening on {}", socket_path.display());
        let stdout = self.child.stdout.take().context("engine stdout pipe missing")?;
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let line = line.context("read engine stdout")?;
            if line.trim() == expected {
                return Ok(());
            }
        }
        let status = self.child.wait().ok();
        let stderr = std::fs::read_to_string(&self.stderr_log).unwrap_or_default();
        bail!(
            "engine exited ({status:?}) before announcing {}: {stderr}",
            socket_path.display()
        )
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for EngineProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn seed_task(socket_path: &Path) -> Result<String> {
    let mut client = BossClient::connect_socket(socket_path.to_str().unwrap()).await?;
    let product_id = match client
        .send_request(&FrontendRequest::CreateProduct {
            input: CreateProductInput::builder()
                .name("Handoff Product")
                .repo_remote_url("git@github.com:example/handoff.git")
                .build(),
        })
        .await?
    {
        FrontendEvent::WorkItemCreated {
            item: WorkItem::Product(product),
        } => product.id,
        other => bail!("unexpected CreateProduct event: {other:?}"),
    };

    let task_id = match client
        .send_request(&FrontendRequest::CreateChore {
            input: CreateChoreInput::builder()
                .product_id(product_id)
                .name("Verify atomic upgrade handoff")
                .autostart(false)
                .build(),
        })
        .await?
    {
        FrontendEvent::WorkItemCreated { item } => item.primary_id().to_owned(),
        other => bail!("unexpected CreateChore event: {other:?}"),
    };
    Ok(task_id)
}

async fn shutdown_engine_and_wait(engine: &mut EngineProcess, socket_path: &Path, token_path: &Path) -> Result<()> {
    let raw_token =
        std::fs::read_to_string(token_path).with_context(|| format!("read control token {}", token_path.display()))?;
    let parsed: serde_json::Value = serde_json::from_str(&raw_token)?;
    let token = parsed["token"]
        .as_str()
        .ok_or_else(|| anyhow!("missing token string in {}", token_path.display()))?
        .to_owned();
    let mut client = BossClient::connect_socket(socket_path.to_str().unwrap()).await?;
    match client.send_request(&FrontendRequest::Shutdown { token }).await? {
        FrontendEvent::ShutdownAccepted => {}
        other => bail!("expected ShutdownAccepted, got {other:?}"),
    }
    drop(client);

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some(_status) = engine.child.try_wait()? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    bail!("old engine pid {} did not exit within 15s of Shutdown", engine.pid())
}

fn spawn_cli_task_show(
    boss_bin: &Path,
    engine_bin: &Path,
    socket_path: &Path,
    audit_path: &Path,
    task_id: &str,
) -> Result<Child> {
    Command::new(boss_bin)
        .args(["task", "show", task_id, "--json"])
        .env("BOSS_SOCKET_PATH", socket_path)
        .env("BOSS_ENGINE_BIN", engine_bin)
        .env("BOSS_ENGINE_AUDIT_PATH", audit_path)
        .env_remove("BOSS_RUN_ID")
        .env_remove("BOSS_APP_PID")
        .env_remove(ENGINE_HANDOFF_TOKEN_ENV)
        .env_remove("BOSS_EVENTS_SOCKET")
        .env_remove("BOSS_DB_PATH")
        .env_remove("BOSS_ENGINE_PID_PATH")
        .env_remove("BOSS_ENGINE_CONTROL_TOKEN_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn boss CLI")
}

#[test]
fn client_and_registry_handoff_flag_names_match() {
    assert_eq!(
        ENGINE_UPGRADE_HANDOFF_GATE_FLAG,
        boss_engine::feature_flags::ENGINE_UPGRADE_HANDOFF_GATE_FLAG
    );
}

#[tokio::test]
async fn cli_autostart_in_upgrade_gap_waits_for_app_engine_and_never_steals_lock() -> Result<()> {
    let engine_bin = resolve_runfile("BOSS_HANDOFF_TEST_ENGINE")?;
    let boss_bin = resolve_runfile("BOSS_HANDOFF_TEST_CLI")?;

    let tmp = tempfile::tempdir()?;
    let socket_path = tmp.path().join("upgrade.sock");
    let pid_path = tmp.path().join("upgrade.pid");
    let token_path = tmp.path().join("upgrade.control-token");
    let audit_path = tmp.path().join("engine-audit.log");

    // 1. Start old engine (launched by an app process) and seed a chore.
    let app_pid = std::process::id();
    let mut old_engine = EngineProcess::spawn(
        &engine_bin,
        &socket_path,
        &audit_path,
        tmp.path().join("old-engine.stderr"),
        Some(app_pid),
        None,
    )?;
    old_engine.wait_until_listening(&socket_path)?;
    assert!(wait_for_socket(socket_path.to_str().unwrap(), STARTUP_TIMEOUT).await);
    let old_pid = old_engine.pid();
    let task_id = seed_task(&socket_path).await?;

    // 2. App publishes the handoff marker BEFORE Shutdown RPC.
    let handoff_token = "handoff-token-upgrade-gap";
    let handoff_guard = HandoffMarkerGuard::acquire(
        pid_path.to_str().unwrap(),
        app_pid,
        Some(old_pid),
        handoff_token,
        socket_path.to_str().unwrap(),
        Duration::from_secs(60),
    )?;

    // 3. Shut down the old engine and confirm its process exited (instance lock released).
    shutdown_engine_and_wait(&mut old_engine, &socket_path, &token_path).await?;
    assert!(
        !boss_client::engine_socket_reachable(socket_path.to_str().unwrap()).await,
        "old engine socket must be closed in the handoff gap"
    );

    // 4. Launch `boss task show <id> --json` right inside the gap with autostart ON.
    let cli_child = spawn_cli_task_show(&boss_bin, &engine_bin, &socket_path, &audit_path, &task_id)?;
    // Give the CLI plenty of time in the gap to miss the socket and hit autostart.
    tokio::time::sleep(Duration::from_millis(350)).await;

    // 5. Launch the app's replacement engine with the matching handoff token.
    let mut new_engine = EngineProcess::spawn(
        &engine_bin,
        &socket_path,
        &audit_path,
        tmp.path().join("new-engine.stderr"),
        Some(app_pid),
        Some(handoff_token),
    )?;
    new_engine.wait_until_listening(&socket_path)?;
    let new_app_engine_pid = new_engine.pid();
    drop(handoff_guard);

    // 6. CLI call must wait out the gap and succeed against the app's replacement engine.
    let cli_output = tokio::task::spawn_blocking(move || cli_child.wait_with_output())
        .await
        .context("join boss CLI wait")??;
    let stdout = String::from_utf8_lossy(&cli_output.stdout);
    let stderr = String::from_utf8_lossy(&cli_output.stderr);
    assert!(
        cli_output.status.success(),
        "boss CLI must succeed after waiting for app engine; status={} stdout={stdout} stderr={stderr}",
        cli_output.status
    );
    let parsed_json: serde_json::Value =
        serde_json::from_str(&stdout).with_context(|| format!("decode CLI JSON output: {stdout}"))?;
    assert!(
        stdout.contains(&task_id),
        "CLI JSON output must return the seeded task {task_id}, got: {parsed_json}"
    );

    // 7. Exactly one replacement engine — the app's — owns the instance lock and serves the socket.
    assert!(
        new_engine.child.try_wait()?.is_none(),
        "app's replacement engine must stay alive"
    );
    assert_eq!(
        read_pid_file(pid_path.to_str().unwrap()),
        Some(new_app_engine_pid),
        "pid file must name the app's replacement engine"
    );

    let audit_records: Vec<serde_json::Value> = std::fs::read_to_string(&audit_path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("valid audit json line"))
        .collect();
    assert!(
        !audit_records.iter().any(|r| r["event"] == "instance_lock_failed"),
        "no instance_lock_failed event may occur during gated handoff: {audit_records:?}"
    );
    let started_pids: Vec<(u64, &str)> = audit_records
        .iter()
        .filter(|r| r["event"] == "start")
        .map(|r| {
            (
                r["pid"].as_u64().unwrap_or(0),
                r["launched_by"].as_str().unwrap_or("unknown"),
            )
        })
        .collect();
    assert_eq!(
        started_pids,
        vec![(u64::from(old_pid), "app"), (u64::from(new_app_engine_pid), "app")],
        "only the old and replacement app engines may start; no standalone CLI engine may spawn"
    );

    shutdown_engine_and_wait(&mut new_engine, &socket_path, &token_path).await?;
    Ok(())
}

#[tokio::test]
async fn runtime_kill_switch_off_restores_pre_fix_cli_autostart_race() -> Result<()> {
    let engine_bin = resolve_runfile("BOSS_HANDOFF_TEST_ENGINE")?;
    let boss_bin = resolve_runfile("BOSS_HANDOFF_TEST_CLI")?;

    let tmp = tempfile::tempdir()?;
    let socket_path = tmp.path().join("killswitch.sock");
    let pid_path = tmp.path().join("killswitch.pid");
    let token_path = tmp.path().join("killswitch.control-token");
    let audit_path = tmp.path().join("engine-audit.log");

    let mut old_engine = EngineProcess::spawn(
        &engine_bin,
        &socket_path,
        &audit_path,
        tmp.path().join("old-engine.stderr"),
        Some(30_001),
        None,
    )?;
    old_engine.wait_until_listening(&socket_path)?;
    let task_id = seed_task(&socket_path).await?;

    // Toggle the runtime kill switch OFF through the live engine RPC (`bossctl flags set` path).
    {
        let mut client = BossClient::connect_socket(socket_path.to_str().unwrap()).await?;
        match client
            .send_request(&FrontendRequest::SetFeatureFlag {
                name: ENGINE_UPGRADE_HANDOFF_GATE_FLAG.into(),
                enabled: false,
                source: Some("bossctl".into()),
            })
            .await?
        {
            FrontendEvent::FeatureFlagSet { name, enabled } => {
                assert_eq!(name, ENGINE_UPGRADE_HANDOFF_GATE_FLAG);
                assert!(!enabled, "kill switch must report disabled");
            }
            other => bail!("unexpected SetFeatureFlag response: {other:?}"),
        }
    }
    assert!(
        !boss_client::is_handoff_gate_enabled(&tmp.path().join("feature-flags.toml")),
        "SetFeatureFlag RPC must persist engine_upgrade_handoff_gate = false to feature-flags.toml"
    );

    // Even if a marker were present (and in production the app also skips writing it when off),
    // turning the kill switch off restores pre-fix CLI autostart in the gap.
    let app_pid = std::process::id();
    let _marker = HandoffMarkerGuard::acquire(
        pid_path.to_str().unwrap(),
        app_pid,
        Some(old_engine.pid()),
        "ignored-when-flag-off",
        socket_path.to_str().unwrap(),
        Duration::from_secs(60),
    )?;

    shutdown_engine_and_wait(&mut old_engine, &socket_path, &token_path).await?;

    // CLI runs in the gap with the kill switch OFF -> spawns a standalone engine that claims the lock.
    let cli_child = spawn_cli_task_show(&boss_bin, &engine_bin, &socket_path, &audit_path, &task_id)?;
    let cli_output = tokio::task::spawn_blocking(move || cli_child.wait_with_output())
        .await
        .context("join boss CLI wait")??;
    assert!(
        cli_output.status.success(),
        "standalone CLI autostart serves the CLI request when kill switch is off"
    );
    let cli_engine_pid = read_pid_file(pid_path.to_str().unwrap()).context("standalone CLI engine wrote pid file")?;

    // Now the app's engine attempts to start and loses the instance lock to the CLI's standalone engine.
    let mut app_engine = EngineProcess::spawn(
        &engine_bin,
        &socket_path,
        &audit_path,
        tmp.path().join("app-engine.stderr"),
        Some(app_pid),
        Some("ignored-when-flag-off"),
    )?;
    let err = app_engine
        .wait_until_listening(&socket_path)
        .expect_err("app engine must lose the instance lock when kill switch is off");
    assert!(
        format!("{err:#}").contains("instance lock held")
            || format!("{err:#}").contains("already listening on the events socket"),
        "expected singleton lock/socket refusal when kill switch is off, got: {err:#}"
    );
    assert_eq!(
        read_pid_file(pid_path.to_str().unwrap()),
        Some(cli_engine_pid),
        "standalone CLI engine keeps ownership of the instance lock when kill switch is off"
    );

    // Clean up the standalone engine started by the CLI so no background child outlives the test.
    let _ = Command::new("/bin/kill")
        .args(["-TERM", &cli_engine_pid.to_string()])
        .status();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let alive = Command::new("/bin/kill")
            .args(["-0", &cli_engine_pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !alive {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    Ok(())
}
