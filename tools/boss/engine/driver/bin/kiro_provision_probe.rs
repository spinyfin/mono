//! Provisions an isolated Kiro run directory through the production
//! `KiroDriver::provision_workspace` + `KiroDriver::write_permission_config`
//! path (`install_kiro_permissions`) for live terminal qualification.
//!
//! Reads `BOSS_KIRO_HOMES_DIR`, `BOSS_KIRO_AUTH_DIR`, and `BOSS_KIRO_BIN` from
//! the environment so every artifact lives under the probe's isolated output
//! directory and never touches production Boss state.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use boss_engine_driver::{AgentDriver, KiroDriver, PermissionInput, WorkerKind};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut run_id = None;
    let mut lease_id = String::from("lease-kiro-qual");
    let mut workspace = None;
    let mut events_socket = None;
    let mut boss_event = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--run-id" => run_id = args.next(),
            "--lease-id" => lease_id = args.next().context("--lease-id requires a value")?,
            "--workspace" => workspace = args.next().map(PathBuf::from),
            "--events-socket" => events_socket = args.next().map(PathBuf::from),
            "--boss-event" => boss_event = args.next().map(PathBuf::from),
            other => bail!("unknown argument: {other}"),
        }
    }

    let run_id = run_id.context("--run-id is required")?;
    let workspace = workspace.context("--workspace is required")?;
    let events_socket = events_socket.context("--events-socket is required")?;
    let boss_event = boss_event.context("--boss-event is required")?;

    let homes_dir = PathBuf::from(
        std::env::var("BOSS_KIRO_HOMES_DIR")
            .context("BOSS_KIRO_HOMES_DIR must be set for isolated qualification provisioning")?,
    );

    let driver = KiroDriver::default();
    driver
        .provision_workspace(&workspace, "concurrent qualification", &run_id)
        .await
        .context("KiroDriver::provision_workspace failed")?;

    let guards_dir = homes_dir.join("shared-guards");
    std::fs::create_dir_all(&guards_dir)?;
    let path_guard = guards_dir.join("boss-path-guard.py");
    let git_store_guard = guards_dir.join("boss-git-store-guard.py");
    let checkleft_guard = guards_dir.join("boss-checkleft-push-guard.py");
    std::fs::write(&path_guard, boss_engine_driver::path_guard::PATH_GUARD_SCRIPT)?;
    std::fs::write(
        &git_store_guard,
        boss_engine_driver::git_store_guard::GIT_STORE_GUARD_SCRIPT,
    )?;
    std::fs::write(&checkleft_guard, boss_engine_driver::CHECKLEFT_PUSH_GUARD_SCRIPT)?;

    let input = PermissionInput::builder()
        .path_guard_script(path_guard)
        .git_store_guard_script(git_store_guard)
        .checkleft_guard_script(checkleft_guard)
        .worker_kind(WorkerKind::Standard)
        .workspace_path(workspace.clone())
        .events_socket_path(events_socket)
        .boss_event_path(boss_event)
        .run_id(&run_id)
        .lease_id(&lease_id)
        .execution_kind("task_implementation")
        .is_remote(false)
        .build();

    driver
        .write_permission_config(&input, &workspace)
        .await
        .context("KiroDriver::write_permission_config failed")?;

    let container = homes_dir.join(&run_id);
    let info = serde_json::json!({
        "run_id": run_id,
        "container": container,
        "process_home": container.join("process-home"),
        "kiro_home": container.join("kiro-home"),
        "control_dir": container.join("control"),
        "dump_dir": container.join("dump"),
        "runtime_dir": container.join("runtime"),
        "tmp_dir": container.join("tmp"),
    });
    println!("{}", serde_json::to_string(&info)?);
    Ok(())
}
