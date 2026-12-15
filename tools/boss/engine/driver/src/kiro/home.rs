//! Boss-owned per-run `KIRO_HOME` and scoped `HOME` layout, minimum credential
//! bridge, metadata-only inventory, and safe teardown.
//!
//! Kiro stores mutable configuration, sessions, logs and settings under
//! `KIRO_HOME`, while its launcher OAuth/social token database resides at
//! `~/Library/Application Support/kiro-cli/data.sqlite3` alongside
//! `.refresh.lock`. Rather than exposing the personal `$HOME` or copying
//! credentials, each run gets:
//! - a private `kiro-home/` (`KIRO_HOME`),
//! - a scoped `process-home/` (`HOME`) delegating host tools via
//!   [`crate::scoped_home::HostToolPaths`] plus a single directory symlink for
//!   `Library/Application Support/kiro-cli`,
//! - private `control/`, `dump/`, `runtime/` and `tmp/` directories.
//!
//! No credential file is ever opened, copied, or logged.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::classify_error::KiroPreflightError;
use super::environment::{
    KIRO_EXEC_SCRIPT, KiroBinaryIdentity, KiroProcessEnvironment, qualify_kiro_binary, refuse_remote_host,
    skip_auth_probe, verify_authenticated_preflight,
};
use super::integrity::{
    HOOK_SCRIPT_FILENAME, INTEGRITY_CHECK_SCRIPT_FILENAME, KiroIntegrityArtifactsInput, render_hook_script,
    write_integrity_artifacts,
};
use super::profile::{AGENT_PROFILE_NAME, CLI_SETTINGS_JSON, DEFAULT_PROFILE_MODEL, render_agent_profile_json};
use crate::ExecutionWorkspaceKind;
use crate::WorkerKind;
use crate::scoped_home::{nonempty_env, optional_delegate};
use crate::transcript_store::{
    provision_durable_sessions, transcript_store_root, verified_durable_link, verified_durable_sessions_dir,
};

/// Process-global lock for tests that override [`KIRO_HOMES_ROOT_ENV`] or `HOME`.
pub use crate::scoped_home::SCOPED_HOME_ENV_TEST_LOCK as KIRO_HOMES_ENV_TEST_LOCK;

/// Env override for the root under which per-run Kiro containers live.
pub const KIRO_HOMES_ROOT_ENV: &str = "BOSS_KIRO_HOMES_DIR";

/// Env override for the host `Library/Application Support/kiro-cli` source in hermetic tests.
pub const KIRO_AUTH_DIR_ENV: &str = "BOSS_KIRO_AUTH_DIR";

pub(crate) const KIRO_HOMES_DIR_NAME: &str = "boss-kiro-homes";
pub(crate) const PROCESS_HOME_LEAF: &str = "process-home";
pub(crate) const KIRO_HOME_LEAF: &str = "kiro-home";
pub(crate) const CONTROL_LEAF: &str = "control";
pub(crate) const DUMP_LEAF: &str = "dump";
pub(crate) const RUNTIME_LEAF: &str = "runtime";
pub(crate) const TMP_LEAF: &str = "tmp";

/// Relative path of Kiro's launcher credential directory under `$HOME` on macOS.
pub const KIRO_AUTH_SUPPORT_LEAF: &str = "Library/Application Support/kiro-cli";
pub const KIRO_AUTH_DB_FILENAME: &str = "data.sqlite3";

/// Boss worker rules file inside `<KIRO_HOME>/steering/` (`inclusion: always`).
pub const BOSS_WORKER_RULES_FILENAME: &str = "boss-worker-rules.md";

