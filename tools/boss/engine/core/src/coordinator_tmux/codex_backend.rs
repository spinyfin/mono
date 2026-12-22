//! The optional coordinator's qualified Codex runtime. Transport, journalling,
//! permissions and handoff delivery remain owned by the existing chat host.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use boss_codex_auth::{AdoptOutcome, AuthFingerprint, AuthIsolationPolicy, AuthSnapshot, CodexAuthError};
use boss_engine_coordinator_chat::service::HostFrame;
use boss_engine_coordinator_chat::{ConversationReducer, CredentialRedactor, GenerationStore, HostEndpoint};
use boss_tmux::Tmux;
use serde_json::{Value, json};

use super::{chat_backend as chat, codex_policy};
use crate::work::{CoordinatorDriver, CoordinatorTmuxRecord};

/// Sidecar next to `codex-home/` that survives an engine restart. It stores
/// only the source path and provision fingerprint — never credential bytes.
const AUTH_PROVISION_FILE: &str = "codex-auth-provision.json";

/// Explicit paths let isolated fixtures use the same provisioning and host path.
#[derive(Clone, Debug)]
pub struct CodexRuntimePaths {
    pub host: PathBuf,
    pub adapter: PathBuf,
    pub cli: PathBuf,
    pub auth_source: PathBuf,
}

pub(super) struct PreparedCodex {
    paths: CodexRuntimePaths,
    home: PathBuf,
    pub version: String,
    pub policy: codex_policy::CodexLaunchPolicy,
}

pub use boss_engine_coordinator_chat::reducer::is_codex_agent;

pub(super) fn validate_selection(driver: CoordinatorDriver, ctx: Option<&chat::ChatLaunchContext>) -> Result<()> {
    ensure!(
        driver != CoordinatorDriver::Codex || ctx.is_some_and(|ctx| ctx.codex_enabled),
        "Codex coordinator requires the coordinator_codex engine flag"
    );
    Ok(())
}

fn resolve_runtime_paths(ctx: Option<&chat::ChatLaunchContext>) -> Result<CodexRuntimePaths> {
    match ctx.and_then(|ctx| ctx.codex_runtime.clone()) {
        Some(paths) => Ok(paths),
        None => Ok(CodexRuntimePaths {
            host: boss_engine_worker_bin::resolve_boss_agent_host_from_process()
                .ok_or_else(|| anyhow!("packaged boss-agent-host is missing"))?,
            adapter: boss_engine_worker_bin::resolve_codex_agent_acp_from_process()
                .ok_or_else(|| anyhow!("packaged Codex ACP adapter is missing"))?,
            cli: boss_engine_worker_bin::resolve_codex_cli_from_process()
                .ok_or_else(|| anyhow!("packaged coordinator codex-cli is missing"))?,
            auth_source: boss_codex_auth::resolve_operator_auth_path(),
        }),
    }
}

async fn probe_cli_version(cli: &Path) -> Result<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(cli)
            .arg("--version")
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(
        output.status.success(),
        "packaged codex-cli version probe failed: {}",
        output.status
    );
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .last()
        .filter(|version| chat::parse_semver(version).is_some())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("packaged codex-cli returned an invalid version"))
}

/// Non-destructive preflight run before disturbing a running Claude session
/// during a driver switch. Validates the `coordinator_codex` flag, packaged
/// binaries, `AGENTS.md`, `codex-cli --version`, and operator Codex OAuth
/// readiness (by snapshotting into a throwaway private directory without
/// mutating the source auth file or creating a generation).
pub(super) async fn preflight_target(cwd: &Path, ctx: Option<&chat::ChatLaunchContext>) -> Result<()> {
    validate_selection(CoordinatorDriver::Codex, ctx)?;
    let paths = resolve_runtime_paths(ctx)?;
    for (path, label) in [
        (&paths.host, "boss-agent-host"),
        (&paths.adapter, "codex-acp"),
        (&paths.cli, "codex-cli"),
    ] {
        chat::ensure_executable(path, label)?;
    }
    ensure!(
        cwd.join("AGENTS.md").is_file(),
        "Codex coordinator instructions AGENTS.md are not prepared"
    );
    let _ = probe_cli_version(&paths.cli).await?;
    let auth_source = paths.auth_source.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let scratch = tempfile::tempdir().context("creating temporary Codex preflight directory")?;
        fs::set_permissions(scratch.path(), fs::Permissions::from_mode(0o700))?;
        let _ = boss_codex_auth::snapshot_auth_into_codex_home(&auth_source, scratch.path())
            .map_err(classify_snapshot_error)?;
        Ok(())
    })
    .await??;
    Ok(())
}

