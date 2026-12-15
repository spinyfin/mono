//! Isolated homes; durable journals outlive ephemeral credentials and caches.

use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};

use crate::DriverRuntimeState;

pub const HOMES_ROOT_ENV: &str = "BOSS_OPENCODE_HOMES_ROOT";

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct OpencodeRuntimeState {
    pub harness: String,
    pub opencode_home: PathBuf,
    pub socket_path: PathBuf,
    pub journal_path: PathBuf,
    pub workspace_path: PathBuf,
    pub session_id: Option<String>,
}

impl OpencodeRuntimeState {
    pub fn to_driver_runtime_state(&self) -> DriverRuntimeState {
        DriverRuntimeState::new(serde_json::to_value(self).expect("runtime serialization"))
    }

    pub fn from_driver_runtime_state(state: &DriverRuntimeState) -> anyhow::Result<Self> {
        let state: Self = serde_json::from_value(state.as_value().clone())?;
        ensure!(state.harness == crate::HARNESS_OPENCODE, "not an opencode runtime");
        Ok(state)
    }
}

pub fn homes_root() -> PathBuf {
    if let Some(root) = crate::test_support::OPENCODE_HOMES_OVERRIDE.with(|value| value.borrow().clone()) {
        return root;
    }
    std::env::var_os(HOMES_ROOT_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("boss-opencode-homes"))
}

pub fn home_for_run(run_id: &str) -> anyhow::Result<PathBuf> {
    Ok(homes_root().join(crate::home_paths::sanitize_run_id_for_home_labeled(
        run_id,
        "opencode HOME",
    )?))
}

pub fn assert_safe_to_delete(path: &Path) -> anyhow::Result<()> {
    let root = homes_root();
    ensure!(
        path.parent() == Some(root.as_path()),
        "opencode home must be an immediate child of its homes root"
    );
    if path.exists() {
        ensure!(
            !fs::symlink_metadata(path)?.file_type().is_symlink(),
            "opencode home cannot be a symlink"
        );
        ensure!(
            fs::canonicalize(path)?.parent() == Some(fs::canonicalize(root)?.as_path()),
            "opencode home escaped its root"
        );
    }
    Ok(())
}

pub fn provision(workspace: &Path, run_id: &str) -> anyhow::Result<OpencodeRuntimeState> {
    let token = crate::read_bedrock_bearer_token()
        .ok_or_else(|| crate::DriverCredentialsUnavailable::new("bedrock", "bearer token is missing or empty"))?;
    let home = home_for_run(run_id)?;
    ensure!(home.is_absolute(), "opencode homes root must be absolute");
    fs::create_dir_all(homes_root())?;
    // An existing home may belong to a live host. Never silently re-provision it.
    fs::create_dir(&home).context("creating fresh opencode run home")?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    assert_safe_to_delete(&home)?;
    let result = provision_in(&home, workspace, run_id, &token);
    if result.is_err() {
        let _ = reclaim(&home);
    }
    result
}

pub(super) fn provision_in(
    home: &Path,
    workspace: &Path,
    run_id: &str,
    token: &str,
) -> anyhow::Result<OpencodeRuntimeState> {
    for leaf in ["home", "xdg/config/opencode", "xdg/data", "xdg/cache", "xdg/state"] {
        fs::create_dir_all(home.join(leaf))?;
    }
    crate::scoped_home::HostToolPaths::resolve()?.provision_into(&home.join("home"))?;
    crate::initial_prompt::write_private(&home.join("bedrock-token"), token.as_bytes())?;
    crate::initial_prompt::write_private(
        &home.join("boss-bedrock-plugin.mjs"),
        include_bytes!("../../../../opencode-acp/boss-bedrock-plugin.mjs"),
    )?;
    let config = home.join("xdg/config/opencode");
    crate::initial_prompt::write_private(
        &config.join("opencode.json"),
        &serde_json::to_vec_pretty(&super::config::render(home))?,
    )?;
    crate::initial_prompt::write_private(&config.join(".gitignore"), b"*\n")?;
    // A writable config directory makes 1.19.6 install npm dependencies.
    fs::set_permissions(&config, fs::Permissions::from_mode(0o500))?;
    let sessions = crate::transcript_store::provision_durable_sessions(home, "bedrock", run_id)?;
    let socket_path = socket_path(home);
    let socket_dir = socket_path.parent().context("socket parent")?;
    fs::create_dir_all(socket_dir)
        .with_context(|| format!("creating ACP socket directory {}", socket_dir.display()))?;
    ensure!(
        !fs::symlink_metadata(socket_dir)?.file_type().is_symlink(),
        "socket directory cannot be a symlink"
    );
    fs::set_permissions(socket_dir, fs::Permissions::from_mode(0o700))?;
    Ok(OpencodeRuntimeState::builder()
        .harness(crate::HARNESS_OPENCODE)
        .opencode_home(home.to_owned())
        .workspace_path(workspace.to_owned())
        .socket_path(socket_path)
        .journal_path(sessions.join("acp-journal.jsonl"))
        .build())
}

pub fn socket_path(home: &Path) -> PathBuf {
    let digest = boss_engine_codex_hook_trust::sha256_hex_prefixed(home.as_os_str().as_encoded_bytes());
    // Test homes live inside the hermetic sandbox's writable scratch directory.
    // Production uses /tmp to stay below macOS's 104-byte socket path limit.
    let root = crate::test_support::OPENCODE_HOMES_OVERRIDE
        .with(|value| {
            value
                .borrow()
                .as_ref()
                .and_then(|root| root.parent().map(Path::to_owned))
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    root.join(format!("boss-acp-{}", &digest[7..23])).join("worker.sock")
}

pub fn teardown(state: &OpencodeRuntimeState) -> anyhow::Result<()> {
    assert_safe_to_delete(&state.opencode_home)?;
    ensure!(
        state.socket_path == socket_path(&state.opencode_home),
        "unexpected opencode socket path"
    );
    remove_file_if_present(&state.opencode_home.join("bedrock-token"))?;
    remove_file_if_present(&state.socket_path)?;
    if let Some(dir) = state.socket_path.parent() {
        match fs::remove_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn remove_file_if_present(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn reclaim(home: &Path) -> anyhow::Result<()> {
    assert_safe_to_delete(home)?;
    if home.exists() {
        let config = home.join("xdg/config/opencode");
        if config.exists() {
            ensure!(
                fs::canonicalize(&config)?.starts_with(fs::canonicalize(home)?)
                    && !fs::symlink_metadata(&config)?.file_type().is_symlink(),
                "refusing to chmod an opencode config outside its home"
            );
            fs::set_permissions(config, fs::Permissions::from_mode(0o700))?;
        }
        fs::remove_dir_all(home)?;
    }
    Ok(())
}