const WORKSPACE_PATH_FILENAME: &str = "boss-workspace-path";
const WORKSPACE_KIND_FILENAME: &str = "boss-workspace-kind";
const SCRATCH_KIND_STAMP: &str = "scratch";
const CUBE_KIND_STAMP: &str = "cube";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct KiroRuntimeState {
    pub run_id: String,
    pub container_dir: PathBuf,
    pub process_home: PathBuf,
    pub kiro_home: PathBuf,
    pub control_dir: PathBuf,
    pub dump_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub workspace_path: PathBuf,
    /// Durable receipt location, retained independently of temporary homes.
    #[serde(default)]
    pub workspace_ownership_root: Option<PathBuf>,
    pub binary_identity: KiroBinaryIdentity,
}

impl KiroRuntimeState {
    pub fn to_driver_runtime_state(&self) -> crate::DriverRuntimeState {
        crate::DriverRuntimeState::new(serde_json::to_value(self).expect("KiroRuntimeState is serializable"))
    }

    pub fn from_driver_runtime_state(state: &crate::DriverRuntimeState) -> anyhow::Result<Self> {
        serde_json::from_value(state.as_value().clone()).context("decoding KiroRuntimeState from DriverRuntimeState")
    }
}

pub fn kiro_homes_root() -> PathBuf {
    match std::env::var_os(KIRO_HOMES_ROOT_ENV) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::temp_dir().join(KIRO_HOMES_DIR_NAME),
    }
}

pub fn sanitize_run_id_for_home(run_id: &str) -> anyhow::Result<String> {
    crate::home_paths::sanitize_run_id_for_home_labeled(run_id, "Kiro HOME")
}

pub fn kiro_run_container_for_run(run_id: &str) -> anyhow::Result<PathBuf> {
    let safe = sanitize_run_id_for_home(run_id)?;
    let root = kiro_homes_root();
    let container = root.join(safe);
    if !container.starts_with(&root) || container == root {
        bail!(
            "resolved Kiro run container {} is not a strict child of homes root {}",
            container.display(),
            root.display()
        );
    }
    Ok(container)
}

pub fn process_home_for_run(run_id: &str) -> anyhow::Result<PathBuf> {
    Ok(kiro_run_container_for_run(run_id)?.join(PROCESS_HOME_LEAF))
}

pub fn kiro_home_for_run(run_id: &str) -> anyhow::Result<PathBuf> {
    Ok(kiro_run_container_for_run(run_id)?.join(KIRO_HOME_LEAF))
}

/// The current process log under `KIRO_HOME/logs`. KAS names each launch
/// directory with a timestamp, so the lexicographic maximum is the latest.
pub fn latest_kiro_log(home: &Path) -> std::io::Result<Option<PathBuf>> {
    let logs = home.join("logs");
    if !logs.is_dir() {
        return Ok(None);
    }
    let mut latest: Option<PathBuf> = None;
    for entry in fs::read_dir(logs)? {
        let candidate = entry?.path().join("kiro.log");
        if candidate.is_file() && latest.as_ref().is_none_or(|prev| candidate > *prev) {
            latest = Some(candidate);
        }
    }
    Ok(latest)
}

pub fn control_dir_for_run(run_id: &str) -> anyhow::Result<PathBuf> {
    Ok(kiro_run_container_for_run(run_id)?.join(CONTROL_LEAF))
}

pub fn dump_dir_for_run(run_id: &str) -> anyhow::Result<PathBuf> {
    Ok(kiro_run_container_for_run(run_id)?.join(DUMP_LEAF))
}

pub fn runtime_dir_for_run(run_id: &str) -> anyhow::Result<PathBuf> {
    Ok(kiro_run_container_for_run(run_id)?.join(RUNTIME_LEAF))
}

pub fn tmp_dir_for_run(run_id: &str) -> anyhow::Result<PathBuf> {
    Ok(kiro_run_container_for_run(run_id)?.join(TMP_LEAF))
}

pub fn agent_rules_path_for_run(run_id: &str) -> anyhow::Result<PathBuf> {
    Ok(kiro_home_for_run(run_id)?
        .join("steering")
        .join(BOSS_WORKER_RULES_FILENAME))
}

pub fn workspace_path_stamp(control_dir: &Path) -> PathBuf {
    control_dir.join(WORKSPACE_PATH_FILENAME)
}

