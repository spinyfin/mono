//! Provisions an isolated Kiro run directory through the production
//! `KiroDriver::provision_workspace` + `KiroDriver::write_permission_config`
//! path (`install_kiro_permissions`) for live terminal qualification.
//!
//! Reads `BOSS_KIRO_HOMES_DIR`, `BOSS_KIRO_AUTH_DIR`, and `BOSS_KIRO_BIN` from
//! the environment so every artifact lives under the probe's isolated output
//! directory and never touches production Boss state.
//! `--launch-script <path>` also stages a harmless first-turn brief and writes
//! the production spawn plan for execution in the supplied workspace.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use boss_engine_driver::{AgentDriver, KiroDriver, PermissionInput, SpawnRequest, WorkerKind, render_env_directive};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut run_id = None;
    let mut lease_id = String::from("lease-kiro-qual");
    let mut workspace = None;
    let mut events_socket = None;
    let mut boss_event = None;
    let mut launch_script = None;
    let mut model = String::from("amazon-ergo");
    let mut prompt_file = None;
    let mut authorize_input_file = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--run-id" => run_id = args.next(),
            "--lease-id" => lease_id = args.next().context("--lease-id requires a value")?,
            "--workspace" => workspace = args.next().map(PathBuf::from),
            "--events-socket" => events_socket = args.next().map(PathBuf::from),
            "--boss-event" => boss_event = args.next().map(PathBuf::from),
            "--model" => model = args.next().context("--model requires a value")?,
            "--prompt-file" => prompt_file = Some(PathBuf::from(args.next().context("--prompt-file requires a path")?)),
            "--authorize-input-file" => {
                authorize_input_file = Some(PathBuf::from(
                    args.next().context("--authorize-input-file requires a path")?,
                ));
            }
            "--launch-script" => {
                launch_script = Some(PathBuf::from(args.next().context("--launch-script requires a path")?));
            }
            other => bail!("unknown argument: {other}"),
        }
    }

    let run_id = run_id.context("--run-id is required")?;

    let homes_dir = PathBuf::from(
        std::env::var("BOSS_KIRO_HOMES_DIR")
            .context("BOSS_KIRO_HOMES_DIR must be set for isolated qualification provisioning")?,
    );

    let driver = KiroDriver::default();
    if let Some(path) = authorize_input_file {
        driver
            .boundary_control(&run_id)
            .context("Kiro boundary control unavailable")?
            .authorize_input(&std::fs::read_to_string(path)?)?;
        return Ok(());
    }
    let workspace = workspace.context("--workspace is required")?;
    let events_socket = events_socket.context("--events-socket is required")?;
    let boss_event = boss_event.context("--boss-event is required")?;
    let prompt = if let Some(path) = prompt_file {
        std::fs::read_to_string(path)?
    } else if launch_script.is_some() {
        "Reply exactly KIRO_STARTUP_OK. Do not use tools.".to_owned()
    } else {
        "concurrent qualification".to_owned()
    };
    driver
        .provision_workspace(&workspace, &prompt, &run_id)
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
    if let Some(path) = launch_script {
        let rules = driver.agent_rules_destination(&workspace, &run_id);
        std::fs::write(rules, "# Kiro qualification\nFollow the supplied probe instructions.\n")?;
        driver.attest_worker_rules(&run_id)?;
        let plan = driver.spawn_invocation(
            SpawnRequest::builder()
                .model(&model)
                .non_opus_auto_mode(false)
                .run_id(&run_id)
                .build(),
        );
        let mut script = String::new();
        for directive in &plan.env {
            script.push_str(&render_env_directive(directive));
        }
        script.push_str(&plan.command);
        boss_engine_driver::initial_prompt::write_private(&path, script.as_bytes())?;
    }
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
