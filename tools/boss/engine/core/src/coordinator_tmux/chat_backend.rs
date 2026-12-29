//! Chat backend lifecycle for the Boss coordinator.
//!
//! When `coordinator_native_chat` is enabled, the coordinator's tmux pane runs
//! `boss-agent-host` wrapping `@agentclientprotocol/claude-agent-acp` instead
//! of interactive `claude`. This module owns:
//!
//! - Pre-launch safety checks (refusing session directories under
//!   `/private/tmp/claude-<uid>/`, where Claude Code silently skips `CLAUDE.md`)
//!   and preflight resolution of `boss-agent-host`, the ACP adapter command,
//!   and `claude`.
//! - Host socket and generation-store path derivation beside `tmux.sock`.
//! - The ACP startup handshake (`initialize` with capability + version gates,
//!   `session/new` with `allowDangerouslySkipPermissions: false`,
//!   `session/set_config_option` for the model, `session/set_mode` for `auto`).
//! - Starting and adopting [`ChatService`], delivering the session-start brief
//!   from the private input home, and evaluating live chat session health
//!   (including dead-Claude-under-live-adapter failures).

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

use crate::host_capability_probe::is_executable_file;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use boss_engine_coordinator_chat::service::{ConnectError, HostConnection, HostFrame};
use boss_engine_coordinator_chat::{
    ChatService, ConnectionStatus, CredentialRedactor, Direction, Generation, GenerationStore, HostEndpoint,
    RetentionPolicy, ServiceConfig, ServiceTuning, read_intent_file_if_exists,
};
use boss_protocol::{CoordinatorChatAuthState, CoordinatorChatConnectionPhase};
use boss_tmux::Tmux;
use serde_json::{Value, json};

use super::codex_backend;
use super::inbox;
use crate::config::COORDINATOR_ACP_ADAPTER_CMD_ENV;
use crate::work::{CoordinatorDriver, CoordinatorTmuxRecord, WorkDb};

/// Minimum supported `@agentclientprotocol/claude-agent-acp` version.
pub const MIN_ADAPTER_VERSION: (u64, u64, u64) = (0, 110, 0);

/// JetBrains Air extension capabilities required from the ACP adapter so
/// background subagents and async tasks do not hold turns open indefinitely.
pub const REQUIRED_AIR_CAPABILITIES: &[&str] = &["backgroundSubagents", "asyncTasks", "nativeSubagentSessions"];

/// Bundled adapter binary selected when
/// [`COORDINATOR_ACP_ADAPTER_CMD_ENV`] is unset.
pub const DEFAULT_ADAPTER_PROGRAM: &str = "claude-agent-acp";

/// Filename of the private session-start brief under the sibling
/// `*.coordinator-input` directory.
pub const CHAT_INITIAL_PROMPT_FILENAME: &str = "initial-prompt.txt";

/// Default upper bound on waiting for `boss-agent-host` to bind its socket and
/// complete the ACP setup RPCs (`initialize`, `session/new`, model, mode).
pub const DEFAULT_SETUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Default upper bound on waiting for `ChatService` to reach
/// [`ConnectionStatus::Live`] on launch or restart adoption.
pub const DEFAULT_SERVICE_LIVE_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum Unix domain socket path length (macOS `sockaddr_un.sun_path` is 104
/// bytes including the trailing NUL).
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 103;

const CHAT_SOCKET_DIR_NAME: &str = "chat";
const CHAT_SOCKET_FILENAME: &str = "host.sock";
const CHAT_STORE_DIR_NAME: &str = "coordinator-chat";

/// Resolved absolute paths from preflight, ready to build the pane command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatPreflightResult {
    pub agent_host_bin: PathBuf,
    pub adapter_program: PathBuf,
    pub adapter_args: Vec<String>,
    pub claude_bin: PathBuf,
    pub claude_version: Option<String>,
}

/// Dependency-injected preflight check so lifecycle tests stay hermetic.
#[async_trait::async_trait]
pub trait ChatPreflightProbe: Send + Sync {
    async fn check(&self, adapter_cmd: Option<&[String]>) -> Result<ChatPreflightResult>;
}

/// Production preflight probe: resolves `boss-agent-host` via `worker-bin`
/// (never PATH), resolves the configured adapter command (or
/// the bundled `claude-agent-acp`), and resolves + probes installed `claude`.
pub struct RealChatPreflightProbe;

#[async_trait::async_trait]
impl ChatPreflightProbe for RealChatPreflightProbe {
    async fn check(&self, adapter_cmd: Option<&[String]>) -> Result<ChatPreflightResult> {
        run_real_preflight(adapter_cmd).await
    }
}

/// Why a live chat service is about to be replaced. The app observer publishes
/// a Failed topic update only when [`ChatReplacementCause::published_failure`]
/// returns a reason; a deliberate replacement only aborts the forwarder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatReplacementCause {
    /// An operator-confirmed reset or model change. Do not publish Failed.
    OperatorConfirmed,
    /// A deliberate replacement: an operator-confirmed reset or model change,
    /// or an automatic context-size rotation. Do not publish Failed.
    IntentionalReplacement,
    SessionMissing,
    PaneDead {
        observed: String,
    },
    Unhealthy {
        reason: String,
        auth_state: CoordinatorChatAuthState,
    },
    AdoptionFailed {
        error: String,
        auth_state: CoordinatorChatAuthState,
    },
}

impl ChatReplacementCause {
    /// Readable failure published on the chat topic, or `None` when replacement
    /// should stay silent (deliberate replacement).
    pub fn published_failure(&self) -> Option<(String, CoordinatorChatAuthState)> {
        match self {
            Self::OperatorConfirmed | Self::IntentionalReplacement => None,
            Self::SessionMissing => Some((
                "coordinator tmux session is missing".to_owned(),
                CoordinatorChatAuthState::Unknown,
            )),
            Self::PaneDead { observed } => Some((
                format!("coordinator pane is dead (tmux pane_dead={observed})"),
                CoordinatorChatAuthState::Unknown,
            )),
            Self::Unhealthy { reason, auth_state } => Some((reason.clone(), *auth_state)),
            Self::AdoptionFailed { error, auth_state } => {
                Some((format!("could not adopt chat session: {error}"), *auth_state))
            }
        }
    }

    /// Map recreate audit fields onto a structured replacement cause.
    pub fn from_recreate(
        trigger: &str,
        failed_check: &str,
        observed: String,
        auth_state: CoordinatorChatAuthState,
    ) -> Self {
        if trigger == "operator_confirmation" {
            return Self::OperatorConfirmed;
        }
        if trigger == "context_size_rotation" {
            return Self::IntentionalReplacement;
        }
        match failed_check {
            "tmux_session_exists" => Self::SessionMissing,
            "tmux_pane_dead" => Self::PaneDead { observed },
            "chat_adoption" => Self::AdoptionFailed {
                error: observed,
                auth_state,
            },
            _ => Self::Unhealthy {
                reason: observed,
                auth_state,
            },
        }
    }
}

/// Notification before an intentional service replacement.
#[async_trait::async_trait]
pub trait ChatReplacementObserver: Send + Sync {
    async fn replacing(&self, cause: ChatReplacementCause);
}