pub fn read_workspace_path_stamp(control_dir: &Path) -> anyhow::Result<PathBuf> {
    let path = workspace_path_stamp(control_dir);
    let raw = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("empty workspace path stamp at {}", path.display());
    }
    Ok(PathBuf::from(trimmed))
}

fn write_workspace_kind(control_dir: &Path, kind: ExecutionWorkspaceKind) -> anyhow::Result<()> {
    let path = control_dir.join(WORKSPACE_KIND_FILENAME);
    let stamp = match kind {
        ExecutionWorkspaceKind::Cube => CUBE_KIND_STAMP,
        ExecutionWorkspaceKind::Scratch => SCRATCH_KIND_STAMP,
    };
    fs::write(&path, format!("{stamp}\n")).with_context(|| format!("writing {}", path.display()))
}

pub fn resolve_host_kiro_auth_dir() -> Option<PathBuf> {
    if let Some(explicit) = nonempty_env(KIRO_AUTH_DIR_ENV) {
        return Some(explicit);
    }
    nonempty_env("HOME").map(|home| home.join(KIRO_AUTH_SUPPORT_LEAF))
}

/// Validate that `kiro_home` satisfies KAS's `userConfigDir` rules (absolute,
/// non-root, neither equal to nor an ancestor of `HOME` or host `$HOME`, and
/// disjoint from `~/.kiro`) and that no private tree contains symlinks or
/// shared hard links. `$KIRO_HOME/sessions` must be this run's durable
/// transcript directory; its target is walked so inner session files stay
/// regular files.
pub fn validate_private_layout(
    container: &Path,
    process_home: &Path,
    kiro_home: &Path,
    run_id: &str,
) -> anyhow::Result<()> {
    let root = kiro_homes_root();
    if !root.is_absolute() {
        bail!("kiro homes root {} must be an absolute path", root.display());
    }
    let relative = container
        .strip_prefix(&root)
        .context("kiro run container outside homes root")?;
    if relative.components().count() != 1 || relative.components().any(|c| !matches!(c, Component::Normal(_))) {
        bail!("invalid kiro run container {}", container.display());
    }
    if !kiro_home.is_absolute() || kiro_home == Path::new("/") {
        bail!(
            "invalid KIRO_HOME {}: KAS ignores relative or filesystem-root paths",
            kiro_home.display()
        );
    }
    if process_home.starts_with(kiro_home) || kiro_home == process_home {
        bail!(
            "invalid KIRO_HOME {}: must not equal or be an ancestor of process HOME {}",
            kiro_home.display(),
            process_home.display()
        );
    }
    if let Some(host_home) = nonempty_env("HOME") {
        if host_home == process_home || host_home == kiro_home || host_home.starts_with(kiro_home) {
            bail!(
                "refusing Kiro run layout that aliases or encloses host HOME {}",
                host_home.display()
            );
        }
        let host_kiro = host_home.join(".kiro");
        if kiro_home == host_kiro || kiro_home.starts_with(&host_kiro) {
            bail!("refusing KIRO_HOME {} inside host ~/.kiro", kiro_home.display());
        }
    }

    for ancestor in root.ancestors() {
        if ancestor != Path::new("/tmp") && ancestor != Path::new("/var") {
            check_private_entry(ancestor)?;
        }
    }
    check_private_entry(container)?;
    for private_sub in [
        kiro_home,
        &container.join(CONTROL_LEAF),
        &container.join(DUMP_LEAF),
        &container.join(TMP_LEAF),
    ] {
        check_private_tree(private_sub, run_id)?;
    }
    Ok(())
}

fn is_kiro_home_sessions_symlink(path: &Path) -> bool {
    path.file_name() == Some(std::ffi::OsStr::new("sessions"))
        && path.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new(KIRO_HOME_LEAF))
        && fs::symlink_metadata(path)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false)
}