pub(super) async fn prepare(
    cwd: &Path,
    generation: &Path,
    ctx: Option<&chat::ChatLaunchContext>,
) -> Result<PreparedCodex> {
    let paths = resolve_runtime_paths(ctx)?;
    for (path, label) in [
        (&paths.host, "boss-agent-host"),
        (&paths.adapter, "codex-acp"),
        (&paths.cli, "codex-cli"),
    ] {
        chat::ensure_executable(path, label)?;
    }
    ensure!(
        cwd.join("AGENTS.md").is_file(),
        "Codex coordinator instructions AGENTS.md are not prepared"
    );
    let version = probe_cli_version(&paths.cli).await?;
    let home = generation.join("codex-home");
    fs::create_dir(&home).context("creating isolated coordinator CODEX_HOME")?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    let policy = codex_policy::CodexLaunchPolicy::from_enabled(ctx.is_some_and(|ctx| ctx.codex_routine_access));
    let provision_paths = paths.clone();
    let provision_home = home.clone();
    let provision_generation = generation.to_path_buf();
    let cwd = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let snapshot = boss_codex_auth::snapshot_auth_into_codex_home(&provision_paths.auth_source, &provision_home)
            .map_err(classify_snapshot_error)?;
        persist_auth_provision(&provision_generation, &snapshot)?;
        let observer = boss_engine_codex_hook_trust::CodexAppServerObserver::new(provision_paths.cli);
        codex_policy::materialize_coordinator_codex_home(&provision_home, &cwd, &observer, policy)?;
        Ok(())
    })
    .await??;
    Ok(PreparedCodex {
        paths,
        home,
        version,
        policy,
    })
}

impl PreparedCodex {
    pub(super) fn launch_command(&self, socket: &Path, journal: &Path) -> String {
        let quote = |path: &Path| boss_ssh_transport::shell_quote(&path.display().to_string());
        let env = codex_policy::coordinator_codex_launch_env(self.policy)
            .into_iter()
            .map(|(key, value)| format!("{key}={}", boss_ssh_transport::shell_quote(&value)))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "{}unset OPENAI_API_KEY CODEX_API_KEY; export CODEX_HOME={} CODEX_PATH={} {}; exec {} --socket {} --journal {} -- {}",
            crate::runner::pane_spawn::path_prepend_clause("BOSS_BIN_DIR"),
            quote(&self.home),
            quote(&self.paths.cli),
            env,
            quote(&self.paths.host),
            quote(socket),
            quote(journal),
            quote(&self.paths.adapter),
        )
    }
}

/// The packaged patch preserves native child rows without blocking root turns.
/// Claude's backgroundSubagents contract is intentionally independent.
pub fn initialize_request(id: i64) -> Value {
    let mut request = chat::build_initialize_request(id);
    request["params"]["clientCapabilities"]["_meta"]["jetbrains"]["air"]["capabilities"] =
        json!(["asyncTasks", "nativeSubagentSessions"]);
    request
}