/// Additional configuration and runtime handles used when the coordinator runs
/// on the chat backend.
#[derive(Clone, bon::Builder)]
pub struct ChatLaunchContext {
    /// Internal selection; the app continues to select Claude by default.
    #[builder(default)]
    pub driver: CoordinatorDriver,
    /// Runtime value of the default-on `codex_coordinator_inline_handoff_write`
    /// kill switch: a Codex session's start brief names the inline write.
    #[builder(default = true)]
    pub codex_inline_handoff_write: bool,
    /// Runtime policy snapshot for a newly provisioned Codex generation only.
    #[builder(default = true)]
    pub codex_routine_access: bool,
    /// Runtime `coordinator_codex_auto_review` snapshot for a newly provisioned Codex generation.
    #[builder(default)]
    pub codex_auto_review: bool,
    /// Isolated fixture paths; production resolves the packaged binaries and operator auth.
    pub codex_runtime: Option<codex_backend::CodexRuntimePaths>,
    /// A separate session identity must not use the interactive credential.
    pub redactor_override: Option<CredentialRedactor>,
    /// Explicit adapter command line (`program` + `args`) from config, or
    /// `None` to resolve the bundled `claude-agent-acp`.
    pub adapter_cmd: Option<Vec<String>>,
    /// Optional explicit host Unix socket path (tests). When `None`, derived
    /// beside `tmux.sock` in a private `0700` directory.
    pub host_socket_path_override: Option<PathBuf>,
    /// Optional explicit generation store root (tests). When `None`, derived
    /// beside `tmux.sock`.
    pub generation_store_root_override: Option<PathBuf>,
    /// Startup archival must finish before retention can remove old journals.
    /// Adoption of an existing generation never acquires this barrier.
    pub history_import_barrier: Option<Arc<tokio::sync::Mutex<()>>>,
    /// Runtime `coordinator_launch_ahead_of_history_import`: while the barrier
    /// is held, create the generation now and run retention once it is free.
    #[builder(default)]
    pub launch_ahead_of_history_import: bool,
    /// Optional preflight probe override (tests).
    pub preflight_override: Option<Arc<dyn ChatPreflightProbe>>,
    /// Currently attached live [`ChatService`], if the engine already owns one.
    pub live_service: Option<ChatService>,
    /// Detach the app forwarder and publish the actual replacement cause.
    pub replacement_observer: Option<Arc<dyn ChatReplacementObserver>>,
    /// Tuning for newly created or adopted [`ChatService`] instances.
    #[builder(default)]
    pub service_tuning: ServiceTuning,
    /// Timeout for host socket connect + ACP session setup RPCs.
    #[builder(default = DEFAULT_SETUP_TIMEOUT)]
    pub setup_timeout: Duration,
    /// Timeout for waiting for [`ChatService`] to catch up and become `Live`.
    #[builder(default = DEFAULT_SERVICE_LIVE_TIMEOUT)]
    pub service_live_timeout: Duration,
    /// Optional override for `_meta.claudeCode.options.settings`. Defaults to
    /// [`inbox::COORDINATOR_INBOUND_SETTINGS`].
    pub inbound_settings_json: Option<String>,
    /// Predicate checking whether an in-memory authorization delivery id is
    /// still pending in this engine, used to withdraw stale queued
    /// authorization prompts on restart recovery.
    pub is_authorization_pending: Option<super::chat_delivery::AuthorizationPendingChecker>,
}

impl Default for ChatLaunchContext {
    fn default() -> Self {
        Self::builder().build()
    }
}

/// Result of inspecting a live [`ChatService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatHealth {
    Healthy,
    Unhealthy {
        reason: String,
        auth_state: CoordinatorChatAuthState,
    },
}

/// Validated metadata extracted from `initialize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitializedAdapterInfo {
    pub agent_name: Option<String>,
    pub agent_version: String,
    pub air_capabilities: Vec<String>,
}

/// Validated metadata extracted from `session/new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EstablishedSessionInfo {
    pub session_id: String,
    pub available_modes: Vec<String>,
}

/// Reject any session directory that resolves under `/private/tmp/claude-<uid>/`
/// (or `/tmp/claude-<uid>/`). Claude Code silently skips project `CLAUDE.md`
/// inside its own temp root, so the chat backend refuses to start there instead
/// of silently relocating.
pub fn reject_claude_temp_session_dir(working_directory: &Path) -> Result<()> {
    let mut candidates = vec![working_directory.to_path_buf()];
    if let Ok(canonical) = fs::canonicalize(working_directory)
        && canonical != working_directory
    {
        candidates.push(canonical);
    }
    for candidate in &candidates {
        if let Some(matched) = claude_temp_root_segment(candidate) {
            bail!(
                "coordinator chat backend refuses session directory {} (resolves under {}): \
                 Claude Code silently skips project CLAUDE.md under /private/tmp/claude-<uid>/; \
                 choose a session directory outside Claude Code's temporary root",
                working_directory.display(),
                matched
            );
        }
    }
    Ok(())
}

fn claude_temp_root_segment(path: &Path) -> Option<String> {
    let components: Vec<&OsStr> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(segment) => Some(segment),
            _ => None,
        })
        .collect();
    let after_tmp =
        if components.len() >= 3 && components[0] == OsStr::new("private") && components[1] == OsStr::new("tmp") {
            Some(components[2])
        } else if components.len() >= 2 && components[0] == OsStr::new("tmp") {
            Some(components[1])
        } else {
            None
        }?;
    let name = after_tmp.to_str()?;
    let suffix = name.strip_prefix("claude-")?;
    if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
        return Some(format!("/private/tmp/{name}/"));
    }
    None
}

/// Derive the private host Unix socket path beside `tmux_socket_path`.
///
/// Production (`.../tmux.sock`) places the socket at `.../chat/host.sock` in a
/// `0700` directory. Isolated fixtures (`.../boss-test-<uuid>.tmux.sock`) get
/// `.../boss-test-<uuid>.chat/host.sock` so sibling fixtures never collide and
/// the socket directory stays `0700` even under `/tmp`.
pub fn chat_host_socket_path(tmux_socket_path: &Path) -> Result<PathBuf> {
    let parent = tmux_socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "cannot derive chat host socket path beside {}",
                tmux_socket_path.display()
            )
        })?;
    let filename = tmux_socket_path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| anyhow!("invalid tmux socket filename: {}", tmux_socket_path.display()))?;
    let dir = if filename == boss_log_files::TMUX_SOCKET_FILENAME {
        parent.join(CHAT_SOCKET_DIR_NAME)
    } else if let Some(prefix) = filename.strip_suffix(".tmux.sock") {
        parent.join(format!("{prefix}.{CHAT_SOCKET_DIR_NAME}"))
    } else {
        let stem = Path::new(filename)
            .file_stem()
            .and_then(OsStr::to_str)
            .unwrap_or("boss");
        parent.join(format!("{stem}.{CHAT_SOCKET_DIR_NAME}"))
    };
    let socket = dir.join(CHAT_SOCKET_FILENAME);
    validate_unix_socket_length(&socket)?;
    Ok(socket)
}

/// Derive the generation store root beside `tmux_socket_path`.
pub fn chat_generation_store_root(tmux_socket_path: &Path) -> Result<PathBuf> {
    let parent = tmux_socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "cannot derive chat generation store root beside {}",
                tmux_socket_path.display()
            )
        })?;
    let filename = tmux_socket_path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| anyhow!("invalid tmux socket filename: {}", tmux_socket_path.display()))?;
    if filename == boss_log_files::TMUX_SOCKET_FILENAME {
        Ok(parent.join(CHAT_STORE_DIR_NAME))
    } else if let Some(prefix) = filename.strip_suffix(".tmux.sock") {
        Ok(parent.join(format!("{prefix}.{CHAT_STORE_DIR_NAME}")))
    } else {
        let stem = Path::new(filename)
            .file_stem()
            .and_then(OsStr::to_str)
            .unwrap_or("boss");
        Ok(parent.join(format!("{stem}.{CHAT_STORE_DIR_NAME}")))
    }
}

pub fn resolve_host_socket_path(tmux: &Tmux, chat_ctx: Option<&ChatLaunchContext>) -> Result<PathBuf> {
    if let Some(path) = chat_ctx.and_then(|ctx| ctx.host_socket_path_override.as_ref()) {
        validate_unix_socket_length(path)?;
        return Ok(path.clone());
    }
    let tmux_socket = tmux
        .socket_path()
        .ok_or_else(|| anyhow!("chat backend requires a socket-addressed tmux server"))?;
    chat_host_socket_path(tmux_socket)
}

pub fn resolve_generation_store_root(tmux: &Tmux, chat_ctx: Option<&ChatLaunchContext>) -> Result<PathBuf> {
    if let Some(path) = chat_ctx.and_then(|ctx| ctx.generation_store_root_override.as_ref()) {
        return Ok(path.clone());
    }
    let tmux_socket = tmux
        .socket_path()
        .ok_or_else(|| anyhow!("chat backend requires a socket-addressed tmux server"))?;
    chat_generation_store_root(tmux_socket)
}

fn validate_unix_socket_length(path: &Path) -> Result<()> {
    let bytes = path.as_os_str().as_encoded_bytes().len();
    if bytes > MAX_UNIX_SOCKET_PATH_BYTES {
        bail!(
            "agent-host socket path {} is {bytes} bytes, exceeding the {MAX_UNIX_SOCKET_PATH_BYTES}-byte Unix domain socket limit",
            path.display()
        );
    }
    Ok(())
}