/// Verify `$KIRO_HOME/sessions` is this run's durable transcript directory.
pub fn verified_sessions_dir(kiro_home: &Path, run_id: &str) -> anyhow::Result<PathBuf> {
    let store = transcript_store_root()?;
    verified_durable_sessions_dir(kiro_home, &store, super::TRANSCRIPT_DRIVER_SLUG, run_id)
}

pub fn check_private_entry(path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("kiro private path {} is a symlink or shared hard link", path.display());
        }
        Ok(meta) if meta.is_file() && meta.nlink() != 1 => {
            bail!("kiro private path {} is a symlink or shared hard link", path.display());
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("stat private path {}", path.display())),
    }
}

pub fn check_private_tree(path: &Path, run_id: &str) -> anyhow::Result<()> {
    if is_kiro_home_sessions_symlink(path) {
        let store = transcript_store_root()?;
        let verified = verified_durable_link(path, &store, super::TRANSCRIPT_DRIVER_SLUG, run_id)?;
        return check_private_tree(&verified, run_id);
    }
    check_private_entry(path)?;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("stat private path {}", path.display())),
    };
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            check_private_tree(&entry?.path(), run_id)?;
        }
    }
    Ok(())
}

/// Bridge ONLY `Library/Application Support/kiro-cli` into `process_home` as a symlink.
/// Never copies or opens `data.sqlite3`.
pub fn provision_credential_bridge(process_home: &Path, auth_source: Option<&Path>) -> anyhow::Result<()> {
    let Some(source) = auth_source else {
        return Ok(());
    };
    let dest = process_home.join(KIRO_AUTH_SUPPORT_LEAF);
    if dest != source {
        optional_delegate(source, &dest, "Kiro CLI authentication store")?;
    }
    Ok(())
}

/// Verify that the minimum credential material is reachable through the bridge
/// without opening or reading `data.sqlite3`.
pub fn validate_credential_bridge(process_home: &Path, auth_source: Option<&Path>) -> Result<(), KiroPreflightError> {
    let Some(source) = auth_source else {
        return Err(KiroPreflightError::login_missing(
            "host HOME / Kiro credential directory could not be resolved",
        ));
    };
    let bridge = process_home.join(KIRO_AUTH_SUPPORT_LEAF);
    let link_target = fs::read_link(&bridge).map_err(|_| {
        KiroPreflightError::login_missing(format!(
            "Kiro credential store {} is missing on this Mac",
            source.display()
        ))
    })?;
    if link_target != source {
        return Err(KiroPreflightError::login_missing(
            "Kiro credential bridge points to an unexpected directory",
        ));
    }
    let db_path = bridge.join(KIRO_AUTH_DB_FILENAME);
    let db_meta = fs::metadata(&db_path).map_err(|_| {
        KiroPreflightError::login_missing(format!(
            "Kiro credential store {} has no {}",
            source.display(),
            KIRO_AUTH_DB_FILENAME
        ))
    })?;
    if !db_meta.is_file() || db_meta.len() == 0 {
        return Err(KiroPreflightError::login_missing(format!(
            "Kiro credential database {} is empty or not a regular file",
            db_path.display()
        )));
    }
    Ok(())
}

