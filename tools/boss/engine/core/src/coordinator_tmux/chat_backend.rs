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
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use boss_engine_coordinator_chat::service::{ConnectError, HostConnection, HostFrame};
use boss_engine_coordinator_chat::{
    ChatService, ConnectionStatus, CredentialRedactor, Direction, Generation, GenerationStore, HostEndpoint,
    RetentionPolicy, ServiceConfig, ServiceTuning, read_intent_file_if_exists,
};
use boss_protocol::{CoordinatorChatAuthState, CoordinatorChatConnectionPhase};
use boss_tmux::Tmux;
use serde_json::{Value, json};

use super::inbox;
use crate::config::COORDINATOR_ACP_ADAPTER_CMD_ENV;
use crate::work::{CoordinatorTmuxRecord, WorkDb};

/// Minimum supported `@agentclientprotocol/claude-agent-acp` version.
pub const MIN_ADAPTER_VERSION: (u64, u64, u64) = (0, 110, 0);

/// JetBrains Air extension capabilities required from the ACP adapter so
/// background subagents and async tasks do not hold turns open indefinitely.
pub const REQUIRED_AIR_CAPABILITIES: &[&str] = &["backgroundSubagents", "asyncTasks"];

/// Default adapter binary searched on `PATH` when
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
/// `claude-agent-acp` on `PATH`), and resolves + probes `claude`.
pub struct RealChatPreflightProbe;

#[async_trait::async_trait]
impl ChatPreflightProbe for RealChatPreflightProbe {
    async fn check(&self, adapter_cmd: Option<&[String]>) -> Result<ChatPreflightResult> {
        run_real_preflight(adapter_cmd).await
    }
}