/// Ensure the socket's parent directory exists, is owned by the engine user,
/// and has private `0700` permissions (as required by `HostConnection`).
pub fn ensure_private_socket_dir(socket_path: &Path) -> Result<()> {
    let dir = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| anyhow!("host socket path {} has no parent directory", socket_path.display()))?;
    if !dir.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(dir)
            .with_context(|| format!("creating private agent-host socket directory {}", dir.display()))?;
    }
    if let Some(problem) = boss_engine_utils::host::private_directory_problem(dir)
        .with_context(|| format!("checking agent-host socket directory {}", dir.display()))?
    {
        // Tighten permissions if we own the directory and it only had broader bits;
        // re-check so symlinks or foreign ownership still fail loudly.
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        if let Some(still_problem) = boss_engine_utils::host::private_directory_problem(dir)
            .with_context(|| format!("re-checking agent-host socket directory {}", dir.display()))?
        {
            bail!(
                "agent-host socket directory must be private and owned by the engine user, but {still_problem} (initial: {problem})"
            );
        }
    }
    Ok(())
}

/// Path to the private session-start brief written for this coordinator.
pub fn private_initial_prompt_path(working_directory: &Path) -> PathBuf {
    working_directory
        .with_extension("coordinator-input")
        .join(CHAT_INITIAL_PROMPT_FILENAME)
}

/// Write the private initial prompt into `input_dir/initial-prompt.txt` with
/// mode `0600` inside a `0700` directory, atomically via rename.
pub fn write_private_initial_prompt(working_directory: &Path, content: &str) -> Result<PathBuf> {
    let input_dir = working_directory.with_extension("coordinator-input");
    if !input_dir.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(&input_dir)
            .with_context(|| format!("creating private coordinator input home {}", input_dir.display()))?;
    }
    let _ = fs::set_permissions(&input_dir, fs::Permissions::from_mode(0o700));
    let dest = input_dir.join(CHAT_INITIAL_PROMPT_FILENAME);
    let tmp = input_dir.join(format!(".{CHAT_INITIAL_PROMPT_FILENAME}.tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("creating temporary coordinator brief {}", tmp.display()))?;
    file.write_all(content.as_bytes())
        .with_context(|| format!("writing coordinator brief {}", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("syncing coordinator brief {}", tmp.display()))?;
    fs::rename(&tmp, &dest).with_context(|| format!("moving coordinator brief into place at {}", dest.display()))?;
    Ok(dest)
}

/// Run chat backend preflight using the override probe when supplied, else
/// [`RealChatPreflightProbe`].
pub async fn run_preflight(chat_ctx: Option<&ChatLaunchContext>) -> Result<ChatPreflightResult> {
    let adapter_cmd = chat_ctx.and_then(|ctx| ctx.adapter_cmd.as_deref());
    match chat_ctx.and_then(|ctx| ctx.preflight_override.as_ref()) {
        Some(probe) => probe.check(adapter_cmd).await,
        None => RealChatPreflightProbe.check(adapter_cmd).await,
    }
}

/// A preflight configuration failure that cannot recover merely by waiting.
#[derive(Debug)]
pub struct PreflightConfigurationError(pub String);

impl std::fmt::Display for PreflightConfigurationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "chat backend preflight failed: {}", self.0)
    }
}

impl std::error::Error for PreflightConfigurationError {}

async fn run_real_preflight(adapter_cmd: Option<&[String]>) -> Result<ChatPreflightResult> {
    let agent_host_bin = boss_engine_worker_bin::resolve_boss_agent_host_from_process().ok_or_else(|| {
        anyhow!(PreflightConfigurationError(format!(
            "bundled boss-agent-host binary not found \
             (set {} or launch from a build that bundles //tools/boss/agent-host:boss-agent-host)",
            boss_engine_worker_bin::BOSS_AGENT_HOST_BIN_ENV
        )))
    })?;
    ensure_executable(&agent_host_bin, "boss-agent-host")?;

    let (adapter_program, adapter_args) = resolve_adapter_command(
        adapter_cmd,
        boss_engine_worker_bin::resolve_claude_agent_acp_from_process,
    )?;
    ensure_executable(&adapter_program, "ACP adapter")?;

    let claude_bin = resolve_claude_executable()?;
    ensure_executable(&claude_bin, "claude")?;
    let claude_version = verify_claude_version(&claude_bin).await?;

    Ok(ChatPreflightResult {
        agent_host_bin,
        adapter_program,
        adapter_args,
        claude_bin,
        claude_version,
    })
}

fn resolve_adapter_command(
    adapter_cmd: Option<&[String]>,
    resolve_bundled: impl FnOnce() -> Option<PathBuf>,
) -> Result<(PathBuf, Vec<String>)> {
    match adapter_cmd {
        Some(argv) => {
            let Some((program, args)) = argv.split_first() else {
                return Err(PreflightConfigurationError(format!("{COORDINATOR_ACP_ADAPTER_CMD_ENV} is empty")).into());
            };
            let resolved = resolve_executable_path(program).ok_or_else(|| {
                anyhow!(PreflightConfigurationError(format!(
                    "configured ACP adapter {program:?} \
                     (from {COORDINATOR_ACP_ADAPTER_CMD_ENV}) is not an executable file"
                )))
            })?;
            Ok((resolved, args.to_vec()))
        }
        None => {
            let resolved = resolve_bundled().ok_or_else(|| {
                anyhow!(PreflightConfigurationError(format!(
                    "bundled ACP adapter `{DEFAULT_ADAPTER_PROGRAM}` was not found; \
                     reinstall Boss or set {COORDINATOR_ACP_ADAPTER_CMD_ENV} to an adapter command (>= 0.110.0)"
                )))
            })?;
            ensure_executable(&resolved, "bundled ACP adapter")?;
            Ok((resolved, Vec::new()))
        }
    }
}

fn resolve_claude_executable() -> Result<PathBuf> {
    if let Some(explicit) = std::env::var_os("CLAUDE_CODE_EXECUTABLE").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(&explicit);
        if is_executable_file(&path) {
            return Ok(path);
        }
        return Err(PreflightConfigurationError(format!(
            "CLAUDE_CODE_EXECUTABLE={} is not an executable file",
            path.display()
        ))
        .into());
    }
    resolve_executable_path("claude").ok_or_else(|| {
        anyhow!(PreflightConfigurationError(
            "`claude` executable was not found on PATH".into()
        ))
    })
}

fn resolve_executable_path(program: &str) -> Option<PathBuf> {
    let candidate = PathBuf::from(program);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return is_executable_file(&candidate).then_some(candidate);
    }
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let joined = dir.join(program);
        if is_executable_file(&joined) {
            return Some(joined);
        }
    }
    None
}

pub(super) fn ensure_executable(path: &Path, label: &str) -> Result<()> {
    if !is_executable_file(path) {
        return Err(PreflightConfigurationError(format!(
            "{label} at {} does not exist or is not executable",
            path.display()
        ))
        .into());
    }
    Ok(())
}

async fn verify_claude_version(claude_bin: &Path) -> Result<Option<String>> {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(claude_bin).arg("--version").output(),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "chat backend preflight failed: `{} --version` timed out",
            claude_bin.display()
        )
    })?
    .with_context(|| format!("chat backend preflight failed: executing `{}`", claude_bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "chat backend preflight failed: `{} --version` exited with {}: {}",
            claude_bin.display(),
            output.status,
            stderr.trim()
        );
    }
    Ok(super::parse_claude_version(&String::from_utf8_lossy(&output.stdout)))
}