/// Record a metadata-only inventory (names, sizes, mtimes, symlink flags —
/// never file contents) of the credential bridge and private `KIRO_HOME`.
pub fn record_credential_inventory(
    process_home: &Path,
    kiro_home: &Path,
    control_dir: &Path,
    phase: &str,
) -> anyhow::Result<()> {
    let mut entries = Vec::new();
    let bridge = process_home.join(KIRO_AUTH_SUPPORT_LEAF);
    match fs::symlink_metadata(&bridge) {
        Ok(meta) => {
            let mut target_files = Vec::new();
            if let Ok(read_dir) = fs::read_dir(&bridge) {
                let mut names: Vec<_> = read_dir.filter_map(Result::ok).collect();
                names.sort_by_key(|e| e.file_name());
                for item in names {
                    if let Ok(imeta) = item.metadata() {
                        target_files.push(json!({
                            "name": item.file_name().to_string_lossy(),
                            "size": imeta.len(),
                            "mtime_unix_seconds": imeta.mtime(),
                            "is_file": imeta.is_file(),
                        }));
                    }
                }
            }
            entries.push(json!({
                "surface": "process_home_auth_bridge",
                "relative_path": KIRO_AUTH_SUPPORT_LEAF,
                "symlink": meta.file_type().is_symlink(),
                "target_entries": target_files,
            }));
        }
        Err(err) => {
            entries.push(json!({
                "surface": "process_home_auth_bridge",
                "relative_path": KIRO_AUTH_SUPPORT_LEAF,
                "error": format!("{:?}", err.kind()),
            }));
        }
    }

    let mut kiro_home_entries = Vec::new();
    collect_metadata_tree(kiro_home, Path::new(""), 0, &mut kiro_home_entries);
    entries.push(json!({
        "surface": "kiro_home",
        "entries": kiro_home_entries,
    }));

    check_private_entry(control_dir)?;
    fs::create_dir_all(control_dir)?;
    let out_path = control_dir.join(format!("credential-files-{phase}.json"));
    check_private_entry(&out_path)?;
    crate::initial_prompt::write_private(
        &out_path,
        &serde_json::to_vec_pretty(&json!({
            "phase": phase,
            "captured_at_unix_ms": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis(),
            "entries": entries,
        }))?,
    )
}

fn collect_metadata_tree(base: &Path, relative: &Path, depth: usize, out: &mut Vec<Value>) {
    if out.len() >= 256 || depth > 4 {
        return;
    }
    let current = if relative.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(relative)
    };
    let Ok(meta) = fs::symlink_metadata(&current) else {
        return;
    };
    if !relative.as_os_str().is_empty() {
        out.push(json!({
            "path": relative,
            "size": meta.len(),
            "mtime_unix_seconds": meta.mtime(),
            "symlink": meta.file_type().is_symlink(),
            "directory": meta.is_dir(),
        }));
    }
    if meta.is_dir()
        && !meta.file_type().is_symlink()
        && let Ok(children) = fs::read_dir(&current)
    {
        let mut names: Vec<_> = children.filter_map(Result::ok).map(|e| e.file_name()).collect();
        names.sort();
        for name in names {
            if name != "sessions" && name != "logs" {
                collect_metadata_tree(base, &relative.join(name), depth + 1, out);
            }
        }
    }
}

/// Provision a fresh per-run Kiro home, run preflight checks, render the deny-all
/// profile and initial integrity manifest, and stage the PTY brief launcher.
pub fn provision_kiro_home_with_kind(
    workspace: &Path,
    prompt_text: &str,
    run_id: &str,
    kind: ExecutionWorkspaceKind,
    is_remote: bool,
) -> anyhow::Result<KiroRuntimeState> {
    provision_with_workspace_reclamation(workspace, prompt_text, run_id, kind, is_remote, true)
}

pub(super) fn provision_with_workspace_reclamation(
    workspace: &Path,
    prompt_text: &str,
    run_id: &str,
    kind: ExecutionWorkspaceKind,
    is_remote: bool,
    reclaim_workspace: bool,
) -> anyhow::Result<KiroRuntimeState> {
    provision_with_options(
        workspace,
        prompt_text,
        run_id,
        kind,
        is_remote,
        reclaim_workspace,
        false,
    )
}

