//! Isolated homes; durable journals outlive ephemeral credentials and caches.

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};

use crate::DriverRuntimeState;

pub const HOMES_ROOT_ENV: &str = "BOSS_OPENCODE_HOMES_ROOT";

/// Scoped per-instance configuration for isolated OpenCode provisioning and
/// spawn invocation without mutating process environment variables (`HOME`,
/// `BOSS_BEDROCK_TOKEN_FILE`, `BOSS_OPENCODE_HOMES_ROOT`,
/// `BOSS_BEDROCK_ENDPOINT`, or `BOSS_WORKER_TRANSCRIPTS_ROOT`).
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct OpencodeProvisionOptions {
    pub homes_root: PathBuf,
    pub transcripts_root: PathBuf,
    pub host_home: PathBuf,
    pub token_file: PathBuf,
    pub bedrock_endpoint: Option<String>,
    #[builder(default)]
    pub inherited_env_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct OpencodeRuntimeState {
    pub harness: String,
    pub opencode_home: PathBuf,
    pub socket_path: PathBuf,
    pub journal_path: PathBuf,
    pub workspace_path: PathBuf,
    #[serde(default)]
    pub usage_jsonl_path: Option<PathBuf>,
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
    home_for_run_in(&homes_root(), run_id)
}

pub(crate) fn home_for_run_in(root: &Path, run_id: &str) -> anyhow::Result<PathBuf> {
    Ok(root.join(crate::home_paths::sanitize_run_id_for_home_labeled(
        run_id,
        "opencode HOME",
    )?))
}

pub fn assert_safe_to_delete(path: &Path) -> anyhow::Result<()> {
    assert_safe_to_delete_in(&homes_root(), path)
}

pub(crate) fn assert_safe_to_delete_in(root: &Path, path: &Path) -> anyhow::Result<()> {
    ensure!(
        path.parent() == Some(root),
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
    let root = homes_root();
    let home = home_for_run_in(&root, run_id)?;
    ensure!(home.is_absolute(), "opencode homes root must be absolute");
    fs::create_dir_all(&root)?;
    match fs::symlink_metadata(&home) {
        Ok(_) => reclaim_interrupted_home_in(&root, None, &home)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("statting opencode run home {}", home.display())),
    }
    fs::create_dir(&home).context("creating fresh opencode run home")?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    assert_safe_to_delete_in(&root, &home)?;
    // Record the intended runtime state before provisioning can be
    // interrupted, so a later engine can distinguish this run's home from a
    // live host and safely reclaim an unstarted attempt.
    let sessions = crate::transcript_store::provision_durable_sessions(&home, "bedrock", run_id)?;
    let state = runtime_state_for_in(None, &home, workspace, sessions.join("acp-journal.jsonl"));
    crate::initial_prompt::write_private(
        &home.join(RUNTIME_STATE_FILE),
        &serde_json::to_vec(&state).context("serializing opencode runtime state")?,
    )?;
    let result = provision_in(&home, workspace, run_id, &token);
    if result.is_err() {
        let _ = reclaim_in(&root, &home);
    }
    result
}

/// Provision an isolated OpenCode run home using explicit `options` rather than
/// reading process globals or environment variables.
pub fn provision_with(
    workspace: &Path,
    run_id: &str,
    options: &OpencodeProvisionOptions,
) -> anyhow::Result<OpencodeRuntimeState> {
    let token = crate::read_bedrock_bearer_token_from(&options.token_file)
        .ok_or_else(|| crate::DriverCredentialsUnavailable::new("bedrock", "bearer token is missing or empty"))?;
    let root = &options.homes_root;
    let home = home_for_run_in(root, run_id)?;
    ensure!(home.is_absolute(), "opencode homes root must be absolute");
    fs::create_dir_all(root)?;
    match fs::symlink_metadata(&home) {
        Ok(_) => reclaim_interrupted_home_in(root, Some(root), &home)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("statting opencode run home {}", home.display())),
    }
    fs::create_dir(&home).context("creating fresh opencode run home")?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    assert_safe_to_delete_in(root, &home)?;
    let sessions =
        crate::transcript_store::provision_durable_sessions_in(&home, &options.transcripts_root, "bedrock", run_id)?;
    let state = runtime_state_for_in(Some(root), &home, workspace, sessions.join("acp-journal.jsonl"));
    crate::initial_prompt::write_private(
        &home.join(RUNTIME_STATE_FILE),
        &serde_json::to_vec(&state).context("serializing opencode runtime state")?,
    )?;
    let host_tools = crate::scoped_home::HostToolPaths::from_isolated_home(&options.host_home);
    let jj_repos = options.host_home.join(".config/jj/repos");
    let result = provision_in_with(
        &home,
        workspace,
        run_id,
        &token,
        &host_tools,
        Some(jj_repos.as_path()),
        &options.transcripts_root,
        Some(root.as_path()),
        options.bedrock_endpoint.as_deref(),
    );
    if result.is_err() {
        let _ = reclaim_in(root, &home);
    }
    result
}