/// Build the shell command executed inside the coordinator's tmux pane.
///
/// Runs `boss-agent-host` with `exec` so the pane PID *is* the agent host
/// (matching the peer PID verification in [`HostEndpoint`]). Unsets
/// `ANTHROPIC_API_KEY` so Claude authenticates via the user's Claude plan login
/// (matching the terminal backend), exports `CLAUDE_CODE_EXECUTABLE`, and
/// prepends `BOSS_BIN_DIR` plus the adapter and `claude` parent directories to
/// `PATH` so `#!/usr/bin/env node` shims resolve reliably inside tmux.
pub fn build_agent_host_launch_command(
    preflight: &ChatPreflightResult,
    host_socket_path: &Path,
    wire_journal_path: &Path,
) -> String {
    let mut path_prefixes: Vec<String> = Vec::new();
    for dir in [preflight.adapter_program.parent(), preflight.claude_bin.parent()]
        .into_iter()
        .flatten()
    {
        let rendered = dir.display().to_string();
        if !rendered.is_empty() && !path_prefixes.contains(&rendered) {
            path_prefixes.push(rendered);
        }
    }
    let extra_path_clause = if path_prefixes.is_empty() {
        String::new()
    } else {
        let quoted = path_prefixes
            .iter()
            .map(|dir| boss_ssh_transport::shell_quote(dir))
            .collect::<Vec<_>>()
            .join(":");
        format!("PATH={quoted}:\"$PATH\"; export PATH; ")
    };

    let mut argv = vec![
        preflight.agent_host_bin.display().to_string(),
        "--socket".to_owned(),
        host_socket_path.display().to_string(),
        "--journal".to_owned(),
        wire_journal_path.display().to_string(),
        "--".to_owned(),
        preflight.adapter_program.display().to_string(),
    ];
    argv.extend(preflight.adapter_args.iter().cloned());
    let quoted_argv = argv
        .iter()
        .map(|arg| boss_ssh_transport::shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");

    format!(
        "{}{extra_path_clause}unset ANTHROPIC_API_KEY CLAUDECODE CLAUDE_CODE_ENTRYPOINT; \
         export CLAUDE_CODE_EXECUTABLE={}; exec {quoted_argv}",
        crate::runner::pane_spawn::path_prepend_clause("BOSS_BIN_DIR"),
        boss_ssh_transport::shell_quote(&preflight.claude_bin.display().to_string()),
    )
}

/// Bound on probing `claude-agent-acp --version` for upgrade detection.
const ADAPTER_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Parse a `major.minor.patch` semver tuple (accepting an optional leading `v`
/// and optional `-prerelease` / `+build` suffix).
pub fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let trimmed = version.trim().strip_prefix('v').unwrap_or(version.trim());
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Parse an ACP adapter version using Boss's `-boss.<N>` patch ordering:
/// `0.110.0 < 0.110.0-boss.1 < 0.110.0-boss.2 < 0.111.0`.
///
/// Fails closed (`None`) on unknown suffixes (such as `-rc.1` or `+build`),
/// malformed numeric components, or `-boss.0`.
pub fn parse_adapter_version_key(version: &str) -> Option<(u64, u64, u64, u64)> {
    let trimmed = version.trim();
    let normalized = trimmed.strip_prefix('v').unwrap_or(trimmed);
    if normalized.is_empty() || normalized.contains('+') {
        return None;
    }
    let (core, boss_patch) = match normalized.split_once('-') {
        None => (normalized, 0u64),
        Some((core, suffix)) => {
            let patch_str = suffix.strip_prefix("boss.")?;
            if patch_str.is_empty() || !patch_str.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let patch = patch_str.parse::<u64>().ok()?;
            if patch == 0 {
                return None;
            }
            (core, patch)
        }
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, boss_patch))
}

/// Parse `claude-agent-acp --version` stdout, returning the first token that
/// matches Boss's adapter version grammar (stripping any leading `v`).
pub fn parse_adapter_version(stdout: &str) -> Option<String> {
    let line = stdout.lines().find(|line| !line.trim().is_empty())?.trim();
    for token in line.split_whitespace() {
        let normalized = token.strip_prefix('v').unwrap_or(token);
        if parse_adapter_version_key(normalized).is_some() {
            return Some(normalized.to_owned());
        }
    }
    None
}

/// Probe the configured (or bundled) `claude-agent-acp` binary for its
/// version via `--version`. Best-effort and silent on any failure.
pub async fn probe_installed_adapter_version(adapter_cmd: Option<&[String]>) -> Option<String> {
    let (program, args) = resolve_adapter_command(
        adapter_cmd,
        boss_engine_worker_bin::resolve_claude_agent_acp_from_process,
    )
    .ok()?;
    let output = tokio::time::timeout(
        ADAPTER_VERSION_PROBE_TIMEOUT,
        tokio::process::Command::new(&program)
            .args(&args)
            .arg("--version")
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_adapter_version(&String::from_utf8_lossy(&output.stdout))
}

/// Returns the installed adapter version only when it is strictly newer than
/// `running` under Boss's `-boss.<N>` patch ordering. Fails closed (`None`) on
/// missing versions, equal versions, downgrades, or unknown suffixes.
pub fn coordinator_adapter_update_available(running: Option<&str>, installed: Option<&str>) -> Option<String> {
    let running_key = parse_adapter_version_key(running?)?;
    let installed_raw = installed?.trim();
    let installed_normalized = installed_raw.strip_prefix('v').unwrap_or(installed_raw);
    let installed_key = parse_adapter_version_key(installed_normalized)?;
    (installed_key > running_key).then(|| installed_normalized.to_owned())
}

/// Build the `initialize` JSON-RPC request (`id: 1`): protocol v1, no `fs`, no
/// `terminal`, JetBrains Air v1 extension requesting `backgroundSubagents` and
/// `asyncTasks`, plus `nativeSubagentSessions` for attributed child lifecycle events.
pub fn build_initialize_request(id: i64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": {
                    "readTextFile": false,
                    "writeTextFile": false,
                },
                "terminal": false,
                "_meta": {
                    "jetbrains": {
                        "air": {
                            "version": 1,
                            "capabilities": REQUIRED_AIR_CAPABILITIES,
                        }
                    }
                }
            },
            "clientInfo": {
                "name": "boss-engine",
                "version": crate::build_info::version(),
            }
        }
    })
}

/// Validate the `initialize` response: protocol version 1, adapter version
/// `>= 0.110.0`, and the required Air extension capabilities advertised.
pub fn validate_initialize_result(result: &Value) -> Result<InitializedAdapterInfo> {
    let protocol_version = result
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("ACP initialize response missing protocolVersion"))?;
    if protocol_version != 1 {
        bail!("unsupported ACP protocolVersion {protocol_version} (expected 1)");
    }

    let agent_name = result
        .pointer("/agentInfo/name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let agent_version = result
        .pointer("/agentInfo/version")
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "ACP initialize response missing agentInfo.version (minimum required: {}.{}.{})",
                MIN_ADAPTER_VERSION.0,
                MIN_ADAPTER_VERSION.1,
                MIN_ADAPTER_VERSION.2
            )
        })?
        .to_owned();
    let parsed_version = parse_semver(&agent_version).ok_or_else(|| {
        anyhow!(
            "ACP adapter version {agent_version:?} is not valid semver (minimum required: {}.{}.{})",
            MIN_ADAPTER_VERSION.0,
            MIN_ADAPTER_VERSION.1,
            MIN_ADAPTER_VERSION.2
        )
    })?;
    if parsed_version < MIN_ADAPTER_VERSION {
        bail!(
            "ACP adapter version {agent_version} is below the minimum supported version {}.{}.{}",
            MIN_ADAPTER_VERSION.0,
            MIN_ADAPTER_VERSION.1,
            MIN_ADAPTER_VERSION.2
        );
    }

    let air = result.pointer("/_meta/jetbrains/air").ok_or_else(|| {
        anyhow!(
            "ACP adapter does not advertise _meta.jetbrains.air extension capabilities \
             (required: {})",
            REQUIRED_AIR_CAPABILITIES.join(", ")
        )
    })?;
    if let Some(air_version) = air.get("version").and_then(Value::as_u64)
        && air_version < 1
    {
        bail!("ACP adapter advertised unsupported _meta.jetbrains.air version {air_version}");
    }
    let advertised: Vec<String> = air
        .get("capabilities")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow!(
                "ACP adapter _meta.jetbrains.air.capabilities is missing or not an array \
                 (required: {})",
                REQUIRED_AIR_CAPABILITIES.join(", ")
            )
        })?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let missing: Vec<&str> = REQUIRED_AIR_CAPABILITIES
        .iter()
        .copied()
        .filter(|required| !advertised.iter().any(|cap| cap == required))
        .collect();
    if !missing.is_empty() {
        bail!(
            "ACP adapter is missing required extension capabilities: {} (advertised: {})",
            missing.join(", "),
            advertised.join(", ")
        );
    }

    Ok(InitializedAdapterInfo {
        agent_name,
        agent_version,
        air_capabilities: advertised,
    })
}

/// Build the `session/new` JSON-RPC request (`id: 2`).
pub fn build_session_new_request(
    id: i64,
    working_directory: &Path,
    inbound_settings_json: Option<&str>,
) -> Result<Value> {
    let settings_raw = inbound_settings_json.unwrap_or(inbox::COORDINATOR_INBOUND_SETTINGS);
    let settings_value: Value = serde_json::from_str(settings_raw)
        .with_context(|| format!("invalid coordinator inline settings JSON: {settings_raw}"))?;
    if !settings_value.is_object() {
        bail!("coordinator inline settings must be a JSON object");
    }
    Ok(json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/new",
        "params": {
            "cwd": working_directory.display().to_string(),
            "mcpServers": [],
            "_meta": {
                "claudeCode": {
                    "options": {
                        "settingSources": if settings_value.get("crossSessionInbound").and_then(Value::as_str) == Some("refuse") {
                            vec!["project", "local"]
                        } else { vec!["user", "project", "local"] },
                        "allowDangerouslySkipPermissions": false,
                        "settings": settings_value,
                    }
                }
            }
        }
    }))
}

