//! The `HostAdapter` trait, `LocalHostAdapter`, and `SshHostAdapter`.
//!
//! Phase 2 introduced `HostAdapter` as the single abstraction that
//! unifies workspace lifecycle (cube lease/release/heartbeat) and
//! worker spawn across local and (Phase 3+) SSH-remote hosts. Phase 3
//! adds `SshHostAdapter`: workspace-lifecycle operations shell out to
//! `ssh <target> cube ... --json` over a persistent `ControlMaster`
//! connection, and the wrapper-distribution path keeps
//! `~/.boss-remote/bin/boss-remote-run` current on every host.
//!
//! `spawn_worker` for the SSH adapter is fully wired (dispatch-stack
//! PR 2): it ensures the wrapper is current, composes the worker prompt
//! via the shared `runner::compose_worker_spawn`, ships the worker's
//! `.claude` hook settings + initial prompt to the remote, opens the
//! reverse events-socket forward, and launches the detached worker — then
//! returns `WorkerPaneAlive` so `completion::on_stop` drives the in_review /
//! PR-URL transition over the forwarded socket. Coordinator host-selection
//! / routing (PR 3) and live-status + transcript readback (PR 4) build on
//! top. The trait stays stable across local and remote.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use boss_engine_recovery::execution_bookmark::{self, ExecutionBookmark, Jj, LocalJj, WorkspaceTipSource};
use tokio::sync::Mutex;

use crate::config::RuntimeConfig;
use crate::host_registry::Host;
use crate::hub_spawn::REMOTE_BOSS_EVENT_BIN;
use crate::remote_wrapper::remote_wrapper_path;
use crate::runner::{ComposedWorkerSpawn, WorkerSpawnOpts, compose_worker_spawn, work_item_name};
use crate::ssh_spawn::{
    REASON_WORKER_LAUNCH_FAILED, RemoteSpawnPlan, SshExec, perform_remote_launch, reap_failed_remote_turn,
    remote_events_socket_path,
};
use crate::ssh_transport::{SshOutput, SshTransport};
use crate::work::{WorkDb, WorkExecution, WorkItem};
use crate::worker_setup::WorkerSetupInput;
use crate::wrapper_distribution::{WrapperPushLocks, WrapperPushOutcome, ensure_wrapper_current};
use boss_execution_contracts::CubeClient;
use boss_execution_contracts::{ExecutionRunner, RunOutcome, RunWaitState};
use boss_host_execution::types::{
    CubeChangeHandle, CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease, CubeWorkspaceStatus,
};

/// Remote dir (under `$HOME`) that holds rendered worker `--settings`
/// files. Outside any workspace tree so the worker's `jj`/`git` never
/// sees them — the same invariant the local runner keeps by writing
/// settings under the system temp dir.
const REMOTE_SETTINGS_DIR: &str = ".boss-remote/settings";