pub(super) fn provision_with_options(
    workspace: &Path,
    prompt_text: &str,
    run_id: &str,
    kind: ExecutionWorkspaceKind,
    is_remote: bool,
    reclaim_workspace: bool,
    early_compaction: bool,
) -> anyhow::Result<KiroRuntimeState> {
    refuse_remote_host(is_remote, "provision_workspace")?;

    let homes_root = kiro_homes_root();
    crate::runtime_location::outside_workspace(&homes_root, workspace)?;
    fs::create_dir_all(&homes_root).with_context(|| format!("creating Kiro homes root {}", homes_root.display()))?;

    let container = kiro_run_container_for_run(run_id)?;
    let process_home = container.join(PROCESS_HOME_LEAF);
    let kiro_home = container.join(KIRO_HOME_LEAF);
    let control_dir = container.join(CONTROL_LEAF);
    let dump_dir = container.join(DUMP_LEAF);
    let runtime_dir = container.join(RUNTIME_LEAF);
    let tmp_dir = container.join(TMP_LEAF);

    validate_private_layout(&container, &process_home, &kiro_home, run_id)?;

    // Clean any stale dump/attestation files from an earlier attempt of the same run_id.
    if dump_dir.exists() {
        fs::remove_dir_all(&dump_dir)?;
    }
    for dir in [
        &process_home,
        &kiro_home.join("agents"),
        &kiro_home.join("settings"),
        &kiro_home.join("steering"),
        &control_dir,
        &dump_dir,
        &runtime_dir,
        &tmp_dir,
    ] {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }

    let binary_identity = prepare_cli_admission(
        &AdmissionDirectories {
            process_home: &process_home,
            kiro_home: &kiro_home,
            runtime_dir: &runtime_dir,
            dump_dir: &dump_dir,
            tmp_dir: &tmp_dir,
        },
        Some(&control_dir),
    )?;

    crate::initial_prompt::write_private(
        &kiro_home.join("settings/cli.json"),
        &serde_json::to_vec_pretty(&super::compaction::cli_settings(early_compaction))?,
    )?;

    let workspace_abs = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let (workspace_ownership_root, workspace_agents_identity) = if reclaim_workspace {
        let root = super::workspace::prepare(&workspace_abs, run_id)?;
        let owned = super::workspace::owned_agents(&workspace_abs)?;
        super::integrity::verify_workspace_scopes_with_ownership(&workspace_abs, owned.as_ref())?;
        (Some(root), owned)
    } else {
        super::integrity::verify_workspace_scopes_with_ownership(&workspace_abs, None)?;
        (None, None)
    };

    fs::write(
        workspace_path_stamp(&control_dir),
        format!("{}\n", workspace_abs.display()),
    )?;
    write_workspace_kind(&control_dir, kind)?;

    // Write `kiro-exec.py`, `kiro-hook.py`, `kiro-integrity-check.py`, and `agents/boss-worker.json`.
    let exec_script_path = control_dir.join("kiro-exec.py");
    let hook_script_path = control_dir.join(HOOK_SCRIPT_FILENAME);
    let check_script_path = control_dir.join(INTEGRITY_CHECK_SCRIPT_FILENAME);
    let profile_path = kiro_home.join("agents").join(format!("{AGENT_PROFILE_NAME}.json"));

    let handshake_token = super::integrity::handshake_token_for_run(run_id);
    let hook_script = render_hook_script(&control_dir, &handshake_token, None);
    let profile_json = render_agent_profile_json(&hook_script_path, DEFAULT_PROFILE_MODEL)?;

    crate::initial_prompt::write_private(&exec_script_path, KIRO_EXEC_SCRIPT.as_bytes())?;
    crate::initial_prompt::write_private(&hook_script_path, hook_script.as_bytes())?;
    crate::initial_prompt::write_private(
        &check_script_path,
        super::integrity::render_integrity_check_script().as_bytes(),
    )?;
    crate::initial_prompt::write_private(&profile_path, profile_json.as_bytes())?;

    crate::initial_prompt::provision(&control_dir, &control_dir, prompt_text, &super::KiroDriver::default())
        .context("provisioning Kiro initial-prompt launcher under the Boss-owned control directory")?;

    provision_durable_sessions(&kiro_home, super::TRANSCRIPT_DRIVER_SLUG, run_id)
        .context("linking KIRO_HOME/sessions into the durable transcript store")?;

    write_integrity_artifacts(
        &KiroIntegrityArtifactsInput::builder()
            .run_id(run_id)
            .worker_kind(WorkerKind::Standard)
            .workspace_path(&workspace_abs)
            .kiro_home(&kiro_home)
            .process_home(&process_home)
            .control_dir(&control_dir)
            .dump_dir(&dump_dir)
            .tmp_dir(&tmp_dir)
            .binary_identity(&binary_identity)
            .handshake_token(&handshake_token)
            .expected_model(DEFAULT_PROFILE_MODEL)
            .maybe_workspace_agents_identity(workspace_agents_identity)
            .build(),
    )?;

    validate_private_layout(&container, &process_home, &kiro_home, run_id)?;

    Ok(KiroRuntimeState::builder()
        .run_id(run_id)
        .container_dir(container)
        .process_home(process_home)
        .kiro_home(kiro_home)
        .control_dir(control_dir)
        .dump_dir(dump_dir)
        .runtime_dir(runtime_dir)
        .tmp_dir(tmp_dir)
        .workspace_path(workspace_abs)
        .maybe_workspace_ownership_root(workspace_ownership_root)
        .binary_identity(binary_identity)
        .build())
}

