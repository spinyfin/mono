//! Isolated homes; durable journals outlive ephemeral credentials and caches.

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};

use crate::DriverRuntimeState;

use super::profile::{BEDROCK_PROFILE, OpencodeModelSpec, OpencodeProviderProfile};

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
    /// The opencode model option provisioned into `opencode.json` (for example
    /// `openrouter/amazon/ergo-1.0`). Absent on states written before
    /// multi-model OpenRouter support, which default to the profile's model.
    #[serde(default)]
    pub model_option: Option<String>,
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
    provision_for(&BEDROCK_PROFILE, workspace, run_id)
}

pub(crate) fn provision_for(
    profile: &OpencodeProviderProfile,
    workspace: &Path,
    run_id: &str,
) -> anyhow::Result<OpencodeRuntimeState> {
    provision_for_model(profile, workspace, run_id, None)
}

pub(crate) fn provision_for_model(
    profile: &OpencodeProviderProfile,
    workspace: &Path,
    run_id: &str,
    model: Option<&str>,
) -> anyhow::Result<OpencodeRuntimeState> {
    let token = (profile.read_credential)().ok_or_else(|| missing_credential(profile))?;
    provision_home(
        profile,
        &homes_root(),
        workspace,
        run_id,
        &token,
        &ProvisionContext::resolve(profile)?,
        model,
    )
}

/// Provision an isolated OpenCode run home using explicit `options` rather than
/// reading process globals or environment variables.
pub fn provision_with(
    workspace: &Path,
    run_id: &str,
    options: &OpencodeProvisionOptions,
) -> anyhow::Result<OpencodeRuntimeState> {
    provision_with_for(&BEDROCK_PROFILE, workspace, run_id, options)
}

pub(crate) fn provision_with_for(
    profile: &OpencodeProviderProfile,
    workspace: &Path,
    run_id: &str,
    options: &OpencodeProvisionOptions,
) -> anyhow::Result<OpencodeRuntimeState> {
    provision_with_for_model(profile, workspace, run_id, options, None)
}

pub(crate) fn provision_with_for_model(
    profile: &OpencodeProviderProfile,
    workspace: &Path,
    run_id: &str,
    options: &OpencodeProvisionOptions,
    model: Option<&str>,
) -> anyhow::Result<OpencodeRuntimeState> {
    let token = (profile.read_credential_from)(&options.token_file).ok_or_else(|| missing_credential(profile))?;
    let context = ProvisionContext {
        host_tools: crate::scoped_home::HostToolPaths::from_isolated_home(&options.host_home),
        scoped_jj_repo_config_dir: Some(options.host_home.join(".config/jj/repos")),
        transcripts_root: options.transcripts_root.clone(),
        scoped_socket_homes_root: Some(options.homes_root.clone()),
        endpoint_override: options.bedrock_endpoint.clone(),
    };
    provision_home(profile, &options.homes_root, workspace, run_id, &token, &context, model)
}

fn missing_credential(profile: &OpencodeProviderProfile) -> crate::DriverCredentialsUnavailable {
    let message = if profile.slug == boss_protocol::DRIVER_SLUG_OPENROUTER {
        "OpenRouter API key is missing or empty; add it in Settings"
    } else {
        "bearer token is missing or empty"
    };
    crate::DriverCredentialsUnavailable::new(profile.slug, message)
}

fn resolve_openrouter_model(model: Option<&str>) -> anyhow::Result<&'static super::openrouter_models::OpenRouterModel> {
    let definition = match model {
        None => &super::openrouter_models::DEEPSEEK_FLASH,
        Some(requested) => super::openrouter_models::find(requested)
            .ok_or_else(|| anyhow::anyhow!("unsupported OpenRouter model {requested:?}"))?,
    };
    // Only DeepSeek may run with the response host check off.
    ensure!(
        definition.spec.id == super::openrouter_models::DEEPSEEK_FLASH_MODEL || super::openrouter::host_check_enabled(),
        "OpenRouter model {:?} is refused while the {} feature flag is off: it may only run with the response host check",
        definition.spec.id,
        boss_feature_flags::OPENROUTER_RESPONSE_HOST_CHECK_FLAG
    );
    Ok(definition)
}