/// Validate the `session/new` response: extracts `sessionId` and verifies that
/// `allowDangerouslySkipPermissions: false` prevented `bypassPermissions` from
/// being offered.
pub fn validate_session_new_result(result: &Value) -> Result<EstablishedSessionInfo> {
    let session_id = result
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| anyhow!("ACP session/new response missing sessionId"))?
        .to_owned();
    let available_modes: Vec<String> = result
        .pointer("/modes/availableModes")
        .and_then(Value::as_array)
        .map(|modes| {
            modes
                .iter()
                .filter_map(|mode| mode.get("id").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if available_modes.iter().any(|mode| mode == "bypassPermissions") {
        bail!("ACP adapter offered mode `bypassPermissions` despite allowDangerouslySkipPermissions=false");
    }
    Ok(EstablishedSessionInfo {
        session_id,
        available_modes,
    })
}

/// Build `session/set_config_option` (`configId: "model"`) per spike S3.
pub fn build_set_model_request(id: i64, session_id: &str, model: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_config_option",
        "params": {
            "sessionId": session_id,
            "configId": "model",
            "value": model,
        }
    })
}

/// Build `session/set_mode` (`modeId: "auto"`).
pub fn build_set_mode_request(id: i64, session_id: &str, mode_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_mode",
        "params": {
            "sessionId": session_id,
            "modeId": mode_id,
        }
    })
}

/// Connect to a newly-launched `boss-agent-host` and run the four ACP setup
/// requests (`initialize`, `session/new`, `session/set_config_option`,
/// `session/set_mode`). Every line is journalled by the host so the
/// [`ChatService`] started immediately after replays the established session.
pub async fn initialize_acp_session(
    endpoint: &HostEndpoint,
    working_directory: &Path,
    model: &str,
    inbound_settings_json: Option<&str>,
    timeout: Duration,
) -> Result<(InitializedAdapterInfo, EstablishedSessionInfo)> {
    let deadline = Instant::now() + timeout;
    let mut connection = connect_for_setup(endpoint, deadline).await?;
    drain_until_takeover(&mut connection, deadline).await?;

    let mut unauthenticated = false;

    let init_req = build_initialize_request(1);
    let init_res = send_setup_rpc(&mut connection, 1, &init_req, deadline, &mut unauthenticated)
        .await
        .context("ACP initialize")?;
    let adapter_info = validate_initialize_result(&init_res)?;

    let new_req = build_session_new_request(2, working_directory, inbound_settings_json)?;
    let new_res = send_setup_rpc(&mut connection, 2, &new_req, deadline, &mut unauthenticated)
        .await
        .context("ACP session/new")?;
    if unauthenticated {
        return Err(anyhow::Error::new(LoginRequired(
            "adapter reported unauthenticated status during session startup".to_owned(),
        )));
    }
    let session_info = validate_session_new_result(&new_res)?;

    let model_req = build_set_model_request(3, &session_info.session_id, model);
    send_setup_rpc(&mut connection, 3, &model_req, deadline, &mut unauthenticated)
        .await
        .with_context(|| format!("ACP session/set_config_option(model={model})"))?;

    // Unattended calls are allowed by their restrictive hook. Anything that
    // still needs permission must reach the engine's immediate denial.
    let mode = if new_req
        .pointer("/params/_meta/claudeCode/options/settings/crossSessionInbound")
        .and_then(Value::as_str)
        == Some("refuse")
    {
        "default"
    } else {
        "auto"
    };
    let mode_req = build_set_mode_request(4, &session_info.session_id, mode);
    send_setup_rpc(&mut connection, 4, &mode_req, deadline, &mut unauthenticated)
        .await
        .with_context(|| format!("ACP session/set_mode({mode})"))?;

    if let Some(effort) = new_req
        .pointer("/params/_meta/claudeCode/options/settings/effortLevel")
        .and_then(Value::as_str)
    {
        let advertised = new_res.get("configOptions").and_then(Value::as_array).map(|opts| {
            opts.iter()
                .any(|opt| opt.get("id").and_then(Value::as_str) == Some("effort"))
        });
        if advertised == Some(false) {
            tracing::warn!(
                effort,
                "ACP session/new did not advertise config option `effort`; skipping session/set_config_option"
            );
        } else {
            let mut effort_req = build_set_model_request(5, &session_info.session_id, effort);
            effort_req["params"]["configId"] = json!("effort");
            if let Err(error) = send_setup_rpc(&mut connection, 5, &effort_req, deadline, &mut unauthenticated).await {
                if error
                    .downcast_ref::<SetupRpcError>()
                    .is_some_and(|rpc| matches!(rpc.code, Some(-32601) | Some(-32602)))
                {
                    tracing::warn!(
                        effort,
                        ?error,
                        "ACP adapter rejected config option `effort`; continuing with settings effortLevel"
                    );
                } else {
                    return Err(error).context("ACP session/set_config_option(effort)");
                }
            }
        }
    }

    if unauthenticated {
        return Err(anyhow::Error::new(LoginRequired(
            "adapter reported unauthenticated status during session startup".to_owned(),
        )));
    }
    Ok((adapter_info, session_info))
}

pub(super) async fn connect_for_setup(endpoint: &HostEndpoint, deadline: Instant) -> Result<HostConnection> {
    loop {
        match HostConnection::connect(endpoint, 1, None).await {
            Ok(conn) => return Ok(conn),
            Err(ConnectError::Refused(reason)) => {
                bail!("refused agent-host socket during startup: {reason}");
            }
            Err(ConnectError::Io(error)) => {
                let now = Instant::now();
                if now >= deadline {
                    bail!(
                        "timed out waiting for boss-agent-host socket {}: {error}",
                        endpoint.socket_path.display()
                    );
                }
                let sleep_for = Duration::from_millis(50).min(deadline.saturating_duration_since(now));
                tokio::time::sleep(sleep_for).await;
            }
        }
    }
}

pub(super) async fn drain_until_takeover(connection: &mut HostConnection, deadline: Instant) -> Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out waiting for boss-agent-host takeover boundary during session setup");
        }
        let frames = tokio::time::timeout(remaining, connection.read_frames())
            .await
            .map_err(|_| anyhow!("timed out waiting for boss-agent-host takeover boundary during session setup"))?
            .context("reading agent-host takeover boundary")?;
        if frames.iter().any(|frame| matches!(frame, HostFrame::TakeoverBoundary)) {
            return Ok(());
        }
    }
}

pub(super) async fn send_setup_rpc(
    connection: &mut HostConnection,
    expected_id: i64,
    request: &Value,
    deadline: Instant,
    unauthenticated: &mut bool,
) -> Result<Value> {
    let line = serde_json::to_string(request).context("serializing ACP setup request")?;
    connection
        .write_line(&line)
        .await
        .context("writing ACP setup request to agent-host")?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out waiting for ACP response to request id {expected_id}");
        }
        let frames = tokio::time::timeout(remaining, connection.read_frames())
            .await
            .map_err(|_| anyhow!("timed out waiting for ACP response to request id {expected_id}"))?
            .context("reading ACP setup response from agent-host")?;
        for frame in frames {
            let HostFrame::Record(record) = frame else {
                continue;
            };
            if record.dir != Direction::FromAgent {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&record.line) else {
                continue;
            };
            // Setup has no permission UI. Deny callbacks here too, before the
            // long-lived service takes over the connection.
            if value.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                if let Some(id) = value.get("id") {
                    connection
                        .write_line(
                            &json!({"jsonrpc": "2.0", "id": id,
                        "result": {"outcome": {"outcome": "cancelled"}}})
                            .to_string(),
                        )
                        .await?;
                }
                continue;
            }
            if matches!(
                value.get("method").and_then(Value::as_str),
                Some("auth/status_update" | "_auth/status_update")
            ) && value
                .pointer("/params/state")
                .and_then(Value::as_str)
                .or_else(|| boss_engine_coordinator_chat::reducer::codex_auth_state(&value["params"]))
                == Some("unauthenticated")
            {
                *unauthenticated = true;
            }
            if value.get("id").and_then(Value::as_i64) != Some(expected_id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                return Err(format_rpc_error(error));
            }
            if let Some(result) = value.get("result") {
                return Ok(result.clone());
            }
            bail!("ACP response for request id {expected_id} contained neither result nor error");
        }
    }
}

/// Typed authentication failure retained through anyhow context chains.
#[derive(Debug)]
pub struct LoginRequired(pub String);