pub fn assert_kiro_home_safe_to_delete(path: &Path) -> anyhow::Result<()> {
    if path.as_os_str().is_empty() {
        bail!("refusing teardown with empty Kiro home path");
    }
    let root = kiro_homes_root();
    if root.as_os_str().is_empty() {
        bail!("refusing teardown: Boss Kiro homes root is empty");
    }
    let root_canon = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    if !path.exists() {
        if path == root || path == root_canon {
            bail!(
                "refusing teardown: Kiro home {} equals homes root {}",
                path.display(),
                root_canon.display()
            );
        }
        let parent = path.parent().unwrap_or(path);
        if !(path.starts_with(&root)
            || path.starts_with(&root_canon)
            || parent.starts_with(&root)
            || parent.starts_with(&root_canon))
        {
            bail!(
                "refusing teardown: Kiro home {} is outside homes root {}",
                path.display(),
                root_canon.display()
            );
        }
        return Ok(());
    }
    let canon = fs::canonicalize(path).with_context(|| format!("canonicalize Kiro home {}", path.display()))?;
    if canon == root_canon || !canon.starts_with(&root_canon) {
        bail!(
            "refusing to delete Kiro home {} outside homes root {}",
            canon.display(),
            root_canon.display()
        );
    }
    Ok(())
}

/// Reclaim mutable per-run Kiro state at teardown, removing CLI input history
/// (`sessions/cli/*.history`, where Kiro records both the held check line and
/// the work brief) while preserving forensic session records (`messages.jsonl`,
/// `session.json`), logs and `control/`.
pub fn reclaim_kiro_run(state: &KiroRuntimeState) -> anyhow::Result<()> {
    reclaim_with_workspace(state, true)
}

pub(super) fn reclaim_with_workspace(state: &KiroRuntimeState, reclaim_workspace: bool) -> anyhow::Result<()> {
    assert_kiro_home_safe_to_delete(&state.container_dir)?;
    let workspace_result = if reclaim_workspace && let Some(root) = &state.workspace_ownership_root {
        super::workspace::reclaim(&state.workspace_path, Some(&state.run_id), root)
    } else {
        Ok(())
    };
    if state.process_home.exists() && state.kiro_home.exists() {
        let _ = record_credential_inventory(&state.process_home, &state.kiro_home, &state.control_dir, "teardown");
    }
    let cli_history = state.kiro_home.join("sessions/cli");
    if cli_history.exists() {
        fs::remove_dir_all(&cli_history)
            .with_context(|| format!("removing Kiro CLI input history {}", cli_history.display()))?;
    }
    for transient in [&state.process_home, &state.runtime_dir, &state.tmp_dir, &state.dump_dir] {
        if transient.exists() {
            fs::remove_dir_all(transient)
                .with_context(|| format!("removing Kiro run directory {}", transient.display()))?;
        }
    }
    workspace_result
}