fn resolve_model_spec<'a>(
    profile: &'a OpencodeProviderProfile,
    openrouter_model: Option<&'static super::openrouter_models::OpenRouterModel>,
    requested: Option<&str>,
) -> anyhow::Result<&'a OpencodeModelSpec> {
    if let Some(model) = openrouter_model {
        return Ok(&model.spec);
    }
    if let Some(model) = requested {
        ensure!(
            profile.descriptor.model_menu.accepts_model(model),
            "unsupported {} model {model:?}",
            profile.label
        );
    }
    Ok(&profile.model)
}

fn provision_home(
    profile: &OpencodeProviderProfile,
    root: &Path,
    workspace: &Path,
    run_id: &str,
    token: &str,
    context: &ProvisionContext,
    requested_model: Option<&str>,
) -> anyhow::Result<OpencodeRuntimeState> {
    let openrouter_model = (profile.slug == boss_protocol::DRIVER_SLUG_OPENROUTER)
        .then(|| resolve_openrouter_model(requested_model))
        .transpose()?;
    let model_spec = resolve_model_spec(profile, openrouter_model, requested_model)?;
    let home = home_for_run_in(root, run_id)?;
    ensure!(home.is_absolute(), "opencode homes root must be absolute");
    fs::create_dir_all(root)?;
    match fs::symlink_metadata(&home) {
        Ok(_) => reclaim_interrupted_home_in(root, context.scoped_socket_homes_root.as_deref(), &home)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("statting opencode run home {}", home.display())),
    }
    fs::create_dir(&home).context("creating fresh opencode run home")?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    assert_safe_to_delete_in(root, &home)?;
    // Record the intended runtime state before provisioning can be
    // interrupted, so a later engine can distinguish this run's home from a
    // live host and safely reclaim an unstarted attempt.
    let sessions = crate::transcript_store::provision_durable_sessions_in(
        &home,
        &context.transcripts_root,
        profile.transcript_namespace,
        run_id,
    )?;
    let provisioned = match openrouter_model {
        Some(model) => ProvisionedModel::OpenRouter(model),
        None => ProvisionedModel::Profile(model_spec),
    };
    let state = runtime_state_for_in(
        context.scoped_socket_homes_root.as_deref(),
        &home,
        workspace,
        sessions.join("acp-journal.jsonl"),
        provisioned.spec().option,
    );
    crate::initial_prompt::write_private(
        &home.join(RUNTIME_STATE_FILE),
        &serde_json::to_vec(&state).context("serializing opencode runtime state")?,
    )?;
    let result = provision_in_with(profile, &home, workspace, run_id, token, context, provisioned);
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
    model_option: &str,
) -> OpencodeRuntimeState {
    // Watch the real durable sessions directory alongside `acp-journal.jsonl`,
    // not `<home>/sessions/usage.jsonl`: `<home>/sessions` is a symlink, which
    // contained sidecar readers (`boss-transcript-tail`) reject as a root.
    let usage_jsonl_path = journal_path.with_file_name("usage.jsonl");
    OpencodeRuntimeState::builder()
        .harness(crate::HARNESS_OPENCODE)
        .opencode_home(home.to_owned())
        .workspace_path(workspace.to_owned())
        .socket_path(socket_path_in(scoped_homes_root, home))
        .journal_path(journal_path)
        .usage_jsonl_path(usage_jsonl_path)
        .model_option(model_option)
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

struct ProvisionContext {
    host_tools: crate::scoped_home::HostToolPaths,
    scoped_jj_repo_config_dir: Option<PathBuf>,
    transcripts_root: PathBuf,
    scoped_socket_homes_root: Option<PathBuf>,
    endpoint_override: Option<String>,
}

impl ProvisionContext {
    fn resolve(profile: &OpencodeProviderProfile) -> anyhow::Result<Self> {
        Ok(Self {
            host_tools: crate::scoped_home::HostToolPaths::resolve()?,
            scoped_jj_repo_config_dir: None,
            transcripts_root: crate::transcript_store::transcript_store_root()?,
            scoped_socket_homes_root: None,
            endpoint_override: profile.default_endpoint_override(),
        })
    }
}

/// The model written into a provisioned home: an OpenRouter definition, or
/// the profile's own spec (Bedrock, and OpenRouter callers that already
/// resolved through [`resolve_model_spec`]).
#[derive(Clone, Copy)]
enum ProvisionedModel<'a> {
    OpenRouter(&'static super::openrouter_models::OpenRouterModel),
    Profile(&'a OpencodeModelSpec),
}

impl<'a> ProvisionedModel<'a> {
    fn spec(self) -> &'a OpencodeModelSpec {
        match self {
            Self::OpenRouter(model) => &model.spec,
            Self::Profile(spec) => spec,
        }
    }

    fn openrouter(self) -> Option<&'static super::openrouter_models::OpenRouterModel> {
        match self {
            Self::OpenRouter(model) => Some(model),
            Self::Profile(_) => None,
        }
    }
}