impl std::fmt::Display for LoginRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Claude login required: {}", self.0)
    }
}
impl std::error::Error for LoginRequired {}

pub fn failure_auth_state(error: &anyhow::Error) -> CoordinatorChatAuthState {
    if error.downcast_ref::<LoginRequired>().is_some()
        || error.downcast_ref::<codex_backend::CodexLoginRequired>().is_some()
    {
        CoordinatorChatAuthState::Unauthenticated
    } else {
        CoordinatorChatAuthState::Unknown
    }
}

#[derive(Debug)]
struct SetupRpcError {
    code: Option<i64>,
    message: String,
}

impl std::fmt::Display for SetupRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(code) => write!(f, "JSON-RPC error {code}: {}", self.message),
            None => write!(f, "JSON-RPC error: {}", self.message),
        }
    }
}

impl std::error::Error for SetupRpcError {}

fn format_rpc_error(error: &Value) -> anyhow::Error {
    let code = error.get("code").and_then(Value::as_i64);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown JSON-RPC error");
    if boss_engine_coordinator_chat::is_login_required_error(code, message) {
        return anyhow::Error::new(LoginRequired(message.to_owned()));
    }
    anyhow::Error::new(SetupRpcError {
        code,
        message: message.to_owned(),
    })
}

/// Start [`ChatService`] for a generation and wait until it catches up and
/// reaches [`ConnectionStatus::Live`]. Shuts the service down on error so no
/// orphan reconnect task lingers.
pub async fn start_and_wait_for_service(
    generation: Generation,
    endpoint: HostEndpoint,
    redactor: CredentialRedactor,
    tuning: ServiceTuning,
    live_timeout: Duration,
) -> Result<ChatService> {
    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint,
        redactor,
        tuning,
    })
    .await
    .context("starting coordinator chat service")?;

    let mut status_rx = service.status();
    let deadline = Instant::now() + live_timeout;
    loop {
        let current = status_rx.borrow_and_update().clone();
        match current {
            ConnectionStatus::Live => return Ok(service),
            ConnectionStatus::Stopped { reason } => {
                service.shutdown().await;
                bail!("coordinator chat service stopped while connecting: {reason}");
            }
            ConnectionStatus::Connecting | ConnectionStatus::CatchingUp | ConnectionStatus::Reconnecting { .. } => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let last_status = status_rx.borrow().clone();
            service.shutdown().await;
            match last_status {
                ConnectionStatus::Reconnecting { reason } => {
                    bail!("coordinator chat service could not reach agent-host: {reason}");
                }
                ConnectionStatus::Stopped { reason } => {
                    bail!("coordinator chat service stopped while connecting: {reason}");
                }
                other => {
                    bail!("timed out waiting for coordinator chat service to reach Live (status: {other:?})");
                }
            }
        }
        match tokio::time::timeout(remaining, status_rx.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                let last_status = status_rx.borrow().clone();
                service.shutdown().await;
                bail!("coordinator chat service status channel closed while connecting ({last_status:?})");
            }
            Err(_) => {}
        }
    }
}

/// Build the credential redactor for the `main` coordinator generation from
/// `WorkDb`.
pub fn redactor_for_work_db(work_db: &WorkDb) -> Result<CredentialRedactor> {
    redactor_for_instance(work_db, crate::work::MAIN_COORDINATOR_INSTANCE_ID)
}

/// Build the credential redactor for `instance_id` from `WorkDb`.
pub fn redactor_for_instance(work_db: &WorkDb, instance_id: &str) -> Result<CredentialRedactor> {
    let auth = work_db.coordinator_handoff_authorization_for_instance(instance_id)?;
    Ok(match auth.filter(|s| !s.is_empty()) {
        Some(secret) => CredentialRedactor::new(secret),
        None => CredentialRedactor::none(),
    })
}

/// Queue the session-start brief from the private input home via
/// [`ChatService::queue_engine_prompt`].
pub async fn queue_private_brief(service: &ChatService, working_directory: &Path) -> Result<()> {
    let brief_path = private_initial_prompt_path(working_directory);
    let brief = fs::read_to_string(&brief_path)
        .with_context(|| format!("reading private coordinator brief at {}", brief_path.display()))?;
    if brief.trim().is_empty() {
        bail!("private coordinator brief at {} is empty", brief_path.display());
    }
    service
        .queue_engine_prompt(brief)
        .await
        .context("queueing session-start brief on chat backend")?;
    Ok(())
}

/// Inspect a live [`ChatService`] for fatal conditions: a stopped service, a
/// `Failed` connection phase (including spike S16 dead-Claude `-32603` /
/// `-32002` errors under a live adapter), `Unauthenticated` auth state, or a
/// live connection with no established ACP session.
pub async fn inspect_chat_health(service: &ChatService) -> ChatHealth {
    let status = service.status().borrow().clone();
    if let ConnectionStatus::Stopped { reason } = status {
        return ChatHealth::Unhealthy {
            reason,
            auth_state: CoordinatorChatAuthState::Unknown,
        };
    }
    let outcome = match tokio::time::timeout(Duration::from_secs(5), service.fetch(u64::MAX)).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => {
            return ChatHealth::Unhealthy {
                reason: error.to_string(),
                auth_state: CoordinatorChatAuthState::Unknown,
            };
        }
        Err(_) => {
            return ChatHealth::Unhealthy {
                reason: "coordinator chat service did not answer health probe in time".to_owned(),
                auth_state: CoordinatorChatAuthState::Unknown,
            };
        }
    };
    let auth_state = outcome.state.auth_state;
    if let CoordinatorChatConnectionPhase::Failed { reason } = outcome.state.phase {
        return ChatHealth::Unhealthy { reason, auth_state };
    }
    if auth_state == CoordinatorChatAuthState::Unauthenticated {
        return ChatHealth::Unhealthy {
            reason: if codex_backend::is_codex_agent(outcome.state.agent_name.as_deref()) {
                "Codex login required"
            } else {
                "Claude login required"
            }
            .to_owned(),
            auth_state,
        };
    }
    if outcome.state.session_id.is_none() && matches!(status, ConnectionStatus::Live) {
        return ChatHealth::Unhealthy {
            reason: "chat backend has no established ACP session".to_owned(),
            auth_state: CoordinatorChatAuthState::Unknown,
        };
    }
    ChatHealth::Healthy
}

/// Adopt an already-running chat-backed coordinator after an engine restart:
/// reconnect [`ChatService`] to the live `boss-agent-host` socket with peer
/// verification, replay from the generation directory, confirm the session is
/// healthy, and queue the private brief if the generation's intent log has none
/// yet.
pub async fn adopt_chat_session(
    work_db: &WorkDb,
    tmux: &Tmux,
    record: &CoordinatorTmuxRecord,
    working_directory: &Path,
    chat_ctx: Option<&ChatLaunchContext>,
) -> Result<ChatService> {
    adopt_chat_session_for_instance(
        work_db,
        tmux,
        crate::work::MAIN_COORDINATOR_INSTANCE_ID,
        record,
        working_directory,
        chat_ctx,
    )
    .await
}