/// Prints `EMPTY`, `OCCUPIED` or `UNKNOWN` for "does any process owned by the
/// current user have its cwd in `$1`". Only the user's own processes are
/// scanned (another user's cwd is unreadable and cannot be a workspace
/// occupant); an unreadable same-user process, or an unavailable probe tool,
/// is `UNKNOWN`. A workspace directory that does not exist is `EMPTY`.
///
/// A process that exits while it is being scanned is not an unreadable one.
/// Its cwd stops resolving as soon as it starts to exit, and its `/proc` entry
/// disappears when its parent reaps it, so "the cwd did not resolve" has to be
/// followed by a check that the process is still there and still running.
/// `leaving` makes that check from one read of `/proc/<pid>/stat` by the shell
/// itself. The earlier form ran `grep` on `status` after an existence test: a
/// process reaped between the two made `grep` fail, which read as "not a
/// zombie", and a host with ordinary process churn reported `UNKNOWN` for an
/// empty workspace.
///
/// `$2` replaces `/proc` as the directory to scan. Callers never pass it; the
/// tests do, to put processes in states a real one holds for microseconds.
const REMOTE_OCCUPANCY_SCRIPT: &str = r#"
ws="$1"
proc="${2:-/proc}"
if [ ! -e "$ws" ] && [ ! -L "$ws" ]; then echo EMPTY; exit 0; fi
ws=$(cd "$ws" 2>/dev/null && pwd -P) || { echo UNKNOWN; exit 0; }
inside() { case "$1" in "$ws"|"$ws"/*) return 0;; esac; return 1; }
# leaving <proc dir>: succeeds when the process can no longer hold a cwd. It is
# gone (stat cannot be read), a zombie or dead (state Z or X), or exiting
# (PF_EXITING, 0x4 in the flags field, set before the cwd is released).
# After "pid (comm) " the fields are state ppid pgrp session tty tpgid flags;
# comm may itself contain ") ", so everything up to the last one is dropped.
# A stat line that does not parse is not proof, and fails.
leaving() {
  { read -r st < "$1/stat"; } 2>/dev/null || return 0
  st=${st##*") "}
  set -- $st
  case "$1" in Z|X) return 0;; esac
  case "$7" in ''|*[!0-9]*) return 1;; esac
  [ $(( $7 & 4 )) -ne 0 ]
}
if [ -d "$proc/self" ]; then
  unknown=0
  for p in "$proc"/[0-9]*; do
    [ -O "$p" ] || continue
    if c=$(readlink "$p/cwd" 2>/dev/null); then
      if inside "$c"; then echo OCCUPIED; exit 0; fi
    elif ! leaving "$p"; then
      # Same-uid unreadable cwd (sandbox init, non-dumpable helper). Keep
      # scanning: an occupant later in /proc still makes this OCCUPIED, matching
      # the local ProcessSnapshot probe. UNKNOWN only if nothing was inside.
      unknown=1
    fi
  done
  if [ "$unknown" -eq 1 ]; then echo UNKNOWN; else echo EMPTY; fi
else
  out=$(lsof -a -u "$(id -u)" -d cwd -Fn 2>/dev/null) || { echo UNKNOWN; exit 0; }
  if printf '%s
' "$out" | awk -v ws="$ws" 'index($0, "n" ws) == 1 { r = substr($0, length(ws) + 2, 1); if (r == "" || r == "/") f = 1 } END { exit !f }'; then
    echo OCCUPIED
  else
    echo EMPTY
  fi
fi
"#;

#[async_trait]
impl Jj for SshHostAdapter {
    async fn workspace_exists(&self, workspace: &Path) -> Result<bool> {
        let output = self
            .transport
            .run(&["test", "-d", workspace.to_str().context("workspace path is not UTF-8")?])
            .await?;
        if output.success() {
            Ok(true)
        } else {
            anyhow::ensure!(
                output.status == 1 && output.stderr.trim().is_empty(),
                "remote workspace probe failed: {}",
                output.stderr
            );
            Ok(false)
        }
    }

    async fn run(&self, repo: &Path, args: &[&str]) -> Result<String> {
        let path = repo.to_str().context("shared repo path is not UTF-8")?;
        let version = *self
            .jj_version
            .get_or_try_init(|| async {
                let probe = self
                    .transport
                    .run_within(&["jj", "--version"], Duration::from_secs(60))
                    .await?;
                anyhow::ensure!(probe.success(), "remote jj --version failed: {}", probe.stderr);
                git_utils::jj_compat::Version::parse(probe.stdout.trim()).map_err(anyhow::Error::msg)
            })
            .await?;
        let compatible =
            git_utils::jj_compat::arguments(version, &args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        let mut command = vec!["jj", "--no-pager", "-R", path];
        command.extend(compatible.iter().map(String::as_str));
        let output = self.transport.run_within(&command, Duration::from_secs(60)).await?;
        anyhow::ensure!(
            output.success(),
            "remote jj recovery failed on {}: {}",
            self.transport.host_id,
            output.stderr
        );
        Ok(if args.contains(&"interdiff") && args.contains(&"--git") {
            git_utils::jj_compat::interdiff_files(version, &output.stdout).to_owned()
        } else {
            output.stdout
        })
    }

    async fn shared_repo(&self, workspace: &Path) -> Result<PathBuf> {
        let pointer = workspace.join(".jj/repo");
        let pointer = pointer.to_str().context("workspace path is not UTF-8")?;
        let output = self.transport.run(&["cat", pointer]).await?;
        anyhow::ensure!(
            output.success(),
            "cannot read shared jj store pointer on {}: {}",
            self.transport.host_id,
            output.stderr
        );
        execution_bookmark::shared_repo_from_pointer(workspace, &output.stdout)
    }
}

/// Paths for engine-owned files in a remote driver's workspace config
/// directory. Per-run input is staged below it and excluded by the ignore file.
fn remote_driver_config_paths(workspace: &str, descriptor: &crate::driver::DriverDescriptor) -> (String, String) {
    let directory = format!("{workspace}/{}", descriptor.config_dir);
    let gitignore = format!("{directory}/.gitignore");
    (directory, gitignore)
}

#[cfg(test)]
pub(crate) use boss_host_execution::recovery_pr::closed_recovery_pr_error;

#[cfg(test)]
pub use boss_execution_contracts::{CollectOutcome, HostAdapter};
#[cfg(not(test))]
use boss_execution_contracts::{CollectOutcome, HostAdapter};

/// How much of a dead remote worker's `worker.log` to pull. The interesting
/// content is a startup failure — an auth error, a missing binary, a config
/// rejection — which lands in the first few lines and is also the last thing
/// in the file when the worker dies immediately. 4 KiB comfortably covers
/// that while staying small enough to embed in an attention item's body.
pub const WORKER_LOG_TAIL_BYTES: u64 = 4096;

/// Absolute path of the remote worker log the wrapper tees stdout/stderr to
/// (`<workspace>/.boss/worker.log`). Shared by every consumer that pulls or
/// cites that file so relocating it is a one-line change.
pub fn remote_worker_log_path(workspace_path: &str) -> String {
    format!("{}/.boss/worker.log", workspace_path.trim_end_matches('/'))
}

/// Absolute path of the remote worker PID file the wrapper publishes before
/// the stderr handshake (`<workspace>/.boss/worker.pid`).
pub fn remote_worker_pid_path(workspace_path: &str) -> String {
    format!("{}/.boss/worker.pid", workspace_path.trim_end_matches('/'))
}

// ── LocalHostAdapter ──────────────────────────────────────────────────────────

/// Local-host adapter: delegates workspace lifecycle to `CubeClient`
/// and worker spawn to `ExecutionRunner`. This is the only adapter
/// in Phase 2; it preserves existing local behavior exactly.
pub struct LocalHostAdapter {
    cube_client: Arc<dyn CubeClient>,
    execution_runner: Arc<dyn ExecutionRunner>,
}

impl LocalHostAdapter {
    pub fn new(cube_client: Arc<dyn CubeClient>, execution_runner: Arc<dyn ExecutionRunner>) -> Self {
        Self {
            cube_client,
            execution_runner,
        }
    }
}

#[async_trait]
impl HostAdapter for LocalHostAdapter {
    async fn recovery_pr_base(&self, origin: &str, pr: u64) -> Result<String> {
        self.cube_client.recovery_pr_base(origin, pr).await
    }

    async fn create_execution_bookmark(
        &self,
        workspace: &Path,
        execution_id: &str,
        predecessor: Option<&ExecutionBookmark>,
        inherited_base: Option<&str>,
    ) -> Result<ExecutionBookmark> {
        self.cube_client
            .create_execution_bookmark(workspace, execution_id, predecessor, inherited_base)
            .await
    }

    async fn confirm_workspace_recovery(
        &self,
        record: &ExecutionBookmark,
        workspace: &Path,
        recorded: Option<&execution_bookmark::PreservedTip>,
        since_unix: Option<i64>,
    ) -> anyhow::Result<execution_bookmark::PreserveOutcome> {
        self.confirm_workspace_recovery_from(record, workspace, recorded, since_unix, WorkspaceTipSource::Live)
            .await
    }

    async fn confirm_workspace_recovery_from(
        &self,
        record: &ExecutionBookmark,
        workspace: &Path,
        recorded: Option<&execution_bookmark::PreservedTip>,
        since_unix: Option<i64>,
        tip_source: WorkspaceTipSource,
    ) -> anyhow::Result<execution_bookmark::PreserveOutcome> {
        if record.host_id != self.host_id() {
            return Err(execution_bookmark::pointer_integrity_error("recovery host mismatch"));
        }
        execution_bookmark::preserve_from(&LocalJj, record, workspace, recorded, since_unix, tip_source).await
    }
    async fn restore_preserved_work(
        &self,
        record: &ExecutionBookmark,
        workspace: &Path,
        recorded: Option<&execution_bookmark::PreservedTip>,
    ) -> Result<Option<execution_bookmark::RestoreReport>> {
        if record.host_id != self.host_id() {
            return Err(execution_bookmark::pointer_integrity_error(
                "preserved work belongs to another host",
            ));
        }
        execution_bookmark::restore_preserved(&LocalJj, record, workspace, recorded).await
    }

    async fn preserved_work_unpublished(
        &self,
        record: &ExecutionBookmark,
        recorded: &execution_bookmark::PreservedTip,
    ) -> Result<bool> {
        if record.host_id != self.host_id() {
            return Err(execution_bookmark::pointer_integrity_error(
                "preserved work belongs to another host",
            ));
        }
        execution_bookmark::preserved_work_unpublished(&LocalJj, record, recorded).await
    }

    async fn forget_preserved_references(
        &self,
        record: &ExecutionBookmark,
        scope: execution_bookmark::PreservedScope,
    ) -> Result<Vec<String>> {
        if record.host_id != self.host_id() {
            return Err(execution_bookmark::pointer_integrity_error(
                "preserved work belongs to another host",
            ));
        }
        execution_bookmark::forget_preserved_references(&LocalJj, record, scope).await
    }

    async fn positioned_parent(&self, workspace: &Path) -> Result<String> {
        self.cube_client.positioned_parent(workspace).await
    }
    async fn start_fresh_workspace(&self, workspace: &Path) -> Result<String> {
        execution_bookmark::start_fresh(&LocalJj, workspace).await
    }
    fn host_id(&self) -> &str {
        "local"
    }

    async fn ensure_repo(&self, origin: &str) -> Result<CubeRepoHandle> {
        self.cube_client.ensure_repo(origin).await
    }

    async fn lease_workspace(
        &self,
        repo_id: &str,
        task: &str,
        prefer_workspace_id: Option<&str>,
        allow_dirty: bool,
        exclude_workspace_ids: &[&str],
    ) -> Result<CubeWorkspaceLease> {
        self.cube_client
            .lease_workspace(repo_id, task, prefer_workspace_id, allow_dirty, exclude_workspace_ids)
            .await
    }

    async fn create_change(&self, workspace_path: &Path, title: &str) -> Result<CubeChangeHandle> {
        self.cube_client.create_change(workspace_path, title).await
    }

    async fn goto_workspace(&self, workspace_path: &Path, pr: u64) -> Result<()> {
        self.cube_client.goto_workspace(workspace_path, pr).await
    }

    async fn goto_workspace_revision(&self, workspace_path: &Path, sha: &str) -> Result<()> {
        self.cube_client.goto_workspace_revision(workspace_path, sha).await
    }

    async fn release_workspace(&self, lease_id: &str) -> Result<()> {
        self.cube_client.release_workspace(lease_id).await
    }

    async fn release_workspace_with_reset(&self, lease_id: &str) -> Result<()> {
        self.cube_client.release_workspace_with_reset(lease_id).await
    }

    async fn heartbeat_lease(&self, lease_id: &str, ttl_seconds: Option<u64>) -> Result<()> {
        self.cube_client.heartbeat_lease(lease_id, ttl_seconds).await
    }

    async fn force_release_lease(&self, lease_id: &str, reason: Option<&str>) -> Result<()> {
        self.cube_client.force_release_lease(lease_id, reason).await
    }

    async fn workspace_status(&self, workspace_path: &Path) -> Result<CubeWorkspaceStatus> {
        self.cube_client.workspace_status(workspace_path).await
    }

    async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
        self.cube_client.list_workspaces().await
    }

    async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
        self.cube_client.list_repos().await
    }

    async fn cleanup_legacy_store(
        &self,
        repo: &Path,
        published_heads: &[String],
    ) -> Result<execution_bookmark::LegacyCleanupReport> {
        execution_bookmark::cleanup_legacy_store(&LocalJj, repo, published_heads).await
    }

    async fn gc_cube_repo(&self, repo_id: &str) -> Result<()> {
        self.cube_client.gc_repo(repo_id).await
    }

    fn command_repr(&self, args: &[&str]) -> Option<(String, String)> {
        self.cube_client.command_repr(args)
    }

    async fn spawn_worker(
        &self,
        worker_id: &str,
        execution: &WorkExecution,
        work_item: &WorkItem,
        workspace_path: &Path,
        cube_change_id: Option<&str>,
    ) -> Result<RunOutcome> {
        self.execution_runner
            .run_execution(worker_id, execution, work_item, workspace_path, cube_change_id)
            .await
    }
}

// ── SshHostAdapter ────────────────────────────────────────────────────────────

/// SSH-reachable remote host adapter. Owns one [`SshTransport`] per
/// host and runs cube subcommands as `ssh <target> cube …` over the
/// persistent `ControlMaster` connection.
///
/// Workspace-lifecycle operations parse the same `cube … --json`
/// payloads as the local `CommandCubeClient`. `spawn_worker` ensures the
/// wrapper is current, composes the worker prompt via the shared path,
/// ships the worker's `.claude` settings + initial prompt to the remote,
/// opens the reverse events-socket forward, and launches the detached
/// remote worker — returning `WorkerPaneAlive` so `completion::on_stop`
/// drives the in_review / PR-URL transition over the forwarded socket.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct SshHostAdapter {
    #[builder(skip)]
    jj_version: tokio::sync::OnceCell<git_utils::jj_compat::Version>,
    transport: SshTransport,
    push_locks: WrapperPushLocks,
    /// Backing store for the shared prompt-composition path
    /// (`compose_worker_spawn`): parent-project / conflict / CI-attempt
    /// lookups, effort + model resolution.
    work_db: Arc<WorkDb>,
    /// Engine runtime config, injected for parity with `PaneSpawnRunner`
    /// and the dispatch-stack DI contract. The spawn path reads
    /// `work.max_review_embed_diff_lines` from it when building the
    /// remote spawn options, so remote review prompts embed diffs under
    /// the same size cap as local ones.
    cfg: Arc<RuntimeConfig>,
    /// Mirrors the local pane spawner's `workers.non_opus_permission_mode`
    /// setting so remote Claude argv has identical permission semantics.
    non_opus_auto_mode: bool,
    /// Absolute path of the engine's LOCAL events socket — the target of
    /// the reverse `ssh -R <remote sock>:<this>` forward, so the remote
    /// worker's hook events tunnel back to the same socket local workers
    /// write to.
    events_socket_path: PathBuf,
    /// Same live-state registry the local spawn path keys turn-start on.
    /// Remote hooks record `has_driver_signal_for_run` here after
    /// `register_remote_worker_slot`; `None` in unit tests that never
    /// stand up the registry.
    live_worker_states: Option<Arc<crate::live_worker_state::LiveWorkerStateRegistry>>,
    /// Where the shared prompt composer reads the repo's `BOSS.md` from, so a
    /// remote coding worker gets the same guidance block as a local one.
    /// `None` composes no block.
    repo_guidance: Option<Arc<dyn boss_execution_runner::repo_guidance::RepoGuidanceSource>>,
}

impl SshHostAdapter {
    pub fn new(
        transport: SshTransport,
        work_db: Arc<WorkDb>,
        cfg: Arc<RuntimeConfig>,
        non_opus_auto_mode: bool,
        events_socket_path: PathBuf,
        live_worker_states: Option<Arc<crate::live_worker_state::LiveWorkerStateRegistry>>,
    ) -> Self {
        Self {
            transport,
            push_locks: WrapperPushLocks::new(),
            jj_version: tokio::sync::OnceCell::new(),
            work_db,
            cfg,
            non_opus_auto_mode,
            events_socket_path,
            live_worker_states,
            repo_guidance: None,
        }
    }

    /// Supply the `BOSS.md` source used when composing remote worker prompts.
    pub fn with_repo_guidance(
        mut self,
        repo_guidance: Arc<dyn boss_execution_runner::repo_guidance::RepoGuidanceSource>,
    ) -> Self {
        self.repo_guidance = Some(repo_guidance);
        self
    }

    pub fn transport(&self) -> &SshTransport {
        &self.transport
    }

    /// Run a cube command on the remote and decode its `--json` output.
    /// Mirrors `CommandCubeClient::run_json` but routes through SSH. Exposed
    /// to the shared `cube_commands` helpers via the
    /// [`CubeJsonTransport`](crate::cube_commands::CubeJsonTransport) impl
    /// below.
    async fn run_cube_json_raw(&self, args: &[&str], budget: Option<Duration>) -> Result<serde_json::Value> {
        let mut full: Vec<&str> = Vec::with_capacity(args.len() + 1);
        full.push("cube");
        full.extend_from_slice(args);
        // `None` means the caller had no opinion, so the transport's generic
        // fast-command bound applies. A provisioning-class caller passes its
        // own budget instead — without that, this transport silently clamped
        // every cube call to 30s regardless of what the dispatcher had
        // budgeted (the anaplian first-lease timeout).
        let result = match budget {
            Some(budget) => self.transport.run_within(&full, budget).await,
            None => self.transport.run(&full).await,
        };
        let output = match result {
            Ok(output) => output,
            Err(err) => {
                self.record_host_health_failure(&format!("{err:#}"));
                return Err(err);
            }
        };
        if !output.success() {
            // Preserve the structured signals (exit code + stderr) in a
            // typed error so the dispatch-event stream can attribute the
            // failure, instead of collapsing them into a lossy string.
            // `SshTransport` reports `-1` when it couldn't read a code
            // (e.g. the remote command was killed by a signal).
            let err = crate::cube_commands::CubeCliError {
                host: self.transport.host_id.clone(),
                exit_code: (output.status != -1).then_some(output.status),
                stderr: output.stderr.clone(),
                stdout: output.stdout.clone(),
            };
            // `Display` reproduces the previous "ssh cube command failed on
            // host …: <detail>" message, so logs / `error_message` are
            // unchanged; the typed fields are additive.
            self.record_host_health_failure(&err.to_string());
            return Err(err.into());
        }
        // The ssh/cube round trip itself succeeded — record health success
        // here rather than after the JSON decode below, since a malformed
        // payload is a data-shape problem (cube version skew, a bug in this
        // command's output), not evidence the *host* is unreachable.
        self.record_host_health_success();
        serde_json::from_str(&output.stdout)
            .with_context(|| format!("decoding cube JSON output from host {}", self.transport.host_id))
    }

    /// Record a dispatch-time cube invocation failure against this host's
    /// health counter (see [`WorkDb::record_host_dispatch_failure`] in `work/host_storage.rs`).
    /// Best-effort: a DB error here must never mask the real dispatch
    /// error the caller is already propagating, so failures just log.
    fn record_host_health_failure(&self, error_text: &str) {
        use crate::host_registry::HostHealthOutcome;
        match self
            .work_db
            .record_host_dispatch_failure(&self.transport.host_id, error_text)
        {
            Ok(HostHealthOutcome::AutoDisabled { consecutive_failures }) => {
                tracing::warn!(
                    host_id = %self.transport.host_id,
                    consecutive_failures,
                    "host auto-disabled after repeated dispatch-time failures; \
                     future dispatches will fall back to another eligible host",
                );
            }
            Ok(HostHealthOutcome::Degraded { consecutive_failures }) => {
                tracing::debug!(
                    host_id = %self.transport.host_id,
                    consecutive_failures,
                    "recorded host dispatch-time failure",
                );
            }
            Err(err) => {
                tracing::warn!(
                    host_id = %self.transport.host_id,
                    ?err,
                    "failed to record host dispatch-time failure",
                );
            }
        }
    }

    /// Reset this host's health counter after a successful dispatch-time
    /// cube invocation. Best-effort, same rationale as
    /// `record_host_health_failure`.
    fn record_host_health_success(&self) {
        if let Err(err) = self.work_db.record_host_contact_success(&self.transport.host_id) {
            tracing::warn!(
                host_id = %self.transport.host_id,
                ?err,
                "failed to record host dispatch-time success",
            );
        }
    }

    /// Probe the remote workspace for Bazel markers *before* composing
    /// the worker prompt. `Some(true)` / `Some(false)` are confirmed;
    /// `None` means the probe failed and the composer must not treat a
    /// missing local path as a non-Bazel repo.
    async fn probe_remote_bazel_workspace(&self, workspace: &str) -> Option<bool> {
        probe_remote_bazel_workspace_on(&self.transport, workspace).await
    }

    /// `mkdir -p` the parent dir on the remote, stage `contents` to a
    /// local temp file, and `scp` it to `remote_path`. `label` only feeds
    /// the staging filename + error context.
    async fn ship_file(
        &self,
        run_id: &str,
        remote_dir: &str,
        remote_path: &str,
        contents: &str,
        label: &str,
    ) -> Result<()> {
        ship_file(&self.transport, run_id, remote_dir, remote_path, contents, label).await
    }
}

/// Interpret the owning host's cleanup report: only a report with no surviving
/// owned process, no unowned occupant and no unreadable process proves the
/// workspace empty.
fn occupancy_from_cleanup(execution_id: &str, output: &SshOutput) -> Result<crate::workspace_lease_release::Occupancy> {
    anyhow::ensure!(output.success(), "remote process cleanup failed: {}", output.stderr);
    let result: boss_worker_processes::Cleanup = serde_json::from_str(&output.stdout)?;
    result.report(execution_id);
    if result.stray_only() {
        return Err(boss_execution_contracts::UnownedOccupants {
            occupants: result.occupants,
        }
        .into());
    }
    anyhow::ensure!(
        result.empty(),
        "remote workspace occupants {:?}; surviving owned processes {:?}; unreadable processes {:?}",
        result.occupants,
        result.remaining,
        result.unknown
    );
    Ok(crate::workspace_lease_release::Occupancy::Empty)
}

/// Map a remote Bazel-marker `test -f A -o -f B -o -f C` result onto the
/// composer's tri-state. `test` exits 0 (found) or 1 (not found); any
/// other status means the markers were never evaluated (ssh 255, shell
/// 126/127, signal termination).
pub(crate) fn map_remote_bazel_probe_output(result: Result<SshOutput>, host_id: &str) -> Option<bool> {
    match result {
        Ok(out) if out.status == 0 => Some(true),
        Ok(out) if out.status == 1 => Some(false),
        Ok(out) => {
            tracing::warn!(
                host_id,
                status = out.status,
                stderr = %out.stderr,
                "remote bazel-marker probe returned inconclusive exit; composer will not assume a non-Bazel repo",
            );
            None
        }
        Err(err) => {
            tracing::warn!(
                host_id,
                error = %format!("{err:#}"),
                "remote bazel-marker probe failed; composer will not assume a non-Bazel repo",
            );
            None
        }
    }
}

/// Options for composing a worker prompt on the remote spawn path. Kept as one
/// function so the merge-review policy wiring is covered by a test.
fn remote_spawn_opts(
    max_embed_diff_lines: u64,
    bazel_workspace: Option<bool>,
    repo_guidance: Option<Arc<dyn boss_execution_runner::repo_guidance::RepoGuidanceSource>>,
) -> WorkerSpawnOpts {
    WorkerSpawnOpts::builder()
        .remote_workspace(true)
        .review_signal_checks(crate::merge_poller::review_signal_checks_for_owner)
        .max_embed_diff_lines(max_embed_diff_lines)
        .maybe_bazel_workspace(bazel_workspace)
        .maybe_repo_guidance(repo_guidance)
        .build()
}

/// A single-string command so the remote shell evaluates the whole
/// `test … -o …` expression (a multi-token argv would be space-joined
/// by ssh and mis-parsed). Workspace paths come from cube and contain
/// no shell metacharacters.
pub(crate) async fn probe_remote_bazel_workspace_on(exec: &dyn SshExec, workspace: &str) -> Option<bool> {
    let probe = format!(
        "test -f '{ws}/MODULE.bazel' -o -f '{ws}/WORKSPACE' -o -f '{ws}/WORKSPACE.bazel'",
        ws = workspace
    );
    map_remote_bazel_probe_output(exec.run_shell(probe.as_str()).await, exec.host_id())
}

pub(crate) async fn ship_file(
    transport: &dyn crate::ssh_spawn::SshExec,
    run_id: &str,
    remote_dir: &str,
    remote_path: &str,
    contents: &str,
    label: &str,
) -> Result<()> {
    let host = transport.host_id();
    let mkdir = transport
        .run_with_remote_paths(&["mkdir", "-p", remote_dir])
        .await
        .with_context(|| format!("mkdir {remote_dir} on host {host}"))?;
    if !mkdir.success() {
        bail!(
            "failed to create remote {label} dir {remote_dir} on host {host}: {}",
            non_empty(&mkdir.stderr, mkdir.status)
        );
    }
    let staged =
        stage_local_file(run_id, label, contents).with_context(|| format!("staging remote {label} for host {host}"))?;
    // Protect existing destinations before scp overwrites them, too.
    let protected = transport
        .run_with_remote_paths(&["install", "-m", "600", "/dev/null", remote_path])
        .await?;
    if !protected.success() {
        bail!(
            "failed to protect remote {label} at {remote_path}: {}",
            protected.stderr
        );
    }
    let push = transport
        .scp_push(staged.path(), remote_path)
        .await
        .with_context(|| format!("scp {label} to host {host}"))?;
    if !push.success() {
        bail!(
            "failed to scp {label} to {remote_path} on host {host}: {}",
            non_empty(&push.stderr, push.status)
        );
    }
    let permissions = transport.run_with_remote_paths(&["chmod", "600", remote_path]).await?;
    if !permissions.success() {
        bail!(
            "failed to protect remote {label} at {remote_path}: {}",
            permissions.stderr
        );
    }
    Ok(())
}

/// Probe the remote host's `ARG_MAX` / page size / OS so the argv preflight
/// budgets against the *target* kernel, including Linux `MAX_ARG_STRLEN`.
/// A probe that does not answer fail-closes to Linux-shaped limits so a
/// ~600 KB single argument cannot silently E2BIG on an unprobeable host.
async fn probe_remote_exec_arg_limits(transport: &SshTransport) -> crate::runner::spawn_launch_limits::ExecArgLimits {
    use crate::runner::spawn_launch_limits::{ExecArgLimits, parse_remote_exec_arg_limits_line};
    match transport
        .run_shell(r#"printf '%s %s %s\n' "$(uname -s)" "$(getconf ARG_MAX)" "$(getconf PAGE_SIZE)""#)
        .await
    {
        Ok(output) if output.success() => {
            parse_remote_exec_arg_limits_line(&output.stdout).unwrap_or_else(ExecArgLimits::fail_closed_remote)
        }
        Ok(output) => {
            tracing::warn!(
                host_id = %transport.host_id,
                status = output.status,
                stderr = %output.stderr,
                "remote ARG_MAX probe failed; fail-closing to Linux MAX_ARG_STRLEN limits"
            );
            ExecArgLimits::fail_closed_remote()
        }
        Err(err) => {
            tracing::warn!(
                host_id = %transport.host_id,
                ?err,
                "remote ARG_MAX probe could not run; fail-closing to Linux MAX_ARG_STRLEN limits"
            );
            ExecArgLimits::fail_closed_remote()
        }
    }
}

/// Prefer a command's trimmed stderr for a failure detail, falling back
/// to a synthetic `exit N` so the message is never empty.
fn non_empty(stderr: &str, status: i32) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        format!("exit {status}")
    } else {
        trimmed.to_owned()
    }
}

/// Write `contents` to a unique local staging file so `scp` has a real
/// on-disk path to push, returning an RAII guard that unlinks it on drop.
/// Mirrors `wrapper_distribution`'s staging pattern.
fn stage_local_file(run_id: &str, label: &str, contents: &str) -> Result<StagedFile> {
    use std::os::unix::fs::DirBuilderExt;
    let root = std::env::temp_dir().join("boss-remote-input");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&root)?;
    // Each guard owns its directory as well as its file: removing a shared
    // empty directory can race another transfer opening its staging file.
    // Clock resolution can repeat across concurrent transfers in one process.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = format!(
        "{}-{}",
        boss_engine_utils::epoch_time::now_epoch_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let dir = root.join(format!(
        "{}-{}-{nonce}",
        crate::ssh_transport::sanitize_for_path(run_id),
        std::process::id(),
    ));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let path = dir.join(format!("boss-remote-{label}.tmp"));
    let staged = StagedFile(path);
    crate::driver::initial_prompt::write_private(staged.path(), contents.as_bytes())?;
    Ok(staged)
}

/// RAII guard that unlinks a local staging file on drop. Unlink errors
/// are swallowed — leaking a temp file is strictly better than masking
/// the real ship error.
struct StagedFile(PathBuf);

impl StagedFile {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        if let Some(directory) = self.0.parent() {
            let _ = std::fs::remove_dir(directory);
        }
    }
}

#[async_trait]
impl crate::cube_commands::CubeJsonTransport for SshHostAdapter {
    async fn run_cube_json(&self, args: &[&str]) -> Result<serde_json::Value> {
        self.run_cube_json_raw(args, None).await
    }

    /// Overridden because this transport bounds its own calls. The default
    /// impl drops `budget` on the floor, which is correct only for a
    /// transport that imposes no bound of its own — here it would leave
    /// every cube call pinned to the generic 30s ssh bound.
    async fn run_cube_json_within(&self, args: &[&str], budget: Duration) -> Result<serde_json::Value> {
        self.run_cube_json_raw(args, Some(budget)).await
    }
}

#[async_trait]
impl HostAdapter for SshHostAdapter {
    async fn create_execution_bookmark(
        &self,
        workspace: &Path,
        execution_id: &str,
        predecessor: Option<&ExecutionBookmark>,
        inherited_base: Option<&str>,
    ) -> Result<ExecutionBookmark> {
        execution_bookmark::create_from(
            self,
            workspace,
            execution_id,
            self.host_id(),
            predecessor,
            inherited_base,
        )
        .await
    }

    async fn confirm_workspace_recovery(
        &self,
        record: &ExecutionBookmark,
        workspace: &Path,
        recorded: Option<&execution_bookmark::PreservedTip>,
        since_unix: Option<i64>,
    ) -> anyhow::Result<execution_bookmark::PreserveOutcome> {
        self.confirm_workspace_recovery_from(record, workspace, recorded, since_unix, WorkspaceTipSource::Live)
            .await
    }

    async fn confirm_workspace_recovery_from(
        &self,
        record: &ExecutionBookmark,
        workspace: &Path,
        recorded: Option<&execution_bookmark::PreservedTip>,
        since_unix: Option<i64>,
        tip_source: WorkspaceTipSource,
    ) -> anyhow::Result<execution_bookmark::PreserveOutcome> {
        if record.host_id != self.host_id() {
            return Err(execution_bookmark::pointer_integrity_error("recovery host mismatch"));
        }
        execution_bookmark::preserve_from(self, record, workspace, recorded, since_unix, tip_source).await
    }
    async fn restore_preserved_work(
        &self,
        record: &ExecutionBookmark,
        workspace: &Path,
        recorded: Option<&execution_bookmark::PreservedTip>,
    ) -> Result<Option<execution_bookmark::RestoreReport>> {
        if record.host_id != self.host_id() {
            return Err(execution_bookmark::pointer_integrity_error(
                "preserved work belongs to another host",
            ));
        }
        execution_bookmark::restore_preserved(self, record, workspace, recorded).await
    }

    async fn preserved_work_unpublished(
        &self,
        record: &ExecutionBookmark,
        recorded: &execution_bookmark::PreservedTip,
    ) -> Result<bool> {
        if record.host_id != self.host_id() {
            return Err(execution_bookmark::pointer_integrity_error(
                "preserved work belongs to another host",
            ));
        }
        execution_bookmark::preserved_work_unpublished(self, record, recorded).await
    }

    async fn forget_preserved_references(
        &self,
        record: &ExecutionBookmark,
        scope: execution_bookmark::PreservedScope,
    ) -> Result<Vec<String>> {
        if record.host_id != self.host_id() {
            return Err(execution_bookmark::pointer_integrity_error(
                "preserved work belongs to another host",
            ));
        }
        execution_bookmark::forget_preserved_references(self, record, scope).await
    }

    async fn positioned_parent(&self, workspace: &Path) -> Result<String> {
        execution_bookmark::positioned_parent(self, workspace).await
    }
    async fn start_fresh_workspace(&self, workspace: &Path) -> Result<String> {
        execution_bookmark::start_fresh(self, workspace).await
    }
    fn host_id(&self) -> &str {
        &self.transport.host_id
    }

    async fn ensure_repo(&self, origin: &str) -> Result<CubeRepoHandle> {
        crate::cube_commands::ensure_repo(self, origin).await
    }

    async fn lease_workspace(
        &self,
        repo_id: &str,
        task: &str,
        prefer_workspace_id: Option<&str>,
        allow_dirty: bool,
        exclude_workspace_ids: &[&str],
    ) -> Result<CubeWorkspaceLease> {
        crate::cube_commands::lease_workspace(
            self,
            repo_id,
            task,
            prefer_workspace_id,
            allow_dirty,
            exclude_workspace_ids,
        )
        .await
    }

    async fn goto_workspace(&self, workspace_path: &Path, pr: u64) -> Result<()> {
        crate::cube_commands::goto_workspace(self, workspace_path, "--pr", &pr.to_string()).await
    }

    async fn goto_workspace_revision(&self, workspace_path: &Path, sha: &str) -> Result<()> {
        crate::cube_commands::goto_workspace(self, workspace_path, "--revision", sha).await
    }

    async fn probe_initial_input_alive(&self, workspace: &str, run_id: &str) -> Result<Option<bool>> {
        crate::remote_input_lifecycle::probe_input_alive(&self.transport, workspace, run_id).await
    }

    async fn cleanup_initial_input(&self, workspace: &str, run_id: &str) -> Result<()> {
        crate::remote_input_lifecycle::remove_run_input(&self.transport, workspace, run_id).await
    }

    async fn release_workspace(&self, lease_id: &str) -> Result<()> {
        crate::cube_commands::release_workspace(self, lease_id).await
    }

    async fn release_workspace_with_reset(&self, lease_id: &str) -> Result<()> {
        crate::cube_commands::release_workspace_with_reset(self, lease_id).await
    }

    async fn heartbeat_lease(&self, lease_id: &str, ttl_seconds: Option<u64>) -> Result<()> {
        crate::cube_commands::heartbeat_lease(self, lease_id, ttl_seconds).await
    }

    async fn force_release_lease(&self, lease_id: &str, reason: Option<&str>) -> Result<()> {
        crate::cube_commands::force_release_lease(self, lease_id, reason).await
    }

    async fn create_change(&self, workspace_path: &Path, title: &str) -> Result<CubeChangeHandle> {
        crate::cube_commands::create_change(self, workspace_path, title).await
    }

    async fn workspace_status(&self, workspace_path: &Path) -> Result<CubeWorkspaceStatus> {
        crate::cube_commands::workspace_status(self, workspace_path).await
    }

    async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
        crate::cube_commands::list_workspaces(self).await
    }

    async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
        crate::cube_commands::list_repos(self).await
    }

    async fn cleanup_legacy_store(
        &self,
        repo: &Path,
        published_heads: &[String],
    ) -> Result<execution_bookmark::LegacyCleanupReport> {
        execution_bookmark::cleanup_legacy_store(self, repo, published_heads).await
    }

    async fn gc_cube_repo(&self, repo_id: &str) -> Result<()> {
        crate::cube_commands::gc_repo(self, repo_id).await
    }

    fn command_repr(&self, args: &[&str]) -> Option<(String, String)> {
        let mut cmd = format!("ssh {}", self.transport.ssh_target);
        cmd.push(' ');
        cmd.push_str(&crate::ssh_transport::shell_quote("cube"));
        for a in args {
            cmd.push(' ');
            cmd.push_str(&crate::ssh_transport::shell_quote(a));
        }
        // The "cwd" of a remote command is opaque from the engine's
        // side; surface the ssh target so post-mortems are reproducible.
        // Quoted the same way `SshTransport::run` quotes its argv, so
        // pasting this string reproduces exactly what actually ran.
        Some((cmd, format!("(remote: {})", self.transport.host_id)))
    }

    async fn spawn_worker(
        &self,
        _worker_id: &str,
        execution: &WorkExecution,
        work_item: &WorkItem,
        workspace_path: &Path,
        cube_change_id: Option<&str>,
    ) -> Result<RunOutcome> {
        let host = self.transport.host_id.clone();

        // 1. Verify the wrapper before any other work — drifted versions
        //    turn into `host_wrapper_push_failed` early so we don't try
        //    to invoke a stale wrapper contract.
        match ensure_wrapper_current(&self.transport, &self.push_locks).await? {
            WrapperPushOutcome::Ok => {}
            WrapperPushOutcome::Failed(_kind, detail) => {
                bail!("host_wrapper_push_failed on host {host}: {detail}");
            }
        }

        // 2. The coordinator leased the workspace + created the change on
        //    the remote before calling spawn; the lease id rides the
        //    execution row, and `workspace_path` is the REMOTE path.
        let lease_id = execution
            .cube_lease_id
            .clone()
            .context("execution missing cube_lease_id; coordinator must lease before remote spawn")?;
        let run_id = execution.id.clone();
        let workspace = workspace_path.display().to_string();

        // 3. Compose the worker prompt + spawn config via the SHARED
        //    path so the remote worker gets a byte-identical brief to a
        //    local one (same task framing, branch name, acceptance
        //    criterion, effort addendum, product preamble).
        // Keep prompt and generated-rules feature gates on the same values.
        let bazel_workspace = self.probe_remote_bazel_workspace(&workspace).await;
        let spawn_opts = remote_spawn_opts(
            self.cfg.work.max_review_embed_diff_lines,
            bazel_workspace,
            self.repo_guidance.clone(),
        );
        let ComposedWorkerSpawn {
            ci_build: _, // Remote workspaces retain local build/test instructions.
            prompt_text,
            mut applications,
            evidence_arms,
            spawn_config,
            embedded_output_path,
            review_deferral,
        } = compose_worker_spawn(
            &self.work_db,
            _worker_id,
            execution,
            work_item,
            workspace_path,
            cube_change_id,
            // Remote spawns retain the default-off editorial, automation-outcome
            // and completion-declaration gates because this adapter has no flag store.
            // Blocker, effort, deferred-scope and follow-up guidance is unconditional.
            //
            // `run_done_proposals_seam` is the one seam where this hardcode
            // is not merely a lost optimisation. The others degrade to "the
            // legacy marker still works, and gets counted"; that one gates
            // the engine's completion path on a verb the remote worker is
            // never taught, so every remote run whose bound PR looks healthy
            // would be held by `run_done_backstop` — held, asked, and
            // eventually parked rather than finalized. Visible and
            // recoverable rather than silent, but not the intended
            // behaviour. Remote SSH execution has never worked end to end
            // (see the design's remote-worker risk note), so no live run is
            // affected today; wiring feature flags into the remote path
            // MUST land before remote bring-up if that seam is on.
            // Every seam flag is left at its builder default (`false`).
            spawn_opts.clone(),
        )
        .await?;
        if let Some(reason) = review_deferral {
            if let Err(err) = self
                .work_db
                .set_dispatch_wait_reason(&execution.id, boss_github::GITHUB_PAUSED_MESSAGE)
            {
                tracing::warn!(
                    host_id = %host,
                    execution_id = %execution.id,
                    ?err,
                    "could not record the paused-review hold before deferring"
                );
            }
            tracing::info!(
                host_id = %host,
                execution_id = %execution.id,
                reason = %reason,
                "remote pr_review execution deferred before spawn"
            );
            return Ok(RunOutcome {
                wait_state: RunWaitState::Deferred,
                result_summary: Some(format!("Review deferred: {reason}")),
                attention: None,
                slot_id: None,
                spawn_config: None,
            });
        }
        let remote_socket = remote_events_socket_path(&run_id);
        let crate::hub_spawn::RemoteLaunch {
            prompt_text,
            settings_input,
            driver,
            settings_json,
            structured_output_kind,
            pr_url_output,
        } = crate::hub_spawn::prepare_remote_launch(
            crate::hub_spawn::RemoteLaunchInput::builder()
                .db(&self.work_db)
                .execution(execution)
                .item(work_item)
                .driver_slug(&spawn_config.driver)
                .lease_id(&lease_id)
                .host(&host)
                .workspace_path(Path::new(&workspace))
                .events_socket_path(Path::new(&remote_socket))
                .boss_event_path(Path::new(REMOTE_BOSS_EVENT_BIN))
                .opts(spawn_opts)
                .prompt_text(prompt_text)
                .maybe_embedded_output_path(embedded_output_path.as_deref())
                .build(),
        )?;

        // 5. Ship the prompt to the path the driver's SpawnPlan reads and
        //    settings outside the workspace tree under `~/.boss-remote/`.
        //    This keeps the remote command identical to the local driver's
        //    command rather than teaching the wrapper a second argv dialect.
        let (remote_config_dir, remote_prompt_gitignore_path) =
            remote_driver_config_paths(&workspace, driver.descriptor());
        let input_id = crate::work::next_id("input");
        let remote_prompt_dir = format!("{remote_config_dir}/runs/{input_id}");
        let remote_home = remote_home_dir(&self.transport).await?;
        let remote_settings_dir = format!("{remote_home}/{REMOTE_SETTINGS_DIR}");
        let remote_settings_path = format!("{remote_settings_dir}/{run_id}.json");

        // Budget only the launch command and environment against the remote
        // exec limits. The brief is read by the terminal launcher, never argv.
        let worker_kind = &settings_input.worker_kind;
        let driver_binary = driver.descriptor().binary.to_owned();
        let driver_spawn_plan = driver.spawn_invocation(crate::driver::SpawnRequest {
            model: &spawn_config.model,
            effort: spawn_config.effort_value,
            settings_path: Some(std::path::Path::new(&remote_settings_path)),
            non_opus_auto_mode: self.non_opus_auto_mode,
            permission_mode_override: worker_kind.forced_permission_mode(),
            run_id: Some(&run_id),
        });
        let engine_socket = self.events_socket_path.display().to_string();
        boss_execution_runner::remote_launch_options(&mut applications);
        let experiment_directives = boss_execution_runner::launch_experiment_directives(driver.as_ref(), &applications);
        self.work_db.record_launch_evidence(
            &crate::work::LaunchEvidenceInput::builder()
                .execution_id(&execution.id)
                .driver(&spawn_config.driver)
                .model(&spawn_config.model)
                .prompt(&prompt_text)
                .maybe_arms(evidence_arms.as_deref())
                .applications(&applications)
                .instruction_payloads(&[])
                .experiment_directives(&experiment_directives)
                .transport("ssh")
                .build(),
        )?;
        let stage = async {
            stage_remote_agent_rules(&self.transport, &settings_input, driver.as_ref()).await?;
            let command = stage_remote_initial_input(
                &self.transport,
                &run_id,
                &remote_prompt_dir,
                &prompt_text,
                driver.as_ref(),
                &driver_spawn_plan.command,
            )
            .await?;
            let exec_limits = probe_remote_exec_arg_limits(&self.transport).await;
            crate::runner::spawn_launch_limits::check_launch_command_arg_max_with_limits(
                &command,
                driver.descriptor().name,
                exec_limits,
            )?;

            self.ship_file(
                &run_id,
                &remote_config_dir,
                &remote_prompt_gitignore_path,
                driver.config_dir_gitignore(),
                "driver config gitignore",
            )
            .await?;
            self.ship_file(
                &run_id,
                &remote_settings_dir,
                &remote_settings_path,
                &settings_json,
                "settings",
            )
            .await?;
            Ok(command)
        };

        // 6. Open the reverse events tunnel and launch the detached
        //    remote worker (PR1 orchestration over the one master
        //    multiplex).
        // Launch the resolved driver's SpawnPlan, never a hardcoded Claude
        // command. The driver owns argv shaping and environment directives.
        // Placement already required `driver=<slug>` on this host; the
        // wrapper still re-checks PATH so a race between probe and
        // launch surfaces as `host_missing_driver` rather than a silent
        // substitute.
        let driver_env = driver_spawn_plan
            .env
            .iter()
            .map(crate::runner::pane_spawn::render_env_directive)
            .collect::<String>();
        let remote_events_socket = remote_socket.clone();
        let launch = |command: String| {
            let plan = RemoteSpawnPlan::builder()
                .run_id(run_id.clone())
                .lease_id(lease_id)
                .workspace_path(workspace.clone())
                .maybe_repo_remote_url(
                    (!execution.repo_remote_url.is_empty()).then(|| execution.repo_remote_url.clone()),
                )
                .events_socket_path(remote_socket)
                .wrapper_path(remote_wrapper_path())
                .driver_binary(driver_binary.clone())
                .driver_command(command)
                .driver_env(driver_env)
                .maybe_structured_output_kind(structured_output_kind)
                .pr_url_output(pr_url_output)
                .build();
            let engine_socket = engine_socket.clone();
            async move { perform_remote_launch(&self.transport, &plan, &engine_socket).await }
        };
        let outcome = crate::remote_input_lifecycle::with_input_lifecycle(
            &self.transport,
            &self.work_db,
            &workspace,
            &input_id,
            &run_id,
            stage,
            launch,
        )
        .await?;

        if !outcome.launched {
            let reason = outcome.failure_reason.unwrap_or(REASON_WORKER_LAUNCH_FAILED);
            let detail = outcome.detail.unwrap_or_default();
            bail!("{reason} on host {host}: {detail}");
        }

        // Persist the remote worker pid onto the run row so it is the
        // durable signal-addressing key the design's "Storage Additions"
        // calls for, and so a post-restart diagnostic can see which OS
        // process the detached worker is. Best-effort: a missing run row
        // (start_execution_run_on_host always inserts before spawn, so
        // this is only a race) or a write error logs and is swallowed —
        // the pid is informational, not a spawn precondition.
        if let Some(pid) = outcome.remote_pid {
            match self.work_db.set_run_remote_pid_for_execution(&run_id, pid) {
                // The attempt-scoped marker remains responsible for input;
                // the run row independently gates lease and persona teardown.
                Ok(true) => {}
                Ok(false) => tracing::warn!(
                    host_id = %host,
                    run_id = %run_id,
                    remote_pid = pid,
                    "remote spawn: no work_runs row to stamp remote_pid onto yet",
                ),
                Err(err) => tracing::warn!(
                    host_id = %host,
                    run_id = %run_id,
                    remote_pid = pid,
                    ?err,
                    "remote spawn: failed to persist remote_pid",
                ),
            }
        }

        tracing::info!(
            host_id = %host,
            run_id = %run_id,
            remote_pid = ?outcome.remote_pid,
            driver = %spawn_config.driver,
            driver_binary = %driver_binary,
            model = %spawn_config.model,
            reasoning = spawn_config.reasoning.map(|mode| mode.as_str()).unwrap_or("unclassified"),
            "remote worker launched; awaiting Stop over the forwarded events socket",
        );

        // Composer readiness for argv delivery on the remote is the wrapper
        // actually launching the driver (remote_pid). Turn-start confirmation
        // is fresh evidence for *this* run: a driver signal on the live
        // registry, or a transcript_path on the current work_runs row.
        let turn_timeout = crate::runner::spawn_confirmation::turn_start_timeout_for_driver(driver.as_ref());
        let poll = crate::runner::spawn_confirmation::SPAWN_CONFIRM_POLL;
        let remote_pid = outcome.remote_pid;
        let work_db = Arc::clone(&self.work_db);
        let live_worker_states = self.live_worker_states.clone();
        let transport = self.transport.clone();
        let wait_run_id = run_id.clone();
        let reap_run_id = run_id.clone();
        let reap_workspace = workspace.clone();
        let reap_remote_socket = remote_events_socket.clone();
        let reap_engine_socket = engine_socket.clone();
        crate::runner::spawn_confirmation::confirm_turn_start_or_reap(
            driver.descriptor().name,
            &run_id,
            turn_timeout,
            poll,
            || {
                let work_db = Arc::clone(&work_db);
                let live_worker_states = live_worker_states.clone();
                let wait_run_id = wait_run_id.clone();
                async move {
                    crate::runner::spawn_confirmation::current_run_has_turn_start_evidence(
                        &work_db,
                        live_worker_states.as_deref(),
                        &wait_run_id,
                    )
                }
            },
            || async {
                reap_failed_remote_turn(
                    &transport,
                    &reap_run_id,
                    remote_pid,
                    &reap_workspace,
                    &reap_remote_socket,
                    &reap_engine_socket,
                )
                .await;
            },
        )
        .await?;
        // A started driver has not necessarily taken its prompt. Without a
        // registry nothing can report a turn, so there is nothing to wait for.
        if let Some(live_worker_states) = self.live_worker_states.clone() {
            let policy = crate::runner::spawn_confirmation::PromptSubmitPolicy::for_driver(
                driver.as_ref(),
                crate::agent_jsonl_discovery::DISCOVERY_TIMEOUT,
            );
            crate::runner::spawn_confirmation::confirm_prompt_accepted_or_reap(
                driver.descriptor().name,
                &run_id,
                policy.unattended_timeout(),
                policy.poll,
                || {
                    let accepted = live_worker_states.has_prompt_accepted_for_run(&run_id);
                    async move { accepted }
                },
                || async {
                    reap_failed_remote_turn(
                        &transport,
                        &reap_run_id,
                        remote_pid,
                        &reap_workspace,
                        &reap_remote_socket,
                        &reap_engine_socket,
                    )
                    .await;
                },
            )
            .await?;
        }

        // WorkerPaneAlive: the remote agent is up and working, so the
        // execution stays `running` (never `waiting_human` — nothing is
        // blocked on a person at this point; see `RunWaitState`). The
        // lease + workspace are retained and
        // `completion::on_stop` drives the in_review / PR-URL transition
        // when the worker's Stop event tunnels back over the forwarded
        // socket (it keys purely on the run id we stamped into
        // BOSS_RUN_ID, so the completion path is transport-agnostic).
        // `slot_id` is `None` — a remote worker holds no local libghostty
        // pane slot, so the coordinator releases the worker-pool slot
        // inline. Cross-host pool accounting lands with routing in PR3.
        let pid_suffix = outcome
            .remote_pid
            .map(|p| format!(" (remote pid {p})"))
            .unwrap_or_default();
        Ok(RunOutcome {
            wait_state: RunWaitState::WorkerPaneAlive,
            result_summary: Some(format!(
                "Launched remote worker '{}' on host {host}{pid_suffix}. \
                 Hook events tunnel back over the forwarded events socket.",
                work_item_name(work_item),
            )),
            attention: None,
            slot_id: None,
            spawn_config: Some(spawn_config),
        })
    }

    async fn read_transcript_tail_bytes(&self, path: &str, max_bytes: u64) -> Result<Option<String>> {
        // The recorded transcript_path is a path on the remote host's
        // filesystem; pull its byte suffix over the master so the RPC
        // sees the same JSONL a local read would.
        let content = crate::remote_transcript::pull_remote_transcript_tail(&self.transport, path, max_bytes).await?;
        Ok(Some(content))
    }

    async fn reattach_events_forward(&self, run_id: &str, engine_events_socket: &str) -> Result<bool> {
        let remote_socket = remote_events_socket_path(run_id);
        let outcome =
            crate::ssh_spawn::reestablish_events_forward(&self.transport, &remote_socket, engine_events_socket).await?;
        if !outcome.launched {
            let detail = outcome.detail.unwrap_or_default();
            bail!(
                "reattach events forward failed on host {}: {detail}",
                self.transport.host_id
            );
        }
        tracing::info!(
            host_id = %self.transport.host_id,
            run_id = %run_id,
            remote_socket = %remote_socket,
            "reattach: re-established reverse events forward for detached remote run",
        );
        Ok(true)
    }

    async fn read_worker_log_tail(&self, workspace_path: &str, max_bytes: u64) -> Result<Option<String>> {
        // The wrapper tees the worker's stdout+stderr here; reuse the same
        // byte-suffix pull the transcript readback uses (it already maps a
        // missing file to an empty string and surfaces real transport
        // failures) rather than adding a second remote-tail implementation.
        let path = remote_worker_log_path(workspace_path);
        let content = crate::remote_transcript::pull_remote_transcript_tail(&self.transport, &path, max_bytes).await?;
        Ok(Some(content))
    }

    async fn probe_workspace_occupancy(&self, workspace: &Path) -> Result<crate::workspace_lease_release::Occupancy> {
        use crate::workspace_lease_release::Occupancy;
        let workspace = workspace.to_str().context("workspace path is not UTF-8")?;
        let output = self
            .transport
            .run(&["sh", "-c", REMOTE_OCCUPANCY_SCRIPT, "sh", workspace])
            .await?;
        anyhow::ensure!(
            output.success(),
            "remote occupancy probe failed on {}: {}",
            self.transport.host_id,
            output.stderr
        );
        Ok(match output.stdout.trim() {
            "EMPTY" => Occupancy::Empty,
            "OCCUPIED" => Occupancy::Occupied,
            _ => Occupancy::Unknown,
        })
    }

    async fn cleanup_execution_processes(
        &self,
        execution_id: &str,
        workspace: &Path,
    ) -> Result<crate::workspace_lease_release::Occupancy> {
        let output = self
            .transport
            .run(&[
                "python3",
                "-c",
                boss_worker_processes::SCRIPT,
                "BOSS_RUN_ID",
                execution_id,
                workspace.to_str().context("workspace is not UTF-8")?,
            ])
            .await?;
        occupancy_from_cleanup(execution_id, &output)
    }

    async fn probe_remote_worker_alive(&self, remote_pid: i64) -> Result<Option<bool>> {
        // Reuse the same `kill -0` probe the spawn-time liveness ack uses,
        // with no settle (the worker has been running a while). Maps the
        // probe's `Result<bool>` onto the trait's tri-state: a definite
        // alive/dead verdict, or an `Err` the reconciler treats as
        // inconclusive (a mangled probe or a transport failure must never
        // look like proof of death).
        let alive = crate::ssh_spawn::probe_worker_liveness(&self.transport, remote_pid, 0).await?;
        Ok(Some(alive))
    }

    async fn collect_structured_output(
        &self,
        execution_id: &str,
        kind: crate::structured_output::StructuredOutputKind,
        destination: &Path,
    ) -> Result<CollectOutcome> {
        let descriptor = format!(
            "~/.boss-remote/runs/{execution_id}.{}.structured-output-path",
            kind.slug()
        );
        let descriptor_exists = match self.transport.run_with_remote_paths(&["test", "-f", &descriptor]).await {
            Ok(out) => out,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    host_id = %self.transport.host_id,
                    ?err,
                    "remote structured-output descriptor probe failed; falling back to transcript/probe recovery",
                );
                return Ok(CollectOutcome::NotAvailable);
            }
        };
        if !descriptor_exists.success() {
            tracing::warn!(
                execution_id,
                host_id = %self.transport.host_id,
                "remote structured-output descriptor is absent; falling back to transcript/probe recovery",
            );
            return Ok(CollectOutcome::NotAvailable);
        }
        let descriptor_out = match self.transport.run_with_remote_paths(&["cat", &descriptor]).await {
            Ok(out) => out,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    host_id = %self.transport.host_id,
                    ?err,
                    "remote structured-output descriptor read failed; falling back to transcript/probe recovery",
                );
                return Ok(CollectOutcome::NotAvailable);
            }
        };
        if !descriptor_out.success() {
            // The descriptor existed a moment ago (`test -f` above) but
            // `cat` failed to read it — a transient race or permission
            // blip, not proof the artifact is bad. Fail open.
            tracing::warn!(
                execution_id,
                host_id = %self.transport.host_id,
                stderr = %non_empty(&descriptor_out.stderr, descriptor_out.status),
                "remote structured-output descriptor became unreadable after existence check; \
                 falling back to transcript/probe recovery",
            );
            return Ok(CollectOutcome::NotAvailable);
        }
        let remote_path = match validate_remote_output_path(&descriptor_out.stdout, kind) {
            Ok(path) => path,
            Err(err) => {
                // The descriptor exists and was read successfully, but its
                // content is not a safe path for this kind — positive proof
                // the artifact cannot be trusted.
                return Ok(CollectOutcome::Failed(format!(
                    "remote structured-output descriptor for execution {execution_id} on host {} is invalid: {err:#}",
                    self.transport.host_id
                )));
            }
        };
        let exists = match self.transport.run(&["test", "-f", remote_path]).await {
            Ok(out) => out,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    host_id = %self.transport.host_id,
                    ?err,
                    "remote structured-output artifact existence probe failed; falling back to transcript/probe recovery",
                );
                return Ok(CollectOutcome::NotAvailable);
            }
        };
        if !exists.success() {
            return Ok(CollectOutcome::NotAvailable);
        }
        let parent = destination
            .parent()
            .context("structured-output destination has no parent")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating local structured-output dir {}", parent.display()))?;
        let temporary = destination.with_extension(format!("{}.pulling", kind.slug()));
        let _ = std::fs::remove_file(&temporary);
        let pull = match self.transport.scp_pull(remote_path, &temporary).await {
            Ok(out) => out,
            Err(err) => {
                let _ = std::fs::remove_file(&temporary);
                tracing::warn!(
                    execution_id,
                    host_id = %self.transport.host_id,
                    ?err,
                    "remote structured-output scp transport failed; falling back to transcript/probe recovery",
                );
                return Ok(CollectOutcome::NotAvailable);
            }
        };
        if !pull.success() {
            let _ = std::fs::remove_file(&temporary);
            // The artifact exists on the remote host but the copy itself
            // failed (ran and returned nonzero) — positive proof this
            // attempt did not produce a usable local copy.
            return Ok(CollectOutcome::Failed(format!(
                "remote structured-output collection failed for execution {execution_id} on host {} from {remote_path}: {}",
                self.transport.host_id,
                non_empty(&pull.stderr, pull.status)
            )));
        }
        if let Err(err) = std::fs::rename(&temporary, destination) {
            return Ok(CollectOutcome::Failed(format!(
                "installing collected remote structured-output for execution {execution_id} at {}: {err}",
                destination.display()
            )));
        }
        match self
            .transport
            .run_with_remote_paths(&["rm", "-f", &descriptor, remote_path])
            .await
        {
            Ok(reap) if !reap.success() => {
                tracing::warn!(execution_id, host_id = %self.transport.host_id, stderr = %reap.stderr, "collected remote structured output but could not reap remote files");
            }
            Err(err) => {
                tracing::warn!(execution_id, host_id = %self.transport.host_id, ?err, "collected remote structured output but reap request failed");
            }
            Ok(_) => {}
        }
        Ok(CollectOutcome::Collected)
    }
}

/// Validate an output descriptor before passing its path to `scp`.
pub(crate) fn validate_remote_output_path(
    raw: &str,
    kind: crate::structured_output::StructuredOutputKind,
) -> Result<&str> {
    let path = raw.strip_suffix('\n').unwrap_or(raw);
    if !path.starts_with('/') || path.contains('\n') || path.contains('\r') {
        bail!("contained an invalid absolute path {path:?}");
    }
    if !path.ends_with(&format!(".{}.json", kind.slug())) {
        bail!("named {path:?}, not a {} artifact", kind.slug());
    }
    Ok(path)
}

pub use boss_engine_completion::remote_host::HostAdapterCubeClient;

// ── HostAdapterProvider ─────────────────────────────────────────────────────────

#[cfg(test)]
pub use boss_execution_contracts::HostAdapterProvider;
#[cfg(not(test))]
use boss_execution_contracts::HostAdapterProvider;

/// The default provider (every host resolves to the one local adapter) lives
/// beside the trait it implements so the dispatch coordinator can default to it
/// without depending on this module. Production swaps in [`SshHostAdapterProvider`].
pub use boss_execution_contracts::LocalHostAdapterProvider;

/// Production provider: returns the local adapter for `host_id = "local"`
/// and builds (and caches) an [`SshHostAdapter`] for every other host.
///
/// Each remote host gets one `ControlMaster` connection, opened on first
/// use and reused for the engine's lifetime — matching the SSH-transport
/// lifecycle from PR1. The cache keys on host id; a stale entry from a
/// host that has since been disabled/removed is harmless because the
/// scheduler stops selecting it.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct SshHostAdapterProvider {
    /// The coordinator's own local adapter, returned verbatim for `local`.
    local: Arc<dyn HostAdapter>,
    /// Backing store for the shared prompt-composition path inside
    /// [`SshHostAdapter`].
    work_db: Arc<WorkDb>,
    /// Engine runtime config, threaded into each built `SshHostAdapter`
    /// for parity with the local `PaneSpawnRunner`.
    cfg: Arc<RuntimeConfig>,
    non_opus_auto_mode: bool,
    /// Absolute path of the engine's local events socket — the target of
    /// the per-run reverse `ssh -R` forward.
    events_socket_path: PathBuf,
    /// Engine-owned directory holding the per-host `ControlMaster` sockets.
    control_socket_dir: PathBuf,
    /// Live-state registry forwarded into each `SshHostAdapter` so remote
    /// turn-start waits on the same driver-signal predicate as local spawn.
    live_worker_states: Option<Arc<crate::live_worker_state::LiveWorkerStateRegistry>>,
    /// `BOSS.md` source handed to each built [`SshHostAdapter`]; `None` means
    /// remote prompts carry no such block.
    repo_guidance: Option<Arc<dyn boss_execution_runner::repo_guidance::RepoGuidanceSource>>,
    /// Lazily-built remote adapters, one per host id.
    #[builder(default = Mutex::new(HashMap::new()))]
    cache: Mutex<HashMap<String, Arc<dyn HostAdapter>>>,
}

impl SshHostAdapterProvider {
    pub fn new(
        local: Arc<dyn HostAdapter>,
        work_db: Arc<WorkDb>,
        cfg: Arc<RuntimeConfig>,
        non_opus_auto_mode: bool,
        events_socket_path: PathBuf,
        control_socket_dir: PathBuf,
        live_worker_states: Option<Arc<crate::live_worker_state::LiveWorkerStateRegistry>>,
    ) -> Self {
        Self {
            local,
            work_db,
            cfg,
            non_opus_auto_mode,
            events_socket_path,
            control_socket_dir,
            live_worker_states,
            repo_guidance: None,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Supply the `BOSS.md` source remote adapters use when composing prompts.
    pub fn with_repo_guidance(
        mut self,
        repo_guidance: Arc<dyn boss_execution_runner::repo_guidance::RepoGuidanceSource>,
    ) -> Self {
        self.repo_guidance = Some(repo_guidance);
        self
    }
}

#[async_trait]
impl HostAdapterProvider for SshHostAdapterProvider {
    async fn adapter_for(&self, host: &Host) -> Result<Arc<dyn HostAdapter>> {
        if host.id == "local" {
            return Ok(Arc::clone(&self.local));
        }

        let mut cache = self.cache.lock().await;
        if let Some(adapter) = cache.get(&host.id) {
            return Ok(Arc::clone(adapter));
        }

        let ssh_target = host
            .ssh_target
            .as_deref()
            .with_context(|| format!("host '{}' has no ssh_target; cannot build an SSH adapter", host.id))?;
        let transport = SshTransport::new(&host.id, ssh_target, &self.control_socket_dir);
        transport
            .open_control_master()
            .await
            .with_context(|| format!("opening ControlMaster to host '{}'", host.id))?;
        let mut ssh_adapter = SshHostAdapter::new(
            transport,
            Arc::clone(&self.work_db),
            Arc::clone(&self.cfg),
            self.non_opus_auto_mode,
            self.events_socket_path.clone(),
            self.live_worker_states.clone(),
        );
        if let Some(repo_guidance) = &self.repo_guidance {
            ssh_adapter = ssh_adapter.with_repo_guidance(Arc::clone(repo_guidance));
        }
        let adapter: Arc<dyn HostAdapter> = Arc::new(ssh_adapter);
        cache.insert(host.id.clone(), Arc::clone(&adapter));
        Ok(adapter)
    }
}

/// Failure-reason taxonomy string for a driver the remote path cannot
/// observe. Named alongside the wrapper's own sentinels
/// (`host_missing_claude`, …) so it reads as one family in
/// `hosts.last_error_text` and the dispatch stream.
pub const REASON_HOST_DRIVER_UNSUPPORTED: &str = "host_driver_unsupported";

/// Refuse plans that refer to per-run homes or OS sandbox artifacts created on
/// the coordinator. Remote provisioning for those drivers is not implemented;
/// descriptor opt-in keeps an added driver from silently inheriting unsafe
/// remote eligibility.
pub(crate) fn reject_host_local_remote_spawn_plan(
    driver: &dyn crate::driver::AgentDriver,
    driver_slug: &str,
    host: &str,
) -> Result<()> {
    if driver.remote_spawn_host_independent() {
        return Ok(());
    }
    bail!(
        "{REASON_HOST_DRIVER_UNSUPPORTED} on host {host}: driver `{driver_slug}` has a host-local spawn plan and is not remote-eligible"
    )
}

/// Ask the target shell for its home before driver argv rendering. Driver
/// commands quote settings paths, so a home-relative `~/…` cannot expand.
async fn remote_home_dir(transport: &SshTransport) -> Result<String> {
    let home = transport
        .run_shell("printf '%s' \"$HOME\"")
        .await?
        .stdout
        .trim()
        .to_owned();
    if !home.starts_with('/') {
        bail!("remote home directory is not an absolute path: {home:?}");
    }
    Ok(home)
}

/// Refuse a remote spawn whose resolved driver would produce no
/// engine-visible progress.
///
/// The remote worker's ENTIRE lifecycle — activity, transcript path,
/// completion, PR capture — is driven by `boss-event` hook deliveries over
/// the reverse events socket, wired through the `--settings` file this
/// adapter ships. A driver whose ingress is a byte stream (`StdoutJsonl` /
/// `AgentJsonlFile`) declares no such hooks, and the engine has no reader
/// for its stream on another machine. The wrapper executes the resolved
/// driver's rendered command, so this gate is specifically about whether
/// that driver's settings wire an engine-visible progress channel.
///
/// Failing loudly here converts a worker that would run silently to no
/// effect into a spawn error the dispatcher can attribute and re-route.
/// Checked on the driver's declared capability rather than its slug, so a
/// future driver that DOES wire hooks into the settings file passes without
/// this gate needing to learn its name.
pub(crate) fn reject_unobservable_remote_driver(
    driver: &dyn crate::driver::AgentDriver,
    driver_slug: &str,
    settings_input: &WorkerSetupInput,
    host: &str,
) -> Result<()> {
    if crate::worker_setup::driver_reports_progress_via_worker_settings(driver, settings_input) {
        return Ok(());
    }
    bail!(
        "{REASON_HOST_DRIVER_UNSUPPORTED} on host {host}: driver `{driver_slug}` reports progress as a byte stream \
         rather than hooks in the worker settings file, so a remote worker running it would emit no events the \
         engine can see (no live status, no transcript path, no Stop, therefore no PR). Refusing to spawn an \
         unobservable remote worker."
    )
}

pub(crate) use boss_engine_completion::remote_host::resolve_host_adapter;

/// Render generated rules and ship them to the remote agent-rules destination.
pub(crate) async fn stage_remote_agent_rules(
    transport: &dyn crate::ssh_spawn::SshExec,
    input: &WorkerSetupInput,
    driver: &dyn crate::driver::AgentDriver,
) -> Result<()> {
    let path = driver.agent_rules_destination(&input.workspace_path, &input.run_id);
    let parent = path.parent().context("remote agent rules have no parent directory")?;
    // The engine cannot read a remote workspace's REPOBIN.toml and exports
    // no CHECKLEFT_BIN there, so a remote worker keeps the repo-neutral
    // checkleft instruction.
    let descriptor = driver.descriptor();
    let rules = crate::worker_setup::with_compact_instructions_for_driver(
        crate::worker_setup::render_claude_md_with_invocation(
            input,
            &driver.agent_rules_preamble(false),
            descriptor.config_dir,
            crate::worker_setup::worker_boss_invocation(descriptor.name, &input.worker_kind),
        ),
        descriptor.name,
    );
    ship_file(
        transport,
        &input.run_id,
        &parent.to_string_lossy(),
        &path.to_string_lossy(),
        &rules,
        "agent-rules",
    )
    .await
}

/// Stage the real launch artifacts through the same injectable transport as spawn.
pub(crate) async fn stage_remote_initial_input(
    transport: &dyn crate::ssh_spawn::SshExec,
    run_id: &str,
    directory: &str,
    prompt: &str,
    driver: &dyn crate::driver::AgentDriver,
    command: &str,
) -> Result<String> {
    let prefix = format!("python3 -I {}/initial-prompt.py ", driver.descriptor().config_dir);
    let arguments = command
        .strip_prefix(&prefix)
        .context("missing driver terminal launcher")?;
    let command =
        crate::driver::initial_prompt::launcher_command(&crate::ssh_transport::shell_quote(directory), arguments);
    for (name, content) in [
        ("initial-prompt.txt", prompt.to_owned()),
        ("initial-prompt.py", crate::driver::initial_prompt::LAUNCHER.to_owned()),
        (
            "initial-prompt.json",
            crate::driver::initial_prompt::launcher_config(driver)?,
        ),
    ] {
        ship_file(
            transport,
            run_id,
            directory,
            &format!("{directory}/{name}"),
            &content,
            "initial-input",
        )
        .await?;
    }
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::AgentDriver;
    use crate::ssh_spawn::SshExec;
    use crate::ssh_transport::SshOutput;
    use async_trait::async_trait;

    #[test]
    fn remote_spawn_opts_carry_the_merge_review_policy() {
        let opts = remote_spawn_opts(0, None, None);
        let owner = "linkedin-multiproduct";
        let expected = crate::merge_poller::review_signal_checks_for_owner(owner);
        assert!(!expected.is_empty(), "fixture owner must have human-gated checks");
        assert_eq!((opts.review_signal_checks)(owner), expected);
    }

    /// The remote spawn path reads no feature flags, so it resolves no
    /// experiment arms: every remote run records an empty set and is never
    /// treated.
    #[test]
    fn remote_spawn_opts_carry_no_experiment_arms() {
        assert!(remote_spawn_opts(0, None, None).experiment_arms.is_empty());
    }

    fn run_occupancy_script(workspace: &Path) -> String {
        run_occupancy_script_scanning(workspace, None)
    }

    /// Runs the script the way the adapter does, or against `proc_root` in
    /// place of `/proc` when one is given.
    fn run_occupancy_script_scanning(workspace: &Path, proc_root: Option<&Path>) -> String {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", REMOTE_OCCUPANCY_SCRIPT, "sh"]).arg(workspace);
        if let Some(proc_root) = proc_root {
            command.arg(proc_root);
        }
        let output = command.output().expect("run the occupancy script");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// The script decides whether a remote lease is returned, so its verdicts
    /// are pinned against real processes rather than canned probe results.
    #[test]
    fn remote_occupancy_script_reports_empty_occupied_and_prefix_siblings() {
        crate::test_support::install_peak_memory_report();
        struct Reaped(std::process::Child);
        impl Drop for Reaped {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("ws");
        let sibling = root.path().join("ws-sibling");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();

        assert_eq!(run_occupancy_script(&root.path().join("missing")), "EMPTY");
        let empty = run_occupancy_script(&workspace);
        // An incomplete scan (macOS `lsof` denied; Linux sandbox init with an
        // unreadable cwd) is UNKNOWN. EMPTY and prefix-sibling assertions run
        // only when a complete empty scan is possible.
        let scan_complete = empty != "UNKNOWN";
        if scan_complete {
            assert_eq!(empty, "EMPTY");
        }

        // A process whose cwd merely shares the workspace name as a prefix is not inside it.
        let _prefix = Reaped(
            std::process::Command::new("sleep")
                .arg("60")
                .current_dir(&sibling)
                .spawn()
                .unwrap(),
        );
        if scan_complete {
            assert_eq!(run_occupancy_script(&workspace), "EMPTY");
        }

        let nested = workspace.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        // The child's chdir happens in the forked process, before it execs.
        // The line it writes therefore proves its cwd is the nested
        // directory, and `exec` keeps that process (and cwd) for the sleep.
        // One scan then gives the verdict, including the early return where
        // the scan can only say UNKNOWN (every run under the macOS test sandbox).
        let mut inside = Reaped(
            std::process::Command::new("sh")
                .args(["-c", "echo ready; exec sleep 60"])
                .current_dir(&nested)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut ready = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(inside.0.stdout.take().unwrap()),
            &mut ready,
        )
        .unwrap();
        assert_eq!(ready.trim(), "ready");
        let seen = run_occupancy_script(&workspace);
        if seen == "UNKNOWN" {
            // macOS hermetic sandbox denies `lsof`; a Linux host whose every
            // same-uid cwd is unreadable also cannot observe occupancy.
            return;
        }
        assert_eq!(seen, "OCCUPIED");
    }

    /// What the script concludes about a process whose cwd does not resolve,
    /// pinned against a directory laid out like `/proc`. A real process is in
    /// most of these states for microseconds; the cases below pin the `/proc`
    /// branch so a sibling's exiting child cannot change this test's verdict.
    ///
    /// Linux only: this is the `/proc` branch of the script, and the stat
    /// lines are in the Linux format.
    #[cfg(target_os = "linux")]
    #[test]
    fn remote_occupancy_script_classifies_processes_without_a_readable_cwd() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("ws");
        let elsewhere = root.path().join("elsewhere");
        let proc_root = root.path().join("proc");
        std::fs::create_dir_all(workspace.join("nested")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(proc_root.join("self")).unwrap();
        // The script compares against the workspace's physical path.
        let workspace = std::fs::canonicalize(&workspace).unwrap();
        let elsewhere = std::fs::canonicalize(&elsewhere).unwrap();

        // process <pid> <cwd> <stat line>: a `/proc/<pid>` with those entries,
        // each of them optional.
        let process = |pid: &str, cwd: Option<&Path>, stat: Option<&str>| {
            let dir = proc_root.join(pid);
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(cwd) = cwd {
                std::os::unix::fs::symlink(cwd, dir.join("cwd")).unwrap();
            }
            if let Some(stat) = stat {
                std::fs::write(dir.join("stat"), format!("{stat}\n")).unwrap();
            }
        };
        let verdict = || run_occupancy_script_scanning(&workspace, Some(&proc_root));

        // Flags are decimal in stat. 4194560 is 0x400100, an ordinary process;
        // 4194564 adds 0x4, PF_EXITING.
        process(
            "101",
            Some(&elsewhere),
            Some("101 (sleep) S 1 101 101 0 -1 4194560 0 0"),
        );
        assert_eq!(verdict(), "EMPTY", "a readable cwd outside the workspace");

        // Reaped after the script saw its directory: nothing left to read. This
        // is the state the old `grep` took for a live, unreadable process.
        process("102", None, None);
        // A zombie, with a name chosen to break a naive parse of the line.
        process("103", None, Some("103 (a) b) Z 1 103 103 0 -1 4194560 0 0"));
        // Exiting: the cwd is already released, the state is still running.
        process("104", None, Some("104 (sh) R 1 104 104 0 -1 4194564 0 0"));
        assert_eq!(verdict(), "EMPTY", "processes that are gone, zombies or exiting");

        // Alive, not exiting, and unreadable: the scan cannot vouch for it.
        process("105", None, Some("105 (init) S 0 105 105 0 -1 4194560 0 0"));
        assert_eq!(verdict(), "UNKNOWN", "a live process with an unreadable cwd");
        std::fs::remove_dir_all(proc_root.join("105")).unwrap();
        assert_eq!(verdict(), "EMPTY");

        // A stat line that does not parse proves nothing about the process.
        process("106", None, Some("not a stat line"));
        assert_eq!(verdict(), "UNKNOWN", "an unparseable stat line");

        // An occupant outranks an unknown, wherever it comes in the scan.
        process(
            "107",
            Some(&workspace.join("nested")),
            Some("107 (sleep) S 1 107 107 0 -1 4194560 0 0"),
        );
        assert_eq!(verdict(), "OCCUPIED");
    }

    /// The same property against the real `/proc`: processes that start and
    /// exit while the script scans must not turn an empty workspace into
    /// `UNKNOWN`. The test above pins the script's reading of each state; this
    /// one checks that a real kernel presents an exiting process the way that
    /// test assumes. It supplies the churn itself, so it does not depend on
    /// what else is running. It is a weak detector on its own (the old script
    /// failed it in about one run in twenty), which is why the states are also
    /// pinned directly.
    ///
    /// Under Bazel's `linux-sandbox` the sandbox's init process has a cwd this
    /// test cannot read, every scan is `UNKNOWN`, and the test has nothing to
    /// observe; it does its work where the scan is complete, as on a remote
    /// worker or a real host.
    #[cfg(target_os = "linux")]
    #[test]
    fn remote_occupancy_script_ignores_processes_that_exit_during_the_scan() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("ws");
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();

        if run_occupancy_script(&workspace) == "UNKNOWN" {
            return;
        }

        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        // Spawn, exit and reap as fast as possible, outside the
                        // workspace. A spawn that fails must fail the test: with
                        // no churn it would pass without testing anything.
                        std::process::Command::new("sleep")
                            .arg("0")
                            .current_dir(&elsewhere)
                            .status()
                            .expect("spawn a short-lived process");
                    }
                });
            }
            let verdicts: Vec<String> = (0..40).map(|_| run_occupancy_script(&workspace)).collect();
            stop.store(true, Ordering::Relaxed);
            let wrong: Vec<&String> = verdicts.iter().filter(|verdict| *verdict != "EMPTY").collect();
            assert!(
                wrong.is_empty(),
                "{} of {} scans of an empty workspace were not EMPTY while unrelated processes came and went: {wrong:?}",
                wrong.len(),
                verdicts.len()
            );
        });
    }

    /// A `WorkerSetupInput` shaped like the one the remote spawn builds.
    /// Only the fields `progress_observation_wiring` reads matter here.
    fn remote_settings_input() -> WorkerSetupInput {
        WorkerSetupInput::builder()
            .run_id("exec_1")
            .lease_id("lease-1")
            .workspace_path(PathBuf::from("/remote/ws"))
            .events_socket_path(PathBuf::from("/tmp/boss-events-exec_1.sock"))
            .boss_event_path(PathBuf::from(REMOTE_BOSS_EVENT_BIN))
            .execution_kind("chore_implementation")
            .build()
    }

    /// A driver whose hooks land in the worker settings file is exactly what
    /// the remote path ships and reads back, so it passes the gate.
    #[test]
    fn hook_wiring_driver_is_accepted_for_remote_spawn() {
        assert!(
            reject_unobservable_remote_driver(
                &crate::driver::ClaudeDriver,
                "claude",
                &remote_settings_input(),
                "anaplian",
            )
            .is_ok(),
        );
    }

    /// A byte-stream driver renders `"hooks": {}` into the settings file the
    /// remote worker is launched with, and the engine has no reader for its
    /// stream on another machine — so the worker would be completely
    /// invisible: no live status, no transcript path, no `Stop`, no PR. A
    /// settings file containing exactly that empty hooks map was recovered
    /// from a remote host, which is how this gate came to exist. Refuse the
    /// spawn rather than launch a worker nothing can observe.
    #[test]
    fn byte_stream_drivers_are_refused_for_remote_spawn() {
        let input = remote_settings_input();
        for (driver, slug) in [
            (
                Arc::new(crate::driver::CodexDriver::default()) as Arc<dyn crate::driver::AgentDriver>,
                "codex",
            ),
            (
                Arc::new(crate::driver::GrokDriver::default()) as Arc<dyn crate::driver::AgentDriver>,
                "grok",
            ),
        ] {
            // Guard the premise: if a driver ever starts wiring hooks into
            // the settings file, this test should stop asserting a refusal
            // rather than silently pin stale behaviour.
            if crate::worker_setup::driver_reports_progress_via_worker_settings(driver.as_ref(), &input) {
                continue;
            }
            let err = reject_unobservable_remote_driver(driver.as_ref(), slug, &input, "anaplian")
                .expect_err("a driver with no settings-file hooks must not spawn remotely");
            let message = format!("{err:#}");
            assert!(
                message.contains(REASON_HOST_DRIVER_UNSUPPORTED),
                "failure must carry the taxonomy reason, got: {message}",
            );
            assert!(message.contains(slug), "failure must name the driver, got: {message}");
        }
    }

    #[test]
    fn host_local_driver_spawn_plans_are_refused() {
        for (driver, slug) in [
            (
                Arc::new(crate::driver::CodexDriver::default()) as Arc<dyn crate::driver::AgentDriver>,
                "codex",
            ),
            (
                Arc::new(crate::driver::GrokDriver::default()) as Arc<dyn crate::driver::AgentDriver>,
                "grok",
            ),
        ] {
            let err = reject_host_local_remote_spawn_plan(driver.as_ref(), slug, "host-1")
                .expect_err("host-local plans must not be rendered on the engine for remote use");
            assert!(format!("{err:#}").contains(REASON_HOST_DRIVER_UNSUPPORTED));
        }
        assert!(reject_host_local_remote_spawn_plan(&crate::driver::ClaudeDriver, "claude", "host-1").is_ok());
    }

    #[test]
    fn remote_answer_agent_plan_forces_dont_ask_without_tilde_settings_path() {
        let plan = crate::driver::ClaudeDriver.spawn_invocation(crate::driver::SpawnRequest {
            model: "sonnet",
            effort: None,
            settings_path: Some(Path::new("/Users/remote/.boss-remote/settings/exec_1.json")),
            non_opus_auto_mode: false,
            permission_mode_override: crate::worker_setup::WorkerKind::AnswerAgent.forced_permission_mode(),
            run_id: Some("exec_1"),
        });
        assert!(plan.command.contains("--permission-mode dontAsk"));
        assert!(!plan.command.contains("--dangerously-skip-permissions"));
        assert!(!plan.command.contains("~/"));
    }

    #[test]
    fn remote_spawn_ignores_engine_owned_driver_config_files() {
        let driver = crate::driver::ClaudeDriver;
        let (directory, gitignore) = remote_driver_config_paths("/remote/workspace", driver.descriptor());
        assert_eq!(directory, "/remote/workspace/.claude");
        assert_eq!(gitignore, "/remote/workspace/.claude/.gitignore");
        assert_eq!(driver.config_dir_gitignore(), "*\n");
    }

    // ── Pure helpers ─────────────────────────────────────────────────────────

    #[test]
    fn non_empty_returns_trimmed_stderr_when_present() {
        assert_eq!(non_empty("boom", 1), "boom");
    }

    #[test]
    fn non_empty_trims_surrounding_whitespace() {
        assert_eq!(non_empty("  permission denied\n", 1), "permission denied");
    }

    #[test]
    fn non_empty_falls_back_to_synthetic_exit_for_empty_stderr() {
        assert_eq!(non_empty("", 2), "exit 2");
    }

    #[test]
    fn non_empty_falls_back_to_synthetic_exit_for_whitespace_only_stderr() {
        assert_eq!(non_empty("   \n\t ", 127), "exit 127");
    }

    #[test]
    fn stage_local_file_writes_contents_and_embeds_label() {
        use std::os::unix::fs::PermissionsExt;
        let staged = stage_local_file("staging-mode-test", "mylabel", "hello world").expect("staging file");
        assert!(
            staged
                .path()
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("staging-mode-test-")
        );
        assert_eq!(
            std::fs::metadata(staged.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // While the guard is live the file exists with the exact contents.
        assert!(staged.path().exists(), "staged file should exist on disk");
        assert_eq!(std::fs::read(staged.path()).expect("read staged file"), b"hello world",);

        // The filename embeds the caller-supplied label for diagnosability.
        let file_name = staged
            .path()
            .file_name()
            .and_then(|n| n.to_str())
            .expect("staged file has a UTF-8 name");
        assert!(
            file_name.contains("mylabel"),
            "filename {file_name:?} should embed the label",
        );
    }

    #[test]
    fn same_run_staging_guards_own_separate_directories() {
        let first = stage_local_file("same-run-staging", "input", "first").unwrap();
        let second = stage_local_file("same-run-staging", "input", "second").unwrap();
        let first_directory = first.path().parent().unwrap().to_path_buf();
        assert_ne!(Some(first_directory.as_path()), second.path().parent());
        drop(first);
        assert!(!first_directory.exists());
        assert_eq!(std::fs::read_to_string(second.path()).unwrap(), "second");
    }

    #[test]
    fn concurrent_staging_guards_keep_independent_contents() {
        let guards = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..32)
                .map(|index| {
                    scope.spawn(move || {
                        let content = index.to_string();
                        (
                            stage_local_file("concurrent-staging", "input", &content).unwrap(),
                            content,
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        for (guard, content) in guards {
            assert_eq!(std::fs::read_to_string(guard.path()).unwrap(), content);
        }
    }

    #[test]
    fn staged_file_is_removed_on_drop() {
        let path = {
            let staged = stage_local_file("staging-drop-test", "dropme", "transient").expect("staging file");
            assert!(staged.path().exists());
            staged.path().to_path_buf()
        };
        // Guard has dropped: the on-disk file is unlinked.
        assert!(!path.exists(), "staging file should be removed once the guard drops",);
        assert!(
            !path.parent().unwrap().exists(),
            "the staging run directory must be reclaimed"
        );
    }

    // ── remote process cleanup report ────────────────────────────────────────

    fn cleanup_report(body: &str) -> SshOutput {
        SshOutput {
            status: 0,
            stdout: format!(
                r#"{{"terminated":[],"killed":[],"remaining":[],"occupants":[],"unknown":[],"owners":{{}},"elapsed_ms":3{body}}}"#
            ),
            stderr: String::new(),
        }
    }

    #[test]
    fn remote_cleanup_report_with_nothing_left_proves_the_workspace_empty() {
        assert_eq!(
            occupancy_from_cleanup("exec", &cleanup_report("")).unwrap(),
            crate::workspace_lease_release::Occupancy::Empty
        );
    }

    #[test]
    fn remote_cleanup_report_names_occupants_survivors_and_unreadable_processes() {
        for (field, label) in [
            ("occupants", "occupants [7]"),
            ("remaining", "surviving owned processes [7]"),
            ("unknown", "unreadable processes [7]"),
        ] {
            let mut report = cleanup_report("");
            report.stdout = report
                .stdout
                .replace(&format!("\"{field}\":[]"), &format!("\"{field}\":[7]"));
            let error = occupancy_from_cleanup("exec", &report).unwrap_err();
            assert!(format!("{error:#}").contains(label), "{field}: {error:#}");
        }
    }

    #[test]
    fn remote_cleanup_report_with_only_unowned_occupants_is_typed_and_owned_ones_are_not() {
        let mut stray = cleanup_report("");
        stray.stdout = stray.stdout.replace("\"occupants\":[]", "\"occupants\":[7]");
        let error = occupancy_from_cleanup("exec", &stray).unwrap_err();
        assert_eq!(
            error.downcast_ref::<boss_execution_contracts::UnownedOccupants>(),
            Some(&boss_execution_contracts::UnownedOccupants { occupants: vec![7] })
        );
        let mut owned = stray.stdout.clone();
        owned = owned.replace("\"owners\":{}", "\"owners\":{\"exec_live\":[7]}");
        let error = occupancy_from_cleanup(
            "exec",
            &SshOutput {
                status: 0,
                stdout: owned,
                stderr: String::new(),
            },
        )
        .unwrap_err();
        assert!(
            error
                .downcast_ref::<boss_execution_contracts::UnownedOccupants>()
                .is_none(),
            "{error:#}"
        );
    }

    #[test]
    fn remote_cleanup_failure_and_garbled_report_are_errors_not_proof() {
        let failed = SshOutput {
            status: 255,
            stdout: String::new(),
            stderr: "connection refused".into(),
        };
        assert!(format!("{:#}", occupancy_from_cleanup("exec", &failed).unwrap_err()).contains("connection refused"));
        let garbled = SshOutput {
            status: 0,
            stdout: "not json".into(),
            stderr: String::new(),
        };
        assert!(occupancy_from_cleanup("exec", &garbled).is_err());
    }

    // ── command_repr ─────────────────────────────────────────────────────────

    /// Build an `SshHostAdapter` wired only enough to exercise
    /// `command_repr`, which touches nothing but the transport. `host_id`
    /// and `ssh_target` are kept distinct so tests can tell which field the
    /// command line vs. the cwd label is drawn from. The `WorkDb`/`cfg` are
    /// never read by `command_repr`; they exist only to satisfy the ctor.
    fn ssh_adapter(host_id: &str, ssh_target: &str) -> SshHostAdapter {
        let base = std::env::temp_dir();
        let (_dir, db) = crate::test_support::open_db();
        let work = crate::config::WorkConfig::builder()
            .cwd(base.clone())
            .db_path(base.join("unused-command-repr.db"))
            .build();
        let cfg = Arc::new(RuntimeConfig::from_parts(work, None));
        let transport = SshTransport::new(host_id, ssh_target, &base);
        SshHostAdapter::new(transport, Arc::new(db), cfg, false, base.join("events.sock"), None)
    }

    #[test]
    fn ssh_command_repr_quotes_each_arg_like_run_and_labels_remote_cwd() {
        // host_id and ssh_target deliberately differ: the command line must
        // use the ssh_target (what you'd actually type), while the cwd label
        // carries the stable host id.
        let adapter = ssh_adapter("zakalwe", "deploy@zakalwe.example");
        let args = ["workspace", "lease", "--task", "fix a b*c", "it's mine"];
        let (cmd, cwd) = adapter.command_repr(&args).expect("ssh adapter always returns a repr");

        // `ssh <target> cube <args...>`, every token single-quoted exactly as
        // `SshTransport::run` quotes its argv — spaces, the `*` glob, and the
        // embedded apostrophe (escaped `'\''`) all survive, so pasting the
        // string re-runs the identical remote argv.
        assert_eq!(
            cmd,
            r#"ssh deploy@zakalwe.example 'cube' 'workspace' 'lease' '--task' 'fix a b*c' 'it'\''s mine'"#
        );
        // Tie the reproducibility guarantee to the very function `run` uses:
        // the tricky arg is quoted byte-for-byte the way the transport would.
        assert!(cmd.contains(&crate::ssh_transport::shell_quote("it's mine")));

        // Second tuple element is the `(remote: <host_id>)` cwd label.
        assert_eq!(cwd, "(remote: zakalwe)");
    }

    #[test]
    fn ssh_command_repr_with_no_args_is_ssh_target_plus_quoted_cube() {
        let adapter = ssh_adapter("h1", "h1.internal");
        let (cmd, cwd) = adapter.command_repr(&[]).expect("ssh adapter always returns a repr");
        assert_eq!(cmd, "ssh h1.internal 'cube'");
        assert_eq!(cwd, "(remote: h1)");
    }

    /// A `CubeClient` double implementing only `command_repr`. It echoes the
    /// args it was handed into the returned command string so a test can
    /// confirm `LocalHostAdapter` forwards the args through and hands the
    /// resulting pair back verbatim. `repr_some` toggles the Some/None result.
    struct ReprCube {
        repr_some: bool,
    }

    #[async_trait]
    impl CubeClient for ReprCube {
        async fn ensure_repo(&self, _: &str) -> Result<CubeRepoHandle> {
            unimplemented!()
        }
        async fn lease_workspace(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
            _: bool,
            _: &[&str],
        ) -> Result<CubeWorkspaceLease> {
            unimplemented!()
        }
        async fn create_change(&self, _: &Path, _: &str) -> Result<CubeChangeHandle> {
            unimplemented!()
        }
        async fn goto_workspace(&self, _: &Path, _: u64) -> Result<()> {
            unimplemented!()
        }
        async fn release_workspace(&self, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn workspace_status(&self, _: &Path) -> Result<CubeWorkspaceStatus> {
            unimplemented!()
        }
        async fn heartbeat_lease(&self, _: &str, _: Option<u64>) -> Result<()> {
            unimplemented!()
        }
        async fn force_release_lease(&self, _: &str, _: Option<&str>) -> Result<()> {
            unimplemented!()
        }
        async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
            unimplemented!()
        }
        async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
            unimplemented!()
        }
        fn command_repr(&self, args: &[&str]) -> Option<(String, String)> {
            self.repr_some
                .then(|| (format!("cube {}", args.join(" ")), "/leased/ws".to_owned()))
        }
    }

    #[test]
    fn local_command_repr_delegates_pair_from_cube_client_unchanged() {
        let adapter = LocalHostAdapter::new(
            Arc::new(ReprCube { repr_some: true }),
            Arc::new(crate::test_support::NoopRunner),
        );
        // The forwarded args show up in the client's command, and the cwd is
        // whatever the client produced — the pair is returned verbatim.
        let got = adapter.command_repr(&["workspace", "status"]);
        assert_eq!(got, Some(("cube workspace status".to_owned(), "/leased/ws".to_owned())));
    }

    #[test]
    fn local_command_repr_passes_through_none() {
        // A client that returns None (e.g. a test double) must surface None
        // unchanged, not a synthesized value.
        let adapter = LocalHostAdapter::new(
            Arc::new(ReprCube { repr_some: false }),
            Arc::new(crate::test_support::NoopRunner),
        );
        assert_eq!(adapter.command_repr(&["anything"]), None);
    }

    #[tokio::test]
    async fn fresh_workspace_reports_the_trunk_commit_it_is_positioned_on() {
        use boss_engine_test_git::jj::JjRepo;
        let dir = tempfile::tempdir().unwrap();
        let repo = JjRepo::new(dir.path());
        JjRepo::run(&repo.worker, &["bookmark", "set", "main", "-r", "@"]);
        JjRepo::run(
            &repo.worker,
            &["config", "set", "--repo", "revset-aliases.'trunk()'", "main"],
        );
        let adapter = LocalHostAdapter::new(
            Arc::new(ReprCube { repr_some: false }),
            Arc::new(crate::test_support::NoopRunner),
        );
        let positioned = adapter.start_fresh_workspace(&repo.worker).await.unwrap();
        let trunk = JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", "main", "-T", "commit_id"]);
        let parent = JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", "@-", "-T", "commit_id"]);
        assert_eq!(positioned, trunk);
        assert_eq!(parent, trunk, "the fresh change sits directly on the reported commit");
    }

    #[test]
    fn remote_output_descriptor_requires_a_safe_absolute_kind_path() {
        use crate::structured_output::StructuredOutputKind::ReviewResult;
        assert!(validate_remote_output_path("relative.review-result.json", ReviewResult).is_err());
        assert!(validate_remote_output_path("/tmp/a\nb.review-result.json", ReviewResult).is_err());
        assert!(validate_remote_output_path("/tmp/a.followups.json", ReviewResult).is_err());
        assert_eq!(
            validate_remote_output_path("/tmp/a.review-result.json\n", ReviewResult).unwrap(),
            "/tmp/a.review-result.json"
        );
    }

    struct ProbeExec {
        /// `Some(status)` is a completed ssh command; `None` is a transport error.
        status: Option<i32>,
    }

    #[async_trait]
    impl SshExec for ProbeExec {
        fn host_id(&self) -> &str {
            "probe-host"
        }
        async fn run(&self, _: &[&str]) -> Result<SshOutput> {
            unreachable!("bazel-marker probe uses run_shell")
        }
        async fn run_shell(&self, script: &str) -> Result<SshOutput> {
            assert!(
                script.contains("MODULE.bazel") && script.contains("WORKSPACE"),
                "{script}"
            );
            match self.status {
                Some(status) => Ok(SshOutput {
                    status,
                    stdout: String::new(),
                    stderr: String::new(),
                }),
                None => Err(anyhow::anyhow!("ssh: connection refused")),
            }
        }
        async fn add_reverse_unix_forward(&self, _: &str, _: &str) -> Result<SshOutput> {
            unreachable!("probe never forwards")
        }
        async fn cancel_reverse_unix_forward(&self, _: &str, _: &str) -> Result<SshOutput> {
            unreachable!("probe never cancels")
        }
    }

    #[tokio::test]
    async fn remote_bazel_probe_maps_exit_0_1_255_and_transport_err() {
        assert_eq!(
            probe_remote_bazel_workspace_on(&ProbeExec { status: Some(0) }, "/ws").await,
            Some(true)
        );
        assert_eq!(
            probe_remote_bazel_workspace_on(&ProbeExec { status: Some(1) }, "/ws").await,
            Some(false)
        );
        assert_eq!(
            probe_remote_bazel_workspace_on(&ProbeExec { status: Some(255) }, "/ws").await,
            None
        );
        assert_eq!(
            probe_remote_bazel_workspace_on(&ProbeExec { status: None }, "/ws").await,
            None
        );
        assert_eq!(
            map_remote_bazel_probe_output(
                Ok(SshOutput {
                    status: 126,
                    stdout: String::new(),
                    stderr: "permission denied".into(),
                }),
                "probe-host",
            ),
            None
        );
    }

    /// Drive a deferred spawn through `schedule_execution`, then run the
    /// recovery sweeps. A paused design-doc read must leave the review
    /// `ready` with a named hold (not `waiting_dependency`), and resuming
    /// GitHub traffic must let the ordinary scheduler dispatch it again.
    #[tokio::test(flavor = "current_thread")]
    async fn paused_review_defers_to_ready_and_resumes_after_sweeps() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::lifecycle_adapter::CoreCoordinatorConstructors;
        use boss_protocol::{
            CreateProjectInput, CreateTaskInput, ExecutionKind, ExecutionStatus, SetProjectDesignDocInput,
            WorkItemPatch,
        };

        struct RestoreThreadTraffic;
        impl Drop for RestoreThreadTraffic {
            fn drop(&mut self) {
                boss_github::set_github_traffic_enabled_for_thread_for_test(None);
            }
        }
        let _restore_traffic = RestoreThreadTraffic;
        // Scheduler kicks run on this current-thread runtime, so a
        // thread-local gate reaches them without racing parallel tests.
        boss_github::set_github_traffic_enabled_for_thread_for_test(Some(false));
        assert!(boss_github::is_github_traffic_paused());

        const PR_URL: &str = "https://github.com/org/repo/pull/42";

        struct FirstSpawnThenAlive {
            db: Arc<WorkDb>,
            calls: AtomicUsize,
        }

        #[async_trait]
        impl ExecutionRunner for FirstSpawnThenAlive {
            async fn run_execution(
                &self,
                _worker_id: &str,
                execution: &WorkExecution,
                _work_item: &WorkItem,
                _workspace_path: &Path,
                _cube_change_id: Option<&str>,
            ) -> Result<RunOutcome> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    // This is the contract the real PaneSpawnRunner keeps
                    // when its design-doc read observes paused traffic.
                    self.db
                        .set_dispatch_wait_reason(&execution.id, boss_github::GITHUB_PAUSED_MESSAGE)
                        .unwrap();
                    return Ok(RunOutcome {
                        wait_state: RunWaitState::Deferred,
                        result_summary: Some(format!("Review deferred: {}", boss_github::GITHUB_PAUSED_MESSAGE)),
                        attention: None,
                        slot_id: None,
                        spawn_config: None,
                    });
                }
                Ok(RunOutcome {
                    wait_state: RunWaitState::WorkerPaneAlive,
                    result_summary: Some("resumed reviewer spawned".to_owned()),
                    attention: None,
                    slot_id: None,
                    spawn_config: None,
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(WorkDb::open(dir.path().join("state.db")).unwrap());
        let product =
            crate::test_support::create_test_product_with_repo(&db, "Boss", Some("git@github.com:org/repo.git"));
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(product.id.clone())
                    .name("review-guides")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        db.set_project_design_doc(SetProjectDesignDocInput {
            project_id: project.id.clone(),
            unset: false,
            design_doc_path: Some("docs/design.md".into()),
            design_doc_branch: Some("main".into()),
            design_doc_repo_remote_url: None,
        })
        .unwrap();
        assert!(matches!(
            db.resolve_project_design_doc(&project.id, |_| None).unwrap().state,
            boss_protocol::ProjectDesignDocState::Resolved { .. }
        ));
        let task = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product.id.clone())
                    .project_id(project.id.clone())
                    .name("Review the PR")
                    .description("Review the implementation.")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR_URL.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = db
            .create_execution(
                crate::work::CreateExecutionInput::builder()
                    .work_item_id(task.id.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .pr_url(PR_URL)
                    .build(),
            )
            .unwrap();

        let runner = Arc::new(FirstSpawnThenAlive {
            db: db.clone(),
            calls: AtomicUsize::new(0),
        });
        let sink = crate::dispatch_events::RecordingDispatchEventSink::new();
        let mut coord = crate::coordinator::ExecutionCoordinator::new(
            db.clone(),
            boss_execution_contracts::WorkerPool::new(1),
            Arc::new(crate::test_support::AlwaysSucceedsCube),
            runner.clone(),
        );
        coord.set_dispatch_events(Arc::new(sink.clone()));
        coord.set_review_pool(boss_execution_contracts::WorkerPool::new_review(1));
        let coordinator = Arc::new(coord);
        // The ordinary scheduler holds the review before any lease or runner
        // call while traffic is paused.
        coordinator.drain_ready_queue_for_test().await;
        assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
        let pre_dispatch = db.get_execution(&execution.id).unwrap();
        assert_eq!(pre_dispatch.status, ExecutionStatus::Ready);
        assert_eq!(
            pre_dispatch.dispatch_wait_reason.as_deref(),
            Some(boss_github::GITHUB_PAUSED_MESSAGE)
        );
        assert!(pre_dispatch.cube_lease_id.is_none());

        coordinator
            .schedule_execution_for_test(
                &execution,
                "review-1",
                boss_execution_contracts::DispatchAdmission::Queued,
            )
            .await
            .unwrap();

        let mut held = db.get_execution(&execution.id).unwrap();
        for _ in 0..500 {
            if held.status == ExecutionStatus::Ready
                && held.dispatch_wait_reason.as_deref() == Some(boss_github::GITHUB_PAUSED_MESSAGE)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            held = db.get_execution(&execution.id).unwrap();
        }

        // None of the recovery sweeps may cancel, re-fire, or strand the
        // deferred review while the pause is still in force.
        crate::dep_unblock_sweep::run_one_pass(&db).await;
        let recovery = crate::pr_review_recovery::run_one_pass(
            &db,
            coordinator.clone(),
            &sink,
            Arc::new(crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open)),
        )
        .await;
        assert_eq!(
            recovery.refired,
            0,
            "executions after recovery: {:?}",
            db.list_executions(Some(&task.id)).unwrap()
        );
        let failure_recovery = crate::dispatch_failure_recovery_sweep::run_one_pass_with_pr_checker(
            &db,
            coordinator.clone(),
            &sink,
            &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open),
        )
        .await;
        assert_eq!(failure_recovery.redispatched, 0);
        assert_eq!(failure_recovery.review_not_admitted, 0);
        assert!(db.list_dead_pr_review_candidates().unwrap().is_empty());

        held = db.get_execution(&execution.id).unwrap();
        assert_eq!(held.status, ExecutionStatus::Ready, "{held:?}");
        assert_eq!(
            held.dispatch_wait_reason.as_deref(),
            Some(boss_github::GITHUB_PAUSED_MESSAGE)
        );
        assert!(
            held.cube_lease_id.is_none(),
            "deferral must release the lease: {held:?}"
        );
        let deferred_events = sink.events_for(&execution.id).await;
        assert!(
            !deferred_events
                .iter()
                .any(|event| event.stage == "pane_spawned" && event.outcome == "ok"),
            "deferral must not look like a successful pane spawn: {deferred_events:?}"
        );
        assert!(
            deferred_events
                .iter()
                .any(|event| event.stage == "pane_spawned" && event.outcome == "skipped"),
            "deferral must emit pane_spawned/skipped: {deferred_events:?}"
        );
        assert_eq!(
            db.launched_driver_slug(&execution.id).unwrap(),
            None,
            "deferral must not persist a launch record"
        );
        assert_eq!(
            db.list_executions(Some(&task.id)).unwrap().len(),
            1,
            "the paused review must not be re-fired as a new execution"
        );

        boss_github::set_github_traffic_enabled_for_thread_for_test(Some(true));
        coordinator.drain_ready_queue_for_test().await;
        let mut resumed = db.get_execution(&execution.id).unwrap();
        for _ in 0..200 {
            if resumed.status == ExecutionStatus::Running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            resumed = db.get_execution(&execution.id).unwrap();
        }
        assert_eq!(resumed.status, ExecutionStatus::Running, "{resumed:?}");
        assert_eq!(runner.calls.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod cube_budget_tests {
    use crate::ssh_transport::SSH_COMMAND_TIMEOUT;
    use boss_host_execution::cube_op_budget::*;

    /// The transport timeout precedes the outer timeout so callers receive
    /// the diagnostic that identifies the failed command.
    #[test]
    fn transport_budgets_are_strictly_inside_their_outer_bounds() {
        assert!(lease_transport_budget() < LEASE);
        assert!(repo_ensure_transport_budget() < REPO_ENSURE);
    }

    /// Provisioning budgets exceed the generic command timeout so setup and
    /// network operations can use their full operation allowance.
    #[test]
    fn provisioning_budgets_exceed_the_generic_fast_command_bound() {
        assert!(
            lease_transport_budget() > SSH_COMMAND_TIMEOUT,
            "a remote lease must get more than the generic {}s ssh bound",
            SSH_COMMAND_TIMEOUT.as_secs()
        );
        assert!(
            repo_ensure_transport_budget() > SSH_COMMAND_TIMEOUT,
            "a remote repo ensure must get more than the generic {}s ssh bound",
            SSH_COMMAND_TIMEOUT.as_secs()
        );
    }

    /// `saturating_sub` must not silently produce a zero budget if someone
    /// later sets an outer bound below the grace margin — a zero budget
    /// would time out every call instantly.
    #[test]
    fn transport_budget_never_reaches_zero_for_the_defined_operations() {
        assert!(!lease_transport_budget().is_zero());
        assert!(!repo_ensure_transport_budget().is_zero());
    }
}