pub fn validate_initialize(result: &Value) -> Result<()> {
    ensure!(result["protocolVersion"] == 1, "Codex ACP protocol version must be 1");
    ensure!(
        is_codex_agent(result.pointer("/agentInfo/name").and_then(Value::as_str)),
        "Codex route received a different adapter identity"
    );
    let version = result
        .pointer("/agentInfo/version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // Stock 2.14.1 holds native child sessions open. Qualified patches preserve
    // asynchronous children; boss.2 adds launch modes and boss.3 cancellation provenance.
    ensure!(
        matches!(version, "2.14.1-boss.1" | "2.14.1-boss.2" | "2.14.1-boss.3"),
        "Codex coordinator requires qualified adapter 2.14.1-boss.1, 2.14.1-boss.2 or 2.14.1-boss.3 (got {version})"
    );
    let caps = result
        .pointer("/_meta/jetbrains/air/capabilities")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Codex adapter is missing AIR capabilities"))?;
    for required in ["asyncTasks", "nativeSubagentSessions", "codexHooks"] {
        ensure!(
            caps.iter().any(|cap| cap.as_str() == Some(required)),
            "Codex adapter is missing capability {required}"
        );
    }
    ensure!(
        result.pointer("/agentCapabilities/sessionCapabilities/close").is_some(),
        "Codex adapter must support session/close"
    );
    ensure!(
        result
            .pointer("/agentCapabilities/promptCapabilities/image")
            .and_then(Value::as_bool)
            == Some(true),
        "Codex adapter must support image prompts"
    );
    Ok(())
}

pub(super) async fn initialize(
    endpoint: &HostEndpoint,
    cwd: &Path,
    model_and_effort: (&str, Option<&str>),
    timeout: Duration,
    policy: codex_policy::CodexLaunchPolicy,
) -> Result<()> {
    let mode = policy.mode();
    let (model, effort) = model_and_effort;
    let deadline = Instant::now() + timeout;
    let mut connection = chat::connect_for_setup(endpoint, deadline).await?;
    chat::drain_until_takeover(&mut connection, deadline).await?;
    let mut unauthenticated = false;
    let result: Result<()> = async {
        let initialized = chat::send_setup_rpc(
            &mut connection,
            1,
            &initialize_request(1),
            deadline,
            &mut unauthenticated,
        )
        .await
        .context("Codex ACP initialize")?;
        validate_initialize(&initialized)?;
        let new_request = json!({"jsonrpc":"2.0", "id":2, "method":"session/new",
            "params":{"cwd":cwd, "mcpServers":[]}});
        let session = chat::send_setup_rpc(&mut connection, 2, &new_request, deadline, &mut unauthenticated)
            .await
            .context("Codex ACP session/new")?;
        let session_id = session["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow!("Codex session/new has no sessionId"))?;
        ensure!(
            session
                .pointer("/modes/availableModes")
                .and_then(Value::as_array)
                .is_some_and(|modes| modes.iter().any(|available| available["id"] == mode)),
            "Codex adapter does not offer the selected coordinator mode {mode}"
        );
        chat::send_setup_rpc(
            &mut connection,
            3,
            &chat::build_set_model_request(3, session_id, model),
            deadline,
            &mut unauthenticated,
        )
        .await
        .with_context(|| format!("Codex ACP selecting model {model}"))?;
        chat::send_setup_rpc(
            &mut connection,
            4,
            &chat::build_set_mode_request(4, session_id, mode),
            deadline,
            &mut unauthenticated,
        )
        .await
        .with_context(|| format!("Codex ACP selecting {mode} mode"))?;
        if let Some(effort) = effort {
            let mut request = chat::build_set_model_request(5, session_id, effort);
            request["params"]["configId"] = json!("reasoning_effort");
            chat::send_setup_rpc(&mut connection, 5, &request, deadline, &mut unauthenticated)
                .await
                .context("Codex ACP selecting reasoning effort")?;
        }
        ensure!(!unauthenticated, "Codex login required");
        Ok(())
    }
    .await;
    result.map_err(|error| {
        if let Some(login) = error.downcast_ref::<chat::LoginRequired>() {
            anyhow!(CodexLoginRequired(login.0.clone()))
        } else if unauthenticated {
            anyhow!(CodexLoginRequired("adapter reported unauthenticated status".to_owned()))
        } else {
            error
        }
    })
}

#[derive(Debug)]
pub(super) struct CodexLoginRequired(String);
impl std::fmt::Display for CodexLoginRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Codex login required: {}", self.0)
    }
}
impl std::error::Error for CodexLoginRequired {}

fn classify_snapshot_error(error: CodexAuthError) -> anyhow::Error {
    match error {
        CodexAuthError::SourceMissing { .. } | CodexAuthError::InvalidAuthShape { .. } => {
            anyhow!(CodexLoginRequired(error.to_string()))
        }
        other => anyhow!(other),
    }
}

fn persist_auth_provision(generation_dir: &Path, snapshot: &AuthSnapshot) -> Result<()> {
    let path = generation_dir.join(AUTH_PROVISION_FILE);
    let body = json!({
        "source_path": snapshot.source_path,
        "fingerprint": snapshot.fingerprint.as_str(),
    });
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(body.to_string().as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    file.sync_all().with_context(|| format!("syncing {}", path.display()))?;
    Ok(())
}

fn read_auth_provision(generation_dir: &Path) -> Result<Option<AuthSnapshot>> {
    let path = generation_dir.join(AUTH_PROVISION_FILE);
    match fs::read_to_string(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        Ok(body) => {
            let value: Value = serde_json::from_str(&body).with_context(|| format!("parsing {}", path.display()))?;
            let source_path = value
                .get("source_path")
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| anyhow!("{} is missing source_path", path.display()))?;
            let fingerprint = value
                .get("fingerprint")
                .and_then(Value::as_str)
                .filter(|fingerprint| !fingerprint.is_empty())
                .ok_or_else(|| anyhow!("{} is missing fingerprint", path.display()))?;
            let home = generation_dir.join("codex-home");
            Ok(Some(AuthSnapshot {
                auth_path: home.join(boss_codex_auth::AUTH_JSON_NAME),
                fingerprint: AuthFingerprint::from_stored(fingerprint),
                source_path,
                policy: AuthIsolationPolicy::SnapshotWithRefreshAdoption,
            }))
        }
    }
}