/// File name of the recorded runtime state in each provisioned home.
const RUNTIME_STATE_FILE: &str = "runtime-state.json";

fn runtime_state_for_in(
    scoped_homes_root: Option<&Path>,
    home: &Path,
    workspace: &Path,
    journal_path: PathBuf,
) -> OpencodeRuntimeState {
    OpencodeRuntimeState::builder()
        .harness(crate::HARNESS_OPENCODE)
        .opencode_home(home.to_owned())
        .workspace_path(workspace.to_owned())
        .socket_path(socket_path_in(scoped_homes_root, home))
        .journal_path(journal_path)
        .usage_jsonl_path(super::config::telemetry_home(home).join("usage.jsonl"))
        .build()
}

/// Recover a home whose engine died after provisioning but before its ACP
/// host started (or whose host has since stopped). A home with a live host
/// is never replaced. Durable journals are symlinks out of the home, so
/// reclaiming it does not remove them.
fn reclaim_interrupted_home_in(
    homes_root: &Path,
    scoped_socket_homes_root: Option<&Path>,
    home: &Path,
) -> anyhow::Result<()> {
    assert_safe_to_delete_in(homes_root, home)?;
    ensure!(
        fs::symlink_metadata(home)?.is_dir(),
        "opencode run home is not a directory: {}",
        home.display()
    );
    let marker = home.join(RUNTIME_STATE_FILE);
    match fs::read(&marker) {
        Ok(bytes) => {
            let state: OpencodeRuntimeState = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing recorded opencode runtime state {}", marker.display()))?;
            ensure!(
                state.harness == crate::HARNESS_OPENCODE,
                "recorded runtime state is not opencode"
            );
            ensure!(
                state.opencode_home == home,
                "recorded opencode runtime state belongs to a different home"
            );
            let socket = socket_path_in(scoped_socket_homes_root, home);
            ensure!(
                state.socket_path == socket,
                "recorded opencode runtime state has an unexpected socket path"
            );
            ensure!(
                !host_is_live(&socket)?,
                "refusing to replace a live opencode ACP host for {}",
                home.display()
            );
            remove_socket_artifacts(&socket)?;
            reclaim_in(homes_root, home)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A crash between creating the directory and writing the marker
            // leaves an empty home. Anything else is not recognisably ours.
            ensure!(
                fs::read_dir(home)?.next().is_none(),
                "refusing to replace an unrecognised opencode home without runtime state: {}",
                home.display()
            );
            reclaim_in(homes_root, home)?;
        }
        Err(error) => {
            return Err(error).with_context(|| format!("reading recorded runtime state {}", marker.display()));
        }
    }
    Ok(())
}

fn host_is_live(socket: &Path) -> anyhow::Result<bool> {
    if let Some(dir) = socket.parent()
        && let Ok(metadata) = fs::symlink_metadata(dir)
    {
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "ACP socket directory is not a real directory: {}",
            dir.display()
        );
    }
    match fs::symlink_metadata(socket) {
        Ok(metadata) => ensure!(
            metadata.file_type().is_socket(),
            "unexpected non-socket ACP endpoint: {}",
            socket.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("statting ACP socket {}", socket.display())),
    }
    match std::os::unix::net::UnixStream::connect(socket) {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error).with_context(|| format!("probing ACP host at {}", socket.display())),
    }
}