pub async fn adopt_chat_session_for_instance(
    work_db: &WorkDb,
    tmux: &Tmux,
    instance_id: &str,
    record: &CoordinatorTmuxRecord,
    working_directory: &Path,
    chat_ctx: Option<&ChatLaunchContext>,
) -> Result<ChatService> {
    let generation_id = record
        .chat_generation_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("chat coordinator record is missing chat_generation_id"))?;
    let store_root = resolve_generation_store_root(tmux, chat_ctx)?;
    let generation = GenerationStore::new(store_root)
        .open(generation_id)
        .with_context(|| format!("opening chat generation {generation_id:?}"))?;
    if !generation.dir().join("setup-complete").is_file() {
        bail!("chat generation setup was interrupted before model and mode were acknowledged");
    }
    let intent_empty = read_intent_file_if_exists(&generation.intent_path())
        .with_context(|| format!("reading intent log for chat generation {generation_id:?}"))?
        .is_empty();

    let socket_path = resolve_host_socket_path(tmux, chat_ctx)?;
    let peer_pid = super::pane_pid(tmux, record)
        .await
        .context("reading pane PID for chat coordinator adoption")?;
    let redactor = match chat_ctx.and_then(|ctx| ctx.redactor_override.clone()) {
        Some(redactor) => redactor,
        None => redactor_for_instance(work_db, instance_id)?,
    };
    let mut tuning = chat_ctx.map(|ctx| ctx.service_tuning.clone()).unwrap_or_default();
    if tuning.stale_prompt_filter.is_none() {
        let is_auth_pending = chat_ctx.and_then(|ctx| ctx.is_authorization_pending.clone());
        tuning.stale_prompt_filter = Some(super::chat_delivery::stale_prompt_filter(
            record.spawn_token.clone(),
            is_auth_pending,
        ));
    }
    let live_timeout = chat_ctx
        .map(|ctx| ctx.service_live_timeout)
        .unwrap_or(DEFAULT_SERVICE_LIVE_TIMEOUT);

    let service = start_and_wait_for_service(
        generation,
        HostEndpoint { socket_path, peer_pid },
        redactor,
        tuning,
        live_timeout,
    )
    .await?;

    let state = service.fetch(u64::MAX).await?.state;
    if codex_backend::is_codex_agent(state.agent_name.as_deref()) != (record.driver == CoordinatorDriver::Codex) {
        service.shutdown().await;
        bail!("coordinator driver metadata disagrees with the journalled adapter identity");
    }

    if let ChatHealth::Unhealthy { reason, .. } = inspect_chat_health(&service).await {
        service.shutdown().await;
        bail!("adopted chat session is unhealthy: {reason}");
    }

    if intent_empty {
        let brief_path = private_initial_prompt_path(working_directory);
        if brief_path.is_file() {
            tracing::info!(
                generation = service.generation_id(),
                brief = %brief_path.display(),
                "adopted chat coordinator has no brief in its intent log; queueing from private input home"
            );
            if let Err(error) = queue_private_brief(&service, working_directory).await {
                service.shutdown().await;
                return Err(error);
            }
        }
    }

    Ok(service)
}

/// Create a fresh generation directory and prune expired/oversized ones using
/// the default retention policy.
pub fn create_generation(store_root: PathBuf) -> Result<Generation> {
    let store = GenerationStore::new(store_root);
    let (generation, report) = store
        .create_and_prune(&RetentionPolicy::default())
        .context("creating coordinator chat generation directory")?;
    if !report.removed.is_empty() {
        tracing::info!(
            removed = report.removed.len(),
            kept_bytes = report.kept_bytes,
            "pruned old coordinator chat generations"
        );
    }
    Ok(generation)
}

/// Keep retention behind startup archival without serializing live adoption.
/// With `launch_ahead`, only retention waits for the archival: the new
/// generation is created at once and old ones are pruned when the barrier frees.
pub async fn create_generation_after_history_import(
    store_root: PathBuf,
    barrier: Option<&Arc<tokio::sync::Mutex<()>>>,
    launch_ahead: bool,
) -> Result<Generation> {
    let mut timing = crate::startup_timing::StartupTimeline::begin_runtime("coordinator_generation_creation");
    let _history = match barrier {
        Some(barrier) if launch_ahead => match barrier.clone().try_lock_owned() {
            Ok(history) => Some(history),
            Err(_) => {
                let generation = GenerationStore::new(&store_root)
                    .create()
                    .context("creating coordinator chat generation directory")?;
                timing.mark("create");
                prune_generations_after(barrier.clone(), store_root, generation.id().to_owned());
                return Ok(generation);
            }
        },
        Some(barrier) => Some(barrier.clone().lock_owned().await),
        None => None,
    };
    timing.mark("history_import_wait");
    let generation = create_generation(store_root)?;
    timing.mark("create_and_prune");
    Ok(generation)
}

/// Apply the default retention policy to generations created before `live_id`
/// once `barrier` is free. Later generations (such as retries created while
/// this prune waited) are left to their own prune pass.
fn prune_generations_after(barrier: Arc<tokio::sync::Mutex<()>>, store_root: PathBuf, live_id: String) {
    prune_generations_after_with_policy(barrier, store_root, live_id, RetentionPolicy::default());
}

fn prune_generations_after_with_policy(
    barrier: Arc<tokio::sync::Mutex<()>>,
    store_root: PathBuf,
    live_id: String,
    policy: RetentionPolicy,
) -> tokio::task::JoinHandle<()> {
    boss_task_scope::spawn(async move {
        let _history = barrier.lock_owned().await;
        let pruned = tokio::task::spawn_blocking(move || {
            GenerationStore::new(store_root).prune_before(&live_id, &policy, SystemTime::now())
        })
        .await;
        match pruned {
            Ok(Ok(report)) => {
                for (id, error) in &report.failed {
                    tracing::warn!(%error, generation = %id, "could not remove an old coordinator chat generation");
                }
                if !report.removed.is_empty() {
                    tracing::info!(
                        removed = report.removed.len(),
                        kept_bytes = report.kept_bytes,
                        "pruned old coordinator chat generations"
                    );
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not prune old coordinator chat generations")
            }
            Err(error) => tracing::warn!(%error, "coordinator chat generation pruning task failed"),
        }
    })
}

/// Outcome of a coordinator lifecycle operation that may start, adopt, or
/// replace a chat backend service alongside the durable tmux record.
pub struct CoordinatorLifecycleOutcome {
    pub record: CoordinatorTmuxRecord,
    pub chat_service: Option<ChatService>,
}

impl std::fmt::Debug for CoordinatorLifecycleOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoordinatorLifecycleOutcome")
            .field("record", &self.record)
            .field("has_chat_service", &self.chat_service.is_some())
            .finish()
    }
}

/// Result of one coordinator supervisor pass.
pub enum CoordinatorSupervisorOutcome {
    /// The coordinator is healthy and already tracked; nothing changed.
    Healthy,
    /// An existing live chat coordinator was adopted after an engine restart;
    /// callers should install the service without counting restart churn.
    AdoptedChat {
        record: CoordinatorTmuxRecord,
        chat_service: ChatService,
    },
    /// A dead or unhealthy coordinator was recreated; callers should count
    /// restart churn, update the chat service, and reattach the app.
    Recreated(CoordinatorLifecycleOutcome),
}

impl std::fmt::Debug for CoordinatorSupervisorOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Healthy => f.write_str("Healthy"),
            Self::AdoptedChat { record, .. } => f.debug_struct("AdoptedChat").field("record", record).finish(),
            Self::Recreated(outcome) => f.debug_tuple("Recreated").field(outcome).finish(),
        }
    }
}

/// Pre-launch artifacts prepared before mutating metadata or spawning tmux on
/// the chat backend.
pub(super) struct PreparedChatLaunch {
    pub runtime: PreparedRuntime,
    pub host_socket: PathBuf,
    pub generation: Generation,
}

pub(super) enum PreparedRuntime {
    Claude(ChatPreflightResult),
    Codex(codex_backend::PreparedCodex),
}

impl PreparedRuntime {
    pub fn version(&self) -> Option<String> {
        match self {
            Self::Claude(preflight) => preflight.claude_version.clone(),
            Self::Codex(prepared) => Some(prepared.version.clone()),
        }
    }

    pub fn launch_command(&self, socket: &Path, journal: &Path) -> String {
        match self {
            Self::Claude(preflight) => build_agent_host_launch_command(preflight, socket, journal),
            Self::Codex(prepared) => prepared.launch_command(socket, journal),
        }
    }
}

/// Run safety checks, preflight, private socket dir setup, and generation
/// creation after the pending chat spawn intent is recorded in `WorkDb`.
pub(super) async fn prepare_chat_launch(
    tmux: &Tmux,
    working_directory: &Path,
    chat_ctx: Option<&ChatLaunchContext>,
) -> Result<PreparedChatLaunch> {
    let driver = chat_ctx.map(|ctx| ctx.driver).unwrap_or_default();
    let claude_preflight = if driver == CoordinatorDriver::Claude {
        reject_claude_temp_session_dir(working_directory)?;
        Some(run_preflight(chat_ctx).await?)
    } else {
        None
    };
    let host_socket = resolve_host_socket_path(tmux, chat_ctx)?;
    ensure_private_socket_dir(&host_socket)?;
    let store_root = resolve_generation_store_root(tmux, chat_ctx)?;
    let generation = create_generation_after_history_import(
        store_root,
        chat_ctx.and_then(|ctx| ctx.history_import_barrier.as_ref()),
        chat_ctx.is_some_and(|ctx| ctx.launch_ahead_of_history_import),
    )
    .await?;
    let runtime = match claude_preflight {
        Some(preflight) => PreparedRuntime::Claude(preflight),
        None => PreparedRuntime::Codex(codex_backend::prepare(working_directory, generation.dir(), chat_ctx).await?),
    };
    Ok(PreparedChatLaunch {
        runtime,
        host_socket,
        generation,
    })
}