fn remove_generation_auth_copy(home: &Path) {
    let auth_path = home.join(boss_codex_auth::AUTH_JSON_NAME);
    match fs::remove_file(&auth_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(
                path = %auth_path.display(),
                error = %error,
                "failed to delete coordinator Codex auth copy after adoption"
            );
        }
    }
}

/// Adopt a mid-generation OAuth refresh back into the source auth file, then
/// delete the generation's credential copy. Missing provision metadata is a
/// no-op so older generations remain adoptable as live sessions.
pub(super) fn adopt_generation_auth(generation_dir: &Path) -> Result<Option<AdoptOutcome>> {
    let Some(snapshot) = read_auth_provision(generation_dir)? else {
        return Ok(None);
    };
    let home = generation_dir.join("codex-home");
    match boss_codex_auth::adopt_refresh_if_newer(&snapshot, &home) {
        Ok(outcome) => {
            tracing::info!(
                generation = %generation_dir.display(),
                ?outcome,
                "codex auth: coordinator generation adopt finished"
            );
            if !matches!(outcome, AdoptOutcome::RunAuthMissing) {
                remove_generation_auth_copy(&home);
            }
            Ok(Some(outcome))
        }
        Err(error) => {
            tracing::warn!(
                generation = %generation_dir.display(),
                error = %error,
                "codex auth: coordinator generation adopt failed; leaving home for retry"
            );
            Ok(None)
        }
    }
}

/// Best-effort refresh adoption for a recorded Codex generation after its
/// runtime has stopped and before a replacement is provisioned.
pub(super) fn adopt_recorded_generation_auth(
    tmux: &Tmux,
    record: &CoordinatorTmuxRecord,
    ctx: Option<&chat::ChatLaunchContext>,
) {
    if record.driver != CoordinatorDriver::Codex {
        return;
    }
    let Some(generation_id) = record.chat_generation_id.as_deref().filter(|id| !id.is_empty()) else {
        return;
    };
    let Ok(store_root) = chat::resolve_generation_store_root(tmux, ctx) else {
        return;
    };
    let Ok(generation) = GenerationStore::new(store_root).open(generation_id) else {
        return;
    };
    if let Err(error) = adopt_generation_auth(generation.dir()) {
        tracing::warn!(
            generation = generation_id,
            error = %format!("{error:#}"),
            "codex auth: could not read coordinator generation provision metadata"
        );
    }
}

/// Called only for a session replacement, after detaching ChatService. An
/// engine disconnect deliberately leaves the host and session running.
pub(super) async fn close_session(
    tmux: &Tmux,
    record: &CoordinatorTmuxRecord,
    ctx: Option<&chat::ChatLaunchContext>,
) -> Result<()> {
    let endpoint = HostEndpoint {
        socket_path: chat::resolve_host_socket_path(tmux, ctx)?,
        peer_pid: super::pane_pid(tmux, record).await?,
    };
    close_endpoint(&endpoint).await
}

pub(super) async fn close_endpoint(endpoint: &HostEndpoint) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut connection = chat::connect_for_setup(endpoint, deadline).await?;
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    loop {
        let frames = tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            connection.read_frames(),
        )
        .await??;
        let mut caught_up = false;
        for frame in frames {
            match frame {
                HostFrame::Record(record) => {
                    reducer.apply_record(&record);
                }
                HostFrame::TakeoverBoundary => caught_up = true,
            }
        }
        if caught_up {
            break;
        }
    }
    if !is_codex_agent(reducer.state().agent_name.as_deref()) {
        bail!("refusing Codex teardown for a different adapter");
    }
    let session_id = reducer
        .state()
        .session_id
        .as_deref()
        .ok_or_else(|| anyhow!("Codex session was not established"))?;
    let id = reducer
        .highest_numeric_client_request_id()
        .unwrap_or(0)
        .checked_add(1)
        .filter(|id| *id <= 9_007_199_254_740_991)
        .ok_or_else(|| anyhow!("Codex request id exceeds JSON's exact integer range"))?;
    let request = json!({"jsonrpc":"2.0", "id":id, "method":"session/close", "params":{"sessionId":session_id}});
    chat::send_setup_rpc(&mut connection, id, &request, deadline, &mut false).await?;
    Ok(())
}

#[cfg(test)]
#[path = "codex_backend_tests.rs"]
mod tests;