/// Out-of-band credential recovery probe for Kiro: exercises the same binary
/// qualification, host credential bridge check, and `kiro-cli whoami --format
/// json` preflight as worker provisioning inside an isolated temporary home,
/// then deletes that home before returning.
pub fn probe_credentials() -> anyhow::Result<()> {
    let homes_root = kiro_homes_root();
    fs::create_dir_all(&homes_root).with_context(|| format!("creating Kiro homes root {}", homes_root.display()))?;
    let probe_id = format!(
        "credential-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let container = kiro_run_container_for_run(&probe_id)?;
    let process_home = container.join(PROCESS_HOME_LEAF);
    let kiro_home = container.join(KIRO_HOME_LEAF);
    let dump_dir = container.join(DUMP_LEAF);
    let runtime_dir = container.join(RUNTIME_LEAF);
    let tmp_dir = container.join(TMP_LEAF);
    let result = prepare_cli_admission_with_auth_probe(
        &AdmissionDirectories {
            process_home: &process_home,
            kiro_home: &kiro_home,
            runtime_dir: &runtime_dir,
            dump_dir: &dump_dir,
            tmp_dir: &tmp_dir,
        },
        None,
        true,
    )
    .map(|_| ());
    if container.exists() && assert_kiro_home_safe_to_delete(&container).is_ok() {
        let _ = fs::remove_dir_all(&container);
    }
    result
}

/// Isolated directories shared by launch preparation and admission observation.
pub(super) struct AdmissionDirectories<'a> {
    pub process_home: &'a Path,
    pub kiro_home: &'a Path,
    pub runtime_dir: &'a Path,
    pub dump_dir: &'a Path,
    pub tmp_dir: &'a Path,
}

pub(super) fn prepare_cli_admission(
    dirs: &AdmissionDirectories<'_>,
    control: Option<&Path>,
) -> anyhow::Result<KiroBinaryIdentity> {
    prepare_cli_admission_with_auth_probe(dirs, control, !skip_auth_probe())
}

// Credential recovery must always probe even when worker fixtures skip auth.
fn prepare_cli_admission_with_auth_probe(
    dirs: &AdmissionDirectories<'_>,
    control: Option<&Path>,
    probe_auth: bool,
) -> anyhow::Result<KiroBinaryIdentity> {
    for dir in [
        dirs.process_home,
        dirs.kiro_home,
        dirs.runtime_dir,
        dirs.dump_dir,
        dirs.tmp_dir,
    ] {
        fs::create_dir_all(dir)?;
    }
    fs::create_dir_all(dirs.kiro_home.join("settings"))?;
    let settings = dirs.kiro_home.join("settings/cli.json");
    check_private_entry(&settings)?;
    crate::initial_prompt::write_private(&settings, CLI_SETTINGS_JSON.as_bytes())?;
    let binary = qualify_kiro_binary(dirs.tmp_dir)?;
    let environment = KiroProcessEnvironment::resolve(
        dirs.process_home,
        dirs.kiro_home,
        dirs.runtime_dir,
        dirs.dump_dir,
        dirs.tmp_dir,
        binary.executable_path.clone(),
    )?;
    environment.provision_home_delegates()?;
    let auth = resolve_host_kiro_auth_dir();
    provision_credential_bridge(dirs.process_home, auth.as_deref())?;
    if let Some(control) = control {
        record_credential_inventory(dirs.process_home, dirs.kiro_home, control, "provisioned")?;
    }
    if probe_auth {
        validate_credential_bridge(dirs.process_home, auth.as_deref()).map_err(KiroPreflightError::into_anyhow)?;
        let result = verify_authenticated_preflight(&environment);
        if let Some(control) = control {
            record_credential_inventory(dirs.process_home, dirs.kiro_home, control, "after-probe")?;
        }
        result?;
    }
    Ok(binary)
}