#[cfg(test)]
pub(super) fn provision_in(
    home: &Path,
    workspace: &Path,
    run_id: &str,
    token: &str,
) -> anyhow::Result<OpencodeRuntimeState> {
    provision_in_with(
        &BEDROCK_PROFILE,
        home,
        workspace,
        run_id,
        token,
        &ProvisionContext::resolve(&BEDROCK_PROFILE)?,
        ProvisionedModel::Profile(&BEDROCK_PROFILE.model),
    )
}

fn provision_in_with(
    profile: &OpencodeProviderProfile,
    home: &Path,
    workspace: &Path,
    run_id: &str,
    token: &str,
    context: &ProvisionContext,
    model: ProvisionedModel<'_>,
) -> anyhow::Result<OpencodeRuntimeState> {
    let host_tools = &context.host_tools;
    for leaf in ["home", "xdg/config/opencode", "xdg/data", "xdg/cache", "xdg/state"] {
        fs::create_dir_all(home.join(leaf))?;
    }
    match context.scoped_jj_repo_config_dir.as_deref() {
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
    crate::initial_prompt::write_private(&home.join(profile.credential_filename), token.as_bytes())?;
    crate::initial_prompt::write_private(&home.join(profile.shared_plugin_filename), profile.shared_plugin_bytes)?;
    crate::initial_prompt::write_private(&home.join(profile.plugin_filename), profile.plugin_bytes)?;
    if let Some(openrouter) = model.openrouter() {
        crate::initial_prompt::write_private(
            &home.join("openrouter-policy.json"),
            &serde_json::to_vec_pretty(&super::openrouter_models::policy_for(
                openrouter,
                context.endpoint_override.as_deref(),
                super::openrouter::host_check_enabled(),
            ))?,
        )?;
    }
    let model_spec = model.spec();
    let config = home.join("xdg/config/opencode");
    crate::initial_prompt::write_private(
        &config.join("opencode.json"),
        &serde_json::to_vec_pretty(&super::config::render_with_endpoint_and_model(
            profile,
            model_spec,
            home,
            context.endpoint_override.as_deref(),
        ))?,
    )?;
    crate::initial_prompt::write_private(&config.join(".gitignore"), b"*\n")?;
    // A writable config directory makes 1.19.6 install npm dependencies.
    fs::set_permissions(&config, fs::Permissions::from_mode(0o500))?;
    let sessions = crate::transcript_store::provision_durable_sessions_in(
        home,
        &context.transcripts_root,
        profile.transcript_namespace,
        run_id,
    )?;
    let socket_path = socket_path_in(context.scoped_socket_homes_root.as_deref(), home);
    let socket_dir = socket_path.parent().context("socket parent")?;
    fs::create_dir_all(socket_dir)
        .with_context(|| format!("creating ACP socket directory {}", socket_dir.display()))?;
    ensure!(
        !fs::symlink_metadata(socket_dir)?.file_type().is_symlink(),
        "socket directory cannot be a symlink"
    );
    fs::set_permissions(socket_dir, fs::Permissions::from_mode(0o700))?;
    Ok(runtime_state_for_in(
        context.scoped_socket_homes_root.as_deref(),
        home,
        workspace,
        sessions.join("acp-journal.jsonl"),
        model_spec.option,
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
    teardown_with_for(&BEDROCK_PROFILE, state, options)
}

pub(crate) fn teardown_with_for(
    profile: &OpencodeProviderProfile,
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
    remove_file_if_present(&state.opencode_home.join(profile.credential_filename))?;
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