fn remove_socket_artifacts(socket: &Path) -> anyhow::Result<()> {
    if let Some(dir) = socket.parent()
        && let Ok(metadata) = fs::symlink_metadata(dir)
    {
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "ACP socket directory is not a real directory: {}",
            dir.display()
        );
    }
    remove_file_if_present(socket)?;
    if let Some(dir) = socket.parent() {
        match fs::remove_dir(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(super) fn provision_in(
    home: &Path,
    workspace: &Path,
    run_id: &str,
    token: &str,
) -> anyhow::Result<OpencodeRuntimeState> {
    let host_tools = crate::scoped_home::HostToolPaths::resolve()?;
    let transcripts_root = crate::transcript_store::transcript_store_root()?;
    let endpoint = super::config::default_endpoint_override();
    provision_in_with(
        home,
        workspace,
        run_id,
        token,
        &host_tools,
        None,
        &transcripts_root,
        None,
        endpoint.as_deref(),
    )
}

#[allow(clippy::too_many_arguments)]
fn provision_in_with(
    home: &Path,
    workspace: &Path,
    run_id: &str,
    token: &str,
    host_tools: &crate::scoped_home::HostToolPaths,
    scoped_jj_repo_config_dir: Option<&Path>,
    transcripts_root: &Path,
    scoped_socket_homes_root: Option<&Path>,
    endpoint_override: Option<&str>,
) -> anyhow::Result<OpencodeRuntimeState> {
    for leaf in ["home", "xdg/config/opencode", "xdg/data", "xdg/cache", "xdg/state"] {
        fs::create_dir_all(home.join(leaf))?;
    }
    match scoped_jj_repo_config_dir {
        Some(jj_repos) => {
            host_tools.provision_into_with_repo_config(&home.join("home"), Some(jj_repos))?;
            host_tools.provision_jj_xdg_config_into_with_repo_config(&home.join("xdg/config"), Some(jj_repos))?;
        }
        None => {
            host_tools.provision_into(&home.join("home"))?;
            // opencode redirects XDG_CONFIG_HOME, so jj's user/repo config delegates
            // must live under the effective XDG dir, not only under HOME.
            host_tools.provision_jj_xdg_config_into(&home.join("xdg/config"))?;
        }
    }
    host_tools.provision_buildkite_xdg_config_into(&home.join("xdg/config"))?;
    crate::initial_prompt::write_private(&home.join("bedrock-token"), token.as_bytes())?;
    crate::initial_prompt::write_private(
        &home.join("boss-bedrock-plugin.mjs"),
        include_bytes!("../../../../opencode-acp/boss-bedrock-plugin.mjs"),
    )?;
    let config = home.join("xdg/config/opencode");
    crate::initial_prompt::write_private(
        &config.join("opencode.json"),
        &serde_json::to_vec_pretty(&super::config::render_with_endpoint(home, endpoint_override))?,
    )?;
    crate::initial_prompt::write_private(&config.join(".gitignore"), b"*\n")?;
    // A writable config directory makes 1.19.6 install npm dependencies.
    fs::set_permissions(&config, fs::Permissions::from_mode(0o500))?;
    let sessions = crate::transcript_store::provision_durable_sessions_in(home, transcripts_root, "bedrock", run_id)?;
    let socket_path = socket_path_in(scoped_socket_homes_root, home);
    let socket_dir = socket_path.parent().context("socket parent")?;
    fs::create_dir_all(socket_dir)
        .with_context(|| format!("creating ACP socket directory {}", socket_dir.display()))?;
    ensure!(
        !fs::symlink_metadata(socket_dir)?.file_type().is_symlink(),
        "socket directory cannot be a symlink"
    );
    fs::set_permissions(socket_dir, fs::Permissions::from_mode(0o700))?;
    Ok(runtime_state_for_in(
        scoped_socket_homes_root,
        home,
        workspace,
        sessions.join("acp-journal.jsonl"),
    ))
}

pub fn socket_path(home: &Path) -> PathBuf {
    socket_path_in(None, home)
}

pub(crate) fn socket_path_in(scoped_homes_root: Option<&Path>, home: &Path) -> PathBuf {
    let digest = boss_engine_codex_hook_trust::sha256_hex_prefixed(home.as_os_str().as_encoded_bytes());
    // Test homes live inside the hermetic sandbox's writable scratch directory.
    // Production uses /tmp to stay below macOS's 104-byte socket path limit.
    let root = scoped_homes_root
        .and_then(|root| root.parent().map(Path::to_owned))
        .or_else(|| {
            crate::test_support::OPENCODE_HOMES_OVERRIDE.with(|value| {
                value
                    .borrow()
                    .as_ref()
                    .and_then(|root| root.parent().map(Path::to_owned))
            })
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    root.join(format!("boss-acp-{}", &digest[7..23])).join("worker.sock")
}

pub fn teardown(state: &OpencodeRuntimeState) -> anyhow::Result<()> {
    teardown_with(state, None)
}

pub(crate) fn teardown_with(
    state: &OpencodeRuntimeState,
    options: Option<&OpencodeProvisionOptions>,
) -> anyhow::Result<()> {
    let default_root;
    let root = match options {
        Some(opts) => opts.homes_root.as_path(),
        None => {
            default_root = homes_root();
            default_root.as_path()
        }
    };
    assert_safe_to_delete_in(root, &state.opencode_home)?;
    let expected_socket = socket_path_in(options.map(|opts| opts.homes_root.as_path()), &state.opencode_home);
    ensure!(state.socket_path == expected_socket, "unexpected opencode socket path");
    remove_file_if_present(&state.opencode_home.join("bedrock-token"))?;
    remove_socket_artifacts(&state.socket_path)?;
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
    reclaim_in(&homes_root(), home)
}

pub(crate) fn reclaim_in(root: &Path, home: &Path) -> anyhow::Result<()> {
    assert_safe_to_delete_in(root, home)?;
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