/// Additional configuration and runtime handles used when the coordinator runs
/// on the chat backend.
#[derive(Clone, bon::Builder)]
pub struct ChatLaunchContext {
    /// Explicit adapter command line (`program` + `args`) from config, or
    /// `None` to look up `claude-agent-acp` on `PATH`.
    pub adapter_cmd: Option<Vec<String>>,
    /// Optional explicit host Unix socket path (tests). When `None`, derived
    /// beside `tmux.sock` in a private `0700` directory.
    pub host_socket_path_override: Option<PathBuf>,
    /// Optional explicit generation store root (tests). When `None`, derived
    /// beside `tmux.sock`.
    pub generation_store_root_override: Option<PathBuf>,
    /// Optional preflight probe override (tests).
    pub preflight_override: Option<Arc<dyn ChatPreflightProbe>>,
    /// Currently attached live [`ChatService`], if the engine already owns one.
    pub live_service: Option<ChatService>,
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
    Unhealthy { reason: String },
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

async fn run_real_preflight(adapter_cmd: Option<&[String]>) -> Result<ChatPreflightResult> {
    let agent_host_bin = boss_engine_worker_bin::resolve_boss_agent_host_from_process().ok_or_else(|| {
        anyhow!(
            "chat backend preflight failed: bundled boss-agent-host binary not found \
             (set {} or launch from a build that bundles //tools/boss/agent-host:boss-agent-host)",
            boss_engine_worker_bin::BOSS_AGENT_HOST_BIN_ENV
        )
    })?;
    ensure_executable(&agent_host_bin, "boss-agent-host")?;

    let (adapter_program, adapter_args) = resolve_adapter_command(adapter_cmd)?;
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

fn resolve_adapter_command(adapter_cmd: Option<&[String]>) -> Result<(PathBuf, Vec<String>)> {
    match adapter_cmd {
        Some(argv) => {
            let Some((program, args)) = argv.split_first() else {
                bail!("chat backend preflight failed: {COORDINATOR_ACP_ADAPTER_CMD_ENV} is empty");
            };
            let resolved = resolve_executable_path(program).ok_or_else(|| {
                anyhow!(
                    "chat backend preflight failed: configured ACP adapter {program:?} \
                     (from {COORDINATOR_ACP_ADAPTER_CMD_ENV}) is not an executable file"
                )
            })?;
            Ok((resolved, args.to_vec()))
        }
        None => {
            let resolved = resolve_executable_path(DEFAULT_ADAPTER_PROGRAM).ok_or_else(|| {
                anyhow!(
                    "chat backend preflight failed: ACP adapter `{DEFAULT_ADAPTER_PROGRAM}` was not found on PATH; \
                     install `@agentclientprotocol/claude-agent-acp` (>= 0.110.0) or set {COORDINATOR_ACP_ADAPTER_CMD_ENV}"
                )
            })?;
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
        bail!(
            "chat backend preflight failed: CLAUDE_CODE_EXECUTABLE={} is not an executable file",
            path.display()
        );
    }
    resolve_executable_path("claude")
        .ok_or_else(|| anyhow!("chat backend preflight failed: `claude` executable was not found on PATH"))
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

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

fn ensure_executable(path: &Path, label: &str) -> Result<()> {
    if !is_executable_file(path) {
        bail!(
            "chat backend preflight failed: {label} at {} does not exist or is not executable",
            path.display()
        );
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

/// Build the `initialize` JSON-RPC request (`id: 1`): protocol v1, no `fs`, no
/// `terminal`, JetBrains Air v1 extension requesting `backgroundSubagents` and
/// `asyncTasks`.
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
/// `>= 0.110.0`, and both required Air extension capabilities advertised.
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
                        "settingSources": ["user", "project", "local"],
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
        bail!("Claude login required: adapter reported unauthenticated status during session startup");
    }
    let session_info = validate_session_new_result(&new_res)?;

    let model_req = build_set_model_request(3, &session_info.session_id, model);
    send_setup_rpc(&mut connection, 3, &model_req, deadline, &mut unauthenticated)
        .await
        .with_context(|| format!("ACP session/set_config_option(model={model})"))?;

    let mode_req = build_set_mode_request(4, &session_info.session_id, "auto");
    send_setup_rpc(&mut connection, 4, &mode_req, deadline, &mut unauthenticated)
        .await
        .context("ACP session/set_mode(auto)")?;

    if unauthenticated {
        bail!("Claude login required: adapter reported unauthenticated status during session startup");
    }
    Ok((adapter_info, session_info))
}

async fn connect_for_setup(endpoint: &HostEndpoint, deadline: Instant) -> Result<HostConnection> {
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

async fn drain_until_takeover(connection: &mut HostConnection, deadline: Instant) -> Result<()> {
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

async fn send_setup_rpc(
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
            if value.get("method").and_then(Value::as_str) == Some("auth/status_update")
                && value.pointer("/params/state").and_then(Value::as_str) == Some("unauthenticated")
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

fn format_rpc_error(error: &Value) -> anyhow::Error {
    let code = error.get("code").and_then(Value::as_i64);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown JSON-RPC error");
    let lower = message.to_ascii_lowercase();
    if code == Some(-32000)
        || lower.contains("login")
        || lower.contains("not authenticated")
        || lower.contains("unauthenticated")
        || lower.contains("auth required")
    {
        return anyhow!("Claude login required: {message}");
    }
    match code {
        Some(code) => anyhow!("JSON-RPC error {code}: {message}"),
        None => anyhow!("JSON-RPC error: {message}"),
    }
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

/// Build the credential redactor for the current coordinator generation from
/// `WorkDb`.
pub fn redactor_for_work_db(work_db: &WorkDb) -> Result<CredentialRedactor> {
    let auth = work_db.coordinator_handoff_authorization()?;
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
        return ChatHealth::Unhealthy { reason };
    }
    let outcome = match tokio::time::timeout(Duration::from_secs(5), service.fetch(0)).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => {
            return ChatHealth::Unhealthy {
                reason: error.to_string(),
            };
        }
        Err(_) => {
            return ChatHealth::Unhealthy {
                reason: "coordinator chat service did not answer health probe in time".to_owned(),
            };
        }
    };
    if let CoordinatorChatConnectionPhase::Failed { reason } = outcome.state.phase {
        return ChatHealth::Unhealthy { reason };
    }
    if outcome.state.auth_state == CoordinatorChatAuthState::Unauthenticated {
        return ChatHealth::Unhealthy {
            reason: "Claude login required".to_owned(),
        };
    }
    if outcome.state.session_id.is_none() && matches!(status, ConnectionStatus::Live) {
        return ChatHealth::Unhealthy {
            reason: "chat backend has no established ACP session".to_owned(),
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
    let generation_id = record
        .chat_generation_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("chat coordinator record is missing chat_generation_id"))?;
    let store_root = resolve_generation_store_root(tmux, chat_ctx)?;
    let generation = GenerationStore::new(store_root)
        .open(generation_id)
        .with_context(|| format!("opening chat generation {generation_id:?}"))?;
    let intent_empty = read_intent_file_if_exists(&generation.intent_path())
        .with_context(|| format!("reading intent log for chat generation {generation_id:?}"))?
        .is_empty();

    let socket_path = resolve_host_socket_path(tmux, chat_ctx)?;
    let peer_pid = super::pane_pid(tmux, record)
        .await
        .context("reading pane PID for chat coordinator adoption")?;
    let redactor = redactor_for_work_db(work_db)?;
    let tuning = chat_ctx.map(|ctx| ctx.service_tuning.clone()).unwrap_or_default();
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

    if let ChatHealth::Unhealthy { reason } = inspect_chat_health(&service).await {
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
    pub preflight: ChatPreflightResult,
    pub host_socket: PathBuf,
    pub generation: Generation,
}

/// Run safety checks, preflight, private socket dir setup, and generation
/// creation before a chat coordinator is recorded in `WorkDb`.
pub(super) async fn prepare_chat_launch(
    tmux: &Tmux,
    working_directory: &Path,
    chat_ctx: Option<&ChatLaunchContext>,
) -> Result<PreparedChatLaunch> {
    reject_claude_temp_session_dir(working_directory)?;
    let preflight = run_preflight(chat_ctx).await?;
    let host_socket = resolve_host_socket_path(tmux, chat_ctx)?;
    ensure_private_socket_dir(&host_socket)?;
    let store_root = resolve_generation_store_root(tmux, chat_ctx)?;
    let generation = create_generation(store_root)?;
    Ok(PreparedChatLaunch {
        preflight,
        host_socket,
        generation,
    })
}

/// Complete ACP session initialization, start [`ChatService`], and queue the
/// private session-start brief for a newly launched `boss-agent-host` pane.
/// Kills the newly created tmux session by token if any step fails.
pub(super) async fn complete_chat_launch(
    work_db: &WorkDb,
    tmux: &Tmux,
    spawn_token: &str,
    model: &str,
    working_directory: &Path,
    chat_ctx: Option<&ChatLaunchContext>,
    prepared: PreparedChatLaunch,
) -> Result<ChatService> {
    let setup_result: Result<ChatService> = async {
        let raw_pid = tmux
            .display_message(super::COORDINATOR_SESSION_NAME, boss_tmux::DisplayField::PanePid)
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
        initialize_acp_session(&endpoint, working_directory, model, inbound_settings, setup_timeout).await?;
        let redactor = redactor_for_work_db(work_db)?;
        let tuning = chat_ctx.map(|ctx| ctx.service_tuning.clone()).unwrap_or_default();
        let live_timeout = chat_ctx
            .map(|ctx| ctx.service_live_timeout)
            .unwrap_or(DEFAULT_SERVICE_LIVE_TIMEOUT);
        let service = start_and_wait_for_service(prepared.generation, endpoint, redactor, tuning, live_timeout).await?;
        if let ChatHealth::Unhealthy { reason } = inspect_chat_health(&service).await {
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
            let _ = tmux
                .kill_session_verified(super::COORDINATOR_SESSION_NAME, spawn_token)
                .await;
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
    },
}

/// Evaluate a live chat-backed tmux pane: inspect the attached `ChatService` if
/// one matches the generation, or adopt from the generation directory on an
/// engine restart.
pub(super) async fn evaluate_live_chat_session(
    work_db: &WorkDb,
    tmux: &Tmux,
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
            ChatHealth::Unhealthy { reason } => LiveChatCheck::NeedsRecreate {
                failed_check: "chat_session_health",
                observed: reason,
                threshold: "healthy",
                process_disposition: "chat_session_unhealthy",
            },
        }
    } else {
        match adopt_chat_session(work_db, tmux, record, working_directory, chat_ctx).await {
            Ok(service) => LiveChatCheck::Adopted(service),
            Err(error) => LiveChatCheck::NeedsRecreate {
                failed_check: "chat_adoption",
                observed: format!("{error:#}"),
                threshold: "adopted",
                process_disposition: "chat_host_unadoptable",
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use boss_engine_coordinator_chat::{
        Direction, GenerationStore, HostEndpoint, ServiceTuning, WireRecord, read_intent_file_if_exists,
    };
    use boss_protocol::{CoordinatorBackend, CoordinatorChatConnectionPhase};
    use boss_tmux::{CommandOutput, CommandRunner, Tmux};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    use super::super::{
        COORDINATOR_SESSION_NAME, ClaudeVersionProbe, CoordinatorSpawn, CoordinatorSupervisorOutcome,
        ensure_for_attach_with_chat, restart_if_dead_with_chat,
    };
    use super::{
        ChatHealth, ChatLaunchContext, ChatPreflightProbe, ChatPreflightResult, build_agent_host_launch_command,
        build_initialize_request, build_session_new_request, chat_generation_store_root, chat_host_socket_path,
        initialize_acp_session, inspect_chat_health, parse_semver, private_initial_prompt_path,
        reject_claude_temp_session_dir, validate_initialize_result, validate_session_new_result,
    };
    use crate::work::WorkDb;

    struct StaticPreflight(Result<ChatPreflightResult, String>);

    #[async_trait::async_trait]
    impl ChatPreflightProbe for StaticPreflight {
        async fn check(&self, _adapter_cmd: Option<&[String]>) -> anyhow::Result<ChatPreflightResult> {
            match &self.0 {
                Ok(result) => Ok(result.clone()),
                Err(msg) => anyhow::bail!("{msg}"),
            }
        }
    }

    struct NoneProbe;

    #[async_trait::async_trait]
    impl ClaudeVersionProbe for NoneProbe {
        async fn probe(&self) -> Option<String> {
            None
        }
    }

    /// Minimal in-process mock of `boss-agent-host`'s Unix socket wire protocol:
    /// journals every client/agent line in memory (and optionally into a wire file
    /// on disk), serves `Handshake` with replay + takeover boundary, and delegates
    /// incoming client JSON-RPC requests to a scripted responder.
    struct MockHostServer {
        socket_path: PathBuf,
        recorded_client_lines: Arc<Mutex<Vec<Value>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl MockHostServer {
        fn start(
            dir: &Path,
            wire_path: Option<PathBuf>,
            responder: impl Fn(&Value, &mut Vec<Value>) + Send + Sync + 'static,
        ) -> Self {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let socket_path = dir.join("host.sock");
            let listener = UnixListener::bind(&socket_path).unwrap();
            let recorded_client_lines = Arc::new(Mutex::new(Vec::new()));
            let recorded_clone = recorded_client_lines.clone();
            let responder = Arc::new(responder);
            let journal: Arc<Mutex<Vec<WireRecord>>> = Arc::new(Mutex::new(Vec::new()));

            let handle = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut handshake_line = String::new();
                    if reader.read_line(&mut handshake_line).await.unwrap_or(0) == 0 {
                        continue;
                    }
                    let handshake: Value = serde_json::from_str(handshake_line.trim()).unwrap();
                    let replay_from = handshake["replay_from"].as_u64().unwrap_or(1);
                    let takeover = handshake["takeover"].as_bool().unwrap_or(false);

                    let existing: Vec<WireRecord> = journal
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|r| r.seq >= replay_from)
                        .cloned()
                        .collect();
                    for rec in existing {
                        let line = format!("{}\n", serde_json::to_string(&rec).unwrap());
                        if write_half.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    if takeover {
                        let boundary = "{\"takeover_boundary\":true}\n";
                        if write_half.write_all(boundary.as_bytes()).await.is_err() {
                            continue;
                        }
                    }

                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let trimmed = line.trim().to_owned();
                        line.clear();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let parsed: Value = serde_json::from_str(&trimmed).unwrap();
                        recorded_clone.lock().unwrap().push(parsed.clone());

                        let mut replies = Vec::new();
                        responder(&parsed, &mut replies);

                        let mut to_send = Vec::new();
                        {
                            let mut guard = journal.lock().unwrap();
                            let next_seq = guard.last().map_or(1, |r| r.seq + 1);
                            let client_rec = WireRecord {
                                seq: next_seq,
                                ts_ms: 1000,
                                dir: Direction::ToAgent,
                                line: trimmed,
                                invalid: None,
                            };
                            guard.push(client_rec.clone());
                            to_send.push(client_rec);
                            for reply in replies {
                                let seq = guard.last().map_or(1, |r| r.seq + 1);
                                let agent_rec = WireRecord {
                                    seq,
                                    ts_ms: 1001,
                                    dir: Direction::FromAgent,
                                    line: reply.to_string(),
                                    invalid: None,
                                };
                                guard.push(agent_rec.clone());
                                to_send.push(agent_rec);
                            }
                            if let Some(path) = &wire_path {
                                let mut file_text = String::new();
                                for rec in guard.iter() {
                                    file_text.push_str(&serde_json::to_string(rec).unwrap());
                                    file_text.push('\n');
                                }
                                let _ = std::fs::write(path, file_text);
                            }
                        }

                        let mut broken = false;
                        for rec in to_send {
                            let out = format!("{}\n", serde_json::to_string(&rec).unwrap());
                            if write_half.write_all(out.as_bytes()).await.is_err() {
                                broken = true;
                                break;
                            }
                        }
                        if broken {
                            break;
                        }
                    }
                }
            });

            Self {
                socket_path,
                recorded_client_lines,
                handle,
            }
        }

        fn client_lines(&self) -> Vec<Value> {
            self.recorded_client_lines.lock().unwrap().clone()
        }
    }

    impl Drop for MockHostServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    fn happy_acp_responder(request: &Value, replies: &mut Vec<Value>) {
        let id = request["id"].clone();
        match request["method"].as_str() {
            Some("initialize") => {
                replies.push(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": 1,
                        "agentInfo": {
                            "name": "@agentclientprotocol/claude-agent-acp",
                            "version": "0.110.0",
                        },
                        "_meta": {
                            "jetbrains": {
                                "air": {
                                    "version": 1,
                                    "capabilities": ["asyncTasks", "backgroundSubagents"],
                                }
                            }
                        }
                    }
                }));
            }
            Some("session/new") => {
                // Respect allowDangerouslySkipPermissions: false by omitting bypassPermissions.
                let allow_bypass = request
                    .pointer("/params/_meta/claudeCode/options/allowDangerouslySkipPermissions")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let mut modes = vec![
                    json!({"id": "default", "name": "Default"}),
                    json!({"id": "auto", "name": "Auto"}),
                ];
                if allow_bypass {
                    modes.push(json!({"id": "bypassPermissions", "name": "Bypass"}));
                }
                replies.push(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "sessionId": "sess-chat-1",
                        "modes": {
                            "currentModeId": "default",
                            "availableModes": modes,
                        }
                    }
                }));
            }
            Some("session/set_config_option") => {
                replies.push(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "configOptions": [
                            {"id": "model", "currentValue": request["params"]["value"]}
                        ]
                    }
                }));
            }
            Some("session/set_mode") => {
                replies.push(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {}
                }));
            }
            Some("session/prompt") => {
                replies.push(json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "sess-chat-1",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": "Brief received."},
                            "messageId": "msg-brief-1",
                        }
                    }
                }));
                replies.push(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"stopReason": "end_turn"}
                }));
            }
            _ => {}
        }
    }

    /// Minimal fake tmux runner whose `pane_pid` reports the current process PID so
    /// `HostConnection`'s `LOCAL_PEERPID`/`SO_PEERCRED` check matches our in-process
    /// `MockHostServer`.
    struct ChatFakeTmux {
        state: Mutex<ChatFakeTmuxState>,
    }

    struct ChatFakeTmuxState {
        sessions: Vec<String>,
        token: Option<String>,
        pane_dead: String,
        calls: Vec<Vec<String>>,
    }

    impl ChatFakeTmux {
        fn new(sessions: Vec<&str>, token: Option<&str>, pane_dead: &str) -> Self {
            Self {
                state: Mutex::new(ChatFakeTmuxState {
                    sessions: sessions.into_iter().map(str::to_owned).collect(),
                    token: token.map(str::to_owned),
                    pane_dead: pane_dead.to_owned(),
                    calls: Vec::new(),
                }),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.state.lock().unwrap().calls.clone()
        }
    }

    #[async_trait::async_trait]
    impl CommandRunner for ChatFakeTmux {
        async fn run(&self, _: &Path, args: &[OsString], _: Option<&Path>) -> std::io::Result<CommandOutput> {
            let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let mut state = self.state.lock().unwrap();
            state.calls.push(args.clone());
            let stdout = match args.get(2).map(String::as_str) {
                Some("list-sessions") => state
                    .sessions
                    .iter()
                    .map(|s| format!("{s}\t"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                Some("show-environment") => state
                    .token
                    .as_ref()
                    .map(|t| format!("BOSS_SPAWN_TOKEN={t}\n"))
                    .unwrap_or_default(),
                Some("display-message") => match args.last().map(String::as_str) {
                    Some("#{pane_pid}") => format!("{}\n", std::process::id()),
                    Some("#{pane_id}") => "%9\n".to_owned(),
                    _ => format!("{}\n", state.pane_dead),
                },
                Some("new-session") => {
                    if !state.sessions.iter().any(|s| s == COORDINATOR_SESSION_NAME) {
                        state.sessions.push(COORDINATOR_SESSION_NAME.to_owned());
                    }
                    if let Some(tok) = args
                        .windows(2)
                        .find_map(|p| (p[0] == "-e").then(|| p[1].strip_prefix("BOSS_SPAWN_TOKEN=")).flatten())
                    {
                        state.token = Some(tok.to_owned());
                    }
                    state.pane_dead = "0".to_owned();
                    String::new()
                }
                Some("if-shell") => {
                    state.sessions.retain(|s| s != COORDINATOR_SESSION_NAME);
                    state.token = None;
                    String::new()
                }
                _ => String::new(),
            };
            Ok(CommandOutput {
                success: true,
                code: Some(0),
                stdout,
                stderr: String::new(),
            })
        }

        async fn run_with_stdin(
            &self,
            program: &Path,
            args: &[OsString],
            cwd: Option<&Path>,
            _: &[u8],
        ) -> std::io::Result<CommandOutput> {
            self.run(program, args, cwd).await
        }
    }

    fn design_docs_for_test(dir: &Path) -> Arc<boss_engine_design_docs::DesignDocsService> {
        Arc::new(boss_engine_design_docs::DesignDocsService::new(dir.join("docs-cache")))
    }

    fn sample_preflight() -> ChatPreflightResult {
        ChatPreflightResult {
            agent_host_bin: PathBuf::from("/opt/boss/bin/boss-agent-host"),
            adapter_program: PathBuf::from("/opt/node/bin/claude-agent-acp"),
            adapter_args: vec!["--stdio".to_owned()],
            claude_bin: PathBuf::from("/opt/claude/bin/claude"),
            claude_version: Some("2.1.240".to_owned()),
        }
    }

    #[test]
    fn rejects_claude_temp_session_directories_without_relocating() {
        for forbidden in [
            Path::new("/private/tmp/claude-501/boss-session"),
            Path::new("/tmp/claude-501/boss-session"),
            Path::new("/private/tmp/claude-0/nested/dir"),
        ] {
            let err = reject_claude_temp_session_dir(forbidden).unwrap_err();
            assert!(
                err.to_string().contains("CLAUDE.md"),
                "error for {} must explain why Claude temp roots are rejected: {err:#}",
                forbidden.display()
            );
        }

        for allowed in [
            Path::new("/tmp/boss-coordinator-session"),
            Path::new("/private/tmp/boss-test-123/session"),
            Path::new("/Users/example/Library/Application Support/Boss/boss-session"),
            Path::new("/tmp/claude-not-a-uid/session"),
        ] {
            reject_claude_temp_session_dir(allowed)
                .unwrap_or_else(|err| panic!("expected {} to be allowed, got {err:#}", allowed.display()));
        }
    }

    #[test]
    fn derives_isolated_host_socket_and_store_paths_beside_tmux_socket() {
        let prod_tmux = Path::new("/Users/alice/Library/Application Support/Boss/tmux.sock");
        assert_eq!(
            chat_host_socket_path(prod_tmux).unwrap(),
            Path::new("/Users/alice/Library/Application Support/Boss/chat/host.sock")
        );
        assert_eq!(
            chat_generation_store_root(prod_tmux).unwrap(),
            Path::new("/Users/alice/Library/Application Support/Boss/coordinator-chat")
        );

        let fixture_tmux = Path::new("/tmp/boss-test-1234.tmux.sock");
        assert_eq!(
            chat_host_socket_path(fixture_tmux).unwrap(),
            Path::new("/tmp/boss-test-1234.chat/host.sock")
        );
        assert_eq!(
            chat_generation_store_root(fixture_tmux).unwrap(),
            Path::new("/tmp/boss-test-1234.coordinator-chat")
        );
    }

    #[test]
    fn semver_parsing_and_initialize_validation_enforce_min_version_and_air_capabilities() {
        assert_eq!(parse_semver("0.110.0"), Some((0, 110, 0)));
        assert_eq!(parse_semver("v0.111.2-beta.1"), Some((0, 111, 2)));
        assert_eq!(parse_semver("not-a-version"), None);

        let valid = json!({
            "protocolVersion": 1,
            "agentInfo": {"name": "@agentclientprotocol/claude-agent-acp", "version": "0.110.0"},
            "_meta": {"jetbrains": {"air": {"version": 1, "capabilities": ["backgroundSubagents", "asyncTasks"]}}}
        });
        let info = validate_initialize_result(&valid).unwrap();
        assert_eq!(info.agent_version, "0.110.0");

        let too_old = json!({
            "protocolVersion": 1,
            "agentInfo": {"name": "adapter", "version": "0.109.9"},
            "_meta": {"jetbrains": {"air": {"version": 1, "capabilities": ["backgroundSubagents", "asyncTasks"]}}}
        });
        let err = validate_initialize_result(&too_old).unwrap_err();
        assert!(err.to_string().contains("0.110.0"), "{err:#}");

        let missing_cap = json!({
            "protocolVersion": 1,
            "agentInfo": {"name": "adapter", "version": "0.110.0"},
            "_meta": {"jetbrains": {"air": {"version": 1, "capabilities": ["backgroundSubagents"]}}}
        });
        let err = validate_initialize_result(&missing_cap).unwrap_err();
        assert!(err.to_string().contains("asyncTasks"), "{err:#}");

        let missing_air = json!({
            "protocolVersion": 1,
            "agentInfo": {"name": "adapter", "version": "0.110.0"},
        });
        assert!(validate_initialize_result(&missing_air).is_err());
    }

    #[test]
    fn initialize_and_session_new_requests_match_spike_wire_contract() {
        let init = build_initialize_request(1);
        assert_eq!(init["params"]["protocolVersion"], 1);
        assert_eq!(init["params"]["clientCapabilities"]["fs"]["readTextFile"], false);
        assert_eq!(init["params"]["clientCapabilities"]["fs"]["writeTextFile"], false);
        assert_eq!(init["params"]["clientCapabilities"]["terminal"], false);
        assert_eq!(
            init["params"]["clientCapabilities"]["_meta"]["jetbrains"]["air"]["version"],
            1
        );
        assert_eq!(
            init["params"]["clientCapabilities"]["_meta"]["jetbrains"]["air"]["capabilities"],
            json!(["backgroundSubagents", "asyncTasks"])
        );

        let new_req = build_session_new_request(2, Path::new("/tmp/boss-session"), None).unwrap();
        assert_eq!(new_req["params"]["cwd"], "/tmp/boss-session");
        assert_eq!(new_req["params"]["mcpServers"], json!([]));
        let opts = &new_req["params"]["_meta"]["claudeCode"]["options"];
        assert_eq!(opts["settingSources"], json!(["user", "project", "local"]));
        assert_eq!(opts["allowDangerouslySkipPermissions"], false);
        assert_eq!(opts["settings"], json!({"crossSessionInbound": "accept"}));
    }

    #[test]
    fn session_new_validation_rejects_offered_bypass_permissions_mode() {
        let offered_bypass = json!({
            "sessionId": "sess-1",
            "modes": {
                "currentModeId": "auto",
                "availableModes": [
                    {"id": "auto", "name": "Auto"},
                    {"id": "bypassPermissions", "name": "Bypass"},
                ]
            }
        });
        let err = validate_session_new_result(&offered_bypass).unwrap_err();
        assert!(err.to_string().contains("bypassPermissions"), "{err:#}");

        let safe = json!({
            "sessionId": "sess-1",
            "modes": {
                "currentModeId": "auto",
                "availableModes": [
                    {"id": "default", "name": "Default"},
                    {"id": "auto", "name": "Auto"},
                ]
            }
        });
        let info = validate_session_new_result(&safe).unwrap();
        assert_eq!(info.session_id, "sess-1");
        assert!(!info.available_modes.iter().any(|m| m == "bypassPermissions"));
    }

    #[test]
    fn launch_command_unsets_api_key_exports_claude_executable_and_execs_host() {
        let cmd = build_agent_host_launch_command(
            &sample_preflight(),
            Path::new("/tmp/boss.chat/host.sock"),
            Path::new("/tmp/boss.coordinator-chat/gen1/wire.jsonl"),
        );
        assert!(cmd.contains("unset ANTHROPIC_API_KEY"), "{cmd}");
        assert!(cmd.contains("CLAUDE_CODE_EXECUTABLE='/opt/claude/bin/claude'"), "{cmd}");
        assert!(
            cmd.contains(
                "exec '/opt/boss/bin/boss-agent-host' '--socket' '/tmp/boss.chat/host.sock' '--journal' '/tmp/boss.coordinator-chat/gen1/wire.jsonl' '--' '/opt/node/bin/claude-agent-acp' '--stdio'"
            ),
            "{cmd}"
        );
    }

    #[tokio::test]
    async fn acp_setup_handshake_runs_initialize_new_model_and_mode_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let server = MockHostServer::start(dir.path(), None, happy_acp_responder);
        let endpoint = HostEndpoint {
            socket_path: server.socket_path.clone(),
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        };
        let (adapter_info, session_info) = initialize_acp_session(
            &endpoint,
            Path::new("/tmp/boss-session"),
            "opus",
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(adapter_info.agent_version, "0.110.0");
        assert_eq!(session_info.session_id, "sess-chat-1");
        assert!(!session_info.available_modes.iter().any(|m| m == "bypassPermissions"));

        let sent = server.client_lines();
        let methods: Vec<&str> = sent.iter().filter_map(|v| v["method"].as_str()).collect();
        assert_eq!(
            methods,
            vec![
                "initialize",
                "session/new",
                "session/set_config_option",
                "session/set_mode",
            ]
        );
        assert_eq!(sent[2]["params"]["configId"], "model");
        assert_eq!(sent[2]["params"]["value"], "opus");
        assert_eq!(sent[3]["params"]["modeId"], "auto");
    }

    #[tokio::test]
    async fn acp_setup_surfaces_login_required_from_session_new() {
        let dir = tempfile::tempdir().unwrap();
        let server = MockHostServer::start(dir.path(), None, |request, replies| {
            if request["method"].as_str() == Some("session/new") {
                replies.push(json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "error": {"code": -32000, "message": "Authentication required: please run claude login"}
                }));
            } else {
                happy_acp_responder(request, replies);
            }
        });
        let endpoint = HostEndpoint {
            socket_path: server.socket_path.clone(),
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        };
        let err = initialize_acp_session(
            &endpoint,
            Path::new("/tmp/boss-session"),
            "opus",
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("Claude login required"),
            "expected login-required error, got {err:#}"
        );
    }

    #[tokio::test]
    async fn start_new_on_chat_backend_sets_up_session_queues_brief_and_adopts_on_restart() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("boss-session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let socket_dir = temp.path().join("sock");
        std::fs::create_dir_all(&socket_dir).unwrap();
        let store_root = temp.path().join("store");

        let server = MockHostServer::start(&socket_dir, None, happy_acp_responder);
        let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
        let fake_tmux = Arc::new(ChatFakeTmux::new(vec![], None, "0"));
        let tmux =
            Tmux::with_runner_and_socket("/usr/bin/tmux", fake_tmux.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
        let docs = design_docs_for_test(temp.path());

        let chat_ctx = ChatLaunchContext::builder()
            .host_socket_path_override(server.socket_path.clone())
            .generation_store_root_override(store_root.clone())
            .preflight_override(Arc::new(StaticPreflight(Ok(sample_preflight()))))
            .service_tuning(
                ServiceTuning::builder()
                    .delta_publish_interval(Duration::from_millis(5))
                    .build(),
            )
            .setup_timeout(Duration::from_secs(5))
            .service_live_timeout(Duration::from_secs(5))
            .build();

        let started = ensure_for_attach_with_chat(
            &CoordinatorSpawn::builder()
                .work_db(&db)
                .tmux(&tmux)
                .create_tmux(&tmux)
                .model("opus")
                .working_directory(&session_dir)
                .version_probe(&NoneProbe)
                .design_docs(&docs)
                .backend(CoordinatorBackend::Chat)
                .chat(&chat_ctx)
                .build(),
        )
        .await
        .unwrap();

        assert_eq!(started.record.backend, CoordinatorBackend::Chat);
        assert_eq!(started.record.spawn_state, "created");
        let gen_id = started
            .record
            .chat_generation_id
            .clone()
            .expect("chat generation id must be persisted");
        let service = started.chat_service.expect("chat service must be returned");

        // Verify private brief was written with mode 0600 and queued in intent log.
        let brief_path = private_initial_prompt_path(&session_dir);
        assert_eq!(
            std::fs::metadata(&brief_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let generation = GenerationStore::new(store_root.clone()).open(&gen_id).unwrap();
        let intents = read_intent_file_if_exists(&generation.intent_path()).unwrap();
        assert!(
            !intents.is_empty(),
            "session-start brief must be recorded in intent log"
        );

        // Wait briefly for the brief prompt to reach the mock host and complete.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let fetched = service.fetch(0).await.unwrap();
            if fetched.items.iter().any(|item| {
                matches!(
                    &item.kind,
                    boss_protocol::CoordinatorChatItemKind::Message(m) if m.text.contains("Brief received.")
                )
            }) {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "brief prompt did not finish");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Verify the tmux launch command ran boss-agent-host (not terminal initial-prompt.py).
        let new_session_cmd = fake_tmux
            .calls()
            .into_iter()
            .find(|c| c.get(2).map(String::as_str) == Some("new-session"))
            .and_then(|c| c.last().cloned())
            .unwrap();
        assert!(new_session_cmd.contains("boss-agent-host"), "{new_session_cmd}");
        assert!(!new_session_cmd.contains("initial-prompt.py"), "{new_session_cmd}");

        // Simulate an engine restart: shut down the first ChatService while the host
        // and tmux session keep running, then adopt via restart_if_dead_with_chat.
        service.shutdown().await;
        let prompt_count_before_restart = server
            .client_lines()
            .iter()
            .filter(|v| v["method"].as_str() == Some("session/prompt"))
            .count();
        assert_eq!(prompt_count_before_restart, 1);

        let outcome = restart_if_dead_with_chat(
            &CoordinatorSpawn::builder()
                .work_db(&db)
                .tmux(&tmux)
                .create_tmux(&tmux)
                .model("opus")
                .working_directory(&session_dir)
                .version_probe(&NoneProbe)
                .design_docs(&docs)
                .backend(CoordinatorBackend::Chat)
                .chat(&chat_ctx)
                .build(),
            0,
        )
        .await
        .unwrap();
        let adopted = match outcome {
            CoordinatorSupervisorOutcome::AdoptedChat { record, chat_service } => {
                assert_eq!(record.spawn_token, started.record.spawn_token);
                assert_eq!(record.chat_generation_id.as_deref(), Some(gen_id.as_str()));
                chat_service
            }
            other => panic!("expected AdoptedChat on restart, got {other:?}"),
        };
        assert_eq!(inspect_chat_health(&adopted).await, ChatHealth::Healthy);
        // Adoption must not re-queue the brief because intent.jsonl already has it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let prompt_count_after_restart = server
            .client_lines()
            .iter()
            .filter(|v| v["method"].as_str() == Some("session/prompt"))
            .count();
        assert_eq!(prompt_count_after_restart, 1);
        adopted.shutdown().await;
    }

    #[tokio::test]
    async fn dead_claude_under_live_adapter_s16_marks_chat_unhealthy_and_supervisor_recreates() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("boss-session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let socket_dir = temp.path().join("sock");
        std::fs::create_dir_all(&socket_dir).unwrap();
        let store_root = temp.path().join("store");

        let fail_next_prompt = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_flag = fail_next_prompt.clone();
        let server = MockHostServer::start(&socket_dir, None, move |request, replies| {
            if request["method"].as_str() == Some("session/prompt")
                && fail_flag.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                // Spike S16: Claude Code process died under a live adapter (-32603).
                replies.push(json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "error": {"code": -32603, "message": "Claude Code process exited unexpectedly"}
                }));
            } else {
                happy_acp_responder(request, replies);
            }
        });

        let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
        let fake_tmux = Arc::new(ChatFakeTmux::new(vec![], None, "0"));
        let tmux =
            Tmux::with_runner_and_socket("/usr/bin/tmux", fake_tmux.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
        let docs = design_docs_for_test(temp.path());

        let chat_ctx = ChatLaunchContext::builder()
            .host_socket_path_override(server.socket_path.clone())
            .generation_store_root_override(store_root.clone())
            .preflight_override(Arc::new(StaticPreflight(Ok(sample_preflight()))))
            .service_tuning(
                ServiceTuning::builder()
                    .delta_publish_interval(Duration::from_millis(5))
                    .build(),
            )
            .setup_timeout(Duration::from_secs(5))
            .service_live_timeout(Duration::from_secs(5))
            .build();

        let started = ensure_for_attach_with_chat(
            &CoordinatorSpawn::builder()
                .work_db(&db)
                .tmux(&tmux)
                .create_tmux(&tmux)
                .model("opus")
                .working_directory(&session_dir)
                .version_probe(&NoneProbe)
                .design_docs(&docs)
                .backend(CoordinatorBackend::Chat)
                .chat(&chat_ctx)
                .build(),
        )
        .await
        .unwrap();
        let service = started.chat_service.unwrap();

        // Wait for reducer to observe the S16 prompt failure and transition phase -> Failed.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let fetched = service.fetch(0).await.unwrap();
            if matches!(fetched.state.phase, CoordinatorChatConnectionPhase::Failed { .. }) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "S16 error did not move phase to Failed"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(matches!(
            inspect_chat_health(&service).await,
            ChatHealth::Unhealthy { .. }
        ));

        // Supervisor pass sees pane_dead == "0" (live adapter) but unhealthy chat service,
        // kills the old session by token, and recreates a fresh chat generation.
        let mut supervisor_ctx = chat_ctx.clone();
        supervisor_ctx.live_service = Some(service);
        let outcome = restart_if_dead_with_chat(
            &CoordinatorSpawn::builder()
                .work_db(&db)
                .tmux(&tmux)
                .create_tmux(&tmux)
                .model("opus")
                .working_directory(&session_dir)
                .version_probe(&NoneProbe)
                .design_docs(&docs)
                .backend(CoordinatorBackend::Chat)
                .chat(&supervisor_ctx)
                .build(),
            0,
        )
        .await
        .unwrap();
        match outcome {
            CoordinatorSupervisorOutcome::Recreated(recreated) => {
                assert_ne!(recreated.record.spawn_token, started.record.spawn_token);
                assert_eq!(recreated.record.backend, CoordinatorBackend::Chat);
                assert_ne!(recreated.record.chat_generation_id, started.record.chat_generation_id);
                recreated.chat_service.unwrap().shutdown().await;
            }
            other => panic!("expected Recreated after S16 failure, got {other:?}"),
        }
        // Verify the old live pane was killed by token before new-session.
        assert!(
            fake_tmux
                .calls()
                .iter()
                .any(|call| call.get(2).map(String::as_str) == Some("if-shell")),
            "supervisor must kill the live adapter pane by token on S16 failure"
        );
    }

    #[tokio::test]
    async fn preflight_failure_errors_without_touching_tmux_or_falling_back_to_terminal() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("boss-session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
        let fake_tmux = Arc::new(ChatFakeTmux::new(vec![], None, "0"));
        let tmux =
            Tmux::with_runner_and_socket("/usr/bin/tmux", fake_tmux.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
        let docs = design_docs_for_test(temp.path());

        let chat_ctx = ChatLaunchContext::builder()
            .preflight_override(Arc::new(StaticPreflight(Err(
                "ACP adapter `claude-agent-acp` not found".to_owned(),
            ))))
            .build();

        let err = ensure_for_attach_with_chat(
            &CoordinatorSpawn::builder()
                .work_db(&db)
                .tmux(&tmux)
                .create_tmux(&tmux)
                .model("opus")
                .working_directory(&session_dir)
                .version_probe(&NoneProbe)
                .design_docs(&docs)
                .backend(CoordinatorBackend::Chat)
                .chat(&chat_ctx)
                .build(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("claude-agent-acp"), "{err:#}");
        assert!(
            fake_tmux.calls().is_empty(),
            "preflight failure must never spawn a terminal fallback"
        );
        assert!(db.coordinator_tmux_record().unwrap().is_none());
    }
}