/// The newly created pane a chat launch is completing.
pub(super) struct ChatLaunchTarget<'a> {
    pub(super) instance_id: &'a str,
    pub(super) session_name: &'a str,
    pub(super) spawn_token: &'a str,
    pub(super) model: &'a str,
    pub(super) working_directory: &'a Path,
}

/// Complete ACP session initialization, start [`ChatService`], and queue the
/// private session-start brief for a newly launched `boss-agent-host` pane.
/// Kills the newly created tmux session by token if any step fails.
pub(super) async fn complete_chat_launch(
    work_db: &WorkDb,
    tmux: &Tmux,
    target: ChatLaunchTarget<'_>,
    chat_ctx: Option<&ChatLaunchContext>,
    prepared: PreparedChatLaunch,
) -> Result<ChatService> {
    let ChatLaunchTarget {
        instance_id,
        session_name,
        spawn_token,
        model,
        working_directory,
    } = target;
    let setup_result: Result<ChatService> = async {
        let raw_pid = tmux
            .display_message(session_name, boss_tmux::DisplayField::PanePid)
            .await?;
        let peer_pid = raw_pid
            .trim()
            .parse::<libc::pid_t>()
            .with_context(|| format!("parsing coordinator chat pane pid {raw_pid:?}"))?;
        if peer_pid <= 0 {
            bail!("coordinator chat pane pid is not positive: {peer_pid}");
        }
        let endpoint = HostEndpoint {
            socket_path: prepared.host_socket,
            peer_pid,
        };
        let setup_timeout = chat_ctx.map(|ctx| ctx.setup_timeout).unwrap_or(DEFAULT_SETUP_TIMEOUT);
        let inbound_settings = chat_ctx.and_then(|ctx| ctx.inbound_settings_json.as_deref());
        match &prepared.runtime {
            PreparedRuntime::Claude(_) => {
                initialize_acp_session(&endpoint, working_directory, model, inbound_settings, setup_timeout).await?;
            }
            PreparedRuntime::Codex(codex) => {
                let effort = work_db
                    .coordinator_tmux_record_for_instance(instance_id)?
                    .and_then(|record| record.effort);
                codex_backend::initialize(
                    &endpoint,
                    working_directory,
                    (model, effort.as_deref()),
                    setup_timeout,
                    codex.policy,
                )
                .await?;
            }
        }
        let marker = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(prepared.generation.dir().join("setup-complete"))?;
        marker.sync_all()?;
        std::fs::File::open(prepared.generation.dir())?.sync_all()?;
        let redactor = redactor_for_instance(work_db, instance_id)?;
        let mut tuning = chat_ctx.map(|ctx| ctx.service_tuning.clone()).unwrap_or_default();
        if tuning.stale_prompt_filter.is_none() {
            let is_auth_pending = chat_ctx.and_then(|ctx| ctx.is_authorization_pending.clone());
            tuning.stale_prompt_filter = Some(super::chat_delivery::stale_prompt_filter(
                spawn_token.to_owned(),
                is_auth_pending,
            ));
        }
        let live_timeout = chat_ctx
            .map(|ctx| ctx.service_live_timeout)
            .unwrap_or(DEFAULT_SERVICE_LIVE_TIMEOUT);
        let service = start_and_wait_for_service(prepared.generation, endpoint, redactor, tuning, live_timeout).await?;
        if let ChatHealth::Unhealthy { reason, .. } = inspect_chat_health(&service).await {
            service.shutdown().await;
            bail!("coordinator chat session failed immediately after startup: {reason}");
        }
        if let Err(error) = queue_private_brief(&service, working_directory).await {
            service.shutdown().await;
            return Err(error);
        }
        Ok(service)
    }
    .await;
    match setup_result {
        Ok(service) => Ok(service),
        Err(error) => {
            if chat_ctx.is_some_and(|ctx| ctx.driver == CoordinatorDriver::Codex)
                && let Ok(Some(record)) = work_db.coordinator_tmux_record_for_instance(instance_id)
                && let Err(close_error) = codex_backend::close_session(tmux, &record, chat_ctx).await
            {
                tracing::warn!(%close_error, "closing partially initialized Codex session failed");
            }
            let _ = tmux.kill_session_verified(session_name, spawn_token).await;
            Err(error)
        }
    }
}

/// Evaluation of an existing live tmux pane whose metadata says `Chat`.
pub(super) enum LiveChatCheck {
    /// Already tracked by the engine and healthy.
    AlreadyLive(ChatService),
    /// Newly adopted after an engine restart and healthy.
    Adopted(ChatService),
    /// Unhealthy or unadoptable; caller must kill and recreate with these audit
    /// fields.
    NeedsRecreate {
        failed_check: &'static str,
        observed: String,
        threshold: &'static str,
        process_disposition: &'static str,
        auth_state: CoordinatorChatAuthState,
    },
}

/// Evaluate a live chat-backed tmux pane: inspect the attached `ChatService` if
/// one matches the generation, or adopt from the generation directory on an
/// engine restart.
pub(super) async fn evaluate_live_chat_session(
    work_db: &WorkDb,
    tmux: &Tmux,
    instance_id: &str,
    record: &CoordinatorTmuxRecord,
    working_directory: &Path,
    chat_ctx: Option<&ChatLaunchContext>,
) -> LiveChatCheck {
    let matching_live = chat_ctx.and_then(|ctx| ctx.live_service.as_ref()).filter(|service| {
        record
            .chat_generation_id
            .as_deref()
            .is_some_and(|gen_id| service.generation_id() == gen_id)
    });
    if let Some(service) = matching_live {
        match inspect_chat_health(service).await {
            ChatHealth::Healthy => LiveChatCheck::AlreadyLive(service.clone()),
            ChatHealth::Unhealthy { reason, auth_state } => LiveChatCheck::NeedsRecreate {
                failed_check: "chat_session_health",
                observed: reason,
                threshold: "healthy",
                process_disposition: "chat_session_unhealthy",
                auth_state,
            },
        }
    } else {
        match adopt_chat_session_for_instance(work_db, tmux, instance_id, record, working_directory, chat_ctx).await {
            Ok(service) => LiveChatCheck::Adopted(service),
            Err(error) => LiveChatCheck::NeedsRecreate {
                failed_check: "chat_adoption",
                observed: format!("{error:#}"),
                threshold: "adopted",
                process_disposition: "chat_host_unadoptable",
                auth_state: failure_auth_state(&error),
            },
        }
    }
}

#[cfg(test)]
#[path = "chat_backend_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "chat_adapter_tests.rs"]
mod adapter_tests;

#[cfg(test)]
mod adapter_version_tests {
    use super::*;

    #[test]
    fn adapter_version_ordering_handles_boss_patch_suffixes_and_fails_closed() {
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0"), Some("0.110.0-boss.1")).as_deref(),
            Some("0.110.0-boss.1")
        );
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0-boss.1"), Some("0.110.0-boss.2")).as_deref(),
            Some("0.110.0-boss.2")
        );
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0-boss.2"), Some("0.111.0")).as_deref(),
            Some("0.111.0")
        );
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0-boss.2"), Some("0.110.0-boss.10")).as_deref(),
            Some("0.110.0-boss.10")
        );
        // Equal or downgrade -> None (fail closed)
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0-boss.2"), Some("0.110.0-boss.2")),
            None
        );
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0-boss.2"), Some("0.110.0-boss.1")),
            None
        );
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0-boss.1"), Some("0.110.0")),
            None
        );
        assert_eq!(
            coordinator_adapter_update_available(Some("0.111.0"), Some("0.110.0-boss.9")),
            None
        );
        // Unknown suffixes or malformed -> None (fail closed)
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0"), Some("0.110.0-rc.1")),
            None
        );
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0-rc.1"), Some("0.111.0")),
            None
        );
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0"), Some("0.110.0-boss.0")),
            None
        );
        assert_eq!(
            coordinator_adapter_update_available(Some("0.110.0"), Some("0.110.0+build.1")),
            None
        );
        assert_eq!(coordinator_adapter_update_available(None, Some("0.111.0")), None);
        assert_eq!(coordinator_adapter_update_available(Some("0.110.0"), None), None);
    }

    #[test]
    fn parse_adapter_version_extracts_valid_tokens() {
        assert_eq!(
            parse_adapter_version("0.110.0-boss.1\n").as_deref(),
            Some("0.110.0-boss.1")
        );
        assert_eq!(
            parse_adapter_version("claude-agent-acp v0.110.0-boss.2\n").as_deref(),
            Some("0.110.0-boss.2")
        );
        assert_eq!(parse_adapter_version("0.110.0-rc.1\n"), None);
        assert_eq!(parse_adapter_version(""), None);
    }
}
